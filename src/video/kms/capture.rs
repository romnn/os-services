//! The zero-copy captures and encoders in `native/`: a
//! scanout grab through libdrmtap, encoded on the GPU that scans it out.
//! VAAPI imports and encodes it on Intel and AMD; on NVIDIA's proprietary
//! driver, EGL imports it and CUDA hands it to NVENC. A VAAPI driver without
//! an H.264 encoder converts the frame, and OpenH264 encodes it on the CPU.

use super::refresh::{Crtc, DisplayWatch};
use super::target::{probe_targets, AccessUnit, Capture, CursorFilter, CursorImage};
use crate::protocol::VideoCodec;
use crate::usb_access::capture_command;
use crate::video::{
    display::{Area, CaptureTarget},
    message::Reach,
    scene::{Scene, Scenes},
    schedule::Slot,
};
use std::cell::RefCell;
use std::ffi::{c_void, CStr, CString};
use std::fmt;
use std::os::raw::c_char;
use std::path::Path;
use std::time::{Duration, Instant};

pub(super) type PacketCallback = extern "C" fn(*const u8, i32, i32, u64, *const c_void);

/// `KmsChanges` in the native pipeline: when it noticed the changes that a picture
/// shows, on CLOCK_MONOTONIC, or 0 without one.
#[repr(C)]
pub(super) struct Changes {
    desktop_us: u64,
    /// Of the cursor alone.
    cursor_us: u64,
}

impl Changes {
    /// The one that the picture shows, which is none for a cursor that it leaves out.
    fn shown(&self, pointer: bool) -> Option<u64> {
        let cursor_us = if pointer { self.cursor_us } else { 0 };
        [self.desktop_us, cursor_us].into_iter().find(|&at| at > 0)
    }
}

#[repr(C)]
pub(super) struct RawCursorFilter {
    omit: Option<extern "C" fn(*mut c_void, u64, Changes, i32, i32, *const u32) -> bool>,
    context: *mut c_void,
}

impl RawCursorFilter {
    pub(super) fn with<F>(decide: Option<&mut F>, read: impl FnOnce(Self) -> i32) -> i32
    where
        F: FnMut(u64, Changes, Option<CursorImage<'_>>) -> bool,
    {
        extern "C" fn omit<F>(
            context: *mut c_void,
            pts: u64,
            changes: Changes,
            width: i32,
            height: i32,
            pixels: *const u32,
        ) -> bool
        where
            F: FnMut(u64, Changes, Option<CursorImage<'_>>) -> bool,
        {
            // SAFETY: the native call borrows `decide` only for this pull.
            let decide = unsafe { &mut *context.cast::<F>() };
            let image = (!pixels.is_null()).then(|| CursorImage {
                size: (width, height),
                // SAFETY: the native capture lends a complete, validated image
                // for this callback only.
                pixels: unsafe { std::slice::from_raw_parts(pixels, (width * height) as usize) },
            });
            decide(pts, changes, image)
        }

        let context: *mut c_void = decide.map_or(std::ptr::null_mut(), |decide| {
            std::ptr::from_mut(decide).cast()
        });
        read(Self {
            omit: (!context.is_null()).then_some(omit::<F>),
            context,
        })
    }
}

extern "C" {
    fn kms_vaapi_new_encoder(
        device: *const c_char,
        connector_id: u32,
        encoder_name: *const c_char,
        framerate: i32,
        kbs: i32,
        gop: i32,
        max_width: i32,
        max_height: i32,
        failure: *mut i32,
    ) -> *mut c_void;
    fn kms_vaapi_snapshot_dimensions(handle: *mut c_void, width: *mut i32, height: *mut i32)
        -> i32;
    fn kms_vaapi_dimensions(handle: *mut c_void, width: *mut i32, height: *mut i32) -> i32;
    fn kms_vaapi_crtc(handle: *mut c_void, display: *mut Crtc) -> i32;
    pub(super) fn kms_vaapi_set_rate(handle: *mut c_void, framerate: i32, kbs: i32) -> i32;
    fn kms_vaapi_set_slot(handle: *mut c_void, delay_us: u32, window_us: u32);
    fn kms_vaapi_next(
        handle: *mut c_void,
        callback: PacketCallback,
        obj: *const c_void,
        force_idr: i32,
        longest_wait_us: u32,
        cursor: RawCursorFilter,
    ) -> i32;
    fn kms_vaapi_snapshot(handle: *mut c_void, out: *mut u8, len: usize, pointer: i32) -> i32;
    pub(super) fn kms_vaapi_encoder_name(handle: *mut c_void) -> *const c_char;
    pub(super) fn kms_vaapi_destroy(handle: *mut c_void);

    fn kms_nvenc_new_encoder(
        device: *const c_char,
        connector_id: u32,
        encoder_name: *const c_char,
        framerate: i32,
        kbs: i32,
        gop: i32,
        max_width: i32,
        max_height: i32,
        failure: *mut i32,
    ) -> *mut c_void;
    fn kms_nvenc_snapshot_dimensions(handle: *mut c_void, width: *mut i32, height: *mut i32)
        -> i32;
    fn kms_nvenc_dimensions(handle: *mut c_void, width: *mut i32, height: *mut i32) -> i32;
    fn kms_nvenc_crtc(handle: *mut c_void, display: *mut Crtc) -> i32;
    fn kms_nvenc_set_rate(handle: *mut c_void, framerate: i32, kbs: i32) -> i32;
    fn kms_nvenc_set_slot(handle: *mut c_void, delay_us: u32, window_us: u32);
    fn kms_nvenc_next(
        handle: *mut c_void,
        callback: PacketCallback,
        obj: *const c_void,
        force_idr: i32,
        longest_wait_us: u32,
        cursor: RawCursorFilter,
    ) -> i32;
    fn kms_nvenc_snapshot(handle: *mut c_void, out: *mut u8, len: usize, pointer: i32) -> i32;
    fn kms_nvenc_encoder_name(handle: *mut c_void) -> *const c_char;
    fn kms_nvenc_destroy(handle: *mut c_void);
}

type NewEncoder = unsafe extern "C" fn(
    *const c_char,
    u32,
    *const c_char,
    i32,
    i32,
    i32,
    i32,
    i32,
    *mut i32,
) -> *mut c_void;

/// The C functions of one backend; both backends have the same signatures.
struct Functions {
    new_encoder: NewEncoder,
    dimensions: unsafe extern "C" fn(*mut c_void, *mut i32, *mut i32) -> i32,
    snapshot_dimensions: unsafe extern "C" fn(*mut c_void, *mut i32, *mut i32) -> i32,
    crtc: unsafe extern "C" fn(*mut c_void, *mut Crtc) -> i32,
    set_rate: unsafe extern "C" fn(*mut c_void, i32, i32) -> i32,
    set_slot: unsafe extern "C" fn(*mut c_void, u32, u32),
    next: unsafe extern "C" fn(
        *mut c_void,
        PacketCallback,
        *const c_void,
        i32,
        u32,
        RawCursorFilter,
    ) -> i32,
    snapshot: unsafe extern "C" fn(*mut c_void, *mut u8, usize, i32) -> i32,
    encoder_name: unsafe extern "C" fn(*mut c_void) -> *const c_char,
    destroy: unsafe extern "C" fn(*mut c_void),
}

const VAAPI: Functions = Functions {
    new_encoder: kms_vaapi_new_encoder,
    dimensions: kms_vaapi_dimensions,
    snapshot_dimensions: kms_vaapi_snapshot_dimensions,
    crtc: kms_vaapi_crtc,
    set_rate: kms_vaapi_set_rate,
    set_slot: kms_vaapi_set_slot,
    next: kms_vaapi_next,
    snapshot: kms_vaapi_snapshot,
    encoder_name: kms_vaapi_encoder_name,
    destroy: kms_vaapi_destroy,
};

const NVENC: Functions = Functions {
    new_encoder: kms_nvenc_new_encoder,
    dimensions: kms_nvenc_dimensions,
    snapshot_dimensions: kms_nvenc_snapshot_dimensions,
    crtc: kms_nvenc_crtc,
    set_rate: kms_nvenc_set_rate,
    set_slot: kms_nvenc_set_slot,
    next: kms_nvenc_next,
    snapshot: kms_nvenc_snapshot,
    encoder_name: kms_nvenc_encoder_name,
    destroy: kms_nvenc_destroy,
};

/// The encoder family that takes a card's scanout. NVIDIA's proprietary
/// driver has no VAAPI encoder, so its cards encode with NVENC.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Backend {
    Vaapi,
    Nvenc,
}

impl Backend {
    /// The backend for a DRM card node such as /dev/dri/card1, from the
    /// kernel driver bound to the card's device.
    pub fn for_card(device: &str) -> Self {
        match card_driver(device).as_deref() {
            Some("nvidia" | "nvidia-drm") => Self::Nvenc,
            _ => Self::Vaapi,
        }
    }

    /// The FFmpeg encoder for `codec` that the pipeline tries first.
    pub fn encoder(self, codec: VideoCodec) -> &'static str {
        match (self, codec) {
            (Self::Vaapi, VideoCodec::H264) => "h264_vaapi",
            (Self::Vaapi, VideoCodec::H265) => "hevc_vaapi",
            (Self::Nvenc, VideoCodec::H264) => "h264_nvenc",
            (Self::Nvenc, VideoCodec::H265) => "hevc_nvenc",
        }
    }

    fn functions(self) -> &'static Functions {
        match self {
            Self::Vaapi => &VAAPI,
            Self::Nvenc => &NVENC,
        }
    }
}

/// The kernel driver bound to a DRM card's device: the last component of
/// /sys/class/drm/cardN/device/driver, a link to the driver.
fn card_driver(device: &str) -> Option<String> {
    let card = Path::new(device).file_name()?.to_str()?;
    let driver = std::fs::read_link(format!("/sys/class/drm/{card}/device/driver")).ok()?;
    Some(driver.file_name()?.to_string_lossy().into_owned())
}

/// Why the pipeline would not open. The values are `KmsOpenFailure` in
/// kms_capture.h.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KmsFailure {
    /// libdrmtap is not loadable, or not the version this was built against.
    LibraryUnavailable = 1,
    /// No DRM device, or it would not open.
    DeviceUnavailable = 2,
    /// drmtap-helper is missing, or this account may not run it. An install
    /// fixes it.
    HelperUnavailable = 3,
    /// No live framebuffer of a desktop: the display is off, re-plugging or
    /// between two modes. It is worth waiting out.
    NoScanout = 4,
    /// The encoder cannot take the scanout: its format, its size, or that
    /// the driver hands it to nobody.
    FormatUnsupported = 5,
    /// The computer has no such encoder, or it would not open. A codec
    /// fallback answers it.
    EncoderUnavailable = 6,
    /// The grab, hardware context or filter graph failed; the log has why.
    PipelineFailed = 7,
    /// This account may not open the GPU's render node. Membership of the
    /// render group fixes it; without it, only the active desktop session's
    /// user has access.
    RenderNodeDenied = 8,
    /// The installed capture helper is older than the one this build
    /// carries, and the service grabs no scanout with it: a display that is
    /// read from DRM has no video until an administrator replaces the
    /// helper. kms_capture.h has no such value, because the service checks
    /// it.
    HelperOlder,
}

impl KmsFailure {
    pub fn from_code(code: i32) -> Self {
        match code {
            1 => Self::LibraryUnavailable,
            2 => Self::DeviceUnavailable,
            3 => Self::HelperUnavailable,
            4 => Self::NoScanout,
            5 => Self::FormatUnsupported,
            6 => Self::EncoderUnavailable,
            8 => Self::RenderNodeDenied,
            _ => Self::PipelineFailed,
        }
    }

    /// How much a failure says about the machine, for choosing which card's
    /// failure to report: shared library and helper problems first, then a
    /// scanout that can come back, then the most specific pipeline error.
    fn rank(self) -> u8 {
        match self {
            Self::LibraryUnavailable
            | Self::HelperUnavailable
            | Self::RenderNodeDenied
            | Self::HelperOlder => 5,
            Self::NoScanout => 4,
            Self::EncoderUnavailable => 3,
            Self::FormatUnsupported => 2,
            Self::PipelineFailed => 1,
            Self::DeviceUnavailable => 0,
        }
    }
}

impl fmt::Display for KmsFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::LibraryUnavailable => {
                "libdrmtap is not installed, or is not the version this service was built against"
            }
            Self::DeviceUnavailable => "no DRM device to capture from",
            Self::HelperUnavailable => {
                "drmtap-helper is not installed, or this account may not run it"
            }
            Self::NoScanout => "no display is being scanned out",
            Self::FormatUnsupported => {
                "neither the GPU nor the CPU can encode the display's picture; the log has why"
            }
            Self::EncoderUnavailable => "the GPU's hardware encoder would not open",
            Self::PipelineFailed => "the capture pipeline failed to build; the log has why",
            Self::RenderNodeDenied => {
                "this account may not open the GPU's render node; add it to the render group"
            }
            Self::HelperOlder => {
                f.write_str("the installed capture helper is older than this service")?;
                return match capture_command() {
                    Some(command) => write!(f, "; to update it, run: {command}"),
                    None => Ok(()),
                };
            }
        })
    }
}

/// What one pull of the pipeline did. The values are `KmsPull` in
/// kms_capture.h.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pull {
    /// A frame went through; the callback saw every finished access unit.
    Encoded,
    /// The VAAPI filter graph took the frame and has no frame out yet, so
    /// nothing was encoded.
    Idle,
    /// The scanout has another size or layout, or is gone: rebuild the capture
    /// for the next one.
    ScanoutChanged,
    /// The grab failed, as it does while the display is re-plugging.
    GrabFailed,
    /// The driver refused the rate `set_rate` gave the encoder: build a new
    /// encoder at that rate.
    RateRejected,
    /// The pipeline failed with this code.
    Failed(i32),
}

impl Pull {
    pub(super) fn from_code(code: i32) -> Self {
        match code {
            0 => Self::Encoded,
            1 => Self::Idle,
            2 => Self::ScanoutChanged,
            3 => Self::RateRejected,
            -1 => Self::GrabFailed,
            other => Self::Failed(other),
        }
    }
}

/// An open capture and encoder for one DRM output.
pub struct KmsEncoder {
    functions: &'static Functions,
    handle: *mut c_void,
    pub width: u32,
    pub height: u32,
    cursor: Option<CursorFilter>,
    scenes: RefCell<Scenes>,
}

// The handle is used only from the worker thread that owns the pipeline.
unsafe impl Send for KmsEncoder {}

pub(super) struct CallbackState<'a> {
    pub(super) callback: &'a mut dyn FnMut(AccessUnit<'_>),
    pub(super) reach: Option<Reach>,
    pub(super) scenes: &'a RefCell<Scenes>,
}

pub(super) extern "C" fn trampoline(
    data: *const u8,
    len: i32,
    key: i32,
    pts_us: u64,
    obj: *const c_void,
) {
    let state = unsafe { &mut *(obj as *mut CallbackState) };
    let data = unsafe { std::slice::from_raw_parts(data, len as usize) };
    let scene = state.scenes.borrow_mut().at(pts_us);
    (state.callback)(AccessUnit {
        data,
        keyframe: key != 0,
        captured_us: pts_us,
        reach: state.reach,
        scene,
    });
}

impl KmsEncoder {
    pub fn new(
        backend: Backend,
        (device, connector_id): (&str, u32),
        codec: VideoCodec,
        framerate: i32,
        kbps: i32,
        gop: i32,
        (max_width, max_height): (usize, usize),
    ) -> Result<Self, KmsFailure> {
        let functions = backend.functions();
        let c_device = CString::new(device).expect("device path has no NUL");
        let c_encoder = CString::new(backend.encoder(codec)).expect("encoder name has no NUL");
        let mut failure = 0i32;
        let handle = unsafe {
            (functions.new_encoder)(
                c_device.as_ptr(),
                connector_id,
                c_encoder.as_ptr(),
                framerate,
                kbps,
                gop,
                max_width as i32,
                max_height as i32,
                &mut failure,
            )
        };
        if handle.is_null() {
            return Err(KmsFailure::from_code(failure));
        }
        let (mut width, mut height) = (0i32, 0i32);
        unsafe { (functions.dimensions)(handle, &mut width, &mut height) };
        Ok(Self {
            functions,
            handle,
            width: width as u32,
            height: height as u32,
            cursor: None,
            scenes: RefCell::default(),
        })
    }
}

impl Capture for KmsEncoder {
    fn size(&self) -> (usize, usize) {
        (self.width as usize, self.height as usize)
    }

    fn area(&self) -> Option<Area> {
        None
    }

    fn watch_display(&self) -> DisplayWatch {
        // SAFETY: the handle is live until drop.
        unsafe { DisplayWatch::watch(self.handle, self.functions.crtc) }
    }

    fn encoder_name(&self) -> String {
        unsafe { CStr::from_ptr((self.functions.encoder_name)(self.handle)) }
            .to_string_lossy()
            .into_owned()
    }

    fn set_rate(&mut self, framerate: i32, kbps: i32) -> bool {
        unsafe { (self.functions.set_rate)(self.handle, framerate, kbps) == 0 }
    }

    fn set_slot(&mut self, slot: Slot) {
        let now = Instant::now();
        let delay = slot.at.saturating_duration_since(now);
        unsafe {
            (self.functions.set_slot)(
                self.handle,
                delay.as_micros() as u32,
                slot.window(now).as_micros() as u32,
            )
        }
    }

    fn filter_cursor(&mut self, filter: CursorFilter) {
        self.cursor = Some(filter);
    }

    fn next(
        &mut self,
        force_idr: bool,
        longest_wait: Duration,
        callback: &mut dyn FnMut(AccessUnit<'_>),
    ) -> Pull {
        let scenes = &self.scenes;
        let mut state = CallbackState {
            callback,
            reach: None,
            scenes,
        };
        let mut filter = self.cursor.as_mut();
        let mut decide = |pts_us, changes: Changes, image: Option<CursorImage<'_>>| {
            let omit = filter.as_deref_mut().is_some_and(|filter| filter(image));
            let mut scenes = scenes.borrow_mut();
            let changed_us = changes.shown(!omit).or(scenes.last().changed_us);
            let pointer = !omit;
            scenes.record(
                pts_us,
                Scene {
                    changed_us,
                    pointer,
                },
            );
            omit
        };
        let code = RawCursorFilter::with(Some(&mut decide), |filter| unsafe {
            (self.functions.next)(
                self.handle,
                trampoline,
                &mut state as *mut CallbackState as *const c_void,
                force_idr as i32,
                longest_wait.as_micros() as u32,
                filter,
            )
        });
        Pull::from_code(code)
    }

    fn snapshot_size(&self) -> (usize, usize) {
        let (mut width, mut height) = (0, 0);
        unsafe { (self.functions.snapshot_dimensions)(self.handle, &mut width, &mut height) };
        (width as usize, height as usize)
    }

    fn snapshot(&mut self, pointer: bool) -> Option<Vec<u8>> {
        let (width, height) = self.snapshot_size();
        let mut pixels = vec![0; width * height * 4];
        let code = unsafe {
            (self.functions.snapshot)(
                self.handle,
                pixels.as_mut_ptr(),
                pixels.len(),
                pointer.into(),
            )
        };
        (code == 0).then_some(pixels)
    }
}

impl Drop for KmsEncoder {
    fn drop(&mut self) {
        unsafe { (self.functions.destroy)(self.handle) }
    }
}

/// Opens a small pipeline that only proves the machine can capture.
fn probe_encoder(
    target: &CaptureTarget,
    codec: VideoCodec,
) -> Result<Box<dyn Capture>, KmsFailure> {
    target.open(codec, 30, 2000, 30, (3840, 2160))
}

/// A target the pipeline works on, and the H.264 encoder it opened.
pub struct Probed {
    pub target: CaptureTarget,
    pub encoder: String,
}

/// The first target the pipeline works on, or why none does: of the display
/// that capture selects when the user picked `pick`, or else of the machine.
/// Opening a probe builds the whole pipeline down to the encoder. The probe
/// runs again before each video registration: access to the GPU can change
/// while the process runs, and a pipeline that no longer builds must not be
/// offered to the KVM.
pub fn probe(pick: Option<String>) -> Result<Probed, KmsFailure> {
    let mut reason = KmsFailure::DeviceUnavailable;
    for target in probe_targets(pick) {
        match probe_encoder(&target, VideoCodec::H264) {
            Ok(encoder) => {
                return Ok(Probed {
                    encoder: encoder.encoder_name(),
                    target,
                })
            }
            Err(why) if why.rank() > reason.rank() => reason = why,
            Err(_) => {}
        }
    }
    Err(reason)
}

/// The cards to probe, in order: the card capture uses, when it is known,
/// then the cards a machine usually has.
pub(super) fn probe_order(capture_card: Option<String>) -> Vec<String> {
    let mut cards: Vec<String> = capture_card.into_iter().collect();
    for card in ["/dev/dri/card1", "/dev/dri/card0", "/dev/dri/card2"] {
        if !cards.iter().any(|known| known == card) {
            cards.push(card.to_owned());
        }
    }
    cards
}

/// Whether to offer H.265: when its encoder opens, as on Windows and macOS.
/// The KVM asks for H.265 only when the browser needs it.
pub fn h265_enabled(target: &CaptureTarget) -> bool {
    probe_encoder(target, VideoCodec::H265).is_ok()
}

#[cfg(test)]
mod tests {
    use super::{probe_order, Changes};

    #[test]
    fn a_cursor_that_the_picture_leaves_out_changes_nothing_in_it() {
        for (desktop_us, cursor_us, with_cursor, without) in [
            (0, 0, None, None),
            (0, 7, Some(7), None),
            (5, 0, Some(5), Some(5)),
            (5, 7, Some(5), Some(5)),
        ] {
            let changes = Changes {
                desktop_us,
                cursor_us,
            };
            assert_eq!(changes.shown(true), with_cursor);
            assert_eq!(changes.shown(false), without);
        }
    }

    #[test]
    fn the_capture_card_is_probed_first_and_once() {
        assert_eq!(
            probe_order(Some("/dev/dri/card3".into())),
            [
                "/dev/dri/card3",
                "/dev/dri/card1",
                "/dev/dri/card0",
                "/dev/dri/card2"
            ]
        );
        assert_eq!(
            probe_order(Some("/dev/dri/card0".into())),
            ["/dev/dri/card0", "/dev/dri/card1", "/dev/dri/card2"]
        );
    }
}
