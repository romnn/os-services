//! What a viewer learns with each picture, inside the video, so that a KVM
//! passes it on without knowing it: which positions of the mouse reach the
//! display, who draws the pointer, how long the picture took here, when the screen
//! showed what changed in it and, on a direct connection, which display choice it
//! answers.
//! PROTOCOL.md describes the message.

use super::{annex_b::before_picture, clock::now_us, scene::Scene};
use crate::protocol::VideoCodec;

/// Tells the message from other user data. Its value is random.
const UUID: [u8; 16] = [
    0x6b, 0x1e, 0x0f, 0x5d, 0x52, 0xa7, 0x4c, 0x39, 0x9d, 0x84, 0x2f, 0xc6, 0x71, 0xe8, 0x3a, 0x95,
];
/// The largest value of a field.
const MOST: u16 = 0x7fff;
/// In place of the number of a display choice, when the picture answers none.
pub const NO_CHOICE: u32 = (1 << 30) - 1;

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

/// Writes the messages of the pictures that one viewer or KVM gets.
#[derive(Default)]
pub struct Marker {
    /// The change that the last picture showed.
    changed_us: Option<u64>,
}

impl Marker {
    /// `unit` with the message in front of its picture, which is sent now.
    /// None for one that has no picture.
    ///
    /// The time it took counts from the change for the first picture that shows
    /// that, and from `found_us` for one that shows a still screen again: then the
    /// sender found that the screen still shows it.
    /// Both are on the clock of `video::clock`.
    pub fn mark(
        &mut self,
        codec: VideoCodec,
        unit: &[u8],
        reach: Reach,
        scene: Scene,
        found_us: u64,
        choice: Option<u32>,
    ) -> Option<Vec<u8>> {
        let is_repeat = scene.changed_us == self.changed_us;
        let start = scene
            .changed_us
            .map(|at| if is_repeat { found_us } else { at });
        // For a moment that lies ahead, the time is unknown, and not zero.
        let took_us = start.and_then(|start| now_us().checked_sub(start));
        let marked = insert(codec, unit, reach, scene, took_us, choice)?;
        self.changed_us = scene.changed_us;
        Some(marked)
    }
}

fn insert(
    codec: VideoCodec,
    unit: &[u8],
    reach: Reach,
    scene: Scene,
    took_us: Option<u64>,
    choice: Option<u32>,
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
    // The largest time means that it is unknown.
    let tenths = took_us.map(|took| ((took + 50) / 100).min(u64::from(MOST) - 1) as u16);
    let choice = choice.unwrap_or(NO_CHOICE);
    let mut fields = vec![
        x.0,
        x.1,
        y.0,
        y.1,
        tenths.unwrap_or(MOST),
        (choice >> 15) as u16,
        choice as u16 & MOST,
    ];
    if let Some(changed) = scene.changed_us {
        fields.extend([30, 15, 0].map(|shift| (changed >> shift) as u16 & MOST));
    }
    // Older viewers mask off the high bits. Only the first field can be
    // zero, between the UUID's 0x95 and a byte of at least 0x80, so no
    // start code or emulation prevention byte can appear.
    let mut fields: Vec<u8> = fields
        .iter()
        .flat_map(|field| (field | 0x8000).to_be_bytes())
        .collect();
    if !scene.pointer {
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

    /// A picture with the pointer, of a change at a moment that has bits in each of
    /// its three fields.
    const SCENE: Scene = Scene {
        changed_us: Some((0x1234 << 30) | (0x0056 << 15) | 0x4000),
        pointer: true,
    };
    const CHANGED: [u8; 6] = [0x92, 0x34, 0x80, 0x56, 0xc0, 0x00];
    const UNKNOWN: Scene = Scene {
        changed_us: None,
        ..SCENE
    };

    #[test]
    fn the_message_comes_right_before_the_picture() {
        let reach = Reach {
            x: (0, 16383),
            y: (0, 32767),
        };
        // The positions, then 7.4 ms and no choice.
        let fields = [
            0x80, 0x00, 0xbf, 0xff, 0x80, 0x00, 0xff, 0xff, 0x80, 74, 0xff, 0xff, 0xff, 0xff,
        ];
        // A delimiter, a buffering period and a slice of H.264.
        let head = [0, 0, 0, 1, 0x09, 0xf0, 0, 0, 1, 0x06, 0x00, 0x01, 0x80];
        let slice = [0, 0, 1, 0x65, 0x88];
        let unit = [&head[..], &slice].concat();
        let marked = insert(VideoCodec::H264, &unit, reach, SCENE, Some(7_380), None);
        let start = [0, 0, 0, 1, 0x06, 5, 36];
        let message = [&start[..], &UUID, &fields, &CHANGED, &[0x80]].concat();
        assert_eq!(marked, Some([&head[..], &message, &slice].concat()));

        // The message ends before a moment that is not known.
        let slice = [0, 0, 0, 1, 0x26, 0x01, 0xaf];
        let marked = insert(VideoCodec::H265, &slice, reach, UNKNOWN, Some(7_380), None);
        let start = [0, 0, 0, 1, 0x4e, 0x01, 5, 30];
        let message = [&start[..], &UUID, &fields, &[0x80]].concat();
        assert_eq!(marked, Some([&message[..], &slice].concat()));

        // Parameter sets alone.
        let sets = [0, 0, 1, 0x67, 0x42];
        assert_eq!(
            insert(VideoCodec::H264, &sets, reach, SCENE, None, None),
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
                for (choice, changed_us) in [(None, None), (Some(0), Some(0))] {
                    let picture = |pointer| {
                        let scene = Scene {
                            changed_us,
                            pointer,
                        };
                        insert(codec, slice, reach, scene, Some(0), choice).unwrap()
                    };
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

    /// A time that no field holds must not read as a short one or as an unknown one.
    #[test]
    fn a_choice_follows_the_time_however_long_that_is() {
        let slice = [0, 0, 1, 0x26, 1, 0xaf];
        let choice = Some((0x4567 << 15) | 0x1234);
        for (took_us, time) in [
            (None, [0xff, 0xff]),
            (Some(0), [0x80, 0]),
            (Some(7_380), [0x80, 74]),
            (Some(3_276_600), [0xff, 0xfe]),
            (Some(u64::MAX / 2), [0xff, 0xfe]),
        ] {
            let marked = insert(
                VideoCodec::H265,
                &slice,
                Reach::ALL,
                UNKNOWN,
                took_us,
                choice,
            )
            .unwrap();
            assert_eq!(marked[7], 30);
            let tail = [&time[..], &[0xc5, 0x67, 0x92, 0x34, 0x80], &slice].concat();
            assert!(marked.ends_with(&tail), "{took_us:?}");
        }
    }

    /// The moment keeps its lower 45 bits, which are more than a year.
    #[test]
    fn a_moment_has_three_fields() {
        let slice = [0, 0, 1, 0x65, 0x88];
        for (changed_us, fields) in [
            (0, [0x80, 0, 0x80, 0, 0x80, 0]),
            (1, [0x80, 0, 0x80, 0, 0x80, 1]),
            ((1 << 45) - 1, [0xff; 6]),
            (1 << 45, [0x80, 0, 0x80, 0, 0x80, 0]),
        ] {
            let scene = Scene {
                changed_us: Some(changed_us),
                pointer: true,
            };
            let marked = insert(VideoCodec::H264, &slice, Reach::ALL, scene, None, None).unwrap();
            assert!(marked.ends_with(&[&fields[..], &[0x80], &slice].concat()));
        }
    }

    /// A viewer tells it by the first position, which comes after the last one.
    #[test]
    fn a_display_without_the_mouse_names_no_position() {
        let slice = [0, 0, 1, 0x65, 0x88];
        let marked = insert(VideoCodec::H264, &slice, Reach::NONE, UNKNOWN, None, None).unwrap();
        let fields = [0xff, 0xff, 0x80, 0x00, 0xff, 0xff, 0x80, 0x00];
        assert_eq!(marked[7 + UUID.len()..][..fields.len()], fields);
    }

    /// A change that waited for its picture counts with the wait, and only once.
    #[test]
    fn the_time_counts_from_the_change_for_its_first_picture_alone() {
        const SECOND: u64 = 1_000_000;
        let slice = [0, 0, 1, 0x65, 0x88];
        let mut marker = Marker::default();
        let mut tenths = |changed_us, found_us| {
            let scene = Scene {
                changed_us,
                pointer: true,
            };
            let codec = VideoCodec::H264;
            let marked = marker.mark(codec, &slice, Reach::ALL, scene, found_us, None);
            let time = marked.unwrap()[7 + UUID.len() + 8..][..2]
                .try_into()
                .unwrap();
            u16::from_be_bytes(time) & MOST
        };
        let changed = now_us();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let found = now_us();
        // The time is rounded to a tenth of a millisecond.
        let counts_from = |start, tenths| {
            let took = u64::from(tenths) * 100;
            took + 50 >= found - start && took <= now_us() - start + 50
        };
        assert!(counts_from(changed, tenths(Some(changed), found)));
        assert!(counts_from(found, tenths(Some(changed), found)));
        assert!(counts_from(changed + 1, tenths(Some(changed + 1), found)));
        // Nobody knows when it changed, or the system says that it did not yet.
        assert_eq!(tenths(None, found), MOST);
        assert_eq!(tenths(Some(found + 3_600 * SECOND), found), MOST);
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
            let codec = VideoCodec::H264;
            let marked = insert(codec, unit, Reach::ALL, SCENE, Some(5_000), None).unwrap();
            let starts = marked.windows(4).filter(|bytes| bytes[..3] == [0, 0, 1]);
            let mut found: Vec<_> = starts.map(|bytes| bytes[3] & 0x1f).collect();
            // One picture can have several slices.
            found.dedup();
            assert_eq!(found, kinds);
        }
    }
}
