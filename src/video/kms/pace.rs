//! When to copy a screen that tells of its changes.

use std::time::{Duration, Instant};

/// When the stream copies the screen: once in each period of its frame rate,
/// and as soon in the period as the screen changes.
pub(super) struct Pace {
    /// The time from one copy to the next while nothing changes.
    period: Duration,
    /// From when on a change is copied at once. One that comes sooner after
    /// the last copy is left to the next copy, whenever that comes: a copy of
    /// its own would take the place of the one for the next refresh.
    pub(super) allowed: Instant,
    /// When the next copy is made without a change.
    pub(super) due: Instant,
}

impl Pace {
    pub(super) fn new(framerate: i32) -> Self {
        let now = Instant::now();
        Self {
            period: period(framerate),
            allowed: now,
            due: now,
        }
    }

    pub(super) fn set_framerate(&mut self, framerate: i32) {
        self.period = period(framerate);
    }

    /// Sets the times of the next copy, as one is made now, because the screen
    /// `changed` or because it was due.
    pub(super) fn copied(&mut self, now: Instant, changed: bool) {
        let Self { period, due, .. } = *self;
        if changed {
            // The next refresh is a period away. A copy without a change waits
            // an eighth longer, so that it does not keep the thread busy when
            // the refresh comes. `due` moves on by 31/32 of a period at least,
            // which keeps the stream within 1/32 of its frame rate.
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

    const PERIOD: Duration = Duration::from_micros(16_667);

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
}
