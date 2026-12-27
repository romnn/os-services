use std::fmt;

/// Why video cannot register yet. The session keeps its other services and
/// probes again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureFailure {
    /// The hardware H.264 encoder that this computer has does not open now.
    #[cfg(not(target_os = "linux"))]
    EncoderUnavailable,
    /// The KMS capture pipeline would not open.
    #[cfg(target_os = "linux")]
    Kms(super::kms::KmsFailure),
    /// macOS has not granted this build Screen Recording. Video stays
    /// unregistered until it does, so the KVM keeps HDMI capture.
    #[cfg(target_os = "macos")]
    ScreenRecordingNotGranted,
}

impl CaptureFailure {
    /// Whether the user is asked to update the capture helper. The probe
    /// finds that before it opens anything and writes nothing to the log.
    pub fn waits_for_helper(&self) -> bool {
        #[cfg(target_os = "linux")]
        let waits = *self == Self::Kms(super::kms::KmsFailure::HelperOlder);
        #[cfg(not(target_os = "linux"))]
        let waits = false;
        waits
    }
}

impl fmt::Display for CaptureFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(not(target_os = "linux"))]
            Self::EncoderUnavailable => f.write_str("the hardware H.264 encoder does not open now"),
            #[cfg(target_os = "linux")]
            Self::Kms(failure) => failure.fmt(f),
            #[cfg(target_os = "macos")]
            Self::ScreenRecordingNotGranted => {
                f.write_str("this build has no Screen Recording grant; if it is listed, re-add it")
            }
        }
    }
}

impl std::error::Error for CaptureFailure {}
