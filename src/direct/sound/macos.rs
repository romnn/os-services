//! A Mac has no sound for a viewer yet.

use std::{borrow::Cow, convert::Infallible, error::Error};

pub fn is_available() -> bool {
    false
}

/// A capture that never opens.
pub struct Capture(Infallible);

impl Capture {
    pub fn open() -> Result<Self, Box<dyn Error>> {
        Err("a Mac has none for a viewer yet".into())
    }

    pub fn output(&self) -> Cow<'_, str> {
        match self.0 {}
    }

    pub fn read(&mut self, _samples: &mut Vec<f32>) -> Result<(), Box<dyn Error>> {
        match self.0 {}
    }
}
