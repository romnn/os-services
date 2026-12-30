//! Runs the PipeWire graph and the viewer's audio on one worker thread.

use super::{
    microphone::{pipewire::Input, Microphone, BLOCK},
    pairing::Settings,
    sound::{self, Encoder, Sound},
};
use mio::Waker;
use std::{
    ffi::{c_char, c_int, c_void, CString},
    fs::{self, File},
    io,
    os::unix::ffi::OsStrExt,
    path::Path,
    ptr::{self, NonNull},
    sync::{
        atomic::{AtomicU8, Ordering::Relaxed},
        mpsc, Arc, Weak,
    },
    thread::Scope,
    time::{Duration, Instant},
};

type Transfer = extern "C" fn(*mut c_void, *const f32, bool, *mut i16);
// The low bits are the virtual ports observed by ipkvm_audio_step.
const OUTPUT: u8 = 1;
const INPUT: u8 = 2;
const WAITING_FOR_OWNER: u8 = 4;
const RETRY: Duration = Duration::from_millis(250);

extern "C" {
    fn ipkvm_audio_open(
        configured: *const *const c_char,
        cache: *const c_char,
        remove: bool,
    ) -> *mut c_void;
    fn ipkvm_audio_close(audio: *mut c_void);
    fn ipkvm_audio_step(audio: *mut c_void, transfer: Transfer, data: *mut c_void) -> c_int;
    fn ipkvm_audio_route(audio: *mut c_void, hear: bool, speak: bool);
}

struct Graph(NonNull<c_void>);

impl Graph {
    fn connect(
        configured: &[Option<CString>; 2],
        cache: Option<&CString>,
        remove: bool,
    ) -> Option<Self> {
        let names = configured
            .each_ref()
            .map(|name| name.as_ref().map_or(ptr::null(), |name| name.as_ptr()));
        let path = cache.map_or(ptr::null(), |path| path.as_ptr());
        // SAFETY: The arrays are read during the call, and the strings outlive the graph.
        NonNull::new(unsafe { ipkvm_audio_open(names.as_ptr(), path, remove) }).map(Self)
    }

    fn step(&mut self, stream: Option<&mut Stream<'_>>) -> c_int {
        let data = stream.map_or(ptr::null_mut(), |stream| ptr::from_mut(stream).cast());
        // SAFETY: The graph drives all callbacks on this thread within the call.
        unsafe { ipkvm_audio_step(self.0.as_ptr(), transfer, data) }
    }

    fn route(&mut self, session: Option<&Session>) {
        let hear = session.is_some_and(|s| s.sound.is_some());
        let speak = session.is_some_and(|s| s.microphone.is_some());
        // SAFETY: The worker owns the live graph.
        unsafe { ipkvm_audio_route(self.0.as_ptr(), hear, speak) };
    }
}

impl Drop for Graph {
    fn drop(&mut self) {
        // SAFETY: Only this owner closes the graph, after its last iteration.
        unsafe { ipkvm_audio_close(self.0.as_ptr()) };
    }
}

pub fn remove() {
    let Some(dir) = dirs::runtime_dir() else {
        return;
    };
    let Ok(_owner) = own_graph(&dir) else { return };
    if let Some(mut graph) = Graph::connect(&[None, None], None, true) {
        let start = Instant::now();
        while graph.step(None) == 0 && start.elapsed() < Duration::from_secs(1) {}
    }
}

fn own_graph(dir: &Path) -> io::Result<File> {
    let file = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("ipkvm-pipewire.lock"))?;
    file.try_lock()?;
    Ok(file)
}

#[derive(Clone)]
pub struct Devices {
    sessions: mpsc::Sender<Session>,
    ports: Arc<AtomicU8>,
}

pub struct Claim(Arc<()>);

struct Session {
    claim: Weak<()>,
    sound: Option<sound::Session>,
    microphone: Option<Input>,
}

impl Devices {
    pub fn start<'scope>(
        scope: &'scope Scope<'scope, '_>,
        waker: &'scope Waker,
        settings: &Settings,
    ) -> Option<Self> {
        let dir = dirs::runtime_dir()?;
        let configured = [&settings.audio.speakers, &settings.audio.microphone]
            .map(|name| name.as_deref().and_then(|name| CString::new(name).ok()));
        let (devices, viewers) = Self::channel();
        let ports = devices.ports.clone();
        scope.spawn(move || {
            let cache = dirs::state_dir().and_then(|dir| {
                let dir = dir.join("ipkvm-os-services");
                fs::create_dir_all(&dir).ok()?;
                CString::new(dir.join("pipewire-defaults").as_os_str().as_bytes()).ok()
            });
            // Keep the lock across reconnects and until the last graph has
            // restored the local routes.
            let mut owner = None;
            serve(&viewers, &ports, waker, || {
                if owner.is_none() {
                    owner = Some(own_graph(&dir)?);
                }
                Ok(Graph::connect(&configured, cache.as_ref(), false))
            });
        });
        Some(devices)
    }

    fn channel() -> (Self, mpsc::Receiver<Session>) {
        let (sessions, viewers) = mpsc::channel();
        let ports = Arc::new(AtomicU8::new(WAITING_FOR_OWNER));
        (Self { sessions, ports }, viewers)
    }

    pub fn waiting_for_owner(&self) -> bool {
        self.ports.load(Relaxed) == WAITING_FOR_OWNER
    }

    pub fn has_output(&self) -> bool {
        self.ports.load(Relaxed) & OUTPUT != 0
    }

    pub fn has_microphone(&self) -> bool {
        self.ports.load(Relaxed) & INPUT != 0
    }

    pub fn open(
        &self,
        hear: bool,
        speak: bool,
    ) -> (Option<Claim>, Option<Sound>, Option<Microphone>) {
        if !hear && !speak {
            return (None, None, None);
        }
        let (sound, capture) = hear.then(Sound::new).unzip();
        let (microphone, input) = speak.then(Microphone::new).unzip();
        let claim = Claim(Arc::new(()));
        let session = Session {
            claim: Arc::downgrade(&claim.0),
            sound: capture,
            microphone: input.map(Input::new),
        };
        let _ = self.sessions.send(session);
        (Some(claim), sound, microphone)
    }
}

fn serve(
    viewers: &mpsc::Receiver<Session>,
    ports: &AtomicU8,
    waker: &Waker,
    mut connect: impl FnMut() -> io::Result<Option<Graph>>,
) {
    let mut graph = None;
    let mut stream: Option<Stream<'_>> = None;
    let mut delay = Duration::ZERO;
    loop {
        let request = viewers.recv_timeout(delay);
        let mut changed = false;
        match request {
            Ok(session) => {
                stream = Some(Stream::new(session, waker));
                changed = true;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        if stream.as_ref().is_some_and(|s| !s.session.is_alive()) {
            stream = None;
            changed = true;
        }
        if graph.is_none() {
            let Ok(connected) = connect() else {
                delay = RETRY;
                continue;
            };
            graph = connected;
            changed = true;
        }
        let observed = if let Some(native) = &mut graph {
            if changed {
                native.route(stream.as_ref().map(|s| &s.session));
            }
            native.step(stream.as_mut())
        } else {
            -1
        };
        if observed < 0 {
            graph = None;
            if let Some(input) = stream.as_mut().and_then(|s| s.session.microphone.as_mut()) {
                input.update(false, waker);
            }
        }
        delay = if graph.is_none() {
            RETRY
        } else {
            Duration::ZERO
        };
        let available = observed.max(0) as u8;
        if ports.swap(available, Relaxed) != available {
            let _ = waker.wake();
        }
    }
}

impl Session {
    fn is_alive(&self) -> bool {
        self.claim.strong_count() > 0
    }
}

struct Stream<'a> {
    session: Session,
    waker: &'a Waker,
    encoder: Option<Encoder>,
    samples: Vec<f32>,
}

impl<'a> Stream<'a> {
    fn new(session: Session, waker: &'a Waker) -> Self {
        let encoder = session.sound.as_ref().and_then(|_| Encoder::new().ok());
        Self {
            session,
            waker,
            encoder,
            samples: Vec::new(),
        }
    }

    fn exchange(&mut self, playback: &[f32], ready: bool, voice: &mut [i16]) {
        voice.fill(0);
        if let Some(block) = self
            .session
            .microphone
            .as_mut()
            .and_then(|input| input.update(ready, self.waker))
        {
            voice.copy_from_slice(block);
        }
        if let (Some(sound), Some(encoder)) = (&self.session.sound, &mut self.encoder) {
            self.samples.extend_from_slice(playback);
            let _ = sound.encode(encoder, &mut self.samples, self.waker);
        }
    }
}

extern "C" fn transfer(data: *mut c_void, playback: *const f32, ready: bool, voice: *mut i16) {
    if data.is_null() {
        return;
    }
    // SAFETY: The stream stays live throughout the synchronous call.
    // Both audio pointers name fixed blocks when playback is non-null.
    unsafe {
        let stream = &mut *data.cast::<Stream<'_>>();
        if playback.is_null() {
            if let Some(input) = &mut stream.session.microphone {
                input.update(false, stream.waker);
            }
            return;
        }
        stream.exchange(
            std::slice::from_raw_parts(playback, 2 * BLOCK),
            ready,
            std::slice::from_raw_parts_mut(voice, BLOCK),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct::microphone::News;
    use mio::{Poll, Token};
    use serde_json::Value;

    #[test]
    fn a_waiting_service_keeps_the_request_until_it_owns_the_routes() {
        let dir = tempfile::tempdir().unwrap();
        let mut previous = Some(own_graph(dir.path()).unwrap());
        let poll = Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), Token(0)).unwrap();
        let (devices, viewers) = Devices::channel();
        let (_claim, _, microphone) = devices.open(false, true);
        let mut microphone = microphone.unwrap();
        microphone.turn(true, true, Value::Null);
        let ports = devices.ports.clone();
        let mut service = Some(devices);
        serve(&viewers, &ports, &waker, || {
            assert!(service.as_ref().unwrap().waiting_for_owner());
            assert!(microphone.news().is_none());
            let owner = own_graph(dir.path());
            assert_eq!(owner.is_err(), previous.take().is_some());
            let _owner = owner?;
            // Only now can the worker report that PipeWire is absent.
            service.take();
            Ok(None)
        });
        assert_eq!(ports.load(Relaxed), 0);
        assert!(matches!(
            microphone.news(),
            Some(News::Answer { result: Err(_), .. })
        ));
    }

    #[test]
    fn only_allowed_directions_reach_the_client() {
        for (sound, microphone) in [(true, false), (false, true), (false, false)] {
            let (devices, viewers) = Devices::channel();
            let (claim, playback, voice) = devices.open(sound, microphone);
            assert_eq!(playback.is_some(), sound);
            assert_eq!(voice.is_some(), microphone);
            assert_eq!(claim.is_some(), sound || microphone);
            if claim.is_some() {
                let session = viewers.try_recv().unwrap();
                assert_eq!(session.sound.is_some(), sound);
                assert_eq!(session.microphone.is_some(), microphone);
            }
        }
    }

    #[test]
    fn playback_alone_cannot_confirm_the_microphone() {
        let poll = Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), Token(0)).unwrap();
        let (devices, viewers) = Devices::channel();
        let (_claim, _sound, microphone) = devices.open(true, true);
        let mut microphone = microphone.unwrap();
        let mut stream = Stream::new(viewers.try_recv().unwrap(), &waker);
        for ready in [false, true] {
            microphone.turn(true, true, Value::Null);
            stream.exchange(&[0.0; 2 * BLOCK], ready, &mut [0; BLOCK]);
            let Some(News::Answer { result, .. }) = microphone.news() else {
                panic!("no answer to the microphone request");
            };
            assert_eq!(result.is_ok(), ready);
        }
    }

    #[test]
    fn a_missing_filter_answers_microphone_requests() {
        let poll = Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), Token(0)).unwrap();
        let (devices, viewers) = Devices::channel();
        let (_claim, _, microphone) = devices.open(false, true);
        let mut microphone = microphone.unwrap();
        let mut stream = Stream::new(viewers.try_recv().unwrap(), &waker);
        microphone.turn(true, true, Value::Null);
        transfer(
            ptr::from_mut(&mut stream).cast(),
            ptr::null(),
            false,
            ptr::null_mut(),
        );
        let Some(News::Answer { result, .. }) = microphone.news() else {
            panic!("no answer to the microphone request");
        };
        assert!(result.is_err());
    }

    #[test]
    fn dropping_the_claim_ends_the_session() {
        let (devices, viewers) = Devices::channel();
        let (claim, sound, microphone) = devices.open(true, true);
        let claim = claim.unwrap();
        let session = viewers.recv().unwrap();
        assert!(sound.is_some() && microphone.is_some());
        assert!(session.is_alive());
        drop(claim);
        assert!(!session.is_alive());
    }
}
