//! Hands the matched hardware cursor from the capture to the viewer.

use serde_json::Value;
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(in crate::direct) struct Cursor(Mutex<Delivery>);

#[derive(Default)]
struct Delivery {
    enabled: bool,
    wanted: Option<Arc<Value>>,
    sent: Option<Arc<Value>>,
}

impl Cursor {
    pub fn enable(&self, enabled: bool) {
        let mut delivery = self.0.lock().unwrap();
        if !enabled {
            *delivery = Delivery::default();
        }
        delivery.enabled = enabled;
    }

    pub fn enabled(&self) -> bool {
        self.0.lock().unwrap().enabled
    }

    /// Whether the picture goes without the pointer. The viewer draws it with the
    /// image it has until this one arrives.
    pub fn omit(&self, message: Option<&Arc<Value>>) -> bool {
        let mut delivery = self.0.lock().unwrap();
        if !delivery.enabled {
            return false;
        }
        delivery.wanted = message.cloned();
        message.is_some()
    }

    /// The image that the viewer does not have yet, for when the channel has room.
    pub fn next(&self) -> Option<Arc<Value>> {
        let mut delivery = self.0.lock().unwrap();
        let wanted = delivery.wanted.clone()?;
        if delivery.sent.as_ref() == Some(&wanted) {
            return None;
        }
        delivery.sent = Some(Arc::clone(&wanted));
        Some(wanted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_known_image_stays_out_of_the_picture_and_goes_to_the_viewer_once() {
        let cursor = Cursor::default();
        let first = Arc::new(json!({"png": "first"}));
        let second = Arc::new(json!({"png": "second"}));
        assert!(!cursor.omit(Some(&first)));
        assert_eq!(cursor.next(), None);

        cursor.enable(true);
        for image in [&first, &second, &first] {
            assert!(cursor.omit(Some(image)));
            assert_eq!(cursor.next().as_ref(), Some(image));
            assert!(cursor.omit(Some(image)));
            assert_eq!(cursor.next(), None);
        }
        assert!(!cursor.omit(None));
        assert_eq!(cursor.next(), None);
    }
}
