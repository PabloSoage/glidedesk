//! Clipboard between the clients (RDP and native) and the Windows session: text (with
//! its formatting), pictures, and files with RDP clients (as `mstsc` does, see [`crate::filecopy`]).
//!
//! A thread watches the clipboard sequence number. What is copied in Windows goes to native
//! clients at once and is announced to the RDP client (which asks for it when it pastes).
//! What is copied on an RDP client is fetched as soon as it is announced and put on the Windows
//! clipboard, as is a native client's. Files copied in Windows are offered to the RDP client,
//! which reads them when it pastes; files copied on the RDP client are fetched at once into
//! a cache folder and put on the Windows clipboard (`CF_HDROP`) when they have all arrived.

use std::io;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use glidedesk_proto::clip::{Content, Form, local};
use ironrdp_cliprdr::backend::{ClipboardMessage, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags,
    FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
    FormatDataResponse, LockDataId,
};
use ironrdp_core::IntoOwned as _;
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use tokio::sync::broadcast;
use tracing::{debug, info, warn};
use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;

use crate::clipform;
use crate::clipreader;
use crate::filecopy::{self, Download, Offer};
use crate::userfiles::as_user;

/// How often the clipboard is checked for changes.
const POLL: Duration = Duration::from_millis(250);

/// How long after a change it is read: a program that is still copying fails if someone else
/// has the clipboard open.
const SETTLE: Duration = Duration::from_millis(50);

/// Times that a copy is tried again when nothing can be read of it: another program may have
/// the clipboard open.
const READ_AGAIN: u32 = 4;

/// Files from the RDP client fetched at once at most (bigger copies are left alone).
const MAX_EAGER_BYTES: u64 = 4 << 30;

#[derive(Debug)]
enum Msg {
    /// The RDP client copied; the forms it has it in with their format ids, and the id of its
    /// file list format if it copied files.
    Copied {
        forms: Vec<(Form, ClipboardFormatId)>,
        files: Option<ClipboardFormatId>,
    },
    /// The RDP client's file list (answer to our paste of its file list format).
    FileList {
        files: Vec<FileDescriptor>,
        clip_data_id: Option<u32>,
    },
    /// Part of one of the RDP client's files (`None`: it failed).
    FileContents {
        stream_id: u32,
        data: Option<Vec<u8>>,
    },
    /// The RDP client reads one of our files.
    FileRequest(FileContentsRequest),
    /// The RDP client wants our clipboard in this format.
    DataRequest(ClipboardFormatId),
    /// The RDP client's answer to our paste request.
    Data(Option<Vec<u8>>),
    /// A native client copied this.
    Native(Content),
    /// A native client copied files, already fetched to these paths.
    NativeFiles(Vec<std::path::PathBuf>),
}

type Events = Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<ServerEvent>>>>;

#[derive(Clone)]
pub struct WinClipboard {
    events: Events,
    to_thread: mpsc::Sender<Msg>,
    from_session: broadcast::Sender<Arc<Content>>,
    /// Files copied in Windows (their paths), for native clients.
    files_from_session: broadcast::Sender<Vec<std::path::PathBuf>>,
}

impl WinClipboard {
    pub fn start() -> anyhow::Result<Self> {
        let events: Events = Arc::default();
        let (to_thread, rx) = mpsc::channel();
        let (from_session, _) = broadcast::channel(4);
        let (files_from_session, _) = broadcast::channel(4);
        let (ev, to_native) = (Arc::clone(&events), from_session.clone());
        let files_to_native = files_from_session.clone();
        let clipboard = arboard::Clipboard::new()?;
        std::thread::Builder::new()
            .name("clipboard".into())
            .spawn(move || run(clipboard, &rx, &ev, &to_native, &files_to_native))?;
        info!("Clipboard enabled");
        Ok(Self {
            events,
            to_thread,
            from_session,
            files_from_session,
        })
    }
}

fn send(events: &Events, message: ClipboardMessage) {
    if let Some(tx) = events.lock().unwrap().as_ref() {
        let _ = tx.send(ServerEvent::Clipboard(message));
    }
}

fn sequence() -> u32 {
    // SAFETY: no preconditions.
    unsafe { GetClipboardSequenceNumber() }
}

fn run(
    mut clipboard: arboard::Clipboard,
    rx: &mpsc::Receiver<Msg>,
    events: &Events,
    to_native: &broadcast::Sender<Arc<Content>>,
    files_to_native: &broadcast::Sender<Vec<std::path::PathBuf>>,
) {
    let mut seen = sequence();
    let set = |clipboard: &mut arboard::Clipboard, content: &Content| {
        if let Err(e) = local::write(clipboard, content) {
            warn!(%e, "Could not set the Windows clipboard");
        }
        // Our own change: not announced back.
        sequence()
    };
    // Files copied here, as offered to the RDP client.
    let mut offer = Offer::default();
    // The RDP client's files on their way here.
    let mut download: Option<Download> = None;
    // The RDP client's copy, asked for form by form: what is still to ask for (the first is
    // the one asked), and what has arrived.
    let mut to_ask: Vec<(Form, ClipboardFormatId)> = Vec::new();
    let mut arrived = Content::default();
    // A copy that could not be read yet: its sequence number and the times left to try.
    let mut unread: Option<(u32, u32)> = None;
    loop {
        match rx.recv_timeout(POLL) {
            Ok(Msg::Copied { mut forms, files }) => {
                download = None;
                arrived = Content::default();
                to_ask.clear();
                if let Some(format) = files {
                    send(events, ClipboardMessage::SendInitiatePaste(format));
                    continue;
                }
                // A picture of a text that is there too is not worth fetching.
                if forms.iter().any(|(f, _)| *f == Form::Text) {
                    forms.retain(|(f, _)| *f != Form::Png);
                }
                to_ask = forms;
                if let Some((_, id)) = to_ask.first() {
                    send(events, ClipboardMessage::SendInitiatePaste(*id));
                }
            }
            Ok(Msg::FileList {
                files,
                clip_data_id,
            }) => {
                let total: u64 = files.iter().filter_map(|f| f.file_size).sum();
                if total > MAX_EAGER_BYTES {
                    warn!(
                        total,
                        "The client copied too much to fetch; not pasting it here"
                    );
                    continue;
                }
                let started = as_user(|| {
                    filecopy::new_download_dir()
                        .and_then(|dir| Download::new(&dir, &files, clip_data_id))
                        .map_err(io::Error::other)
                });
                match started {
                    Ok(d) => {
                        info!(
                            files = files.len(),
                            bytes = total,
                            "Fetching the client's files"
                        );
                        download = Some(d);
                        seen = step_download(&mut download, &mut clipboard, events).unwrap_or(seen);
                    }
                    Err(e) => warn!(error = format!("{e:#}"), "Cannot take the client's files"),
                }
            }
            Ok(Msg::FileContents { stream_id, data }) => {
                let Some(d) = download.as_mut() else { continue };
                let took = as_user(|| {
                    d.on_response(stream_id, data.as_deref())
                        .map_err(io::Error::other)
                });
                if let Err(e) = took {
                    warn!(
                        error = format!("{e:#}"),
                        "Fetching the client's files failed"
                    );
                    download = None;
                    continue;
                }
                seen = step_download(&mut download, &mut clipboard, events).unwrap_or(seen);
            }
            Ok(Msg::FileRequest(req)) => {
                if let Ok(r) = as_user(|| Ok(offer.answer(&req))) {
                    send(events, ClipboardMessage::SendFileContentsResponse(r));
                }
            }
            Ok(Msg::Data(data)) => {
                if to_ask.is_empty() {
                    continue;
                }
                let (form, _) = to_ask.remove(0);
                let data = data.and_then(|d| clipform::decode(form, &d));
                let text = |d: Option<Vec<u8>>| d.and_then(|d| String::from_utf8(d).ok());
                match form {
                    Form::Text => arrived.text = text(data),
                    Form::Html => arrived.html = text(data),
                    Form::Png => arrived.png = data,
                }
                if let Some((_, id)) = to_ask.first() {
                    send(events, ClipboardMessage::SendInitiatePaste(*id));
                } else if arrived.is_empty() {
                    debug!("The client sent nothing for the clipboard");
                } else {
                    seen = set(&mut clipboard, &std::mem::take(&mut arrived));
                }
            }
            Ok(Msg::Native(content)) => seen = set(&mut clipboard, &content),
            Ok(Msg::NativeFiles(paths)) => {
                download = None;
                if let Err(e) = local::write_files(&mut clipboard, &paths) {
                    warn!(%e, "Could not put the files on the Windows clipboard");
                }
                seen = sequence();
            }
            Ok(Msg::DataRequest(format)) => {
                let form = clipform::requested(format);
                let content = form
                    .map(|_| clipreader::read(&mut clipboard).content)
                    .unwrap_or_default();
                let data = match form {
                    Some(Form::Text) => content.text.map(String::into_bytes),
                    Some(Form::Html) => content.html.map(String::into_bytes),
                    Some(Form::Png) => content.png,
                    None => None,
                };
                let response = match (form, data) {
                    (Some(form), Some(d)) => clipform::encode(form, &d),
                    _ => FormatDataResponse::new_error(),
                };
                send(
                    events,
                    ClipboardMessage::SendFormatData(response.into_owned()),
                );
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let now = sequence();
        unread = unread.filter(|(of, _)| *of == now);
        if now == seen && unread.is_none() {
            continue;
        }
        if now != seen {
            std::thread::sleep(SETTLE);
            seen = sequence();
        }
        let clipreader::Copied {
            files: paths,
            content,
        } = clipreader::read(&mut clipboard);
        if !paths.is_empty() {
            unread = None;
            if files_to_native.receiver_count() > 0 {
                let _ = files_to_native.send(paths.clone());
            }
            match as_user(|| Offer::new(&paths).map_err(io::Error::other)) {
                Ok(o) => {
                    debug!(files = o.paths.len(), "Windows clipboard has files");
                    send(
                        events,
                        ClipboardMessage::SendInitiateFileCopy(o.descriptors.clone()),
                    );
                    offer = o;
                }
                Err(e) => warn!(error = format!("{e:#}"), "Cannot offer the copied files"),
            }
            continue;
        }
        if content.is_empty() {
            let left = unread.map_or(READ_AGAIN, |(_, left)| left - 1);
            unread = (left > 0).then_some((seen, left));
            if left == 0 {
                debug!("Nothing to read on the Windows clipboard");
            }
            continue;
        }
        unread = None;
        debug!("Windows clipboard changed");
        let forms = [
            (Form::Text, content.text.is_some()),
            (Form::Html, content.html.is_some()),
            (Form::Png, content.png.is_some()),
        ];
        let formats = clipform::offer(forms.into_iter().filter(|f| f.1).map(|f| f.0));
        let _ = to_native.send(Arc::new(content));
        send(events, ClipboardMessage::SendInitiateCopy(formats));
    }
}

/// Asks for the next part of the client's files, or, when they have all arrived, puts them on
/// the Windows clipboard (and returns its new sequence number, not to announce them back).
fn step_download(
    download: &mut Option<Download>,
    clipboard: &mut arboard::Clipboard,
    events: &Events,
) -> Option<u32> {
    let d = download.as_mut()?;
    match as_user(|| d.next_request().map_err(io::Error::other)) {
        Ok(Some(req)) => {
            send(events, ClipboardMessage::SendFileContentsRequest(req));
            None
        }
        Ok(None) => {
            let d = download.take()?;
            info!(
                bytes = d.bytes,
                items = d.top.len(),
                "The client's files are here"
            );
            if let Err(e) = local::write_files(clipboard, &d.top) {
                warn!(%e, "Could not put the files on the Windows clipboard");
            }
            Some(sequence())
        }
        Err(e) => {
            warn!(
                error = format!("{e:#}"),
                "Fetching the client's files failed"
            );
            *download = None;
            None
        }
    }
}

/// Capabilities for files on the clipboard (and long format names, which the file list
/// format needs).
pub(crate) fn file_capabilities() -> ClipboardGeneralCapabilityFlags {
    ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
        | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
        | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
        | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
        | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
}

/// The id of the file list format among the client's, if it copied files.
pub(crate) fn file_list_format(formats: &[ClipboardFormat]) -> Option<ClipboardFormatId> {
    formats
        .iter()
        .find(|f| {
            f.name()
                .is_some_and(|n| n.value() == ClipboardFormatName::FILE_LIST.value())
        })
        .map(|f| f.id())
}

impl crate::native::SessionClipboard for WinClipboard {
    fn set(&self, content: Content) {
        let _ = self.to_thread.send(Msg::Native(content));
    }

    fn subscribe(&self) -> broadcast::Receiver<Arc<Content>> {
        self.from_session.subscribe()
    }

    fn set_files(&self, paths: Vec<std::path::PathBuf>) {
        let _ = self.to_thread.send(Msg::NativeFiles(paths));
    }

    fn subscribe_files(&self) -> Option<broadcast::Receiver<Vec<std::path::PathBuf>>> {
        Some(self.files_from_session.subscribe())
    }
}

impl ServerEventSender for WinClipboard {
    fn set_sender(&mut self, sender: tokio::sync::mpsc::UnboundedSender<ServerEvent>) {
        *self.events.lock().unwrap() = Some(sender);
    }
}

impl CliprdrBackendFactory for WinClipboard {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(Backend {
            to_thread: self.to_thread.clone(),
        })
    }
}

impl CliprdrServerFactory for WinClipboard {}

#[derive(Debug)]
struct Backend {
    to_thread: mpsc::Sender<Msg>,
}

ironrdp_core::impl_as_any!(Backend);

impl CliprdrBackend for Backend {
    fn temporary_directory(&self) -> &str {
        ".cliprdr"
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        file_capabilities()
    }

    fn on_ready(&mut self) {
        debug!("Clipboard channel ready");
    }

    fn on_request_format_list(&mut self) {}

    fn on_process_negotiated_capabilities(
        &mut self,
        _capabilities: ClipboardGeneralCapabilityFlags,
    ) {
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        let forms = clipform::offered(available_formats);
        let files = file_list_format(available_formats);
        let _ = self.to_thread.send(Msg::Copied { forms, files });
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        let _ = self.to_thread.send(Msg::FileList {
            files: files.to_vec(),
            clip_data_id,
        });
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let _ = self.to_thread.send(Msg::DataRequest(request.format));
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let data = (!response.is_error()).then(|| response.data().to_vec());
        let _ = self.to_thread.send(Msg::Data(data));
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        let _ = self.to_thread.send(Msg::FileRequest(request));
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        let _ = self.to_thread.send(Msg::FileContents {
            stream_id: response.stream_id(),
            data: (!response.is_error()).then(|| response.data().to_vec()),
        });
    }

    fn on_lock(&mut self, _data_id: LockDataId) {}

    fn on_unlock(&mut self, _data_id: LockDataId) {}
}
