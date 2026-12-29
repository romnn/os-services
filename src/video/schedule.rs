//! The capture schedule that the KVM asks for with video.schedule: one frame
//! in each refresh of the viewer's screen, at the time in the refresh that
//! gets it to the screen soonest.

use crate::protocol::VideoSchedule;
use std::time::{Duration, Instant};

/// The rate of pictures sent to a KVM, independent of its capture slots.
#[cfg(any(not(target_os = "linux"), test))]
pub(super) struct FrameRate {
    interval: Duration,
    next_emit: Option<Instant>,
}

#[cfg(any(not(target_os = "linux"), test))]
impl FrameRate {
    pub(super) fn new(interval: Duration) -> Self {
        Self {
            interval,
            next_emit: None,
        }
    }

    /// An early picture waits one interval for a newer one. If motion
    /// stops, the last picture goes at that deadline. A display at the
    /// stream's rate can be a little early even without pointer moves.
    pub(super) fn deadline(&self, now: Instant) -> Option<Instant> {
        self.next_emit
            .filter(|&next| now + self.interval / 4 < next)
            .map(|_| now + self.interval)
    }

    pub(super) fn sent(&mut self, now: Instant) {
        let scheduled = self.next_emit.unwrap_or(now) + self.interval;
        self.next_emit = Some(scheduled.max(now));
    }
}

/// One time to capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slot {
    pub at: Instant,
    /// The capture may wait until then for a new picture. A later one belongs
    /// to the next slot: it would be with the viewer no sooner.
    end: Instant,
}

impl Slot {
    /// How long the capture may wait for a new picture, from `at` or, when
    /// that has passed, from `now`.
    pub fn window(&self, now: Instant) -> Duration {
        self.end.saturating_duration_since(self.at.max(now))
    }
}

/// The slots, `period` apart. Off until the KVM sends a period.
#[derive(Debug, Default)]
pub struct Schedule {
    grid: Option<Grid>,
}

#[derive(Debug)]
struct Grid {
    period: Duration,
    next: Instant,
}

impl Schedule {
    pub fn set(&mut self, wanted: VideoSchedule, now: Instant) {
        let period = Duration::from_micros(wanted.period_us.into());
        if period.is_zero() {
            self.grid = None;
            return;
        }
        let next = self.grid.as_ref().map_or(now + period, |grid| grid.next);
        let shift = Duration::from_micros(wanted.shift_us.unsigned_abs().into());
        let next = if wanted.shift_us < 0 {
            next.checked_sub(shift).unwrap_or(next)
        } else {
            next + shift
        };
        let next = next.min(now + period * 2);
        self.grid = Some(Grid { period, next });
    }

    /// Takes the next slot. A slot that is less than half a period old is
    /// still good, so a pass that ran a little long loses no frame.
    pub fn take(&mut self, now: Instant) -> Option<Slot> {
        let grid = self.grid.as_mut()?;
        if let Some(late) = now.checked_duration_since(grid.next + grid.period / 2) {
            let missed = late.as_nanos() / grid.period.as_nanos() + 1;
            grid.next += grid.period * u32::try_from(missed).unwrap_or(u32::MAX);
        }
        let at = grid.next;
        grid.next += grid.period;
        Some(Slot {
            at,
            end: at + grid.period / 4,
        })
    }

    /// Sleeps until the next slot, and gives the time that the capture may
    /// then wait for a new picture. None without a schedule.
    #[cfg(not(target_os = "linux"))]
    pub fn wait(&mut self) -> Option<Duration> {
        let slot = self.take(Instant::now())?;
        std::thread::sleep(slot.at.saturating_duration_since(Instant::now()));
        Some(slot.window(Instant::now()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PERIOD: Duration = Duration::from_micros(10_000);

    #[test]
    fn a_stream_at_half_the_refresh_rate_keeps_the_last_change() {
        let start = Instant::now();
        let mut rate = FrameRate::new(2 * PERIOD);
        assert_eq!(rate.deadline(start), None);
        rate.sent(start);
        assert_eq!(rate.deadline(start + PERIOD), Some(start + 3 * PERIOD));
        // A slightly early refresh takes the place of the waiting picture.
        assert_eq!(rate.deadline(start + 2 * PERIOD - PERIOD / 4), None);
        rate.sent(start + 2 * PERIOD - PERIOD / 4);

        // Motion stops on the next refresh. Sending it late leaves the
        // following refresh on the original schedule.
        let last = rate.deadline(start + 3 * PERIOD).unwrap();
        assert_eq!(last, start + 5 * PERIOD);
        rate.sent(last);
        assert_eq!(rate.deadline(start + 6 * PERIOD), None);
    }

    fn schedule(start: Instant) -> Schedule {
        let mut schedule = Schedule::default();
        schedule.set(wanted(0), start);
        schedule
    }

    fn wanted(shift_us: i32) -> VideoSchedule {
        VideoSchedule {
            period_us: 10_000,
            shift_us,
        }
    }

    #[test]
    fn slots_are_one_period_apart_until_the_schedule_ends() {
        let start = Instant::now();
        let mut schedule = schedule(start);
        for n in 1..5 {
            let slot = schedule.take(start + PERIOD * (n - 1)).unwrap();
            assert_eq!(slot.at, start + PERIOD * n);
        }
        schedule.set(
            VideoSchedule {
                period_us: 0,
                shift_us: 0,
            },
            start,
        );
        assert_eq!(schedule.take(start), None);
    }

    #[test]
    fn a_shift_moves_every_later_slot() {
        let start = Instant::now();
        let mut schedule = schedule(start);
        schedule.set(wanted(-3_000), start);
        assert_eq!(
            schedule.take(start).unwrap().at,
            start + Duration::from_micros(7_000)
        );
        // A shift by one period leaves out one frame.
        schedule.set(wanted(10_000), start + Duration::from_micros(7_000));
        assert_eq!(
            schedule.take(start).unwrap().at,
            start + Duration::from_micros(27_000)
        );
    }

    #[test]
    fn shifts_that_arrive_together_do_not_add_up() {
        let start = Instant::now();
        let mut schedule = schedule(start);
        for _ in 0..50 {
            schedule.set(wanted(10_000), start);
        }
        assert_eq!(schedule.take(start).unwrap().at, start + PERIOD * 2);
    }

    #[test]
    fn a_late_pass_takes_the_slot_it_missed_by_less_than_half_a_period() {
        let start = Instant::now();
        let mut first = schedule(start);
        let slot = first.take(start + PERIOD + PERIOD / 4).unwrap();
        assert_eq!(slot.at, start + PERIOD);
        let mut second = schedule(start);
        let slot = second.take(start + PERIOD * 4 + PERIOD * 3 / 4).unwrap();
        assert_eq!(slot.at, start + PERIOD * 5);
    }

    #[test]
    fn a_late_slot_keeps_the_end_of_its_window() {
        let start = Instant::now();
        let slot = schedule(start).take(start).unwrap();
        assert_eq!(slot.window(start), PERIOD / 4);
        assert_eq!(slot.window(slot.at + PERIOD / 5), PERIOD / 4 - PERIOD / 5);
        assert_eq!(slot.window(slot.at + PERIOD / 3), Duration::ZERO);
    }
}
