//! H.264 on the CPU, with Cisco's OpenH264 in the program itself. No system
//! needs to have the library, unlike the encoder in `kms/native/openh264.h`,
//! which takes the frames of a VAAPI driver.

use openh264_sys2::{
    cmInitParaError, source::APILoader, videoFormatI420, videoFrameTypeIDR, ISVCEncoder,
    ISVCEncoderVtbl, SBitrateInfo, SEncParamExt, SEncoderStatistics, SFrameBSInfo, SSourcePicture,
    CAMERA_VIDEO_REAL_TIME, CM_SMPTE170M, CONSTANT_ID, CP_BT709, CP_SMPTE170M, ENCODER_OPTION,
    ENCODER_OPTION_BITRATE, ENCODER_OPTION_DATAFORMAT, ENCODER_OPTION_FRAME_RATE,
    ENCODER_OPTION_GET_STATISTICS, ENCODER_OPTION_TRACE_LEVEL, LOW_COMPLEXITY, PRO_MAIN,
    RC_BITRATE_MODE, SM_FIXEDSLCNUM_SLICE, SPATIAL_LAYER_ALL, TRC_IEC61966_2_1, TRC_SMPTE170M,
    WELS_LOG_ERROR,
};
use std::{
    ptr, thread,
    time::{Duration, Instant},
};
use yuv::YuvPlanarImage;

/// What the logs call it.
pub const NAME: &str = "openh264";
/// OpenH264 reckons with no more pictures a second, so more of them would take
/// more than the bitrate.
pub const MOST_FPS: i32 = 60;
/// How often a still screen is sent again. A viewer can have lost the last
/// picture, and takes a stream without pictures for a stalled one.
const REPEAT: Duration = Duration::from_millis(250);
/// Among how many pictures a second OpenH264 shares out the bitrate while the
/// screen is still. With the share of a picture at the full rate, some never
/// get finer.
const STILL_FPS: i32 = 4;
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

/// An encoder, and the picture it gave last. It gets the screen again and again,
/// and decides itself when a still one is worth another picture.
pub struct OpenH264 {
    encoder: *mut ISVCEncoder,
    size: (i32, i32),
    /// The frame rate of the stream, from the next picture on.
    pub framerate: i32,
    kbps: i32,
    /// When it gave the last picture, and when the bits of that and of what the
    /// still screen took before it are through at the bitrate.
    last: Instant,
    through: Instant,
    /// Whether another picture of the same screen would look the same.
    settled: bool,
    frame: Box<SFrameBSInfo>,
    unit: Vec<u8>,
}

/// An encoded picture.
pub struct Encoded<'a> {
    pub data: &'a [u8],
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub keyframe: bool,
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
            last: Instant::now(),
            through: Instant::now(),
            settled: false,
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
        // had scrolled for ten seconds at 5 Mbit/s, a page stayed smudged for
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
        let (primaries, transfer) = if cfg!(target_os = "macos") {
            (CP_BT709, TRC_IEC61966_2_1)
        } else {
            (CP_SMPTE170M, TRC_SMPTE170M)
        };
        layer.uiColorPrimaries = primaries as u8;
        layer.uiTransferCharacteristics = transfer as u8;
        layer.uiColorMatrix = CM_SMPTE170M as u8;
        parameters
    }

    /// Changes the bitrate from the next picture on. What is on its way gets
    /// through at the new one.
    pub fn set_kbps(&mut self, kbps: i32, now: Instant) {
        let left = self.through.saturating_duration_since(now);
        self.through = now + left * self.kbps as u32 / kbps as u32;
        self.kbps = kbps;
    }

    /// Sets the rates of the next picture.
    fn set_rates(&mut self, framerate: i32) -> bool {
        let bitrate = SBitrateInfo {
            iLayer: SPATIAL_LAYER_ALL,
            iBitrate: self.kbps * 1000,
        };
        // SAFETY: the first option is this struct, and the second a float.
        unsafe {
            self.set(ENCODER_OPTION_BITRATE, bitrate)
                && self.set(ENCODER_OPTION_FRAME_RATE, framerate as f32)
        }
    }

    /// Encodes the screen as it is `now`, in the size that the encoder was
    /// opened for. `still` tells that it has not changed since the last call,
    /// and then the encoder can decline it: Ok(None). An error is OpenH264's.
    pub fn encode(
        &mut self,
        picture: &YuvPlanarImage<'_, u8>,
        still: bool,
        keyframe: bool,
        now: Instant,
    ) -> Result<Option<Encoded<'_>>, i32> {
        // Who asks for a keyframe sees nothing until it comes.
        let still = still && !keyframe;
        let busy = now < self.through;
        if still && (busy || self.settled) && now < self.last + REPEAT {
            return Ok(None);
        }
        let refines = still && !busy;
        let framerate = if refines {
            self.framerate.min(STILL_FPS)
        } else {
            self.framerate
        };
        if !self.set_rates(framerate) {
            return Err(cmInitParaError);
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
            return Err(failure);
        }
        self.collect();
        let bytes = self.unit.len() as u64;
        // What moved before does not count: a page would stay coarse for as long
        // as that took more than the bitrate.
        let free = if still { self.through.max(now) } else { now };
        self.through = free + Duration::from_millis(bytes * 8 / self.kbps as u64);
        self.last = now;
        // Less than a byte for each block of 16x16 pixels: hardly any of them
        // got finer.
        let same = bytes < (self.size.0 * self.size.1 / 256) as u64;
        self.settled = refines && same && self.quantizer() <= FINEST_QUANTIZER as u32;
        Ok(Some(Encoded {
            data: &self.unit,
            keyframe: self.frame.eFrameType == videoFrameTypeIDR,
        }))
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
    /// The time between two passes of the capture.
    const PASS: Duration = Duration::from_micros(16_667);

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
        let (picture, now) = (page(SIZE, 0), Instant::now());
        // A still screen, right after the last picture.
        let mut encode = |asked| {
            let encoded = encoder.encode(&picture.to_fixed(), true, asked, now);
            let encoded = encoded.unwrap()?;
            // A viewer that joins starts with one, and needs these.
            let complete = unit_has_parameter_sets(VideoCodec::H264, encoded.data);
            assert_eq!(complete, encoded.keyframe);
            Some(encoded.keyframe)
        };
        assert_eq!(encode(false), Some(true));
        assert_eq!(encode(false), None);
        assert_eq!(encode(true), Some(true));
    }

    /// Motion that takes far more than the bitrate, and then a still screen.
    #[test]
    fn a_still_screen_gets_fine_within_the_bitrate_and_then_rests() {
        const SECOND: Duration = Duration::from_secs(1);
        let (hd, uhd) = ((1920, 1080), (3840, 2160));
        // The last value is for how long it may take, in seconds.
        for (size, kbps, most) in [(hd, 5_100, 1), (hd, 1_000, 5), (uhd, 5_000, 3)] {
            let mut encoder = OpenH264::new(size, 60, kbps).unwrap();
            let mut now = Instant::now();
            for n in 0..20 {
                let motion = page(size, n);
                let encoded = encoder.encode(&motion.to_fixed(), false, false, now);
                assert!(encoded.unwrap().is_some(), "a change is always sent");
                now += PASS;
            }
            let (screen, still) = (page(size, 19), now);
            // When it gave a picture, and the bits of that.
            let mut given = Vec::new();
            while !encoder.settled {
                assert!(now < still + most * SECOND, "{size:?} at {kbps} kbit/s");
                let encoded = encoder.encode(&screen.to_fixed(), true, false, now);
                given.extend(
                    encoded
                        .unwrap()
                        .map(|encoded| (now, encoded.data.len() * 8)),
                );
                now += PASS;
            }
            let largest = given.iter().map(|&(_, bits)| bits).max().unwrap();
            for &(from, _) in &given {
                let second = given
                    .iter()
                    .filter(|(at, _)| (from..from + SECOND).contains(at));
                let bits: usize = second.map(|(_, bits)| bits).sum();
                assert!(
                    bits <= kbps as usize * 1000 + largest,
                    "{bits} bits at {kbps} kbit/s"
                );
            }
            let encoded = encoder.encode(&screen.to_fixed(), true, false, now);
            assert!(encoded.unwrap().is_none());
            let encoded = encoder.encode(&screen.to_fixed(), true, false, now + REPEAT);
            assert!(encoded.unwrap().is_some());
        }
    }

    #[test]
    fn a_new_bitrate_changes_the_size_of_the_pictures() {
        let mut encoder = OpenH264::new(SIZE, 60, 1_000).unwrap();
        let bytes = |encoder: &mut OpenH264, pages: std::ops::Range<u32>| -> usize {
            pages
                .map(|n| {
                    let page = page(SIZE, n);
                    let encoded = encoder.encode(&page.to_fixed(), false, false, Instant::now());
                    encoded.unwrap().unwrap().data.len()
                })
                .sum()
        };
        let small = bytes(&mut encoder, 0..60);
        encoder.set_kbps(8_000, Instant::now());
        let large = bytes(&mut encoder, 60..120);
        assert!(large > 2 * small, "{small} and then {large} bytes");
    }

    #[test]
    fn what_is_on_its_way_gets_through_at_the_new_bitrate() {
        let mut encoder = OpenH264::new(SIZE, 60, 400).unwrap();
        let (screen, start) = (page(SIZE, 0), Instant::now());
        let first = encoder.encode(&screen.to_fixed(), false, false, start);
        let bits = first.unwrap().unwrap().data.len() as u64 * 8;
        // Half of it is through when the rate doubles, so the rest takes half
        // of the time that is left.
        let half = Duration::from_millis(bits / 400) / 2;
        encoder.set_kbps(800, start + half);
        let through = start + half + half / 2;
        assert!(through + PASS < start + REPEAT, "{bits} bits take too long");
        for (at, sent) in [(through - half / 4, false), (through + PASS, true)] {
            let encoded = encoder.encode(&screen.to_fixed(), true, false, at);
            assert_eq!(encoded.unwrap().is_some(), sent);
        }
    }
}
