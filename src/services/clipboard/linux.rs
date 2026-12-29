//! The concealed-content check on Linux. Password managers such as
//! KeePassXC offer the type `x-kde-passwordManagerHint` next to the text of
//! a secret, on X11 and on Wayland. On Wayland one request asks for that type
//! first and for text otherwise. On X11 the check reads the list of types,
//! arboard reads the text, and the X server tells if another program took the
//! clipboard over meanwhile.

use super::{text, Checked, CHANGED};
use crate::protocol::CLIPBOARD_MAX_TEXT;
use nix::poll::{PollFd, PollFlags, PollTimeout};
use std::{
    error::Error,
    io::Read,
    os::fd::AsFd as _,
    path::PathBuf,
    time::{Duration, Instant},
};
use wayland_client::{
    protocol::{wl_registry, wl_seat},
    Dispatch, QueueHandle,
};
use wl_clipboard_rs::{
    paste::{self, ClipboardType, Seat},
    utils,
};
use x11rb::{
    connection::Connection,
    protocol::{
        xfixes::{ConnectionExt as _, SelectionEventMask},
        xproto::{
            AtomEnum, ConnectionExt, CreateWindowAux, EventMask, GetPropertyReply, Property,
            WindowClass,
        },
        Event,
    },
    rust_connection::RustConnection,
    COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT, CURRENT_TIME, NONE,
};

const HINT: &str = "x-kde-passwordManagerHint";

/// How long the X11 clipboard owner has to answer a request.
const OWNER_TIMEOUT: Duration = Duration::from_millis(1000);

/// How long the Wayland clipboard's owner has to write the hint.
const HINT_TIMEOUT_MS: u8 = 100;

/// The most bytes that the Wayland read takes from the clipboard's owner:
/// the protocol's limit and one more character, so that the caller sees
/// that it cut the text.
const READ_LIMIT: usize = CLIPBOARD_MAX_TEXT + 4;

/// Reads from the backend that arboard uses, chosen as arboard chooses it:
/// Wayland data control when wl-clipboard-rs's check of the compositor
/// succeeds, and X11 (Xwayland on GNOME) when it fails, also for a
/// compositor without seats.
pub fn checked(clipboard: &mut arboard::Clipboard) -> Result<Checked, Box<dyn Error>> {
    if wayland() {
        return wayland_read();
    }
    x11_read(clipboard)
}

fn wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some() && utils::is_primary_selection_supported().is_ok()
}

/// arboard drops names it cannot decode. Read the whole list so that a
/// paste cannot succeed with a missing file.
pub fn file_list(_: &mut arboard::Clipboard) -> Option<Vec<PathBuf>> {
    let bytes = if wayland() {
        let seats = seats().ok()?;
        let mime = paste::MimeType::Specific(URI_LIST);
        let (pipe, _) =
            paste::get_contents(ClipboardType::Regular, chosen_seat(&seats).ok()?, mime).ok()?;
        let mut bytes = Vec::new();
        pipe.take(LIST_LIMIT + 1).read_to_end(&mut bytes).ok()?;
        bytes
    } else {
        x11_files()?
    };
    paths(&bytes)
}

const URI_LIST: &str = "text/uri-list";
// Up to 256 paths of 4096 bytes each, with each byte escaped.
const LIST_LIMIT: u64 = 256 * (3 * 4096 + 16);

fn paths(bytes: &[u8]) -> Option<Vec<PathBuf>> {
    if bytes.len() as u64 > LIST_LIMIT {
        return None;
    }
    std::str::from_utf8(bytes)
        .ok()?
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let path = line.strip_prefix("file://")?;
            if !path.starts_with('/') || path.contains(['?', '#']) {
                return None;
            }
            let name = percent_encoding::percent_decode_str(path)
                .decode_utf8()
                .ok()?;
            Some(PathBuf::from(name.as_ref()))
        })
        .collect()
}

fn x11_files() -> Option<Vec<u8>> {
    let selection = x11_request(URI_LIST.as_bytes()).ok()??;
    if !selection.owner_answered().ok()? {
        return None;
    }
    let conn = &selection.conn;
    let window = selection.window;
    let target = selection.target;
    let incr = conn.intern_atom(false, b"INCR").ok()?.reply().ok()?.atom;
    // Deleting the property as we read it tells the owner to send the
    // next part.
    let words = (LIST_LIMIT / 4) as u32;
    let read = || {
        conn.get_property(true, window, target, AtomEnum::ANY, 0, words)
            .ok()?
            .reply()
            .ok()
    };
    list_bytes(read()?, target, incr, || loop {
        let Event::PropertyNotify(event) = selection.event().ok()? else {
            continue;
        };
        if event.window == window && event.atom == target && event.state == Property::NEW_VALUE {
            return read();
        }
    })
}

/// An INCR announcement gives only a lower bound. Count the bytes as they
/// arrive and decode the list only after the empty final property.
fn list_bytes(
    first: GetPropertyReply,
    target: u32,
    incr: u32,
    mut next: impl FnMut() -> Option<GetPropertyReply>,
) -> Option<Vec<u8>> {
    let data = |part: GetPropertyReply| {
        (part.type_ == target && part.format == 8 && part.bytes_after == 0).then_some(part.value)
    };
    if first.type_ != incr {
        return data(first);
    }
    if first.format != 32 || first.bytes_after != 0 {
        return None;
    }
    let mut bytes = Vec::new();
    loop {
        let part = data(next()?)?;
        if part.is_empty() {
            return Some(bytes);
        }
        if (bytes.len() + part.len()) as u64 > LIST_LIMIT {
            return None;
        }
        bytes.extend(part);
    }
}

/// Whether the backend that arboard opens now has a primary selection.
/// arboard takes Wayland data control when the compositor has it, and
/// otherwise X11, which always has a primary selection. The check waits
/// for the compositor without a time limit, so only the clipboard worker
/// calls it.
pub fn primary_supported() -> bool {
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return true;
    }
    match utils::is_primary_selection_supported() {
        Ok(supported) => supported,
        // No data control, so arboard took X11.
        Err(utils::PrimarySelectionCheckError::MissingProtocol) => true,
        // Any other failure does not say which backend arboard took. A
        // wrong "yes" makes each paste fail, a wrong "no" only keeps the
        // KVM on its own paste shortcut.
        Err(_) => false,
    }
}

/// Reads the hint of one seat's clipboard, or its text when there is none.
fn wayland_read() -> Result<Checked, Box<dyn Error>> {
    let seats = seats()?;
    let seat = chosen_seat(&seats)?;
    let hint_or_text = paste::MimeType::TextWithPriority(HINT);
    match paste::get_contents(ClipboardType::Regular, seat, hint_or_text) {
        Ok((pipe, kind)) if kind == HINT => {
            // A write to a closed pipe can end the password manager, so it gets
            // a moment to write first. The mark is enough, whatever comes.
            let mut written = [PollFd::new(pipe.as_fd(), PollFlags::POLLIN)];
            let _ = nix::poll::poll(&mut written, HINT_TIMEOUT_MS);
            Ok(Checked::Secret)
        }
        Ok((pipe, _)) => Ok(Checked::Read(Some(read_text(pipe)?))),
        Err(paste::Error::ClipboardEmpty) => Ok(Checked::Nothing),
        Err(paste::Error::NoMimeType) => Ok(Checked::Read(None)),
        Err(err) => Err(err.into()),
    }
}

/// Reads the text that the clipboard's owner writes, up to `READ_LIMIT`
/// bytes. An owner can write without end.
fn read_text(pipe: impl Read) -> Result<String, Box<dyn Error>> {
    let mut bytes = Vec::new();
    pipe.take(READ_LIMIT as u64).read_to_end(&mut bytes)?;
    let cut = bytes.len() == READ_LIMIT;
    match String::from_utf8(bytes) {
        // The limit can fall inside the last character.
        Err(error) if cut && error.utf8_error().error_len().is_none() => {
            let end = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(end);
            Ok(String::from_utf8(bytes)?)
        }
        text => Ok(text?),
    }
}

/// The compositor's seats: how many there are, and the names of those that
/// sent one, sorted.
#[derive(Default)]
struct Seats {
    count: usize,
    names: Vec<String>,
}

/// The seat to check and read: none to name when there is one seat or
/// none, else the first name in sorted order, so that every request picks
/// the same seat. Several seats of which one has no name cannot be told
/// apart, which is an error.
fn chosen_seat(seats: &Seats) -> Result<Seat<'_>, Box<dyn Error>> {
    if seats.count <= 1 {
        return Ok(Seat::Unspecified);
    }
    if seats.names.len() < seats.count {
        return Err(format!(
            "{} seats, of which only {} have a name",
            seats.count,
            seats.names.len()
        )
        .into());
    }
    Ok(Seat::Specific(&seats.names[0]))
}

fn seats() -> Result<Seats, Box<dyn Error>> {
    let connection = wayland_client::Connection::connect_to_env()?;
    let mut queue = connection.new_event_queue();
    connection.display().get_registry(&queue.handle(), ());
    let mut seats = Seats::default();
    // The first round trip lists the globals, the second the seat names.
    queue.roundtrip(&mut seats)?;
    queue.roundtrip(&mut seats)?;
    seats.names.sort();
    Ok(seats)
}

impl Dispatch<wl_registry::WlRegistry, ()> for Seats {
    fn event(
        seats: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &wayland_client::Connection,
        queue: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == "wl_seat" {
                seats.count += 1;
                // Seats report their name from version 2 on.
                if version >= 2 {
                    registry.bind::<wl_seat::WlSeat, _, _>(name, 2, queue, ());
                }
            }
        }
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for Seats {
    fn event(
        seats: &mut Self,
        _: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &wayland_client::Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Name { name } = event {
            seats.names.push(name);
        }
    }
}

struct Selection {
    conn: RustConnection,
    window: u32,
    target: u32,
    deadline: Instant,
}

fn x11_request(target: &[u8]) -> Result<Option<Selection>, Box<dyn Error>> {
    let (conn, screen) = RustConnection::connect(None)?;
    let selection = conn.intern_atom(false, b"CLIPBOARD")?.reply()?.atom;
    let target = conn.intern_atom(false, target)?.reply()?.atom;
    let window = conn.generate_id()?;
    let root = conn.setup().roots[screen].root;
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        window,
        root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        COPY_FROM_PARENT,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )?;
    // Every program that copies something becomes the owner anew.
    conn.xfixes_query_version(5, 0)?.reply()?;
    let new_owner = SelectionEventMask::SET_SELECTION_OWNER;
    conn.xfixes_select_selection_input(window, selection, new_owner)?
        .check()?;
    if conn.get_selection_owner(selection)?.reply()?.owner == NONE {
        return Ok(None);
    }
    conn.convert_selection(window, selection, target, target, CURRENT_TIME)?;
    conn.flush()?;
    Ok(Some(Selection {
        conn,
        window,
        target,
        deadline: Instant::now() + OWNER_TIMEOUT,
    }))
}

/// Converts the CLIPBOARD selection to TARGETS, which yields the owner's
/// list of types as atoms, and lets arboard read the text when the hint is not
/// among them. A clipboard without an owner holds nothing.
fn x11_read(clipboard: &mut arboard::Clipboard) -> Result<Checked, Box<dyn Error>> {
    let Some(selection) = x11_request(b"TARGETS")? else {
        return Ok(Checked::Nothing);
    };
    let conn = &selection.conn;
    if !selection.owner_answered()? || lists_hint(conn, selection.window, selection.target)? {
        return Ok(Checked::Secret);
    }
    let text = text(clipboard)?;
    // The answer comes after each event that the server sent before it.
    conn.get_input_focus()?.reply()?;
    while let Some(event) = conn.poll_for_event()? {
        if matches!(event, Event::XfixesSelectionNotify(_)) {
            return Err(CHANGED.into());
        }
    }
    Ok(Checked::Read(text))
}

/// Whether the hint is in the list of types that the owner put on `window`, or
/// may be, as the list is not whole.
fn lists_hint(conn: &RustConnection, window: u32, targets: u32) -> Result<bool, Box<dyn Error>> {
    // The owner interns each type it lists, so a hint atom that does not
    // exist after the answer is not in the list.
    let hint = conn.intern_atom(true, HINT.as_bytes())?.reply()?.atom;
    let list = conn
        .get_property(true, window, targets, AtomEnum::ATOM, 0, 4096)?
        .reply()?;
    let whole = list.type_ == u32::from(AtomEnum::ATOM) && list.bytes_after == 0;
    let Some(mut atoms) = list.value32().filter(|_| whole) else {
        return Ok(true);
    };
    Ok(hint != NONE && atoms.any(|atom| atom == hint))
}

impl Selection {
    /// False when the owner refuses the requested format.
    fn owner_answered(&self) -> Result<bool, Box<dyn Error>> {
        loop {
            if let Event::SelectionNotify(event) = self.event()? {
                return Ok(event.property == self.target);
            }
        }
    }

    /// The initial answer and all parts of an incremental transfer share
    /// one deadline, even when the owner sends events without pause.
    fn event(&self) -> Result<Event, Box<dyn Error>> {
        let mut socket = [PollFd::new(self.conn.stream().as_fd(), PollFlags::POLLIN)];
        while let Some(left) = self.deadline.checked_duration_since(Instant::now()) {
            match self.conn.poll_for_event()? {
                Some(Event::XfixesSelectionNotify(_)) => return Err(CHANGED.into()),
                Some(event) => return Ok(event),
                None => {}
            }
            if nix::poll::poll(&mut socket, PollTimeout::try_from(left)?)? == 0 {
                break;
            }
        }
        Err("the clipboard owner did not answer".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seats(count: usize, names: &[&str]) -> Seats {
        Seats {
            count,
            names: names.iter().map(|name| name.to_string()).collect(),
        }
    }

    #[test]
    fn one_unreadable_uri_refuses_the_whole_selection() {
        let list = b"# files\r\nfile:///one%20page\r\nfile:///two\n";
        assert_eq!(
            paths(list).unwrap(),
            [PathBuf::from("/one page"), PathBuf::from("/two")]
        );
        assert_eq!(paths(b"file:///page\nfile:///%FF\n"), None);
        assert_eq!(paths(b"file:///page\nfile:///\xff\n"), None);
        assert_eq!(paths(b"file:///page\nother:///two\n"), None);
    }

    #[test]
    fn x11_needs_the_whole_list_even_when_it_arrives_in_parts() {
        let part = |bytes: &[u8]| GetPropertyReply {
            type_: 1,
            format: 8,
            value: bytes.to_vec(),
            ..Default::default()
        };
        let incremental = |parts: Vec<GetPropertyReply>| {
            let first = GetPropertyReply {
                type_: 2,
                format: 32,
                ..Default::default()
            };
            let mut parts = parts.into_iter();
            list_bytes(first, 1, 2, || parts.next())
        };

        let list = b"file:///one%20page\nfile:///two\n";
        assert_eq!(list_bytes(part(list), 1, 2, || None).unwrap(), list);
        let (start, end) = list.split_at(12);
        assert_eq!(
            incremental(vec![part(start), part(end), part(b"")]).unwrap(),
            list
        );
        assert!(incremental(vec![part(list)]).is_none());
        let partial = GetPropertyReply {
            bytes_after: 1,
            ..part(list)
        };
        assert!(incremental(vec![partial, part(b"")]).is_none());
        let full = part(&vec![0; LIST_LIMIT as usize]);
        assert!(incremental(vec![full, part(b"x"), part(b"")]).is_none());
    }

    #[test]
    fn the_read_stops_at_an_owner_that_writes_without_end() {
        let text = read_text(std::io::repeat(b'a')).unwrap();
        assert_eq!(text.len(), READ_LIMIT);
        let (_, truncated) = super::super::truncate(text);
        assert!(truncated);
    }

    #[test]
    fn the_read_limit_keeps_whole_characters() {
        // The limit falls inside a three-byte character.
        let long = format!("a{}", "\u{20ac}".repeat(READ_LIMIT));
        let text = read_text(long.as_bytes()).unwrap();
        assert_eq!(text.len(), READ_LIMIT - (READ_LIMIT - 1) % 3);
        assert!(long.starts_with(&text));
        assert!(text.len() > CLIPBOARD_MAX_TEXT);
    }

    #[test]
    fn text_below_the_limit_that_ends_inside_a_character_is_an_error() {
        assert!(read_text(b"cut \xe2\x82".as_slice()).is_err());
    }

    #[test]
    fn one_seat_needs_no_name() {
        assert_eq!(chosen_seat(&seats(1, &[])).unwrap(), Seat::Unspecified);
        assert_eq!(
            chosen_seat(&seats(1, &["seat0"])).unwrap(),
            Seat::Unspecified
        );
    }

    #[test]
    fn several_seats_use_the_first_name() {
        assert_eq!(
            chosen_seat(&seats(2, &["seat0", "seat1"])).unwrap(),
            Seat::Specific("seat0")
        );
    }

    #[test]
    fn several_seats_without_all_names_fail() {
        assert!(chosen_seat(&seats(2, &["seat1"])).is_err());
    }
}
