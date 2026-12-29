//! macOS takes a microphone only from a driver. The service brings its own
//! (`driver`), with an output that macOS shows to nobody: what is played into it
//! comes out of the microphone.

pub mod driver;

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
    AudioObjectPropertySelector,
};
use objc2_core_audio_types::{AudioBufferList, AudioTimeStamp};
use std::{
    error::Error,
    ffi::c_void,
    mem,
    path::Path,
    ptr::{self, NonNull},
    slice,
    sync::atomic::Ordering,
    thread::{self, Thread},
    time::{Duration, Instant},
};

/// What macOS knows the output of the driver by. No other output has it, so the
/// voice never comes out of speakers.
const OUTPUT: &str = "com.jetkvm.os-services.voice";
/// What the service and the driver agree on. The driver of an older service goes on
/// working, as long as this stays the same (`driver.cpp`).
const VERSION: &str = "1";
/// The longest that the driver takes nothing, also right after it was started.
const PATIENCE: Duration = Duration::from_millis(500);

const SWITCHED: &str = "Your desktop is no longer on the screen of that Mac";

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
    let name = CFString::new(OUTPUT);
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
    // SAFETY: this property is a string, which the caller has to release.
    unsafe {
        let version: CFStringRef = property(
            output,
            kAudioObjectPropertyFirmwareVersion,
            &(),
            ptr::null(),
        )?;
        if version.is_null() {
            return Err("the driver says no version".into());
        }
        Ok(CFString::wrap_under_create_rule(version).to_string())
    }
}

/// An error unless this device, which is open, is the output of a driver that this
/// service knows. The sound system can have started anew since the device was looked up,
/// and then the number can be another one's.
fn expect_ours(device: AudioObjectID) -> Result<(), String> {
    if output()? != Some(device) {
        return Err("the sound system of macOS started anew".into());
    }
    if version(device)? != VERSION {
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
    device: AudioObjectID,
    procedure: AudioDeviceIOProcID,
    /// What that thread works with, until the procedure is gone.
    feed: NonNull<Feed>,
}

struct Feed {
    voice: rtrb::Consumer<f32>,
    /// What it takes is silent once this has ended.
    lifetime: Voice,
    /// The one that writes the voice.
    writer: Thread,
}

impl Feed {
    fn fill(&mut self, samples: &mut [f32]) {
        // Drain the queue even when the viewer turns the microphone off,
        // so the writer wakes up and closes the device.
        samples.fill_with(|| self.voice.pop().unwrap_or(0.0));
        // Looking up the session can block. The writer tells this callback
        // once the user loses the screen, even if the user switches back.
        if !self.lifetime.is_on()
            || self.lifetime.lost_screen.load(Ordering::Relaxed)
            || self.voice.is_abandoned()
        {
            samples.fill(0.0);
        }
    }
}

impl Output {
    /// Only the thread that opened it can wait for it.
    pub fn open(voice: &Voice) -> Result<Self, Box<dyn Error>> {
        voice.check_screen()?;
        let device = output()?.ok_or_else(|| {
            missing().unwrap_or("That Mac has not loaded the microphone, which a restart may solve")
        })?;
        // SAFETY: this property is a number of this size.
        let taken_at_once: u32 =
            unsafe { property(device, kAudioDevicePropertyBufferFrameSize, &(), 0) }?;
        // What the driver takes at once is there while less than a block is missing, and
        // one block more is for a thread that wakes up late.
        let most_waiting = taken_at_once as usize + 2 * BLOCK;
        let (samples, wanted) = rtrb::RingBuffer::new(most_waiting);
        let feed = Feed {
            voice: wanted,
            lifetime: voice.clone(),
            writer: thread::current(),
        };
        let mut output = Self {
            voice: samples,
            device,
            procedure: None,
            feed: NonNull::from(Box::leak(Box::new(feed))),
        };
        // SAFETY: `feed` stays until the procedure is gone (`drop`).
        check(unsafe {
            let procedure = NonNull::from(&mut output.procedure);
            AudioDeviceCreateIOProcID(device, Some(take), output.feed.as_ptr().cast(), procedure)
        })?;
        expect_ours(device)?;
        voice.still_wanted()?;
        voice.check_screen()?;
        // SAFETY: the procedure is the one of this device.
        check(unsafe { AudioDeviceStart(device, output.procedure) })?;
        Ok(output)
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

impl Drop for Output {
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
    // SAFETY: `Output` keeps this value for the procedure, which is called by one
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
    feed.writer.unpark();
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct::microphone::Microphone;

    #[test]
    fn switching_users_silences_even_the_samples_waiting_for_the_driver() {
        let (mut microphone, session) = Microphone::new();
        microphone.turn(true, true, 1.into());
        let lifetime = session.requests.recv().unwrap().voice.unwrap();
        let (mut writer, voice) = rtrb::RingBuffer::new(2);
        let mut feed = Feed {
            voice,
            lifetime: lifetime.clone(),
            writer: thread::current(),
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
