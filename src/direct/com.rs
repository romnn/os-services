//! What the sound of the computer and the viewer's microphone both need of Windows.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use wasapi::{
    deinitialize, initialize_mta, DeviceEnumerator, DeviceEventCallbacks, DeviceEventRegistration,
    Direction, Role, WasapiError,
};

/// COM on this thread, until the value drops. What came from COM has to go first.
pub struct Com;

impl Com {
    pub fn start() -> Result<Self, WasapiError> {
        initialize_mta().ok()?;
        Ok(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: this ends what `start` began on this thread.
        unsafe { deinitialize() };
    }
}

/// Tells when another output becomes the default. Whoever looks one up starts this
/// before, or misses a change in between.
pub struct DefaultOutput {
    changed: Arc<AtomicBool>,
    _changes: DeviceEventRegistration,
}

impl DefaultOutput {
    /// Watches the default for these roles.
    pub fn watch(all: &DeviceEnumerator, roles: &'static [Role]) -> Result<Self, WasapiError> {
        let changed = Arc::new(AtomicBool::new(false));
        let mut callbacks = DeviceEventCallbacks::new();
        callbacks.set_default_device_callback({
            let changed = changed.clone();
            move |direction, role, _| {
                if direction == Direction::Render && roles.contains(&role) {
                    changed.store(true, Ordering::Relaxed);
                }
            }
        });
        Ok(Self {
            changed,
            _changes: all.register_notification_callback(callbacks)?,
        })
    }

    /// Whether it changed since the last time.
    pub fn has_changed(&self) -> bool {
        self.changed.swap(false, Ordering::Relaxed)
    }
}
