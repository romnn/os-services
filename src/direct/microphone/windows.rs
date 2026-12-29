//! Windows takes a microphone only from a driver in the kernel, which Microsoft
//! signed. VB-CABLE is one that the user installs: what is played into its output
//! comes out of its microphone. Other programs can play into it too.

use super::{windows_blocks, Voice, RATE, WINDOWS_BUFFER};
use crate::direct::com::{Com, DefaultOutput};
use std::{
    error::Error,
    time::{Duration, Instant},
};
use wasapi::{
    AudioClient, AudioRenderClient, Device, DeviceEnumerator, Direction, Handle, Role, SampleType,
    StreamMode, WasapiError, WaveFormat,
};
use windows::Win32::{
    Foundation::ERROR_NOT_FOUND,
    Media::Audio::{PKEY_AudioEndpoint_FormFactor, Speakers},
    System::Com::STGM_READ,
};

/// What the driver of VB-CABLE calls itself, which a user cannot change as the names of
/// its outputs. The other drivers of its maker have other names.
const DRIVER: &str = "VB-Audio Virtual Cable";
const MISSING: &str =
    "To let programs there hear you, install VB-CABLE on that computer, from vb-cable.com";
const UNCLEAR: &str = "Windows on that computer does not say which output is the one of VB-CABLE";
/// Programs would hear everything that the computer plays.
const PLAYS_INTO_IT: &str = "That computer plays its sound into VB-CABLE, where programs would \
                             hear it. In its sound settings, choose the speakers as the output";
const NO_ANSWER: &str = "The sound of Windows does not answer on that computer";
/// What programs play into, each of which can have an output of its own.
const ROLES: &[Role] = &[Role::Console, Role::Multimedia, Role::Communications];
/// The driver normally takes something every 10 ms.
const PATIENCE: Duration = Duration::from_millis(500);

/// What someone has to do before programs can hear a viewer, if anything.
pub fn missing() -> Option<&'static str> {
    let look = || -> Result<_, WasapiError> {
        let _com = Com::start()?;
        let all = DeviceEnumerator::new()?;
        Ok(cable(&all)?.err())
    };
    match look() {
        Ok(advice) => advice,
        Err(error) => {
            eprintln!("direct: no microphone for programs: {error}");
            Some(NO_ANSWER)
        }
    }
}

/// The output of VB-CABLE, and never any other, or what someone has to do first. An
/// error when Windows does not say what an output is.
fn cable(all: &DeviceEnumerator) -> Result<Result<Device, &'static str>, WasapiError> {
    let mut is_installed = false;
    let mut speakers = Vec::new();
    for output in &all.get_device_collection(Direction::Render)? {
        let output = output?;
        if is_of_the_cable(&output)? {
            is_installed = true;
            // Newer versions have a second one with more channels, for other programs.
            // Only one of the two works at a time.
            if is_a_speaker(&output)? {
                speakers.push(output);
            }
        }
    }
    if !is_installed {
        return Ok(Err(MISSING));
    }
    if is_the_default(all)? {
        return Ok(Err(PLAYS_INTO_IT));
    }
    let only = speakers.pop().filter(|_| speakers.is_empty());
    Ok(only.ok_or(UNCLEAR))
}

/// Whether anything of the computer plays into the cable by itself.
fn is_the_default(all: &DeviceEnumerator) -> Result<bool, WasapiError> {
    for &role in ROLES {
        match all.get_default_device_for_role(Direction::Render, role) {
            Ok(output) if is_of_the_cable(&output)? => return Ok(true),
            Ok(_) => {}
            // The computer has none.
            Err(WasapiError::Windows(error)) if error.code() == ERROR_NOT_FOUND.to_hresult() => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

fn is_of_the_cable(output: &Device) -> Result<bool, WasapiError> {
    Ok(is_the_driver(&output.get_interface_friendlyname()?))
}

/// Windows puts a number in front once it has installed the driver anew, as in
/// "2- VB-Audio Virtual Cable".
fn is_the_driver(name: &str) -> bool {
    let first = name.split_once("- ").filter(|(number, _)| {
        !number.is_empty() && number.bytes().all(|digit| digit.is_ascii_digit())
    });
    first.map_or(name, |(_, name)| name) == DRIVER
}

/// Whether the driver says that this output is a speaker, and not a line out.
fn is_a_speaker(output: &Device) -> Result<bool, WasapiError> {
    // SAFETY: these calls only read a property, whose value frees itself.
    let kind = unsafe {
        let properties = output.as_immdevice().OpenPropertyStore(STGM_READ)?;
        properties.GetValue(&PKEY_AudioEndpoint_FormFactor)?
    };
    Ok(u32::try_from(&kind)? == Speakers.0 as u32)
}

/// A stream into VB-CABLE.
pub struct Output {
    client: AudioClient,
    voice: AudioRenderClient,
    /// Tells that the driver took something.
    taken: Handle,
    all: DeviceEnumerator,
    default: DefaultOutput,
    /// The last field, since the fields drop in their order.
    _com: Com,
}

impl Output {
    pub fn open(lifetime: &Voice) -> Result<Self, Box<dyn Error>> {
        // The first of these, since the last one drops first.
        let com = Com::start()?;
        let all = DeviceEnumerator::new()?;
        let default = DefaultOutput::watch(&all, ROLES)?;
        let mut client = cable(&all)??.get_iaudioclient()?;
        let format = WaveFormat::new(16, 16, SampleType::Int, RATE as usize, 1, None);
        let mode = StreamMode::EventsShared {
            // Windows converts to the format of the driver.
            autoconvert: true,
            // In steps of 100 ns.
            buffer_duration_hns: WINDOWS_BUFFER as i64 * 10_000_000 / i64::from(RATE),
        };
        client.initialize_client(&format, Direction::Render, mode, None)?;
        let room = client.get_buffer_size()?;
        if (room as usize) < WINDOWS_BUFFER {
            return Err(format!("Windows has room for {room} samples only").into());
        }
        let taken = client.set_get_eventhandle()?;
        let voice = client.get_audiorenderclient()?;
        lifetime.still_wanted()?;
        client.start_stream()?;
        Ok(Self {
            client,
            voice,
            taken,
            all,
            default,
            _com: com,
        })
    }

    /// Returns when there is room and how many blocks fit then. An error also
    /// once the computer plays its own sound into the cable.
    pub fn wait(&mut self) -> Result<Option<(Instant, usize)>, Box<dyn Error>> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let left = deadline
                .saturating_duration_since(Instant::now())
                .as_millis();
            if left == 0 {
                return Err(NO_ANSWER.into());
            }
            self.taken.wait_for_event(left as u32)?;
            if self.default.has_changed() && is_the_default(&self.all)? {
                return Err(PLAYS_INTO_IT.into());
            }
            let blocks = windows_blocks(self.client.get_current_padding()? as usize);
            if blocks > 0 {
                return Ok(Some((Instant::now(), blocks)));
            }
        }
    }

    pub fn write(&mut self, block: &[i16]) -> Result<(), Box<dyn Error>> {
        let encoded: Vec<u8> = block
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        Ok(self.voice.write_to_device(&encoded, None)?)
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        // Windows forgets what still waits. What is in the driver already, programs
        // still hear. An error means that the driver is gone.
        let _ = self.client.stop_stream();
        let _ = self.client.reset_stream();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_one_driver_is_the_cable() {
        for name in ["VB-Audio Virtual Cable", "2- VB-Audio Virtual Cable"] {
            assert!(is_the_driver(name), "{name}");
        }
        for name in [
            "VB-Audio Cable A",
            "VB-Audio Voicemeeter VAIO",
            "Speakers VB-Audio Virtual Cable",
            "- VB-Audio Virtual Cable",
            "VB-Audio Virtual Cable 2",
        ] {
            assert!(!is_the_driver(name), "{name}");
        }
    }
}
