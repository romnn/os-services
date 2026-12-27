//! Keeps the bitrate of the encoder at what the KVM passes on to its viewer.
//!
//! The KVM holds a few pictures for its viewer. When less leaves it than the
//! sender writes, they fill up, and every picture is late by what waits before
//! it. The KVM does not tell, but the sender can notice: a full KVM reads
//! nothing, so each write waits until a picture has left.

use std::time::{Duration, Instant};

/// How long the writes wait in all before the bitrate goes down. By then most of
/// the pictures from before the last change have left the KVM.
const FULL: Duration = Duration::from_millis(500);
/// How much passes without that before the sender tries a higher bitrate, as
/// the time that it takes at the present one. A screen at rest sends little,
/// and does not show whether more would pass.
const RETRY_SECONDS: usize = 10;
/// The lowest bitrate, as a share of the target. Less makes text hard to read,
/// also long after the motion that needed it.
const LEAST_SHARE: u32 = 4;

pub struct Backpressure {
    /// The bitrate that the KVM asks for.
    target_kbps: u32,
    /// The bitrate of the encoder.
    kbps: u32,
    /// How much more of the time the writes took than USB needs.
    waited: Duration,
    /// What was written since the last change.
    bytes: usize,
    /// When the last write ended.
    written: Instant,
}

impl Backpressure {
    pub fn new(target_kbps: u32) -> Self {
        Self {
            target_kbps,
            kbps: target_kbps,
            waited: Duration::ZERO,
            bytes: 0,
            written: Instant::now(),
        }
    }

    /// The bitrate for an encoder that opens again.
    #[cfg(any(target_os = "linux", test))]
    pub fn kbps(&self) -> u32 {
        self.kbps
    }

    /// Takes note of a picture whose write `took` this long until `now`.
    /// Returns the new bitrate when it changes.
    pub fn wrote(&mut self, bytes: usize, took: Duration, now: Instant) -> Option<u32> {
        let round = now.saturating_duration_since(self.written);
        self.written = now;
        self.bytes += bytes;
        // USB takes far less than a quarter of the time from one picture to the
        // next, also on a busy computer.
        self.waited = (self.waited + took).saturating_sub(round / 4);
        let kbps = if self.waited >= FULL {
            (self.kbps / 2).max(self.target_kbps / LEAST_SHARE)
        } else if self.bytes >= self.kbps as usize * 125 * RETRY_SECONDS {
            self.kbps * 6 / 5
        } else {
            return None;
        };
        let kbps = kbps.min(self.target_kbps);
        let changes = kbps != self.kbps;
        (self.kbps, self.waited, self.bytes) = (kbps, Duration::ZERO, 0);
        if changes {
            let target = self.target_kbps;
            eprintln!("the bitrate follows the KVM: {kbps} of {target} kbit/s");
        }
        changes.then_some(kbps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: Duration = Duration::from_micros(16_667);

    /// Sends full pictures for a minute, 60 a second at most, to a KVM that
    /// holds eight of them and passes on `path_kbps`. Returns how old each one
    /// is when it has passed.
    fn send(rule: &mut Backpressure, path_kbps: u32) -> Vec<Duration> {
        let start = rule.written;
        let mut now = start;
        let mut passed: Vec<Instant> = Vec::new();
        let mut ages = Vec::new();
        while now < start + Duration::from_secs(60) {
            let captured = now;
            let bytes = rule.kbps() as usize * 125 / 60;
            now += Duration::from_millis(6); // encoding
            let encoded = now;
            if let Some(eighth) = passed.len().checked_sub(8) {
                now = now.max(passed[eighth]);
            }
            now += Duration::from_millis(1); // USB
            rule.wrote(bytes, now - encoded, now);
            let takes = Duration::from_micros(bytes as u64 * 8_000 / u64::from(path_kbps));
            let has_passed = passed.last().map_or(now, |&last| last.max(now)) + takes;
            passed.push(has_passed);
            ages.push(has_passed - captured);
            now = now.max(captured + FRAME);
        }
        ages
    }

    #[test]
    fn pictures_stay_current_on_a_path_that_takes_less_than_the_target() {
        for path_kbps in [4_000, 8_000] {
            let mut rule = Backpressure::new(12_000);
            let mut ages = send(&mut rule, path_kbps);
            ages.sort_unstable();
            assert!(ages[ages.len() / 2] < 2 * FRAME, "{path_kbps}: {ages:?}");
            assert!(rule.kbps() >= path_kbps / 2, "{path_kbps}: {}", rule.kbps());
        }
    }

    #[test]
    fn a_path_that_takes_the_target_gets_it() {
        let mut rule = Backpressure::new(12_000);
        send(&mut rule, 4_000);
        send(&mut rule, 13_000);
        send(&mut rule, 13_000);
        assert_eq!(rule.kbps(), 12_000);

        let ages = send(&mut rule, 13_000);
        assert_eq!(rule.kbps(), 12_000);
        assert!(ages.iter().all(|&age| age < 2 * FRAME));
    }

    #[test]
    fn a_kvm_that_stops_for_a_moment_changes_nothing() {
        let mut rule = Backpressure::new(12_000);
        let mut now = rule.written;
        for _ in 0..20 {
            now += Duration::from_millis(600);
            rule.wrote(25_000, Duration::from_millis(590), now);
            for _ in 0..3 * 60 {
                now += FRAME;
                rule.wrote(25_000, Duration::from_millis(1), now);
            }
            assert_eq!(rule.kbps(), 12_000);
        }
    }

    #[test]
    fn a_screen_at_rest_leaves_the_bitrate_as_it_is() {
        let mut rule = Backpressure::new(12_000);
        let mut now = rule.written;
        while rule.kbps() == 12_000 {
            now += Duration::from_millis(50);
            rule.wrote(25_000, Duration::from_millis(40), now);
        }
        for _ in 0..60 * 60 {
            now += FRAME;
            assert_eq!(rule.wrote(500, Duration::from_millis(1), now), None);
        }
        assert_eq!(rule.kbps(), 6_000);
    }
}
