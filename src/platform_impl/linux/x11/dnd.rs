use std::ffi::OsString;
use std::os::raw::*;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::Arc;

use fluent_uri::Uri;
use x11rb::protocol::xproto::{self, ConnectionExt};

use super::atoms::AtomName::None as DndNone;
use super::atoms::*;
use super::{util, CookieResultExt, X11Error, XConnection};

#[derive(Debug, Clone, Copy)]
pub enum DndState {
    Accepted,
    Rejected,
}

type DropEntry = Result<PathBuf, Vec<u8>>;

pub struct Dnd {
    xconn: Arc<XConnection>,
    // Populated by XdndEnter event handler
    pub version: Option<c_long>,
    pub type_list: Option<Vec<xproto::Atom>>,
    // Populated by XdndPosition event handler
    pub source_window: Option<xproto::Window>,
    // Populated by SelectionNotify event handler (triggered by XdndPosition event handler)
    pub entries: Option<Vec<DropEntry>>,
}

impl Dnd {
    pub fn new(xconn: Arc<XConnection>) -> Result<Self, X11Error> {
        Ok(Dnd { xconn, version: None, type_list: None, source_window: None, entries: None })
    }

    pub fn reset(&mut self) {
        self.version = None;
        self.type_list = None;
        self.source_window = None;
        self.entries = None;
    }

    pub unsafe fn send_status(
        &self,
        this_window: xproto::Window,
        target_window: xproto::Window,
        state: DndState,
    ) -> Result<(), X11Error> {
        let atoms = self.xconn.atoms();
        let (accepted, action) = match state {
            DndState::Accepted => (1, atoms[XdndActionPrivate]),
            DndState::Rejected => (0, atoms[DndNone]),
        };
        self.xconn
            .send_client_msg(target_window, target_window, atoms[XdndStatus] as _, None, [
                this_window,
                accepted,
                0,
                0,
                action as _,
            ])?
            .ignore_error();

        Ok(())
    }

    pub unsafe fn send_finished(
        &self,
        this_window: xproto::Window,
        target_window: xproto::Window,
        state: DndState,
    ) -> Result<(), X11Error> {
        let atoms = self.xconn.atoms();
        let (accepted, action) = match state {
            DndState::Accepted => (1, atoms[XdndActionPrivate]),
            DndState::Rejected => (0, atoms[DndNone]),
        };
        self.xconn
            .send_client_msg(target_window, target_window, atoms[XdndFinished] as _, None, [
                this_window,
                accepted,
                action as _,
                0,
                0,
            ])?
            .ignore_error();

        Ok(())
    }

    pub unsafe fn get_type_list(
        &self,
        source_window: xproto::Window,
    ) -> Result<Vec<xproto::Atom>, util::GetPropertyError> {
        let atoms = self.xconn.atoms();
        self.xconn.get_property(
            source_window,
            atoms[XdndTypeList],
            xproto::Atom::from(xproto::AtomEnum::ATOM),
        )
    }

    pub unsafe fn convert_selection(&self, window: xproto::Window, time: xproto::Timestamp) {
        let atoms = self.xconn.atoms();
        self.xconn
            .xcb_connection()
            .convert_selection(
                window,
                atoms[XdndSelection],
                atoms[TextUriList],
                atoms[XdndSelection],
                time,
            )
            .expect_then_ignore_error("Failed to send XdndSelection event")
    }

    pub fn read_entries(&mut self, window: xproto::Window) {
        let atoms = self.xconn.atoms();
        self.entries = self
            .xconn
            .get_property(window, atoms[XdndSelection], atoms[TextUriList])
            .ok()
            .map(|data| uri_list_entries(&data));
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
