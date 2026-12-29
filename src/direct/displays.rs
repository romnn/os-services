//! The displays offered to one viewer and the one it wants to see. Listing
//! displays can take longer than a frame, so it runs off the network and
//! capture threads.

use super::video::Video;
use crate::video::display::{find, Display};
use mio::Waker;
use serde::Serialize;
use std::{collections::HashMap, io, sync::mpsc, time::Duration};

/// How often to check for other monitors while the picture stays on one.
const PERIOD: Duration = Duration::from_secs(5);

/// The network's end for one viewer that can choose. The thread stops looking once it is
/// dropped.
pub struct Displays {
    looks: mpsc::SyncSender<()>,
    lists: mpsc::Receiver<Vec<Listed>>,
    offered: Option<Vec<Listed>>,
    /// Zero asks only for the list and leaves the running capture alone.
    number: u32,
    /// The saved ID can differ from the current one after a change of connector.
    wanted: Option<String>,
    failed: bool,
}

/// The thread's end.
pub struct Session {
    pub(super) looks: mpsc::Receiver<()>,
    pub(super) lists: mpsc::Sender<Vec<Listed>>,
}

/// A display that can be shown.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Listed {
    pub id: String,
    /// What a user calls it, unlike any other one here.
    pub name: String,
    /// In pixels. The pictures can be smaller.
    pub width: usize,
    pub height: usize,
}

/// A display as the viewer hears of it.
#[derive(Debug, PartialEq, Serialize)]
pub struct Offered<'a> {
    #[serde(flatten)]
    display: &'a Listed,
    shown: bool,
    /// Whether it is the one that the viewer asked for, also at another connector.
    wanted: bool,
    failed: bool,
}

impl Displays {
    /// None when the thread is gone, and then there is no choice.
    pub fn open(sessions: &mpsc::Sender<Session>) -> Option<Self> {
        let (looks, asked) = mpsc::sync_channel(1);
        let (sender, lists) = mpsc::channel();
        let session = Session {
            looks: asked,
            lists: sender,
        };
        sessions.send(session).ok()?;
        let displays = Self {
            looks,
            lists,
            offered: None,
            number: 0,
            wanted: None,
            failed: false,
        };
        displays.look();
        Some(displays)
    }

    /// Retries can arrive after another choice or a capture failure.
    pub fn want(&mut self, number: u32, id: Option<String>) -> bool {
        if number <= self.number {
            return false;
        }
        self.number = number;
        self.wanted = id;
        self.failed = false;
        self.look();
        true
    }

    /// Wait for the first list before assigning a number to a fallback picture.
    pub fn apply(&self, video: &Video) {
        if self.number != 0 && self.offered.is_some() {
            video.choose(self.number, self.target());
        }
    }

    pub fn fail(&mut self, number: u32) {
        if self.number == number {
            self.failed = true;
        }
    }

    /// Has the thread look at once, as when another display is shown.
    pub fn look(&self) {
        // One pending look covers all the changes since the last one.
        let _ = self.looks.try_send(());
    }

    /// Takes the newest list and tells whether the viewer needs an update.
    pub fn next(&mut self, video: &Video) -> bool {
        let Some(list) = self.lists.try_iter().last() else {
            return false;
        };
        let changed = self.offered.as_ref() != Some(&list);
        self.offered = Some(list);
        // A monitor can disappear while the capture opens and come back
        // before this list changes. The capture knows which one it got.
        self.apply(video);
        changed
    }

    /// The current ID of the requested display, if it is connected.
    fn target(&self) -> Option<&str> {
        let ids = self
            .offered
            .as_ref()?
            .iter()
            .map(|display| display.id.as_str());
        find(ids, self.wanted.as_deref()?)
    }

    /// All of them, of which the pictures show the one with the ID `shown`.
    pub fn offered(&self, shown: Option<&str>) -> Vec<Offered<'_>> {
        let target = self.target();
        self.offered
            .iter()
            .flatten()
            .map(|display| {
                let id = Some(display.id.as_str());
                let wanted = id == target;
                Offered {
                    display,
                    shown: id == shown,
                    wanted,
                    failed: self.failed && wanted,
                }
            })
            .collect()
    }
}

pub fn start<'a>(scope: &'a std::thread::Scope<'a, '_>, waker: &'a Waker) -> mpsc::Sender<Session> {
    let (sessions, choosers) = mpsc::channel::<Session>();
    scope.spawn(move || {
        for session in choosers {
            session.serve(waker);
        }
    });
    sessions
}

impl Session {
    /// Keep the last list while the system cannot answer.
    fn serve(&self, waker: &Waker) {
        while self.looks.recv_timeout(PERIOD) != Err(mpsc::RecvTimeoutError::Disconnected) {
            if let Ok(now) = list() {
                if self.lists.send(now).is_err() {
                    break;
                }
                let _ = waker.wake();
            }
        }
    }
}

/// The displays that have a picture of their own.
fn list() -> io::Result<Vec<Listed>> {
    #[cfg(target_os = "linux")]
    let displays = {
        let (displays, failure) = Display::on_desktop(|_| true);
        if let Some(error) = failure.filter(|_| displays.is_empty()) {
            return Err(io::Error::other(error));
        }
        displays
    };
    #[cfg(not(target_os = "linux"))]
    let displays = Display::all()?;
    let shown = displays.into_iter().filter(Display::is_online);
    #[cfg(target_os = "macos")]
    let shown = shown.filter(|display| !display.is_mirror());
    let listed = shown.filter_map(|display| {
        Some(Listed {
            id: display.monitor_id()?,
            name: display.title(),
            width: display.width(),
            height: display.height(),
        })
    });
    Ok(told_apart(listed.collect()))
}

/// Numbers those that have the same name.
fn told_apart(mut displays: Vec<Listed>) -> Vec<Listed> {
    let mut same = HashMap::<_, usize>::new();
    for display in &displays {
        *same.entry(display.name.clone()).or_default() += 1;
    }
    same.retain(|_, count| *count > 1);
    for display in displays.iter_mut().rev() {
        if let Some(number) = same.get_mut(&display.name) {
            display.name = format!("{} ({number})", display.name);
            *number -= 1;
        }
    }
    displays
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn listed(id: &str) -> Listed {
        Listed {
            id: id.into(),
            name: format!("Monitor {id}"),
            width: 1920,
            height: 1080,
        }
    }

    fn displays() -> (Displays, Session, Video) {
        let (sessions, opened) = mpsc::channel();
        let displays = Displays::open(&sessions).unwrap();
        let (video, _) = Video::new(
            vec![],
            #[cfg(target_os = "macos")]
            Default::default(),
        );
        (displays, opened.recv().unwrap(), video)
    }

    #[test]
    fn the_display_that_the_viewer_wants_is_shown_whenever_it_is_there() {
        let (mut displays, session, video) = displays();
        let (office, studio) = (listed("office@DP-1"), listed("studio@DP-2"));
        displays.want(1, Some("studio@DP-2".into()));
        assert_eq!(displays.target(), None);
        for (there, target) in [
            (vec![office.clone(), studio], Some("studio@DP-2")),
            (vec![office.clone()], None),
            // It came back at another connector.
            (vec![office, listed("studio@DP-3")], Some("studio@DP-3")),
        ] {
            session.lists.send(there).unwrap();
            assert!(displays.next(&video));
            assert_eq!(displays.target(), target);
        }
        assert!(!displays.next(&video));
        let offered = displays.offered(Some("office@DP-1"));
        let marks = offered.iter().map(|one| (one.shown, one.wanted));
        assert_eq!(marks.collect::<Vec<_>>(), [(true, false), (false, true)]);
    }

    #[test]
    fn a_display_that_failed_says_so_until_the_next_choice() {
        let (mut displays, session, video) = displays();
        session.lists.send(vec![listed("office")]).unwrap();
        displays.next(&video);
        displays.want(1, Some("office".into()));
        displays.fail(1);
        assert!(!displays.want(1, Some("office".into())));
        assert!(displays.offered(None)[0].failed);
        displays.want(2, Some("office".into()));
        displays.fail(1);
        assert!(!displays.offered(None)[0].failed);
    }

    #[test]
    fn equal_monitors_have_numbers() {
        let named = |name: &str| Listed {
            name: name.into(),
            ..listed("")
        };
        let displays = ["DELL U2415", "Built-in display", "DELL U2415"].map(named);
        let names = told_apart(displays.into()).into_iter();
        let names: Vec<_> = names.map(|display| display.name).collect();
        assert_eq!(
            names,
            ["DELL U2415 (1)", "Built-in display", "DELL U2415 (2)"]
        );
    }

    #[test]
    fn only_a_changed_list_reaches_the_viewer() {
        let (mut displays, session, video) = displays();
        displays.look();
        displays.look();
        session.looks.try_recv().unwrap();
        assert!(session.looks.try_recv().is_err());

        // An empty first list still settles a pending choice.
        for (now, changed) in [
            (vec![], true),
            (vec![listed("office")], true),
            (vec![listed("office")], false),
            (vec![], true),
        ] {
            session.lists.send(now).unwrap();
            assert_eq!(displays.next(&video), changed);
        }
    }
}
