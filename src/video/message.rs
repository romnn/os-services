//! What a viewer learns with each picture, inside the video, so that a KVM
//! passes it on without knowing it: which positions of the mouse reach the
//! display, who draws the pointer, how long the picture took here and, on a
//! direct connection, which display choice it answers. PROTOCOL.md describes the message.

use super::{annex_b::before_picture, clock::now_us};
use crate::protocol::VideoCodec;

/// Tells the message from other user data. Its value is random.
const UUID: [u8; 16] = [
    0x6b, 0x1e, 0x0f, 0x5d, 0x52, 0xa7, 0x4c, 0x39, 0x9d, 0x84, 0x2f, 0xc6, 0x71, 0xe8, 0x3a, 0x95,
];
/// The largest value of a field.
const MOST: u16 = 0x7fff;

/// The first and the last position of the viewer's mouse that reach the display,
/// from left to right and from top to bottom.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Reach {
    pub x: (u16, u16),
    pub y: (u16, u16),
}

impl Reach {
    /// Every position, for a display that is the whole desktop.
    pub const ALL: Self = Self {
        x: (0, MOST),
        y: (0, MOST),
    };

    /// No position, for a display that the mouse cannot get to. A viewer up to version
    /// 1.0.0 takes a first position after the last one for all of them.
    pub const NONE: Self = Self {
        x: (MOST, 0),
        y: (MOST, 0),
    };

    /// Whether this position is one of them.
    pub fn has(&self, x: u32, y: u32) -> bool {
        let is_in = |at, (first, last): (u16, u16)| (first.into()..=last.into()).contains(&at);
        is_in(x, self.x) && is_in(y, self.y)
    }
}

/// `unit` with the message in front of its picture, which the screen showed at
/// `shown_us` on the clock of `video::clock` and which is sent now. None for one
/// that has no picture. `pointer` is true when the capture includes the
/// pointer, even when the desktop hides it.
pub fn mark(
    codec: VideoCodec,
    unit: &[u8],
    reach: Reach,
    shown_us: Option<u64>,
    choice: Option<u32>,
    pointer: bool,
) -> Option<Vec<u8>> {
    // For a moment that lies ahead, the time is unknown, and not zero.
    let took_us = shown_us.and_then(|shown| now_us().checked_sub(shown));
    insert(codec, unit, reach, took_us, choice, pointer)
}

fn insert(
    codec: VideoCodec,
    unit: &[u8],
    reach: Reach,
    took_us: Option<u64>,
    choice: Option<u32>,
    pointer: bool,
) -> Option<Vec<u8>> {
    const USER_DATA_UNREGISTERED: u8 = 5;
    // The encoder's own units before the picture stay the first ones: a
    // delimiter and a buffering period have to be.
    let (head, picture) = unit.split_at(before_picture(codec, unit)?);
    let start = &[0, 0, 0, 1];
    let header: &[u8] = match codec {
        VideoCodec::H264 => &[0x06],
        // A prefix SEI message of layer 0 and the lowest sub-layer.
        VideoCodec::H265 => &[0x4e, 0x01],
    };
    let Reach { x, y } = reach;
    let mut fields = vec![x.0, x.1, y.0, y.1];
    // The choice needs a time field even when the time is unknown. Only
    // then is the largest value reserved for that case.
    let limit = MOST - u16::from(choice.is_some());
    let tenths = took_us.map(|took| ((took + 50) / 100).min(limit.into()) as u16);
    if let Some(number) = choice {
        fields.extend([
            tenths.unwrap_or(MOST),
            (number >> 15) as u16,
            number as u16 & MOST,
        ]);
    } else {
        fields.extend(tenths);
    }
    // Older viewers mask off the high bits. Only the first field can be
    // zero, between the UUID's 0x95 and a byte of at least 0x80, so no
    // start code or emulation prevention byte can appear.
    let mut fields: Vec<u8> = fields
        .iter()
        .flat_map(|field| (field | 0x8000).to_be_bytes())
        .collect();
    if !pointer {
        fields[0] &= 0x7f;
    }
    let payload = &[USER_DATA_UNREGISTERED, (UUID.len() + fields.len()) as u8];
    // Its stop bit ends the message.
    let stop = &[0x80];
    let parts = [head, start, header, payload, &UUID, &fields, stop, picture];
    Some(parts.concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_message_comes_right_before_the_picture() {
        let reach = Reach {
            x: (0, 16383),
            y: (0, 32767),
        };
        // The positions, then 7.4 ms.
        let fields = [
            0x80, 0x00, 0xbf, 0xff, 0x80, 0x00, 0xff, 0xff, 0x80, 74, 0x80,
        ];
        // A delimiter, a buffering period and a slice of H.264.
        let head = [0, 0, 0, 1, 0x09, 0xf0, 0, 0, 1, 0x06, 0x00, 0x01, 0x80];
        let slice = [0, 0, 1, 0x65, 0x88];
        let unit = [&head[..], &slice].concat();
        let marked = insert(VideoCodec::H264, &unit, reach, Some(7_380), None, true);
        let message = [&[0, 0, 0, 1, 0x06, 5, 26][..], &UUID, &fields].concat();
        assert_eq!(marked, Some([&head[..], &message, &slice].concat()));

        let slice = [0, 0, 0, 1, 0x26, 0x01, 0xaf];
        let marked = insert(VideoCodec::H265, &slice, reach, None, None, true);
        let head = [0, 0, 0, 1, 0x4e, 0x01, 5, 24];
        let message = [&head[..], &UUID, &fields[..8], &[0x80]].concat();
        assert_eq!(marked, Some([&message[..], &slice].concat()));

        // Parameter sets alone.
        let sets = [0, 0, 1, 0x67, 0x42];
        assert_eq!(
            insert(VideoCodec::H264, &sets, reach, None, None, true),
            None
        );
    }

    #[test]
    fn leaving_the_pointer_to_the_viewer_changes_only_one_bit() {
        for (codec, slice, offset) in [
            (VideoCodec::H264, &[0, 0, 1, 0x65, 0x88][..], 7 + UUID.len()),
            (VideoCodec::H265, &[0, 0, 1, 0x26, 1, 0xaf], 8 + UUID.len()),
        ] {
            for reach in [Reach::ALL, Reach::NONE] {
                for choice in [None, Some(0)] {
                    let picture =
                        |pointer| insert(codec, slice, reach, None, choice, pointer).unwrap();
                    let mut separate = picture(false);
                    assert_eq!(separate[offset] & 0x80, 0);
                    let payload = &separate[offset - UUID.len()..separate.len() - slice.len() - 1];
                    assert!(payload
                        .windows(3)
                        .all(|bytes| bytes[..2] != [0, 0] || bytes[2] > 3));
                    separate[offset] |= 0x80;
                    assert_eq!(separate, picture(true));
                }
            }
        }
    }

    #[test]
    fn a_choice_follows_the_time_even_when_it_is_unknown() {
        let slice = [0, 0, 1, 0x26, 1, 0xaf];
        let choice = Some((0x4567 << 15) | 0x1234);
        for (took, time) in [
            (None, [0xff, 0xff]),
            (Some(7_380), [0x80, 74]),
            (Some(4_000_000), [0xff, 0xfe]),
        ] {
            let marked = insert(VideoCodec::H265, &slice, Reach::ALL, took, choice, true).unwrap();
            assert_eq!(marked[7], 30);
            let tail = [&time[..], &[0xc5, 0x67, 0x92, 0x34, 0x80], &slice].concat();
            assert!(marked.ends_with(&tail));
        }
    }

    /// A viewer tells it by the first position, which comes after the last one.
    #[test]
    fn a_display_without_the_mouse_names_no_position() {
        let slice = [0, 0, 1, 0x65, 0x88];
        let marked = insert(VideoCodec::H264, &slice, Reach::NONE, None, None, true).unwrap();
        let fields = [0xff, 0xff, 0x80, 0x00, 0xff, 0xff, 0x80, 0x00, 0x80];
        assert!(marked.ends_with(&[&fields[..], &slice].concat()));
    }

    /// A time that no field holds must not read as a short one.
    #[test]
    fn a_long_time_stays_a_long_one() {
        for (took_us, field) in [
            (0, [0x80, 0]),
            (3_276_700, [0xff, 0xff]),
            (u64::MAX / 2, [0xff, 0xff]),
        ] {
            let slice = [0, 0, 1, 0x65, 0x88];
            let marked = insert(
                VideoCodec::H264,
                &slice,
                Reach::ALL,
                Some(took_us),
                None,
                true,
            )
            .unwrap();
            let (message, _) = marked.split_at(marked.len() - slice.len());
            assert!(message.ends_with(&[field[0], field[1], 0x80]), "{took_us}");
        }
    }

    /// The units that OpenH264 writes, with the message where a decoder takes it.
    #[test]
    fn the_message_fits_among_the_units_of_an_encoder() {
        use crate::video::openh264::OpenH264;
        use std::time::Instant;
        use yuv::{YuvChromaSubsampling, YuvPlanarImageMut};

        let mut encoder = OpenH264::new((320, 240), 60, 2_000).unwrap();
        let picture = YuvPlanarImageMut::alloc(320, 240, YuvChromaSubsampling::Yuv420);
        let picture = picture.to_fixed();
        for (keyframe, kinds) in [(true, &[7, 8, 6, 5][..]), (false, &[6, 1])] {
            let encoded = encoder.encode(&picture, false, keyframe, Instant::now());
            let unit = encoded.unwrap().unwrap().data;
            let marked =
                insert(VideoCodec::H264, unit, Reach::ALL, Some(5_000), None, true).unwrap();
            let starts = marked.windows(4).filter(|bytes| bytes[..3] == [0, 0, 1]);
            let mut found: Vec<_> = starts.map(|bytes| bytes[3] & 0x1f).collect();
            // One picture can have several slices.
            found.dedup();
            assert_eq!(found, kinds);
        }
    }
}
