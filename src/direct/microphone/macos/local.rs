//! Passes the real microphone to the driver while programs need it.

use super::{
    check, device, driver, expect_ours, running, string, Output, SoundTap, INPUT, OUTPUT, ROOM,
    RUNNING,
};
use crate::direct::microphone::{speech::Speech, Packet, MOST_WAITING};
use block2::RcBlock;
use core_foundation::{
    base::TCFType,
    string::{CFString, CFStringRef},
};
use objc2_core_audio::{
    kAudioHardwarePropertyDevices, kAudioHardwarePropertyServiceRestarted as RESTARTED,
    kAudioHardwarePropertyUserSessionIsActiveOrHeadless as SCREEN_CHANGED,
    kAudioObjectPropertyElementMain, kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject,
    AudioObjectAddPropertyListenerBlock, AudioObjectID, AudioObjectPropertyAddress,
    AudioObjectPropertySelector, AudioObjectRemovePropertyListenerBlock,
};
use std::{
    collections::VecDeque,
    ffi::c_void,
    fs, io, mem,
    ptr::{self, NonNull},
    slice,
    sync::{mpsc, Arc, Mutex},
    thread::{self, Scope, Thread},
    time::{Duration, Instant},
};

const RECORDERS: AudioObjectPropertySelector = u32::from_be_bytes(*b"jkrc");
const POLL: Duration = Duration::from_secs(1);

extern "C" {
    fn guest_microphone_permitted() -> bool;
    fn guest_microphone_start(
        queue: *mut *mut c_void,
        uid: CFStringRef,
        writer: *const c_void,
        send: unsafe extern "C" fn(*const c_void, *const i16, usize),
    ) -> i32;
    fn guest_microphone_stop(queue: *mut c_void) -> i32;
}

/// Stops the room worker when the direct service ends.
pub struct Local(mpsc::SyncSender<()>, Thread);

impl Local {
    pub fn start<'scope>(scope: &'scope Scope<'scope, '_>, configured: Option<String>) -> Self {
        let (stop, shutdown) = mpsc::sync_channel(1);
        let worker = scope.spawn(move || run(configured.as_deref(), shutdown));
        Self(stop, worker.thread().clone())
    }
}

impl Drop for Local {
    fn drop(&mut self) {
        let _ = self.0.try_send(());
        self.1.unpark();
    }
}

fn run(configured: Option<&str>, shutdown: mpsc::Receiver<()>) {
    let (send, events) = mpsc::channel();
    let (mut system, mut devices, mut recording) = (None, None, None);
    let mut warning = None;
    let mut poll_at = Instant::now();
    while shutdown.try_recv().is_err() {
        let now = Instant::now();
        let mut refresh = now >= poll_at;
        if refresh {
            poll_at = now + POLL;
        }
        for event in events.try_iter() {
            refresh = true;
            if event == RESTARTED {
                (recording, devices, system) = (None, None, None);
            }
        }
        if refresh {
            let updated = watch(&send, &mut system, &mut devices).and_then(|()| {
                if !demand(devices.as_ref())? {
                    recording = None;
                } else if recording.is_none() {
                    let input = Recording::open(configured)?;
                    if demand(devices.as_ref())? {
                        recording = input;
                    }
                }
                Ok(())
            });
            if let Err(err) = updated {
                recording = None;
                if warning.as_ref() != Some(&err) {
                    eprintln!("direct: cannot pass on the Mac's microphone: {err}");
                    warning = Some(err);
                }
            } else {
                warning = None;
            }
        }
        if let Some(input) = &mut recording {
            if !input.play(Instant::now()) {
                recording = None;
            }
        }
        thread::park_timeout(poll_at.saturating_duration_since(Instant::now()));
    }
}

fn watch(
    send: &mpsc::Sender<AudioObjectPropertySelector>,
    system: &mut Option<Vec<Listener>>,
    devices: &mut Option<[Listener; 2]>,
) -> Result<(), String> {
    if system.is_none() {
        let selectors = [kAudioHardwarePropertyDevices, RESTARTED, SCREEN_CHANGED];
        let system_id = kAudioObjectSystemObject as AudioObjectID;
        *system = Some(
            selectors
                .into_iter()
                .map(|selector| Listener::new(system_id, selector, send))
                .collect::<Result<_, _>>()?,
        );
    }
    let ids = device(INPUT)?.zip(device(OUTPUT)?);
    if ids
        != devices
            .as_ref()
            .map(|[input, output]| (input.object, output.object))
    {
        *devices = None;
        if let Some((input, output)) = ids {
            expect_ours(input, INPUT)?;
            *devices = Some([
                Listener::new(input, RECORDERS, send)?,
                Listener::new(output, RUNNING, send)?,
            ]);
        }
    }
    Ok(())
}

fn demand(devices: Option<&[Listener; 2]>) -> Result<bool, String> {
    let Some([input, output]) = devices else {
        return Ok(false);
    };
    if !SoundTap::is_the_users() || running(output.object)? {
        return Ok(false);
    }
    // SAFETY: geteuid takes no arguments and always succeeds.
    let user = unsafe { libc::geteuid() }.to_string();
    Ok(string(input.object, RECORDERS)?
        .split_ascii_whitespace()
        .any(|id| id == user))
}

type Callback = dyn Fn(u32, NonNull<AudioObjectPropertyAddress>);

pub(super) struct Listener {
    object: AudioObjectID,
    address: AudioObjectPropertyAddress,
    callback: RcBlock<Callback>,
}

impl Listener {
    pub(super) fn new(
        object: AudioObjectID,
        selector: AudioObjectPropertySelector,
        send: &mpsc::Sender<AudioObjectPropertySelector>,
    ) -> Result<Self, String> {
        let (send, worker) = (send.clone(), thread::current());
        let callback = RcBlock::new(move |_, _| {
            let _ = send.send(selector);
            worker.unpark();
        });
        let address = AudioObjectPropertyAddress {
            mSelector: selector,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        // SAFETY: Core Audio retains the block, whose captured values are thread-safe.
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

struct Capture {
    packets: VecDeque<Packet>,
    number: u64,
    position: u64,
    last_sample: Option<Instant>,
    worker: Thread,
}

struct Recording {
    queue: *mut c_void,
    capture: Arc<Mutex<Capture>>,
    output: Output,
    speech: Speech,
}

impl Recording {
    fn open(configured: Option<&str>) -> Result<Option<Self>, String> {
        let uid = match configured {
            Some(uid) => uid.to_owned(),
            None => match fs::read_to_string(driver::DEFAULT_INPUT) {
                Ok(uid) => uid,
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(err) => return Err(format!("cannot read {}: {err}", driver::DEFAULT_INPUT)),
            },
        };
        if matches!(uid.as_str(), "" | INPUT | OUTPUT | ROOM) || device(&uid)?.is_none() {
            return Ok(None);
        }
        // SAFETY: This may ask asynchronously and does not keep any pointers.
        if !unsafe { guest_microphone_permitted() } {
            return Err(
                "allow IP-KVM OS Services to use the microphone in Privacy & Security".into(),
            );
        }
        let output = Output::open(ROOM)?;
        let now = Instant::now();
        let mut recording = Self {
            queue: ptr::null_mut(),
            capture: Arc::new(Mutex::new(Capture {
                packets: VecDeque::new(),
                number: 0,
                position: 0,
                last_sample: Some(now),
                worker: thread::current(),
            })),
            output,
            speech: Speech::pcm(now),
        };
        let uid = CFString::new(&uid);
        // SAFETY: The queue copies the UID. Recording keeps the capture alive until disposal.
        check(unsafe {
            guest_microphone_start(
                &mut recording.queue,
                uid.as_concrete_TypeRef(),
                Arc::as_ptr(&recording.capture).cast(),
                send,
            )
        })?;
        Ok(Some(recording))
    }

    fn play(&mut self, now: Instant) -> bool {
        let mut capture = self.capture.lock().unwrap();
        if capture
            .last_sample
            .is_none_or(|last| now.saturating_duration_since(last) >= POLL)
        {
            return false;
        }
        let Ok(blocks) = self.output.blocks(now) else {
            return false;
        };
        if blocks > 0 {
            let packets = mem::take(&mut capture.packets);
            drop(capture);
            self.output.play_pcm(&mut self.speech, now, blocks, packets);
        }
        true
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        // SAFETY: Synchronous disposal ends callbacks before the capture is released.
        if !self.queue.is_null() && unsafe { guest_microphone_stop(self.queue) } != 0 {
            // Core Audio can still call back if disposal failed.
            let _ = Arc::into_raw(Arc::clone(&self.capture));
        }
    }
}

unsafe extern "C" fn send(writer: *const c_void, samples: *const i16, count: usize) {
    // SAFETY: Recording owns the capture for the lifetime of the queue's callback.
    let Ok(mut capture) = (unsafe { &*writer.cast::<Mutex<Capture>>() }).lock() else {
        return;
    };
    if samples.is_null() {
        capture.last_sample = None;
        capture.worker.unpark();
        return;
    }
    if capture.last_sample.is_none() {
        return;
    }
    // SAFETY: The queue supplies `count` samples valid throughout the callback.
    let samples = unsafe { slice::from_raw_parts(samples, count) };
    let packet = Packet {
        number: capture.number,
        position: capture.position,
        data: samples
            .iter()
            .flat_map(|sample| sample.to_be_bytes())
            .collect(),
    };
    capture.last_sample = Some(Instant::now());
    capture.number += 1;
    capture.position += count as u64;
    if capture.packets.len() == MOST_WAITING {
        capture.packets.pop_front();
    }
    capture.packets.push_back(packet);
}
