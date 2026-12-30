//! What the worker opens to capture a display: its `CaptureTarget`, behind
//! one interface for the scanout of a DRM connector and for an output of the
//! X screen. The probe, the H.265 check and the stream all open a target
//! here, so what a source needs is asked in one place.

use super::capture::{probe_order, Backend, KmsEncoder, KmsFailure, Pull};
use super::software::{Scanout, SoftwareEncoder};
use super::x11::{self, Wanted};
use crate::protocol::VideoCodec;
use crate::supervisor::linux::{helper, Helper};
use crate::video::display::{find_online, Area, CaptureTarget, Display, DisplaySelector};
use crate::video::message::Reach;
use crate::video::schedule::Slot;
use std::{error::Error, fmt, path::Path, time::Duration};

/// An encoded picture.
pub struct AccessUnit<'a> {
    pub data: &'a [u8],
    pub keyframe: bool,
    /// When it was captured, on CLOCK_MONOTONIC.
    pub captured_us: u64,
    /// The positions of the KVM's mouse that reach the display it shows.
    /// None when they all do, and when the capture does not know them, as a
    /// scanout does not.
    pub reach: Option<Reach>,
    /// Whether this picture was captured with the pointer, even if hidden.
    pub pointer: bool,
}

/// A separate cursor plane in the pixels of the captured framebuffer.
pub struct CursorImage<'a> {
    pub size: (i32, i32),
    /// Premultiplied ARGB8888 words in row order.
    pub pixels: &'a [u32],
}

/// Returns true to leave a separate plane out of the picture. None means
/// that capture cannot tell a hidden cursor from one already in the scanout.
pub type CursorFilter = Box<dyn FnMut(Option<CursorImage<'_>>) -> bool + Send>;

/// An open capture of one display, and its encoder.
pub trait Capture {
    /// The size of the stream.
    fn size(&self) -> (usize, usize);
    /// Whether this capture scales to a requested maximum size.
    fn scales(&self) -> bool {
        true
    }
    /// The part of the X screen that every picture of this capture shows, which
    /// is where a click in the picture belongs. None for a scanout, whose place
    /// only the compositor knows.
    fn area(&self) -> Option<Area>;
    /// Follows the refresh rate and plane rotation for a direct connection.
    fn watch_display(&self) -> super::DisplayWatch;
    /// The encoder the pipeline opened: `Backend::encoder`, or openh264.
    fn encoder_name(&self) -> String;
    /// Changes the frame rate and bitrate of the running encoder and keeps
    /// its stream. False when the encoder cannot change them in place.
    fn set_rate(&mut self, framerate: i32, kbps: i32) -> bool;
    /// Asks the capture to include or omit the pointer. Each access unit says
    /// which setting the capture used.
    fn draw_pointer(&mut self, _drawn: bool) {}
    /// Lets a direct viewer take over a separate cursor once it has its shape.
    fn filter_cursor(&mut self, _filter: CursorFilter) {}
    /// The next pull waits for `slot`, and can be idle when that has no new
    /// picture.
    fn set_slot(&mut self, slot: Slot);
    /// Waits for the next frame and encodes it; `callback` receives each
    /// finished access unit. A capture that sees the screen change waits for a
    /// change no longer than `longest_wait`, and is idle then.
    fn next(
        &mut self,
        force_idr: bool,
        longest_wait: Duration,
        callback: &mut dyn FnMut(AccessUnit<'_>),
    ) -> Pull;
    fn snapshot_size(&self) -> (usize, usize);
    /// Reads what the display shows as XRGB8888 rows of `width` * 4 bytes,
    /// with the pointer on top when `pointer` is true. None when the read
    /// failed; the log says why.
    fn snapshot(&mut self, pointer: bool) -> Option<Vec<u8>>;
}

impl CaptureTarget {
    pub fn for_display(name: &str) -> Result<Self, Box<dyn Error>> {
        let display =
            find_online(name)?.ok_or_else(|| format!("capture display {name} is unavailable"))?;
        Ok(display.target().clone())
    }

    /// The encoders that take the target's frames.
    pub fn backend(&self) -> Backend {
        match self {
            Self::Drm { device, .. } => Backend::for_card(device),
            Self::X11 { nvidia: true, .. } => Backend::Nvenc,
            Self::X11 { nvidia: false, .. } => Backend::Vaapi,
        }
    }

    /// Opens the capture and its encoder within `max_size`. Only a grab of the
    /// scanout runs the capture helper, so only that asks for a helper of this build.
    pub fn open(
        &self,
        codec: VideoCodec,
        framerate: i32,
        kbps: i32,
        gop: i32,
        max_size: (usize, usize),
    ) -> Result<Box<dyn Capture>, KmsFailure> {
        match self {
            Self::Drm { device, connector } => {
                if helper() == Helper::Older {
                    return Err(KmsFailure::HelperOlder);
                }
                let (backend, connector) = (self.backend(), *connector);
                match KmsEncoder::new(
                    backend,
                    (device, connector),
                    codec,
                    framerate,
                    kbps,
                    gop,
                    max_size,
                ) {
                    Ok(encoder) => Ok(Box::new(encoder)),
                    Err(failure) => {
                        cpu_replaces_gpu(failure, codec)?;
                        let picture = Scanout::open(device, connector)?;
                        let encoder = SoftwareEncoder::new(picture, framerate, kbps)?;
                        Ok(Box::new(encoder))
                    }
                }
            }
            Self::X11 { output, .. } => {
                let wanted = Wanted {
                    codec,
                    framerate,
                    kbps,
                    gop,
                    max_size,
                };
                x11::open(output, self.backend(), wanted)
            }
        }
    }
}

/// Whether the CPU takes over from a GPU whose pipeline would not open, or else
/// the failure to report. The CPU encodes H.264 only. A capture failure
/// still goes to the caller, which can reopen the display.
pub(super) fn cpu_replaces_gpu(failure: KmsFailure, codec: VideoCodec) -> Result<(), KmsFailure> {
    match (failure, codec) {
        (KmsFailure::EncoderUnavailable | KmsFailure::FormatUnsupported, VideoCodec::H264) => {
            Ok(())
        }
        // Who asks goes on to H.264 only when it is the encoder that is
        // missing.
        (KmsFailure::FormatUnsupported, VideoCodec::H265) => Err(KmsFailure::EncoderUnavailable),
        (failure, _) => Err(failure),
    }
}

impl fmt::Display for CaptureTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Drm { device, .. } => f.write_str(device),
            Self::X11 { output, .. } => write!(f, "the X output {output}"),
        }
    }
}

/// What the probe opens, in order, when the user picked the display `pick`
/// or none.
pub(super) fn probe_targets(pick: Option<String>) -> Vec<CaptureTarget> {
    let displays = Display::all().unwrap_or_default();
    let selected = DisplaySelector::new(pick).select(displays).ok().flatten();
    let mut targets = targets_for(selected.as_ref().map(Display::target));
    targets.retain(|target| match target {
        CaptureTarget::Drm { device, .. } => Path::new(device).exists(),
        CaptureTarget::X11 { .. } => true,
    });
    targets
}

/// The targets that prove capture of the display that the stream selects. An
/// output of the X screen is the only place of its picture, so nothing else
/// proves it. A scanout proves its card, through any connector of it; the
/// cards a machine usually has come after it, and alone while no display is
/// selected.
fn targets_for(selected: Option<&CaptureTarget>) -> Vec<CaptureTarget> {
    let card = match selected {
        Some(output @ CaptureTarget::X11 { .. }) => return vec![output.clone()],
        Some(CaptureTarget::Drm { device, .. }) => Some(device.clone()),
        None => None,
    };
    let first_connector = |device| CaptureTarget::Drm {
        device,
        connector: 0,
    };
    probe_order(card).into_iter().map(first_connector).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(number: u32, connector: u32) -> CaptureTarget {
        CaptureTarget::Drm {
            device: format!("/dev/dri/card{number}"),
            connector,
        }
    }

    #[test]
    fn the_probe_of_an_x_output_opens_nothing_else() {
        // A scanout of another GPU says nothing about the X screen, and the
        // output needs no helper that could fail the probe.
        let output = CaptureTarget::X11 {
            output: "HDMI-0".into(),
            nvidia: true,
        };
        assert_eq!(targets_for(Some(&output)), [output]);
    }

    #[test]
    fn the_cpu_replaces_only_a_gpu_without_an_encoder_for_the_display() {
        use KmsFailure::{EncoderUnavailable, FormatUnsupported, PipelineFailed};
        for missing in [EncoderUnavailable, FormatUnsupported] {
            assert_eq!(cpu_replaces_gpu(missing, VideoCodec::H264), Ok(()));
            // The caller then asks for H.264.
            let h265 = cpu_replaces_gpu(missing, VideoCodec::H265);
            assert_eq!(h265, Err(EncoderUnavailable));
        }
        for codec in [VideoCodec::H264, VideoCodec::H265] {
            let passing = cpu_replaces_gpu(PipelineFailed, codec);
            assert_eq!(passing, Err(PipelineFailed));
        }
    }

    #[test]
    fn the_probe_of_a_scanout_opens_its_card_first() {
        assert_eq!(targets_for(Some(&card(0, 95)))[0], card(0, 0));
    }
}
