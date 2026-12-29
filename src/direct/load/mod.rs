//! How busy the processor of this computer is, for a viewer that shows it.
//!
//! Each reading covers all cores together. Windows can supply times for only one
//! processor group, so a computer with several gives no reading.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;
#[cfg(all(test, windows))]
pub(super) use windows::one_group;

use mio::Waker;
use serde_json::Value;
use std::{
    io,
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const PERIOD: Duration = Duration::from_secs(1);

/// The time that all cores spent since the computer started, in ticks of the system.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Times {
    /// Doing something.
    busy: u64,
    all: u64,
}

impl Times {
    /// The share that was busy since `before`, from 0 to 1. None when the times do not
    /// go on from there, as when a counter began again.
    fn share_since(self, before: Self) -> Option<f64> {
        let busy = self.busy.checked_sub(before.busy)?;
        let all = self.all.checked_sub(before.all)?;
        (busy <= all && all > 0).then(|| busy as f64 / all as f64)
    }
}

struct Sample {
    at: Instant,
    share: Option<f64>,
}

/// The viewer asks for one reading at a time. Dropping the sender stops the
/// sampling thread when the viewer leaves.
#[derive(Default)]
pub struct Load {
    viewer: Option<mpsc::Sender<()>>,
    latest: Arc<Mutex<Option<Sample>>>,
    requested: Option<(Value, Instant)>,
}

impl Load {
    /// A new call replaces one that timed out on its way here.
    pub fn request(&mut self, id: Value, waker: &Arc<Waker>) -> io::Result<()> {
        if self.viewer.is_none() {
            self.viewer = Some(self.watch(Arc::clone(waker))?);
        }
        self.requested = Some((id, Instant::now()));
        Ok(())
    }

    fn watch(&self, waker: Arc<Waker>) -> io::Result<mpsc::Sender<()>> {
        let (viewer, gone) = mpsc::channel();
        let sample = Arc::clone(&self.latest);
        thread::Builder::new().spawn(move || {
            let mut before = platform::times();
            while gone.recv_timeout(PERIOD) == Err(mpsc::RecvTimeoutError::Timeout) {
                let at = Instant::now();
                let now = platform::times();
                let share = now
                    .zip(before)
                    .and_then(|(now, before)| now.share_since(before));
                before = now;
                *sample.lock().unwrap() = Some(Sample { at, share });
                let _ = waker.wake();
            }
        })?;
        Ok(viewer)
    }

    /// Only a measurement finished after the request can be dated by the
    /// viewer's clock.
    pub fn next(&mut self) -> Option<(Value, Option<f64>)> {
        let (_, requested) = self.requested.as_ref()?;
        let sample = self.latest.try_lock().ok()?.take()?;
        if sample.at < *requested {
            return None;
        }
        let (id, _) = self.requested.take()?;
        Some((id, sample.share))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_load_is_the_share_since_the_last_look() {
        let before = Times {
            busy: 900,
            all: 1_000,
        };
        let since = |busy, all| Times { busy, all }.share_since(before);
        assert_eq!(since(925, 1_100), Some(0.25));
        assert_eq!(since(900, 1_100), Some(0.0));
        assert_eq!(since(1_000, 1_100), Some(1.0));
        // Nothing passed, a counter began again, or they contradict each other.
        for (busy, all) in [(900, 1_000), (10, 1_100), (950, 20), (1_000, 1_050)] {
            assert_eq!(since(busy, all), None);
        }
    }

    #[test]
    fn each_request_gets_one_new_measurement() {
        let mut load = Load::default();
        let latest = Arc::clone(&load.latest);
        let record = |at, share| *latest.lock().unwrap() = Some(Sample { at, share });
        record(Instant::now() - PERIOD, Some(0.9));
        load.requested = Some((Value::from(1), Instant::now()));
        assert_eq!(load.next(), None);
        record(Instant::now(), Some(0.1));
        assert_eq!(load.next(), Some((Value::from(1), Some(0.1))));
        record(Instant::now(), Some(0.8));
        assert_eq!(load.next(), None);
        load.requested = Some((Value::from(2), Instant::now()));
        record(Instant::now(), None);
        assert_eq!(load.next(), Some((Value::from(2), None)));
    }

    /// Of the computer that runs the test.
    #[test]
    fn the_system_counts_the_times() {
        #[cfg(windows)]
        if !platform::one_group() {
            assert_eq!(platform::times(), None);
            return;
        }
        let times = platform::times().expect("the system has times");
        assert!(times.busy > 0 && times.busy < times.all, "{times:?}");
    }
}
