//! H.264 on the CPU, with Cisco's OpenH264 in the program itself. No system
//! needs to have the library, unlike the encoder in `native/openh264.h`, which
//! takes the frames of a VAAPI driver.

use openh264_sys2::{
    source::APILoader, videoFormatI420, videoFrameTypeIDR, ISVCEncoder, ISVCEncoderVtbl,
    SBitrateInfo, SEncParamExt, SEncoderStatistics, SFrameBSInfo, SSourcePicture,
    CAMERA_VIDEO_REAL_TIME, CONSTANT_ID, ENCODER_OPTION, ENCODER_OPTION_BITRATE,
    ENCODER_OPTION_DATAFORMAT, ENCODER_OPTION_FRAME_RATE, ENCODER_OPTION_GET_STATISTICS,
    ENCODER_OPTION_TRACE_LEVEL, LOW_COMPLEXITY, PRO_MAIN, RC_BITRATE_MODE, SM_FIXEDSLCNUM_SLICE,
    SPATIAL_LAYER_ALL, WELS_LOG_ERROR,
};
use std::{ptr, thread};
use yuv::YuvPlanarImageMut;

/// The bounds of the quantizer. At the lower one, text looks like the
/// original. Without it a still picture is refined far beyond that, and the
/// next one that changes much is encoded as finely: on a page of small text it
/// is nearly twice as large. The upper one is where OpenH264 stops by itself
/// unless it is given the lower one.
const FINEST_QUANTIZER: i32 = 24;
const COARSEST_QUANTIZER: i32 = 42;
/// Enough to show 1920x1080 at the full rate. The desktop needs the rest of the
/// processor.
const MOST_THREADS: usize = 4;
/// The coefficients of BT.601 in the numbering of H.264, as the hardware
/// encoders name them.
const BT601: u8 = 6;

/// An encoder, and the picture it gave last.
pub struct OpenH264 {
    encoder: *mut ISVCEncoder,
    size: (i32, i32),
    frame: Box<SFrameBSInfo>,
    unit: Vec<u8>,
}

/// An encoded picture.
pub struct Encoded<'a> {
    pub data: &'a [u8],
    pub keyframe: bool,
    /// Whether another picture of the same screen would look no better.
    pub finest: bool,
}

impl OpenH264 {
    /// Opens an encoder for pictures of `size`, both sides even. None when
    /// OpenH264 refuses it, as it does above 3840x2160; the log says why.
    pub fn new(size: (usize, usize), framerate: i32, kbps: i32) -> Option<Self> {
        let mut encoder = ptr::null_mut();
        // SAFETY: the call stores a new encoder in `encoder`, or fails.
        if unsafe { APILoader::WelsCreateSVCEncoder(&mut encoder) } != 0 || encoder.is_null() {
            eprintln!("OpenH264 created no encoder");
            return None;
        }
        let mut this = Self {
            encoder,
            size: (size.0 as i32, size.1 as i32),
            frame: Box::default(),
            unit: Vec::new(),
        };
        // Its notes on the parameters do not belong in the service's log.
        this.set(ENCODER_OPTION_TRACE_LEVEL, WELS_LOG_ERROR);
        let threads = thread::available_parallelism().map_or(1, usize::from);
        let parameters = this.parameters(framerate, kbps, threads.min(MOST_THREADS));
        // SAFETY: the encoder lives until drop, and only reads the parameters.
        let opened = unsafe { this.call(|encoder| encoder.InitializeExt)(encoder, &parameters) };
        if opened != 0 {
            let (width, height) = size;
            eprintln!("OpenH264 refused {width}x{height}: {opened}");
            return None;
        }
        this.set(ENCODER_OPTION_DATAFORMAT, videoFormatI420);
        Some(this)
    }

    /// One of the encoder's functions, which its C++ interface has in a table.
    fn call<F>(&self, function: impl FnOnce(&ISVCEncoderVtbl) -> Option<F>) -> F {
        // SAFETY: the encoder is live until drop, and points to its table.
        let table = unsafe { &**self.encoder };
        function(table).expect("every OpenH264 encoder has all functions")
    }

    fn set<T>(&mut self, option: ENCODER_OPTION, mut value: T) -> bool {
        let value = ptr::from_mut(&mut value).cast();
        // SAFETY: each caller gives the type that OpenH264 has for the option,
        // which it copies.
        unsafe { self.call(|encoder| encoder.SetOption)(self.encoder, option, value) == 0 }
    }

    fn parameters(&self, framerate: i32, kbps: i32, threads: usize) -> SEncParamExt {
        let mut parameters = SEncParamExt::default();
        // SAFETY: the encoder is live, and fills in the parameters.
        unsafe { self.call(|encoder| encoder.GetDefaultParams)(self.encoder, &mut parameters) };
        // The mode for screens takes two to three times as long, and a page of
        // text that scrolls looks worse in it.
        parameters.iUsageType = CAMERA_VIDEO_REAL_TIME;
        parameters.iComplexityMode = LOW_COMPLEXITY;
        (parameters.iPicWidth, parameters.iPicHeight) = self.size;
        parameters.fMaxFrameRate = framerate as f32;
        // Every picture gets its share of the bitrate at the full frame rate,
        // however long the one before is ago.
        parameters.iRCMode = RC_BITRATE_MODE;
        parameters.iTargetBitrate = kbps * 1000;
        parameters.iMinQp = FINEST_QUANTIZER;
        parameters.iMaxQp = COARSEST_QUANTIZER;
        // The viewer asks for a keyframe when it needs one, and each picture
        // that is ordered is sent.
        parameters.uiIntraPeriod = 0;
        parameters.bEnableSceneChangeDetect = false;
        parameters.bEnableFrameSkip = false;
        parameters.eSpsPpsIdStrategy = CONSTANT_ID;
        // CABAC, which needs the main profile: a tenth less to send for the
        // same picture.
        parameters.iEntropyCodingModeFlag = 1;
        parameters.iTemporalLayerNum = 1;
        parameters.iSpatialLayerNum = 1;
        parameters.iMultipleThreadIdc = threads as u16;
        let layer = &mut parameters.sSpatialLayers[0];
        (layer.iVideoWidth, layer.iVideoHeight) = self.size;
        layer.fFrameRate = framerate as f32;
        layer.iSpatialBitrate = kbps * 1000;
        layer.uiProfileIdc = PRO_MAIN;
        // One slice for each thread, so that the threads share a picture.
        layer.sSliceArgument.uiSliceMode = SM_FIXEDSLCNUM_SLICE;
        layer.sSliceArgument.uiSliceNum = threads as u32;
        layer.bVideoSignalTypePresent = true;
        layer.bColorDescriptionPresent = true;
        layer.uiColorPrimaries = BT601;
        layer.uiTransferCharacteristics = BT601;
        layer.uiColorMatrix = BT601;
        parameters
    }

    /// Changes the frame rate and the bitrate from the next picture on.
    pub fn set_rate(&mut self, framerate: i32, kbps: i32) -> bool {
        let bitrate = SBitrateInfo {
            iLayer: SPATIAL_LAYER_ALL,
            iBitrate: kbps * 1000,
        };
        self.set(ENCODER_OPTION_BITRATE, bitrate)
            && self.set(ENCODER_OPTION_FRAME_RATE, framerate as f32)
    }

    /// Encodes a picture of the size that the encoder was opened for. None
    /// when that fails; the log says why.
    pub fn encode(
        &mut self,
        picture: &YuvPlanarImageMut<'_, u8>,
        keyframe: bool,
    ) -> Option<Encoded<'_>> {
        let planes = [
            (&picture.y_plane, picture.y_stride),
            (&picture.u_plane, picture.u_stride),
            (&picture.v_plane, picture.v_stride),
        ];
        let mut source = SSourcePicture {
            iColorFormat: videoFormatI420,
            iPicWidth: self.size.0,
            iPicHeight: self.size.1,
            ..SSourcePicture::default()
        };
        for (index, (plane, stride)) in planes.into_iter().enumerate() {
            source.pData[index] = plane.borrow().as_ptr().cast_mut();
            source.iStride[index] = stride as i32;
        }
        if keyframe {
            // SAFETY: the encoder is live until drop.
            unsafe { self.call(|encoder| encoder.ForceIntraFrame)(self.encoder, true) };
        }
        let encode = self.call(|encoder| encoder.EncodeFrame);
        // SAFETY: the planes have the size and the strides that `source` names,
        // and are only read, during the call.
        let failure = unsafe { encode(self.encoder, &source, &mut *self.frame) };
        if failure != 0 {
            eprintln!("OpenH264 could not encode: {failure}");
            return None;
        }
        self.collect();
        Some(Encoded {
            data: &self.unit,
            keyframe: self.frame.eFrameType == videoFrameTypeIDR,
            finest: self.quantizer() <= FINEST_QUANTIZER as u32,
        })
    }

    /// Joins the parts of the last picture, which OpenH264 keeps apart.
    fn collect(&mut self) {
        self.unit.clear();
        for layer in &self.frame.sLayerInfo[..self.frame.iLayerNum as usize] {
            // SAFETY: a layer has `iNalCount` lengths, whose sum is the length
            // of its data. Both stay valid until the next picture.
            unsafe {
                let nals = layer.iNalCount as usize;
                let lengths = std::slice::from_raw_parts(layer.pNalLengthInByte, nals);
                let length = lengths.iter().sum::<i32>() as usize;
                let data = std::slice::from_raw_parts(layer.pBsBuf, length);
                self.unit.extend_from_slice(data);
            }
        }
    }

    /// The mean quantizer of the last picture.
    fn quantizer(&self) -> u32 {
        let mut statistics = SEncoderStatistics::default();
        let get = self.call(|encoder| encoder.GetOption);
        let value = ptr::from_mut(&mut statistics).cast();
        // SAFETY: the encoder is live, and fills in statistics of this type.
        unsafe { get(self.encoder, ENCODER_OPTION_GET_STATISTICS, value) };
        statistics.uiAverageFrameQP
    }
}

impl Drop for OpenH264 {
    fn drop(&mut self) {
        // SAFETY: the encoder came from WelsCreateSVCEncoder and is used no
        // more.
        unsafe {
            self.call(|encoder| encoder.Uninitialize)(self.encoder);
            APILoader::WelsDestroySVCEncoder(self.encoder);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{protocol::VideoCodec, video::annex_b::unit_has_parameter_sets};
    use yuv::YuvChromaSubsampling;

    const SIZE: (usize, usize) = (320, 240);

    /// A picture with dots in all places. Another `page` has none of
    /// it at the same place.
    fn page(page: u32) -> YuvPlanarImageMut<'static, u8> {
        let (width, height) = (SIZE.0 as u32, SIZE.1 as u32);
        let mut picture = YuvPlanarImageMut::alloc(width, height, YuvChromaSubsampling::Yuv420);
        let mut state = page + 1;
        for sample in picture.y_plane.borrow_mut() {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            *sample = if state >> 25 == 0 { 235 } else { 16 };
        }
        picture.u_plane.borrow_mut().fill(128);
        picture.v_plane.borrow_mut().fill(128);
        picture
    }

    #[test]
    fn only_the_first_picture_and_one_that_was_asked_for_are_keyframes() {
        let mut encoder = OpenH264::new(SIZE, 60, 2_000).unwrap();
        let picture = page(0);
        let keyframes = [false, false, true, false].map(|asked| {
            let encoded = encoder.encode(&picture, asked).unwrap();
            // A viewer that joins starts with one, and needs these.
            let complete = unit_has_parameter_sets(VideoCodec::H264, encoded.data);
            assert_eq!(complete, encoded.keyframe);
            encoded.keyframe
        });
        assert_eq!(keyframes, [true, false, true, false]);
    }

    #[test]
    fn a_still_picture_is_refined_until_it_cannot_look_better() {
        let mut encoder = OpenH264::new(SIZE, 60, 1_000).unwrap();
        // The first picture is too large for the bitrate, which makes it a
        // coarse one.
        assert!(!encoder.encode(&page(0), false).unwrap().finest);
        let finest = (0..600).any(|_| encoder.encode(&page(0), false).unwrap().finest);
        assert!(finest);
    }

    #[test]
    fn a_new_bitrate_changes_the_size_of_the_pictures() {
        let mut encoder = OpenH264::new(SIZE, 60, 1_000).unwrap();
        let bytes = |encoder: &mut OpenH264, pages: std::ops::Range<u32>| -> usize {
            pages
                .map(|n| encoder.encode(&page(n), false).unwrap().data.len())
                .sum()
        };
        let small = bytes(&mut encoder, 0..60);
        assert!(encoder.set_rate(60, 8_000));
        let large = bytes(&mut encoder, 60..120);
        assert!(large > 2 * small, "{small} and then {large} bytes");
    }
}
