//! Power requests for the signed-in desktop user. The system can refuse,
//! and may stop the network before its answer gets back to the viewer.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

use mio::Waker;
use serde::Serialize;
use serde_json::Value;
use std::{
    sync::{mpsc, Arc},
    thread,
};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Action {
    Restart,
    Sleep,
    Shutdown,
}

#[derive(Clone, Copy, Serialize)]
pub struct Controls {
    mac: Option<[u8; 6]>,
}

pub struct Power {
    pub controls: Controls,
    pending: Option<(Value, mpsc::Receiver<bool>)>,
}

impl Power {
    pub fn new(mac: Option<[u8; 6]>) -> Self {
        Self {
            controls: Controls { mac },
            pending: None,
        }
    }

    /// The network thread must keep sending pictures while the system decides.
    pub fn request(
        &mut self,
        id: &Value,
        params: &Value,
        waker: &Arc<Waker>,
    ) -> Result<(), (i32, &'static str)> {
        let action = action(params).ok_or(super::viewer::INVALID_PARAMS)?;
        if self.pending.is_some() {
            return Err((-32000, "A power request is in progress"));
        }
        let (send, receive) = mpsc::channel();
        let wake = Arc::clone(waker);
        thread::Builder::new()
            .spawn(move || {
                let result = platform::request(action);
                if let Err(err) = &result {
                    eprintln!("direct: {action:?} failed: {err}");
                }
                let _ = send.send(result.is_ok());
                let _ = wake.wake();
            })
            .map_err(|_| (-32000, "Cannot start the power request"))?;
        self.pending = Some((id.clone(), receive));
        Ok(())
    }

    pub fn reply(&mut self) -> Option<(Value, bool)> {
        let (_, receive) = self.pending.as_ref()?;
        let accepted = receive.try_recv().ok()?;
        let (id, _) = self.pending.take()?;
        Some((id, accepted))
    }
}

fn action(params: &Value) -> Option<Action> {
    match params["action"].as_str()? {
        "restart" => Some(Action::Restart),
        "sleep" => Some(Action::Sleep),
        "shutdown" => Some(Action::Shutdown),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn direct_power_accepts_only_three_actions() {
        assert_eq!(action(&json!({"action":"restart"})), Some(Action::Restart));
        assert_eq!(action(&json!({"action":"sleep"})), Some(Action::Sleep));
        assert_eq!(
            action(&json!({"action":"shutdown"})),
            Some(Action::Shutdown)
        );
        assert_eq!(action(&json!({"action":"Reboot"})), None);
        assert_eq!(action(&json!({"action":"wake"})), None);
        assert_eq!(action(&json!({})), None);
    }
}
