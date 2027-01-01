//! Input for Windows, which takes it from the programs of the user like that of a
//! keyboard and a mouse. Keys go by their scan code, which stands for their place,
//! so the layout of the desktop applies.
//!
//! While the window in front is one of a program that runs as an administrator,
//! Windows ignores all of it, wherever the pointer is. The viewer hears that. What
//! is released meanwhile is released once another window is in front. Before the lock
//! screen and a question for permission, Windows lets go of every key and button by
//! itself.
//!
//! Windows keeps down what a program holds that crashes. So the keeper of the service
//! (`supervisor::windows`) has the memory where the service writes down what it holds,
//! and the next one releases that.

use super::{
    key_map, Bounds, Device, MediaKey, Repeat, Session, Source, BUTTONS, FIRST_MODIFIER, LOOK,
};
use crate::supervisor::windows::{kept_memory, KEPT_BYTES};
use std::{
    error::Error,
    io, mem,
    sync::{
        atomic::{AtomicU8, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};
use windows::{
    core::Owned,
    Win32::{
        Foundation::{HANDLE, HWND},
        Security::{
            GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
            TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
        },
        System::Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        },
        UI::{
            Input::KeyboardAndMouse::{
                SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
                KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
                MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
                MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
                MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
                MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
                MOUSE_EVENT_FLAGS, VIRTUAL_KEY, VK_PAUSE,
            },
            WindowsAndMessaging::{
                GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId,
                SystemParametersInfoW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
                SM_YVIRTUALSCREEN, SPI_GETKEYBOARDDELAY, SPI_GETKEYBOARDSPEED,
                SYSTEM_PARAMETERS_INFO_ACTION, XBUTTON1, XBUTTON2,
            },
        },
    },
};

/// The USB usages of the keys that need more than a look into the table.
const NON_US_HASH: u8 = 0x32;
const PAUSE: u8 = 0x48;
const NUM_LOCK: u8 = 0x53;
const HANGUL: u8 = 0x90;
const HANJA: u8 = 0x91;
const ZENKAKU_HANKAKU: u8 = 0x94;
/// How many USB usages there are.
const USAGES: usize = 256;
/// The two bytes of a scan code in the table: this one stands before the code of
/// a key that came after the first keyboards.
const EXTENDED: u16 = 0xE000;

/// The buttons in the order of a pointer report: what presses one, what releases
/// it, and which of the two extra ones it is.
const BUTTON_EVENTS: [(MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS, u16); BUTTONS] = [
    (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
    (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
    (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
    (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON1),
    (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, XBUTTON2),
];

/// Serves the sessions one after the other. `Windows` outlives them, and the doors
/// that they came through.
pub fn run(sessions: mpsc::Receiver<Session>) {
    // SAFETY: this is a constant.
    let own = match rank(unsafe { GetCurrentProcess() }) {
        Ok(own) => own,
        // It could not tell what Windows ignores.
        Err(error) => return sessions.iter().for_each(|session| session.refuse(&error)),
    };
    let desk = Desk {
        own,
        front: HWND::default(),
        front_outranks: false,
    };
    let record = kept_memory().unwrap_or_else(|error| {
        eprintln!("direct: a key that is held when the service crashes stays held: {error}");
        Box::leak(Box::new([const { AtomicU8::new(0) }; KEPT_BYTES]))
    });
    serve(&mut Windows::new(Box::new(desk), record), &sessions);
}

fn serve(windows: &mut Windows, sessions: &mpsc::Receiver<Session>) {
    loop {
        let wait = if windows.clear() { Duration::MAX } else { LOOK };
        match sessions.recv_timeout(wait) {
            Ok(session) if session.abandoned() => {}
            // Also while something is owed: what waits for a viewer would be
            // entered later.
            Ok(session) => session.serve(&mut Injector::new(windows)),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    windows.clear();
}

/// What takes the input, which a test stands in for.
trait System {
    fn check_input(&mut self);
    fn takes_input(&self) -> bool;
    /// Hands this over. False when it refuses that.
    fn send(&mut self, event: INPUT) -> bool;
}

/// Windows with the programs of the user.
struct Desk {
    /// The rank of this program.
    own: u32,
    /// The window that was in front at the last look, and whether it is one of a
    /// program that ranks above this one. That stays, so each window is looked up
    /// once, and not for each event.
    front: HWND,
    front_outranks: bool,
}

impl System for Desk {
    /// Windows ignores what this program enters while such a window is in front, also
    /// for the other windows, but says that it took it. A window that comes to the
    /// front between this look and the event is missed.
    fn check_input(&mut self) {
        // SAFETY: this only looks up what is in front.
        let front = unsafe { GetForegroundWindow() };
        if front != self.front {
            self.front = front;
            self.front_outranks = outranks(front, self.own);
        }
    }

    fn takes_input(&self) -> bool {
        !self.front_outranks
    }

    fn send(&mut self, event: INPUT) -> bool {
        self.check_input();
        self.takes_input() && send(event)
    }
}

/// What the service holds down in Windows although its viewer released it. Every
/// event goes through here, so that none passes a release that Windows still owes.
struct Windows {
    system: Box<dyn System>,
    /// What Windows refused the release of, or the service before this one did not
    /// come to.
    owed: Vec<Held>,
    /// What is down, for the service after this one: a byte that is not zero for each.
    record: &'static Record,
    /// Whether Windows refused the last event.
    refused: bool,
}

type Record = [AtomicU8; KEPT_BYTES];

impl Windows {
    fn new(system: Box<dyn System>, record: &'static Record) -> Self {
        let is_down = |held: &Held| record[held.place()].load(Ordering::Relaxed) != 0;
        Self {
            system,
            owed: Held::all().filter(is_down).collect(),
            record,
            refused: false,
        }
    }

    /// Enters an event once nothing is owed. One that Windows refuses is lost,
    /// like one at a keyboard whose computer does not listen.
    fn enter(&mut self, event: INPUT) -> bool {
        self.clear() && self.takes(event)
    }

    /// Presses this once nothing is owed, and says whether Windows took it. Only then
    /// there is something to release.
    fn press(&mut self, held: Held) -> bool {
        if !self.clear() {
            return false;
        }
        // Comes first, or a crash right after the press would leave it down.
        self.write_down(held, true);
        let taken = self.takes(held.event(true));
        if !taken {
            self.write_down(held, false);
        }
        taken
    }

    fn release(&mut self, held: Held) {
        if self.takes(held.event(false)) {
            self.write_down(held, false);
        } else {
            self.owed.push(held);
        }
    }

    fn write_down(&self, held: Held, down: bool) {
        self.record[held.place()].store(down.into(), Ordering::Relaxed);
    }

    /// Releases what is owed, as far as Windows takes that. True once nothing is.
    fn clear(&mut self) -> bool {
        for held in mem::take(&mut self.owed) {
            self.release(held);
        }
        self.owed.is_empty()
    }

    /// Whether Windows takes this event.
    fn takes(&mut self, event: INPUT) -> bool {
        let taken = self.system.send(event);
        if !taken && !self.refused {
            eprintln!(
                "direct: Windows takes no input now, as while it asks for permission or a \
                 program that runs as an administrator is in front"
            );
        }
        self.refused = !taken;
        taken
    }
}

/// Hands one event to Windows. False when Windows refuses it.
fn send(event: INPUT) -> bool {
    // SAFETY: the size is that of the event.
    unsafe { SendInput(&[event], size_of::<INPUT>() as i32) == 1 }
}

/// Whether this window is one of a program that ranks above `own`, as that of an
/// administrator does.
fn outranks(window: HWND, own: u32) -> bool {
    let mut process = 0;
    // SAFETY: this only looks up whose window it is, if it is one.
    unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
    // Without a window, nothing stands in the way.
    if process == 0 {
        return false;
    }
    // SAFETY: the handle is closed once it was asked.
    let rank = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process) }
        .and_then(|process| rank(*unsafe { Owned::new(process) }));
    // Windows lets this look into the programs of its own user, whatever they rank.
    rank.map_or(true, |rank| rank > own)
}

/// The integrity level of a program, which Windows compares.
fn rank(process: HANDLE) -> windows::core::Result<u32> {
    // Enough for the label and the identifier behind it.
    let mut label = [0_u64; 16];
    // SAFETY: Windows writes the label into memory of this size, and the identifier
    // that the label points to is in it too.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
        let token = Owned::new(token);
        let (into, size) = (label.as_mut_ptr().cast(), size_of_val(&label) as u32);
        GetTokenInformation(*token, TokenIntegrityLevel, Some(into), size, &mut 0)?;
        let sid = (*label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
        let last = *GetSidSubAuthorityCount(sid) - 1;
        Ok(*GetSidSubAuthority(sid, last.into()))
    }
}

/// Moves the mouse by nothing, which turns a display on that is off. Windows does
/// that for input alone.
pub fn turn_display_on() {
    send(mouse(MOUSEINPUT {
        dwFlags: MOUSEEVENTF_MOVE,
        ..MOUSEINPUT::default()
    }));
}

/// How the keyboard is set, when a viewer comes. Windows repeats no key of a
/// program, so this does.
#[derive(Clone, Copy)]
struct Repeats {
    /// The seconds until a held key repeats, and then between two times.
    delay: f64,
    interval: f64,
}

impl Repeats {
    fn read() -> Self {
        // The settings of a new user, should Windows not tell.
        let delay = setting(SPI_GETKEYBOARDDELAY).unwrap_or(1);
        let speed = setting(SPI_GETKEYBOARDSPEED).unwrap_or(31);
        Self::from_settings(delay, speed)
    }

    /// The delay counts from 0 to 3, in steps of 250 ms from 250 ms on. The speed
    /// counts from 0 to 31, which is from 2.5 to 30 times a second.
    fn from_settings(delay: u32, speed: u32) -> Self {
        Self {
            delay: f64::from(delay.min(3) + 1) / 4.0,
            interval: 1.0 / (2.5 + f64::from(speed.min(31)) * 27.5 / 31.0),
        }
    }
}

fn setting(which: SYSTEM_PARAMETERS_INFO_ACTION) -> Option<u32> {
    let mut value = 0_u32;
    // SAFETY: both settings are a number of this size.
    let read = unsafe {
        SystemParametersInfoW(which, 0, Some((&raw mut value).cast()), Default::default())
    };
    read.ok().map(|()| value)
}

/// Enters the input of one viewer.
struct Injector<'a> {
    windows: &'a mut Windows,
    /// What Windows took the press of and the viewer holds.
    down: Vec<Held>,
    repeats: Repeats,
    /// The key that was pressed last, while it is down. The modifiers do not
    /// repeat.
    repeat: Option<Repeat<ScanCode>>,
    /// The display that the viewer sees.
    source: Option<Source>,
}

impl<'a> Injector<'a> {
    fn new(windows: &'a mut Windows) -> Self {
        Self {
            windows,
            down: Vec::new(),
            repeats: Repeats::read(),
            repeat: None,
            source: None,
        }
    }

    /// Presses this, and says whether Windows took it.
    fn press(&mut self, held: Held) -> bool {
        let taken = self.windows.press(held);
        if taken {
            self.down.push(held);
        }
        taken
    }

    fn release(&mut self, held: Held) {
        if let Some(at) = self.down.iter().position(|down| *down == held) {
            self.down.remove(at);
            self.windows.release(held);
        }
    }
}

/// What a viewer can hold down.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Held {
    Key(ScanCode),
    /// By its bit in a pointer report.
    Button(usize),
}

impl Held {
    fn all() -> impl Iterator<Item = Self> {
        let keys = (0..=u8::MAX).filter_map(ScanCode::new).map(Self::Key);
        let media = MediaKey::ALL.into_iter().filter_map(ScanCode::media);
        keys.chain((0..BUTTONS).map(Self::Button))
            .chain(media.map(Self::Key))
    }

    /// Its place in the record.
    fn place(self) -> usize {
        match self {
            Self::Key(code) => code.place,
            Self::Button(bit) => USAGES + bit,
        }
    }

    fn event(self, down: bool) -> INPUT {
        match self {
            Self::Key(code) => code.event(down),
            Self::Button(bit) => {
                let (press, release, extra) = BUTTON_EVENTS[bit];
                mouse(MOUSEINPUT {
                    mouseData: extra.into(),
                    dwFlags: if down { press } else { release },
                    ..MOUSEINPUT::default()
                })
            }
        }
    }
}

impl Device for Injector<'_> {
    fn show(&mut self, source: &Source) -> Result<(), Box<dyn Error>> {
        self.source = Some(source.clone());
        Ok(())
    }

    fn bounds(&mut self) -> Result<Option<Bounds>, Box<dyn Error>> {
        let source = self.source.as_ref().filter(|source| source.is_there());
        Ok(source.and_then(Source::bounds))
    }

    fn check_input(&mut self) {
        self.windows.system.check_input();
    }

    fn takes_input(&self) -> bool {
        self.windows.system.takes_input()
    }

    fn key(&mut self, usage: u8, down: bool) -> Result<(), Box<dyn Error>> {
        let Some(code) = ScanCode::new(usage) else {
            return Ok(());
        };
        // Backquote shares a scan code with Zenkaku/Hankaku, so the USB usage
        // decides which repeats.
        let repeats = usage < FIRST_MODIFIER && !matches!(usage, HANGUL | HANJA | ZENKAKU_HANKAKU);
        if !down {
            self.repeat = self.repeat.filter(|repeat| repeat.key != code);
            self.release(Held::Key(code));
        } else if self.press(Held::Key(code)) && repeats {
            self.repeat = Repeat::after(self.repeats.delay, code);
        }
        Ok(())
    }

    fn tap_media_key(&mut self, key: MediaKey) -> Result<(), Box<dyn Error>> {
        if let Some(code) = ScanCode::media(key) {
            let held = Held::Key(code);
            if self.windows.press(held) {
                self.windows.release(held);
            }
        }
        Ok(())
    }

    fn repeat_key(&mut self) -> Result<Option<Duration>, Box<dyn Error>> {
        match self.repeat {
            Some(Repeat { key, due }) if due <= Instant::now() => {
                self.windows.enter(key.event(true));
                self.repeat = Repeat::after(self.repeats.interval, key);
            }
            _ => {
                self.windows.clear();
            }
        }
        let retry = (!self.windows.owed.is_empty()).then_some(LOOK);
        let due = self.repeat.map(|repeat| repeat.due);
        let due = due.map(|due| due.saturating_duration_since(Instant::now()));
        Ok(due.into_iter().chain(retry).min())
    }

    fn point(&mut self, x: i32, y: i32) -> Result<bool, Box<dyn Error>> {
        // SAFETY: this only looks numbers up.
        let [left, top, width, height] = [
            SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
            SM_CXVIRTUALSCREEN,
            SM_CYVIRTUALSCREEN,
        ]
        .map(|which| unsafe { GetSystemMetrics(which) });
        if width == 0 || height == 0 {
            return Err(io::Error::other("Windows does not say how large the desktop is").into());
        }
        Ok(self.windows.enter(mouse(MOUSEINPUT {
            dx: across(x - left, width),
            dy: across(y - top, height),
            dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
            ..MOUSEINPUT::default()
        })))
    }

    fn move_by(&mut self, dx: i16, dy: i16) -> Result<bool, Box<dyn Error>> {
        if (dx, dy) == (0, 0) {
            self.check_input();
            return Ok(self.takes_input());
        }
        Ok(self.windows.enter(mouse(MOUSEINPUT {
            dx: dx.into(),
            dy: dy.into(),
            dwFlags: MOUSEEVENTF_MOVE,
            ..MOUSEINPUT::default()
        })))
    }

    fn button(&mut self, bit: usize, down: bool) -> Result<(), Box<dyn Error>> {
        if down {
            self.press(Held::Button(bit));
        } else {
            self.release(Held::Button(bit));
        }
        Ok(())
    }

    fn scroll(&mut self, up: i32, right: i32) -> Result<(), Box<dyn Error>> {
        for (turned, wheel) in [(up, MOUSEEVENTF_WHEEL), (right, MOUSEEVENTF_HWHEEL)] {
            if turned != 0 {
                self.windows.enter(mouse(MOUSEINPUT {
                    mouseData: turned.cast_unsigned(),
                    dwFlags: wheel,
                    ..MOUSEINPUT::default()
                }));
            }
        }
        Ok(())
    }
}

fn mouse(event: MOUSEINPUT) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: event },
    }
}

/// The middle of a pixel as Windows counts along the desktop, which it does in
/// 65,536 steps however many `pixels` there are.
fn across(at: i32, pixels: i32) -> i32 {
    let (at, pixels) = (i64::from(at), i64::from(pixels));
    ((at * 2 + 1) * 65_536 / (pixels * 2)) as i32
}

/// What a keyboard sends for a key.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ScanCode {
    /// Its place in the record of held inputs.
    place: usize,
    code: u16,
    /// The key itself, for the one whose scan code Windows takes from no program.
    key: VIRTUAL_KEY,
}

impl ScanCode {
    /// The key with this USB usage, if Windows has it.
    fn new(usage: u8) -> Option<Self> {
        let key = if usage == PAUSE {
            VK_PAUSE
        } else {
            VIRTUAL_KEY::default()
        };
        let code = match usage {
            // The table has none.
            NON_US_HASH => 0x2B,
            // The table has what an application sees, with these two the other way
            // round.
            NUM_LOCK => 0x45,
            // Windows has only that of F24 for it, which switches nothing. The key left
            // of 1 is the same one on most Japanese keyboards.
            ZENKAKU_HANKAKU => 0x29,
            _ => key_map(usage)?.win,
        };
        (code != 0).then_some(Self {
            place: usage.into(),
            code,
            key,
        })
    }

    fn media(media: MediaKey) -> Option<Self> {
        let code = media.key_map()?.win;
        // Windows assigns scan codes to playback keys, but none to display brightness.
        (code != 0).then_some(Self {
            place: USAGES + BUTTONS + usize::from(media as u16),
            code,
            key: VIRTUAL_KEY::default(),
        })
    }

    fn event(self, down: bool) -> INPUT {
        let mut flags = KEYBD_EVENT_FLAGS::default();
        if self.key == VIRTUAL_KEY::default() {
            flags |= KEYEVENTF_SCANCODE;
        }
        if self.code & 0xFF00 == EXTENDED {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if !down {
            flags |= KEYEVENTF_KEYUP;
        }
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: self.key,
                    wScan: self.code & 0xFF,
                    dwFlags: flags,
                    ..KEYBDINPUT::default()
                },
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{tests::waker, Input, KEYPRESS_REPORT};
    use super::*;
    use std::{
        sync::{Arc, Mutex},
        thread,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        MapVirtualKeyW, MAPVK_VSC_TO_VK_EX, VK_APPS, VK_LWIN, VK_NUMLOCK, VK_RCONTROL, VK_RIGHT,
        VK_SNAPSHOT,
    };

    const A: u8 = 0x04;
    const SHIFT: u8 = 0xE1;

    /// Stands in for Windows and for the keeper of the service, and tells what was
    /// tried from what it took.
    #[derive(Clone)]
    struct Fake {
        state: Arc<Mutex<State>>,
        record: &'static Record,
    }

    impl Default for Fake {
        fn default() -> Self {
            Self {
                state: Arc::default(),
                record: Box::leak(Box::new([const { AtomicU8::new(0) }; KEPT_BYTES])),
            }
        }
    }

    #[derive(Default)]
    struct State {
        refuses: Refuses,
        tried: Vec<&'static str>,
        took: Vec<&'static str>,
    }

    #[derive(Clone, Copy, Default, PartialEq)]
    enum Refuses {
        #[default]
        Nothing,
        /// An event that wrongly passes a release would be taken.
        Releases,
        Everything,
        /// Only the next event.
        Once,
    }

    impl System for Fake {
        fn check_input(&mut self) {}

        fn takes_input(&self) -> bool {
            self.state.lock().unwrap().refuses != Refuses::Everything
        }

        fn send(&mut self, event: INPUT) -> bool {
            let mut state = self.state.lock().unwrap();
            let event = name(event);
            let refused = match state.refuses {
                Refuses::Nothing => false,
                Refuses::Releases => event.starts_with('-'),
                Refuses::Everything => true,
                Refuses::Once => {
                    state.refuses = Refuses::Nothing;
                    true
                }
            };
            state.tried.push(event);
            if !refused {
                state.took.push(event);
            }
            !refused
        }
    }

    impl Fake {
        fn windows(&self) -> Windows {
            Windows::new(Box::new(self.clone()), self.record)
        }

        fn refuses(&self, what: Refuses) {
            self.state.lock().unwrap().refuses = what;
        }

        /// What was tried since the last time.
        fn tried(&self) -> String {
            mem::take(&mut self.state.lock().unwrap().tried).join(" ")
        }

        fn took(&self) -> String {
            self.state.lock().unwrap().took.join(" ")
        }

        fn wait(&self, right: impl Fn(&State) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !right(&self.state.lock().unwrap()) {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn name(event: INPUT) -> &'static str {
        if event.r#type == INPUT_KEYBOARD {
            // SAFETY: this is the event of a key.
            let key = unsafe { event.Anonymous.ki };
            return match (key.wScan, key.dwFlags.contains(KEYEVENTF_KEYUP)) {
                (0x1E, false) => "+a",
                (0x1E, true) => "-a",
                (0x2A, false) => "+shift",
                (0x2A, true) => "-shift",
                (0x22, false) => "+play",
                (0x22, true) => "-play",
                _ => "another key",
            };
        }
        // SAFETY: this is an event of the mouse.
        match unsafe { event.Anonymous.mi.dwFlags } {
            MOUSEEVENTF_LEFTDOWN => "+left",
            MOUSEEVENTF_LEFTUP => "-left",
            MOUSEEVENTF_WHEEL | MOUSEEVENTF_HWHEEL => "wheel",
            _ => "move",
        }
    }

    /// Repeats a key after a quarter of a second, however the computer is set.
    fn viewer(windows: &mut Windows) -> Injector<'_> {
        Injector {
            repeats: Repeats::from_settings(0, 31),
            ..Injector::new(windows)
        }
    }

    #[test]
    fn a_program_ranks_as_windows_has_it() {
        // SAFETY: this is a constant.
        let own = rank(unsafe { GetCurrentProcess() }).unwrap();
        // That of a user is 0x2000, and that of an administrator 0x3000.
        assert!([0x2000, 0x3000].contains(&own), "{own:#x}");
        // SAFETY: this only looks up what is in front.
        assert!(!outranks(unsafe { GetForegroundWindow() }, u32::MAX));
    }

    #[test]
    fn what_windows_owes_comes_up_without_a_viewer() {
        let fake = Fake::default();
        let (_poll, waker) = waker();
        let (sessions, served) = mpsc::channel();
        thread::scope(|scope| {
            let there = fake.clone();
            scope.spawn(move || serve(&mut there.windows(), &served));
            let (viewer, session) = Input::new(waker);
            sessions.send(session).unwrap();
            viewer.enter(vec![KEYPRESS_REPORT, SHIFT, 1]);
            fake.wait(|state| state.took == ["+shift"]);
            fake.refuses(Refuses::Everything);
            drop(viewer);
            fake.wait(|state| state.tried.contains(&"-shift"));
            fake.refuses(Refuses::Nothing);
            fake.wait(|state| state.took == ["+shift", "-shift"]);
            drop(sessions);
        });
    }

    #[test]
    fn the_next_service_releases_what_a_crash_left_down_and_nothing_else() {
        let fake = Fake::default();
        let [shift, a] = [SHIFT, A].map(|usage| Held::Key(ScanCode::new(usage).unwrap()));
        let mut windows = fake.windows();
        windows.press(shift);
        windows.press(a);
        windows.press(Held::Button(0));
        windows.press(Held::Key(ScanCode::media(MediaKey::PlayPause).unwrap()));
        windows.release(shift);
        fake.refuses(Refuses::Everything);
        windows.press(shift);
        drop(windows);

        // The next one crashes too, before Windows takes anything again.
        assert!(!fake.windows().clear());
        fake.refuses(Refuses::Nothing);
        fake.tried();
        assert!(fake.windows().clear());
        assert_eq!(fake.tried(), "-a -left -play");
        assert!(fake.windows().clear());
        assert_eq!(fake.tried(), "");
    }

    #[test]
    fn a_media_tap_leaves_a_refused_release_to_retry() {
        let fake = Fake::default();
        let mut windows = fake.windows();
        fake.refuses(Refuses::Releases);
        viewer(&mut windows)
            .tap_media_key(MediaKey::PlayPause)
            .unwrap();
        assert_eq!(fake.tried(), "+play -play");
        assert_eq!(fake.took(), "+play");
        fake.refuses(Refuses::Nothing);
        assert!(windows.clear());
        assert_eq!(fake.took(), "+play -play");
    }

    #[test]
    fn what_windows_owes_gets_a_last_try_at_the_end() {
        let fake = Fake::default();
        let mut windows = fake.windows();
        viewer(&mut windows).key(SHIFT, true).unwrap();
        windows.owed.push(Held::Key(ScanCode::new(SHIFT).unwrap()));
        let (sessions, served) = mpsc::channel();
        drop(sessions);
        fake.refuses(Refuses::Once);
        serve(&mut windows, &served);
        assert_eq!(fake.tried(), "+shift -shift -shift");
        assert_eq!(fake.took(), "+shift -shift");
    }

    #[test]
    fn nothing_passes_a_release_that_is_owed() {
        let fake = Fake::default();
        let mut windows = fake.windows();
        let mut first = viewer(&mut windows);
        first.key(SHIFT, true).unwrap();
        first.key(A, true).unwrap();
        fake.refuses(Refuses::Releases);
        first.key(SHIFT, false).unwrap();
        fake.tried();
        // The repeat of a key that is still down.
        thread::sleep(Duration::from_millis(260));
        first.repeat_key().unwrap();
        assert_eq!(fake.tried(), "-shift");
        first.key(A, false).unwrap();
        fake.tried();

        let mut second = viewer(&mut windows);
        let actions: [fn(&mut Injector); 5] = [
            |viewer| viewer.key(A, true).unwrap(),
            |viewer| viewer.button(0, true).unwrap(),
            |viewer| assert!(viewer.point(5, 5).is_ok()),
            |viewer| viewer.turn_wheel(1, 0).unwrap(),
            |viewer| viewer.turn_wheel(0, 1).unwrap(),
        ];
        for action in actions {
            action(&mut second);
            assert_eq!(fake.tried(), "-shift -a");
        }
        fake.refuses(Refuses::Nothing);
        second.point(5, 5).unwrap();
        assert_eq!(fake.tried(), "-shift -a move");
    }

    #[test]
    fn a_viewer_does_not_inherit_the_key_of_the_one_before() {
        let fake = Fake::default();
        let mut windows = fake.windows();
        let mut first = viewer(&mut windows);
        first.key(SHIFT, true).unwrap();
        fake.refuses(Refuses::Everything);
        first.key(SHIFT, false).unwrap();
        let mut second = viewer(&mut windows);
        second.key(SHIFT, true).unwrap();
        fake.refuses(Refuses::Nothing);
        second.repeat_key().unwrap();
        assert_eq!(fake.took(), "+shift -shift");
        second.key(SHIFT, false).unwrap();
        assert_eq!(fake.took(), "+shift -shift");
        second.key(SHIFT, true).unwrap();
        assert_eq!(fake.took(), "+shift -shift +shift");
    }

    #[test]
    fn a_press_that_windows_refuses_stays_lost() {
        let fake = Fake::default();
        let mut windows = fake.windows();
        let mut viewer = viewer(&mut windows);
        fake.refuses(Refuses::Everything);
        viewer.key(A, true).unwrap();
        viewer.button(0, true).unwrap();
        fake.refuses(Refuses::Nothing);
        assert_eq!(viewer.repeat_key().unwrap(), None);
        viewer.key(A, false).unwrap();
        viewer.button(0, false).unwrap();
        assert_eq!(fake.took(), "");
    }

    #[test]
    fn a_key_that_is_let_go_repeats_no_more() {
        let fake = Fake::default();
        let mut windows = fake.windows();
        let mut viewer = viewer(&mut windows);
        viewer.key(A, true).unwrap();
        fake.refuses(Refuses::Releases);
        viewer.key(A, false).unwrap();
        for _ in 0..2 {
            let wait = viewer.repeat_key().unwrap();
            assert_eq!(wait, Some(LOOK));
            thread::sleep(LOOK);
        }
        fake.refuses(Refuses::Nothing);
        assert_eq!(viewer.repeat_key().unwrap(), None);
        assert_eq!(fake.took(), "+a -a");
    }

    #[test]
    fn the_language_keys_switch_once_but_backquote_repeats() {
        let fake = Fake::default();
        let mut windows = fake.windows();
        let mut viewer = viewer(&mut windows);
        for key in [HANGUL, HANJA, ZENKAKU_HANKAKU] {
            viewer.key(key, true).unwrap();
            assert_eq!(viewer.repeat_key().unwrap(), None);
            viewer.key(key, false).unwrap();
        }
        let backquote = 0x35;
        viewer.key(backquote, true).unwrap();
        assert!(viewer.repeat_key().unwrap().is_some());
    }

    #[test]
    fn a_held_key_repeats_and_a_modifier_does_not() {
        let fake = Fake::default();
        let mut windows = fake.windows();
        let mut viewer = viewer(&mut windows);
        viewer.key(SHIFT, true).unwrap();
        assert_eq!(viewer.repeat_key().unwrap(), None);
        let pressed = Instant::now();
        viewer.key(A, true).unwrap();
        let delay = Duration::from_millis(250);
        let due = viewer.repeat.unwrap().due;
        assert!((pressed + delay..=Instant::now() + delay).contains(&due));
        // Before its time
        viewer.repeat.as_mut().unwrap().due += Duration::from_secs(3_600);
        assert!(viewer.repeat_key().unwrap() > Some(delay));
        assert_eq!(fake.took(), "+shift +a");
        // At its time
        viewer.repeat.as_mut().unwrap().due = Instant::now();
        let wait = viewer.repeat_key().unwrap().unwrap();
        assert!(wait <= Duration::from_millis(34));
        assert_eq!(fake.took(), "+shift +a +a");
        // Another key that comes up leaves it down.
        viewer.key(SHIFT, false).unwrap();
        assert!(viewer.repeat.is_some());
        viewer.key(A, false).unwrap();
        assert_eq!(viewer.repeat_key().unwrap(), None);
        assert_eq!(fake.took(), "+shift +a +a -shift -a");
    }

    #[test]
    fn the_keyboard_repeats_as_it_is_set() {
        let slow = Repeats::from_settings(3, 0);
        assert_eq!((slow.delay, slow.interval), (1.0, 0.4));
        let fast = Repeats::from_settings(0, 31);
        assert_eq!((fast.delay, fast.interval), (0.25, 1.0 / 30.0));
    }

    #[test]
    fn a_pixel_stays_the_same_pixel() {
        for pixels in [800, 1366, 1920, 3840, 9_600] {
            for at in [0, 1, 2, pixels / 3, pixels - 2, pixels - 1] {
                let steps = across(at, pixels);
                assert!((0..65_536).contains(&steps));
                // As Windows turns it back.
                let pixel = i64::from(steps) * i64::from(pixels) / 65_536;
                assert_eq!(pixel, i64::from(at));
            }
        }
    }

    #[test]
    fn the_keys_are_those_of_windows() {
        for (usage, key) in [
            (0x46, VK_SNAPSHOT),
            (0x4F, VK_RIGHT),
            (0x53, VK_NUMLOCK),
            (0x65, VK_APPS),
            (0xE3, VK_LWIN),
            (0xE4, VK_RCONTROL),
        ] {
            let code = ScanCode::new(usage).unwrap().code;
            // SAFETY: this only looks a number up.
            let found = unsafe { MapVirtualKeyW(code.into(), MAPVK_VSC_TO_VK_EX) };
            assert_eq!(found, u32::from(key.0), "usage {usage:#x}");
        }
        assert_eq!(ScanCode::new(PAUSE).unwrap().key, VK_PAUSE);
        // What these two type depends on the layout.
        assert_eq!(ScanCode::new(NON_US_HASH).unwrap().code, 0x2B);
        assert_eq!(ScanCode::new(0x64).unwrap().code, 0x56);
        // A Korean layout makes one press of Hangul and Hanja of these two, and a
        // Japanese one turns the input method on and off.
        assert_eq!(ScanCode::new(HANGUL).unwrap().code, 0x72);
        assert_eq!(ScanCode::new(HANJA).unwrap().code, 0x71);
        assert_eq!(ScanCode::new(ZENKAKU_HANKAKU).unwrap().code, 0x29);
    }
}
