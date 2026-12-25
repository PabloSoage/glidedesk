//! A remote session: frames from the session backend, encoded once, served to the RDP and
//! the native front ends (one client at a time).
//!
//! Session backends:
//! - GNOME (`gnome` feature): a virtual monitor of the headless GNOME Shell through Mutter's
//!   ScreenCast/RemoteDesktop and PipeWire; the desktop follows the client's size.
//! - X11 (`x11` feature): an existing X display (Termux's termux-x11, a Linux desktop),
//!   captured with GetImage/DAMAGE, input through XTEST; its size is the display's.
//! - Windows: the console desktop through Desktop Duplication, input through SendInput; the
//!   monitor's size, or a virtual monitor at the client's (`winvdisplay`).
//!
//! Threads: the tokio runtime runs both front ends and the input task; the capture threads
//! produce frames; the pipeline thread encodes the newest frame and hands it to the output
//! of whichever front end has the client. With several monitors ([`crate::layout`]), each
//! monitor after the first has a capture and a pipeline thread of its own.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Result;
use tokio::sync::{broadcast, watch};
use tracing::{info, warn};

use crate::encoder;
use crate::frame::{CursorEvent, FrameReceiver, Source};
use crate::input::{InputBackend, InputForwarder};
use crate::pipeline::{self, MonitorOutputs, Output, Pipeline};

/// Where the desktop comes from.
#[derive(Clone, Debug)]
pub enum SessionKind {
    #[cfg(feature = "gnome")]
    Gnome,
    #[cfg(feature = "x11")]
    X11 { display: Option<String> },
    #[cfg(target_os = "windows")]
    Windows,
}

pub struct ServeOptions {
    pub session: SessionKind,
    pub pipeline: pipeline::Options,
    pub bind: SocketAddr,
    /// Native protocol (TCP + UDP); `None` turns it off.
    pub native_bind: Option<SocketAddr>,
    /// Where native clients come from: that address, or the system daemon.
    pub native_listen: crate::native::Listen,
    /// Web client (HTTPS + WebRTC); `None` turns it off.
    #[cfg(feature = "web")]
    pub web_bind: Option<SocketAddr>,
    pub gpu: usize,
    /// Video encoder (NVENC, VA-API or software).
    pub encoder: encoder::Choice,
    /// DRM render node for VA-API; the first one when `None`.
    pub render_node: Option<String>,
    pub bitrate: u32,
    pub fps: u32,
    pub width: u32,
    pub height: u32,
    pub username: String,
    pub password: String,
    /// Serve RDP (off with `--auth system` and no password: NLA needs one).
    pub rdp: bool,
    pub state_dir: PathBuf,
    /// GameStream (Moonlight) HTTP and HTTPS addresses; `None` turns it off.
    pub gamestream: Option<(SocketAddr, SocketAddr)>,
    /// Ports native clients may forward.
    pub forward: glidedesk_tunnel::forward::Policy,
    /// Serve a virtual monitor at the client's size (SudoVDA driver) instead of the physical
    /// ones.
    #[cfg(target_os = "windows")]
    pub virtual_display: bool,
}

/// Output index of RDP in the pipeline (the others follow in the order they are added).
const RDP: usize = 0;

/// What a session backend provides to the front ends.
struct Parts {
    source: Box<dyn Source>,
    frames: FrameReceiver,
    cursor: watch::Receiver<Option<CursorEvent>>,
    input: Box<dyn InputBackend>,
    audio: Option<broadcast::Sender<Vec<u8>>>,
    /// The same sound in 7.1 ([`crate::sound::SURROUND_CHANNELS`]), where the session has it.
    surround: Option<broadcast::Sender<Vec<u8>>>,
    clipboard: Option<Box<dyn ironrdp_server::CliprdrServerFactory>>,
    /// The same clipboard for the native front end.
    session_clipboard: Option<Arc<dyn crate::native::SessionClipboard>>,
    /// Size the session starts with.
    size: (u32, u32),
    /// Further monitors, where the session can show them.
    displays: Option<Arc<dyn crate::layout::Displays>>,
    /// Run when the server stops.
    stop: Option<std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>>,
}

#[cfg(feature = "gnome")]
async fn gnome(
    opts: &ServeOptions,
    cuda: Option<Arc<cudarc::driver::CudaContext>>,
) -> Result<Parts> {
    use crate::capture::{Capture, Sinks};
    use crate::mutter;

    let conn = zbus::Connection::session().await?;
    // GLIDEDESK_CURSOR=hidden|embedded for experiments; metadata (client-drawn) by default.
    let cursor_mode = match std::env::var("GLIDEDESK_CURSOR").as_deref() {
        Ok("hidden") => mutter::CursorMode::Hidden,
        Ok("embedded") => mutter::CursorMode::Embedded,
        _ => mutter::CursorMode::Metadata,
    };
    let session = mutter::Session::start(&conn, cursor_mode).await?;
    info!(
        node = session.node_id,
        ?cursor_mode,
        "Virtual monitor ready"
    );
    {
        let conn = conn.clone();
        tokio::spawn(async move { mutter::leave_startup_overview(&conn).await });
    }
    let (w, h) = pipeline::clamp_size(opts.width, opts.height);
    let (tx, rx) = crate::frame::latest_frame();
    let (cursor_tx, cursor_rx) = watch::channel(None);
    let sinks = Sinks {
        frames: tx,
        cursor: Arc::new(cursor_tx),
    };
    let capture = Capture::start(session.node_id, w, h, sinks.clone(), cuda.clone())?;
    let followed = crate::gnome::Followed::new(capture, (w, h));
    let (live_tx, live) = watch::channel(Arc::new(mutter::Live {
        remote: session.remote.clone(),
        stream_path: session.stream_path.clone(),
        screen_cast: session.screen_cast.clone(),
    }));
    // Further monitors: their streams in the same session, input placed on them.
    let placements = crate::gnome::Placements::default();
    let (lost, _) = watch::channel(0);
    let displays = crate::gnome::GnomeDisplays::new(
        conn.clone(),
        live.clone(),
        cursor_mode,
        &sinks,
        cuda.clone(),
        Arc::clone(&placements),
        lost.clone(),
    );
    tokio::spawn(crate::gnome::supervise(
        conn.clone(),
        cursor_mode,
        live_tx,
        Arc::clone(&followed),
        sinks,
        cuda,
        lost,
    ));
    let (audio, surround) = match crate::audio::start() {
        Ok((stereo, surround)) => (Some(stereo), Some(surround)),
        Err(e) => {
            warn!(%e, "No audio");
            (None, None)
        }
    };
    let clipboard = crate::clipboard::ClipboardFactory::spawn(live.clone());
    let hub = clipboard.hub();
    let current = live.clone();
    Ok(Parts {
        source: Box::new(crate::gnome::FollowedSource(followed)),
        frames: rx,
        cursor: cursor_rx,
        input: Box::new(crate::input::MutterInput::new(live, placements)),
        audio,
        surround,
        clipboard: Some(Box::new(clipboard)),
        session_clipboard: Some(Arc::new(hub)),
        size: (w, h),
        displays: Some(Arc::new(displays)),
        stop: Some(Box::pin(async move {
            let remote = current.borrow().remote.clone();
            remote.stop().await.ok();
        })),
    })
}

#[cfg(feature = "x11")]
fn x11(display: Option<&str>, fps: u32) -> Result<Parts> {
    let s = crate::x11session::start(display, fps)?;
    if let Some(d) = display {
        // For the clipboard, and for the apps clients open.
        // SAFETY: at start, before any thread of ours reads the environment.
        unsafe { std::env::set_var("DISPLAY", d) };
    }
    #[cfg(not(target_os = "android"))]
    let session_clipboard = crate::x11clip::X11Clipboard::start()
        .map_err(|e| warn!(e, "No clipboard"))
        .ok()
        .map(|c| Arc::new(c) as Arc<dyn crate::native::SessionClipboard>);
    #[cfg(target_os = "android")]
    let session_clipboard = None;
    Ok(Parts {
        size: s.size,
        source: Box::new(s.source),
        frames: s.frames,
        cursor: s.cursor,
        input: Box::new(s.input),
        audio: crate::pulse::start()
            .map_err(|e| warn!(%e, "No audio"))
            .ok(),
        surround: None,
        clipboard: None,
        session_clipboard,
        displays: None,
        stop: None,
    })
}

#[cfg(target_os = "windows")]
fn windows(
    opts: &ServeOptions,
    cuda: Option<Arc<cudarc::driver::CudaContext>>,
) -> Result<Parts> {
    let (w, h) = pipeline::clamp_size(opts.width, opts.height);
    let s = crate::winsession::start(cuda, opts.virtual_display.then_some((w, h, opts.fps)))?;
    let stop = s.display.clone().map(|d| {
        Box::pin(async move {
            let _ = tokio::task::spawn_blocking(move || d.shutdown()).await;
        }) as std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
    });
    let clipboard = crate::winclip::WinClipboard::start()
        .map_err(|e| warn!(%e, "No clipboard"))
        .ok();
    Ok(Parts {
        size: s.size,
        source: Box::new(s.source),
        frames: s.frames,
        cursor: s.cursor,
        input: Box::new(s.input),
        audio: crate::winaudio::start()
            .map_err(|e| warn!(error = format!("{e:#}"), "No audio"))
            .ok(),
        surround: None,
        clipboard: clipboard
            .clone()
            .map(|c| Box::new(c) as Box<dyn ironrdp_server::CliprdrServerFactory>),
        session_clipboard: clipboard.map(|c| Arc::new(c) as Arc<dyn crate::native::SessionClipboard>),
        displays: None,
        stop,
    })
}

pub async fn serve(opts: ServeOptions) -> Result<()> {
    let (backend, cuda) = encoder::select(
        opts.encoder,
        opts.gpu,
        opts.render_node.clone(),
        opts.fps,
        opts.bitrate,
    )?;
    let hevc = backend.supports_hevc();
    info!(encoder = backend.name(), hevc, "Video encoder");
    // VA-API: the GNOME capture hands over VA surfaces converted on the GPU.
    #[cfg(feature = "gnome")]
    if let Some(node) = backend.vaapi_import() {
        crate::capture::import_to_vaapi(node);
    }
    // AMF and QSV on Windows: Desktop Duplication hands over D3D11 textures.
    #[cfg(target_os = "windows")]
    if backend.d3d11_input() {
        crate::wind3d::enable();
    }
    // The encoders of further monitors: the same kind, on the same GPU context.
    let encoders: crate::layout::EncoderFactory = {
        let (name, cuda, node) = (backend.name(), cuda.clone(), opts.render_node.clone());
        let (fps, bitrate) = (opts.fps, opts.bitrate);
        Arc::new(move || encoder::another(name, hevc, cuda.as_ref(), node.clone(), fps, bitrate))
    };

    let parts = match &opts.session {
        #[cfg(feature = "gnome")]
        SessionKind::Gnome => gnome(&opts, cuda).await?,
        #[cfg(feature = "x11")]
        SessionKind::X11 { display } => {
            drop(cuda);
            x11(display.as_deref(), opts.fps)?
        }
        #[cfg(target_os = "windows")]
        SessionKind::Windows => windows(&opts, cuda)?,
    };
    let shared = Arc::new(pipeline::Shared::default());
    *shared.current_size.lock().unwrap() = parts.size;

    crate::rdp::ensure_identity(&opts.state_dir)?;
    let (rdp_output, rdp_server) = crate::rdp::new(Arc::clone(&shared), RDP);
    let mut outputs: Vec<Box<dyn Output>> = vec![Box::new(rdp_output)];
    // The outputs of the front ends for further monitors, in the same order.
    let mut monitor_outputs: Vec<Option<Arc<dyn MonitorOutputs>>> =
        vec![Some(rdp_server.monitors())];
    let native = match opts.native_bind {
        Some(bind) => {
            let (output, server) = crate::native::new(
                Arc::clone(&shared),
                outputs.len(),
                bind,
                opts.native_listen.clone(),
            )
            .await?;
            outputs.push(Box::new(output));
            monitor_outputs.push(Some(server.monitors()));
            Some((server, bind))
        }
        None => None,
    };
    #[cfg(feature = "web")]
    let web = match opts.web_bind {
        Some(bind) => {
            let (output, server) =
                crate::web::new(Arc::clone(&shared), outputs.len(), bind).await?;
            outputs.push(Box::new(output));
            monitor_outputs.push(None);
            Some((server, bind))
        }
        None => None,
    };
    let gamestream_stream = match opts.gamestream {
        Some((http_bind, _)) => {
            let (output, stream) = crate::gamestream::stream::new(
                Arc::clone(&shared),
                outputs.len(),
                http_bind.ip(),
                crate::gamestream::stream::Ports::from_http(http_bind.port()),
                hevc,
                parts.audio.clone(),
                parts.surround.clone(),
            )?;
            outputs.push(Box::new(output));
            monitor_outputs.push(None);
            Some(stream)
        }
        None => None,
    };
    #[cfg(feature = "web")]
    let max_bitrate = opts.pipeline.max_bitrate;
    tokio::spawn(
        crate::layout::Manager {
            shared: Arc::clone(&shared),
            displays: parts.displays.clone(),
            encoders,
            outputs: monitor_outputs,
            opts: opts.pipeline.clone(),
        }
        .run(),
    );
    let pipeline = Pipeline::new(
        Arc::clone(&shared),
        parts.source,
        parts.frames,
        backend,
        outputs,
        opts.pipeline,
    );
    let pipeline_thread = std::thread::Builder::new()
        .name("pipeline".into())
        .spawn(move || pipeline.run())?;

    let auth_limiter = Arc::new(crate::auth::RateLimiter::new());
    let apps = crate::apps::Runner::new(opts.state_dir.clone());
    let input = InputForwarder::spawn(parts.input);
    let rdp_front = crate::rdp::Front {
        bind: opts.bind,
        username: opts.username.clone(),
        password: opts.password.clone(),
        state_dir: opts.state_dir.clone(),
        cursor: parts.cursor.clone(),
        audio: parts.audio.clone(),
        input: input.clone(),
        clipboard: parts.clipboard,
        auth_limiter: Arc::clone(&auth_limiter),
        monitors: if parts.displays.is_some() {
            crate::layout::MAX_MONITORS
        } else {
            1
        },
    };
    let rdp_on = opts.rdp;
    let rdp = async move {
        if rdp_on {
            rdp_server.run(rdp_front).await
        } else {
            std::future::pending().await
        }
    };
    let native_limiter = Arc::clone(&auth_limiter);
    let native = async {
        match native {
            Some((server, bind)) => {
                server
                    .run(crate::native::Front {
                        bind,
                        username: opts.username.clone(),
                        password: opts.password.clone(),
                        state_dir: opts.state_dir.clone(),
                        hevc,
                        cursor: parts.cursor.clone(),
                        audio: parts.audio.clone(),
                        input: input.clone(),
                        clipboard: parts.session_clipboard.clone(),
                        jobs: crate::sendfiles::listen(),
                        auth_limiter: native_limiter,
                        apps: Arc::clone(&apps),
                        forward: opts.forward,
                    })
                    .await
            }
            None => std::future::pending().await,
        }
    };
    #[cfg(feature = "web")]
    let web_limiter = Arc::clone(&auth_limiter);
    #[cfg(feature = "web")]
    let web_apps = Arc::clone(&apps);
    #[cfg(feature = "web")]
    let web = async {
        match web {
            Some((server, bind)) => {
                server
                    .run(crate::web::Front {
                        bind,
                        username: opts.username.clone(),
                        password: opts.password.clone(),
                        state_dir: opts.state_dir.clone(),
                        hevc,
                        max_bitrate,
                        cursor: parts.cursor.clone(),
                        audio: parts.audio.clone(),
                        input: input.clone(),
                        clipboard: parts.session_clipboard.clone(),
                        auth_limiter: web_limiter,
                        apps: Arc::clone(&web_apps),
                    })
                    .await
            }
            None => std::future::pending().await,
        }
    };
    #[cfg(not(feature = "web"))]
    let web = std::future::pending::<Result<()>>();
    let gamestream = async {
        match opts.gamestream {
            Some((http_bind, https_bind)) => {
                crate::gamestream::run(crate::gamestream::Front {
                    http_bind,
                    https_bind,
                    state_dir: opts.state_dir.clone(),
                    password: opts.password.clone(),
                    auth_limiter: Arc::clone(&auth_limiter),
                    hevc,
                    stream: gamestream_stream,
                    apps: Some(Arc::clone(&apps)),
                    input: Some(input.clone()),
                })
                .await
            }
            None => std::future::pending().await,
        }
    };
    let r = tokio::select! {
        r = rdp => r,
        r = native => r,
        r = web => r,
        r = gamestream => r,
    };
    shared.stop.store(true, Ordering::Relaxed);
    let _ = pipeline_thread.join();
    if let Some(stop) = parts.stop {
        stop.await;
    }
    r
}
