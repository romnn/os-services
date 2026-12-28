//! The clock of the captures.

/// A moment of the past on this clock.
#[cfg(any(not(target_os = "linux"), test))]
pub fn us_of(moment: std::time::Instant) -> u64 {
    now_us().saturating_sub(moment.elapsed().as_micros() as u64)
}

/// The time on CLOCK_MONOTONIC, which the native captures use too.
#[cfg(unix)]
pub fn now_us() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid timespec to write to.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1_000
}

/// The time since Windows started.
#[cfg(windows)]
pub fn now_us() -> u64 {
    use windows::Win32::System::WindowsProgramming::QueryInterruptTimePrecise;
    // SAFETY: this only reads a clock, which counts in steps of 100 ns.
    unsafe { QueryInterruptTimePrecise() / 10 }
}
