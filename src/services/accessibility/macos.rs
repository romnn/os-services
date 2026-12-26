//! The macOS reader. The window list comes from the window server. The
//! controls come from the Accessibility interface (AX), which answers only
//! a program that the user allowed in System Settings > Privacy & Security
//! > Accessibility. Each control costs one message to its application.

use super::{
    switch::{On, Switch},
    tree::{Bounds, Next, Node, Tree, Unread, Window},
};
use crate::protocol::ElementState;
use core_foundation::{
    array::{CFArray, CFArrayRef},
    base::{CFType, CFTypeID, CFTypeRef, TCFType},
    boolean::CFBoolean,
    dictionary::{CFDictionary, CFDictionaryGetValue, CFDictionaryRef},
    number::CFNumber,
    string::{CFString, CFStringRef},
};
use core_graphics::{
    geometry::{CGPoint, CGRect, CGSize},
    window::{
        copy_window_info, kCGNullWindowID, kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer,
        kCGWindowListExcludeDesktopElements, kCGWindowListOptionOnScreenOnly, kCGWindowName,
        kCGWindowOwnerName, kCGWindowOwnerPID,
    },
};
use std::{ffi::c_void, sync::Once, time::Duration};

type AXError = i32;
/// The application did not answer in time, or is gone.
const AX_CANNOT_COMPLETE: AXError = -25204;
const AX_ATTRIBUTE_UNSUPPORTED: AXError = -25205;
const AX_VALUE_POINT: u32 = 1;
const AX_VALUE_SIZE: u32 = 2;

/// How long one application has for one answer. The read ends at the
/// first answer that is late.
const ANSWER_TIMEOUT: f32 = 0.4;
/// A read ends after this time with the controls it has. Each control is
/// a question to its application.
pub const READ_BUDGET: Duration = Duration::from_secs(1);
/// Levels below the window. Deeper controls belong to a tree that loops.
const MAX_DEPTH: usize = 64;
/// A window smaller than this, in points, is a helper surface.
const MIN_WINDOW_SIDE: i32 = 40;
/// How far, in points, the window server's rectangle of a window can be
/// from the rectangle that its application reports.
const SAME_WINDOW: i32 = 2;

/// What one message reads of a control, in this order.
const ATTRIBUTES: [&str; 12] = [
    "AXRole",
    "AXSubrole",
    "AXTitle",
    "AXDescription",
    "AXValue",
    "AXEnabled",
    "AXSelected",
    "AXFocused",
    "AXPosition",
    "AXSize",
    "AXChildren",
    "AXVisibleRows",
];
const ROLE: isize = 0;
const SUBROLE: isize = 1;
const TITLE: isize = 2;
const DESCRIPTION: isize = 3;
const VALUE: isize = 4;
const ENABLED: isize = 5;
const SELECTED: isize = 6;
const FOCUSED: isize = 7;
const POSITION: isize = 8;
const SIZE: isize = 9;
const CHILDREN: isize = 10;
const VISIBLE_ROWS: isize = 11;

/// The roles the user operates. The roles of a control say this without
/// the second message that a list of its actions costs.
const OPERABLE: [&str; 16] = [
    "AXButton",
    "AXCheckBox",
    "AXColorWell",
    "AXComboBox",
    "AXDisclosureTriangle",
    "AXDockItem",
    "AXIncrementor",
    "AXLink",
    "AXMenuBarItem",
    "AXMenuButton",
    "AXMenuItem",
    "AXPopUpButton",
    "AXRadioButton",
    "AXSlider",
    "AXTextArea",
    "AXTextField",
];

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    static kAXTrustedCheckOptionPrompt: CFStringRef;
    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> u8;
    fn AXUIElementCreateSystemWide() -> CFTypeRef;
    fn AXUIElementCreateApplication(pid: i32) -> CFTypeRef;
    fn AXUIElementGetPid(element: CFTypeRef, pid: *mut i32) -> AXError;
    fn AXUIElementCopyAttributeValue(
        element: CFTypeRef,
        attribute: CFStringRef,
        value: *mut CFTypeRef,
    ) -> AXError;
    fn AXUIElementCopyMultipleAttributeValues(
        element: CFTypeRef,
        attributes: CFArrayRef,
        options: u32,
        values: *mut CFArrayRef,
    ) -> AXError;
    fn AXUIElementSetAttributeValue(
        element: CFTypeRef,
        attribute: CFStringRef,
        value: CFTypeRef,
    ) -> AXError;
    fn AXUIElementSetMessagingTimeout(element: CFTypeRef, seconds: f32) -> AXError;
    fn AXValueGetTypeID() -> CFTypeID;
    fn AXValueGetValue(value: CFTypeRef, kind: u32, out: *mut c_void) -> u8;
}

/// Whether the user gave this program the Accessibility permission.
pub fn has_access() -> bool {
    // SAFETY: this takes nothing and can be called at any time.
    unsafe { AXIsProcessTrusted() != 0 }
}

/// Asks the user for the Accessibility permission, one time per process.
/// macOS shows its dialog only to a program without an entry in the list.
pub fn ask_for_access() {
    static ASKED: Once = Once::new();
    ASKED.call_once(|| unsafe {
        let prompt = CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt);
        let options = CFDictionary::from_CFType_pairs(&[(
            prompt.as_CFType(),
            CFBoolean::true_value().as_CFType(),
        )]);
        AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef());
    });
}

/// Reads the windows on screen and the controls of the focused window.
pub fn read(tree: &mut Tree) -> Result<(), Unread> {
    if !has_access() {
        return Err(Unread::Denied);
    }
    let system = owned(unsafe { AXUIElementCreateSystemWide() })
        .ok_or_else(|| Unread::Failed("no system-wide accessibility object".into()))?;
    // On the system-wide object, the timeout is for every object of this
    // process.
    unsafe { AXUIElementSetMessagingTimeout(system.as_CFTypeRef(), ANSWER_TIMEOUT) };
    let attributes = CFArray::from_CFTypes(&ATTRIBUTES.map(CFString::from_static_string));
    let windows = windows_on_screen();
    let focus = focused_window(&system, &windows, &attributes);
    let focused_index = match &focus {
        Ok(Some(focus)) => focus.position_in(&windows),
        _ => None,
    };
    for (index, window) in windows.into_iter().enumerate() {
        tree.window(Window {
            focused: Some(index) == focused_index,
            bounds: window.bounds,
            application: window.application,
            title: window.title,
        });
    }
    match focus {
        Ok(Some(focus)) => focus.walk(&mut Walk { tree, attributes }),
        Ok(None) => {}
        // The application in front did not answer: its controls are missing.
        Err(_) => tree.cut_short(),
    }
    Ok(())
}

/// A window as the window server lists it.
struct Listed {
    pid: i32,
    bounds: Bounds,
    application: String,
    title: String,
}

/// The normal windows on screen, front to back. Menus, the Dock and the
/// desktop are on other layers. The titles need the Screen Recording
/// permission, which the capture has.
fn windows_on_screen() -> Vec<Listed> {
    let options = kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements;
    let Some(list) = copy_window_info(options, kCGNullWindowID) else {
        return Vec::new();
    };
    list.iter()
        .filter_map(|entry| listed(*entry as CFDictionaryRef))
        .collect()
}

fn listed(entry: CFDictionaryRef) -> Option<Listed> {
    let field = |key: CFStringRef| {
        let value = unsafe { CFDictionaryGetValue(entry, key.cast()) };
        owned_under_get_rule(value)
    };
    let number = |key| field(key)?.downcast::<CFNumber>()?.to_f64();
    let text = |key| field(key).map(|value| string(&value)).unwrap_or_default();
    let (layer, alpha) = unsafe { (number(kCGWindowLayer)?, number(kCGWindowAlpha)?) };
    if layer != 0.0 || alpha <= 0.0 {
        return None;
    }
    let bounds = unsafe { field(kCGWindowBounds) }?.downcast::<CFDictionary>()?;
    let bounds = bounds_of(CGRect::from_dict_representation(&bounds)?);
    if bounds.width < MIN_WINDOW_SIDE || bounds.height < MIN_WINDOW_SIDE {
        return None;
    }
    Some(Listed {
        pid: unsafe { number(kCGWindowOwnerPID) }? as i32,
        bounds,
        application: unsafe { text(kCGWindowOwnerName) },
        title: unsafe { text(kCGWindowName) },
    })
}

/// The window that has the keyboard, with its application.
struct Focus {
    application: CFType,
    window: Reading,
    pid: i32,
}

/// The focused window of the frontmost application. Some applications do
/// not answer the system-wide question; then the owner of the front window
/// is asked. None when the application has no window. An error when the
/// application does not answer.
fn focused_window(
    system: &CFType,
    windows: &[Listed],
    attributes: &CFArray<CFString>,
) -> Result<Option<Focus>, AXError> {
    let front = || owned(unsafe { AXUIElementCreateApplication(windows.first()?.pid) });
    let Some(application) = attribute(system, "AXFocusedApplication")
        .ok()
        .or_else(front)
    else {
        return Ok(None);
    };
    let mut pid = 0;
    let error = unsafe { AXUIElementGetPid(application.as_CFTypeRef(), &mut pid) };
    if error != 0 {
        return Err(error);
    }
    let window = match attribute(&application, "AXFocusedWindow") {
        Err(AX_CANNOT_COMPLETE) => return Err(AX_CANNOT_COMPLETE),
        Err(_) => attribute(&application, "AXMainWindow"),
        window => window,
    };
    let window = match window {
        Ok(window) => window,
        Err(AX_CANNOT_COMPLETE) => return Err(AX_CANNOT_COMPLETE),
        Err(_) => return Ok(None),
    };
    // After the application answered, so one that hangs is not asked. The
    // tree comes some seconds later, so this read does not wait for it.
    SWITCH.read(pid, || switch_on(pid));
    let window = Reading::read(&window, attributes)?;
    Ok(Some(Focus {
        application,
        window,
        pid,
    }))
}

impl Focus {
    /// The focused window in the window server's list: the front window of
    /// the application with the rectangle that the application reports, or
    /// else the front window of the application.
    fn position_in(&self, windows: &[Listed]) -> Option<usize> {
        let own = |window: &&Listed| window.pid == self.pid;
        let reported = self.window.bounds();
        let same = |window: &&Listed| {
            reported.is_some_and(|bounds| {
                let near = |a: i32, b: i32| (a - b).abs() <= SAME_WINDOW;
                near(bounds.x, window.bounds.x)
                    && near(bounds.y, window.bounds.y)
                    && near(bounds.width, window.bounds.width)
                    && near(bounds.height, window.bounds.height)
            })
        };
        let position = |pick: &dyn Fn(&&Listed) -> bool| {
            windows
                .iter()
                .position(|window| own(&window) && pick(&window))
        };
        position(&same).or_else(|| position(&|_| true))
    }

    /// Walks the menu bar of the application, then the window. Of the
    /// menus, only an open one is walked: the closed menus of an
    /// application hold more items than its windows hold controls.
    fn walk(&self, walk: &mut Walk) {
        // A slow application can use the time of the read to say which
        // window has the focus.
        if walk.tree.is_full() {
            return walk.tree.cut_short();
        }
        let menus = match attribute(&self.application, "AXMenuBar") {
            Ok(bar) => walk.children(&bar, 1),
            Err(error) => error != AX_CANNOT_COMPLETE,
        };
        if !(menus && walk.descend(&self.window, 1)) {
            walk.tree.cut_short();
        }
    }
}

struct Walk<'a> {
    tree: &'a mut Tree,
    attributes: CFArray<CFString>,
}

impl Walk<'_> {
    /// Walks the children of `parent` at `depth`. False when the walk must
    /// end: the tree is full, or the application stopped answering.
    fn children(&mut self, parent: &CFType, depth: usize) -> bool {
        if self.tree.is_full() {
            return false;
        }
        match Reading::read(parent, &self.attributes) {
            Ok(reading) => self.descend(&reading, depth),
            Err(error) => error != AX_CANNOT_COMPLETE,
        }
    }

    fn descend(&mut self, parent: &Reading, depth: usize) -> bool {
        parent
            .children()
            .iter()
            .all(|child| self.control(child, depth))
    }

    /// Adds one control and walks what is below it.
    fn control(&mut self, element: &CFType, depth: usize) -> bool {
        if self.tree.is_full() {
            return false;
        }
        let reading = match Reading::read(element, &self.attributes) {
            Ok(reading) => reading,
            // A control that went away while the walk ran is left out.
            Err(error) => return error != AX_CANNOT_COMPLETE,
        };
        let role = reading.text(ROLE);
        // A closed menu is not walked, and neither is a column, which
        // holds the cells that the rows hold too.
        let closed_menu = role == "AXMenuBarItem" && reading.flag(SELECTED) != Some(true);
        let passed = closed_menu || role == "AXColumn" || depth == MAX_DEPTH;
        match self.tree.element(reading.node(depth)) {
            Next::End => false,
            Next::Children if !passed => self.descend(&reading, depth + 1),
            Next::Children | Next::Sibling => true,
        }
    }
}

/// The attributes of one control, as its application returned them. An
/// attribute that the control does not have holds an error value, which
/// reads as absent.
struct Reading(CFArray<CFType>);

impl Reading {
    fn read(element: &CFType, attributes: &CFArray<CFString>) -> Result<Self, AXError> {
        let mut values: CFArrayRef = std::ptr::null();
        let error = unsafe {
            AXUIElementCopyMultipleAttributeValues(
                element.as_CFTypeRef(),
                attributes.as_concrete_TypeRef(),
                0,
                &mut values,
            )
        };
        if error != 0 || values.is_null() {
            return Err(error);
        }
        Ok(Self(unsafe { CFArray::wrap_under_create_rule(values) }))
    }

    fn value(&self, index: isize) -> Option<CFType> {
        self.0.get(index).map(|item| (*item).clone())
    }

    fn text(&self, index: isize) -> String {
        self.value(index)
            .map(|value| string(&value))
            .unwrap_or_default()
    }

    fn flag(&self, index: isize) -> Option<bool> {
        Some(self.value(index)?.downcast::<CFBoolean>()?.into())
    }

    /// The controls below this one. A table gives its rows in view: the
    /// rows of a long table are too many to ask one by one, and its
    /// columns hold the same cells a second time.
    fn children(&self) -> Vec<CFType> {
        let list = |index| {
            let list = self.value(index)?.downcast::<CFArray>()?;
            (!list.is_empty()).then_some(list)
        };
        let Some(children) = list(VISIBLE_ROWS).or_else(|| list(CHILDREN)) else {
            return Vec::new();
        };
        children
            .iter()
            .filter_map(|child| owned_under_get_rule(*child))
            .collect()
    }

    fn bounds(&self) -> Option<Bounds> {
        let mut origin = CGPoint::new(0.0, 0.0);
        let mut size = CGSize::new(0.0, 0.0);
        let read = |index, kind, out: *mut c_void| {
            self.value(index).is_some_and(|value| unsafe {
                value.type_of() == AXValueGetTypeID()
                    && AXValueGetValue(value.as_CFTypeRef(), kind, out) != 0
            })
        };
        let complete = read(POSITION, AX_VALUE_POINT, (&raw mut origin).cast())
            && read(SIZE, AX_VALUE_SIZE, (&raw mut size).cast());
        complete.then(|| bounds_of(CGRect::new(&origin, &size)))
    }

    /// The control as the tree takes it. The role is the subrole where the
    /// control has one, because it says more: a close button, a secure text
    /// field, a switch. A text shows its content as its name.
    fn node(&self, depth: usize) -> Node {
        let (role, subrole) = (self.text(ROLE), self.text(SUBROLE));
        let password = subrole == "AXSecureTextField";
        let toggle = matches!(role.as_str(), "AXCheckBox" | "AXRadioButton");
        let content = match password {
            true => String::new(),
            false => self.text(VALUE),
        };
        let checked = toggle && content == "1";
        let mut name = self.text(TITLE);
        if name.is_empty() {
            name = self.text(DESCRIPTION);
        }
        let (name, value) = match (name.is_empty() && role == "AXStaticText", toggle) {
            (true, _) => (content, String::new()),
            (_, true) => (name, String::new()),
            _ => (name, content),
        };
        Node {
            depth,
            bounds: self.bounds(),
            state: ElementState {
                focused: self.flag(FOCUSED) == Some(true),
                disabled: self.flag(ENABLED) == Some(false),
                selected: self.flag(SELECTED) == Some(true),
                checked,
                password,
            },
            interactive: OPERABLE.contains(&role.as_str()),
            scrolls: role == "AXScrollArea",
            role: role_name(if subrole.is_empty() { &role } else { &subrole }),
            name,
            value,
        }
    }
}

/// "AXCloseButton" as "CloseButton".
fn role_name(role: &str) -> String {
    role.strip_prefix("AX").unwrap_or(role).to_owned()
}

/// The applications that a read switched on, by process ID.
static SWITCH: Switch<i32> = Switch::new();

/// Switches off the applications that the reads switched on, and keeps a
/// read that is still running from switching one on.
pub fn switch_off_all() {
    SWITCH.release_all();
}

/// Lets reads switch applications on.
pub fn open_switch() {
    SWITCH.open();
}

/// Chromium and Electron build the tree of their pages only for a client
/// that asks. `AXManualAccessibility` asks for the tree alone. A Chromium
/// browser that does not know it takes `AXEnhancedUserInterface`, which
/// other applications must not get: it also changes how they place their
/// windows. An application that has either on already stays as it is, so
/// that the switch off does not take the tree from another client. A
/// screen reader such as VoiceOver sets `AXEnhancedUserInterface` on each
/// application.
fn switch_on(pid: i32) -> On {
    let Some(application) = owned(unsafe { AXUIElementCreateApplication(pid) }) else {
        return On::Untouched;
    };
    if let Some(name) = ["AXEnhancedUserInterface", "AXManualAccessibility"]
        .into_iter()
        .find(|name| is_on(&application, name))
    {
        eprintln!(
            "ipkvm-os-services: accessibility: process {pid} has {name} on already; left as \
             it is"
        );
        return On::Untouched;
    }
    let name = match set(&application, "AXManualAccessibility", true) {
        0 => "AXManualAccessibility",
        AX_ATTRIBUTE_UNSUPPORTED if is_chromium(pid) => {
            match set(&application, "AXEnhancedUserInterface", true) {
                0 => "AXEnhancedUserInterface",
                error => {
                    eprintln!(
                        "ipkvm-os-services: accessibility: process {pid} did not take \
                         AXEnhancedUserInterface (error {error})"
                    );
                    return On::Untouched;
                }
            }
        }
        _ => return On::Untouched,
    };
    eprintln!("ipkvm-os-services: accessibility: switched on {name} of process {pid}");
    On::Switched(Box::new(move || switch_off(pid, name)))
}

/// Sets `name` of the application `pid` back to false. A screen reader that
/// started after the switch on set `AXEnhancedUserInterface`; then an
/// application that got `AXManualAccessibility` stays on for it. When this
/// program set `AXEnhancedUserInterface` itself, the two cannot be told
/// apart, and the screen reader sets it again at the next activation.
fn switch_off(pid: i32, name: &'static str) {
    let Some(application) = owned(unsafe { AXUIElementCreateApplication(pid) }) else {
        return;
    };
    if name == "AXManualAccessibility" && is_on(&application, "AXEnhancedUserInterface") {
        eprintln!(
            "ipkvm-os-services: accessibility: process {pid} has AXEnhancedUserInterface on \
             now; left on"
        );
        return;
    }
    let error = set(&application, name, false);
    eprintln!(
        "ipkvm-os-services: accessibility: switched off {name} of process {pid} (error {error})"
    );
}

/// Whether the true or false attribute `name` of `element` is true.
fn is_on(element: &CFType, name: &'static str) -> bool {
    attribute(element, name)
        .ok()
        .and_then(|value| value.downcast::<CFBoolean>())
        .is_some_and(bool::from)
}

/// Sets a true or false attribute of `element`.
fn set(element: &CFType, name: &'static str, value: bool) -> AXError {
    let value = match value {
        true => CFBoolean::true_value(),
        false => CFBoolean::false_value(),
    };
    unsafe {
        AXUIElementSetAttributeValue(
            element.as_CFTypeRef(),
            CFString::from_static_string(name).as_concrete_TypeRef(),
            value.as_CFTypeRef(),
        )
    }
}

/// Whether the program of `pid` is a Chromium browser, by the name of its
/// application bundle. A release channel follows the name, as in "Google
/// Chrome Canary".
fn is_chromium(pid: i32) -> bool {
    const BROWSERS: [&str; 7] = [
        "google chrome",
        "chromium",
        "brave browser",
        "microsoft edge",
        "vivaldi",
        "opera",
        "arc",
    ];
    let mut path = [0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let length = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    let Ok(length) = usize::try_from(length) else {
        return false;
    };
    let path = String::from_utf8_lossy(&path[..length]).to_lowercase();
    let bundle = path.split('/').find_map(|part| part.strip_suffix(".app"));
    bundle.is_some_and(|bundle| {
        BROWSERS.iter().any(|browser| {
            bundle
                .strip_prefix(browser)
                .is_some_and(|channel| channel.is_empty() || channel.starts_with(' '))
        })
    })
}

/// One attribute of `element`.
fn attribute(element: &CFType, name: &'static str) -> Result<CFType, AXError> {
    let mut value: CFTypeRef = std::ptr::null();
    let error = unsafe {
        AXUIElementCopyAttributeValue(
            element.as_CFTypeRef(),
            CFString::from_static_string(name).as_concrete_TypeRef(),
            &mut value,
        )
    };
    match owned(value) {
        Some(value) if error == 0 => Ok(value),
        _ => Err(error),
    }
}

/// An object that a Create or Copy function returned, which this program
/// releases.
fn owned(object: CFTypeRef) -> Option<CFType> {
    (!object.is_null()).then(|| unsafe { CFType::wrap_under_create_rule(object) })
}

/// An object that a container holds, kept for as long as the result lives.
fn owned_under_get_rule(object: *const c_void) -> Option<CFType> {
    (!object.is_null()).then(|| unsafe { CFType::wrap_under_get_rule(object) })
}

/// A string or a number as text; any other value as no text.
fn string(value: &CFType) -> String {
    if let Some(text) = value.downcast::<CFString>() {
        return text.to_string();
    }
    let Some(number) = value.downcast::<CFNumber>() else {
        return String::new();
    };
    match (number.to_i64(), number.to_f64()) {
        (Some(whole), _) => whole.to_string(),
        (None, Some(real)) => format!("{real:.2}"),
        (None, None) => String::new(),
    }
}

fn bounds_of(rect: CGRect) -> Bounds {
    Bounds {
        x: rect.origin.x.round() as i32,
        y: rect.origin.y.round() as i32,
        width: rect.size.width.round() as i32,
        height: rect.size.height.round() as i32,
    }
}

/// The rectangle of a display in the coordinates of the controls: points.
pub fn display_bounds(display: &crate::video::display::Display) -> Result<Bounds, String> {
    Ok(bounds_of(
        core_graphics::display::CGDisplay::new(display.id()).bounds(),
    ))
}
