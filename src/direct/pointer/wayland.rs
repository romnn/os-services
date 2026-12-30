//! Hands the matched hardware cursor from the capture to the viewer.

use serde_json::Value;
use std::sync::{Arc, Mutex};

#[derive(Default)]
pub(in crate::direct) struct Cursor(Mutex<Delivery>);

#[derive(Default)]
struct Delivery {
    enabled: bool,
    wanted: Option<Arc<Value>>,
    in_flight: Option<Arc<Value>>,
    received: Option<Arc<Value>>,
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

    /// The frame can omit the plane only when the viewer has its visible shape.
    pub fn omit(&self, message: Option<&Arc<Value>>) -> bool {
        let mut delivery = self.0.lock().unwrap();
        if !delivery.enabled {
            return false;
        }
        delivery.wanted = message.cloned();
        message.is_some_and(|message| {
            delivery.in_flight.is_none() && delivery.received.as_ref() == Some(message)
        })
    }

    /// When the RPC queue has drained, its reliable channel has acknowledged
    /// the last notification and has room for the next one.
    pub fn rpc_drained(&self) -> Option<Arc<Value>> {
        let mut delivery = self.0.lock().unwrap();
        if let Some(sent) = delivery.in_flight.take() {
            delivery.received = Some(sent);
        }
        let wanted = delivery.wanted.as_ref()?;
        if delivery.received.as_ref() == Some(wanted) {
            return None;
        }
        let wanted = Arc::clone(wanted);
        delivery.in_flight = Some(Arc::clone(&wanted));
        Some(wanted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_delivered_shape_can_be_left_out_of_the_picture() {
        let cursor = Cursor::default();
        let first = Arc::new(json!({"png": "first"}));
        let second = Arc::new(json!({"png": "second"}));
        cursor.enable(true);
        assert!(!cursor.omit(Some(&first)));
        assert_eq!(cursor.rpc_drained(), Some(Arc::clone(&first)));
        assert!(!cursor.omit(Some(&first)));
        assert_eq!(cursor.rpc_drained(), None);
        assert!(cursor.omit(Some(&first)));

        assert!(!cursor.omit(None));
        assert_eq!(cursor.rpc_drained(), None);
        assert!(!cursor.omit(Some(&second)));
        assert_eq!(cursor.rpc_drained(), Some(Arc::clone(&second)));
        assert!(!cursor.omit(Some(&first)));
        assert!(!cursor.omit(Some(&second)));
        assert_eq!(cursor.rpc_drained(), None);
        assert!(cursor.omit(Some(&second)));
    }
}
