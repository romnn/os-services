//! The refresh rate of one capture. Reading DRM properties can wait for a
//! modeset, so only a thread of its own does it.

use std::{
    ffi::c_void,
    os::fd::{AsRawFd, BorrowedFd},
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};

#[repr(C)]
#[derive(Default)]
struct RefreshProperties {
    active: u32,
    vrr: u32,
    mode: u32,
}

extern "C" {
    fn kms_refresh_properties(fd: i32, crtc: u32, ids: *mut RefreshProperties) -> bool;
    fn kms_refresh_hz(fd: i32, crtc: u32, ids: *const RefreshProperties) -> u32;
}

pub struct RefreshRate {
    hz: Arc<AtomicU32>,
    _capture: Option<mpsc::Sender<()>>,
}

impl RefreshRate {
    pub(super) fn fixed(hz: u32) -> Self {
        Self {
            hz: Arc::new(AtomicU32::new(hz)),
            _capture: None,
        }
    }

    /// # Safety
    /// `crtc` must borrow the card descriptor from the live capture `handle`.
    pub(super) unsafe fn watch(
        handle: *mut c_void,
        crtc: unsafe extern "C" fn(*mut c_void, *mut u32) -> i32,
    ) -> Self {
        let mut id = 0;
        // SAFETY: the capture owns the descriptor throughout this call.
        let card = unsafe { BorrowedFd::borrow_raw(crtc(handle, &mut id)) };
        // A slow query can finish after the capture closes.
        let Ok(card) = card.try_clone_to_owned() else {
            return Self::fixed(0);
        };
        let (capture, gone) = mpsc::channel();
        let hz = Arc::new(AtomicU32::new(0));
        let latest = hz.clone();
        let _ = thread::Builder::new().spawn(move || {
            let mut ids = RefreshProperties::default();
            // SAFETY: this thread owns both the descriptor and the property IDs.
            if !unsafe { kms_refresh_properties(card.as_raw_fd(), id, &mut ids) } {
                return;
            }
            let period = Duration::from_secs(1);
            loop {
                // SAFETY: the card and the IDs stay alive for the whole watch.
                let rate = unsafe { kms_refresh_hz(card.as_raw_fd(), id, &ids) };
                latest.store(rate, Ordering::Relaxed);
                if gone.recv_timeout(period) != Err(mpsc::RecvTimeoutError::Timeout) {
                    break;
                }
            }
        });
        Self {
            hz,
            _capture: Some(capture),
        }
    }

    /// Zero until a fixed rate is known, and while the display is off or uses VRR.
    pub fn hz(&self) -> u32 {
        self.hz.load(Ordering::Relaxed)
    }
}
