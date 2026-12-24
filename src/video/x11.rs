//! The X server of NVIDIA's proprietary driver, which leaves every DRM plane
//! empty: its displays, and copies of what they show. It needs no privilege,
//! unlike a grab of the scanout.
//!
//! The server copies the screen into a pixmap on the GPU, from which
//! `kms_nvenc.cpp` encodes it. The hardware cursor is not in the copy, so it
//! comes beside it.

use super::display::Area;
use std::error::Error;
use x11rb::{
    connection::{Connection, RequestConnection as _},
    protocol::{
        randr::{self, ConnectionExt as _, ModeInfo, NotifyMask, Rotation},
        sync::{self, ConnectionExt as _},
        xfixes::{ConnectionExt as _, CursorNotifyMask},
        xproto::{AtomEnum, ConnectionExt as _, CreateGCAux, Gcontext, Pixmap, SubwindowMode},
        Event,
    },
    rust_connection::RustConnection,
};

/// How the name of the RandR provider that draws the screen starts when it
/// is NVIDIA's proprietary driver.
const NVIDIA_PROVIDER: &[u8] = b"NVIDIA";
/// The base block of an EDID, in 4-byte units. It holds the monitor's name.
const EDID_LONGS: u32 = 32;

/// An output of the X screen with a monitor.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    /// The name RandR gives it, such as "DP-2".
    pub name: String,
    /// The size of its mode, the way up that the user sees it. Zero while the
    /// output is off.
    pub size: (u32, u32),
    /// The part of the X screen it shows.
    pub area: Area,
    pub refresh_hz: u32,
    pub primary: bool,
    pub edid: Vec<u8>,
}

/// The outputs of the X screen that DISPLAY names, or None without an X
/// server on NVIDIA's driver.
pub fn outputs() -> Result<Option<Vec<Output>>, Box<dyn Error>> {
    // Without DISPLAY there is no X session, which is no error.
    if std::env::var_os("DISPLAY").is_none() {
        return Ok(None);
    }
    let (connection, screen) = x11rb::connect(None)?;
    let root = connection.setup().roots[screen].root;
    if !draws_with_nvidia(&connection, root)? {
        return Ok(None);
    }
    list_outputs(&connection, root).map(Some)
}

/// Whether NVIDIA's driver draws the screen. The provider that does comes
/// first in RandR's list. Xwayland has no provider.
fn draws_with_nvidia(connection: &RustConnection, root: u32) -> Result<bool, Box<dyn Error>> {
    if connection
        .extension_information(randr::X11_EXTENSION_NAME)?
        .is_none()
    {
        return Ok(false);
    }
    connection.randr_query_version(1, 5)?.reply()?;
    let providers = connection.randr_get_providers(root)?.reply()?;
    let Some(&first) = providers.providers.first() else {
        return Ok(false);
    };
    let provider = connection
        .randr_get_provider_info(first, providers.timestamp)?
        .reply()?;
    Ok(provider.name.starts_with(NVIDIA_PROVIDER))
}

fn list_outputs(connection: &RustConnection, root: u32) -> Result<Vec<Output>, Box<dyn Error>> {
    let resources = connection
        .randr_get_screen_resources_current(root)?
        .reply()?;
    let primary = connection.randr_get_output_primary(root)?.reply()?.output;
    let edid = connection.intern_atom(false, b"EDID")?.reply()?.atom;
    let mut outputs = Vec::new();
    for output in resources.outputs {
        let info = connection
            .randr_get_output_info(output, resources.config_timestamp)?
            .reply()?;
        if info.connection != randr::Connection::CONNECTED {
            continue;
        }
        let edid = connection
            .randr_get_output_property(output, edid, AtomEnum::ANY, 0, EDID_LONGS, false, false)?
            .reply()?;
        let mut listed = Output {
            name: String::from_utf8_lossy(&info.name).into_owned(),
            size: (0, 0),
            area: Area::default(),
            refresh_hz: 0,
            primary: output == primary,
            edid: edid.data,
        };
        if info.crtc != x11rb::NONE {
            let crtc = connection
                .randr_get_crtc_info(info.crtc, resources.config_timestamp)?
                .reply()?;
            if let Some(mode) = resources.modes.iter().find(|mode| mode.id == crtc.mode) {
                listed.size = shown_size(mode, crtc.rotation);
                listed.refresh_hz = refresh_hz(mode);
                listed.area = Area {
                    x: crtc.x.into(),
                    y: crtc.y.into(),
                    width: crtc.width.into(),
                    height: crtc.height.into(),
                };
            }
        }
        outputs.push(listed);
    }
    Ok(outputs)
}

/// The size of a mode after the rotation of its display.
fn shown_size(mode: &ModeInfo, rotation: Rotation) -> (u32, u32) {
    let (width, height) = (mode.width.into(), mode.height.into());
    if rotation.intersects(Rotation::ROTATE90 | Rotation::ROTATE270) {
        (height, width)
    } else {
        (width, height)
    }
}

/// The refresh rate of a mode, rounded: a mode of 59.94 Hz counts as 60.
fn refresh_hz(mode: &ModeInfo) -> u32 {
    let pixels = u32::from(mode.htotal) * u32::from(mode.vtotal);
    if pixels == 0 {
        return 0;
    }
    (mode.dot_clock + pixels / 2) / pixels
}

/// The cursor's image as the server last gave it: premultiplied ARGB.
struct CursorImage {
    hotspot: (i32, i32),
    width: u32,
    height: u32,
    pixels: Vec<u32>,
}

/// The cursor, in the pixels of the display's part of the X screen.
pub struct Cursor<'a> {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub pixels: &'a [u32],
}

/// The copies of what one output shows.
pub struct Screen {
    connection: RustConnection,
    root: u32,
    output: Output,
    pixmap: Pixmap,
    gc: Gcontext,
    /// Triggers when the GPU has finished a copy.
    fence: sync::Fence,
    /// The output is off, or shows another mode or part of the screen.
    output_changed: bool,
    /// None until it is read, and when the server shows another one.
    cursor: Option<CursorImage>,
    /// Where the pointer was at the last copy, on the X screen.
    pointer: (i32, i32),
}

impl Screen {
    /// Opens copies of the output with this RandR name, or None while no such
    /// output shows a picture.
    pub fn open(name: &str) -> Result<Option<Self>, Box<dyn Error>> {
        let (connection, screen) = x11rb::connect(None)?;
        let (root, depth) = {
            let screen = &connection.setup().roots[screen];
            (screen.root, screen.root_depth)
        };
        connection.randr_query_version(1, 5)?.reply()?;
        connection.xfixes_query_version(5, 0)?.reply()?;
        connection.sync_initialize(3, 1)?.reply()?;
        connection.randr_select_input(
            root,
            NotifyMask::SCREEN_CHANGE | NotifyMask::CRTC_CHANGE | NotifyMask::OUTPUT_CHANGE,
        )?;
        connection.xfixes_select_cursor_input(root, CursorNotifyMask::DISPLAY_CURSOR)?;
        let Some(output) = list_outputs(&connection, root)?
            .into_iter()
            .find(|output| output.name == name && output.size != (0, 0))
        else {
            return Ok(None);
        };
        let Area { width, height, .. } = output.area;
        let pixmap = connection.generate_id()?;
        connection
            .create_pixmap(depth, pixmap, root, width as u16, height as u16)?
            .check()?;
        // The windows of the desktop are children of the root window.
        let gc = connection.generate_id()?;
        let options = CreateGCAux::new()
            .subwindow_mode(SubwindowMode::INCLUDE_INFERIORS)
            .graphics_exposures(0);
        connection.create_gc(gc, pixmap, &options)?.check()?;
        let fence = connection.generate_id()?;
        connection.sync_create_fence(root, fence, false)?.check()?;
        Ok(Some(Self {
            connection,
            root,
            output,
            pixmap,
            gc,
            fence,
            output_changed: false,
            cursor: None,
            pointer: (0, 0),
        }))
    }

    pub fn output(&self) -> &Output {
        &self.output
    }

    /// The pixmap that `copy` fills, which has the size of the output's area.
    pub fn pixmap(&self) -> Pixmap {
        self.pixmap
    }

    /// Copies what the output shows into the pixmap, and returns when the GPU
    /// has finished. False when the output changed: the pixmap then holds no
    /// picture of it, and this capture never has one again.
    pub fn copy(&mut self) -> Result<bool, Box<dyn Error>> {
        let connection = &self.connection;
        let Area {
            x,
            y,
            width,
            height,
        } = self.output.area;
        let (x, y, width, height) = (x as i16, y as i16, width as u16, height as u16);
        connection.copy_area(self.root, self.pixmap, self.gc, x, y, 0, 0, width, height)?;
        connection.sync_trigger_fence(self.fence)?;
        connection.sync_await_fence(&[self.fence])?;
        connection.sync_reset_fence(self.fence)?;
        // The server holds back this request until the fence triggers, so
        // its answer says that the copy is there. Every change of the output
        // and every error up to the copy arrive before the answer.
        let pointer = connection.query_pointer(self.root)?.reply()?;
        self.pointer = (pointer.root_x.into(), pointer.root_y.into());
        self.take_events()?;
        if self.output_changed {
            return Ok(false);
        }
        let connection = &self.connection;
        if self.cursor.is_none() {
            let image = connection.xfixes_get_cursor_image()?.reply()?;
            self.cursor = Some(CursorImage {
                hotspot: (image.xhot.into(), image.yhot.into()),
                width: image.width.into(),
                height: image.height.into(),
                pixels: image.cursor_image,
            });
        }
        Ok(true)
    }

    /// The cursor as of the last copy; None before the first.
    pub fn cursor(&self) -> Option<Cursor<'_>> {
        let image = self.cursor.as_ref()?;
        Some(Cursor {
            x: self.pointer.0 - image.hotspot.0 - self.output.area.x,
            y: self.pointer.1 - image.hotspot.1 - self.output.area.y,
            width: image.width,
            height: image.height,
            pixels: &image.pixels,
        })
    }

    /// Takes the events that arrived. An error of a request without an answer,
    /// such as the copy, is one of them.
    fn take_events(&mut self) -> Result<(), Box<dyn Error>> {
        let mut screen_changed = false;
        while let Some(event) = self.connection.poll_for_event()? {
            match event {
                Event::Error(error) => return Err(format!("the X server: {error:?}").into()),
                Event::RandrNotify(_) | Event::RandrScreenChangeNotify(_) => screen_changed = true,
                Event::XfixesCursorNotify(_) => self.cursor = None,
                _ => {}
            }
        }
        if screen_changed {
            let outputs = list_outputs(&self.connection, self.root)?;
            self.output_changed |= !outputs.contains(&self.output);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 3840x2160 at 60 Hz in the timing of CTA-861.
    fn mode() -> ModeInfo {
        ModeInfo {
            width: 3840,
            height: 2160,
            dot_clock: 594_000_000,
            htotal: 4400,
            vtotal: 2250,
            ..ModeInfo::default()
        }
    }

    #[test]
    fn a_display_on_its_side_swaps_the_size_of_its_mode() {
        assert_eq!(shown_size(&mode(), Rotation::ROTATE0), (3840, 2160));
        assert_eq!(shown_size(&mode(), Rotation::ROTATE180), (3840, 2160));
        assert_eq!(shown_size(&mode(), Rotation::ROTATE90), (2160, 3840));
        let mirrored = Rotation::ROTATE270 | Rotation::REFLECT_X;
        assert_eq!(shown_size(&mode(), mirrored), (2160, 3840));
    }

    #[test]
    fn the_refresh_rate_is_rounded() {
        assert_eq!(refresh_hz(&mode()), 60);
        let ntsc = ModeInfo {
            dot_clock: 593_406_593,
            ..mode()
        };
        assert_eq!(refresh_hz(&ntsc), 60);
        assert_eq!(refresh_hz(&ModeInfo::default()), 0);
    }
}
