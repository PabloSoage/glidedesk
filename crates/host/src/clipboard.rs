//! Clipboard between the clients (RDP and native) and the GNOME session: text
//! (with its formatting), pictures, and files with RDP clients (as `mstsc` does, see [`crate::filecopy`]).
//!
//! IronRDP's CLIPRDR callbacks are synchronous; they post to a task that talks to Mutter's
//! remote desktop clipboard API (`EnableClipboard`, `SetSelection`, `SelectionRead`,
//! `SelectionWrite`, as gnome-remote-desktop does). Data is delay-rendered both ways: only
//! the list of formats moves on copy, the data moves when someone pastes.
//!
//! - GNOME → client: `SelectionOwnerChanged` → format list to the client; the client's
//!   data request → `SelectionRead` → its format ([`crate::clipform`]).
//! - Client → GNOME: the client's format list → `SetSelection`; a GNOME app pasting →
//!   `SelectionTransfer` → data request to the client → `SelectionWrite`.
//!
//! Native clients get what GNOME copies at once (read eagerly) and send theirs the same way; the bridge keeps it to answer pastes in GNOME.
//!
//! Files: copied in GNOME (`x-special/gnome-copied-files`, `text/uri-list`), they are offered
//! to the RDP client, which reads them when it pastes. Copied on the RDP client, GNOME is told
//! there are files; when an app pastes them, they are fetched into a cache folder and the app
//! gets their paths once all have arrived.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use ironrdp_cliprdr::backend::{ClipboardMessage, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags,
    FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
    FormatDataResponse, LockDataId,
};
use ironrdp_core::IntoOwned as _;
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use glidedesk_proto::clip::{Content, Form, MAX_CONTENT};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, info, warn};
use zbus::{OwnedVariant as OwnedValue, Variant as Value};

use crate::clipform;
use crate::filecopy::{self, Download, Offer};
use crate::mutter::{LiveRx, RemoteDesktopSessionProxy};

/// MIME types offered to GNOME for client text, preferred first.
const TEXT_MIMES: &[&str] = &[
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "STRING",
    "TEXT",
];
const HTML_MIME: &str = "text/html";
const PNG_MIME: &str = "image/png";
/// MIME types for files, as Nautilus offers them.
const FILE_MIMES: &[&str] = &["x-special/gnome-copied-files", "text/uri-list"];

#[derive(Debug)]
enum FromClient {
    /// The client copied; the forms it has it in with their format ids, and the id of its
    /// file list format if it copied files.
    Copied {
        forms: Vec<(Form, ClipboardFormatId)>,
        files: Option<ClipboardFormatId>,
    },
    /// The client's file list (answer to our paste of its file list format).
    FileList {
        files: Vec<FileDescriptor>,
        clip_data_id: Option<u32>,
    },
    /// Part of one of the client's files (`None`: it failed).
    FileContents {
        stream_id: u32,
        data: Option<Vec<u8>>,
    },
    /// The client reads one of our files.
    FileRequest(FileContentsRequest),
    /// The client wants our clipboard in this format.
    DataRequest(ClipboardFormatId),
    /// The client's answer to our paste request.
    Data(Option<Vec<u8>>),
    /// A native client copied this.
    Native(Content),
    /// A native client copied files, already fetched to these paths.
    NativeFiles(Vec<std::path::PathBuf>),
}

/// The native front end's side of the clipboard.
#[derive(Clone)]
pub struct ClipboardHub {
    to_bridge: mpsc::UnboundedSender<FromClient>,
    /// What is copied in GNOME, other than files.
    pub from_session: broadcast::Sender<Arc<Content>>,
    /// Files copied in GNOME (their paths).
    pub files_from_session: broadcast::Sender<Vec<std::path::PathBuf>>,
}

type Events = Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<ServerEvent>>>>;

pub struct ClipboardFactory {
    events: Events,
    to_bridge: mpsc::UnboundedSender<FromClient>,
    from_session: broadcast::Sender<Arc<Content>>,
    files_from_session: broadcast::Sender<Vec<std::path::PathBuf>>,
}

impl ClipboardFactory {
    /// Starts the bridge task on the current session (and each one replacing it) and
    /// returns the factory for IronRDP.
    pub fn spawn(mut live: LiveRx) -> Self {
        let events: Events = Arc::default();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (from_session, _) = broadcast::channel(4);
        let (files_from_session, _) = broadcast::channel(4);
        let (ev, to_native) = (Arc::clone(&events), from_session.clone());
        let files_to_native = files_from_session.clone();
        tokio::spawn(async move {
            loop {
                let remote = live.borrow_and_update().remote.clone();
                tokio::select! {
                    // The session's signals ended: wait for the next session.
                    () = bridge(remote, &mut rx, &ev, &to_native, &files_to_native) => if live.changed().await.is_err() { return },
                    changed = live.changed() => if changed.is_err() { return },
                }
            }
        });
        Self {
            events,
            to_bridge: tx,
            from_session,
            files_from_session,
        }
    }

    /// The same clipboard for the native front end.
    pub fn hub(&self) -> ClipboardHub {
        ClipboardHub {
            to_bridge: self.to_bridge.clone(),
            from_session: self.from_session.clone(),
            files_from_session: self.files_from_session.clone(),
        }
    }
}

impl ServerEventSender for ClipboardFactory {
    fn set_sender(&mut self, sender: tokio::sync::mpsc::UnboundedSender<ServerEvent>) {
        *self.events.lock().unwrap() = Some(sender);
    }
}

impl CliprdrBackendFactory for ClipboardFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        Box::new(Backend {
            to_bridge: self.to_bridge.clone(),
        })
    }
}

impl CliprdrServerFactory for ClipboardFactory {}

#[derive(Debug)]
struct Backend {
    to_bridge: mpsc::UnboundedSender<FromClient>,
}

ironrdp_core::impl_as_any!(Backend);

impl CliprdrBackend for Backend {
    fn temporary_directory(&self) -> &str {
        ".cliprdr"
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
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
        let files = available_formats
            .iter()
            .find(|f| {
                f.name()
                    .is_some_and(|n| n.value() == ClipboardFormatName::FILE_LIST.value())
            })
            .map(|f| f.id());
        let _ = self.to_bridge.send(FromClient::Copied { forms, files });
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        let _ = self.to_bridge.send(FromClient::FileList {
            files: files.to_vec(),
            clip_data_id,
        });
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let _ = self.to_bridge.send(FromClient::DataRequest(request.format));
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let data = (!response.is_error()).then(|| response.data().to_vec());
        let _ = self.to_bridge.send(FromClient::Data(data));
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        let _ = self.to_bridge.send(FromClient::FileRequest(request));
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        let _ = self.to_bridge.send(FromClient::FileContents {
            stream_id: response.stream_id(),
            data: (!response.is_error()).then(|| response.data().to_vec()),
        });
    }

    fn on_lock(&mut self, _data_id: LockDataId) {}

    fn on_unlock(&mut self, _data_id: LockDataId) {}
}

fn send(events: &Events, message: ClipboardMessage) {
    if let Some(tx) = events.lock().unwrap().as_ref() {
        let _ = tx.send(ServerEvent::Clipboard(message));
    }
}

/// The "mime-types" option: Mutter sends it as `(as)`, the documentation says `as`.
fn mime_list(options: &HashMap<String, OwnedValue>) -> Vec<String> {
    let Some(v) = options.get("mime-types") else {
        return Vec::new();
    };
    if let Ok(list) = Vec::<String>::try_from(v.clone()) {
        return list;
    }
    <(Vec<String>,)>::try_from(v.clone())
        .map(|(list,)| list)
        .unwrap_or_default()
}

/// Bridges the clipboard of one remote desktop session; returns when its signals end. A
/// session that fails to enable it waits for the next one.
async fn bridge(
    remote: RemoteDesktopSessionProxy<'static>,
    from_client: &mut mpsc::UnboundedReceiver<FromClient>,
    events: &Events,
    to_native: &broadcast::Sender<Arc<Content>>,
    files_to_native: &broadcast::Sender<Vec<std::path::PathBuf>>,
) {
    if let Err(e) = remote.enable_clipboard(HashMap::new()).await {
        warn!(%e, "EnableClipboard failed; no clipboard");
        return std::future::pending().await;
    }
    let (Ok(mut owner_changed), Ok(mut transfers)) = (
        remote.receive_selection_owner_changed().await,
        remote.receive_selection_transfer().await,
    ) else {
        warn!("Could not subscribe to the clipboard signals");
        return std::future::pending().await;
    };
    info!("Clipboard enabled");
    // What the RDP client copied: its forms, the GNOME pastes waiting for them (Mutter
    // serials), and the one asked for (the client is asked for one at a time).
    let mut client_forms: Vec<(Form, ClipboardFormatId)> = Vec::new();
    let mut waiting: Vec<(u32, Form)> = Vec::new();
    let mut asked: Option<Form> = None;
    // The forms GNOME's current clipboard has, with their MIME types.
    let mut gnome: Vec<(Form, String)> = Vec::new();
    // What a native client copied, to answer GNOME pastes without a round trip.
    let mut native: Option<Content> = None;
    // Files copied in GNOME, as offered to the client.
    let mut offer = Arc::new(Offer::default());
    // Files copied on the client: its file list format, the fetch under way, the paths once
    // they have arrived, and the GNOME pastes waiting for them.
    let mut client_files: Option<ClipboardFormatId> = None;
    let mut download: Option<Download> = None;
    let mut fetched: Option<Vec<std::path::PathBuf>> = None;
    let mut waiting_files: Vec<(u32, String)> = Vec::new();

    loop {
        tokio::select! {
            Some(sig) = owner_changed.next() => {
                let Ok(args) = sig.args() else { continue };
                let mimes = mime_list(&args.options);
                let session_owns = args
                    .options
                    .get("session-is-owner")
                    .and_then(|v| bool::try_from(v.clone()).ok())
                    .unwrap_or(false);
                debug!(?mimes, session_owns, raw = ?args.options, "GNOME clipboard owner changed");
                if session_owns {
                    continue;
                }
                if let Some(mime) = FILE_MIMES.iter().find(|m| mimes.iter().any(|x| x == *m))
                    && let Some(list) = read_selection(&remote, mime).await
                {
                    let paths = filecopy::parse_uri_list(&String::from_utf8_lossy(&list));
                    if !paths.is_empty() && files_to_native.receiver_count() > 0 {
                        let _ = files_to_native.send(paths.clone());
                    }
                    if !paths.is_empty() {
                        match tokio::task::spawn_blocking(move || Offer::new(&paths)).await {
                            Ok(Ok(o)) => {
                                debug!(files = o.paths.len(), "Offering GNOME files to the client");
                                send(events, ClipboardMessage::SendInitiateFileCopy(o.descriptors.clone()));
                                offer = Arc::new(o);
                                gnome.clear();
                                native = None;
                                continue;
                            }
                            Ok(Err(e)) => warn!(error = format!("{e:#}"), "Cannot offer the copied files"),
                            Err(e) => warn!(%e, "Cannot offer the copied files"),
                        }
                    }
                }
                gnome = forms_of(&mimes);
                native = None;
                if gnome.is_empty() {
                    continue;
                }
                if to_native.receiver_count() > 0 {
                    let c = read_content(&remote, &gnome).await;
                    if !c.is_empty() {
                        let _ = to_native.send(Arc::new(c));
                    }
                }
                debug!(forms = ?gnome, "Offering GNOME's copy to the client");
                let formats = clipform::offer(gnome.iter().map(|(f, _)| *f));
                send(events, ClipboardMessage::SendInitiateCopy(formats));
            }
            Some(sig) = transfers.next() => {
                let Ok(args) = sig.args() else { continue };
                if FILE_MIMES.contains(&args.mime_type.as_str()) && (fetched.is_some() || client_files.is_some()) {
                    if let Some(paths) = &fetched {
                        let ok = write_selection(&remote, args.serial, file_list_text(&args.mime_type, paths).as_bytes()).await;
                        let _ = remote.selection_write_done(args.serial, ok).await;
                    } else if let Some(format) = client_files {
                        if waiting_files.is_empty() && download.is_none() {
                            send(events, ClipboardMessage::SendInitiatePaste(format));
                        }
                        waiting_files.push((args.serial, args.mime_type.to_string()));
                    }
                } else if let Some(form) = form_of(&args.mime_type) {
                    if let Some(c) = &native {
                        let ok = match data_of(c, form) {
                            Some(d) => write_selection(&remote, args.serial, d).await,
                            None => false,
                        };
                        let _ = remote.selection_write_done(args.serial, ok).await;
                    } else if client_forms.iter().any(|(f, _)| *f == form) {
                        waiting.push((args.serial, form));
                        ask(events, &client_forms, &waiting, &mut asked);
                    } else {
                        let _ = remote.selection_write_done(args.serial, false).await;
                    }
                } else {
                    let _ = remote.selection_write_done(args.serial, false).await;
                }
            }
            Some(msg) = from_client.recv() => match msg {
                FromClient::Copied { forms, files } => {
                    native = None;
                    client_forms = forms;
                    client_files = files;
                    (download, fetched, asked) = (None, None, None);
                    for (serial, _) in waiting.drain(..) {
                        let _ = remote.selection_write_done(serial, false).await;
                    }
                    for (serial, _) in waiting_files.drain(..) {
                        let _ = remote.selection_write_done(serial, false).await;
                    }
                    // Mutter rejects an empty list.
                    if client_forms.is_empty() && files.is_none() {
                        continue;
                    }
                    let mut mimes: Vec<&str> = Vec::new();
                    if files.is_some() {
                        mimes.extend(FILE_MIMES);
                    }
                    mimes.extend(client_forms.iter().flat_map(|(f, _)| mimes_of(*f)));
                    let opts = HashMap::from([("mime-types", Value::from(mimes))]);
                    if let Err(e) = remote.set_selection(opts).await {
                        warn!(%e, "SetSelection failed");
                    }
                }
                FromClient::DataRequest(format) => {
                    let wanted = clipform::requested(format)
                        .and_then(|f| gnome.iter().find(|(have, _)| *have == f));
                    let data = match wanted {
                        Some((form, mime)) => read_selection(&remote, mime).await.map(|d| (*form, d)),
                        None => None,
                    };
                    let response = match data {
                        Some((form, d)) => clipform::encode(form, &d),
                        None => FormatDataResponse::new_error(),
                    };
                    send(events, ClipboardMessage::SendFormatData(response.into_owned()));
                }
                FromClient::NativeFiles(paths) => {
                    // A native client's files are fetched before they are offered: pastes
                    // are answered at once.
                    native = None;
                    (client_files, download) = (None, None);
                    for (serial, _) in waiting_files.drain(..) {
                        let _ = remote.selection_write_done(serial, false).await;
                    }
                    fetched = Some(paths);
                    let mimes: Vec<&str> = FILE_MIMES.to_vec();
                    let opts = HashMap::from([("mime-types", Value::from(mimes))]);
                    if let Err(e) = remote.set_selection(opts).await {
                        warn!(%e, "SetSelection failed");
                    }
                }
                FromClient::Native(content) => {
                    (fetched, client_files) = (None, None);
                    let mimes: Vec<&str> = [Form::Text, Form::Html, Form::Png]
                        .into_iter()
                        .filter(|f| data_of(&content, *f).is_some())
                        .flat_map(mimes_of)
                        .copied()
                        .collect();
                    native = Some(content);
                    if mimes.is_empty() {
                        continue;
                    }
                    let opts = HashMap::from([("mime-types", Value::from(mimes))]);
                    if let Err(e) = remote.set_selection(opts).await {
                        warn!(%e, "SetSelection failed");
                    }
                }
                FromClient::FileList { files, clip_data_id } => {
                    if waiting_files.is_empty() {
                        continue;
                    }
                    let total: u64 = files.iter().filter_map(|f| f.file_size).sum();
                    match filecopy::new_download_dir().and_then(|dir| Download::new(&dir, &files, clip_data_id)) {
                        Ok(d) => {
                            info!(files = files.len(), bytes = total, "Fetching the client's files");
                            download = Some(d);
                        }
                        Err(e) => warn!(error = format!("{e:#}"), "Cannot take the client's files"),
                    }
                    step_download(&remote, events, &mut download, &mut fetched, &mut waiting_files).await;
                }
                FromClient::FileContents { stream_id, data } => {
                    let Some(d) = download.as_mut() else { continue };
                    if let Err(e) = d.on_response(stream_id, data.as_deref()) {
                        warn!(error = format!("{e:#}"), "Fetching the client's files failed");
                        download = None;
                    }
                    step_download(&remote, events, &mut download, &mut fetched, &mut waiting_files).await;
                }
                FromClient::FileRequest(req) => {
                    let offer = Arc::clone(&offer);
                    if let Ok(response) = tokio::task::spawn_blocking(move || offer.answer(&req)).await {
                        send(events, ClipboardMessage::SendFileContentsResponse(response));
                    }
                }
                FromClient::Data(data) => {
                    let Some(form) = asked.take() else { continue };
                    let data = data.and_then(|d| clipform::decode(form, &d));
                    let (now, later) = waiting.drain(..).partition(|(_, f)| *f == form);
                    waiting = later;
                    let now: Vec<(u32, Form)> = now;
                    for (serial, _) in now {
                        let ok = match &data {
                            Some(d) => write_selection(&remote, serial, d).await,
                            None => false,
                        };
                        let _ = remote.selection_write_done(serial, ok).await;
                    }
                    ask(events, &client_forms, &waiting, &mut asked);
                }
            },
            else => break,
        }
    }
}

fn mimes_of(form: Form) -> &'static [&'static str] {
    match form {
        Form::Text => TEXT_MIMES,
        Form::Html => &[HTML_MIME],
        Form::Png => &[PNG_MIME],
    }
}

fn form_of(mime: &str) -> Option<Form> {
    [Form::Text, Form::Html, Form::Png]
        .into_iter()
        .find(|f| mimes_of(*f).contains(&mime))
}

/// The forms among GNOME's MIME types, each with the one to read it in.
fn forms_of(mimes: &[String]) -> Vec<(Form, String)> {
    [Form::Text, Form::Html, Form::Png]
        .into_iter()
        .filter_map(|f| {
            let m = mimes_of(f).iter().find(|m| mimes.iter().any(|x| x == *m))?;
            Some((f, (*m).to_owned()))
        })
        .collect()
}

fn data_of(c: &Content, form: Form) -> Option<&[u8]> {
    match form {
        Form::Text => c.text.as_deref().map(str::as_bytes),
        Form::Html => c.html.as_deref().map(str::as_bytes),
        Form::Png => c.png.as_deref(),
    }
}

/// Reads GNOME's copy for native clients. The picture only when there is no text:
/// spreadsheets and the like add one of the text itself.
async fn read_content(
    remote: &RemoteDesktopSessionProxy<'static>,
    forms: &[(Form, String)],
) -> Content {
    let mut c = Content::default();
    for (form, mime) in forms {
        if *form == Form::Png && c.text.is_some() {
            continue;
        }
        let Some(data) = read_selection(remote, mime).await else {
            continue;
        };
        match form {
            Form::Text => c.text = Some(String::from_utf8_lossy(&data).into_owned()),
            Form::Html => c.html = String::from_utf8(data).ok(),
            Form::Png => c.png = Some(data),
        }
    }
    c
}

/// Asks the RDP client for what the first GNOME paste waits for, unless it is busy.
fn ask(
    events: &Events,
    forms: &[(Form, ClipboardFormatId)],
    waiting: &[(u32, Form)],
    asked: &mut Option<Form>,
) {
    if asked.is_some() {
        return;
    }
    let Some((_, form)) = waiting.first() else {
        return;
    };
    if let Some((_, id)) = forms.iter().find(|(f, _)| f == form) {
        *asked = Some(*form);
        send(events, ClipboardMessage::SendInitiatePaste(*id));
    }
}

/// Asks the client for the next part of its files; when they have all arrived (or the fetch
/// failed), answers the GNOME pastes waiting for them.
async fn step_download(
    remote: &RemoteDesktopSessionProxy<'static>,
    events: &Events,
    download: &mut Option<Download>,
    fetched: &mut Option<Vec<std::path::PathBuf>>,
    waiting: &mut Vec<(u32, String)>,
) {
    let next = match download.as_mut().map(Download::next_request) {
        Some(Ok(Some(req))) => {
            send(events, ClipboardMessage::SendFileContentsRequest(req));
            return;
        }
        Some(Ok(None)) => download.take().map(|d| {
            info!(
                bytes = d.bytes,
                items = d.top.len(),
                "The client's files are here"
            );
            d.top
        }),
        Some(Err(e)) => {
            warn!(
                error = format!("{e:#}"),
                "Fetching the client's files failed"
            );
            *download = None;
            None
        }
        None => None,
    };
    *fetched = next;
    for (serial, mime) in waiting.drain(..) {
        let ok = match fetched.as_ref() {
            Some(paths) => write_selection(remote, serial, file_list_text(&mime, paths).as_bytes()).await,
            None => false,
        };
        let _ = remote.selection_write_done(serial, ok).await;
    }
}

/// Paths as GNOME wants them for `mime`.
fn file_list_text(mime: &str, paths: &[std::path::PathBuf]) -> String {
    let uris: Vec<String> = paths.iter().map(|p| filecopy::file_uri(p)).collect();
    if mime == "x-special/gnome-copied-files" {
        format!("copy\n{}", uris.join("\n"))
    } else {
        uris.iter().map(|u| format!("{u}\r\n")).collect()
    }
}

/// Mutter hands out non-blocking pipes; the transfers here run on a blocking thread.
fn set_blocking(fd: &std::os::fd::OwnedFd) {
    use std::os::fd::AsRawFd;
    // SAFETY: fcntl on a descriptor we own.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK);
        }
    }
}

async fn read_selection(remote: &RemoteDesktopSessionProxy<'static>, mime: &str) -> Option<Vec<u8>> {
    let fd = match remote.selection_read(mime).await {
        Ok(fd) => fd,
        Err(e) => {
            warn!(%e, mime, "SelectionRead failed");
            return None;
        }
    };
    let fd: std::os::fd::OwnedFd = fd.into();
    set_blocking(&fd);
    tokio::task::spawn_blocking(move || {
        let mut f = std::fs::File::from(fd).take(MAX_CONTENT as u64 + 1);
        let mut buf = Vec::new();
        if let Err(e) = f.read_to_end(&mut buf) {
            warn!(%e, "Reading the GNOME clipboard failed");
            return None;
        }
        if buf.len() > MAX_CONTENT {
            warn!("What was copied in GNOME is too large to send");
            return None;
        }
        debug!(bytes = buf.len(), "Read the GNOME clipboard");
        Some(buf)
    })
    .await
    .ok()
    .flatten()
}

async fn write_selection(
    remote: &RemoteDesktopSessionProxy<'static>,
    serial: u32,
    data: &[u8],
) -> bool {
    let Ok(fd) = remote.selection_write(serial).await else {
        return false;
    };
    let fd: std::os::fd::OwnedFd = fd.into();
    set_blocking(&fd);
    let bytes = data.to_vec();
    tokio::task::spawn_blocking(move || std::fs::File::from(fd).write_all(&bytes).is_ok())
        .await
        .unwrap_or(false)
}

impl crate::native::SessionClipboard for ClipboardHub {
    fn set(&self, content: Content) {
        let _ = self.to_bridge.send(FromClient::Native(content));
    }

    fn subscribe(&self) -> broadcast::Receiver<Arc<Content>> {
        self.from_session.subscribe()
    }

    fn set_files(&self, paths: Vec<std::path::PathBuf>) {
        let _ = self.to_bridge.send(FromClient::NativeFiles(paths));
    }

    fn subscribe_files(
        &self,
    ) -> Option<broadcast::Receiver<Vec<std::path::PathBuf>>> {
        Some(self.files_from_session.subscribe())
    }
}
