use super::Action;
use std::{
    future::Future,
    io,
    time::{Duration, Instant},
};

pub(super) fn request(action: Action) -> zbus::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(3);
    complete_by(deadline, ask_logind(action))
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
async fn ask_logind(action: Action) -> zbus::Result<()> {
    let method = match action {
        Action::Restart => "Reboot",
        Action::Sleep => "Suspend",
        Action::Shutdown => "PowerOff",
    };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_power_times_out_even_when_the_bus_never_connects() {
        let result = complete_by(Instant::now(), std::future::pending());
        assert!(
            matches!(result, Err(zbus::Error::InputOutput(err)) if err.kind() == io::ErrorKind::TimedOut)
        );
    }
}
