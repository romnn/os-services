//! What the pointer of this computer looks like, for a viewer whose own desktop
//! draws it. Pictures that leave the pointer to the viewer carry none of their own.
//! On Wayland, capture reads the cursor plane it would otherwise draw. Other
//! desktops use a watcher on its own thread.

#[cfg(any(windows, test))]
mod inverting;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(target_os = "linux"))]
mod polled;
#[cfg(target_os = "linux")]
pub(super) mod theme;
#[cfg(target_os = "linux")]
pub(super) mod wayland;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(windows)]
use windows as platform;

#[cfg(target_os = "linux")]
use linux as watch;
#[cfg(not(target_os = "linux"))]
use polled as watch;

use super::viewer::LARGEST_MESSAGE;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    mpsc, Arc, Weak,
};

/// Where a desktop can obtain a cursor for a viewer.
pub enum Source {
    Watch(mpsc::Sender<Session>),
    #[cfg(target_os = "linux")]
    Wayland,
    InPicture,
}

/// Starts a watcher if the desktop needs one.
pub fn start<'scope>(
    scope: &'scope std::thread::Scope<'scope, '_>,
    waker: &'scope mio::Waker,
) -> Source {
    #[cfg(target_os = "linux")]
    if crate::services::accessibility::on_wayland() {
        theme::start_loading();
        return Source::Wayland;
    }
    watch::start(scope, waker).map_or(Source::InPicture, Source::Watch)
}

/// The network's end for a viewer that draws the pointer. The looks end once it is
/// dropped.
pub struct Pointer {
    /// The height of the pictures, also while the pointer stays the same.
    height: Arc<AtomicUsize>,
    /// Each as the message for the viewer, which replaces the one before.
    looks: mpsc::Receiver<Value>,
    /// The newest one, until the network has room for it.
    waiting: Option<Value>,
    /// Closing this end wakes an event-driven watcher as soon as the viewer stops
    /// drawing the pointer.
    #[cfg(target_os = "linux")]
    #[expect(
        dead_code,
        reason = "the peer receives POLLHUP when this socket drops with the pointer"
    )]
    stop: Option<std::os::unix::net::UnixStream>,
}

/// The thread's end.
pub struct Session {
    height: Weak<AtomicUsize>,
    looks: mpsc::Sender<Value>,
    #[cfg(target_os = "linux")]
    stop: Option<std::os::unix::net::UnixStream>,
}

/// How the pointer looks.
#[derive(Debug, PartialEq)]
pub enum Look {
    /// The program in front hides it, as while the user types.
    Hidden,
    /// A program hides and holds it, as a 3D program or game does.
    #[cfg(any(not(target_os = "macos"), test))]
    Caught,
    /// It is there, and the system does not tell its shape.
    Unknown,
    Shape(Shape),
}

/// An image of the pointer, in the pixels of the pictures.
#[derive(Debug, PartialEq)]
pub struct Shape {
    pub width: u32,
    pub height: u32,
    /// The pixel that points.
    pub hot_spot: (u32, u32),
    /// Rows of red, green, blue and alpha, with the colors multiplied by the alpha.
    pub pixels: Vec<u8>,
}

impl Pointer {
    /// The pointer for one viewer. None when the thread is gone, and then it stays in
    /// the pictures.
    pub fn open(sessions: &mpsc::Sender<Session>, height: usize) -> Option<Self> {
        let (pointer, session) = Self::new(height);
        sessions.send(session).ok()?;
        Some(pointer)
    }

    fn new(height: usize) -> (Self, Session) {
        let (sender, looks) = mpsc::channel();
        let height = Arc::new(AtomicUsize::new(height));
        #[cfg(target_os = "linux")]
        let (stop_tx, stop_rx) = std::os::unix::net::UnixStream::pair().ok().unzip();
        let session = Session {
            height: Arc::downgrade(&height),
            looks: sender,
            #[cfg(target_os = "linux")]
            stop: stop_rx,
        };
        let pointer = Self {
            height,
            looks,
            waiting: None,
            #[cfg(target_os = "linux")]
            stop: stop_tx,
        };
        (pointer, session)
    }

    /// A new capture can give the same viewer pictures of another size.
    pub fn set_height(&self, height: usize) {
        self.height.store(height, Ordering::Relaxed);
    }

    /// The message with the newest look that the viewer does not have, if there is `room` for it.
    /// Those before it are left out: an animated pointer must not queue up behind a
    /// slow network.
    pub fn next(&mut self, room: bool) -> Option<Value> {
        self.waiting = self.looks.try_iter().last().or(self.waiting.take());
        self.waiting.take_if(|_| room)
    }
}

impl Session {
    /// The current frame height, or None once the viewer has left.
    pub fn height(&self) -> Option<usize> {
        Some(self.height.upgrade()?.load(Ordering::Relaxed))
    }

    /// Readable end whose peer closes when the viewer stops drawing the pointer.
    #[cfg(target_os = "linux")]
    pub(super) fn stop_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        use std::os::fd::AsFd;
        self.stop.as_ref().map(AsFd::as_fd)
    }

    /// Has the viewer told of this look. The image is compressed here already, on the
    /// thread that looks: the network has pictures to send.
    pub fn tell(&self, look: &Look) {
        // A viewer that has left needs no look.
        let _ = self.looks.send(look.message());
    }
}

impl Look {
    /// The look of a pointer with this image. Programs also hide it with one that has
    /// nothing to see.
    pub fn of(shape: Shape) -> Self {
        let is_clear = shape.pixels.chunks_exact(4).all(|pixel| pixel[3] == 0);
        if is_clear {
            Self::Hidden
        } else {
            Self::Shape(shape)
        }
    }

    fn message(&self) -> Value {
        match self {
            Self::Hidden => json!({"hidden": true}),
            #[cfg(any(not(target_os = "macos"), test))]
            Self::Caught => json!({"hidden": true, "caught": true}),
            Self::Unknown => json!({}),
            Self::Shape(shape) => shape.message().unwrap_or_else(|| Self::Unknown.message()),
        }
    }
}

impl Shape {
    fn message(&self) -> Option<Value> {
        let (x, y) = self.hot_spot;
        let png = STANDARD.encode(self.png());
        (png.len() <= LARGEST_MESSAGE - 1024).then(|| json!({"x": x, "y": y, "png": png}))
    }

    fn png(&self) -> Vec<u8> {
        let mut file = Vec::new();
        let mut encoder = png::Encoder::new(&mut file, self.width, self.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let written = encoder
            .write_header()
            .and_then(|mut writer| writer.write_image_data(&self.straight()));
        // Memory takes all, and the thread makes no shape without its pixels.
        written.expect("the pixels of a shape are a picture");
        file
    }

    /// The pixels with the colors as they are without the alpha, as PNG has them.
    fn straight(&self) -> Vec<u8> {
        let mut pixels = self.pixels.clone();
        for pixel in pixels.chunks_exact_mut(4) {
            let alpha = u32::from(pixel[3]);
            for color in &mut pixel[..3] {
                let whole = (u32::from(*color) * 255 + alpha / 2).checked_div(alpha);
                *color = whole.unwrap_or(0).min(255) as u8;
            }
        }
        pixels
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(color: u8) -> Look {
        Look::Shape(Shape {
            width: 1,
            height: 1,
            hot_spot: (0, 0),
            pixels: vec![color, 0, 0, 255],
        })
    }

    #[test]
    fn a_shape_is_a_png_with_its_hot_spot() {
        // Red, red at half the alpha, and nothing.
        let look = Look::Shape(Shape {
            width: 3,
            height: 1,
            hot_spot: (2, 0),
            pixels: vec![255, 0, 0, 255, 128, 0, 0, 128, 0, 0, 0, 0],
        });
        let message = look.message();
        assert_eq!((&message["x"], &message["y"]), (&json!(2), &json!(0)));
        let file = STANDARD.decode(message["png"].as_str().unwrap()).unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(file))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut pixels).unwrap();
        assert_eq!((frame.width, frame.height), (3, 1));
        assert_eq!(pixels, [255, 0, 0, 255, 255, 0, 0, 128, 0, 0, 0, 0]);
    }

    #[test]
    fn a_pointer_with_nothing_to_see_is_hidden() {
        let with = |alpha| Shape {
            width: 2,
            height: 1,
            hot_spot: (0, 0),
            pixels: vec![0, 0, 0, 0, 0, 0, 0, alpha],
        };
        assert_eq!(Look::of(with(0)), Look::Hidden);
        assert_eq!(Look::of(with(1)), Look::Shape(with(1)));
    }

    #[test]
    fn a_shape_that_no_message_has_room_for_is_not_known() {
        let mut state = 1_u32;
        let mut noise = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        };
        let look = Look::Shape(Shape {
            width: 256,
            height: 256,
            hot_spot: (0, 0),
            pixels: (0..256 * 256)
                .flat_map(|_| [noise(), noise(), noise(), 255])
                .collect(),
        });
        assert_eq!(look.message(), json!({}));
    }

    #[test]
    fn a_slow_network_gets_only_the_newest_look() {
        let (mut pointer, session) = Pointer::new(1080);
        assert_eq!(pointer.next(true), None);
        for look in [shape(1), shape(2)] {
            session.tell(&look);
        }
        assert_eq!(pointer.next(false), None);
        // It waits until there is room, also when nothing newer comes.
        assert_eq!(pointer.next(false), None);
        assert_eq!(pointer.next(true), Some(shape(2).message()));
        assert_eq!(pointer.next(true), None);
        assert_eq!(
            Look::Caught.message(),
            json!({"hidden": true, "caught": true})
        );
    }
}
