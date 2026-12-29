//! The times that Windows counts for all cores together.

use super::Times;
use windows::Win32::{
    Foundation::FILETIME,
    System::Threading::{GetActiveProcessorGroupCount, GetSystemTimes},
};

pub fn one_group() -> bool {
    // SAFETY: the count takes no arguments.
    unsafe { GetActiveProcessorGroupCount() == 1 }
}

pub fn times() -> Option<Times> {
    // GetSystemTimes covers only the calling thread's primary processor group.
    if !one_group() {
        return None;
    }
    let [mut idle, mut kernel, mut user] = [FILETIME::default(); 3];
    // SAFETY: all three live until the call returns.
    unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.ok()?;
    let ticks =
        |time: FILETIME| u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime);
    // That of the kernel has the idle time in it.
    let all = ticks(kernel) + ticks(user);
    Some(Times {
        busy: all.checked_sub(ticks(idle))?,
        all,
    })
}
