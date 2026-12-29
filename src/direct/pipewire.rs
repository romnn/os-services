//! The native client is built with the module. One socket is one viewer's
//! claim on the devices. Dropping it releases both, even during a takeover.

use super::{
    microphone::{pipewire::Input, Microphone, BLOCK},
    pairing::Settings,
    sound::{self, Encoder, Sound},
    viewer::SILENCE,
};
use crate::supervisor::sound as installation;
use mio::Waker;
use socket2::{Domain, Socket, Type};
use std::{
    error::Error,
    io::Read,
    os::fd::OwnedFd,
    process::Command,
    sync::{mpsc, Arc, Mutex, Weak},
    thread::{self, Scope},
    time::{Duration, Instant},
};

// The native client appends one byte for the voice port to each stereo block.
const PLAYBACK: usize = 2 * BLOCK * size_of::<f32>();

pub struct Devices {
    sessions: mpsc::Sender<Session>,
}

pub struct Claim(Arc<Mutex<Instant>>);

impl Claim {
    pub fn renew(&self, now: Instant) {
        *self.0.lock().unwrap() = now;
    }
}

struct Session {
    heard: Weak<Mutex<Instant>>,
    route: &'static str,
    sound: Option<sound::Session>,
    microphone: Option<Input>,
}

/// The input exists even when there are no speakers. The server reads
/// the user's configuration only at startup, so check each new connection.
pub fn loaded() -> bool {
    installation::enabled()
        && Command::new("timeout")
            .args(["0.5", "pw-link", "-o"])
            .output()
            .is_ok_and(|output| {
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout)
                        .lines()
                        .any(|port| port.starts_with("ipkvm.input:"))
            })
}

impl Devices {
    pub fn start<'scope>(
        scope: &'scope Scope<'scope, '_>,
        waker: &'scope Waker,
        settings: &Settings,
    ) -> Option<Self> {
        if !(settings.allow_sound || settings.allow_microphone)
            || !std::path::Path::new(installation::CLIENT).is_file()
        {
            return None;
        }
        let (sessions, viewers) = mpsc::channel::<Session>();
        scope.spawn(move || {
            for mut session in viewers {
                session.serve(waker);
            }
        });
        Some(Self { sessions })
    }

    pub fn open(
        &self,
        hear: bool,
        speak: bool,
    ) -> (Option<Claim>, Option<Sound>, Option<Microphone>) {
        let route = match (hear, speak) {
            (true, true) => "both",
            (true, false) => "sound",
            (false, true) => "microphone",
            (false, false) => return (None, None, None),
        };
        let (sound, capture) = hear.then(Sound::new).unzip();
        let (microphone, input) = speak.then(Microphone::new).unzip();
        let claim = Claim(Arc::new(Mutex::new(Instant::now())));
        let session = Session {
            heard: Arc::downgrade(&claim.0),
            route,
            sound: capture,
            microphone: input.map(Input::new),
        };
        let _ = self.sessions.send(session);
        (Some(claim), sound, microphone)
    }
}

impl Session {
    fn connected(&self) -> Option<bool> {
        Some(self.heard.upgrade()?.lock().unwrap().elapsed() < SILENCE)
    }

    fn serve(&mut self, waker: &Waker) {
        let mut last = String::new();
        while let Some(connected) = self.connected() {
            if connected {
                if let Err(error) = self.open(waker) {
                    let reason = error.to_string();
                    if reason != last {
                        eprintln!("direct: PipeWire: {reason}");
                        last = reason;
                    }
                }
            }
            if self.connected().is_none() {
                return;
            }
            if let Some(input) = &mut self.microphone {
                input.update(false, waker);
            }
            thread::sleep(Duration::from_millis(250));
        }
    }

    fn open(&mut self, waker: &Waker) -> Result<(), Box<dyn Error>> {
        let (service, client) = Socket::pair(Domain::UNIX, Type::SEQPACKET, None)?;
        service.set_read_timeout(Some(Duration::from_millis(500)))?;
        service.set_write_timeout(Some(Duration::from_millis(500)))?;
        // Limit the backlog if either process stops reading. The kernel
        // doubles these sizes for the socket's own bookkeeping.
        service.set_send_buffer_size(2 * BLOCK * size_of::<i16>())?;
        client.set_send_buffer_size(2 * (PLAYBACK + 1))?;
        let mut child = Command::new(installation::CLIENT)
            .arg(self.route)
            .stdin(OwnedFd::from(client))
            .spawn()?;
        let result = self.stream(service, waker);
        let _ = child.kill();
        child.wait()?;
        result
    }

    fn stream(&mut self, mut socket: Socket, waker: &Waker) -> Result<(), Box<dyn Error>> {
        let mut encoder = self.sound.as_ref().map(|_| Encoder::new()).transpose()?;
        let mut samples = Vec::with_capacity(2 * BLOCK);
        let mut packet = [0; PLAYBACK + 1];
        while self.connected() == Some(true) {
            if socket.read(&mut packet)? != packet.len() {
                return Err("the PipeWire client stopped".into());
            }
            let mut voice = [0; BLOCK * size_of::<i16>()];
            if let Some(input) = &mut self.microphone {
                if let Some(block) = input.update(packet[PLAYBACK] != 0, waker) {
                    for (dst, sample) in voice.as_chunks_mut::<2>().0.iter_mut().zip(block) {
                        *dst = sample.to_ne_bytes();
                    }
                }
            }
            socket.send(&voice)?;
            if let (Some(sound), Some(encoder)) = (&self.sound, &mut encoder) {
                samples.extend(
                    packet[..PLAYBACK]
                        .as_chunks()
                        .0
                        .iter()
                        .copied()
                        .map(f32::from_ne_bytes),
                );
                sound.encode(encoder, &mut samples, waker)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct::microphone::News;
    use mio::{Poll, Token};
    use serde_json::Value;
    use std::net::Shutdown;

    #[test]
    fn only_allowed_directions_reach_the_client() {
        for (sound, microphone) in [(true, false), (false, true), (false, false)] {
            let (sessions, viewers) = mpsc::channel();
            let devices = Devices { sessions };
            let (claim, playback, voice) = devices.open(sound, microphone);
            assert_eq!(playback.is_some(), sound);
            assert_eq!(voice.is_some(), microphone);
            assert_eq!(claim.is_some(), sound || microphone);
            if claim.is_some() {
                let session = viewers.try_recv().unwrap();
                assert_eq!(session.route, if sound { "sound" } else { "microphone" });
                assert_eq!(session.sound.is_some(), sound);
                assert_eq!(session.microphone.is_some(), microphone);
            }
        }
    }

    #[test]
    fn playback_alone_cannot_confirm_the_microphone() {
        let poll = Poll::new().unwrap();
        let waker = Waker::new(poll.registry(), Token(0)).unwrap();
        let (sessions, viewers) = mpsc::channel();
        let devices = Devices { sessions };
        let (_claim, _sound, microphone) = devices.open(true, true);
        let mut microphone = microphone.unwrap();
        let mut session = viewers.try_recv().unwrap();
        for ready in [false, true] {
            microphone.turn(true, true, Value::Null);
            let (service, client) = Socket::pair(Domain::UNIX, Type::SEQPACKET, None).unwrap();
            let mut packet = [0; PLAYBACK + 1];
            packet[PLAYBACK] = u8::from(ready);
            client.send(&packet).unwrap();
            client.shutdown(Shutdown::Write).unwrap();
            session.stream(service, &waker).unwrap_err();
            let Some(News::Answer { result, .. }) = microphone.news() else {
                panic!("no answer to the microphone request");
            };
            assert_eq!(result.is_ok(), ready);
        }
    }

    #[test]
    fn the_claim_outlives_mute_but_not_the_connection() {
        let (sessions, viewers) = mpsc::channel();
        let devices = Devices { sessions };
        let (claim, sound, microphone) = devices.open(true, true);
        let claim = claim.unwrap();
        let session = viewers.recv().unwrap();
        assert_eq!(session.route, "both");
        assert!(microphone.is_some());
        sound.unwrap().set_played(false);
        assert_eq!(session.connected(), Some(true));
        claim.renew(Instant::now() - SILENCE);
        assert_eq!(session.connected(), Some(false));
        claim.renew(Instant::now());
        assert_eq!(session.connected(), Some(true));
        drop(claim);
        assert_eq!(session.connected(), None);
    }
}
