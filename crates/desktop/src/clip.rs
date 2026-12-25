//! Clipboard shared with the session (native protocol): text, with its formatting and pictures
//! with servers from protocol version 7, and files with those from version 4.
//!
//! What is copied here goes to the server; what the session copies is put on the local
//! clipboard (files once the client has fetched them, see `glidedesk_proto::files`).

use std::path::PathBuf;
use std::sync::Arc;

use glidedesk_client::session::Input;
use glidedesk_proto::clip::Content;
use glidedesk_proto::clip::local::{Copied, Shared};
use tokio::sync::mpsc::UnboundedSender;
use tracing::warn;

#[derive(Clone)]
pub struct Clipboard(Arc<Shared>);

impl Clipboard {
    /// Starts watching the local clipboard; new copies go to `input`.
    pub fn start(input: UnboundedSender<Input>) -> Result<Self, String> {
        let shared = Shared::start(move |c| {
            let msg = match c {
                None => return !input.is_closed(),
                Some(Copied::Files(f)) => Input::Files(f),
                Some(Copied::Content(c)) => Input::Content(c),
            };
            input.send(msg).is_ok()
        })?;
        Ok(Self(Arc::new(shared)))
    }

    /// Copied in the session.
    pub fn remote(&self, content: Content) {
        if let Err(e) = self.0.set(&content) {
            warn!(e, "Could not put the session's copy on the clipboard");
        }
    }

    /// Files copied in the session, fetched to these paths.
    pub fn remote_files(&self, paths: Vec<PathBuf>) {
        if let Err(e) = self.0.set_files(&paths) {
            warn!(e, "Could not put the session's files on the clipboard");
        }
    }
}
