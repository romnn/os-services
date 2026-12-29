//! The refresh rate and orientation of one capture. Reading the mode can
//! wait for a modeset, so a thread of its own does it.

use std::{
    ffi::c_void,
    os::fd::{AsRawFd, BorrowedFd, OwnedFd},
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

/// The CRTC and primary plane found when the capture opened.
#[repr(C)]
#[derive(Default)]
pub(super) struct Crtc {
    id: u32,
    panel_orientation: u32,
    primary: u32,
    prop_crtc: u32,
    prop_rotation: u32,
}

extern "C" {
    fn kms_plane_rotation(fd: i32, display: *const Crtc) -> u32;
    fn kms_refresh_properties(fd: i32, crtc: u32, ids: *mut RefreshProperties) -> bool;
    fn kms_refresh_hz(fd: i32, crtc: u32, ids: *const RefreshProperties) -> u32;
}

pub struct PrimaryPlane {
    card: Arc<OwnedFd>,
    display: Crtc,
}

pub struct Orientation {
    /// The connector's fixed DRM panel orientation.
    pub panel: u32,
    /// The current DRM rotation and reflections, or zero if the plane is
    /// gone or its properties could not be read.
    pub plane: u32,
}

impl PrimaryPlane {
    pub fn orientation(&self) -> Orientation {
        Orientation {
            panel: self.display.panel_orientation,
            // SAFETY: the capture supplied these IDs for this open card.
            plane: unsafe { kms_plane_rotation(self.card.as_raw_fd(), &self.display) },
        }
    }
}

pub struct DisplayWatch {
    pub plane: Option<Arc<PrimaryPlane>>,
    hz: Arc<AtomicU32>,
    _capture: Option<mpsc::Sender<()>>,
}

impl DisplayWatch {
    pub(super) fn fixed(hz: u32) -> Self {
        Self {
            hz: Arc::new(AtomicU32::new(hz)),
            plane: None,
            _capture: None,
        }
    }

    /// # Safety
    /// `crtc` must borrow the card descriptor from the live capture `handle`.
    pub(super) unsafe fn watch(
        handle: *mut c_void,
        crtc: unsafe extern "C" fn(*mut c_void, *mut Crtc) -> i32,
    ) -> Self {
        let mut display = Crtc::default();
        // SAFETY: the capture owns the descriptor throughout this call.
        let card = unsafe { BorrowedFd::borrow_raw(crtc(handle, &mut display)) };
        // A slow query can finish after the capture closes.
        let Ok(card) = card.try_clone_to_owned() else {
            return Self::fixed(0);
        };
        let id = display.id;
        let card = Arc::new(card);
        let plane = Arc::new(PrimaryPlane {
            card: card.clone(),
            display,
        });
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
            plane: Some(plane),
            _capture: Some(capture),
        }
    }

    /// Zero until a fixed rate is known, and while the display is off or uses VRR.
    pub fn hz(&self) -> u32 {
        self.hz.load(Ordering::Relaxed)
    }
}
