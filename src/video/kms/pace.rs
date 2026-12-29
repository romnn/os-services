//! Schedules the copies of the screen.

use super::Pull;
use crate::video::schedule::Slot;
use std::{
    thread,
    time::{Duration, Instant},
};

/// How long a screen has not changed when it is read less often, and the time
/// from one read to the next then.
pub(super) const REST_AFTER: Duration = Duration::from_secs(1);
pub(super) const REST_PERIOD: Duration = Duration::from_millis(50);

/// Schedules copies of the screen at the frame rate of the stream. A change can
/// bring the next copy forward.
pub(super) struct Pace {
    /// The frame rate of the stream.
    framerate: i32,
    /// The time from one copy to the next while nothing changes.
    period: Duration,
    /// The earliest time that a change starts a copy. One that comes sooner
    /// after the last copy is left to the next copy, whenever that comes: a
    /// copy of its own would take the place of the one for the next refresh.
    allowed: Instant,
    /// When the next copy starts without a change.
    due: Instant,
    /// The time that the KVM wants the next copy at.
    slot: Option<Slot>,
    /// When the frame rate allows the next copy in a slot.
    next_slot: Instant,
}

impl Pace {
    pub(super) fn new(framerate: i32) -> Self {
        let framerate = framerate.max(1);
        let now = Instant::now();
        Self {
            framerate,
            period: period(framerate),
            allowed: now,
            due: now,
            slot: None,
            next_slot: now,
        }
    }

    pub(super) fn framerate(&self) -> i32 {
        self.framerate
    }

    /// Takes a new frame rate, which starts a new schedule. The same one leaves
    /// the schedule as it is.
    pub(super) fn set_framerate(&mut self, framerate: i32, now: Instant) {
        let framerate = framerate.max(1);
        let period = period(framerate);
        if period != self.period {
            self.framerate = framerate;
            self.period = period;
            self.restart(now);
        }
    }

    /// Starts a new schedule: the next copy is due after a period, and a change
    /// is copied at once.
    fn restart(&mut self, now: Instant) {
        self.slot = None;
        self.allowed = now;
        self.due = now + self.period;
    }

    /// Puts the next copy without a change off until `time`, if it is due
    /// sooner.
    pub(super) fn rest_until(&mut self, time: Instant) {
        self.due = self.due.max(time);
    }

    /// The next copy waits for `slot`.
    pub(super) fn set_slot(&mut self, slot: Slot) {
        self.slot = Some(slot);
    }

    /// Waits for the next copy and tells whether a change started it. The
    /// caller checks for new orders at least every `longest_wait` while idle.
    pub(super) fn wait(
        &mut self,
        force_idr: bool,
        longest_wait: Duration,
        last_change: Option<Instant>,
        change_between: impl FnOnce(Instant, Instant) -> Result<bool, Pull>,
    ) -> Result<bool, Pull> {
        let (from, until) = self.window().ok_or(Pull::Idle)?;
        let now = Instant::now();
        if force_idr {
            // The keyframe shows all changes until now, so they start no other copy.
            change_between(now, now)?;
            self.restart(now);
            return Ok(false);
        }
        let deadline = until.min(now + longest_wait);
        if deadline < from {
            thread::sleep(deadline.saturating_duration_since(now));
            return Err(Pull::Idle);
        }
        let changed = change_between(from, deadline)?;
        let now = Instant::now();
        // A slot can ask for a copy before it is due, except at rest.
        let resting = last_change.is_some_and(|last| now >= last + REST_AFTER);
        let due = if resting { self.due } else { until };
        if now < from || (!changed && now < due) {
            return Err(Pull::Idle);
        }
        self.copied(now, changed);
        Ok(changed)
    }

    /// From when on a change starts the next copy, and until when to wait for
    /// one. None for a slot that comes sooner than the frame rate allows: the
    /// KVM can ask for more pictures than the encoder was opened for.
    fn window(&mut self) -> Option<(Instant, Instant)> {
        let Some(slot) = self.slot.take() else {
            return Some((self.allowed, self.due));
        };
        // The KVM moves its slots a little, so one may come early.
        if slot.at + self.period / 4 < self.next_slot {
            return None;
        }
        self.next_slot = (self.next_slot + self.period).max(slot.at);
        // The changes before the slot count too, so it starts now.
        thread::sleep(slot.at.saturating_duration_since(Instant::now()));
        let now = Instant::now();
        Some((now, now + slot.window(now)))
    }

    /// Sets the times of the next copy, as one is made now, because the screen
    /// `changed` or because it was due.
    fn copied(&mut self, now: Instant, changed: bool) {
        let Self { period, due, .. } = *self;
        if changed {
            // The next refresh is a period away. A copy without a change waits
            // an eighth longer, so that it does not keep the thread busy when
            // the refresh comes. `due` moves on by 31/32 of a period at least,
            // which keeps the stream within 1/32 of its frame rate. That a
            // screen at rest is due later does not count.
            let due = due.min(now + period);
            self.due = (now + period * 9 / 8).max(due + period * 31 / 32);
            self.allowed = (self.due - period).max(now + period * 3 / 4);
        } else {
            // A late copy does not make the next ones follow faster.
            self.due = (due + period).max(now);
            self.allowed = now;
        }
    }
}

fn period(framerate: i32) -> Duration {
    Duration::from_secs(1) / framerate.max(1) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{protocol::VideoSchedule, video::schedule::Schedule};

    const PERIOD: Duration = Duration::from_micros(16_667);

    #[test]
    fn a_quiet_screen_checks_for_orders_before_the_next_copy() {
        let mut pace = Pace::new(60);
        let last = Some(pace.due - REST_AFTER);
        // Leave plenty of time for the test thread to be descheduled.
        let due = pace.due + Duration::from_secs(60);
        pace.rest_until(due);

        let before = Instant::now();
        let idle = pace.wait(false, PERIOD, last, |_, until| {
            assert!(until >= before + PERIOD);
            assert!(until <= Instant::now() + PERIOD);
            Ok(false)
        });
        assert_eq!(idle, Err(Pull::Idle));
        assert_eq!(pace.due, due);

        // A keyframe takes the pending changes without waiting for another.
        let keyframe = pace.wait(true, PERIOD, last, |from, until| {
            assert_eq!(from, until);
            assert!(until <= Instant::now());
            Ok(true)
        });
        assert_eq!(keyframe, Ok(false));
        assert!(pace.due < due);
    }

    #[test]
    fn a_quiet_screen_skips_slots_until_a_change_or_the_next_read() {
        let mut pace = Pace::new(60);
        let start = pace.due - REST_AFTER;
        let mut schedule = Schedule::default();
        let wanted = VideoSchedule {
            period_us: 16_667,
            shift_us: 0,
        };
        // Both slots have passed, so the test need not sleep.
        schedule.set(wanted, start);
        pace.next_slot = start;
        pace.rest_until(pace.due + Duration::from_secs(60));
        let mut pull = |changed| {
            pace.set_slot(schedule.take(start).unwrap());
            pace.wait(false, PERIOD, Some(start), |_, _| Ok(changed))
        };
        assert_eq!(pull(false), Err(Pull::Idle));
        assert_eq!(pull(true), Ok(true));
    }

    /// When a stream at 60 fps makes its first `count` copies of a screen that
    /// changes at `changes`, on a thread that each copy and its encoding keep
    /// busy for `busy`. All times are from the start of the stream.
    fn copies(changes: &[Duration], busy: Duration, count: usize) -> Vec<Duration> {
        let mut pace = Pace::new(60);
        let start = pace.due;
        let mut now = start;
        let mut changes = changes.iter().map(|&change| start + change).peekable();
        let mut copy = || {
            if now < pace.allowed {
                now = pace.allowed;
                while changes.next_if(|&change| change <= now).is_some() {}
            }
            let change = changes.next_if(|&change| change < now.max(pace.due));
            now = now.max(change.unwrap_or(pace.due));
            // The X server tells of the first change only.
            while changes.next_if(|&change| change <= now).is_some() {}
            pace.copied(now, change.is_some());
            let copy = now - start;
            now += busy;
            copy
        };
        (0..count).map(|_| copy()).collect()
    }

    /// How long each of `changes` waits for the first of `copies` that shows
    /// it.
    fn waits(changes: &[Duration], copies: &[Duration]) -> Vec<Duration> {
        let wait = |&change: &Duration| {
            let copy = copies.iter().find(|&&copy| copy >= change)?;
            Some(*copy - change)
        };
        changes.iter().filter_map(wait).collect()
    }

    #[test]
    fn a_screen_that_tells_of_no_change_is_copied_at_the_frame_rate() {
        let copies = copies(&[], Duration::from_millis(3), 60);
        let timer: Vec<_> = (0..60).map(|n| Duration::from_secs(1) / 60 * n).collect();
        assert_eq!(copies, timer);
    }

    #[test]
    fn a_change_soon_after_another_costs_the_next_refresh_nothing() {
        // The time for a copy and its encoding at 1080p, and at 4K
        for busy in [3_000, 11_500].map(Duration::from_micros) {
            // Each refresh of a display at 60 Hz draws twice.
            let refreshes: Vec<_> = (0..90)
                .map(|n| Duration::from_millis(5) + PERIOD * n)
                .collect();
            let second = Duration::from_millis(1);
            let changes: Vec<_> = refreshes.iter().flat_map(|&at| [at, at + second]).collect();

            let waits = waits(&refreshes, &copies(&changes, busy, 95));

            // Until the copies have moved, the thread can be busy when a
            // refresh comes.
            assert_eq!(waits[8..], [Duration::ZERO; 82], "{busy:?}");
        }
    }

    #[test]
    fn copies_without_a_change_get_out_of_the_way_of_the_changes() {
        // A video at 30 fps, each picture of which comes just after the stream
        // has started a copy without a change, which takes 11.5 ms at 4K.
        // Every other picture is half a millisecond late.
        let late = Duration::from_micros(500);
        let picture = |n| Duration::from_millis(1) + late * (n % 2) + PERIOD * 2 * n;
        let changes: Vec<_> = (0..60).map(picture).collect();

        let copies = copies(&changes, Duration::from_micros(11_500), 122);
        let waits = waits(&changes, &copies);

        // The first pictures wait for the thread, and none after a second.
        assert!(waits[0] > Duration::from_millis(10));
        assert_eq!(waits[30..], [Duration::ZERO; 30]);
        // The stream keeps its frame rate meanwhile.
        assert!(copies[120] > PERIOD * 118 && copies[120] < PERIOD * 122);
    }

    #[test]
    fn a_screen_that_never_rests_gets_no_more_copies_than_the_rate_allows() {
        // A change every quarter of a millisecond, for three seconds.
        let changes: Vec<_> = (0..12_000)
            .map(|n| Duration::from_micros(250) * n)
            .collect();

        let copies = copies(&changes, Duration::from_millis(3), 180);

        // 62 copies in a second are 1/32 more than 60. One more fits in, as a
        // copy can come a quarter of a period early.
        let second = Duration::from_secs(1);
        assert!(copies
            .windows(64)
            .all(|copies| copies[63] - copies[0] > second));
    }

    #[test]
    fn a_rest_of_any_length_does_not_hold_up_the_changes_after_it() {
        let rest = Duration::from_millis(50);
        for framerate in [1, 10, 60] {
            let period = period(framerate);
            let mut pace = Pace::new(framerate);
            let mut last = pace.due;
            pace.copied(last, false);
            for _ in 0..1000 {
                pace.rest_until(last + rest);
                // A stream at 1 fps does not send more often at rest.
                assert_eq!(pace.due - last, period.max(rest));
                last = pace.due;
                pace.copied(last, false);
            }
            pace.rest_until(last + rest);

            let change = last + Duration::from_millis(1);
            assert!(pace.allowed <= change);
            pace.copied(change, true);

            assert!(pace.allowed <= change + period, "{framerate} fps");
            assert!(pace.due <= change + period * 2, "{framerate} fps");
        }
    }

    #[test]
    fn a_new_frame_rate_ends_the_wait_of_the_old_one() {
        let mut pace = Pace::new(1);
        let start = pace.due;
        pace.copied(start, true);
        let Pace { allowed, due, .. } = pace;

        // A new bitrate comes with the same frame rate.
        let retarget = start + Duration::from_millis(5);
        pace.set_framerate(1, retarget);
        assert_eq!((pace.allowed, pace.due), (allowed, due));

        pace.set_framerate(60, retarget);
        assert_eq!(pace.allowed, retarget);
        assert_eq!(pace.due, retarget + super::period(60));
    }

    #[test]
    fn a_keyframe_between_two_changes_does_not_hold_up_the_second() {
        let mut pace = Pace::new(60);
        let first = pace.due;
        pace.copied(first, true);

        pace.restart(first + Duration::from_millis(4));

        let second = first + PERIOD;
        assert!(pace.allowed <= second && second < pace.due);
        pace.copied(second, true);
        assert!(pace.allowed <= second + PERIOD);
    }

    #[test]
    fn a_slot_gets_the_changes_before_it_at_once() {
        let mut pace = Pace::new(60);
        pace.copied(pace.due, true);
        let mut schedule = Schedule::default();
        let wanted = VideoSchedule {
            period_us: 8_000,
            shift_us: 0,
        };
        schedule.set(wanted, Instant::now());
        let slot = schedule.take(Instant::now()).unwrap();

        pace.set_slot(slot);
        let (from, until) = pace.window().unwrap();

        // The captures discard the changes until `from`, which has passed.
        assert!(from >= slot.at && from <= Instant::now());
        let end = slot.at + Duration::from_millis(2);
        assert_eq!(until, end.max(from));
    }

    #[test]
    fn a_fast_schedule_gets_no_more_copies_than_the_frame_rate_allows() {
        let length = Duration::from_secs(10);
        // Viewers at 120, 75, 60 and 50 Hz, and a capture at 60 fps.
        for (period_us, most) in [(8_333, 600), (13_333, 600), (16_667, 600), (20_000, 500)] {
            // The slots have passed, so no copy sleeps until they begin.
            let start = Instant::now() - length * 2;
            let mut pace = Pace::new(60);
            pace.next_slot = start;
            let mut schedule = Schedule::default();
            let shift_us = 0;
            schedule.set(
                VideoSchedule {
                    period_us,
                    shift_us,
                },
                start,
            );
            let mut copies = 0;
            let mut now = start;
            while now < start + length {
                let slot = schedule.take(now).unwrap();
                now = slot.at;
                pace.set_slot(slot);
                copies += u32::from(pace.window().is_some());
            }
            // The first copies can come early.
            assert!((most..=most + 2).contains(&copies), "{period_us}: {copies}");
        }
    }

    /// On displays faster than 60 Hz, keeping earlier damage while sleeping to
    /// `allowed` lets every intermediate step below `refresh_hz` hold its pace,
    /// and returning to discarding at `refresh_hz` still locks to each refresh.
    #[test]
    fn fast_displays_hold_every_intermediate_step_without_discarding_refreshes() {
        for refresh_hz in [75_u32, 90, 100, 120, 144, 165, 240] {
            let refresh = Duration::from_secs(1) / refresh_hz;
            let cap = refresh_hz.min(144) as i32;
            let mut fps = 60;
            loop {
                let keep_early = refresh_hz > 60 && refresh_hz > fps as u32;
                let mut pace = Pace::new(fps);
                let start = pace.due;
                let mut now = start;
                let mut next_refresh = start;
                let mut pending = false;
                let mut moving = 0_usize;
                let end = start + Duration::from_secs(1);
                while now < end {
                    if now < pace.allowed {
                        now = pace.allowed;
                        while next_refresh <= now {
                            pending = true;
                            next_refresh += refresh;
                        }
                        if !keep_early {
                            pending = false;
                        }
                    }
                    let changed = if pending {
                        pending = false;
                        true
                    } else if next_refresh < now.max(pace.due) {
                        now = now.max(next_refresh);
                        while next_refresh <= now {
                            next_refresh += refresh;
                        }
                        true
                    } else {
                        now = now.max(pace.due);
                        false
                    };
                    pace.copied(now, changed);
                    if now < end && changed {
                        moving += 1;
                    }
                    now += Duration::from_millis(2);
                }
                assert!(
                    moving as f64 >= f64::from(fps) * 0.95,
                    "{refresh_hz} Hz at {fps} fps delivered only {moving} moving copies"
                );
                if fps == cap {
                    break;
                }
                fps = (fps + 6).min(cap);
            }
        }
    }
}
