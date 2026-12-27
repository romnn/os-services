//! H.264 on the CPU, with Cisco's OpenH264 in the program itself. No system
//! needs to have the library, unlike the encoder in `kms/native/openh264.h`,
//! which takes the frames of a VAAPI driver.

use openh264_sys2::{
    source::APILoader, videoFormatI420, videoFrameTypeIDR, ISVCEncoder, ISVCEncoderVtbl,
    SBitrateInfo, SEncParamExt, SEncoderStatistics, SFrameBSInfo, SSourcePicture,
    CAMERA_VIDEO_REAL_TIME, CM_SMPTE170M, CONSTANT_ID, CP_SMPTE170M, ENCODER_OPTION,
    ENCODER_OPTION_BITRATE, ENCODER_OPTION_DATAFORMAT, ENCODER_OPTION_FRAME_RATE,
    ENCODER_OPTION_GET_STATISTICS, ENCODER_OPTION_TRACE_LEVEL, LOW_COMPLEXITY, PRO_MAIN,
    RC_BITRATE_MODE, SM_FIXEDSLCNUM_SLICE, SPATIAL_LAYER_ALL, TRC_SMPTE170M, WELS_LOG_ERROR,
};
use std::{ptr, thread, time::Duration};
use yuv::YuvPlanarImage;

/// What the logs call it.
pub const NAME: &str = "openh264";
/// OpenH264 reckons with no more pictures a second, so more of them would take
/// more than the bitrate.
pub const MOST_FPS: i32 = 60;
/// The bitrate that OpenH264 shares out while the screen is still: among so
/// many pictures a second, and at least a kilobit a second for so many pixels.
/// With less for each picture, some never get finer. `Encoded::refine_after`
/// keeps them within the real bitrate.
const STILL_FPS: i32 = 4;
const STILL_PIXELS: i32 = 2_000;
/// The bounds of the quantizer. At the lower one, text looks like the
/// original. Without it a still picture is refined far beyond that, and the
/// next one that changes much is encoded as finely: on a page of small text it
/// is nearly twice as large. The upper one is OpenH264's own, which it gives up
/// for 51 once the lower one is given: text that scrolls is then far coarser.
const FINEST_QUANTIZER: i32 = 24;
const COARSEST_QUANTIZER: i32 = 42;
/// Enough to show 1920x1080 at the full rate. The desktop needs the rest of the
/// processor.
const MOST_THREADS: usize = 4;
/// Only the type of a function says that it can be missing.
const COMPLETE: &str = "every OpenH264 encoder has all functions";

/// An encoder, and the picture it gave last.
pub struct OpenH264 {
    encoder: *mut ISVCEncoder,
    size: (i32, i32),
    /// The rates of the stream, from the next picture on.
    pub framerate: i32,
    pub kbps: i32,
    frame: Box<SFrameBSInfo>,
    unit: Vec<u8>,
}

/// An encoded picture.
pub struct Encoded<'a> {
    pub data: &'a [u8],
    pub keyframe: bool,
    /// How long after this picture the same screen is worth another one. None
    /// once that would look the same.
    pub refine_after: Option<Duration>,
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
            framerate,
            kbps,
            frame: Box::default(),
            unit: Vec::new(),
        };
        // Its notes on the parameters do not belong in the service's log.
        // SAFETY: the option is an int.
        unsafe { this.set(ENCODER_OPTION_TRACE_LEVEL, WELS_LOG_ERROR) };
        let threads = thread::available_parallelism().map_or(1, usize::from);
        let parameters = this.parameters(framerate, kbps, threads.min(MOST_THREADS));
        let open = this.table().InitializeExt.expect(COMPLETE);
        // SAFETY: the encoder lives until drop, and only reads the parameters.
        let opened = unsafe { open(encoder, &parameters) };
        if opened != 0 {
            let (width, height) = size;
            eprintln!("OpenH264 refused {width}x{height}: {opened}");
            return None;
        }
        // SAFETY: the option is an int.
        unsafe { this.set(ENCODER_OPTION_DATAFORMAT, videoFormatI420) };
        Some(this)
    }

    /// The encoder's functions, which its C++ interface has in a table.
    fn table(&self) -> &ISVCEncoderVtbl {
        // SAFETY: the encoder is live until drop, and points to its table.
        unsafe { &**self.encoder }
    }

    /// Sets an option, and tells whether the encoder took the value.
    ///
    /// # Safety
    ///
    /// `T` is the type that OpenH264 has for the option.
    unsafe fn set<T>(&mut self, option: ENCODER_OPTION, mut value: T) -> bool {
        let set = self.table().SetOption.expect(COMPLETE);
        let value = ptr::from_mut(&mut value).cast();
        // SAFETY: the encoder is live until drop. It copies the value, which
        // has the right type as the caller promises.
        unsafe { set(self.encoder, option, value) == 0 }
    }

    fn parameters(&self, framerate: i32, kbps: i32, threads: usize) -> SEncParamExt {
        let mut parameters = SEncParamExt::default();
        let fill_in = self.table().GetDefaultParams.expect(COMPLETE);
        // SAFETY: the encoder is live until drop, and writes the parameters.
        unsafe { fill_in(self.encoder, &mut parameters) };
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
        // OpenH264 would add up what the pictures take above the bitrate, and
        // keep the next ones coarse until they have saved it again. After text
        // had scrolled for ten seconds at 5 Mbit/s, a page could not be read for
        // eight.
        parameters.bFixRCOverShoot = false;
        // It would skip every block that does not change, unless the quantizer
        // falls by more than the three steps that it takes at a time. Such a
        // block would never get finer.
        parameters.bEnableBackgroundDetection = false;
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
        layer.uiColorPrimaries = CP_SMPTE170M as u8;
        layer.uiTransferCharacteristics = TRC_SMPTE170M as u8;
        layer.uiColorMatrix = CM_SMPTE170M as u8;
        parameters
    }

    /// Gives the next picture its share of the bitrate.
    fn share(&mut self, still: bool) -> bool {
        let (mut framerate, mut kbps) = (self.framerate, self.kbps);
        if still {
            framerate = framerate.min(STILL_FPS);
            kbps = kbps.max(self.size.0 * self.size.1 / STILL_PIXELS);
        }
        let bitrate = SBitrateInfo {
            iLayer: SPATIAL_LAYER_ALL,
            iBitrate: kbps * 1000,
        };
        // SAFETY: the first option is this struct, and the second a float.
        unsafe {
            self.set(ENCODER_OPTION_BITRATE, bitrate)
                && self.set(ENCODER_OPTION_FRAME_RATE, framerate as f32)
        }
    }

    /// Encodes a picture of the size that the encoder was opened for. `still`
    /// tells that it shows the same as the last one. None when that fails; the
    /// log says why.
    pub fn encode(
        &mut self,
        picture: &YuvPlanarImage<'_, u8>,
        still: bool,
        keyframe: bool,
    ) -> Option<Encoded<'_>> {
        // Who asks for a keyframe sees nothing until it comes, so it does not
        // get the larger share.
        let still = still && !keyframe;
        if !self.share(still) {
            eprintln!("OpenH264 refused {} kbit/s", self.kbps);
            return None;
        }
        let planes = [
            (picture.y_plane, picture.y_stride),
            (picture.u_plane, picture.u_stride),
            (picture.v_plane, picture.v_stride),
        ];
        let mut source = SSourcePicture {
            iColorFormat: videoFormatI420,
            iPicWidth: self.size.0,
            iPicHeight: self.size.1,
            ..SSourcePicture::default()
        };
        for (index, (plane, stride)) in planes.into_iter().enumerate() {
            source.pData[index] = plane.as_ptr().cast_mut();
            source.iStride[index] = stride as i32;
        }
        if keyframe {
            let force = self.table().ForceIntraFrame.expect(COMPLETE);
            // SAFETY: the encoder is live until drop.
            unsafe { force(self.encoder, true) };
        }
        let encode = self.table().EncodeFrame.expect(COMPLETE);
        // SAFETY: the planes have the size and the strides that `source` names,
        // and are only read, during the call.
        let failure = unsafe { encode(self.encoder, &source, &mut *self.frame) };
        if failure != 0 {
            eprintln!("OpenH264 could not encode: {failure}");
            return None;
        }
        self.collect();
        let bytes = self.unit.len() as u64;
        // Less than a byte for each block of 16x16 pixels: hardly any of them
        // got finer.
        let settled = bytes < (self.size.0 * self.size.1 / 256) as u64;
        let finest = still && settled && self.quantizer() <= FINEST_QUANTIZER as u32;
        let taken = Duration::from_millis(bytes * 8 / self.kbps as u64);
        let pause = taken.min(Duration::from_secs(1) / STILL_FPS as u32);
        Some(Encoded {
            data: &self.unit,
            keyframe: self.frame.eFrameType == videoFrameTypeIDR,
            refine_after: (!finest).then_some(pause),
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
        let get = self.table().GetOption.expect(COMPLETE);
        let value = ptr::from_mut(&mut statistics).cast();
        // SAFETY: the encoder is live, and fills in statistics of this type.
        unsafe { get(self.encoder, ENCODER_OPTION_GET_STATISTICS, value) };
        statistics.uiAverageFrameQP
    }
}

impl Drop for OpenH264 {
    fn drop(&mut self) {
        let close = self.table().Uninitialize.expect(COMPLETE);
        // SAFETY: the encoder came from WelsCreateSVCEncoder and is used no
        // more.
        unsafe {
            close(self.encoder);
            APILoader::WelsDestroySVCEncoder(self.encoder);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{protocol::VideoCodec, video::annex_b::unit_has_parameter_sets};
    use yuv::{YuvChromaSubsampling, YuvPlanarImageMut};

    const SIZE: (usize, usize) = (320, 240);

    /// A picture with dots all over, in other places on another `page`.
    fn page(size: (usize, usize), page: u32) -> YuvPlanarImageMut<'static, u8> {
        let (width, height) = (size.0 as u32, size.1 as u32);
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
        let picture = page(SIZE, 0);
        let keyframes = [false, false, true, false].map(|asked| {
            let encoded = encoder.encode(&picture.to_fixed(), true, asked).unwrap();
            // A viewer that joins starts with one, and needs these.
            let complete = unit_has_parameter_sets(VideoCodec::H264, encoded.data);
            assert_eq!(complete, encoded.keyframe);
            encoded.keyframe
        });
        assert_eq!(keyframes, [true, false, true, false]);
    }

    #[test]
    fn a_still_screen_gets_fine_and_then_rests_at_every_bitrate() {
        const HD: (usize, usize) = (1920, 1080);
        // The last value is for how long it may take, in seconds.
        for (size, kbps, most) in [(HD, 5_100, 1), (HD, 1_000, 5), ((3840, 2160), 128, 60)] {
            let mut encoder = OpenH264::new(size, 60, kbps).unwrap();
            // Pictures that take far more than the bitrate.
            for n in 0..20 {
                let motion = page(size, n);
                encoder.encode(&motion.to_fixed(), false, false).unwrap();
            }
            let screen = page(size, 20);
            let mut encode = |still| {
                let encoded = encoder.encode(&screen.to_fixed(), still, false);
                encoded.unwrap().refine_after
            };
            let mut next = encode(false);
            let mut time = Duration::ZERO;
            while let Some(wait) = next {
                time += wait.max(Duration::from_secs(1) / 60);
                assert!(time.as_secs() < most, "{size:?} at {kbps} kbit/s");
                next = encode(true);
            }
        }
    }

    /// The time between two changes goes to repeats, which must not fill a line
    /// that has just room for the changes.
    #[test]
    fn a_picture_that_changes_a_quarter_as_often_takes_less_than_a_third() {
        const TURN: Duration = Duration::from_micros(16_667);
        let size = (1280, 720);
        // What a second takes in which each picture is there for so many turns.
        let bytes = |turns: u32| {
            let mut encoder = OpenH264::new(size, 60, 1_000).unwrap();
            let (mut bytes, mut next) = (0, None);
            for turn in 0..60 {
                let still = turn % turns != 0;
                if still && next.is_none_or(|next| TURN * turn < next) {
                    continue;
                }
                let picture = page(size, turn / turns);
                let encoded = encoder.encode(&picture.to_fixed(), still, false).unwrap();
                bytes += encoded.data.len();
                next = encoded
                    .refine_after
                    .map(|pause| TURN * turn + pause.max(TURN));
            }
            bytes
        };
        let (often, seldom) = (bytes(1), bytes(4));
        assert!(seldom * 3 < often, "{seldom} and {often} bytes");
    }

    #[test]
    fn a_new_bitrate_changes_the_size_of_the_pictures() {
        let mut encoder = OpenH264::new(SIZE, 60, 1_000).unwrap();
        let bytes = |encoder: &mut OpenH264, pages: std::ops::Range<u32>| -> usize {
            pages
                .map(|n| {
                    let page = page(SIZE, n);
                    let encoded = encoder.encode(&page.to_fixed(), false, false);
                    encoded.unwrap().data.len()
                })
                .sum()
        };
        let small = bytes(&mut encoder, 0..60);
        encoder.kbps = 8_000;
        let large = bytes(&mut encoder, 60..120);
        assert!(large > 2 * small, "{small} and then {large} bytes");
    }
}
