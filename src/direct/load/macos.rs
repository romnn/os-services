//! The times that macOS counts for all cores together.

use super::Times;
use std::sync::LazyLock;

extern "C" {
    fn mach_host_self() -> libc::mach_port_t;
}

/// Asked for once, as each call makes one more right to the port.
static HOST: LazyLock<libc::mach_port_t> = LazyLock::new(|| {
    // SAFETY: it takes nothing.
    unsafe { mach_host_self() }
});

pub fn times() -> Option<Times> {
    // The ticks in user, system, idle and nice.
    let mut ticks = [0_u32; libc::HOST_CPU_LOAD_INFO_COUNT as usize];
    let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
    // SAFETY: `ticks` has room for `count` numbers, and both live until the call
    // returns.
    let result = unsafe {
        libc::host_statistics64(
            *HOST,
            libc::HOST_CPU_LOAD_INFO,
            ticks.as_mut_ptr().cast(),
            &mut count,
        )
    };
    if result != libc::KERN_SUCCESS || count != libc::HOST_CPU_LOAD_INFO_COUNT {
        return None;
    }
    let [user, system, idle, nice] = ticks.map(u64::from);
    let busy = user + system + nice;
    Some(Times {
        busy,
        all: busy + idle,
    })
}
