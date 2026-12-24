//! What the worker opens to capture a display: its `CaptureTarget`, behind
//! one interface for the scanout of a DRM connector and for an output of the
//! X screen. The probe, the H.265 check and the stream all open a target
//! here, so what a source needs is asked in one place.

use super::capture::{probe_order, Backend, KmsEncoder, KmsFailure, Pull};
use super::x11_nvenc::X11Encoder;
use crate::protocol::VideoCodec;
use crate::supervisor::linux::{helper, Helper};
use crate::video::display::{find_online, CaptureTarget, Display, DisplaySelector};
use std::{error::Error, fmt, path::Path};

/// An open capture of one display, and its encoder.
pub trait Capture {
    /// The size of the stream.
    fn size(&self) -> (usize, usize);
    /// The encoder the pipeline opened: `Backend::encoder`, or openh264.
    fn encoder_name(&self) -> String;
    /// Changes the frame rate and bitrate of the running encoder and keeps
    /// its stream. False when the encoder cannot change them in place.
    fn set_rate(&mut self, framerate: i32, kbps: i32) -> bool;
    /// Waits for the next frame and encodes it; `callback` receives each
    /// finished access unit with its keyframe flag and capture time.
    fn next(&mut self, force_idr: bool, callback: &mut dyn FnMut(&[u8], bool, u64)) -> Pull;
    fn snapshot_size(&self) -> (usize, usize);
    /// Reads what the display shows as XRGB8888 rows of `width` * 4 bytes,
    /// with the pointer on top when `pointer` is true. None when the read
    /// failed; the log says why.
    fn snapshot(&mut self, pointer: bool) -> Option<Vec<u8>>;
}

/// Each method is the encoder's own of that name.
impl Capture for KmsEncoder {
    fn size(&self) -> (usize, usize) {
        (self.width as usize, self.height as usize)
    }

    fn encoder_name(&self) -> String {
        KmsEncoder::encoder_name(self)
    }

    fn set_rate(&mut self, framerate: i32, kbps: i32) -> bool {
        KmsEncoder::set_rate(self, framerate, kbps)
    }

    fn next(&mut self, force_idr: bool, callback: &mut dyn FnMut(&[u8], bool, u64)) -> Pull {
        KmsEncoder::next(self, force_idr, callback)
    }

    fn snapshot_size(&self) -> (usize, usize) {
        KmsEncoder::snapshot_size(self)
    }

    fn snapshot(&mut self, pointer: bool) -> Option<Vec<u8>> {
        KmsEncoder::snapshot(self, pointer)
    }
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
            // NVENC reads the copies of the X screen.
            Self::X11 { .. } => Backend::Nvenc,
        }
    }

    /// Opens the capture and its encoder. Only a grab of the scanout runs the
    /// capture helper, so only that asks for a helper of this build.
    pub fn open(
        &self,
        codec: VideoCodec,
        framerate: i32,
        kbps: i32,
        gop: i32,
    ) -> Result<Box<dyn Capture>, KmsFailure> {
        match self {
            Self::Drm { device, connector } => {
                if helper() == Helper::Older {
                    return Err(KmsFailure::HelperOlder);
                }
                let backend = self.backend();
                let encoder =
                    KmsEncoder::new(backend, device, *connector, codec, framerate, kbps, gop)?;
                Ok(Box::new(encoder))
            }
            Self::X11 { output } => {
                let encoder = X11Encoder::new(output, codec, framerate, kbps, gop)?;
                Ok(Box::new(encoder))
            }
        }
    }
}

impl fmt::Display for CaptureTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Drm { device, .. } => f.write_str(device),
            Self::X11 { output } => write!(f, "the X output {output}"),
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
        };
        assert_eq!(targets_for(Some(&output)), [output]);
    }

    #[test]
    fn the_probe_of_a_scanout_opens_its_card_first() {
        assert_eq!(
            targets_for(Some(&card(0, 95))),
            [card(0, 0), card(1, 0), card(2, 0)]
        );
        assert_eq!(targets_for(None), [card(1, 0), card(0, 0), card(2, 0)]);
    }
}
