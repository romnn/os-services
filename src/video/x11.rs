//! The X server: its outputs, and copies of what one of them shows.
//!
//! Under X11, each picture is such a copy, whatever the graphics card. The X
//! server alone knows which part of its screen an output shows, and it does one
//! request after the other. So a copy is of the output's part of the screen, or
//! the server has told before that the output shows something else. A scanout
//! read from the kernel has the picture and its place at two moments, and holds
//! all outputs or a turned one.
//!
//! A copy goes into a pixmap, from which a GPU encodes it (`x11/pixmap.rs`), or
//! into memory (`x11/memory.rs`). The cursor is not in it, and comes beside it.
//! None of this needs a privilege, unlike a grab of the scanout.

#[cfg(test)]
mod arrangements;
mod memory;
mod pixmap;

pub use memory::Memory;
pub use pixmap::{Buffer, Pixmap};

use super::display::{Area, EDID_BASE_BLOCK};
use super::message::Reach;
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
            self, ConnectionExt as _, GetScreenResourcesCurrentReply, ModeFlag, ModeInfo, Notify,
            NotifyEvent, NotifyMask, Rotation,
        },
        xfixes::{ConnectionExt as _, CursorNotifyMask},
        xinput::{self, ConnectionExt as _, Device, XIEventMask},
        xproto::{
            Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask,
            Screen as RootScreen,
        },
        Event,
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

/// How the name of a RandR provider starts when it is NVIDIA's proprietary
/// driver.
const NVIDIA_PROVIDER: &[u8] = b"NVIDIA";
/// The property of the root window that says whether the X server has the screen,
/// and not the server of another user on another virtual terminal. One without a
/// terminal of its own, such as Xvfb, has no such property.
const HAS_TERMINAL: &[u8] = b"XFree86_has_VT";
/// The largest cursor that the encoders draw.
const MOST_CURSOR_SIDE: u32 = 1024;

/// An output of the X screen with a monitor.
pub struct Output {
    /// The name RandR gives it, such as "DP-2".
    pub name: String,
    /// Its DRM connector. None when the driver does not name it, and for an
    /// output that NVIDIA's driver runs without DRM.
    pub connector: Option<u32>,
    pub primary: bool,
    pub edid: Vec<u8>,
    /// None while the output is off, and while the X server does not have the
    /// screen.
    pub shown: Option<Shown>,
}

/// What an output shows while it is on. The events of the X server about
/// the output and its CRTC tell when it no longer does.
#[cfg_attr(test, derive(Default))]
#[derive(Clone, Copy, PartialEq)]
pub struct Shown {
    output: randr::Output,
    crtc: randr::Crtc,
    /// The part of the X screen.
    pub area: Area,
    /// The size of the mode, the way up that the user sees it.
    pub size: (u32, u32),
    pub refresh_hz: u32,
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

/// The outputs of an X screen.
pub struct Outputs {
    pub outputs: Vec<Output>,
    /// Whether NVIDIA's proprietary driver draws the screen. NVENC then
    /// encodes it, and VAAPI does under every other driver.
    pub nvidia: bool,
}

/// The outputs of the X screen in this X11 session. None in another session. An
/// error when the server cannot be asked, which the log has once for each
/// reason.
pub fn outputs() -> Result<Option<Outputs>, String> {
    static LOGGED: Mutex<String> = Mutex::new(String::new());
    // A connection to Xwayland can start it, so a Wayland session is not
    // asked.
    if !on_x11() {
        return Ok(None);
    }
    list_outputs(None).map(Some).map_err(|error| {
        let error = format!("the X server lists no displays: {error}");
        let mut logged = LOGGED.lock().unwrap_or_else(PoisonError::into_inner);
        if *logged != error {
            eprintln!("{error}");
            logged.clone_from(&error);
        }
        error
    })
}

/// Whether this is an X11 session whose server does not have the screen. It still
/// takes input then, for a desktop that nobody sees.
pub fn is_hidden() -> bool {
    let is_hidden = || -> Result<bool, Box<dyn Error>> {
        let (connection, screen) = x11rb::connect(None)?;
        let root = connection.setup().roots[screen].root;
        let terminal = connection.intern_atom(false, HAS_TERMINAL)?.reply()?.atom;
        Ok(!has_screen(&connection, root, terminal)?)
    };
    on_x11() && is_hidden().unwrap_or(false)
}

/// The outputs of the X server that `display` names, or else of the session's.
fn list_outputs(display: Option<&str>) -> Result<Outputs, Box<dyn Error>> {
    let (connection, screen) = x11rb::connect(display)?;
    let root = connection.setup().roots[screen].root;
    let nvidia = nvidia_outputs(&connection, root)?;
    let resources = connection
        .randr_get_screen_resources_current(root)?
        .reply()?;
    let primary = connection.randr_get_output_primary(root)?.reply()?.output;
    let edid = connection.intern_atom(false, b"EDID")?.reply()?.atom;
    let connector = connection.intern_atom(false, b"CONNECTOR_ID")?.reply()?;
    let terminal = connection.intern_atom(false, HAS_TERMINAL)?.reply()?.atom;
    let has_screen = has_screen(&connection, root, terminal)?;
    let mut outputs = Vec::new();
    for &output in &resources.outputs {
        let info = connection
            .randr_get_output_info(output, resources.config_timestamp)?
            .reply()?;
        if info.connection != randr::Connection::CONNECTED {
            continue;
        }
        // The length of a property is asked for in units of 4 bytes.
        let property = |atom, length| {
            connection.randr_get_output_property(
                output,
                atom,
                AtomEnum::ANY,
                0,
                length,
                false,
                false,
            )
        };
        let edid = property(edid, EDID_BASE_BLOCK as u32 / 4)?.reply()?;
        let connector = property(connector.atom, 1)?.reply()?.data;
        let connector = connector.try_into().ok().map(u32::from_ne_bytes);
        let by_nvidia = nvidia.as_ref().is_some_and(|own| own.contains(&output));
        outputs.push(Output {
            name: String::from_utf8_lossy(&info.name).into_owned(),
            connector: connector.filter(|_| !by_nvidia),
            primary: output == primary,
            edid: edid.data,
            shown: shown(&connection, &resources, output, info.crtc)?.filter(|_| has_screen),
        });
    }
    let nvidia = nvidia.is_some();
    Ok(Outputs { outputs, nvidia })
}

/// Whether the server knows which graphics card has which output, as RandR does
/// from 1.4 on. This also starts RandR on the connection.
fn knows_providers(connection: &RustConnection) -> Result<bool, Box<dyn Error>> {
    let version = connection.randr_query_version(1, 5)?.reply()?;
    Ok((version.major_version, version.minor_version) >= (1, 4))
}

/// The outputs that NVIDIA's driver runs when it also draws the screen, and None
/// when another driver draws that. The provider that draws the screen comes
/// first in RandR's list. An output of another provider, such as an Intel panel
/// beside an NVIDIA GPU, still shows a part of that same screen.
fn nvidia_outputs(
    connection: &RustConnection,
    root: u32,
) -> Result<Option<Vec<randr::Output>>, Box<dyn Error>> {
    if !knows_providers(connection)? {
        return Ok(None);
    }
    let providers = connection.randr_get_providers(root)?.reply()?;
    let Some(&first) = providers.providers.first() else {
        return Ok(None);
    };
    let provider = connection
        .randr_get_provider_info(first, providers.timestamp)?
        .reply()?;
    let nvidia = provider.name.starts_with(NVIDIA_PROVIDER);
    Ok(nvidia.then_some(provider.outputs))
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
    }))
}

/// Starts watching before looking up an output, so that a change during the
/// lookup counts too.
pub(crate) fn watch_outputs(connection: &RustConnection, root: u32) -> Result<(), Box<dyn Error>> {
    let mut changes =
        NotifyMask::CRTC_CHANGE | NotifyMask::OUTPUT_CHANGE | NotifyMask::SCREEN_CHANGE;
    if knows_providers(connection)? {
        changes |= NotifyMask::PROVIDER_CHANGE | NotifyMask::RESOURCE_CHANGE;
    }
    connection.randr_select_input(root, changes)?.check()?;
    Ok(())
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

/// Has the server tell of each move of the pointer, or stops those events.
fn watch_pointer(
    connection: &RustConnection,
    root: u32,
    watch: bool,
) -> Result<(), Box<dyn Error>> {
    let mask = if watch {
        vec![XIEventMask::RAW_MOTION]
    } else {
        Vec::new()
    };
    let moves = xinput::EventMask {
        deviceid: Device::ALL_MASTER.into(),
        mask,
    };
    connection
        .xinput_xi_select_events(root, &[moves])?
        .check()?;
    Ok(())
}

/// Whether the X server has the screen. Without it, it draws nothing.
fn has_screen(
    connection: &RustConnection,
    root: u32,
    terminal: Atom,
) -> Result<bool, Box<dyn Error>> {
    let property = connection.get_property(false, root, terminal, AtomEnum::ANY, 0, 1)?;
    let property = property.reply()?;
    let value = property.value32().and_then(|mut values| values.next());
    Ok(value != Some(0))
}

/// What the output with this RandR name shows; None while it is off or has
/// no monitor, or when the screen has no such output.
pub(crate) fn shown_by_name(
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
    let mut clock = u64::from(mode.dot_clock);
    let mut pixels = u64::from(mode.htotal) * u64::from(mode.vtotal);
    // A refresh shows every other line, or each line twice.
    if mode.mode_flags.contains(ModeFlag::INTERLACE) {
        clock *= 2;
    }
    if mode.mode_flags.contains(ModeFlag::DOUBLE_SCAN) {
        pixels *= 2;
    }
    if pixels == 0 {
        return 0;
    }
    ((clock + pixels / 2) / pixels) as u32
}

/// The cursor's image as the server last gave it: premultiplied ARGB.
struct CursorImage {
    hotspot: (i32, i32),
    width: u32,
    height: u32,
    pixels: Vec<u32>,
}

/// The cursor on a picture, in the pixels of that.
pub struct Cursor<'a> {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub pixels: &'a [u32],
}

/// What one output shows, for as long as that stays the same: the part of the X
/// screen, its changes, and the cursor. A `Pixmap` or a `Memory` gets the copies.
pub struct Screen {
    connection: RustConnection,
    root: RootScreen,
    /// Its place in RENDER's list of the screens.
    number: usize,
    /// The RandR name of the output.
    name: String,
    shown: Shown,
    /// The mouse range of the output. None until the screen is read, and
    /// whenever the arrangement needs another look.
    reach: Option<Reach>,
    /// The name of `HAS_TERMINAL`.
    terminal: Atom,
    /// Tells when the screen changes. None when the server cannot.
    damage: Option<damage::Damage>,
    /// The server told of a change, which has ended no wait yet.
    changed: bool,
    /// The output shows something else, somewhere else or nothing, or the X
    /// server gave the screen away.
    ended: bool,
    /// Whether this capture draws the pointer into its pictures.
    draws_pointer: bool,
    /// Whether a pointer move counts as a screen change while `draws_pointer`.
    follows_pointer: bool,
    /// The pointer setting changed since the last copy, so even a still desktop
    /// needs a fresh picture.
    redraw: bool,
    /// None until it is read, and when the server shows another one.
    cursor: Option<CursorImage>,
    /// Where the pointer was at the last copy, on the X screen.
    pointer: (i32, i32),
}

impl Screen {
    /// Opens copies of the output with this RandR name, on the X server that
    /// `display` names, or else on the one of the session. None while no such
    /// output shows a picture.
    pub fn open(display: Option<&str>, name: &str) -> Result<Option<Self>, Box<dyn Error>> {
        let (connection, number) = x11rb::connect(display)?;
        let screen = connection.setup().roots[number].clone();
        let root = screen.root;
        watch_outputs(&connection, root)?;
        connection.xfixes_query_version(5, 0)?.reply()?;
        connection.xfixes_select_cursor_input(root, CursorNotifyMask::DISPLAY_CURSOR)?;
        let properties = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        connection.change_window_attributes(root, &properties)?;
        let terminal = connection.intern_atom(false, HAS_TERMINAL)?.reply()?.atom;
        let has_screen = has_screen(&connection, root, terminal)?;
        let damage = watch(&connection, root)
            .inspect_err(|error| eprintln!("the X server does not tell of changes: {error}"))
            .ok();
        let shown = shown_by_name(&connection, root, name)?;
        let Some(shown) = shown.filter(|_| has_screen) else {
            return Ok(None);
        };
        Ok(Some(Self {
            connection,
            root: screen,
            number,
            name: name.into(),
            shown,
            reach: None,
            terminal,
            damage,
            changed: false,
            ended: false,
            draws_pointer: true,
            follows_pointer: false,
            redraw: false,
            cursor: None,
            pointer: (0, 0),
        }))
    }

    /// From now on, a move of the pointer counts as a change of the screen too,
    /// while the capture draws the pointer.
    pub fn follow_pointer(&mut self) {
        let ready = self
            .connection
            .xinput_xi_query_version(2, 2)
            .map_err(Box::<dyn Error>::from)
            .and_then(|cookie| Ok(cookie.reply()?));
        if let Err(error) = ready {
            eprintln!("the X server does not tell of the pointer's moves: {error}");
            return;
        }
        self.follows_pointer = true;
        if self.draws_pointer {
            if let Err(error) = watch_pointer(&self.connection, self.root.root, true) {
                eprintln!("the X server does not tell of the pointer's moves: {error}");
            }
        }
    }

    pub fn draws_pointer(&self) -> bool {
        self.draws_pointer
    }

    /// Includes or omits the pointer in later copies, and marks a redraw so a
    /// still desktop sends a picture with the new setting right away.
    pub fn set_draws_pointer(&mut self, drawn: bool) {
        if drawn == self.draws_pointer {
            return;
        }
        self.draws_pointer = drawn;
        self.redraw = true;
        self.cursor = None;
        let mask = if drawn {
            CursorNotifyMask::DISPLAY_CURSOR
        } else {
            CursorNotifyMask::default()
        };
        let selected = self
            .connection
            .xfixes_select_cursor_input(self.root.root, mask)
            .and_then(|_| self.connection.flush());
        if let Err(error) = selected {
            eprintln!("could not change XFixes cursor events: {error}");
        }
        if self.follows_pointer {
            if let Err(error) = watch_pointer(&self.connection, self.root.root, drawn) {
                eprintln!("the X server does not tell of the pointer's moves: {error}");
            }
        }
    }

    pub fn clear_redraw(&mut self) {
        self.redraw = false;
    }

    pub fn shown(&self) -> &Shown {
        &self.shown
    }

    /// Whether the server tells us when the desktop is drawn on.
    pub fn watches_changes(&self) -> bool {
        self.damage.is_some()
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
            if self.changed || self.redraw || self.ended || left.is_zero() {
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
        Ok(changed || self.redraw || self.ended)
    }

    /// Waits for the copy that was requested last, and notes the pointer and the
    /// cursor when `need_cursor` is true. With `sync` true, performs a round trip
    /// so every change of the output and every error up to the copy arrive first.
    /// False when the output no longer shows its area: the copy is then no
    /// picture of it, and this capture never has one again.
    fn finish_copy(&mut self, sync: bool, need_cursor: bool) -> Result<bool, Box<dyn Error>> {
        if need_cursor {
            // Every change of the output and every error up to the copy arrive
            // before the answer.
            let pointer = self.connection.query_pointer(self.root.root)?.reply()?;
            self.pointer = (pointer.root_x.into(), pointer.root_y.into());
        } else if sync {
            self.connection.sync()?;
        }
        self.take_events()?;
        if self.reach.is_none() && !self.ended {
            self.look_again()?;
        }
        if self.ended {
            return Ok(false);
        }
        if need_cursor && (self.cursor.is_none() || !self.draws_pointer) {
            let connection = &self.connection;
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

    /// Reads the X screen again, and ends when the output is no longer as it was.
    /// An output that goes away with its graphics card can do so without an event of
    /// its own, and another one can then show the same part of the screen.
    fn look_again(&mut self) -> Result<(), Box<dyn Error>> {
        let (connection, root) = (&self.connection, self.root.root);
        let screen = connection.get_geometry(root)?.reply()?;
        let desktop = Area {
            x: 0,
            y: 0,
            width: screen.width.into(),
            height: screen.height.into(),
        };
        self.reach = Reach::new(self.shown.area, desktop);
        // The server refuses to describe an output that goes away meanwhile.
        let shown = shown_by_name(connection, root, &self.name).unwrap_or(None);
        self.ended = shown != Some(self.shown);
        self.take_events()?;
        // A second change during the lookup leaves the mouse range unknown.
        self.ended |= self.reach.is_none();
        Ok(())
    }

    /// The positions of the KVM's mouse that reach the output, as of the last
    /// copy.
    pub fn reach(&self) -> Option<Reach> {
        self.reach
    }

    /// The cursor on a picture of `size` that shows the last copy; None when it is
    /// on another display. A picture of another size than the copy has the image as
    /// it is, at the place that its tip points at, as the display has it.
    pub fn cursor(&self, size: (u32, u32)) -> Option<Cursor<'_>> {
        let image = self.cursor.as_ref()?;
        if image.width.max(image.height) > MOST_CURSOR_SIDE {
            return None;
        }
        let (area, (width, height)) = (self.shown.area, size);
        let along = |tip: i32, start: i32, hotspot: i32, area: u32, picture: u32| {
            let tip = i64::from(tip - start) * i64::from(picture);
            tip.div_euclid(area.into()) as i32 - hotspot
        };
        let ((tip_x, tip_y), (hot_x, hot_y)) = (self.pointer, image.hotspot);
        let x = along(tip_x, area.x, hot_x, area.width, width);
        let y = along(tip_y, area.y, hot_y, area.height, height);
        let is_seen = |start: i32, length: u32, picture: u32| {
            start < picture as i32 && start + length as i32 > 0
        };
        let seen = is_seen(x, image.width, width) && is_seen(y, image.height, height);
        seen.then_some(Cursor {
            x,
            y,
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
                Event::RandrNotify(event) => {
                    self.ended |= self.shown.ended_by(&event);
                    if [Notify::PROVIDER_CHANGE, Notify::RESOURCE_CHANGE].contains(&event.sub_code)
                    {
                        self.reach = None;
                        self.changed = true;
                    }
                }
                Event::PropertyNotify(event) => self.ended |= event.atom == self.terminal,
                Event::RandrScreenChangeNotify(_) => {
                    self.reach = None;
                    self.changed = true;
                }
                Event::XfixesCursorNotify(_) => {
                    self.cursor = None;
                    self.changed |= self.draws_pointer;
                }
                Event::XinputRawMotion(_) => self.changed |= self.draws_pointer,
                Event::DamageNotify(_) => self.changed = true,
                _ => {}
            }
        }
        Ok(())
    }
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
        let television = ModeInfo {
            dot_clock: 74_250_000,
            htotal: 2200,
            vtotal: 1125,
            mode_flags: ModeFlag::INTERLACE,
            ..mode()
        };
        assert_eq!(refresh_hz(&television), 60);
        let doubled = ModeInfo {
            dot_clock: 25_175_000,
            htotal: 800,
            vtotal: 262,
            mode_flags: ModeFlag::DOUBLE_SCAN,
            ..mode()
        };
        assert_eq!(refresh_hz(&doubled), 60);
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
