//! macOS takes a microphone only from a driver. The service brings its own
//! (`driver`), with hidden outputs for the viewer and the room.

pub mod driver;
pub mod local;

use super::{Voice, BLOCK};
use crate::macos::sound_tap::SoundTap;
use core_foundation::{
    base::TCFType,
    string::{CFString, CFStringRef},
};
use objc2_core_audio::{
    kAudioDevicePropertyBufferFrameSize, kAudioHardwarePropertyTranslateUIDToDevice,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyFirmwareVersion,
    kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, kAudioObjectUnknown,
    AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID, AudioDeviceStart,
    AudioDeviceStop, AudioObjectGetPropertyData, AudioObjectID, AudioObjectPropertyAddress,
    AudioObjectPropertySelector, AudioObjectSetPropertyData,
};
use objc2_core_audio_types::{AudioBufferList, AudioTimeStamp};
use std::{
    error::Error,
    ffi::c_void,
    fs::File,
    io, mem,
    path::Path,
    ptr::{self, NonNull},
    slice,
    sync::atomic::Ordering,
    thread::{self, Thread},
    time::{Duration, Instant},
};

/// The UIDs stay the same even when the sound system restarts and
/// assigns the device numbers anew.
const INPUT: &str = "com.jetkvm.os-services.microphone";
const OUTPUT: &str = "com.jetkvm.os-services.voice";
const ROOM: &str = "com.jetkvm.os-services.room";
const RECORDING: AudioObjectPropertySelector = u32::from_be_bytes(*b"recd");
const ROOM_BLOCKED: u64 = u64::MAX;
/// What the service and the driver agree on. The driver of an older service goes on
/// working, as long as this stays the same (`driver.cpp`).
const VERSION: &str = "2";
/// The longest that the driver takes nothing, also right after it was started.
const PATIENCE: Duration = Duration::from_millis(500);

const SWITCHED: &str = "Your desktop is no longer on the screen of that Mac";

/// Keeps the room excluded for the lifetime of a connection, across sound system restarts.
pub struct RoomExclusion {
    lock: File,
}

impl RoomExclusion {
    /// Blocks new recordings of the room and cuts off any that are in progress.
    pub fn enter() -> Result<Self, Box<dyn Error>> {
        let lock = room_lock()?;
        lock.lock_shared()?;
        set_room_allowed(false)?;
        Ok(Self { lock })
    }
}

impl Drop for RoomExclusion {
    fn drop(&mut self) {
        // Core Audio may have restarted while this viewer held the lock.
        // Discard any recording it started before releasing the room.
        if let Err(error) = set_room_allowed(false) {
            eprintln!("direct: cannot exclude the Mac's microphone: {error}");
        }
        if self.lock.unlock().is_ok() {
            allow_room(&self.lock);
        }
    }
}

fn room_lock() -> io::Result<File> {
    // This directory stays in place when the driver is installed or replaced.
    File::open("/Library/Audio")
}

fn allow_room(lock: &File) {
    // Only the last viewer to leave may enable the room for future recordings.
    // An idle service can do it after a crash or a restart of Core Audio.
    if lock.try_lock().is_err() {
        return;
    }
    if let Err(error) = set_room_allowed(true) {
        eprintln!("direct: cannot enable the Mac's microphone: {error}");
    }
}

fn set_room_allowed(allowed: bool) -> Result<(), String> {
    let Some(input) = device(INPUT)? else {
        return Ok(());
    };
    if version(input)? != VERSION {
        return Ok(());
    }
    let address = AudioObjectPropertyAddress {
        mSelector: RECORDING,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let command = CFString::new(if allowed { "1" } else { "0" });
    let value = command.as_concrete_TypeRef();
    // SAFETY: this custom property takes a CFStringRef, which lives through
    // the call. It takes no qualifier.
    check(unsafe {
        AudioObjectSetPropertyData(
            input,
            NonNull::from(&address),
            0,
            ptr::null(),
            mem::size_of_val(&value) as u32,
            NonNull::from(&value).cast(),
        )
    })
}

impl Voice {
    pub(super) fn check_screen(&self) -> Result<(), &'static str> {
        if !self.lost_screen.load(Ordering::Relaxed) && SoundTap::is_the_users() {
            return Ok(());
        }
        self.lost_screen.store(true, Ordering::Relaxed);
        Err(SWITCHED)
    }
}

/// What someone has to do before programs can hear a viewer, if anything. This
/// asks nothing of the sound system, which may just be starting.
pub fn missing() -> Option<&'static str> {
    (!Path::new(driver::PATH).exists()).then_some(
        "To let programs there hear you, run `sudo ipkvm-os-services --install-microphone` on \
         that Mac",
    )
}

/// The output of the driver, or None while macOS has not loaded it.
fn output() -> Result<Option<AudioObjectID>, String> {
    device(OUTPUT)
}

fn device(uid: &str) -> Result<Option<AudioObjectID>, String> {
    let name = CFString::new(uid);
    // SAFETY: this property takes the reference to a string, and gives the number of
    // a device.
    let device = unsafe {
        property(
            kAudioObjectSystemObject as AudioObjectID,
            kAudioHardwarePropertyTranslateUIDToDevice,
            &name.as_concrete_TypeRef(),
            kAudioObjectUnknown,
        )
    }?;
    Ok(Some(device).filter(|&device| device != kAudioObjectUnknown))
}

/// The version of the driver that macOS has loaded.
fn version(output: AudioObjectID) -> Result<String, String> {
    string(output, kAudioObjectPropertyFirmwareVersion)
}

fn string(object: AudioObjectID, selector: AudioObjectPropertySelector) -> Result<String, String> {
    // SAFETY: the string properties used here transfer ownership to the caller.
    unsafe {
        let value: CFStringRef = property(object, selector, &(), ptr::null())?;
        if value.is_null() {
            return Err("the sound system returned no string".into());
        }
        Ok(CFString::wrap_under_create_rule(value).to_string())
    }
}

/// An error unless this device, which is open, is the output of a driver that this
/// service knows. The sound system can have started anew since the device was looked up,
/// and then the number can be another one's.
fn expect_ours(id: AudioObjectID, uid: &str) -> Result<(), String> {
    if device(uid)? != Some(id) {
        return Err("the sound system of macOS started anew".into());
    }
    if version(id)? != VERSION {
        return Err(
            "The microphone on that Mac is of another version. Run `sudo \
                    ipkvm-os-services --install-microphone` there again"
                .into(),
        );
    }
    Ok(())
}

/// A property of an object, which takes the place of `value`.
///
/// # Safety
///
/// The property has the type of `value`, and takes a qualifier of the other type.
unsafe fn property<Qualifier, Value>(
    object: AudioObjectID,
    selector: AudioObjectPropertySelector,
    qualifier: &Qualifier,
    mut value: Value,
) -> Result<Value, String> {
    let address = AudioObjectPropertyAddress {
        mSelector: selector,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain,
    };
    let mut size = mem::size_of::<Value>() as u32;
    // SAFETY: the pointers are to values of these sizes that outlive the call.
    check(unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            mem::size_of::<Qualifier>() as u32,
            ptr::from_ref(qualifier).cast(),
            NonNull::from(&mut size),
            NonNull::from(&mut value).cast(),
        )
    })?;
    Ok(value)
}

fn check(status: i32) -> Result<(), String> {
    if status == 0 {
        Ok(())
    } else {
        Err(format!("the sound system says {status}"))
    }
}

/// The voice on its way into the driver, which takes it on a thread of the sound
/// system.
pub struct Output {
    voice: rtrb::Producer<f32>,
    _playback: Playback,
}

struct Playback {
    device: AudioObjectID,
    procedure: AudioDeviceIOProcID,
    /// What that thread works with, until the procedure is gone.
    feed: NonNull<Feed>,
}

struct Feed {
    voice: rtrb::Consumer<f32>,
    source: Source,
}

enum Source {
    Room { priming: bool },
    Viewer { voice: Voice, writer: Thread },
}

impl Feed {
    fn new(source: Source, taken_at_once: usize) -> (Self, rtrb::Producer<f32>) {
        // Leave room for a partly filled input block and one late callback.
        let capacity = taken_at_once + 2 * BLOCK;
        // While priming, the driver can leave an entire callback's worth queued.
        let capacity = match source {
            Source::Room { .. } => capacity + taken_at_once,
            Source::Viewer { .. } => capacity,
        };
        let (writer, voice) = rtrb::RingBuffer::new(capacity);
        (Self { voice, source }, writer)
    }

    fn fill(&mut self, samples: &mut [f32]) {
        if let Source::Room { priming } = &mut self.source {
            // The input and output callbacks run independently. Leave an input
            // buffer in reserve when starting or recovering from an underrun.
            let reserve = if *priming { BLOCK } else { 0 };
            *priming = self.voice.slots() < samples.len() + reserve;
            if *priming {
                samples.fill(0.0);
                return;
            }
        }
        // Drain the queue even when the viewer turns the microphone off,
        // so the writer wakes up and closes the device.
        samples.fill_with(|| self.voice.pop().unwrap_or(0.0));
        // Looking up the session can block. The writer tells this callback
        // once the user loses the screen, even if the user switches back.
        if self.voice.is_abandoned() {
            samples.fill(0.0);
        }
        if let Source::Viewer { voice, writer } = &self.source {
            if !voice.is_on() || voice.lost_screen.load(Ordering::Relaxed) {
                samples.fill(0.0);
            }
            writer.unpark();
        }
    }
}

impl Playback {
    fn prepare(viewer: Option<&Voice>) -> Result<(Self, rtrb::Producer<f32>), Box<dyn Error>> {
        let uid = if viewer.is_some() { OUTPUT } else { ROOM };
        let device = device(uid)?.ok_or_else(|| {
            missing().unwrap_or("That Mac has not loaded the microphone, which a restart may solve")
        })?;
        // SAFETY: this property is a number of this size.
        let taken_at_once: u32 =
            unsafe { property(device, kAudioDevicePropertyBufferFrameSize, &(), 0) }?;
        let source = match viewer {
            Some(voice) => Source::Viewer {
                voice: voice.clone(),
                writer: thread::current(),
            },
            None => Source::Room { priming: true },
        };
        let (feed, samples) = Feed::new(source, taken_at_once as usize);
        let mut output = Self {
            device,
            procedure: None,
            feed: NonNull::from(Box::leak(Box::new(feed))),
        };
        // SAFETY: `feed` stays until the procedure is gone (`drop`).
        check(unsafe {
            let procedure = NonNull::from(&mut output.procedure);
            AudioDeviceCreateIOProcID(device, Some(take), output.feed.as_ptr().cast(), procedure)
        })?;
        expect_ours(device, uid)?;
        if let Some(voice) = viewer {
            voice.still_wanted()?;
            voice.check_screen()?;
        }
        Ok((output, samples))
    }

    fn start(&self) -> Result<(), String> {
        // SAFETY: the procedure is the one created for this device.
        check(unsafe { AudioDeviceStart(self.device, self.procedure) })
    }
}

impl Output {
    /// Only the thread that opened it can wait for it.
    pub fn open(voice: &Voice) -> Result<Self, Box<dyn Error>> {
        voice.check_screen()?;
        let (playback, voice) = Playback::prepare(Some(voice))?;
        playback.start()?;
        Ok(Self {
            voice,
            _playback: playback,
        })
    }

    /// Returns when there is room and how many blocks fit then.
    pub fn wait(&mut self) -> Result<Option<(Instant, usize)>, Box<dyn Error>> {
        let deadline = Instant::now() + PATIENCE;
        while self.voice.slots() < BLOCK {
            let patience = deadline.saturating_duration_since(Instant::now());
            if patience.is_zero() {
                return Err("the driver takes nothing any more".into());
            }
            thread::park_timeout(patience);
        }
        Ok(Some((Instant::now(), self.voice.slots() / BLOCK)))
    }

    pub fn write(&mut self, block: &[i16]) -> Result<(), Box<dyn Error>> {
        for &sample in block {
            self.voice.push(f32::from(sample) / 32_768.0)?;
        }
        Ok(())
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        // SAFETY: the procedure is the one of this device. Nothing calls it any more once
        // it is destroyed, and then `feed`, which came from a box, is this one's alone. If
        // macOS does not destroy it, `feed` stays, and the procedure gives silence.
        unsafe {
            if self.procedure.is_some() {
                AudioDeviceStop(self.device, self.procedure);
                if AudioDeviceDestroyIOProcID(self.device, self.procedure) != 0 {
                    return;
                }
            }
            drop(Box::from_raw(self.feed.as_ptr()));
        }
    }
}

/// Hands over as much of the voice as the driver asks for. It hears silence where
/// nothing is there in time, and once the voice has ended.
unsafe extern "C-unwind" fn take(
    _: AudioObjectID,
    _: NonNull<AudioTimeStamp>,
    _: NonNull<AudioBufferList>,
    _: NonNull<AudioTimeStamp>,
    output: NonNull<AudioBufferList>,
    _: NonNull<AudioTimeStamp>,
    feed: *mut c_void,
) -> i32 {
    // SAFETY: `Playback` keeps this value for the procedure, which is called by one
    // thread at a time.
    let feed = unsafe { &mut *feed.cast::<Feed>() };
    // SAFETY: the list has its first buffer, unless it says that it has none.
    let buffer = unsafe {
        let list = output.as_ref();
        (list.mNumberBuffers > 0).then(|| &list.mBuffers[0])
    };
    // A stream that is off has a buffer without data.
    let Some(buffer) = buffer.filter(|buffer| !buffer.mData.is_null()) else {
        return 0;
    };
    let length = buffer.mDataByteSize as usize / mem::size_of::<f32>();
    // SAFETY: programs give a driver samples of 32-bit floating point, whatever it has
    // itself, and the one of the driver has one channel.
    let samples = unsafe { slice::from_raw_parts_mut(buffer.mData.cast::<f32>(), length) };
    feed.fill(samples);
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct::microphone::Microphone;

    #[test]
    fn room_keeps_samples_when_capture_and_driver_buffers_differ() {
        const OUTPUT_BLOCK: usize = 512;
        let (mut feed, mut writer) = Feed::new(Source::Room { priming: true }, OUTPUT_BLOCK);
        let input = [0.25; BLOCK];
        let mut output = [0.0; OUTPUT_BLOCK];
        let mut next_input = 0;

        // The driver first asks just before the third capture block arrives.
        // Two more blocks arrive before its next callback.
        for (index, next_output) in (2 * BLOCK - 1..48_000).step_by(OUTPUT_BLOCK).enumerate() {
            while next_input < next_output {
                let (_, remainder) = writer.push_partial_slice(&input);
                assert!(remainder.is_empty());
                next_input += BLOCK;
            }
            feed.fill(&mut output);
            let expected = if index == 0 { 0.0 } else { 0.25 };
            assert_eq!(output, [expected; OUTPUT_BLOCK]);
        }
    }

    #[test]
    fn switching_users_silences_even_the_samples_waiting_for_the_driver() {
        let (mut microphone, session) = Microphone::new();
        microphone.turn(true, true, 1.into());
        let lifetime = session.requests.recv().unwrap().voice.unwrap();
        let (mut writer, voice) = rtrb::RingBuffer::new(2);
        let mut feed = Feed {
            voice,
            source: Source::Viewer {
                voice: lifetime.clone(),
                writer: thread::current(),
            },
        };
        writer.push(0.25).unwrap();
        writer.push(0.5).unwrap();
        let mut samples = [0.0];
        feed.fill(&mut samples);
        assert_eq!(samples, [0.25]);

        lifetime.lost_screen.store(true, Ordering::Relaxed);
        feed.fill(&mut samples);
        assert_eq!(samples, [0.0]);
        assert_eq!(lifetime.check_screen(), Err(SWITCHED));
    }
}
