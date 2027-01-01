//! macOS takes a microphone only from a driver. The service brings its own
//! (`driver`), with hidden outputs for the viewer and the room.

pub mod driver;
pub mod local;

use super::{trial, News, Packet, Request, Session, Speech, Voice, BLOCK, PATIENCE, REOPEN_DELAY};
use crate::macos::sound_tap::SoundTap;
use core_foundation::{
    base::TCFType,
    string::{CFString, CFStringRef},
};
use mio::Waker;
use objc2_core_audio::{
    kAudioDevicePropertyBufferFrameSize, kAudioDevicePropertyDeviceIsAlive,
    kAudioDevicePropertyDeviceIsRunningSomewhere as RUNNING, kAudioDevicePropertyModelUID,
    kAudioHardwarePropertyServiceRestarted as RESTARTED,
    kAudioHardwarePropertyTranslateUIDToDevice, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, kAudioObjectUnknown,
    AudioDeviceCreateIOProcID, AudioDeviceDestroyIOProcID, AudioDeviceIOProcID, AudioDeviceStart,
    AudioDeviceStop, AudioObjectGetPropertyData, AudioObjectID, AudioObjectPropertyAddress,
    AudioObjectPropertySelector,
};
use objc2_core_audio_types::{AudioBufferList, AudioTimeStamp};
use std::{
    collections::VecDeque,
    ffi::c_void,
    mem,
    path::Path,
    ptr::{self, NonNull},
    slice,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, TryRecvError},
        Arc,
    },
    thread::{self, Thread},
    time::{Duration, Instant},
};

/// The UIDs stay the same even when the sound system restarts and assigns the
/// device numbers anew.
const INPUT: &str = "com.jetkvm.os-services.microphone";
const OUTPUT: &str = "com.jetkvm.os-services.voice";
const ROOM: &str = "com.jetkvm.os-services.room";
/// What the service and the driver agree on. The driver of an older service goes on
/// working, as long as this stays the same (`driver.cpp`).
const VERSION: &str = "4";
/// The longest that the driver takes nothing, also right after it was started.
const STALLED: Duration = Duration::from_millis(500);

const SWITCHED: &str = "Your desktop is no longer on the screen of that Mac";

/// What someone has to do before programs can hear a viewer, if anything. This
/// asks nothing of the sound system, which may just be starting.
pub fn missing() -> Option<&'static str> {
    (!Path::new(driver::PATH).exists()).then_some(
        "To let programs there hear you, run `sudo ipkvm-os-services --install-microphone` on \
         that Mac",
    )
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

fn running(object: AudioObjectID) -> Result<bool, String> {
    // SAFETY: This property returns a UInt32 without a qualifier.
    unsafe { property(object, RUNNING, &(), 0_u32) }.map(|running| running != 0)
}

fn model(id: AudioObjectID) -> Result<String, String> {
    string(id, kAudioDevicePropertyModelUID)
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
    if model(id)? != format!("{uid}:{VERSION}") {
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
    let qualifier_size = mem::size_of::<Qualifier>() as u32;
    let qualifier_data = if qualifier_size == 0 {
        ptr::null()
    } else {
        ptr::from_ref(qualifier).cast()
    };
    let mut size = mem::size_of::<Value>() as u32;
    // SAFETY: the pointers are null when empty or point to values of these sizes
    // that outlive the call.
    check(unsafe {
        AudioObjectGetPropertyData(
            object,
            NonNull::from(&address),
            qualifier_size,
            qualifier_data,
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
struct Output {
    voice: rtrb::Producer<f32>,
    flush: Arc<AtomicBool>,
    last_write: Instant,
    playback: Playback,
}

struct Playback {
    device: AudioObjectID,
    procedure: AudioDeviceIOProcID,
    /// What that thread works with, until the procedure is gone.
    feed: NonNull<Feed>,
}

struct Feed {
    voice: rtrb::Consumer<f32>,
    flush: Arc<AtomicBool>,
    writer: Thread,
}

impl Feed {
    fn fill(&mut self, samples: &mut [f32]) {
        trial::CALLBACKS.fetch_add(1, Ordering::Relaxed);
        if self.flush.load(Ordering::Acquire) {
            let available = self.voice.slots();
            if let Ok(chunk) = self.voice.read_chunk(available) {
                chunk.commit_all();
            }
            self.flush.store(false, Ordering::Release);
        }
        samples.fill_with(|| self.voice.pop().unwrap_or(0.0));
        if self.voice.is_abandoned() {
            samples.fill(0.0);
        }
        self.writer.unpark();
    }
}

impl Output {
    fn open(uid: &str) -> Result<Self, String> {
        let device = device(uid)?.ok_or_else(|| {
            missing().unwrap_or("That Mac has not loaded the microphone, which a restart may solve")
        })?;
        // SAFETY: this property is a number of this size.
        let taken_at_once: u32 =
            unsafe { property(device, kAudioDevicePropertyBufferFrameSize, &(), 0) }?;
        let (voice, consumer) = rtrb::RingBuffer::new(taken_at_once as usize + 2 * BLOCK);
        let flush = Arc::new(AtomicBool::new(false));
        let feed = Feed {
            voice: consumer,
            flush: Arc::clone(&flush),
            writer: thread::current(),
        };
        let mut playback = Playback {
            device,
            procedure: None,
            feed: NonNull::from(Box::leak(Box::new(feed))),
        };
        // SAFETY: `feed` stays until the procedure is gone (`drop`).
        check(unsafe {
            let procedure = NonNull::from(&mut playback.procedure);
            AudioDeviceCreateIOProcID(device, Some(take), playback.feed.as_ptr().cast(), procedure)
        })?;
        expect_ours(device, uid)?;
        // SAFETY: the procedure is the one created for this device.
        check(unsafe { AudioDeviceStart(playback.device, playback.procedure) })?;
        Ok(Self {
            voice,
            flush,
            last_write: Instant::now(),
            playback,
        })
    }

    fn silence(&self) {
        self.flush.store(true, Ordering::Release);
    }

    fn invalidated(&self) -> bool {
        let id = self.playback.device;
        // SAFETY: This property returns a UInt32 without a qualifier.
        let alive = unsafe { property(id, kAudioDevicePropertyDeviceIsAlive, &(), 0_u32) };
        running(id) == Ok(false)
            || alive == Ok(0)
            || device(OUTPUT).is_ok_and(|current| current != Some(id))
    }

    fn blocks(&mut self, now: Instant) -> Result<usize, &'static str> {
        let blocks = if self.flush.load(Ordering::Acquire) {
            0
        } else {
            self.voice.slots() / BLOCK
        };
        if blocks > 0 {
            self.last_write = now;
        } else if now.duration_since(self.last_write) >= STALLED {
            return Err("the driver takes nothing any more");
        }
        Ok(blocks)
    }

    fn play_pcm(
        &mut self,
        speech: &mut Speech,
        now: Instant,
        blocks: usize,
        packets: VecDeque<Packet>,
    ) {
        let count = packets.len();
        let skipped = speech.prepare(now, blocks, packets);
        let prepared = now.elapsed().as_micros();
        let mut loudest = 0;
        for _ in 0..blocks {
            let block = speech.next_block();
            loudest = block
                .iter()
                .fold(loudest, |most, sample| most.max(sample.unsigned_abs()));
            self.write(block);
        }
        trial::note(format!(
            "played {blocks} {count} {skipped} {} {prepared} {} {} {loudest}",
            speech.discarded(),
            now.elapsed().as_micros(),
            trial::callbacks(),
        ));
    }

    fn write(&mut self, block: &[i16]) {
        // After `blocks` counts the free space, the reader can only make more.
        self.voice
            .write_chunk_uninit(block.len())
            .unwrap()
            .fill_from_iter(block.iter().map(|&sample| f32::from(sample) / 32_768.0));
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

pub(super) fn serve(session: Session, waker: &Waker) {
    let tell = |what| {
        let _ = session.news.send(what);
        let _ = waker.wake();
    };
    let mut voice: Option<Voice> = None;
    let mut lost_at = None;
    loop {
        let (send, events) = mpsc::channel();
        let _restart =
            local::Listener::new(kAudioObjectSystemObject as AudioObjectID, RESTARTED, &send);
        let mut output = Output::open(OUTPUT);
        let _running = output
            .as_ref()
            .ok()
            .map(|opened| local::Listener::new(opened.playback.device, RUNNING, &send));
        let mut speech = None;
        if let Some(voice) = &voice {
            voice.take();
        }
        loop {
            if !handle_requests(&session.requests, &output, &mut voice, &mut speech, &tell) {
                return;
            }
            let result = play(&mut output, voice.as_ref(), &mut speech);
            // A stalled callback can still hold the room silent. Reopen
            // immediately if Core Audio actually stopped the output.
            let changed = events.try_recv().ok();
            if changed == Some(RESTARTED)
                || (changed.is_some() || result.is_err())
                    && output.as_ref().is_ok_and(Output::invalidated)
            {
                break;
            }
            if let Err(reason) = result {
                let lost = lost_at.get_or_insert_with(Instant::now);
                if lost.elapsed() >= PATIENCE {
                    if let Some(voice) = voice.take_if(|voice| voice.can_end) {
                        tell(News::Ended { voice, reason });
                    }
                }
                thread::park_timeout(REOPEN_DELAY);
                if output.is_err() {
                    break;
                }
            } else {
                lost_at = None;
                thread::park_timeout(STALLED);
            }
        }
    }
}

fn handle_requests(
    requests: &mpsc::Receiver<Request>,
    output: &Result<Output, String>,
    voice: &mut Option<Voice>,
    speech: &mut Option<Speech>,
    tell: &impl Fn(News),
) -> bool {
    let silence = |speech: &mut Option<Speech>| {
        if let Ok(output) = output {
            output.silence();
        }
        *speech = None;
    };
    loop {
        let Request { call, voice: next } = match requests.try_recv() {
            Ok(request) => request,
            Err(TryRecvError::Disconnected) => return false,
            Err(TryRecvError::Empty) => break,
        };
        silence(speech);
        let result = match next.filter(Voice::is_on) {
            None => Ok(None),
            Some(_) if !SoundTap::is_the_users() => Err(SWITCHED.into()),
            Some(voice) => output.as_ref().map(|_| Some(voice)).map_err(Clone::clone),
        };
        *voice = result.as_ref().ok().and_then(Clone::clone);
        trial::note("answered".into());
        tell(News::Answer {
            call,
            result: result.map(|_| ()),
        });
    }
    if let Some(voice) = voice.take_if(|_| !SoundTap::is_the_users()) {
        silence(speech);
        tell(News::Ended {
            voice,
            reason: SWITCHED.into(),
        });
    }
    true
}

fn play(
    output: &mut Result<Output, String>,
    voice: Option<&Voice>,
    speech: &mut Option<Speech>,
) -> Result<(), String> {
    let opened = output.as_mut().map_err(|reason| reason.clone())?;
    let now = Instant::now();
    let blocks = match opened.blocks(now) {
        Ok(blocks) => blocks,
        Err(reason) => {
            opened.silence();
            *speech = None;
            drop(voice.and_then(Voice::take));
            return Err(reason.into());
        }
    };
    if blocks == 0 {
        return Ok(());
    }
    if let Some(packets) = voice.and_then(Voice::take) {
        opened.play_pcm(
            speech.get_or_insert_with(|| {
                let speech = Speech::new(now);
                trial::note(format!("built {}", now.elapsed().as_micros()));
                speech
            }),
            now,
            blocks,
            packets,
        );
    } else {
        for _ in 0..blocks {
            opened.write(&[0; BLOCK]);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silencing_discards_audio_queued_for_the_driver() {
        let (mut writer, voice) = rtrb::RingBuffer::new(2);
        let mut feed = Feed {
            voice,
            flush: Arc::new(AtomicBool::new(false)),
            writer: thread::current(),
        };
        writer.push(0.25).unwrap();
        writer.push(0.5).unwrap();
        let mut samples = [0.0];
        feed.fill(&mut samples);
        assert_eq!(samples, [0.25]);

        feed.flush.store(true, Ordering::Release);
        feed.fill(&mut samples);
        assert_eq!(samples, [0.0]);
    }
}
