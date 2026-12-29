//! Power requests for the signed-in desktop user. The system can refuse,
//! and may stop the network before its answer gets back to the viewer.

use mio::Waker;
use serde::Serialize;
use serde_json::Value;
use std::{
    fs,
    future::Future,
    io,
    net::IpAddr,
    sync::{mpsc, Arc},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Serialize)]
pub struct Controls {
    mac: Option<[u8; 6]>,
}

pub struct Power {
    pub controls: Controls,
    pending: Option<(Value, mpsc::Receiver<bool>)>,
}

impl Power {
    pub fn new(ip: IpAddr) -> Self {
        Self {
            controls: Controls { mac: local_mac(ip) },
            pending: None,
        }
    }

    /// The network thread must keep sending pictures while logind decides.
    pub fn request(
        &mut self,
        id: &Value,
        params: &Value,
        waker: &Arc<Waker>,
    ) -> Result<(), (i32, &'static str)> {
        let method = method(params).ok_or(super::viewer::INVALID_PARAMS)?;
        if self.pending.is_some() {
            return Err((-32000, "A power request is in progress"));
        }
        let (send, receive) = mpsc::channel();
        let wake = Arc::clone(waker);
        let deadline = Instant::now() + Duration::from_secs(3);
        thread::Builder::new()
            .spawn(move || {
                let result = complete_by(deadline, ask_logind(method));
                if let Err(error) = &result {
                    eprintln!("direct: {method} failed: {error}");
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

fn method(params: &Value) -> Option<&'static str> {
    match params["action"].as_str()? {
        "restart" => Some("Reboot"),
        "sleep" => Some("Suspend"),
        "shutdown" => Some("PowerOff"),
        _ => None,
    }
}

/// Connecting to the bus can stall before logind even sees the request.
fn complete_by(
    deadline: Instant,
    request: impl Future<Output = zbus::Result<()>>,
) -> zbus::Result<()> {
    let runtime = zruntime::SharedRuntime::new()?;
    runtime
        .block_on(runtime.timeout_at(deadline, request))
        .map_err(io::Error::from)?
}

/// A request that needs more rights must fail without opening a password
/// dialog on the other computer.
async fn ask_logind(method: &str) -> zbus::Result<()> {
    let bus = zbus::Connection::system().await?;
    bus.call_method(
        Some("org.freedesktop.login1"),
        "/org/freedesktop/login1",
        Some("org.freedesktop.login1.Manager"),
        method,
        &false,
    )
    .await?;
    Ok(())
}

/// Only a local connection uses a private IPv4 address. A viewer on
/// Tailscale cannot broadcast on the computer's behalf while it sleeps.
fn local_mac(ip: IpAddr) -> Option<[u8; 6]> {
    if !matches!(ip, IpAddr::V4(address) if address.is_private()) {
        return None;
    }
    let interface = if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .find(|i| i.ip() == ip)?;
    let address = fs::read_to_string(format!("/sys/class/net/{}/address", interface.name)).ok()?;
    let bytes = address.trim().split(':').map(|s| u8::from_str_radix(s, 16));
    let mac: [u8; 6] = bytes.collect::<Result<Vec<_>, _>>().ok()?.try_into().ok()?;
    (mac != [0; 6] && mac[0] & 1 == 0).then_some(mac)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn direct_power_times_out_even_when_the_bus_never_connects() {
        let result = complete_by(Instant::now(), std::future::pending());
        assert!(
            matches!(result, Err(zbus::Error::InputOutput(e)) if e.kind() == io::ErrorKind::TimedOut)
        );
    }

    #[test]
    fn direct_power_calls_only_three_methods() {
        assert_eq!(method(&json!({"action":"restart"})), Some("Reboot"));
        assert_eq!(method(&json!({"action":"sleep"})), Some("Suspend"));
        assert_eq!(method(&json!({"action":"shutdown"})), Some("PowerOff"));
        assert_eq!(method(&json!({"action":"Reboot"})), None);
        assert_eq!(method(&json!({"action":"wake"})), None);
        assert_eq!(method(&json!({})), None);
    }
}
