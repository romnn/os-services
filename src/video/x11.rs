//! The X server of NVIDIA's proprietary driver, which runs its outputs
//! without DRM and leaves their connectors with no scanout: its outputs, and
//! copies of what one of them shows. It needs no privilege, unlike a grab of
//! the scanout.
//!
//! The server copies the screen into a pixmap on the GPU, from which
//! `x11_nvenc.h` encodes it. The hardware cursor is not in the copy, so it
//! comes beside it.
//!
//! `Place` tells where in the X screen a display is, under every driver.

use super::display::{Area, CaptureTarget, EDID_BASE_BLOCK};
use super::pointer::Reach;
use crate::services::accessibility::on_x11;
use std::{
    error::Error,
    io, mem,
    os::fd::AsRawFd,
    ptr,
    sync::{Mutex, PoisonError},
    thread,
    time::Instant,
};
use x11rb::{
    connection::Connection,
    protocol::{
        damage::{self, ConnectionExt as _, ReportLevel},
        randr::{
            self, ConnectionExt as _, GetScreenResourcesCurrentReply, ModeInfo, Notify,
            NotifyEvent, NotifyMask, Rotation,
        },
        sync::{self, ConnectionExt as _},
        xfixes::{ConnectionExt as _, CursorNotifyMask},
        xproto::{AtomEnum, ConnectionExt as _, CreateGCAux, Gcontext, Pixmap, SubwindowMode},
        Event,
    },
    rust_connection::RustConnection,
};

/// How the name of a RandR provider starts when it is NVIDIA's proprietary
/// driver.
const NVIDIA_PROVIDER: &[u8] = b"NVIDIA";

/// An output of the X screen with a monitor.
pub struct Output {
    /// The name RandR gives it, such as "DP-2".
    pub name: String,
    pub primary: bool,
    pub edid: Vec<u8>,
    /// None while the output is off.
    pub shown: Option<Shown>,
}

/// What an output shows while it is on. The events of the X server about
/// the output and its CRTC tell when it no longer does.
#[derive(Clone, Copy)]
pub struct Shown {
    output: randr::Output,
    crtc: randr::Crtc,
    /// The part of the X screen.
    pub area: Area,
    /// The size of the mode, the way up that the user sees it.
    pub size: (u32, u32),
    pub refresh_hz: u32,
    /// Whether it shows its part of the X screen turned or mirrored.
    turned: bool,
}

impl Shown {
    /// Whether `event` tells that the output no longer shows this.
    ///
    /// The server tells about a CRTC only when its mode, place, rotation,
    /// transform or outputs changed, so each such event ends it. Its values
    /// cannot decide: the event has the size of the mode and not of the
    /// area, so that another scale of the screen sends the same event as
    /// before. The server tells about an output also when only the primary
    /// output changed, so that event ends it when it names another CRTC or a
    /// monitor that is gone, whose CRTC can go on without it.
    fn ended_by(&self, event: &NotifyEvent) -> bool {
        match event.sub_code {
            Notify::CRTC_CHANGE => event.u.as_cc().crtc == self.crtc,
            Notify::OUTPUT_CHANGE => {
                let change = event.u.as_oc();
                let shows =
                    change.crtc == self.crtc && change.connection == randr::Connection::CONNECTED;
                change.output == self.output && !shows
            }
            _ => false,
        }
    }
}

/// The outputs that NVIDIA's X server runs in this X11 session. There are
/// none in another session, under another driver, and when the server cannot
/// be asked; the log then says why, once for each reason.
pub fn outputs() -> Vec<Output> {
    static LOGGED: Mutex<String> = Mutex::new(String::new());
    // A connection to Xwayland can start it, so a Wayland session is not
    // asked.
    if !on_x11() {
        return Vec::new();
    }
    list_outputs().unwrap_or_else(|error| {
        let error = error.to_string();
        let mut logged = LOGGED.lock().unwrap_or_else(PoisonError::into_inner);
        if *logged != error {
            eprintln!("the X server that DISPLAY names lists no displays: {error}");
            *logged = error;
        }
        Vec::new()
    })
}

fn list_outputs() -> Result<Vec<Output>, Box<dyn Error>> {
    let (connection, screen) = x11rb::connect(None)?;
    let root = connection.setup().roots[screen].root;
    let nvidia = nvidia_outputs(&connection, root)?;
    let resources = connection
        .randr_get_screen_resources_current(root)?
        .reply()?;
    let primary = connection.randr_get_output_primary(root)?.reply()?.output;
    let edid = connection.intern_atom(false, b"EDID")?.reply()?.atom;
    let mut outputs = Vec::new();
    for output in nvidia {
        let info = connection
            .randr_get_output_info(output, resources.config_timestamp)?
            .reply()?;
        if info.connection != randr::Connection::CONNECTED {
            continue;
        }
        // The length of a property is asked for in units of 4 bytes.
        let length = EDID_BASE_BLOCK as u32 / 4;
        let edid = connection
            .randr_get_output_property(output, edid, AtomEnum::ANY, 0, length, false, false)?
            .reply()?;
        outputs.push(Output {
            name: String::from_utf8_lossy(&info.name).into_owned(),
            primary: output == primary,
            edid: edid.data,
            shown: shown(&connection, &resources, output, info.crtc)?,
        });
    }
    Ok(outputs)
}

/// The outputs that NVIDIA's driver runs when it also draws the screen. Only
/// then is their picture nowhere but in the X screen, where NVENC can read
/// it. The provider that draws the screen comes first in RandR's list, and
/// Xwayland has none. The outputs of another provider, such as an Intel
/// panel beside an NVIDIA GPU, have a scanout in DRM.
fn nvidia_outputs(
    connection: &RustConnection,
    root: u32,
) -> Result<Vec<randr::Output>, Box<dyn Error>> {
    connection.randr_query_version(1, 5)?.reply()?;
    let providers = connection.randr_get_providers(root)?.reply()?;
    let Some(&first) = providers.providers.first() else {
        return Ok(Vec::new());
    };
    let provider = connection
        .randr_get_provider_info(first, providers.timestamp)?
        .reply()?;
    if provider.name.starts_with(NVIDIA_PROVIDER) {
        Ok(provider.outputs)
    } else {
        Ok(Vec::new())
    }
}

/// What `output` shows on `crtc`; None while it is off.
fn shown(
    connection: &RustConnection,
    resources: &GetScreenResourcesCurrentReply,
    output: randr::Output,
    crtc: randr::Crtc,
) -> Result<Option<Shown>, Box<dyn Error>> {
    if crtc == x11rb::NONE {
        return Ok(None);
    }
    let info = connection
        .randr_get_crtc_info(crtc, resources.config_timestamp)?
        .reply()?;
    let Some(mode) = resources.modes.iter().find(|mode| mode.id == info.mode) else {
        return Ok(None);
    };
    Ok(Some(Shown {
        output,
        crtc,
        area: Area {
            x: info.x.into(),
            y: info.y.into(),
            width: info.width.into(),
            height: info.height.into(),
        },
        size: shown_size(mode, info.rotation),
        refresh_hz: refresh_hz(mode),
        turned: info.rotation != Rotation::ROTATE0,
    }))
}

/// Has the server tell of the first change of the screen, and of the next one
/// after each `damage_subtract`.
fn watch(connection: &RustConnection, root: u32) -> Result<damage::Damage, Box<dyn Error>> {
    connection.damage_query_version(1, 1)?.reply()?;
    let id = connection.generate_id()?;
    connection
        .damage_create(id, root, ReportLevel::NON_EMPTY)?
        .check()?;
    Ok(id)
}

/// What the output with this RandR name shows; None while it is off or has
/// no monitor, or when the screen has no such output.
fn shown_by_name(
    connection: &RustConnection,
    root: u32,
    name: &str,
) -> Result<Option<Shown>, Box<dyn Error>> {
    let resources = connection
        .randr_get_screen_resources_current(root)?
        .reply()?;
    for &output in &resources.outputs {
        let info = connection
            .randr_get_output_info(output, resources.config_timestamp)?
            .reply()?;
        if info.name == name.as_bytes() && info.connection == randr::Connection::CONNECTED {
            return shown(connection, &resources, output, info.crtc);
        }
    }
    Ok(None)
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
    shown: Shown,
    /// The whole X screen. None until it is read, and when it changed.
    desktop: Option<Area>,
    pixmap: Pixmap,
    gc: Gcontext,
    /// Triggers when the GPU has finished a copy.
    fence: sync::Fence,
    /// Tells when the screen changes. None when the server cannot.
    damage: Option<damage::Damage>,
    /// The server told of a change, which has ended no wait yet.
    changed: bool,
    /// The output shows something else, somewhere else or nothing.
    ended: bool,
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
        // The server is asked for the changes before the output is read, so
        // that it tells every change that comes after the read.
        connection.randr_select_input(
            root,
            NotifyMask::CRTC_CHANGE | NotifyMask::OUTPUT_CHANGE | NotifyMask::SCREEN_CHANGE,
        )?;
        connection.xfixes_select_cursor_input(root, CursorNotifyMask::DISPLAY_CURSOR)?;
        let damage = watch(&connection, root)
            .inspect_err(|error| eprintln!("the X server does not tell of changes: {error}"))
            .ok();
        let Some(shown) = shown_by_name(&connection, root, name)? else {
            return Ok(None);
        };
        let Area { width, height, .. } = shown.area;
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
            shown,
            desktop: None,
            pixmap,
            gc,
            fence,
            damage,
            changed: false,
            ended: false,
            cursor: None,
            pointer: (0, 0),
        }))
    }

    pub fn shown(&self) -> &Shown {
        &self.shown
    }

    /// The pixmap that `copy` fills, which has the size of the output's area.
    pub fn pixmap(&self) -> Pixmap {
        self.pixmap
    }

    /// Waits until the screen changes after `start`, until `deadline` at the
    /// latest, and tells whether it changed.
    ///
    /// When `start` has passed, every change since the last wait counts.
    pub fn change_between(
        &mut self,
        start: Instant,
        deadline: Instant,
    ) -> Result<bool, Box<dyn Error>> {
        let rest = start.saturating_duration_since(Instant::now());
        if !rest.is_zero() {
            thread::sleep(rest);
            // The changes until now do not count.
            self.change_by(start)?;
        }
        self.change_by(deadline)
    }

    /// Waits until the screen changes, until `deadline` at the latest, and
    /// tells whether it changed since the last wait that a change ended.
    fn change_by(&mut self, deadline: Instant) -> Result<bool, Box<dyn Error>> {
        let mut socket = libc::pollfd {
            fd: self.connection.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            self.take_events()?;
            let left = deadline.saturating_duration_since(Instant::now());
            if self.changed || self.ended || left.is_zero() {
                break;
            }
            let timeout = libc::timespec {
                tv_sec: left.as_secs() as _,
                tv_nsec: left.subsec_nanos() as _,
            };
            // SAFETY: `socket` is one valid `pollfd`, and `timeout` is a valid
            // `timespec`.
            let ready = unsafe { libc::ppoll(&mut socket, 1, &timeout, ptr::null()) };
            if ready < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error.into());
                }
            }
        }
        let changed = mem::take(&mut self.changed);
        if let Some(damage) = self.damage.filter(|_| changed) {
            let connection = &self.connection;
            // The server tells of the next change only after this request,
            // which stays in the connection's buffer until it is flushed.
            connection.damage_subtract(damage, x11rb::NONE, x11rb::NONE)?;
            connection.flush()?;
        }
        Ok(changed)
    }

    /// Copies what the output shows into the pixmap, and returns when the GPU
    /// has finished. False when the output no longer shows it: the pixmap
    /// then holds no picture of it, and this capture never has one again.
    pub fn copy(&mut self) -> Result<bool, Box<dyn Error>> {
        let connection = &self.connection;
        let Area {
            x,
            y,
            width,
            height,
        } = self.shown.area;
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
        if self.ended {
            return Ok(false);
        }
        let connection = &self.connection;
        if self.desktop.is_none() {
            let screen = connection.get_geometry(self.root)?.reply()?;
            self.desktop = Some(Area {
                x: 0,
                y: 0,
                width: screen.width.into(),
                height: screen.height.into(),
            });
        }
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

    /// The positions of the KVM's mouse that reach the output, as of the last
    /// copy.
    pub fn reach(&self) -> Option<Reach> {
        Reach::new(self.shown.area, self.desktop?)
    }

    /// The cursor as of the last copy; None before the first.
    pub fn cursor(&self) -> Option<Cursor<'_>> {
        let image = self.cursor.as_ref()?;
        Some(Cursor {
            x: self.pointer.0 - image.hotspot.0 - self.shown.area.x,
            y: self.pointer.1 - image.hotspot.1 - self.shown.area.y,
            width: image.width,
            height: image.height,
            pixels: &image.pixels,
        })
    }

    /// Takes the events that arrived. An error of a request without an answer,
    /// such as the copy, is one of them.
    fn take_events(&mut self) -> Result<(), Box<dyn Error>> {
        while let Some(event) = self.connection.poll_for_event()? {
            match event {
                Event::Error(error) => return Err(format!("the X server: {error:?}").into()),
                Event::RandrNotify(event) => self.ended |= self.shown.ended_by(&event),
                Event::RandrScreenChangeNotify(_) => self.desktop = None,
                Event::XfixesCursorNotify(_) => self.cursor = None,
                Event::DamageNotify(_) => self.changed = true,
                _ => {}
            }
        }
        Ok(())
    }
}

/// The place of one display in the X screen. The caller hands it the RandR
/// events of the connection, from which it knows when to ask again.
pub struct Place {
    root: u32,
    /// The RandR name of its output.
    output: String,
    /// Whether the scanout is captured, and not a copy of the X screen.
    scanout: bool,
    /// What it shows; None while that is nothing.
    shown: Option<Shown>,
    /// Whether it may show something else since that was read.
    changed: bool,
}

impl Place {
    /// None when the X screen has no such output.
    pub fn follow(
        connection: &RustConnection,
        root: u32,
        target: &CaptureTarget,
    ) -> Result<Option<Self>, Box<dyn Error>> {
        connection.randr_query_version(1, 5)?.reply()?;
        let changes =
            NotifyMask::CRTC_CHANGE | NotifyMask::OUTPUT_CHANGE | NotifyMask::SCREEN_CHANGE;
        connection.randr_select_input(root, changes)?;
        let output = match target {
            CaptureTarget::X11 { output } => Some(output.clone()),
            CaptureTarget::Drm { connector, .. } => output_of(connection, root, *connector)?,
        };
        let Some(output) = output else {
            return Ok(None);
        };
        Ok(Some(Self {
            shown: shown_by_name(connection, root, &output)?,
            changed: false,
            root,
            output,
            scanout: matches!(target, CaptureTarget::Drm { .. }),
        }))
    }

    pub fn take(&mut self, event: &NotifyEvent) {
        self.changed |= self.shown.is_none_or(|shown| shown.ended_by(event));
    }

    /// The part of the X screen that the display shows, as of the events that
    /// were taken. None while it is off, and while its scanout is turned: the
    /// viewer sees that on its side.
    pub fn area(&mut self, connection: &RustConnection) -> Result<Option<Area>, Box<dyn Error>> {
        if std::mem::take(&mut self.changed) {
            self.shown = shown_by_name(connection, self.root, &self.output)?;
        }
        let shown = self.shown.filter(|shown| !(self.scanout && shown.turned));
        Ok(shown.map(|shown| shown.area))
    }
}

/// Which positions of the KVM's mouse reach a scanout of the X server.
pub struct ScanoutReach {
    connection: RustConnection,
    root: u32,
    place: Place,
    /// None while the display is off or turned.
    reach: Option<Reach>,
}

impl ScanoutReach {
    /// None when the X screen has no such output.
    pub fn follow(target: &CaptureTarget) -> Result<Option<Self>, Box<dyn Error>> {
        let (connection, screen) = x11rb::connect(None)?;
        let root = connection.setup().roots[screen].root;
        let Some(place) = Place::follow(&connection, root, target)? else {
            return Ok(None);
        };
        let mut scanout = Self {
            connection,
            root,
            place,
            reach: None,
        };
        scanout.read()?;
        Ok(Some(scanout))
    }

    /// The positions, as of the events that arrived.
    pub fn reach(&mut self) -> Option<Reach> {
        if let Err(error) = self.take_events() {
            if self.reach.take().is_some() {
                eprintln!("the X server no longer tells of its displays: {error}");
            }
        }
        self.reach
    }

    fn take_events(&mut self) -> Result<(), Box<dyn Error>> {
        let mut changed = false;
        while let Some(event) = self.connection.poll_for_event()? {
            match event {
                Event::RandrNotify(event) => self.place.take(&event),
                Event::RandrScreenChangeNotify(_) => {}
                _ => continue,
            }
            changed = true;
        }
        if changed {
            self.read()?;
        }
        Ok(())
    }

    fn read(&mut self) -> Result<(), Box<dyn Error>> {
        let area = self.place.area(&self.connection)?;
        let screen = self.connection.get_geometry(self.root)?.reply()?;
        let desktop = Area {
            x: 0,
            y: 0,
            width: screen.width.into(),
            height: screen.height.into(),
        };
        self.reach = area.and_then(|area| Reach::new(area, desktop));
        Ok(())
    }
}

/// The RandR name of the output on this DRM connector. None when the outputs
/// do not name their connectors, and when two GPUs have the same number.
fn output_of(
    connection: &RustConnection,
    root: u32,
    connector: u32,
) -> Result<Option<String>, Box<dyn Error>> {
    let property = connection.intern_atom(false, b"CONNECTOR_ID")?.reply()?;
    let resources = connection
        .randr_get_screen_resources_current(root)?
        .reply()?;
    let mut found = None;
    for &output in &resources.outputs {
        let id = connection
            .randr_get_output_property(output, property.atom, AtomEnum::ANY, 0, 1, false, false)?
            .reply()?;
        if id.data == connector.to_ne_bytes() && found.replace(output).is_some() {
            return Ok(None);
        }
    }
    let Some(output) = found else {
        return Ok(None);
    };
    let info = connection
        .randr_get_output_info(output, resources.config_timestamp)?
        .reply()?;
    Ok(Some(String::from_utf8_lossy(&info.name).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use x11rb::protocol::randr::{CrtcChange, OutputChange, NOTIFY_EVENT};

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

    /// Output 70 on CRTC 60, which shows a screen of 6144x3456 at 3840x2160.
    fn shown() -> Shown {
        Shown {
            output: 70,
            crtc: 60,
            area: Area {
                x: 0,
                y: 0,
                width: 6144,
                height: 3456,
            },
            size: (3840, 2160),
            refresh_hz: 60,
            turned: false,
        }
    }

    fn crtc_change(crtc: randr::Crtc) -> NotifyEvent {
        // The size in the event is the mode's, whatever the area: an event
        // for another scale of the screen is the same as the one before.
        let change = CrtcChange {
            crtc,
            rotation: Rotation::ROTATE0,
            width: 3840,
            height: 2160,
            ..CrtcChange::default()
        };
        NotifyEvent {
            response_type: NOTIFY_EVENT,
            sub_code: Notify::CRTC_CHANGE,
            sequence: 0,
            u: change.into(),
        }
    }

    fn output_change(output: randr::Output, crtc: randr::Crtc) -> NotifyEvent {
        let change = OutputChange {
            output,
            crtc,
            connection: randr::Connection::CONNECTED,
            ..OutputChange::default()
        };
        NotifyEvent {
            response_type: NOTIFY_EVENT,
            sub_code: Notify::OUTPUT_CHANGE,
            sequence: 0,
            u: change.into(),
        }
    }

    #[test]
    fn a_change_of_its_crtc_ends_what_an_output_shows() {
        assert!(shown().ended_by(&crtc_change(60)));
        // Another display moved.
        assert!(!shown().ended_by(&crtc_change(61)));
    }

    #[test]
    fn an_output_that_leaves_its_crtc_no_longer_shows_its_picture() {
        // Switched off, and moved to another CRTC.
        assert!(shown().ended_by(&output_change(70, x11rb::NONE)));
        assert!(shown().ended_by(&output_change(70, 61)));
        // Another output took the CRTC it left.
        assert!(!shown().ended_by(&output_change(71, 61)));
        // Unplugged, while the CRTC goes on.
        let mut unplugged = output_change(70, 60);
        let mut change = unplugged.u.as_oc();
        change.connection = randr::Connection::DISCONNECTED;
        unplugged.u = change.into();
        assert!(shown().ended_by(&unplugged));
    }

    #[test]
    fn a_new_primary_output_ends_nothing() {
        // The server tells about the old and the new primary output, each
        // with the CRTC it keeps.
        assert!(!shown().ended_by(&output_change(70, 60)));
        assert!(!shown().ended_by(&output_change(71, 61)));
    }
}
