//! The room can reach the driver only between viewers. The service
//! records with its user's permission and never sends this sound over
//! the network.

use super::{
    allow_room, check, device, driver, room_lock, string, Playback, SoundTap, INPUT, OUTPUT,
    RECORDING, ROOM, ROOM_BLOCKED, VERSION,
};
use block2::RcBlock;
use core_foundation::{
    base::TCFType,
    string::{CFString, CFStringRef},
};
use mio::Waker;
use objc2_core_audio::{
    kAudioDevicePropertyDeviceIsRunningSomewhere, kAudioHardwarePropertyDevices,
    kAudioHardwarePropertyServiceRestarted, kAudioObjectPropertyElementMain,
    kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, AudioObjectAddPropertyListenerBlock,
    AudioObjectID, AudioObjectPropertyAddress, AudioObjectPropertySelector,
    AudioObjectRemovePropertyListenerBlock,
};
use std::{
    error::Error,
    ffi::c_void,
    fs,
    ptr::{self, NonNull},
    slice,
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

const CHANGED: u8 = 1;
const RESTARTED: u8 = 2;
const RETRY: Duration = Duration::from_secs(1);

extern "C" {
    fn guest_microphone_permitted() -> bool;
    fn guest_microphone_running(queue: *mut c_void) -> bool;
    fn guest_microphone_start(
        queue: *mut *mut c_void,
        uid: CFStringRef,
        writer: *mut c_void,
        send: unsafe extern "C" fn(*mut c_void, *const f32, usize),
    ) -> i32;
    fn AudioQueueDispose(queue: *mut c_void, immediate: u8) -> i32;
}

/// One wait for a viewer. The driver reports when a recording eligible
/// for room audio began, zero for no recording, or `ROOM_BLOCKED`.
pub struct Local<'a> {
    recording: Option<Recording>,
    input: Option<[Listener; 2]>,
    system: Option<[Listener; 2]>,
    pending: Arc<AtomicU8>,
    waker: Arc<Waker>,
    configured: Option<&'a str>,
    retry: Option<Instant>,
}

struct Recording {
    began: u64,
    playback: Playback,
    queue: *mut c_void,
    writer: *mut rtrb::Producer<f32>,
    check_at: Instant,
}

impl<'a> Local<'a> {
    pub fn new(configured: Option<&'a str>, waker: Arc<Waker>) -> Self {
        Self {
            recording: None,
            input: None,
            system: None,
            pending: Arc::new(AtomicU8::new(CHANGED)),
            waker,
            configured,
            retry: None,
        }
    }

    /// Follow the first program to start and the last to stop recording.
    pub fn listen(&mut self) {
        let pending = self.pending.swap(0, Ordering::Acquire);
        if pending & RESTARTED != 0 {
            // The HAL discards device IDs and listener registrations on reset.
            self.recording = None;
            self.input = None;
            self.system = None;
        }
        let now = Instant::now();
        let lost_recording = self
            .recording
            .as_mut()
            .is_some_and(|recording| !SoundTap::is_the_users() || recording.stopped(now));
        if lost_recording {
            self.recording = None;
        }
        if pending == 0 && !lost_recording && self.retry.is_none_or(|due| now < due) {
            return;
        }
        match self.update() {
            Ok(true) => self.retry = None,
            Ok(false) => self.retry = Some(now + RETRY),
            Err(error) => {
                if self.retry.is_none() {
                    eprintln!("direct: cannot pass on the Mac's microphone: {error}");
                }
                self.retry = Some(now + RETRY);
            }
        }
    }

    /// False while waiting for permission or the last viewer's lock.
    fn update(&mut self) -> Result<bool, Box<dyn Error>> {
        if self.system.is_none() {
            let system = kAudioObjectSystemObject as AudioObjectID;
            self.system = Some([
                Listener::new(
                    system,
                    kAudioHardwarePropertyServiceRestarted,
                    self,
                    RESTARTED,
                )?,
                Listener::new(system, kAudioHardwarePropertyDevices, self, CHANGED)?,
            ]);
        }
        let Some(input) = self.watch_input()? else {
            self.recording = None;
            return Ok(true);
        };
        // Read after subscribing so a start racing with registration is seen
        // in either the snapshot or a notification.
        let began = recording_started(input)?;
        if began == ROOM_BLOCKED {
            self.recording = None;
            allow_room(&room_lock()?);
            // The property change wakes us if that worked. After a crash of
            // another service, the release of its file lock has no notification.
            return Ok(false);
        }
        if began == 0 {
            self.recording = None;
            return Ok(true);
        }
        if self.recording.as_ref().is_some_and(|r| r.began == began) {
            return Ok(true);
        }
        self.recording = None;
        if !SoundTap::is_the_users() {
            return Ok(false);
        }
        let saved = || fs::read_to_string(driver::DEFAULT_INPUT).ok();
        let Some(uid) = self.configured.map(str::to_owned).or_else(saved) else {
            return Ok(true);
        };
        if !real_input(&uid) {
            return Ok(true);
        }
        if device(&uid)?.is_none() {
            return Ok(false);
        }
        // SAFETY: This may ask asynchronously. A retry sees the answer.
        if !unsafe { guest_microphone_permitted() } {
            return Ok(false);
        }
        self.recording = Some(Recording::open(began, &uid)?);
        Ok(true)
    }

    fn watch_input(&mut self) -> Result<Option<AudioObjectID>, String> {
        let input = device(INPUT)?;
        let watching = |listeners: &[Listener; 2]| listeners[0].object;
        if self.input.as_ref().map(watching) != input {
            self.input = match input {
                Some(input) if super::version(input)? == VERSION => Some([
                    Listener::new(
                        input,
                        kAudioDevicePropertyDeviceIsRunningSomewhere,
                        self,
                        CHANGED,
                    )?,
                    Listener::new(input, RECORDING, self, CHANGED)?,
                ]),
                _ => None,
            };
        }
        Ok(self.input.as_ref().map(watching))
    }
}

fn real_input(uid: &str) -> bool {
    !matches!(uid, "" | INPUT | OUTPUT | ROOM)
}

fn recording_started(input: AudioObjectID) -> Result<u64, Box<dyn Error>> {
    Ok(string(input, RECORDING)?.parse()?)
}

type Callback = dyn Fn(u32, NonNull<AudioObjectPropertyAddress>);

struct Listener {
    object: AudioObjectID,
    address: AudioObjectPropertyAddress,
    callback: RcBlock<Callback>,
}

impl Listener {
    fn new(
        object: AudioObjectID,
        selector: AudioObjectPropertySelector,
        local: &Local<'_>,
        event: u8,
    ) -> Result<Self, String> {
        let pending = local.pending.clone();
        let waker = local.waker.clone();
        let callback = RcBlock::new(move |_, _| {
            pending.fetch_or(event, Ordering::Release);
            let _ = waker.wake();
        });
        let address = AudioObjectPropertyAddress {
            mSelector: selector,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        // SAFETY: Core Audio retains the block, whose captured values can
        // be used from any thread and live until the last invocation ends.
        check(unsafe {
            AudioObjectAddPropertyListenerBlock(
                object,
                NonNull::from(&address),
                None,
                RcBlock::as_ptr(&callback),
            )
        })?;
        Ok(Self {
            object,
            address,
            callback,
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        // SAFETY: This is the same address, queue and block as at registration.
        unsafe {
            AudioObjectRemovePropertyListenerBlock(
                self.object,
                NonNull::from(&self.address),
                None,
                RcBlock::as_ptr(&self.callback),
            );
        }
    }
}

impl Recording {
    fn open(began: u64, uid: &str) -> Result<Self, Box<dyn Error>> {
        let (playback, writer) = Playback::prepare(None)?;
        let mut input = Self {
            began,
            playback,
            queue: ptr::null_mut(),
            writer: Box::into_raw(Box::new(writer)),
            check_at: Instant::now(),
        };
        let uid = CFString::new(uid);
        // SAFETY: the queue copies the UID. Its serial callback can use
        // the writer until disposal, including if starting the queue fails.
        check(unsafe {
            guest_microphone_start(
                &mut input.queue,
                uid.as_concrete_TypeRef(),
                input.writer.cast(),
                send,
            )
        })?;
        input.playback.start()?;
        // Core Audio can mark the queue running after AudioQueueStart returns.
        input.check_at = Instant::now() + RETRY;
        Ok(input)
    }

    fn stopped(&mut self, now: Instant) -> bool {
        if now < self.check_at {
            return false;
        }
        self.check_at = now + RETRY;
        // SAFETY: An open recording owns the queue until it is dropped.
        !unsafe { guest_microphone_running(self.queue) }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        // SAFETY: synchronous disposal ends the callbacks before the
        // producer is reclaimed. Leave it to the queue if disposal fails.
        unsafe {
            if self.queue.is_null() || AudioQueueDispose(self.queue, 1) == 0 {
                drop(Box::from_raw(self.writer));
            }
        }
    }
}

unsafe extern "C" fn send(writer: *mut c_void, samples: *const f32, count: usize) {
    // SAFETY: input.m supplies one mono float buffer at a time on a
    // serial queue. Recording owns the producer until that queue stops.
    unsafe {
        let writer = &mut *writer.cast::<rtrb::Producer<f32>>();
        let _ = writer.push_partial_slice(slice::from_raw_parts(samples, count));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neither_side_of_the_driver_can_feed_itself() {
        assert!(!real_input(INPUT));
        assert!(!real_input(OUTPUT));
        assert!(!real_input(ROOM));
        assert!(!real_input(""));
        assert!(real_input("desk-input"));
    }
}
