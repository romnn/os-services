//! Annex-B access units: start-code framing, NAL types, and the parameter
//! sets a decoder needs before an IDR. The KMS pipeline only asks whether a
//! unit carries parameter sets, and where its picture starts; the rest serves
//! the RAM pipeline.
#![cfg_attr(target_os = "linux", allow(dead_code))]

use crate::protocol::VideoCodec;

/// True when a packet starts with a start code. FFmpeg's encoders write
/// Annex B when the codec context has no global header.
pub fn is_annex_b(packet: &[u8]) -> bool {
    packet.starts_with(&[0, 0, 1]) || packet.starts_with(&[0, 0, 0, 1])
}

fn nal_type(codec: VideoCodec, first_byte: u8) -> u8 {
    match codec {
        VideoCodec::H264 => first_byte & 0x1f,
        VideoCodec::H265 => (first_byte >> 1) & 0x3f,
    }
}

pub fn unit_has_idr(codec: VideoCodec, data: &[u8]) -> bool {
    annex_b_nals(data).any(|nal| match codec {
        VideoCodec::H264 => nal_type(codec, nal[0]) == 5,
        // IDR_W_RADL, IDR_N_LP, and CRA
        VideoCodec::H265 => matches!(nal_type(codec, nal[0]), 19..=21),
    })
}

fn is_parameter_set(codec: VideoCodec, first_byte: u8) -> bool {
    match codec {
        // SPS, PPS
        VideoCodec::H264 => matches!(nal_type(codec, first_byte), 7 | 8),
        // VPS, SPS, PPS
        VideoCodec::H265 => matches!(nal_type(codec, first_byte), 32..=34),
    }
}

pub fn unit_has_parameter_sets(codec: VideoCodec, data: &[u8]) -> bool {
    // They come before the picture, which can be long.
    let head = &data[..before_picture(codec, data).unwrap_or(data.len())];
    let has = |t| annex_b_nals(head).any(|nal| nal_type(codec, nal[0]) == t);
    match codec {
        VideoCodec::H264 => has(7) && has(8),
        VideoCodec::H265 => has(32) && has(33) && has(34),
    }
}

/// Where the first unit with picture data starts, with its start code. The
/// encoder's delimiter, parameter sets and messages come before it.
pub fn before_picture(codec: VideoCodec, data: &[u8]) -> Option<usize> {
    let mut from = 0;
    loop {
        let (start, start_len) = find_start_code(data, from)?;
        from = start + start_len;
        let kind = nal_type(codec, *data.get(from)?);
        let is_picture = match codec {
            VideoCodec::H264 => matches!(kind, 1..=5),
            VideoCodec::H265 => kind < 32,
        };
        if is_picture {
            return Some(start);
        }
    }
}

/// Corrects which picture a Mac's H.265 picture refers to where the picture number
/// starts again, every 2048 pictures.
///
/// Each picture names the one before it, with which a decoder drops all others. There,
/// VideoToolbox takes set 0 of the sequence instead, which names the four before, and no
/// decoder can show that picture. Set 1 names only the one before.
#[cfg(any(test, target_os = "macos"))]
#[derive(Default)]
pub struct References {
    /// The sequence has these sets.
    has_sets: bool,
    /// The last picture named the one before it, and no other.
    only_one: bool,
}

#[cfg(any(test, target_os = "macos"))]
impl References {
    /// Every picture of the encoder has to come through here, in order.
    pub fn correct(&mut self, unit: &mut [u8]) {
        const ONLY_THE_ONE_BEFORE: u8 = 0b0001_0111;
        let Some(start) = before_picture(VideoCodec::H265, unit) else {
            return;
        };
        let (head, picture) = unit.split_at_mut(start);
        let sequence = annex_b_nals(head).find(|nal| nal_type(VideoCodec::H265, nal[0]) == 33);
        if let Some(sequence) = sequence {
            self.has_sets = has_sets_of_four_and_one(sequence);
        }
        let header = if picture[2] == 1 { 3 } else { 4 };
        let Some([kind, _, slice, number, references, ..]) = picture.get_mut(header..) else {
            return;
        };
        // The first slice of a picture that refers to others. Before the references, its
        // header has only the 11 bits of the number, so they start with a byte.
        let refers = nal_type(VideoCodec::H265, *kind) < 16 && *slice >> 3 == 0b11010;
        let starts_again = *slice & 0b111 == 0 && *number == 0;
        // One bit for a set of the sequence, and two for which of the four.
        let is_set_0 = *references >> 5 == 0b100;
        if refers && starts_again && is_set_0 && self.has_sets && self.only_one {
            *references |= 0b001 << 5;
        }
        self.only_one = refers && *references == ONLY_THE_ONE_BEFORE;
    }
}

/// Whether the parameters of a sequence have four sets of references, of which the first
/// names the four pictures before and the second only one.
#[cfg(any(test, target_os = "macos"))]
fn has_sets_of_four_and_one(sequence: &[u8]) -> bool {
    // The number of sets, and the first two of them.
    const SETS: u32 = 0b00_1010_0101_1111_1111_1001_0111;
    let mut last = 0;
    let mut bits = sequence
        .iter()
        .flat_map(|byte| (0..8).rev().map(move |bit| u32::from(byte >> bit & 1)));
    bits.any(|bit| {
        last = (last << 1 | bit) & ((1 << 26) - 1);
        last == SETS
    })
}

pub fn extract_parameter_sets(codec: VideoCodec, data: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    for nal in annex_b_nals(data) {
        if is_parameter_set(codec, nal[0]) {
            output.extend_from_slice(&[0, 0, 0, 1]);
            output.extend_from_slice(nal);
        }
    }
    output
}

fn annex_b_nals(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut current = find_start_code(data, 0);
    std::iter::from_fn(move || loop {
        let (start, start_len) = current?;
        let nal_start = start + start_len;
        current = find_start_code(data, nal_start);
        let nal_end = current.map_or(data.len(), |(offset, _)| offset);
        if nal_start < nal_end {
            return Some(&data[nal_start..nal_end]);
        }
    })
}

fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut offset = from;
    while offset + 3 <= data.len() {
        if offset + 4 <= data.len() && data[offset..offset + 4] == [0, 0, 0, 1] {
            return Some((offset, 4));
        }
        if data[offset..offset + 3] == [0, 0, 1] {
            return Some((offset, 3));
        }
        offset += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_annex_b_from_length_prefixes() {
        assert!(is_annex_b(&[0, 0, 0, 1, 0x65, 1]));
        assert!(is_annex_b(&[0, 0, 1, 0x65, 1]));
        assert!(!is_annex_b(&[0, 0, 0, 3, 0x67, 1, 2]));
    }

    #[test]
    fn finds_nal_types() {
        let unit = [0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3];
        assert!(unit_has_parameter_sets(VideoCodec::H264, &unit));
        assert!(unit_has_idr(VideoCodec::H264, &unit));
        // HEVC IDR_W_RADL + VPS/SPS/PPS
        let hevc = [
            0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 2, 0, 0, 1, 0x44, 3, 0, 0, 0, 1, 0x26, 4,
        ];
        assert!(unit_has_parameter_sets(VideoCodec::H265, &hevc));
        assert!(unit_has_idr(VideoCodec::H265, &hevc));
        assert!(!unit_has_idr(VideoCodec::H264, &hevc));
        let hevc_cra = [0, 0, 0, 1, 0x2a, 1, 2];
        assert!(unit_has_idr(VideoCodec::H265, &hevc_cra));
    }

    /// Passes a keyframe, whose sequence has `sets`, and then pictures with these numbers
    /// and references. Returns the references that come out.
    fn corrected(sets: [u8; 4], pictures: &[(u16, u8)]) -> Vec<u8> {
        let mut references = References::default();
        let [a, b, c, d] = sets;
        let mut keyframe = [0, 0, 0, 1, 0x42, 1, a, b, c, d, 0, 0, 0, 1, 0x28, 1, 0xaf];
        let sent = keyframe;
        references.correct(&mut keyframe);
        assert_eq!(keyframe, sent);
        let correct = |&(number, named): &(u16, u8)| {
            let [high, low] = number.to_be_bytes();
            let mut unit = [0, 0, 0, 1, 0x02, 1, 0xd0 | high, low, named, 0x5a];
            references.correct(&mut unit);
            unit[8]
        };
        pictures.iter().map(correct).collect()
    }

    /// As a Mac has them: the four pictures before, and the one before.
    const FOUR_AND_ONE: [u8; 4] = [0x45, 0x2f, 0xfc, 0xb8];
    const ONE_AND_FOUR: [u8; 4] = [0x45, 0x5c, 0x5f, 0xf8];
    /// A picture's own reference to the one before, and set 0 in its place.
    const OWN: u8 = 0x17;
    const SET_0: u8 = 0x8c;

    #[test]
    fn a_mac_refers_to_the_one_picture_that_is_left() {
        let pictures = [(2046, OWN), (2047, OWN), (0, SET_0), (1, OWN)];
        let named = corrected(FOUR_AND_ONE, &pictures);
        assert_eq!(named, [OWN, OWN, 0xac, OWN]);
    }

    #[test]
    fn references_that_a_decoder_has_stay() {
        let all_four = [(2046, SET_0), (2047, SET_0), (0, SET_0), (1, SET_0)];
        assert_eq!(corrected(FOUR_AND_ONE, &all_four), [SET_0; 4]);
        let right_set = [(2047, OWN), (0, SET_0)];
        assert_eq!(corrected(ONE_AND_FOUR, &right_set), [OWN, SET_0]);
    }

    #[test]
    fn extracts_sps_and_pps() {
        let unit = [
            0, 0, 0, 1, 0x09, 0xf0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 4, 0, 0, 1, 0x65, 5,
        ];
        assert_eq!(
            extract_parameter_sets(VideoCodec::H264, &unit),
            [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 4]
        );
    }
}
