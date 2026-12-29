use super::video::{FrameRate, FPS};
use serde::Deserialize;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use str0m::format::{Codec, PayloadParams};

pub(super) const TICK: Duration = Duration::from_millis(100);
pub(super) const MAX_FPS: i32 = 144;
const FRESH: Duration = Duration::from_millis(300);
const CLEAN: Duration = Duration::from_millis(500);
const COOLDOWN: Duration = Duration::from_secs(30);
const STEP: i32 = 6;
const HEADROOM: f64 = 0.8;
const PRESSURE: f64 = 0.95;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Report {
    hz: u32,
    first_rtp: Option<u32>,
    last_rtp: Option<u32>,
    frames: u32,
    work_us: u64,
    misses: u64,
}

struct Sent {
    captured: Instant,
    sent_at: Instant,
    rtp: u32,
    pace: i32,
    work: Option<Duration>,
    bits: usize,
}

struct ViewerReport {
    captured: Instant,
    hz: u32,
    cost: f64,
}

#[derive(Default)]
struct Sample {
    time: Duration,
    sent: usize,
    submitted: usize,
}

impl Sample {
    fn paced(&self, fps: i32) -> bool {
        self.sent.min(self.submitted) as f64 >= self.time.as_secs_f64() * f64::from(fps) * 0.95
    }
}

pub(super) struct Rate {
    fps: i32,
    cap: i32,
    sent: VecDeque<Sent>,
    report: Option<ViewerReport>,
    reported_through: Option<Instant>,
    misses: u64,
    changed: Instant,
    next_sample: Instant,
    clean: Sample,
    until: Instant,
    last_twcc: Option<Instant>,
    bandwidth: Option<f64>,
    nacks: u64,
}

impl Rate {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            fps: FPS,
            cap: FPS,
            sent: VecDeque::new(),
            report: None,
            reported_through: None,
            misses: 0,
            changed: now,
            next_sample: now + TICK,
            clean: Sample::default(),
            until: now,
            last_twcc: None,
            bandwidth: None,
            nacks: 0,
        }
    }

    pub(super) fn capture(&mut self, now: Instant) {
        self.sent.clear();
        self.reported_through = None;
        self.withdraw(now);
    }

    pub(super) fn withdraw(&mut self, now: Instant) {
        self.report = None;
        self.change(FPS, now);
    }

    pub(super) fn limit(&mut self, source_hz: u32, encoder: i32, codec: i32) {
        self.cap = encoder
            .min(codec)
            .min(MAX_FPS)
            .min(source_hz.min(MAX_FPS as u32) as i32)
            .max(FPS);
    }

    pub(super) fn supported(&self) -> bool {
        self.cap > FPS
    }

    fn expire_sends(&mut self, now: Instant) {
        while self
            .sent
            .front()
            .is_some_and(|p| now.duration_since(p.sent_at) >= FRESH + TICK)
        {
            self.sent.pop_front();
        }
    }

    pub(super) fn sent(
        &mut self,
        now: Instant,
        captured: Instant,
        rtp: u32,
        pace: i32,
        work: Option<Duration>,
        bytes: usize,
    ) {
        self.expire_sends(now);
        self.sent.push_back(Sent {
            captured,
            sent_at: now,
            rtp,
            pace,
            work,
            bits: bytes * 8,
        });
    }

    pub(super) fn report(&mut self, report: Report, now: Instant) {
        if report.frames == 0 || report.hz <= FPS as u32 {
            self.withdraw(now);
            return;
        }
        if !self.supported() || report.misses < self.misses {
            return;
        }
        self.expire_sends(now);
        let (Some(first), Some(last)) = (report.first_rtp, report.last_rtp) else {
            return;
        };
        let Some((first, last)) = self.interval(first, last, report.frames, now) else {
            return;
        };
        let pace = first.pace;
        let previous = self.reported_through;
        let at = last.captured;
        let cost = report.work_us as f64 / f64::from(report.frames) / 1_000_000.0;
        let cap_changed = self.report.as_ref().is_some_and(|old| old.hz != report.hz);
        self.report = Some(ViewerReport {
            captured: at,
            hz: report.hz,
            cost,
        });
        self.reported_through = Some(at);
        if report.misses > self.misses {
            self.misses = report.misses;
            self.pressure(now, self.cost(now).unwrap_or_default());
            return;
        }

        let proposed = (self.fps + STEP).min(self.cap());
        let Some(start) = previous.filter(|&start| start >= self.changed && at - start < FRESH)
        else {
            self.clean = Sample::default();
            return;
        };
        let pictures = self
            .sent
            .iter()
            .filter(|p| p.captured > start && p.captured <= at && p.pace == self.fps);
        let (sent, work, bits) = motion(pictures);
        let cost = self.measured_cost(now, sent, work, bits, cost);
        if cap_changed
            || now < self.until
            || self.fps >= proposed
            || pace != self.fps
            || sent == 0
            || cost.is_none_or(|cost| cost >= HEADROOM / f64::from(proposed))
        {
            self.clean = Sample::default();
            return;
        }
        self.clean.time += at - start;
        self.clean.sent += sent;
        self.clean.submitted += sent.min(report.frames as usize);
    }

    fn interval(&self, first: u32, last: u32, frames: u32, now: Instant) -> Option<(&Sent, &Sent)> {
        let first = self.sent.iter().position(|p| p.rtp == first)?;
        let last = self.sent.iter().position(|p| p.rtp == last)?;
        if first > last || frames as usize > last - first + 1 {
            return None;
        }
        let first = &self.sent[first];
        let last = &self.sent[last];
        (last.captured >= first.captured
            && now.duration_since(last.captured) < FRESH
            && self.reported_through.is_none_or(|end| first.captured > end))
        .then_some((first, last))
    }

    pub(super) fn feedback(&mut self, at: Instant) {
        self.last_twcc = Some(at);
    }

    pub(super) fn estimate(&mut self, estimate: f64, initial: f64) {
        if self.bandwidth.is_some() || estimate != initial {
            self.bandwidth = Some(estimate);
        }
    }

    pub(super) fn egress(&mut self, nacks: u64, lost: bool, now: Instant) {
        let new_nack = nacks > self.nacks;
        self.nacks = nacks;
        if lost || new_nack {
            self.network_pressure(now);
        }
    }

    pub(super) fn network_pressure(&mut self, now: Instant) {
        self.pressure(now, self.cost(now).unwrap_or_default());
    }

    fn change(&mut self, fps: i32, now: Instant) {
        self.fps = fps;
        self.changed = now;
        self.clean = Sample::default();
        self.next_sample = now + TICK;
    }

    fn pressure(&mut self, now: Instant, cost: f64) {
        let fps = if now < self.until {
            FPS
        } else {
            (self.fps - STEP).min(cost.recip() as i32).max(FPS)
        };
        self.until = now + COOLDOWN;
        self.change(fps, now);
    }

    fn cap(&self) -> i32 {
        self.report
            .as_ref()
            .map_or(FPS, |r| self.cap.min(r.hz.min(MAX_FPS as u32) as i32))
    }

    fn measured_cost(
        &self,
        now: Instant,
        count: usize,
        work: Duration,
        bits: usize,
        viewer: f64,
    ) -> Option<f64> {
        let bandwidth = self.bandwidth.filter(|_| {
            self.last_twcc
                .is_some_and(|at| now.duration_since(at) < FRESH)
        })?;
        (count != 0).then(|| {
            let count = count as f64;
            let network = bits as f64 / count / (bandwidth * 0.7);
            (work.as_secs_f64() / count).max(viewer).max(network)
        })
    }

    fn cost(&self, now: Instant) -> Option<f64> {
        let viewer = self.report.as_ref()?.cost;
        let (count, work, bits) = motion(
            self.sent
                .iter()
                .filter(|p| now.duration_since(p.sent_at) < TICK),
        );
        self.measured_cost(now, count, work, bits, viewer)
    }

    pub(super) fn order(&mut self, now: Instant, queue_seconds: f64) -> Option<FrameRate> {
        if !self.supported() && self.report.is_some() {
            self.withdraw(now);
        }
        if let Some(report) = &self.report {
            if now.duration_since(report.captured) >= FRESH {
                if self.moving(now) {
                    self.until = now + COOLDOWN;
                }
                self.withdraw(now);
            } else if self.fps > self.cap() {
                self.change(self.cap(), now);
            }
        }
        let queued = queue_seconds > 1.0 / f64::from(self.fps);
        let queue_pressure = queued && self.bandwidth.is_some();
        if self.report.is_none() {
            if queue_pressure && now >= self.next_sample {
                self.pressure(now, 0.0);
            }
            return Some(FrameRate::Baseline);
        }

        let moving = self.moving(now);
        let stale_twcc = self
            .last_twcc
            .is_none_or(|at| now.duration_since(at) >= FRESH);
        if now >= self.next_sample {
            self.sample(now, queue_pressure, moving, stale_twcc);
        }
        if stale_twcc && self.fps > FPS {
            if moving {
                self.until = now + COOLDOWN;
            }
            self.change(FPS, now);
        }
        (self.fps == FPS || !queued).then_some(FrameRate::Adapted(self.fps))
    }

    fn sample(&mut self, now: Instant, queue_pressure: bool, moving: bool, stale_twcc: bool) {
        self.next_sample = now + TICK;
        let cost = self.cost(now);
        if queue_pressure
            || (stale_twcc && moving)
            || cost.is_some_and(|cost| cost > PRESSURE / f64::from(self.fps))
        {
            self.pressure(now, cost.unwrap_or_default());
        } else if !moving {
            self.change(FPS, now);
        } else if self.clean.time >= CLEAN {
            let proposed = (self.fps + STEP).min(self.cap());
            if !self.clean.paced(self.fps) {
                self.clean = Sample::default();
            } else if now >= self.until
                && self.fps < proposed
                && cost.is_some_and(|cost| cost < HEADROOM / f64::from(proposed))
            {
                self.change(proposed, now);
            }
        }
    }

    fn moving(&self, now: Instant) -> bool {
        self.sent
            .iter()
            .rev()
            .take_while(|p| now.duration_since(p.sent_at) < FRESH)
            .any(|p| p.work.is_some())
    }
}

fn motion<'a>(pictures: impl Iterator<Item = &'a Sent>) -> (usize, Duration, usize) {
    pictures
        .filter_map(|p| Some((p.work?, p.bits)))
        .fold((0, Duration::ZERO, 0), |(n, work, bits), (w, b)| {
            (n + 1, work + w, bits + b)
        })
}

pub(super) fn codec_limit(
    agreed: &PayloadParams,
    offered: &[PayloadParams],
    size: (usize, usize),
) -> i32 {
    // str0m keeps the local H.264 level even when the viewer offered a lower one.
    offered
        .iter()
        .find(|p| p.pt() == agreed.pt())
        .map_or(FPS, |remote| {
            level_limit(agreed, size).min(level_limit(remote, size))
        })
}

fn level_limit(payload: &PayloadParams, (width, height): (usize, usize)) -> i32 {
    let spec = payload.spec();
    let fps = match spec.codec {
        Codec::H264 => {
            // Maximum macroblocks per second for H.264 levels 3.0 through 6.2.
            let blocks = match spec.format.profile_level_id.unwrap_or(0) & 0xff {
                30 => 40_500,
                31 => 108_000,
                32 => 216_000,
                40 | 41 => 245_760,
                42 => 522_240,
                50 => 589_824,
                51 => 983_040,
                52 => 2_073_600,
                60 => 4_177_920,
                61 => 8_355_840,
                62 => 16_711_680,
                _ => 0,
            };
            blocks / (width.div_ceil(16) * height.div_ceil(16))
        }
        Codec::H265 => {
            // Maximum luma samples per second for H.265 levels 3.0 through 6.2.
            let samples = match spec
                .format
                .h265_profile_tier_level
                .map(|level| level.level_id())
            {
                Some(90) => 16_588_800,
                Some(93) => 33_177_600,
                Some(120) => 66_846_720,
                Some(123) => 133_693_440,
                Some(150) => 267_386_880,
                Some(153) => 534_773_760,
                Some(156) => 1_069_547_520,
                Some(180) => 1_069_547_520,
                Some(183) => 2_139_095_040_u64,
                Some(186) => 4_278_190_080,
                _ => 0,
            };
            (samples / (width as u64 * height as u64)) as usize
        }
        _ => 0,
    };
    (fps.min(MAX_FPS as usize) as i32).max(FPS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use str0m::media::{Frequency, MediaTime};

    struct Screen {
        rate: Rate,
        start: Instant,
        ms: u64,
        next: Duration,
        remote: u32,
        work: Duration,
        viewer_work: Duration,
        bytes: usize,
        bandwidth: f64,
        feedback: bool,
        moving: bool,
        fails_at: i32,
        decoder_limit: i32,
        decoder_credit: i32,
        misses: u64,
        pending: Vec<u32>,
        trace: Vec<(u64, FrameRate)>,
    }

    impl Screen {
        fn new(source: u32, remote: u32) -> Self {
            let start = Instant::now();
            let mut rate = Rate::new(start);
            rate.limit(source, MAX_FPS, MAX_FPS);
            Self {
                rate,
                start,
                ms: 0,
                next: Duration::ZERO,
                remote,
                work: Duration::from_millis(2),
                viewer_work: Duration::from_millis(2),
                bytes: 5_000,
                bandwidth: 80_000_000.0,
                feedback: true,
                moving: true,
                fails_at: MAX_FPS + 1,
                decoder_limit: MAX_FPS,
                decoder_credit: 0,
                misses: 0,
                pending: Vec::new(),
                trace: Vec::new(),
            }
        }

        fn advance(&mut self, millis: u64) {
            for _ in 0..millis {
                let elapsed = Duration::from_millis(self.ms);
                let now = self.start + elapsed;
                if self.ms.is_multiple_of(100) {
                    self.report(now);
                }
                if let Some(ordered) = self.rate.order(now, 0.0).filter(|_| elapsed >= self.next) {
                    let fps = ordered.fps();
                    if self.moving || self.ms.is_multiple_of(250) {
                        self.capture(now, ordered);
                    }
                    self.next += Duration::from_secs(1) / fps as u32;
                }
                self.ms += 1;
            }
        }

        fn capture(&mut self, now: Instant, ordered: FrameRate) {
            let fps = ordered.fps();
            // Start immediately before an RTP wrap.
            let rtp = (u32::MAX - 2_500).wrapping_add(self.ms as u32 * 90);
            self.trace.push((self.ms, ordered));
            self.rate.sent(
                now,
                now,
                rtp,
                fps,
                self.moving.then_some(self.work),
                self.bytes,
            );
            if fps >= self.fails_at {
                self.decoder_credit += self.decoder_limit;
                if self.decoder_credit < fps {
                    self.misses += 1;
                    return;
                }
                self.decoder_credit -= fps;
            }
            self.pending.push(rtp);
        }

        fn report(&mut self, now: Instant) {
            if self.feedback {
                self.rate.feedback(now);
                self.rate.estimate(self.bandwidth, 10_000_000.0);
            }
            if self.remote != 0 {
                let mut report = report(&self.pending, self.remote);
                report.misses = self.misses;
                report.work_us = self.viewer_work.as_micros() as u64 * u64::from(report.frames);
                self.rate.report(report, now);
            }
            self.pending.clear();
        }
    }

    fn report(rtp: &[u32], hz: u32) -> Report {
        Report {
            hz,
            first_rtp: rtp.first().copied(),
            last_rtp: rtp.last().copied(),
            frames: rtp.len() as u32,
            work_us: rtp.len() as u64 * 2_000,
            misses: 0,
        }
    }

    #[test]
    fn baseline_order_traces_are_identical() {
        let baseline = |source, remote| {
            let mut screen = Screen::new(source, remote);
            screen.advance(8_000);
            screen.trace
        };
        let normal = baseline(60, 60);
        for (source, remote) in [(144, 60), (60, 144), (0, 144), (144, 0)] {
            assert_eq!(baseline(source, remote), normal, "{source}/{remote}");
        }
    }

    #[test]
    fn clean_motion_reaches_the_slower_display() {
        for remote in [120, 144] {
            let mut screen = Screen::new(144, remote);
            screen.advance(15_000);
            assert_eq!(screen.rate.fps, remote as i32);
            assert!(screen.rate.sent.len() <= 60);
            assert_eq!(
                screen.trace.iter().filter(|(at, _)| *at >= 14_000).count(),
                remote as usize
            );
        }
    }

    #[test]
    fn motion_cost_and_network_pressure_cut_the_rate() {
        let mut screen = Screen::new(144, 144);
        screen.advance(15_000);
        screen.work = Duration::from_millis(12);
        screen.advance(200);
        assert!(screen.rate.fps <= 83);
        screen.advance(200);
        assert_eq!(screen.rate.fps, FPS);

        let mut screen = Screen::new(144, 144);
        screen.advance(15_000);
        screen.viewer_work = Duration::from_millis(25);
        screen.advance(200);
        assert_eq!(screen.rate.fps, FPS);

        let mut screen = Screen::new(144, 144);
        screen.advance(15_000);
        screen.bandwidth = 2_000_000.0;
        screen.advance(200);
        assert_eq!(screen.rate.fps, FPS);

        let mut screen = Screen::new(144, 144);
        screen.advance(15_000);
        let now = screen.start + Duration::from_millis(screen.ms);
        screen.rate.next_sample = now + TICK;
        assert_eq!(screen.rate.order(now, 0.010), None);
        screen.rate.egress(1, false, now);
        assert_eq!(screen.rate.fps, 138);
        screen.rate.egress(1, true, now);
        assert_eq!(screen.rate.fps, FPS);
    }

    #[test]
    fn slow_work_counts_when_the_picture_finishes() {
        let start = Instant::now();
        let mut rate = Rate::new(start);
        rate.limit(144, 144, 144);
        rate.estimate(20_000_000.0, 10_000_000.0);
        rate.sent(start, start, 1, FPS, Some(Duration::from_millis(2)), 800);
        rate.report(report(&[1], 144), start);
        rate.fps = 120;

        let taken = start + Duration::from_millis(5);
        let done = taken + Duration::from_millis(150);
        rate.feedback(done);
        rate.sent(done, taken, 451, 120, Some(done - taken), 800);
        assert_eq!(rate.order(done, 0.0), Some(FrameRate::Adapted(FPS)));
    }

    #[test]
    fn idle_feedback_loss_and_monitor_moves_take_effect_before_another_extra() {
        let mut screen = Screen::new(144, 144);
        screen.advance(15_000);
        assert_eq!(screen.rate.fps, 144);
        screen.remote = 75;
        screen.advance(101);
        assert_eq!(screen.rate.fps, 75);
        screen.moving = false;
        screen.advance(500);
        assert_eq!(screen.rate.fps, FPS);
        screen.advance(10_000);
        assert_eq!(screen.rate.fps, FPS);

        screen.moving = true;
        screen.remote = 144;
        screen.advance(15_000);
        assert_eq!(screen.rate.fps, 144);
        screen.feedback = false;
        screen.advance(301);
        assert_eq!(screen.rate.fps, FPS);
        screen.feedback = true;
        screen.advance(29_000);
        assert_eq!(screen.rate.fps, FPS);
    }

    #[test]
    fn delayed_reports_are_checked_against_capture_time_across_wraps_and_capture_changes() {
        let start = Instant::now();
        let mut rate = Rate::new(start);
        rate.limit(144, 144, 144);
        let work = Some(Duration::from_millis(2));
        let wire = |us| {
            MediaTime::from_micros(us)
                .rebase(Frequency::NINETY_KHZ)
                .numer() as u32
        };
        let before = wire(47_721_850_000);
        let after = wire(47_721_870_000);
        assert!(before > after);
        rate.sent(start, start, before, FPS, work, 800);
        let second = start + Duration::from_millis(20);
        rate.sent(second, second, after, FPS, work, 800);
        // Freshness depends on the last picture's capture time, not the first.
        rate.report(
            report(&[before, after], 144),
            start + Duration::from_millis(320),
        );
        assert!(rate.report.is_none());
        rate.report(
            report(&[before, after], 144),
            start + Duration::from_millis(300),
        );
        assert!(rate.report.is_some());
        rate.fps = 66;
        rate.last_twcc = Some(start + Duration::from_millis(305));
        assert_eq!(
            rate.order(start + Duration::from_millis(319), 0.0),
            Some(FrameRate::Adapted(66))
        );
        assert_eq!(
            rate.order(start + Duration::from_millis(320), 0.0),
            Some(FrameRate::Baseline)
        );
        let new = start + Duration::from_millis(321);
        rate.capture(new);
        rate.sent(new, new, after + 1800, FPS, work, 800);
        rate.report(report(&[after], 144), new);
        assert!(rate.report.is_none());
        rate.report(report(&[after + 1800], 144), new);
        assert!(rate.report.is_some());
        rate.report(report(&[after + 1800], 144), new + TICK);
        assert_eq!(rate.reported_through, Some(new));
    }

    #[test]
    fn idle_stale_twcc_initial_queue_and_cooldown_do_not_corrupt_rate_state() {
        let start = Instant::now();
        let mut rate = Rate::new(start);
        rate.limit(144, 144, 144);
        let work = Some(Duration::from_millis(2));

        // Queue depth computed against the unmeasured initial estimate must not
        // start a cooldown.
        assert_eq!(rate.order(start + TICK, 0.2), Some(FrameRate::Baseline));
        assert_eq!(rate.until, start);

        // Reversed capture timestamps within an interval are rejected.
        let t1 = start + Duration::from_millis(200);
        rate.sent(t1, t1, 10, FPS, work, 800);
        rate.sent(
            t1 + Duration::from_millis(5),
            t1 - Duration::from_millis(5),
            20,
            FPS,
            work,
            800,
        );
        rate.report(report(&[10, 20], 144), t1 + Duration::from_millis(10));
        assert!(rate.report.is_none());

        // Stale TWCC after motion already stopped drops to baseline without a
        // 30-second cooldown.
        let t2 = start + Duration::from_secs(1);
        rate.estimate(80_000_000.0, 10_000_000.0);
        rate.feedback(t2);
        rate.sent(t2, t2, 100, 120, work, 800);
        rate.sent(
            t2 + Duration::from_millis(250),
            t2 + Duration::from_millis(250),
            200,
            120,
            None,
            800,
        );
        rate.report(report(&[200], 144), t2 + Duration::from_millis(260));
        rate.fps = 120;
        rate.next_sample = t2 + Duration::from_millis(400);
        let idle = t2 + Duration::from_millis(310);
        assert_eq!(rate.order(idle, 0.0), Some(FrameRate::Adapted(FPS)));
        assert_eq!(rate.until, start);

        // Reports during cooldown do not accumulate into the clean window.
        let cool = start + Duration::from_secs(2);
        rate.pressure(cool, 0.0);
        let mut rtp = 1_000;
        for step in 1..=10 {
            let at = cool + TICK * step;
            rate.feedback(at);
            let mut batch = Vec::new();
            for frame in 0..6 {
                let cap = at - TICK + Duration::from_millis(16 * frame);
                rtp += 1_500;
                rate.sent(cap, cap, rtp, FPS, work, 800);
                batch.push(rtp);
            }
            rate.report(report(&batch, 144), at);
        }
        assert_eq!(rate.clean.time, Duration::ZERO);
    }

    #[test]
    fn failed_steps_are_spaced_thirty_seconds_apart_and_can_recover() {
        for (limit, refused, cap) in [(120, 126, 144), (80, 90, 90), (62, 65, 65)] {
            let mut screen = Screen::new(144, cap);
            // The decoder drops enough submissions to deliver only its limit at
            // the failed pace. A miss is cumulative even if the viewer coalesces.
            screen.fails_at = refused;
            screen.decoder_limit = limit;
            screen.advance(600_000);
            let mut starts = Vec::new();
            for pair in screen.trace.windows(2) {
                let [(_, before), (at, after)] = *pair else {
                    continue;
                };
                if before.fps() < refused && after.fps() == refused {
                    starts.push(at);
                }
            }
            assert!(starts.len() >= 18, "{limit}: {starts:?}");
            assert!(starts.windows(2).all(|pair| pair[1] - pair[0] >= 30_000));
            screen.fails_at = MAX_FPS + 1;
            screen.advance(40_000);
            assert_eq!(screen.rate.fps, cap as i32);
        }
    }
}
