//! Reads the complete file selection on Wayland or X11.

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

/// How long the X11 clipboard owner has to answer a request.
const OWNER_TIMEOUT: Duration = Duration::from_millis(1000);

fn wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some() && utils::is_primary_selection_supported().is_ok()
}

/// arboard drops names it cannot decode. Read the whole list so that a
/// paste cannot succeed with a missing file.
pub fn file_list() -> Option<Vec<PathBuf>> {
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
    let selection = x11_request().ok()??;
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

fn x11_request() -> Result<Option<Selection>, Box<dyn Error>> {
    let (conn, screen) = RustConnection::connect(None)?;
    let selection = conn.intern_atom(false, b"CLIPBOARD")?.reply()?.atom;
    let target = conn.intern_atom(false, URI_LIST.as_bytes())?.reply()?.atom;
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
                Some(Event::XfixesSelectionNotify(_)) => {
                    return Err("another program changed the clipboard meanwhile".into())
                }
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
