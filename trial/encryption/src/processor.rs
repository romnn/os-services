//! What this processor is, and how long it worked for this thread.

use std::time::{Duration, Instant};

/// Prints what matters about the processor.
pub fn describe() {
    #[cfg(target_arch = "x86_64")]
    println!(
        "aes {}, pclmulqdq {}, avx2 {}, vaes {}, avx512f {}",
        is_x86_feature_detected!("aes"),
        is_x86_feature_detected!("pclmulqdq"),
        is_x86_feature_detected!("avx2"),
        is_x86_feature_detected!("vaes"),
        is_x86_feature_detected!("avx512f"),
    );
    #[cfg(target_arch = "aarch64")]
    println!(
        "aes {}, pmull {}",
        std::arch::is_aarch64_feature_detected!("aes"),
        std::arch::is_aarch64_feature_detected!("pmull"),
    );
}

/// Measures the time that the processor spent on this thread.
pub struct Stopwatch {
    started: u64,
}

impl Stopwatch {
    pub fn start() -> Self {
        Self { started: spent() }
    }

    pub fn elapsed(&self) -> Duration {
        Duration::from_secs_f64((spent() - self.started) as f64 / rate())
    }
}

/// What `spent` counts in a second: the best of many short tries, as another
/// program can take the processor away in between.
fn rate() -> f64 {
    static RATE: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *RATE.get_or_init(|| {
        let tries = (0..100).map(|_| {
            let (began, before) = (Instant::now(), spent());
            while began.elapsed() < Duration::from_millis(2) {}
            (spent() - before) as f64 / began.elapsed().as_secs_f64()
        });
        tries.fold(0.0, f64::max)
    })
}

/// The cycles of the processor for this thread. The times that Windows has for
/// a thread are only as fine as its clock, 15.6 ms.
#[cfg(windows)]
fn spent() -> u64 {
    use windows_sys::Win32::System::{
        Threading::GetCurrentThread, WindowsProgramming::QueryThreadCycleTime,
    };
    let mut cycles = 0;
    // SAFETY: the handle of the current thread is always valid, and Windows
    // writes the number into a variable of this function.
    let done = unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut cycles) };
    assert_ne!(done, 0, "Windows counts the cycles of a thread");
    cycles
}

/// The nanoseconds of the processor for this thread.
#[cfg(unix)]
fn spent() -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the system writes the time into a variable of this function.
    let failed = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    assert_eq!(failed, 0, "the system has a clock for each thread");
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}
