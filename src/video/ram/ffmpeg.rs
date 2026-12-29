//! FFmpeg's hardware encoders on Windows and macOS (`encoder.c`).

use super::Image;
use crate::video::nv12::Nv12Layout;
use std::error::Error;
use std::ffi::{c_char, c_int, c_void, CString};
use std::slice;

#[repr(C)]
pub(super) struct RawEncoder {
    _private: [u8; 0],
}

type PacketFn = extern "C" fn(*mut c_void, *const u8, c_int, i64);

extern "C" {
    fn ipkvm_encoder_open(
        name: *const c_char,
        width: c_int,
        height: c_int,
        fps: c_int,
        kbps: c_int,
        y_stride: *mut c_int,
        uv_offset: *mut c_int,
        uv_stride: *mut c_int,
    ) -> *mut RawEncoder;
    fn ipkvm_encoder_encode(
        encoder: *mut RawEncoder,
        picture: *const c_void,
        texture: *const c_void,
        pts: i64,
        packet: PacketFn,
        context: *mut c_void,
    ) -> c_int;
    fn ipkvm_encoder_set_fps(encoder: *mut RawEncoder, fps: c_int) -> bool;
    fn ipkvm_encoder_set_bitrate(encoder: *mut RawEncoder, kbps: c_int);
    fn ipkvm_encoder_request_keyframe(encoder: *mut RawEncoder);
    fn ipkvm_encoder_close(encoder: *mut RawEncoder);
}

/// One encoded packet: an access unit in Annex B.
pub struct Packet {
    pub pts_ms: i64,
    pub data: Vec<u8>,
}

/// An open hardware encoder for NV12 frames of one size.
pub struct Codec {
    raw: *mut RawEncoder,
    /// The NV12 layout that `encode` reads, where a picture does not bring its own.
    pub layout: Nv12Layout,
    /// The time of the last picture; the encoders take no two with the same.
    last_pts_ms: i64,
}

impl Codec {
    /// Opens the FFmpeg encoder `name`, or None when this computer cannot.
    pub fn open(name: &str, (width, height): (usize, usize), fps: u64, kbps: u32) -> Option<Self> {
        let name = CString::new(name).ok()?;
        let (mut y_stride, mut uv_offset, mut uv_stride) = (0, 0, 0);
        let raw = unsafe {
            ipkvm_encoder_open(
                name.as_ptr(),
                width as c_int,
                height as c_int,
                fps as c_int,
                kbps as c_int,
                &mut y_stride,
                &mut uv_offset,
                &mut uv_stride,
            )
        };
        let layout = if cfg!(target_os = "macos") {
            Nv12Layout::packed((width, height))
        } else {
            Nv12Layout {
                width,
                height,
                y_stride: y_stride as usize,
                uv_offset: uv_offset as usize,
                uv_stride: uv_stride as usize,
            }
        };
        (!raw.is_null()).then(|| Self {
            raw,
            layout,
            last_pts_ms: -1,
        })
    }

    /// Some encoders open at a size they cannot encode. On Windows the
    /// first picture comes from GDI, so this also tests the upload to the
    /// encoder's texture pool when it has one.
    pub fn encode_blank(&mut self) -> Result<Vec<Packet>, Box<dyn Error>> {
        #[cfg(windows)]
        let blank = Image::Memory(vec![0; self.layout.buffer_len()]);
        #[cfg(target_os = "macos")]
        let blank = Image::new((self.layout.width, self.layout.height), None)
            .ok_or("macOS gives no memory for a picture")?;
        let packets = self
            .encode(&blank, 0)
            .map_err(|code| format!("could not encode: {code}"))?;
        // VideoToolbox can drop a picture while the Mac is busy.
        if packets.is_empty() && !cfg!(target_os = "macos") {
            return Err("it gives no picture back".into());
        }
        Ok(packets)
    }

    #[cfg(windows)]
    pub fn texture_pool(&self) -> Option<std::sync::Arc<super::texture::Pool>> {
        super::texture::Pool::new(self.raw)
    }

    /// Encodes one picture and returns the packets the encoder has ready.
    pub fn encode(&mut self, picture: &Image, pts_ms: i64) -> Result<Vec<Packet>, i32> {
        extern "C" fn collect(context: *mut c_void, data: *const u8, size: c_int, pts_ms: i64) {
            let packets = unsafe { &mut *(context as *mut Vec<Packet>) };
            packets.push(Packet {
                pts_ms,
                data: unsafe { slice::from_raw_parts(data, size as usize) }.to_vec(),
            });
        }
        #[cfg(windows)]
        let (pixels, texture) = match picture {
            Image::Memory(bytes) if bytes.len() >= self.layout.buffer_len() => {
                (bytes.as_ptr().cast(), std::ptr::null())
            }
            Image::Memory(_) => return Err(-22),
            Image::Texture(texture) => (std::ptr::null(), texture.frame()),
        };
        #[cfg(target_os = "macos")]
        let (pixels, texture) = (picture.as_ptr().cast(), std::ptr::null());
        self.last_pts_ms = pts_ms.max(self.last_pts_ms + 1);
        let mut packets = Vec::new();
        let result = unsafe {
            ipkvm_encoder_encode(
                self.raw,
                pixels,
                texture,
                self.last_pts_ms,
                collect,
                &mut packets as *mut Vec<Packet> as *mut c_void,
            )
        };
        if result < 0 {
            return Err(result);
        }
        Ok(packets)
    }

    pub fn set_fps(&mut self, fps: u64) -> bool {
        // SAFETY: the encoder is live and is only used on this thread.
        unsafe { ipkvm_encoder_set_fps(self.raw, fps as c_int) }
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        unsafe { ipkvm_encoder_set_bitrate(self.raw, kbps as c_int) };
    }

    /// Makes the next frame an IDR.
    pub fn request_keyframe(&mut self) {
        unsafe { ipkvm_encoder_request_keyframe(self.raw) };
    }
}

impl Drop for Codec {
    fn drop(&mut self) {
        unsafe { ipkvm_encoder_close(self.raw) };
    }
}

/// A 1 ms system timer while an encoder is open. A wait ends on a timer tick,
/// so at the default tick of 15.6 ms it can take most of a frame too long: that
/// of the worker for the turn of a picture, and that of AMF for its output.
/// Windows 11 ignores the timer requests of a process that shows no window, as
/// this service does, unless the process opts out of that power saving.
#[cfg(windows)]
pub struct FineTimer;

#[cfg(windows)]
impl FineTimer {
    pub fn start() -> Self {
        use winapi::um::{processthreadsapi, timeapi};
        /// PROCESS_POWER_THROTTLING_STATE.
        #[repr(C)]
        struct PowerThrottling {
            version: u32,
            control_mask: u32,
            state_mask: u32,
        }
        const PROCESS_POWER_THROTTLING: u32 = 4;
        const IGNORE_TIMER_RESOLUTION: u32 = 4;
        // Controlled, and off: Windows honors the process's timer requests.
        let mut honor = PowerThrottling {
            version: 1,
            control_mask: IGNORE_TIMER_RESOLUTION,
            state_mask: 0,
        };
        unsafe {
            processthreadsapi::SetProcessInformation(
                processthreadsapi::GetCurrentProcess(),
                PROCESS_POWER_THROTTLING,
                (&raw mut honor).cast(),
                size_of::<PowerThrottling>() as u32,
            );
            timeapi::timeBeginPeriod(1);
        }
        Self
    }
}

#[cfg(windows)]
impl Drop for FineTimer {
    fn drop(&mut self) {
        unsafe { winapi::um::timeapi::timeEndPeriod(1) };
    }
}

/// FFmpeg's encoders for this system, in the order of preference.
#[cfg(windows)]
pub const NAMES: [&str; 6] = [
    "h264_qsv",
    "hevc_qsv",
    "h264_nvenc",
    "hevc_nvenc",
    "h264_amf",
    "hevc_amf",
];
#[cfg(target_os = "macos")]
pub const NAMES: [&str; 2] = ["h264_videotoolbox", "hevc_videotoolbox"];
