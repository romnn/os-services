//! What a picture shows of the screen, while an encoder can hold the picture back.

use std::collections::VecDeque;

/// What a viewer learns of the pixels of a picture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scene {
    /// When the screen showed the change that they show, on the clock of
    /// `video::clock`.
    /// All pictures of a screen that stands still have the same moment.
    /// None when the system does not tell.
    pub changed_us: Option<u64>,
    /// Whether the capture included the pointer, even if it was hidden.
    pub pointer: bool,
}

/// The scenes of the pictures that went to an encoder, each with the time of its
/// first picture in the stream.
pub struct Scenes(VecDeque<(u64, Scene)>);

impl Default for Scenes {
    fn default() -> Self {
        let unknown = Scene {
            changed_us: None,
            pointer: true,
        };
        Self(VecDeque::from([(0, unknown)]))
    }
}

impl Scenes {
    /// The scene of the picture that went to the encoder last.
    pub fn last(&self) -> Scene {
        let (_, scene) = self.0[self.0.len() - 1];
        scene
    }

    /// Notes the scene of a picture that goes to the encoder now.
    pub fn record(&mut self, time: u64, scene: Scene) {
        if scene != self.last() {
            self.0.push_back((time, scene));
        }
    }

    /// The scene of a picture that comes back.
    ///
    /// Without B frames they come in order, even when the encoder holds one back or
    /// drops the first picture of a scene.
    pub fn at(&mut self, time: u64) -> Scene {
        while self.0.get(1).is_some_and(|&(first, _)| first <= time) {
            self.0.pop_front();
        }
        let (_, scene) = self.0[0];
        scene
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_late_picture_keeps_its_scene_even_across_a_dropped_one() {
        let scene = |changed_us, pointer| Scene {
            changed_us: Some(changed_us),
            pointer,
        };
        let mut scenes = Scenes::default();
        assert_eq!(scenes.at(5).changed_us, None);
        for (time, shown) in [
            (10, scene(7, true)),
            (20, scene(18, true)),
            (30, scene(18, true)),
            (40, scene(18, false)),
            (50, scene(44, false)),
        ] {
            scenes.record(time, shown);
            assert_eq!(scenes.last(), shown);
        }
        assert_eq!(scenes.at(10), scene(7, true));
        // The encoder dropped the picture of 20, and its repeat shows the change.
        assert_eq!(scenes.at(30), scene(18, true));
        assert_eq!(scenes.at(40), scene(18, false));
        assert_eq!(scenes.at(50), scene(44, false));
        // A repeat of the last one.
        assert_eq!(scenes.at(60), scene(44, false));
    }
}
