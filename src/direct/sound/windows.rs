//! Captures what the default output of Windows plays, which Windows calls loopback.
//! That is also what the programs of other users who are signed in play. So there is
//! no sound while one of them is at the screen.
//!
//! The speakers go on playing. Only a mute would silence them, and Windows keeps
//! that: after a crash or a power cut the computer would stay silent.

use super::{CHANNELS, RATE};
use crate::direct::{
    com::{Com, DefaultOutput},
    screen,
};
use std::{
    collections::VecDeque,
    error::Error,
    time::{Duration, Instant},
};
use wasapi::{
    AudioCaptureClient, AudioClient, Device, DeviceEnumerator, Direction, Handle, Role, SampleType,
    StreamMode, WasapiError, WaveFormat,
};

/// The longest that a read waits for sound, in milliseconds. Windows sends none
/// while nothing plays.
const PATIENCE_MS: u32 = 500;
/// The sound that waits at most until it is read, in steps of 100 ns. It is
/// handed over every 10 ms however long this is.
const BUFFER: i64 = 1_000_000;
/// How often to look whether the user is still at the screen.
const LOOK: Duration = Duration::from_secs(1);

/// Whether there is an output to capture from.
pub fn is_available() -> bool {
    Com::start().is_ok_and(|_com| {
        DeviceEnumerator::new()
            .and_then(|all| default(&all))
            .is_ok()
    })
}

fn default(all: &DeviceEnumerator) -> Result<Device, WasapiError> {
    all.get_default_device_for_role(Direction::Render, Role::Console)
}

/// An error while another user is at the screen, or nobody.
fn for_the_user() -> Result<(), &'static str> {
    if screen::is_the_users() {
        Ok(())
    } else {
        Err("the user is not at the screen")
    }
}

/// A stream of what the default output plays.
pub struct Capture {
    /// The name of the output.
    output: String,
    client: AudioClient,
    sound: AudioCaptureClient,
    /// Tells that there is sound to read.
    ready: Handle,
    default: DefaultOutput,
    next_look: Instant,
    bytes: VecDeque<u8>,
    /// The last field, since the fields drop in their order.
    _com: Com,
}

impl Capture {
    pub fn open(_silent: bool, _wanted: &dyn Fn() -> bool) -> Result<Self, Box<dyn Error>> {
        for_the_user()?;
        // The first of these, since the last one drops first.
        let com = Com::start()?;
        let all = DeviceEnumerator::new()?;
        let watch = DefaultOutput::watch(&all, &[Role::Console])?;
        let device = default(&all)?;
        let mut client = device.get_iaudioclient()?;
        let format = WaveFormat::new(32, 32, SampleType::Float, RATE as usize, CHANNELS, None);
        let mode = StreamMode::EventsShared {
            // Windows converts from the format of the output.
            autoconvert: true,
            buffer_duration_hns: BUFFER,
        };
        // To capture from an output is what makes it loopback.
        client.initialize_client(&format, Direction::Capture, mode, None)?;
        let ready = client.set_get_eventhandle()?;
        let sound = client.get_audiocaptureclient()?;
        client.start_stream()?;
        Ok(Self {
            output: device.get_friendlyname()?,
            client,
            sound,
            ready,
            default: watch,
            next_look: Instant::now() + LOOK,
            bytes: VecDeque::new(),
            _com: com,
        })
    }

    /// The name of the output.
    pub fn output(&self) -> &str {
        &self.output
    }

    /// Waits for the next sound, and appends it to `samples`. False when none came
    /// for a while, as while nothing plays.
    pub fn read(&mut self, samples: &mut Vec<f32>) -> Result<bool, Box<dyn Error>> {
        let ready = self.ready.wait_for_event(PATIENCE_MS);
        if self.default.has_changed() {
            return Err("another output is the default".into());
        }
        if self.next_look <= Instant::now() {
            self.next_look = Instant::now() + LOOK;
            for_the_user()?;
        }
        if ready.is_err() {
            // An output that is gone gives no sound either, but fails here.
            self.client.get_current_padding()?;
            return Ok(false);
        }
        while self.sound.get_next_packet_size()?.unwrap_or(0) > 0 {
            self.sound.read_from_device_to_deque(&mut self.bytes)?;
        }
        let (encoded, _) = self.bytes.make_contiguous().as_chunks();
        samples.extend(encoded.iter().copied().map(f32::from_le_bytes));
        self.bytes.clear();
        Ok(true)
    }
}
