use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

use fluent_uri::Uri;
use x11_dl::xlib::{XClientMessageEvent, XSelectionEvent};
use x11rb::protocol::xproto::{self, ConnectionExt, Window};

use super::atoms::*;
use super::{CookieResultExt, X11Error, XConnection};
use crate::event::WindowEvent;

type DropEntry = Result<PathBuf, Vec<u8>>;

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
    Pending { requestor: Window },
    Ready(Vec<DropEntry>),
}

struct Hover {
    drag: Drag,
    selection: Selection,
}

#[derive(Default)]
pub struct Dnd {
    hover: Option<Hover>,
    // A new drag can start before the previous source answers ConvertSelection.
    drops: HashMap<Window, Drag>,
}

impl Dnd {
    pub fn client_message(
        &mut self,
        xconn: &XConnection,
        event: &XClientMessageEvent,
        mut emit: impl FnMut(Window, WindowEvent),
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
            emit(drag.target, WindowEvent::HoveredFileCancelled);
        }
    }

    fn replace_hover(&mut self, xconn: &XConnection, hover: Option<Hover>) {
        let previous = std::mem::replace(&mut self.hover, hover);
        if let Some(Hover { selection: Selection::Pending { requestor }, .. }) = previous {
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
            let Some(requestor) = request(version) else {
                self.hover = None;
                return false;
            };
            hover.selection = Selection::Pending { requestor };
        }
        true
    }

    fn dropped(&mut self, drag: Drag, emit: impl FnMut(Window, WindowEvent)) -> Option<Finished> {
        if self.hover.as_ref().is_some_and(|hover| hover.drag == drag) {
            match self.hover.take()?.selection {
                Selection::Pending { requestor } => {
                    self.drops.insert(requestor, drag);
                    return None;
                },
                Selection::Ready(entries) => return Some(drag.deliver(entries, emit)),
                Selection::Offered { .. } => (),
            }
        }
        Some(Finished { drag, accepted: false })
    }

    pub fn selection_notify(
        &mut self,
        xconn: &XConnection,
        event: &XSelectionEvent,
        emit: impl FnMut(Window, WindowEvent),
    ) {
        let atoms = xconn.atoms();
        let property = event.property as xproto::Atom;
        if event.selection as xproto::Atom != atoms[XdndSelection]
            || event.target as xproto::Atom != atoms[TextUriList]
            || (property != x11rb::NONE && property != atoms[XdndSelection])
        {
            return;
        }

        let requestor = event.requestor as Window;
        let read = || {
            let window = xproto::WindowWrapper::for_window(xconn.xcb_connection(), requestor);
            if property == x11rb::NONE {
                return None;
            }
            xconn
                .get_property(window.window(), property, atoms[TextUriList])
                .ok()
                .map(|data| uri_list_entries(&data))
        };
        if let Some(finished) = self.receive(requestor, read, emit) {
            finished.send(xconn);
        }
    }

    fn receive(
        &mut self,
        requestor: Window,
        read: impl FnOnce() -> Option<Vec<DropEntry>>,
        mut emit: impl FnMut(Window, WindowEvent),
    ) -> Option<Finished> {
        if let Some(drag) = self.drops.remove(&requestor) {
            return Some(drag.deliver(read().unwrap_or_default(), emit));
        }
        let hover = self.hover.as_mut()?;
        if !matches!(hover.selection, Selection::Pending { requestor: id } if id == requestor) {
            return None;
        }
        let Some(entries) = read() else {
            self.hover = None;
            return None;
        };
        for path in entries.iter().flatten() {
            emit(hover.drag.target, WindowEvent::HoveredFile(path.clone()));
        }
        hover.selection = Selection::Ready(entries);
        None
    }

    pub fn destroyed(&mut self, xconn: &XConnection, target: Window) {
        // X destroys the child requestors along with their parent.
        if self.hover.as_ref().is_some_and(|hover| hover.drag.target == target) {
            self.hover = None;
        }
        self.drops.retain(|_, drag| {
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

    fn deliver(
        self,
        entries: Vec<DropEntry>,
        mut emit: impl FnMut(Window, WindowEvent),
    ) -> Finished {
        let mut accepted = false;
        for entry in entries {
            let event = match entry {
                Ok(path) => {
                    accepted = true;
                    WindowEvent::DroppedFile(path)
                },
                Err(bytes) => WindowEvent::DroppedFileRejected(bytes),
            };
            emit(self.target, event);
        }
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

// Split before decoding because a file name can contain a line break.
fn uri_list_entries(data: &[u8]) -> Vec<DropEntry> {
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

    fn start_drag(dnd: &mut Dnd, requestor: Window) {
        dnd.hover = Some(Hover { drag: DRAG, selection: Selection::Offered { version: 5 } });
        assert!(dnd.position(DRAG, |_| Some(requestor)));
    }

    #[test]
    fn a_quick_drop_waits_for_its_own_reply() {
        let mut dnd = Dnd::default();
        start_drag(&mut dnd, 3);
        assert!(dnd.position(DRAG, |_| panic!("duplicate conversion")));
        assert_eq!(dnd.dropped(DRAG, |_, _| unreachable!()), None);

        // A second drag over the same window starts before the first reply.
        start_drag(&mut dnd, 4);
        let mut events = Vec::new();
        let reply = || Some(uri_list_entries(b"trash:///a\r\nfile:///b"));
        let finished = dnd.receive(3, reply, |window, event| {
            assert_eq!(window, DRAG.target);
            events.push(event);
        });
        assert_eq!(finished, Some(Finished { drag: DRAG, accepted: true }));
        assert_eq!(events, [
            WindowEvent::DroppedFileRejected(b"trash:///a".to_vec()),
            WindowEvent::DroppedFile(PathBuf::from("/b")),
        ]);
        assert_eq!(dnd.receive(3, || unreachable!(), |_, _| unreachable!()), None);
        assert_eq!(dnd.dropped(DRAG, |_, _| unreachable!()), None);
        assert_eq!(
            dnd.receive(4, || None, |_, _| unreachable!()),
            Some(Finished { drag: DRAG, accepted: false })
        );
    }

    #[test]
    fn rejected_entries_are_delivered_without_accepting_the_drop() {
        let mut dnd = Dnd::default();
        start_drag(&mut dnd, 3);
        let entry = b"file://elsewhere/document.pdf";
        let reply = || Some(uri_list_entries(entry));
        assert_eq!(dnd.receive(3, reply, |_, _| unreachable!()), None);
        let mut events = Vec::new();
        let finished = dnd.dropped(DRAG, |_, event| events.push(event));
        assert_eq!(events, [WindowEvent::DroppedFileRejected(entry.to_vec())]);
        assert_eq!(finished, Some(Finished { drag: DRAG, accepted: false }));
    }

    #[test]
    fn a_cancelled_request_cannot_supply_the_next_hover() {
        let mut dnd = Dnd::default();
        start_drag(&mut dnd, 3);
        start_drag(&mut dnd, 4);
        assert_eq!(dnd.receive(3, || unreachable!(), |_, _| unreachable!()), None);

        let mut events = Vec::new();
        let mut emit = |_, event| events.push(event);
        let reply = || Some(uri_list_entries(b"file:///b"));
        assert_eq!(dnd.receive(4, reply, &mut emit), None);
        assert!(dnd.position(DRAG, |_| panic!("duplicate conversion")));
        assert_eq!(dnd.dropped(DRAG, emit), Some(Finished { drag: DRAG, accepted: true }));
        assert_eq!(events, [
            WindowEvent::HoveredFile(PathBuf::from("/b")),
            WindowEvent::DroppedFile(PathBuf::from("/b")),
        ]);
    }

    #[test]
    fn a_failed_conversion_cannot_be_accepted() {
        let mut dnd = Dnd::default();
        start_drag(&mut dnd, 3);
        assert_eq!(dnd.receive(3, || None, |_, _| unreachable!()), None);
        assert!(!dnd.position(DRAG, |_| unreachable!()));
        assert_eq!(
            dnd.dropped(DRAG, |_, _| unreachable!()),
            Some(Finished { drag: DRAG, accepted: false })
        );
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
