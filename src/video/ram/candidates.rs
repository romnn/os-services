//! Which encoders to try, and in which order.

use crate::{protocol::VideoCodec, video::openh264};

/// The encoders in the order to try them. One that fails goes to the end, so the
/// one that works is the first the next time, and one that opens but encodes no
/// real picture does not come back again and again.
///
/// Those behind OpenH264 on the CPU failed. They get another chance when the next
/// viewer comes or the size changes: an encoder can refuse one size only, and
/// one whose driver is updated works again later.
pub struct Candidates {
    names: Vec<&'static str>,
    size: (usize, usize),
}

impl Candidates {
    /// Begins with these names of FFmpeg.
    pub const fn new(names: Vec<&'static str>) -> Self {
        Self {
            names,
            size: (0, 0),
        }
    }

    /// Those to try for pictures of this size. OpenH264 has no H.265.
    pub fn of(&mut self, codec: VideoCodec, size: (usize, usize)) -> Vec<&'static str> {
        if self.size != size {
            self.size = size;
            self.forget_failures();
        }
        let part = match codec {
            VideoCodec::H264 => "h264",
            VideoCodec::H265 => "hevc",
        };
        let hopeful = self.names.split_inclusive(|&name| name == openh264::NAME);
        let hopeful = hopeful.take(1).flatten().copied();
        hopeful.filter(|name| name.contains(part)).collect()
    }

    pub fn failed(&mut self, name: &str) {
        if let Some(index) = self.names.iter().position(|&other| other == name) {
            self.names[index..].rotate_left(1);
        }
    }

    /// Gives those that failed another chance, after the others and before the CPU.
    pub fn forget_failures(&mut self) {
        self.failed(openh264::NAME);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use VideoCodec::{H264, H265};

    const SMALL: (usize, usize) = (1920, 1080);
    const LARGE: (usize, usize) = (5120, 2880);

    fn candidates() -> Candidates {
        let names = ["h264_a", "hevc_a", "h264_b", "hevc_b", openh264::NAME];
        Candidates::new(names.to_vec())
    }

    #[test]
    fn the_one_that_works_stays_first() {
        let mut candidates = candidates();
        assert_eq!(candidates.of(H264, SMALL), ["h264_a", "h264_b", "openh264"]);
        candidates.failed("h264_a");
        assert_eq!(candidates.of(H264, SMALL), ["h264_b", "openh264"]);
        candidates.forget_failures();
        assert_eq!(candidates.of(H264, SMALL), ["h264_b", "h264_a", "openh264"]);
    }

    #[test]
    fn the_cpu_encodes_until_the_size_changes_or_a_viewer_comes() {
        let mut candidates = candidates();
        assert_eq!(candidates.of(H265, LARGE), ["hevc_a", "hevc_b"]);
        for name in ["hevc_a", "hevc_b", "h264_a", "h264_b"] {
            candidates.failed(name);
        }
        assert!(candidates.of(H265, LARGE).is_empty());
        assert_eq!(candidates.of(H264, LARGE), ["openh264"]);
        assert_eq!(candidates.of(H265, SMALL), ["hevc_a", "hevc_b"]);
        candidates.failed("hevc_a");
        candidates.failed("hevc_b");
        candidates.forget_failures();
        assert_eq!(candidates.of(H265, SMALL), ["hevc_a", "hevc_b"]);
    }

    #[test]
    fn the_cpu_that_failed_is_tried_again() {
        let mut candidates = candidates();
        candidates.failed("h264_a");
        candidates.failed(openh264::NAME);
        assert_eq!(
            candidates.of(H264, (0, 0)),
            ["h264_b", "h264_a", "openh264"]
        );
    }
}
