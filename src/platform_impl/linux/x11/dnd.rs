use std::ffi::OsString;
use std::os::raw::*;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::Arc;

use percent_encoding::percent_decode;
use x11rb::protocol::xproto::{self, ConnectionExt};

use super::atoms::AtomName::None as DndNone;
use super::atoms::*;
use super::{util, CookieResultExt, X11Error, XConnection};

#[derive(Debug, Clone, Copy)]
pub enum DndState {
    Accepted,
    Rejected,
}

pub struct Dnd {
    xconn: Arc<XConnection>,
    // Populated by XdndEnter event handler
    pub version: Option<c_long>,
    pub type_list: Option<Vec<xproto::Atom>>,
    // Populated by XdndPosition event handler
    pub source_window: Option<xproto::Window>,
    // Populated by SelectionNotify event handler (triggered by XdndPosition event handler)
    pub result: Option<Vec<PathBuf>>,
}

impl Dnd {
    pub fn new(xconn: Arc<XConnection>) -> Result<Self, X11Error> {
        Ok(Dnd { xconn, version: None, type_list: None, source_window: None, result: None })
    }

    pub fn reset(&mut self) {
        self.version = None;
        self.type_list = None;
        self.source_window = None;
        self.result = None;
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

    pub unsafe fn read_data(
        &self,
        window: xproto::Window,
    ) -> Result<Vec<c_uchar>, util::GetPropertyError> {
        let atoms = self.xconn.atoms();
        self.xconn.get_property(window, atoms[XdndSelection], atoms[TextUriList])
    }
}

/// Returns an entry for each line of a `text/uri-list`: the path of a local file, and the address
/// as it came where it names none, so that the application can tell the user.
pub fn parse_uri_list(data: &[c_uchar]) -> Vec<PathBuf> {
    data.split(|byte| matches!(byte, b'\r' | b'\n'))
        .filter(|line| !line.is_empty() && !line.starts_with(b"#"))
        .map(|uri| {
            let path = local_path(uri).unwrap_or_else(|| uri.to_vec());
            PathBuf::from(OsString::from_vec(path))
        })
        .collect()
}

/// Returns the path in a `file:` URI of this computer, which has no host or `localhost` ([RFC
/// 8089]).
///
/// [RFC 8089]: https://www.rfc-editor.org/rfc/rfc8089
fn local_path(uri: &[u8]) -> Option<Vec<u8>> {
    let rest = uri.strip_prefix(b"file://")?;
    let path = rest.strip_prefix(b"localhost").unwrap_or(rest);
    path.starts_with(b"/").then(|| percent_decode(path).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_entry_of_a_uri_list_counts_for_itself() {
        let list = b"# copied\r\nfile:///home/me/a%20b.txt\r\nfile://localhost/tmp/%C3%BCber\r\n\
                     trash:///c.txt\r\nfile://elsewhere/d.txt\r\nfile:///tmp/%0D%0A%FF\r\n";
        let newlines = PathBuf::from(OsString::from_vec(b"/tmp/\r\n\xff".to_vec()));
        assert_eq!(parse_uri_list(list), [
            PathBuf::from("/home/me/a b.txt"),
            PathBuf::from("/tmp/\u{fc}ber"),
            PathBuf::from("trash:///c.txt"),
            PathBuf::from("file://elsewhere/d.txt"),
            newlines,
        ]);
    }
}
