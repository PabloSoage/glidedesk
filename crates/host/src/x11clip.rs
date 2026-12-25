//! The clipboard of an X11 display, for native clients: text, pictures and files. RDP clients
//! have it with GNOME and Windows sessions only.

use std::path::PathBuf;
use std::sync::Arc;

use glidedesk_proto::clip::Content;
use glidedesk_proto::clip::local::{Copied, Shared};
use tokio::sync::broadcast;
use tracing::warn;

use crate::native::SessionClipboard;

pub struct X11Clipboard {
    shared: Shared,
    contents: broadcast::Sender<Arc<Content>>,
    files: broadcast::Sender<Vec<PathBuf>>,
}

impl X11Clipboard {
    /// Of the display in `DISPLAY`.
    pub fn start() -> Result<Self, String> {
        let (contents, _) = broadcast::channel(4);
        let (files, _) = broadcast::channel(4);
        let (c, f) = (contents.clone(), files.clone());
        let shared = Shared::start(move |copied| {
            // Without clients nobody listens.
            match copied {
                Some(Copied::Content(x)) => drop(c.send(Arc::new(x))),
                Some(Copied::Files(x)) => drop(f.send(x)),
                None => {}
            }
            true
        })?;
        Ok(Self {
            shared,
            contents,
            files,
        })
    }
}

impl SessionClipboard for X11Clipboard {
    fn set(&self, content: Content) {
        if let Err(e) = self.shared.set(&content) {
            warn!(e, "Could not set the session's clipboard");
        }
    }

    fn subscribe(&self) -> broadcast::Receiver<Arc<Content>> {
        self.contents.subscribe()
    }

    fn set_files(&self, paths: Vec<PathBuf>) {
        if let Err(e) = self.shared.set_files(&paths) {
            warn!(e, "Could not put the files on the session's clipboard");
        }
    }

    fn subscribe_files(&self) -> Option<broadcast::Receiver<Vec<PathBuf>>> {
        Some(self.files.subscribe())
    }
}
