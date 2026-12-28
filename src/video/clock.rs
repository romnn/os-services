//! The clock of the captures, on which each system also tells when its screen
//! showed a picture.

/// The clock that the native captures use too.
#[cfg(target_os = "linux")]
const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
/// That of `mach_absolute_time`, which ScreenCaptureKit uses.
#[cfg(target_os = "macos")]
const CLOCK: libc::clockid_t = libc::CLOCK_UPTIME_RAW;

/// The time on `CLOCK`.
#[cfg(unix)]
pub fn now_us() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid timespec to write to.
    unsafe { libc::clock_gettime(CLOCK, &mut now) };
    now.tv_sec as u64 * 1_000_000 + now.tv_nsec as u64 / 1_000
}

/// The time on the performance counter, which DXGI uses.
#[cfg(windows)]
pub fn now_us() -> u64 {
    use windows::Win32::System::Performance::QueryPerformanceCounter;
    let mut now = 0;
    // SAFETY: `now` is a valid place to write to, and Windows always has this
    // counter.
    let _ = unsafe { QueryPerformanceCounter(&mut now) };
    us_of(now)
}

/// The time of a value of the performance counter.
#[cfg(windows)]
pub fn us_of(counter: i64) -> u64 {
    use windows::Win32::System::Performance::QueryPerformanceFrequency;
    let mut a_second = 1;
    // SAFETY: as above.
    let _ = unsafe { QueryPerformanceFrequency(&mut a_second) };
    (counter as u128 * 1_000_000 / a_second as u128) as u64
}
