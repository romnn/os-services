//! The Linux reader, for X11 sessions. The window list comes from the
//! window manager, through the properties that it keeps on the X root
//! window. The controls come from AT-SPI, which each application serves on
//! the accessibility bus of the desktop session. Each property of a control
//! costs one call to its application.
//!
//! On Wayland, AT-SPI gives no positions on the screen, so the service is
//! not offered there.

use super::tree::{Bounds, Next, Node, Tree, Unread, Window};
use crate::protocol::{ElementState, ACCESSIBILITY_MAX_TEXT};
use crate::video::display::Display;
use serde::{de::DeserializeOwned, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    error::Error,
    sync::Mutex,
    time::Duration,
};
use x11rb::{
    connection::Connection as _,
    protocol::{
        randr::ConnectionExt as _,
        xproto::{Atom, AtomEnum, ConnectionExt as _, MapState, Window as XWindow},
    },
    rust_connection::RustConnection,
};
use zbus::{fdo, DynamicType, OwnedObjectPath, OwnedVariant, Type, Variant};

/// How long one application has for one answer. The read ends at the
/// first answer that is late.
const ANSWER_TIMEOUT: Duration = Duration::from_millis(400);
/// How long the session bus has to answer `announce_client`. The call can
/// start the AT-SPI bus.
const START_TIMEOUT: Duration = Duration::from_secs(5);
/// A read ends after this time with the controls it has. Each property of
/// a control is a call to its application.
pub const READ_BUDGET: Duration = Duration::from_secs(1);
/// Levels below the window. Deeper controls belong to a tree that loops.
const MAX_DEPTH: usize = 64;
/// A control with more children, such as a long table, gives them one at a
/// time as the walk reaches them: one list of all of them can take the
/// application longer than its timeout.
const MANY_CHILDREN: i32 = 1000;
/// The characters of a text that a read asks for. The tree keeps fewer
/// bytes.
const TEXT_READ: i32 = ACCESSIBILITY_MAX_TEXT as i32;
/// `_NET_WM_DESKTOP` of a window on all desktops.
const ALL_DESKTOPS: u32 = u32::MAX;

const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const TEXT: &str = "org.a11y.atspi.Text";
const VALUE: &str = "org.a11y.atspi.Value";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// `ATSPI_COORD_TYPE_SCREEN`: pixels of the X screen.
const SCREEN: u32 = 0;

/// Bits of the AT-SPI state set.
const ACTIVE: u32 = 1;
const CHECKED: u32 = 4;
const EDITABLE: u32 = 7;
const ENABLED: u32 = 8;
const FOCUSED: u32 = 12;
const SELECTED: u32 = 23;
const SHOWING: u32 = 25;

/// Roles by their number in AT-SPI. The names that applications give the
/// roles differ between versions: "push button" is "button" in newer ones.
const PASSWORD_TEXT: u32 = 40;
const SCROLL_PANE: u32 = 49;
const VIEWPORT: u32 = 68;
/// The roles the user operates: check box, check menu item, combo box,
/// list item, menu, menu item, page tab, password text, push button, radio
/// button, radio menu item, slider, spin button, table cell, toggle button,
/// entry, link, tree item and push button menu.
const OPERABLE: [u32; 19] = [
    7, 8, 11, 32, 33, 35, 37, 40, 43, 44, 45, 51, 52, 56, 62, 79, 88, 91, 129,
];
/// Roles whose text is their content: text and static. Without a name, the
/// text is the name.
const TEXT_ROLES: [u32; 2] = [61, 116];
/// Roles that show a number: progress bar, scroll bar, slider and level bar.
const VALUE_ROLES: [u32; 4] = [42, 48, 51, 103];

/// Whether the desktop session is an X11 session. A Wayland session with
/// Xwayland also has a `DISPLAY`.
pub fn on_x11() -> bool {
    std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty()) && !on_wayland()
}

/// Whether the desktop session is a Wayland session.
pub fn on_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty())
        || std::env::var("XDG_SESSION_TYPE").is_ok_and(|kind| kind == "wayland")
}

/// Tells the applications that an accessibility client is present. Qt
/// starts its AT-SPI support only then. The call runs on its own thread,
/// so a slow session bus does not hold up the session.
pub fn announce_client() {
    let enable = || -> zbus::Result<()> {
        let session = connect(zbus::connection::Builder::session(), START_TIMEOUT)?;
        let status = ("org.a11y.Bus", "/org/a11y/bus");
        let value = ("org.a11y.Status", "IsEnabled", Variant::Bool(true));
        call::<_, ()>(&session, status, PROPERTIES, "Set", &value)
    };
    let announce = move || {
        if let Err(error) = enable() {
            eprintln!("ipkvm-os-services: accessibility: no AT-SPI bus: {error}");
        }
    };
    let thread = std::thread::Builder::new().name("accessibility-announce".into());
    if let Err(error) = thread.spawn(announce) {
        eprintln!("ipkvm-os-services: accessibility: no thread: {error}");
    }
}

/// Reads the windows on screen and the controls of the active window.
pub fn read(tree: &mut Tree) -> Result<(), Unread> {
    let screen = Screen::connect().map_err(Unread::Failed)?;
    let active = screen.active_window();
    let mut focused = None;
    for window in screen.windows() {
        if Some(window.id) == active {
            focused = Some(window.pid);
        }
        tree.window(Window {
            focused: Some(window.id) == active,
            bounds: window.bounds,
            application: window.application,
            title: window.title,
        });
    }
    let Some(Some(pid)) = focused else {
        return Ok(());
    };
    // The window list still helps without the controls.
    let finished = controls(tree, pid).unwrap_or_else(|error| {
        eprintln!("ipkvm-os-services: accessibility: no controls: {error}");
        false
    });
    if !finished {
        tree.cut_short();
    }
    Ok(())
}

/// Adds the controls of the active window of the process `pid`. False when
/// the read ended before the walk did.
fn controls(tree: &mut Tree, pid: u32) -> Result<bool, String> {
    let bus = Bus::connect().map_err(|error| format!("no AT-SPI bus: {error}"))?;
    let frame = match bus.frame_of(pid) {
        Ok(Some(frame)) => frame,
        // An application without AT-SPI, or without a window in it.
        Ok(None) => return Ok(true),
        Err(_) => return Ok(false),
    };
    let mut walk = Walk {
        tree,
        bus: &bus,
        roles: HashMap::new(),
    };
    Ok(walk.children(&frame, 1))
}

/// Chromium and Electron build their tree only for a client that reads the
/// attributes of an object, as a screen reader does. Then they build it at
/// once. One request per process.
fn show_web_content(bus: &Bus, application: &Object, pid: u32) -> Result<(), Fault> {
    static ASKED: Mutex<BTreeSet<u32>> = Mutex::new(BTreeSet::new());
    let mut asked = ASKED
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !asked.contains(&pid) {
        let attributes = bus.call(application, ACCESSIBLE, "GetAttributes", &());
        optional::<HashMap<String, String>>(attributes)?;
        asked.insert(pid);
    }
    Ok(())
}

/// An AT-SPI object: the bus name of its application and its path.
type Object = (String, OwnedObjectPath);

/// Why an application gave no answer.
#[derive(Debug)]
enum Fault {
    /// The application did not answer in time, or is gone.
    Silent,
    /// The control does not have what was asked, or it went away.
    Missing,
}

impl From<zbus::Error> for Fault {
    fn from(error: zbus::Error) -> Self {
        match error {
            zbus::Error::InputOutput(_) => Self::Silent,
            zbus::Error::FDO(error)
                if matches!(
                    *error,
                    fdo::Error::ServiceUnknown(_)
                        | fdo::Error::NoReply(_)
                        | fdo::Error::Disconnected(_)
                ) =>
            {
                Self::Silent
            }
            _ => Self::Missing,
        }
    }
}

/// None for what the control does not have.
fn optional<T>(result: Result<T, Fault>) -> Result<Option<T>, Fault> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(Fault::Missing) => Ok(None),
        Err(fault) => Err(fault),
    }
}

/// A connection that gives up on a call after `timeout`.
fn connect(
    builder: zbus::connection::Builder<'_>,
    timeout: Duration,
) -> zbus::Result<zbus::Connection> {
    zbus::block_on(builder.method_timeout(timeout).build())
}

/// One method call, and its answer.
fn call<B, R>(
    connection: &zbus::Connection,
    (destination, path): (&str, &str),
    interface: &str,
    method: &str,
    body: &B,
) -> zbus::Result<R>
where
    B: Serialize + DynamicType,
    R: DeserializeOwned + Type,
{
    zbus::block_on(async {
        let reply = connection
            .call_method(Some(destination), path, Some(interface), method, body)
            .await?;
        reply.body().deserialize()
    })
}

/// The accessibility bus.
struct Bus(zbus::Connection);

impl Bus {
    /// Connects to the bus that `AT_SPI_BUS_ADDRESS` names, as the
    /// applications do, or else to the one that the session bus names.
    fn connect() -> zbus::Result<Self> {
        let address = match std::env::var("AT_SPI_BUS_ADDRESS") {
            Ok(address) if !address.is_empty() => address,
            _ => {
                let session = connect(zbus::connection::Builder::session(), ANSWER_TIMEOUT)?;
                let bus = ("org.a11y.Bus", "/org/a11y/bus");
                call(&session, bus, "org.a11y.Bus", "GetAddress", &())?
            }
        };
        connect(
            zbus::connection::Builder::address(address.as_str()),
            ANSWER_TIMEOUT,
        )
        .map(Self)
    }

    fn call<B, R>(
        &self,
        object: &Object,
        interface: &str,
        method: &str,
        body: &B,
    ) -> Result<R, Fault>
    where
        B: Serialize + DynamicType,
        R: DeserializeOwned + Type,
    {
        let at = (object.0.as_str(), object.1.as_str());
        Ok(call(&self.0, at, interface, method, body)?)
    }

    /// One property. Never all of them: a request for all properties
    /// crashes Qt 5 applications.
    fn property<R: TryFrom<OwnedVariant>>(
        &self,
        object: &Object,
        interface: &str,
        name: &str,
    ) -> Result<R, Fault> {
        let value: OwnedVariant = self.call(object, PROPERTIES, "Get", &(interface, name))?;
        R::try_from(value).map_err(|_| Fault::Missing)
    }

    fn states(&self, object: &Object) -> Result<u64, Fault> {
        let words: Vec<u32> = self.call(object, ACCESSIBLE, "GetState", &())?;
        Ok(words
            .iter()
            .take(2)
            .enumerate()
            .fold(0, |set, (index, word)| {
                set | u64::from(*word) << (32 * index)
            }))
    }

    /// The application of the process `pid`. The registry lists the
    /// applications, and the bus knows the process of each.
    fn application(&self, pid: u32) -> Result<Option<Object>, Fault> {
        let registry = ("org.a11y.atspi.Registry", "/org/a11y/atspi/accessible/root");
        let applications: Vec<Object> = call(&self.0, registry, ACCESSIBLE, "GetChildren", &())?;
        let daemon = ("org.freedesktop.DBus", "/org/freedesktop/DBus");
        let process = |name: &str| {
            call::<_, u32>(
                &self.0,
                daemon,
                "org.freedesktop.DBus",
                "GetConnectionUnixProcessID",
                &(name,),
            )
            .ok()
        };
        Ok(applications
            .into_iter()
            .find(|(name, _)| process(name) == Some(pid)))
    }

    /// The active window of the process `pid`, or else its only window.
    fn frame_of(&self, pid: u32) -> Result<Option<Object>, Fault> {
        let Some(application) = self.application(pid)? else {
            return Ok(None);
        };
        show_web_content(self, &application, pid)?;
        let mut frames: Vec<Object> = self.call(&application, ACCESSIBLE, "GetChildren", &())?;
        for frame in &frames {
            if optional(self.states(frame))?.is_some_and(|states| has(states, ACTIVE)) {
                return Ok(Some(frame.clone()));
            }
        }
        Ok(frames.pop().filter(|_| frames.is_empty()))
    }
}

fn has(states: u64, bit: u32) -> bool {
    states & 1 << bit != 0
}

struct Walk<'a> {
    tree: &'a mut Tree,
    bus: &'a Bus,
    /// The name that the application gives each role, by the number of the
    /// role. One window has one toolkit, so a role has one name in it.
    roles: HashMap<u32, String>,
}

impl Walk<'_> {
    /// Walks the children of `parent` at `depth`. False when the walk must
    /// end: the tree is full, or the application stopped answering.
    fn children(&mut self, parent: &Object, depth: usize) -> bool {
        let count = match self.bus.property::<i32>(parent, ACCESSIBLE, "ChildCount") {
            Ok(count) => count,
            Err(fault) => return matches!(fault, Fault::Missing),
        };
        if count <= 0 {
            return true;
        }
        if count <= MANY_CHILDREN {
            return match self
                .bus
                .call::<_, Vec<Object>>(parent, ACCESSIBLE, "GetChildren", &())
            {
                Ok(children) => children.iter().all(|child| self.control(child, depth)),
                Err(fault) => matches!(fault, Fault::Missing),
            };
        }
        (0..count).all(|index| {
            // A list that lost its rows answers each index with an error,
            // and no control then asks the tree for the time.
            if self.tree.is_full() {
                return false;
            }
            match self
                .bus
                .call(parent, ACCESSIBLE, "GetChildAtIndex", &(index,))
            {
                Ok(child) => self.control(&child, depth),
                Err(fault) => matches!(fault, Fault::Missing),
            }
        })
    }

    /// Adds one control and walks what is below it.
    fn control(&mut self, object: &Object, depth: usize) -> bool {
        if self.tree.is_full() {
            return false;
        }
        let node = match self.node(object, depth) {
            Ok(Some(node)) => node,
            Ok(None) => return true,
            // A control that went away while the walk ran is left out.
            Err(fault) => return matches!(fault, Fault::Missing),
        };
        match self.tree.element(node) {
            Next::End => false,
            Next::Children if depth < MAX_DEPTH => self.children(object, depth + 1),
            Next::Children | Next::Sibling => true,
        }
    }

    /// The control as the tree takes it. None for a control that is not on
    /// screen, with all that it holds: a hidden page of a notebook, a
    /// closed menu.
    fn node(&mut self, object: &Object, depth: usize) -> Result<Option<Node>, Fault> {
        let states = self.bus.states(object)?;
        if !has(states, SHOWING) {
            return Ok(None);
        }
        let role: u32 = self.bus.call(object, ACCESSIBLE, "GetRole", &())?;
        // One control is up to seven calls. An application that answers
        // each call just in time must not hold the read for all of them.
        if self.tree.is_full() {
            return Err(Fault::Silent);
        }
        let (name, value) = self.texts(object, role, states)?;
        if self.tree.is_full() {
            return Err(Fault::Silent);
        }
        let role_name = match self.roles.get(&role) {
            Some(name) => name.clone(),
            None => {
                let name: String = self.bus.call(object, ACCESSIBLE, "GetRoleName", &())?;
                self.roles.insert(role, name.clone());
                name
            }
        };
        let extents = self.bus.call(object, COMPONENT, "GetExtents", &(SCREEN,));
        let bounds = optional(extents)?.map(|(x, y, width, height)| Bounds {
            x,
            y,
            width,
            height,
        });
        Ok(Some(Node {
            depth,
            bounds,
            state: ElementState {
                focused: has(states, FOCUSED),
                disabled: !has(states, ENABLED),
                selected: has(states, SELECTED),
                checked: has(states, CHECKED),
                password: role == PASSWORD_TEXT,
            },
            interactive: OPERABLE.contains(&role) || has(states, EDITABLE),
            scrolls: role == SCROLL_PANE || role == VIEWPORT,
            role: role_name,
            name,
            value,
        }))
    }

    /// The name and the value of a control. The name is its accessible
    /// name, or else its description. The value is the start of a text
    /// that the user can edit, or the number of a slider or a bar. A text
    /// without a name gives its content as its name. A password field gives
    /// no value: its text is never read.
    fn texts(&self, object: &Object, role: u32, states: u64) -> Result<(String, String), Fault> {
        let mut name: String = self.bus.property(object, ACCESSIBLE, "Name")?;
        if name.is_empty() {
            name = self.bus.property(object, ACCESSIBLE, "Description")?;
        }
        if role == PASSWORD_TEXT {
            return Ok((name, String::new()));
        }
        let editable = has(states, EDITABLE);
        if editable || (name.is_empty() && TEXT_ROLES.contains(&role)) {
            let text = self.bus.call(object, TEXT, "GetText", &(0, TEXT_READ));
            let text: String = optional(text)?.unwrap_or_default();
            return Ok(match editable {
                true => (name, text),
                false => (text, String::new()),
            });
        }
        let number = match VALUE_ROLES.contains(&role) {
            true => optional(self.bus.property::<f64>(object, VALUE, "CurrentValue"))?,
            false => None,
        };
        Ok((name, number.map(number_text).unwrap_or_default()))
    }
}

/// A whole number without decimals, any other with two.
fn number_text(number: f64) -> String {
    match number.fract() == 0.0 {
        true => format!("{number:.0}"),
        false => format!("{number:.2}"),
    }
}

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_CLIENT_LIST_STACKING,
        _NET_ACTIVE_WINDOW,
        _NET_CURRENT_DESKTOP,
        _NET_WM_DESKTOP,
        _NET_WM_STATE,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_DOCK,
        _NET_WM_NAME,
        _NET_WM_PID,
        _NET_FRAME_EXTENTS,
        _GTK_FRAME_EXTENTS,
        UTF8_STRING,
        CONNECTOR_ID,
    }
}

/// The X screen of the session.
struct Screen {
    connection: RustConnection,
    root: XWindow,
    atoms: Atoms,
}

/// A window as the window manager lists it.
struct Listed {
    id: XWindow,
    pid: Option<u32>,
    bounds: Bounds,
    application: String,
    title: String,
}

impl Screen {
    fn connect() -> Result<Self, String> {
        let (connection, number) =
            x11rb::connect(None).map_err(|error| format!("no X display: {error}"))?;
        let root = connection
            .setup()
            .roots
            .get(number)
            .ok_or("no X screen")?
            .root;
        let atoms = Atoms::new(&connection)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| error.to_string())?;
        Ok(Self {
            connection,
            root,
            atoms,
        })
    }

    /// A property of 32-bit items, such as windows or numbers. Empty when
    /// the window does not have it.
    fn numbers(&self, window: XWindow, property: Atom) -> Vec<u32> {
        self.connection
            .get_property(false, window, property, AtomEnum::ANY, 0, 1024)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| Some(reply.value32()?.collect()))
            .unwrap_or_default()
    }

    fn active_window(&self) -> Option<XWindow> {
        let active = self.numbers(self.root, self.atoms._NET_ACTIVE_WINDOW);
        active.first().copied().filter(|window| *window != 0)
    }

    /// The windows on screen, front to back.
    fn windows(&self) -> Vec<Listed> {
        let desktop = self.numbers(self.root, self.atoms._NET_CURRENT_DESKTOP);
        let mut stacking = self.numbers(self.root, self.atoms._NET_CLIENT_LIST_STACKING);
        stacking.reverse();
        stacking
            .into_iter()
            .filter_map(|window| self.listed(window, desktop.first().copied()))
            .collect()
    }

    /// A window that the user sees: mapped, not minimized, on the current
    /// desktop, and not a panel or the desktop.
    fn listed(&self, window: XWindow, desktop: Option<u32>) -> Option<Listed> {
        let attributes = self.connection.get_window_attributes(window).ok()?;
        if attributes.reply().ok()?.map_state != MapState::VIEWABLE {
            return None;
        }
        let atoms = &self.atoms;
        let elsewhere = self
            .numbers(window, atoms._NET_WM_DESKTOP)
            .first()
            .is_some_and(|on| *on != ALL_DESKTOPS && Some(*on) != desktop);
        let hidden = self.numbers(window, atoms._NET_WM_STATE);
        let kinds = self.numbers(window, atoms._NET_WM_WINDOW_TYPE);
        let special = [
            atoms._NET_WM_WINDOW_TYPE_DESKTOP,
            atoms._NET_WM_WINDOW_TYPE_DOCK,
        ];
        if elsewhere
            || hidden.contains(&atoms._NET_WM_STATE_HIDDEN)
            || kinds.iter().any(|kind| special.contains(kind))
        {
            return None;
        }
        let pid = self.numbers(window, atoms._NET_WM_PID).first().copied();
        Some(Listed {
            id: window,
            pid,
            bounds: self.frame(window)?,
            application: pid.map(application).unwrap_or_default(),
            title: self.title(window),
        })
    }

    fn title(&self, window: XWindow) -> String {
        let text = |property: Atom, kind: Atom| {
            let reply = self
                .connection
                .get_property(false, window, property, kind, 0, 1024)
                .ok()?
                .reply()
                .ok()?;
            Some(String::from_utf8_lossy(&reply.value).into_owned())
        };
        text(self.atoms._NET_WM_NAME, self.atoms.UTF8_STRING)
            .filter(|title| !title.is_empty())
            .or_else(|| text(AtomEnum::WM_NAME.into(), AtomEnum::ANY.into()))
            .unwrap_or_default()
    }

    /// The rectangle of the window as the user sees it.
    fn frame(&self, window: XWindow) -> Option<Bounds> {
        let geometry = self.connection.get_geometry(window).ok()?.reply().ok()?;
        let corner = self
            .connection
            .translate_coordinates(window, self.root, 0, 0);
        let corner = corner.ok()?.reply().ok()?;
        let client = Bounds {
            x: corner.dst_x.into(),
            y: corner.dst_y.into(),
            width: geometry.width.into(),
            height: geometry.height.into(),
        };
        let extents = |property| match self.numbers(window, property)[..] {
            [left, right, top, bottom] => [left, right, top, bottom].map(|side| side as i32),
            _ => [0; 4],
        };
        let atoms = &self.atoms;
        let (frame, shadow) = (
            extents(atoms._NET_FRAME_EXTENTS),
            extents(atoms._GTK_FRAME_EXTENTS),
        );
        Some(framed(client, frame, shadow))
    }

    /// The outputs that show a part of the screen.
    fn outputs(&self) -> Result<Vec<Output>, Box<dyn Error>> {
        let connection = &self.connection;
        let resources = connection
            .randr_get_screen_resources_current(self.root)?
            .reply()?;
        let mut outputs = Vec::new();
        for output in resources.outputs {
            let info = connection
                .randr_get_output_info(output, resources.config_timestamp)?
                .reply()?;
            if info.crtc == x11rb::NONE {
                continue;
            }
            let crtc = connection
                .randr_get_crtc_info(info.crtc, resources.config_timestamp)?
                .reply()?;
            let connector = connection
                .randr_get_output_property(
                    output,
                    self.atoms.CONNECTOR_ID,
                    AtomEnum::ANY,
                    0,
                    1,
                    false,
                    false,
                )?
                .reply()?;
            outputs.push(Output {
                connector: connector
                    .data
                    .get(..4)
                    .map(|id| u32::from_ne_bytes(id.try_into().unwrap())),
                name: String::from_utf8_lossy(&info.name).into_owned(),
                bounds: Bounds {
                    x: crtc.x.into(),
                    y: crtc.y.into(),
                    width: crtc.width.into(),
                    height: crtc.height.into(),
                },
            });
        }
        Ok(outputs)
    }
}

/// The client area of a window, grown by the frame that the window manager
/// draws around it and shrunk by the shadow that a window with its own
/// frame draws inside it. Each extent is left, right, top, bottom.
fn framed(client: Bounds, frame: [i32; 4], shadow: [i32; 4]) -> Bounds {
    let [left, right, top, bottom] = [0, 1, 2, 3].map(|side| frame[side] - shadow[side]);
    Bounds {
        x: client.x - left,
        y: client.y - top,
        width: client.width + left + right,
        height: client.height + top + bottom,
    }
}

/// The name of the program of `pid`, without its path.
fn application(pid: u32) -> String {
    let program = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
    program
        .and_then(|path| Some(path.file_name()?.to_string_lossy().into_owned()))
        .or_else(|| std::fs::read_to_string(format!("/proc/{pid}/comm")).ok())
        .map(|name| name.trim_end().to_owned())
        .unwrap_or_default()
}

/// An output of the X screen, or the DRM connector to find among them.
struct Output {
    /// The DRM connector, which the modesetting and amdgpu drivers give.
    connector: Option<u32>,
    name: String,
    bounds: Bounds,
}

/// The rectangle of a display in the coordinates of the controls: pixels
/// of the X screen.
pub fn display_bounds(display: &Display) -> Result<Bounds, String> {
    let name = display.name();
    let area = display.area();
    let connector = Output {
        connector: display.connector(),
        name: name
            .split_once('-')
            .map_or(&*name, |(_, output)| output)
            .to_owned(),
        bounds: Bounds {
            x: area.x,
            y: area.y,
            width: area.width as i32,
            height: area.height as i32,
        },
    };
    let outputs = Screen::connect()?
        .outputs()
        .map_err(|error| format!("no outputs of the X screen: {error}"))?;
    shown_by(&connector, &outputs).ok_or_else(|| format!("the X screen shows no {name}"))
}

/// Where the X screen shows a DRM connector. The X driver names its outputs
/// in its own way: "HDMI-A-1" in DRM can be "HDMI-1", "HDMI1" or
/// "HDMI-A-0" in X. The output is, in this order: the one with the same
/// connector id, the one with the same rectangle, the one of the same kind
/// and number, the only one of the same kind, the only one.
fn shown_by(connector: &Output, outputs: &[Output]) -> Option<Bounds> {
    let only = |pick: &dyn Fn(&Output) -> bool| {
        let mut found = outputs.iter().filter(|output| pick(output));
        let first = found.next()?;
        found.next().is_none().then_some(first.bounds)
    };
    let wanted = port(&connector.name);
    outputs
        .iter()
        .find(|output| output.connector.is_some() && output.connector == connector.connector)
        .or_else(|| {
            outputs
                .iter()
                .find(|output| output.bounds == connector.bounds)
        })
        .map(|output| output.bounds)
        .or_else(|| only(&|output| port(&output.name) == wanted))
        .or_else(|| only(&|output| port(&output.name).0 == wanted.0))
        .or_else(|| only(&|_| true))
}

/// The kind of the port and its number in the name of an output. "HDMI-A-1"
/// and "HDMI1" are both HDMI 1, "DisplayPort-0" is DP 0.
fn port(name: &str) -> (String, Option<u32>) {
    let (kind, rest) = name.split_at(
        name.find(|c: char| c.is_ascii_digit())
            .unwrap_or(name.len()),
    );
    let number = rest.split(|c: char| !c.is_ascii_digit()).next();
    let kind = kind.trim_end_matches('-').to_ascii_lowercase();
    let kind = match kind.as_str() {
        "hdmi-a" => "hdmi".to_owned(),
        "displayport" => "dp".to_owned(),
        _ => kind,
    };
    (kind, number.and_then(|number| number.parse().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: i32, y: i32, width: i32, height: i32) -> Bounds {
        Bounds {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_window_has_the_frame_of_the_window_manager_and_not_its_own_shadow() {
        // A window with a title bar of 30 pixels and borders of 5.
        let client = at(105, 80, 800, 600);
        assert_eq!(framed(client, [5, 5, 30, 5], [0; 4]), at(100, 50, 810, 635));
        // A GTK window that draws its own title bar and a shadow of 20
        // pixels on each side, 30 at the bottom.
        let client = at(100, 50, 840, 650);
        assert_eq!(
            framed(client, [0; 4], [20, 20, 20, 30]),
            at(120, 70, 800, 600)
        );
    }

    fn output(connector: Option<u32>, name: &str, bounds: Bounds) -> Output {
        Output {
            connector,
            name: name.into(),
            bounds,
        }
    }

    #[test]
    fn the_x_screen_shows_a_connector_at_the_output_that_is_the_same_port() {
        let left = at(0, 0, 1920, 1080);
        let right = at(1920, 0, 2560, 1440);
        // The modesetting driver gives the connector id.
        let modesetting = [
            output(Some(95), "HDMI-1", left),
            output(Some(103), "DP-1", right),
        ];
        let kvm = output(Some(103), "DP-1", at(0, 0, 2560, 1440));
        assert_eq!(shown_by(&kvm, &modesetting), Some(right));
        // The NVIDIA driver counts from 0 and gives no id. The rectangle of
        // the DRM connector is the one in X.
        let nvidia = [output(None, "DP-0", right), output(None, "HDMI-0", left)];
        let kvm = output(Some(70), "HDMI-A-1", left);
        assert_eq!(shown_by(&kvm, &nvidia), Some(left));
        // The X screen scales the display: only the kind of port is left.
        let kvm = output(Some(70), "HDMI-A-1", at(0, 0, 3840, 2160));
        assert_eq!(shown_by(&kvm, &nvidia), Some(left));
        // The intel driver writes the number without a dash.
        let intel = [output(None, "HDMI1", left), output(None, "HDMI2", right)];
        let kvm = output(Some(80), "HDMI-A-2", at(0, 0, 2560, 1440));
        assert_eq!(shown_by(&kvm, &intel), Some(right));
    }

    #[test]
    fn a_single_output_shows_the_connector_and_two_unknown_ones_do_not() {
        let screen = at(0, 0, 1440, 900);
        let xvfb = [output(None, "screen", screen)];
        let kvm = output(Some(36), "Virtual-1", at(0, 0, 1024, 768));
        assert_eq!(shown_by(&kvm, &xvfb), Some(screen));
        let two = [
            output(None, "screen", screen),
            output(None, "screen-2", at(1440, 0, 1440, 900)),
        ];
        assert_eq!(shown_by(&kvm, &two), None);
    }
}
