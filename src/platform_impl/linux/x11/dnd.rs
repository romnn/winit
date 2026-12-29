use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use fluent_uri::Uri;
use x11_dl::xlib::{XClientMessageEvent, XSelectionEvent};
use x11rb::protocol::xproto::{self, ConnectionExt, Window};

use super::atoms::*;
use super::{mkwid, CookieResultExt, X11Error, XConnection};
use crate::event::{DropEntry, DropEvent, Event, WindowEvent};

const SELECTION_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Drag {
    source: Window,
    target: Window,
}

#[derive(Debug, PartialEq, Eq)]
struct Finished {
    drag: Drag,
    accepted: bool,
}

enum Selection {
    Offered { version: u8 },
    Pending { requestor: Window, deadline: Instant },
    Ready { requestor: Window, entries: Option<Vec<DropEntry>> },
}

struct Hover {
    drag: Drag,
    selection: Selection,
}

#[derive(Default)]
pub struct Dnd {
    hover: Option<Hover>,
    // A new drag can start before the previous source answers ConvertSelection.
    drops: HashMap<Window, (Drag, Instant)>,
}

impl Dnd {
    pub fn client_message<T: 'static>(
        &mut self,
        xconn: &XConnection,
        event: &XClientMessageEvent,
        mut emit: impl FnMut(Event<T>),
    ) {
        let atoms = xconn.atoms();
        let message = event.message_type as xproto::Atom;
        let drag =
            Drag { source: event.data.get_long(0) as Window, target: event.window as Window };
        if message == atoms[XdndEnter] {
            let flags = event.data.get_long(1) as u32;
            let offered = if flags & 1 == 0 {
                event.data.as_longs()[2..].iter().any(|&atom| atom as u32 == atoms[TextUriList])
            } else {
                xconn
                    .get_property::<xproto::Atom>(
                        drag.source,
                        atoms[XdndTypeList],
                        xproto::AtomEnum::ATOM.into(),
                    )
                    .is_ok_and(|types| types.contains(&atoms[TextUriList]))
            };
            let version = (flags >> 24) as u8;
            self.replace_hover(
                xconn,
                offered.then_some(Hover { drag, selection: Selection::Offered { version } }),
            );
        } else if message == atoms[XdndPosition] {
            let accepted = self.position(drag, |version| {
                let time =
                    if version == 0 { x11rb::CURRENT_TIME } else { event.data.get_long(3) as u32 };
                xconn.set_timestamp(time);
                drag.request_selection(xconn, time).ok()
            });
            let action = if accepted { atoms[XdndActionPrivate] } else { x11rb::NONE };
            xconn
                .send_client_msg(drag.source, drag.source, atoms[XdndStatus], None, [
                    drag.target,
                    u32::from(accepted),
                    0,
                    0,
                    action,
                ])
                .expect_then_ignore_error("Failed to send XdndStatus");
        } else if message == atoms[XdndDrop] {
            if let Some(finished) = self.dropped(drag, emit) {
                finished.send(xconn);
            }
        } else if message == atoms[XdndLeave]
            && self.hover.as_ref().is_some_and(|hover| hover.drag == drag)
        {
            self.replace_hover(xconn, None);
            emit(Event::WindowEvent {
                window_id: mkwid(drag.target),
                event: WindowEvent::HoveredFileCancelled,
            });
        }
    }

    fn replace_hover(&mut self, xconn: &XConnection, hover: Option<Hover>) {
        let previous = std::mem::replace(&mut self.hover, hover);
        if let Some(Hover { selection: Selection::Pending { requestor, .. }, .. }) = previous {
            xconn
                .xcb_connection()
                .destroy_window(requestor)
                .expect_then_ignore_error("Failed to destroy selection requestor");
        }
    }

    fn position(&mut self, drag: Drag, request: impl FnOnce(u8) -> Option<Window>) -> bool {
        let Some(hover) = self.hover.as_mut().filter(|hover| hover.drag == drag) else {
            return false;
        };
        // Only the first position requests the files and produces hover events.
        if let Selection::Offered { version } = hover.selection {
            hover.selection = match request(version) {
                Some(requestor) => Selection::Pending {
                    requestor,
                    deadline: Instant::now() + SELECTION_TIMEOUT,
                },
                None => Selection::Ready { requestor: x11rb::NONE, entries: None },
            };
        }
        true
    }

    fn dropped<T: 'static>(
        &mut self,
        drag: Drag,
        mut emit: impl FnMut(Event<T>),
    ) -> Option<Finished> {
        if !self.hover.as_ref().is_some_and(|hover| hover.drag == drag) {
            return Some(Finished { drag, accepted: false });
        }
        let selection = self.hover.take()?.selection;
        let id = match selection {
            Selection::Pending { requestor, .. } | Selection::Ready { requestor, .. } => requestor,
            Selection::Offered { .. } => x11rb::NONE,
        };
        emit(Event::FileDrop { window_id: mkwid(drag.target), event: DropEvent::Began(id) });
        let entries = match selection {
            Selection::Pending { deadline, .. } => {
                self.drops.insert(id, (drag, deadline));
                return None;
            },
            Selection::Ready { entries, .. } => entries,
            Selection::Offered { .. } => None,
        };
        Some(drag.deliver(id, entries, emit))
    }

    pub fn selection_notify<T: 'static>(
        &mut self,
        xconn: &XConnection,
        event: &XSelectionEvent,
        emit: impl FnMut(Event<T>),
    ) {
        let atoms = xconn.atoms();
        let property = event.property as xproto::Atom;
        if event.selection as xproto::Atom != atoms[XdndSelection]
            || event.target as xproto::Atom != atoms[TextUriList]
            || (property != x11rb::NONE && property != atoms[XdndSelection])
        {
            return;
        }

        self.complete(xconn, event.requestor as Window, property, emit);
    }

    // The conversion starts on hover and keeps its deadline when the user releases the files.
    fn next_request(&self) -> Option<(Window, Instant)> {
        let hover = self.hover.as_ref().and_then(|hover| match hover.selection {
            Selection::Pending { requestor, deadline } => Some((requestor, deadline)),
            _ => None,
        });
        self.drops
            .iter()
            .map(|(&id, &(_, deadline))| (id, deadline))
            .chain(hover)
            .min_by_key(|&(_, deadline)| deadline)
    }

    pub fn timeout(&self, now: Instant) -> Option<Duration> {
        self.next_request().map(|(_, deadline)| deadline.saturating_duration_since(now))
    }

    fn expired(&self, now: Instant) -> Option<Window> {
        let (id, deadline) = self.next_request()?;
        (deadline <= now).then_some(id)
    }

    pub fn expire<T: 'static>(&mut self, xconn: &XConnection, mut emit: impl FnMut(Event<T>)) {
        let now = Instant::now();
        while let Some(id) = self.expired(now) {
            self.complete(xconn, id, x11rb::NONE, &mut emit);
        }
    }

    fn complete<T: 'static>(
        &mut self,
        xconn: &XConnection,
        requestor: Window,
        property: xproto::Atom,
        emit: impl FnMut(Event<T>),
    ) {
        let read = || {
            let window = xproto::WindowWrapper::for_window(xconn.xcb_connection(), requestor);
            if property == x11rb::NONE {
                return None;
            }
            xconn
                .get_property(window.window(), property, xconn.atoms()[TextUriList])
                .ok()
                .map(|data| uri_list_entries(&data))
        };
        if let Some(finished) = self.receive(requestor, read, emit) {
            finished.send(xconn);
        }
    }

    fn receive<T: 'static>(
        &mut self,
        requestor: Window,
        read: impl FnOnce() -> Option<Vec<DropEntry>>,
        mut emit: impl FnMut(Event<T>),
    ) -> Option<Finished> {
        if let Some((drag, _)) = self.drops.remove(&requestor) {
            return Some(drag.deliver(requestor, read(), emit));
        }
        let hover = self.hover.as_mut()?;
        if !matches!(hover.selection, Selection::Pending { requestor: id, .. } if id == requestor) {
            return None;
        }
        let entries = read();
        if let Some(entries) = &entries {
            for path in entries.iter().flatten() {
                emit(Event::WindowEvent {
                    window_id: mkwid(hover.drag.target),
                    event: WindowEvent::HoveredFile(path.clone()),
                });
            }
        }
        hover.selection = Selection::Ready { requestor, entries };
        None
    }

    pub fn destroyed(&mut self, xconn: &XConnection, target: Window) {
        // X destroys the child requestors along with their parent.
        if self.hover.as_ref().is_some_and(|hover| hover.drag.target == target) {
            self.hover = None;
        }
        self.drops.retain(|_, (drag, _)| {
            if drag.target == target {
                Finished { drag: *drag, accepted: false }.send(xconn);
            }
            drag.target != target
        });
    }
}

impl Drag {
    fn request_selection(
        self,
        xconn: &XConnection,
        time: xproto::Timestamp,
    ) -> Result<Window, X11Error> {
        // Timestamps can repeat, and a late conversion can overwrite a shared property.
        // An unmapped child gives each request its own reply address and property.
        let conn = xconn.xcb_connection();
        let requestor = xproto::WindowWrapper::create_window(
            conn,
            0,
            self.target,
            0,
            0,
            1,
            1,
            0,
            xproto::WindowClass::INPUT_ONLY,
            x11rb::COPY_FROM_PARENT,
            &xproto::CreateWindowAux::new(),
        )?;
        let atoms = xconn.atoms();
        conn.convert_selection(
            requestor.window(),
            atoms[XdndSelection],
            atoms[TextUriList],
            atoms[XdndSelection],
            time,
        )?
        .ignore_error();
        Ok(requestor.into_window())
    }

    fn deliver<T: 'static>(
        self,
        requestor: Window,
        entries: Option<Vec<DropEntry>>,
        mut emit: impl FnMut(Event<T>),
    ) -> Finished {
        let accepted = entries.iter().flatten().any(Result::is_ok);
        emit(Event::FileDrop {
            window_id: mkwid(self.target),
            event: DropEvent::Files(requestor, entries),
        });
        Finished { drag: self, accepted }
    }
}

impl Finished {
    fn send(self, xconn: &XConnection) {
        let atoms = xconn.atoms();
        let Drag { source, target } = self.drag;
        let action = if self.accepted { atoms[XdndActionPrivate] } else { x11rb::NONE };
        xconn
            .send_client_msg(source, source, atoms[XdndFinished], None, [
                target,
                u32::from(self.accepted),
                action,
                0,
                0,
            ])
            .expect_then_ignore_error("Failed to send XdndFinished");
    }
}

/// Parses a `text/uri-list` in order, preserving rejected entries and escaped line breaks.
pub fn uri_list_entries(data: &[u8]) -> Vec<DropEntry> {
    data.split(|byte| matches!(byte, b'\r' | b'\n'))
        .filter(|line| !line.is_empty() && !line.starts_with(b"#"))
        .map(|entry| local_path(entry).ok_or_else(|| entry.to_vec()))
        .collect()
}

fn local_path(entry: &[u8]) -> Option<PathBuf> {
    let uri = Uri::parse(std::str::from_utf8(entry).ok()?).ok()?;
    if !uri.scheme().as_str().eq_ignore_ascii_case("file")
        || !uri.path().is_absolute()
        || uri.has_query()
        || uri.has_fragment()
    {
        return None;
    }

    // Check the whole authority so credentials and ports cannot pass as local.
    let authority = uri.authority().map_or("", |a| a.as_str());
    if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
        return None;
    }

    // A path starting with `//` can name a network share even with an empty authority.
    let path = uri.path().decode().to_bytes();
    if path.starts_with(b"//") || path.contains(&0) {
        return None;
    }
    Some(PathBuf::from(OsString::from_vec(path.into_owned())))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DRAG: Drag = Drag { source: 1, target: 2 };

    fn file_drop(event: DropEvent) -> Event<()> {
        Event::FileDrop { window_id: mkwid(DRAG.target), event }
    }

    fn start_drag(dnd: &mut Dnd, requestor: Window) {
        dnd.hover = Some(Hover { drag: DRAG, selection: Selection::Offered { version: 5 } });
        assert!(dnd.position(DRAG, |_| Some(requestor)));
    }

    #[test]
    fn a_stalled_selection_expires_once_even_if_another_drag_has_started() {
        let mut dnd = Dnd::default();
        let mut events = Vec::new();
        start_drag(&mut dnd, 3);
        let (_, deadline) = dnd.next_request().unwrap();
        dnd.dropped(DRAG, |event| events.push(event));
        start_drag(&mut dnd, 4);
        assert_eq!(dnd.expired(deadline - Duration::from_millis(1)), None);
        assert_eq!(dnd.timeout(deadline), Some(Duration::ZERO));
        let id = dnd.expired(deadline).unwrap();
        let failure = dnd.receive(id, || None, |event| events.push(event));
        assert_eq!(failure, Some(Finished { drag: DRAG, accepted: false }));
        assert_eq!(events, [file_drop(DropEvent::Began(3)), file_drop(DropEvent::Files(3, None))]);
        assert_eq!(dnd.receive(3, || unreachable!(), |_: Event<()>| unreachable!()), None);
        assert!(matches!(dnd.next_request(), Some((4, _))));
    }

    #[test]
    fn a_quick_drop_waits_for_its_own_reply() {
        let mut dnd = Dnd::default();
        let mut events = Vec::new();
        let mut emit = |event| events.push(event);
        start_drag(&mut dnd, 3);
        assert!(dnd.position(DRAG, |_| panic!("duplicate conversion")));
        assert_eq!(dnd.dropped(DRAG, &mut emit), None);

        // A second drag over the same window finishes first.
        start_drag(&mut dnd, 4);
        assert_eq!(dnd.dropped(DRAG, &mut emit), None);
        let failure = dnd.receive(4, || None, &mut emit);
        assert_eq!(failure, Some(Finished { drag: DRAG, accepted: false }));
        let entries = uri_list_entries(b"trash:///a\r\nfile:///b");
        let finished = dnd.receive(3, || Some(entries.clone()), &mut emit);
        assert_eq!(finished, Some(Finished { drag: DRAG, accepted: true }));
        assert_eq!(events, [
            file_drop(DropEvent::Began(3)),
            file_drop(DropEvent::Began(4)),
            file_drop(DropEvent::Files(4, None)),
            file_drop(DropEvent::Files(3, Some(entries))),
        ]);
        assert_eq!(dnd.receive(3, || unreachable!(), |_: Event<()>| unreachable!()), None);
    }

    #[test]
    fn a_failed_conversion_or_rejected_entry_is_reported_only_on_drop() {
        for entries in [None, Some(uri_list_entries(b"file://elsewhere/document.pdf"))] {
            let mut dnd = Dnd::default();
            start_drag(&mut dnd, 3);
            assert_eq!(dnd.receive(3, || entries.clone(), |_: Event<()>| unreachable!()), None);
            assert!(dnd.position(DRAG, |_| unreachable!()));
            let mut events = Vec::new();
            let finished = dnd.dropped(DRAG, |event| events.push(event));
            assert_eq!(events, [
                file_drop(DropEvent::Began(3)),
                file_drop(DropEvent::Files(3, entries)),
            ]);
            assert_eq!(finished, Some(Finished { drag: DRAG, accepted: false }));
        }
    }

    #[test]
    fn a_request_that_could_not_start_reports_a_read_failure() {
        let mut dnd = Dnd {
            hover: Some(Hover { drag: DRAG, selection: Selection::Offered { version: 5 } }),
            ..Dnd::default()
        };
        assert!(dnd.position(DRAG, |_| None));
        let mut events = Vec::new();
        let finished = dnd.dropped(DRAG, |event| events.push(event));
        assert_eq!(events, [
            file_drop(DropEvent::Began(x11rb::NONE)),
            file_drop(DropEvent::Files(x11rb::NONE, None)),
        ]);
        assert_eq!(finished, Some(Finished { drag: DRAG, accepted: false }));
    }

    #[test]
    fn a_cancelled_request_cannot_supply_the_next_hover() {
        let mut dnd = Dnd::default();
        start_drag(&mut dnd, 3);
        start_drag(&mut dnd, 4);
        assert_eq!(dnd.receive(3, || unreachable!(), |_: Event<()>| unreachable!()), None);

        let mut events = Vec::new();
        let mut emit = |event| events.push(event);
        let entries = uri_list_entries(b"file:///b");
        assert_eq!(dnd.receive(4, || Some(entries.clone()), &mut emit), None);
        assert!(dnd.position(DRAG, |_| panic!("duplicate conversion")));
        assert_eq!(dnd.dropped(DRAG, emit), Some(Finished { drag: DRAG, accepted: true }));
        assert_eq!(events, [
            Event::WindowEvent {
                window_id: mkwid(DRAG.target),
                event: WindowEvent::HoveredFile(PathBuf::from("/b")),
            },
            file_drop(DropEvent::Began(4)),
            file_drop(DropEvent::Files(4, Some(entries))),
        ]);
    }

    #[test]
    fn a_drop_preserves_each_file_and_rejected_entry_in_order() {
        let list = b"# copied\r\nfile:///a%20b.txt\r\n\r\n/tmp/no-address\r\n\
                     FILE://LocalHost/tmp/%C3%BCber\nfile://elsewhere/d.txt\n\
                     trash:///c%20d.txt\n/tmp/\xff\nfile:/tmp/%0D%0A%FF\r\n";
        assert_eq!(uri_list_entries(list), [
            Ok(PathBuf::from("/a b.txt")),
            Err(b"/tmp/no-address".to_vec()),
            Ok(PathBuf::from("/tmp/\u{fc}ber")),
            Err(b"file://elsewhere/d.txt".to_vec()),
            Err(b"trash:///c%20d.txt".to_vec()),
            Err(b"/tmp/\xff".to_vec()),
            Ok(PathBuf::from(OsString::from_vec(b"/tmp/\r\n\xff".to_vec()))),
        ]);
    }

    #[test]
    fn only_local_file_uris_become_paths() {
        for entry in [
            "file:relative",
            "file://localhost",
            "file:////elsewhere/share/a",
            "file://user@localhost/a",
            "file://localhost:80/a",
            "file:///a?b",
            "file:///a#b",
            "file:///a%ZZ",
            "file:///a%00b",
        ] {
            assert_eq!(local_path(entry.as_bytes()), None, "{entry}");
        }
    }
}
