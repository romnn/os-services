//! Keeps the bitrate of the encoder at what the KVM passes on to its viewer.
//!
//! The KVM holds a few pictures for its viewer. When less leaves it than the
//! sender writes, they fill up, and every picture is late by what waits before
//! it. The KVM does not tell, but the sender can notice: a full KVM reads
//! nothing, so each write waits until a picture has left.

use super::QualityTarget;
use std::time::{Duration, Instant};

/// The pressure at which the bitrate goes down.
const FULL: Duration = Duration::from_millis(500);
/// A write is quick when it takes less than this part of the time since the last
/// one. While the KVM has room, the writes take 3 to 8 % of all time, also on a
/// busy computer, and 30 to 90 % once it is full.
const QUICK_PART: u32 = 4;
/// The most pressure that one write adds. A KVM can stop for a moment for
/// reasons of its own, so only several slow writes show that it is full.
const MOST_OF_A_WRITE: Duration = Duration::from_millis(50);
/// How much passes without pressure before the sender tries a higher bitrate,
/// as the time that it takes at the present one. A screen at rest sends little,
/// and does not show whether more would pass.
const RETRY_SECONDS: usize = 10;
/// The lowest bitrate is this part of the default, or of what the KVM asks for
/// when that is less. A lower one makes text hard to read, also long after the
/// motion that needed it.
const LEAST_PART: u32 = 4;

pub struct Backpressure {
    default_kbps: u32,
    /// What the KVM asks for.
    asked: QualityTarget,
    /// The bitrate that passes, as far as the sender knows. `asked` limits it.
    kbps: u32,
    /// How much longer than quick the writes took at this bitrate, less what they
    /// were quicker since.
    pressure: Duration,
    /// What was written without pressure since the last change.
    passed: usize,
    /// When the last write ended.
    written: Instant,
}

impl Backpressure {
    pub fn new(asked: QualityTarget, default_kbps: u32) -> Self {
        Self {
            default_kbps,
            asked,
            kbps: asked.effective_kbps(default_kbps),
            pressure: Duration::ZERO,
            passed: 0,
            written: Instant::now(),
        }
    }

    /// Takes what the KVM asks for now. A bitrate below that stays: the path to
    /// the viewer is the same.
    pub fn ask(&mut self, asked: QualityTarget) {
        let limited = self.limited();
        self.asked = asked;
        self.kbps = if limited {
            self.kbps.clamp(self.least_kbps(), self.most_kbps())
        } else {
            self.most_kbps()
        };
    }

    /// What the encoder gets.
    pub fn quality(&self) -> QualityTarget {
        let kbps = if self.limited() {
            Some(self.kbps)
        } else {
            self.asked.kbps
        };
        QualityTarget { kbps, ..self.asked }
    }

    /// Takes note of a picture whose write `took` this long until `now`. True
    /// when the encoder needs another bitrate.
    pub fn wrote(&mut self, bytes: usize, took: Duration, now: Instant) -> bool {
        let since_last = now.saturating_duration_since(self.written);
        self.written = now;
        let quick = since_last / QUICK_PART;
        if let Some(waited) = took.checked_sub(quick) {
            self.pressure = FULL.min(self.pressure + waited.min(MOST_OF_A_WRITE));
        } else {
            self.pressure = self.pressure.saturating_sub(quick - took);
        }
        if self.pressure.is_zero() {
            self.passed += bytes;
        }
        let kbps = if self.pressure == FULL {
            (self.kbps / 2).max(self.least_kbps())
        } else if self.passed >= self.kbps as usize * 125 * RETRY_SECONDS {
            (self.kbps * 6 / 5).min(self.most_kbps())
        } else {
            return false;
        };
        self.passed = 0;
        if kbps == self.kbps {
            return false;
        }
        self.kbps = kbps;
        self.pressure = Duration::ZERO;
        true
    }

    fn limited(&self) -> bool {
        self.kbps < self.most_kbps()
    }

    fn most_kbps(&self) -> u32 {
        self.asked.effective_kbps(self.default_kbps)
    }

    fn least_kbps(&self) -> u32 {
        self.most_kbps().min(self.default_kbps) / LEAST_PART
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_micros(16_667);
    const USB: Duration = Duration::from_millis(1);
    const MINUTE: Duration = Duration::from_secs(60);

    fn quality(kbps: u32) -> QualityTarget {
        QualityTarget {
            kbps: Some(kbps),
            max_fps: Some(60),
        }
    }

    /// A sender with an encoder that gives each picture its share of the
    /// bitrate, and a KVM that holds eight pictures and passes on `path_kbps`.
    struct Session {
        rule: Backpressure,
        encoding: Duration,
        path_kbps: u32,
        now: Instant,
        /// When each picture had passed.
        passed: Vec<Instant>,
        /// How often the bitrate went down.
        cuts: usize,
    }

    impl Session {
        fn new(encoding_ms: u64, path_kbps: u32) -> Self {
            let rule = Backpressure::new(quality(12_000), 9_600);
            Self {
                now: rule.written,
                rule,
                encoding: Duration::from_millis(encoding_ms),
                path_kbps,
                passed: Vec::new(),
                cuts: 0,
            }
        }

        /// Sends a picture whose write takes `more` than USB and the queue
        /// need. Returns how old it is when it has passed.
        fn picture(&mut self, more: Duration) -> Duration {
            let captured = self.now;
            let kbps = self.rule.kbps;
            let bytes = kbps as usize * 125 / 60;
            let encoded = captured + self.encoding;
            let room = self.passed.iter().rev().nth(7).copied();
            let written = encoded.max(room.unwrap_or(encoded)) + USB + more;
            self.rule.wrote(bytes, written - encoded, written);
            self.cuts += usize::from(self.rule.kbps < kbps);
            let takes = Duration::from_micros(bytes as u64 * 8_000 / u64::from(self.path_kbps));
            let begins = self
                .passed
                .last()
                .map_or(written, |&last| last.max(written));
            self.passed.push(begins + takes);
            self.now = written.max(captured + FRAME);
            begins + takes - captured
        }

        /// Sends for this long. Returns the median age of the pictures.
        fn run(&mut self, time: Duration) -> Duration {
            let end = self.now + time;
            let mut ages = Vec::new();
            while self.now < end {
                ages.push(self.picture(Duration::ZERO));
            }
            ages.sort_unstable();
            ages[ages.len() / 2]
        }
    }

    #[test]
    fn pictures_stay_current_on_a_path_that_takes_less_than_the_target() {
        for encoding_ms in [6, 18] {
            for path_kbps in [4_000, 8_000] {
                let mut session = Session::new(encoding_ms, path_kbps);
                let age = session.run(MINUTE);
                assert!(age < 3 * FRAME, "{encoding_ms} ms, {path_kbps}: {age:?}");
                assert!(session.rule.kbps > path_kbps / 2);
            }
        }
    }

    #[test]
    fn another_target_does_not_undo_what_the_sender_found_out() {
        let mut session = Session::new(6, 4_000);
        session.run(MINUTE);
        let mut ages = Vec::new();
        for target in [11_000, 12_000].repeat(15) {
            let kbps = session.rule.kbps;
            session.rule.ask(quality(target));
            assert_eq!(session.rule.kbps, kbps);
            ages.push(session.run(Duration::from_secs(2)));
        }
        ages.sort_unstable();
        assert!(ages[ages.len() / 2] < 2 * FRAME, "{ages:?}");

        session.rule.ask(quality(2_000));
        assert_eq!(session.rule.quality(), quality(2_000));
    }

    #[test]
    fn a_path_that_takes_the_target_keeps_it() {
        let mut session = Session::new(6, 13_000);
        for picture in 0..10 * 60 * 60 {
            // On a busy computer, each fourth write takes longer.
            let busy = Duration::from_millis(if picture % 4 == 0 { 9 } else { 0 });
            session.picture(busy);
        }
        assert_eq!(session.cuts, 0);
        assert_eq!(session.rule.kbps, 12_000);
    }

    #[test]
    fn a_kvm_that_stops_for_a_moment_costs_no_quality() {
        let mut session = Session::new(6, 13_000);
        for _ in 0..10 {
            session.picture(Duration::from_millis(700));
            session.run(Duration::from_secs(1));
        }
        assert_eq!(session.cuts, 0);
    }

    #[test]
    fn a_path_that_gets_better_is_used_again() {
        let mut session = Session::new(6, 4_000);
        session.run(MINUTE);
        assert!(session.rule.kbps < 5_000);

        session.path_kbps = 13_000;
        session.run(3 * MINUTE);
        assert_eq!(session.rule.kbps, 12_000);
    }

    #[test]
    fn a_screen_at_rest_leaves_the_bitrate_as_it_is() {
        let mut session = Session::new(6, 4_000);
        while session.cuts == 0 {
            session.picture(Duration::ZERO);
        }
        for _ in 0..60 * 60 {
            session.now += FRAME;
            assert!(!session.rule.wrote(500, USB, session.now));
        }
    }

    #[test]
    fn the_least_bitrate_does_not_grow_with_a_large_target() {
        let mut session = Session::new(6, 1_000);
        session.rule.ask(quality(38_400));
        session.run(MINUTE);
        assert_eq!(session.rule.kbps, 2_400);
    }
}
