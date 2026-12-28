//! Client of the native low-latency protocol (`glidedesk-proto`, ADR-0004).
//!
//! The control channel is TLS over TCP; video and audio arrive over UDP, sealed with the
//! session key the server sends at login. Video frames are rebuilt from their Reed-Solomon
//! shards and go to the same [`VideoSink`] as RDP's; a frame that cannot be rebuilt makes
//! the client ask for an IDR and skip frames until it arrives (decoding P-frames without
//! their reference would only show garbage).
//!
//! With several monitors (protocol version 6, [`NativeOptions::monitors`]) the video of each
//! monitor is a stream of its own: its own frames, losses and acknowledgements.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use glidedesk_proto::crypto::{Direction, PacketKey, ReplayWindow};
use glidedesk_proto::files::Purpose;
use glidedesk_proto::limit::LOGIN_TIME;
use glidedesk_proto::{ClientMsg, Codec, InputEvent, ServerMsg, VideoMsg, clip, fec, files, link};
use glidedesk_tunnel::folder::Folders;
use glidedesk_tunnel::forward::Forwards;
use glidedesk_tunnel::mux::{Mux, Side};
use glidedesk_tunnel::usb::Shares;
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::gfx::SharedSink;
use crate::session::Input;

/// While waiting for an IDR, ask again after this long (longer on a link where the answer
/// takes longer).
const KEYFRAME_RETRY: Duration = Duration::from_millis(150);
/// The server answers a ping every second: after this long without a word the connection is
/// gone (another network, a computer that slept), whatever TCP still hopes for.
const SILENCE: Duration = Duration::from_secs(8);
/// How long a session whose connection was lost is looked for, and how long each try takes.
const RESUME_FOR: Duration = Duration::from_secs(10 * 60);
const RESUME_TRY: Duration = Duration::from_secs(4);
/// A frame with no packet for this long when the server says it sent it is not coming.
const SYNC_QUIET: Duration = Duration::from_millis(15);
/// With frames waiting for the decoder, look this often whether they can be acknowledged.
const ACK_POLL: Duration = Duration::from_millis(2);
/// Logged in and nothing over UDP for this long: something on the way blocks it.
const NO_MEDIA: Duration = Duration::from_secs(4);
/// What the user reads then, instead of a black window and a round trip that looks fine.
const NO_MEDIA_WARNING: &str = "no video: UDP from the server does not arrive (a firewall?)";
/// Socket buffers for UDP: a large frame arrives as a burst of hundreds of packets.
pub const UDP_BUFFER: usize = 8 << 20;
/// How often the link is reported to the server (version 4), pinged and shown.
const LINK_PERIOD: Duration = Duration::from_secs(1);

/// What the media task counts for the link report.
#[derive(Default)]
struct LinkCount {
    packets: link::LossCounter,
    frames_lost: u32,
}

pub struct NativeOptions {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub width: u16,
    pub height: u16,
    /// Codecs the platform decodes, preferred first.
    pub codecs: Vec<Codec>,
    /// Refresh rate of the client's display.
    pub refresh: u32,
    /// Which server certificate to accept.
    pub trust: crate::trust::Trust,
    /// Open this app of the server instead of the desktop (protocol version 3); the session
    /// ends when the app does.
    pub app: Option<String>,
    /// Show the desktop on these monitors (servers from version 6): monitor 0, with the size
    /// above, and the others ([`crate::gfx::VideoSink::reset_monitor`] and the rest). Empty
    /// or one: a single-monitor session.
    pub monitors: Vec<glidedesk_proto::Monitor>,
    /// Ports to forward (servers from version 7); more can be added during the session.
    pub forwards: Forwards,
    /// USB devices of this side to plug into the server; more can be added at any time.
    pub usb: Shares,
    /// Folders of either side to mount in the other; the same.
    pub folders: Folders,
    /// Where the files that the server sends go (`None`: it cannot send any).
    pub downloads: Option<std::path::PathBuf>,
}

/// Accepts the server's self-signed certificate if [`Trust`](crate::trust::Trust) does, and
/// remembers what it saw.
#[derive(Debug)]
struct Pin {
    trust: crate::trust::Trust,
    seen: std::sync::Mutex<Option<[u8; 32]>>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let fp = crate::trust::fingerprint(end_entity.as_ref());
        *self.seen.lock().unwrap() = Some(fp);
        self.trust
            .check(&fp)
            .map(|()| rustls::client::danger::ServerCertVerified::assertion())
            .map_err(rustls::Error::General)
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        // TLS 1.3 only (`glidedesk_proto::tls`).
        Err(rustls::Error::General("TLS 1.2 is not spoken".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn input_event(i: Input) -> Option<ClientMsg> {
    Some(match i {
        Input::MouseMove { x, y } => ClientMsg::Input(InputEvent::MouseMove { x, y }),
        Input::MouseButton { button, pressed } => ClientMsg::Input(InputEvent::MouseButton {
            // The wire numbers buttons from 1: left, right, middle, back, forward.
            button: match button {
                0 => 1,
                1 => 3,
                2 => 2,
                b => b + 1,
            },
            down: pressed,
        }),
        Input::Wheel { vertical, units } => ClientMsg::Input(InputEvent::Wheel { vertical, units }),
        Input::Key {
            scancode,
            extended,
            pressed,
        } => ClientMsg::Input(InputEvent::Key {
            scancode: scancode as u8,
            extended,
            down: pressed,
        }),
        Input::Unicode { ch, pressed } => {
            ClientMsg::Input(InputEvent::Unicode { ch, down: pressed })
        }
        Input::Resize { width, height } => ClientMsg::Resize {
            width: width.min(u32::from(u16::MAX)) as u16,
            height: height.min(u32::from(u16::MAX)) as u16,
        },
        Input::Clipboard(text) => ClientMsg::Clipboard(text),
        // All but the first are handled by the session loop.
        Input::Disconnect
        | Input::Files(_)
        | Input::Content(_)
        | Input::SendFiles(_)
        | Input::Microphone(_)
        | Input::Voice(_) => return None,
    })
}

/// What the video waits for before frames can be decoded again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wait {
    Nothing,
    /// An IDR (the first one, or the server could not do better).
    Keyframe,
    /// A frame with the recovery flag, after an [`ClientMsg::InvalidateFrames`].
    Recovery,
}

/// The video of one monitor, as the media task follows it.
struct Stream {
    monitor: u8,
    frames: fec::Reassembler,
    /// Until the first IDR, and after a lost frame until the server's recovery frame (or an
    /// IDR), P-frames cannot be decoded. Either can be lost too: a keyframe is asked for
    /// while waiting too long.
    wait: Wait,
    asked: Instant,
    /// Received frames not acknowledged yet, oldest first.
    held: std::collections::VecDeque<u32>,
    /// What the server is told, also over UDP.
    reports: Vec<Vec<u8>>,
}

impl Stream {
    fn new(monitor: u8) -> Self {
        Self {
            monitor,
            frames: fec::Reassembler::default(),
            wait: Wait::Keyframe,
            asked: Instant::now(),
            held: std::collections::VecDeque::new(),
            reports: Vec::new(),
        }
    }

    fn send(&mut self, ctl: &mpsc::UnboundedSender<ClientMsg>, msg: VideoMsg) {
        self.reports.extend(fec::report_packet(self.monitor, &msg));
        let _ = ctl.send(msg.for_monitor(self.monitor));
    }

    /// Acts on what the reassembler found; returns the frames delivered and lost.
    fn handle(
        &mut self,
        events: Vec<fec::Event>,
        invalidation: bool,
        sink: &SharedSink,
        ctl: &mpsc::UnboundedSender<ClientMsg>,
        spread_total: &mut Duration,
        retry: Duration,
    ) -> (u32, u32) {
        let (mut got, mut lost) = (0, 0);
        for ev in events {
            match ev {
                fec::Event::Frame {
                    frame_id,
                    keyframe,
                    recovery,
                    data,
                    spread,
                } => {
                    got += 1;
                    *spread_total += spread;
                    if keyframe || (recovery && self.wait == Wait::Recovery) {
                        if self.wait != Wait::Nothing {
                            debug!(monitor = self.monitor, frame_id, keyframe, "Recovered");
                        }
                        self.wait = Wait::Nothing;
                    }
                    if self.wait == Wait::Nothing {
                        let mut sink = sink.lock().unwrap();
                        if self.monitor == 0 {
                            sink.frame(&data);
                        } else {
                            sink.frame_monitor(self.monitor, &data);
                        }
                    } else if self.asked.elapsed() > retry {
                        self.asked = Instant::now();
                        self.wait = Wait::Keyframe;
                        self.send(ctl, VideoMsg::RequestKeyframe);
                    }
                    self.held.push_back(frame_id);
                }
                fec::Event::Lost { frame_id } => {
                    lost += 1;
                    debug!(monitor = self.monitor, frame_id, "Frame lost");
                    match self.wait {
                        // Version 2: the server stops referencing it. (The wait for recovery
                        // keeps its start: a keyframe is still asked for if recovery takes
                        // too long.)
                        Wait::Nothing | Wait::Recovery if invalidation => {
                            if self.wait == Wait::Nothing {
                                self.asked = Instant::now();
                            }
                            self.wait = Wait::Recovery;
                            self.send(ctl, VideoMsg::InvalidateFrames { first: frame_id });
                        }
                        Wait::Nothing => {
                            self.wait = Wait::Keyframe;
                            self.asked = Instant::now();
                            self.send(ctl, VideoMsg::RequestKeyframe);
                        }
                        _ if self.asked.elapsed() > retry => {
                            self.wait = Wait::Keyframe;
                            self.asked = Instant::now();
                            self.send(ctl, VideoMsg::RequestKeyframe);
                        }
                        _ => {}
                    }
                }
            }
        }
        (got, lost)
    }

    /// Acknowledges the received frames the decoder has caught up with. One may still be
    /// decoding, so the server can already send the next one.
    fn release_acks(&mut self, sink: &SharedSink, ctl: &mpsc::UnboundedSender<ClientMsg>) {
        if self.held.is_empty() {
            return;
        }
        let backlog = {
            let sink = sink.lock().unwrap();
            if self.monitor == 0 {
                sink.backlog()
            } else {
                sink.backlog_monitor(self.monitor)
            }
        };
        let waiting = backlog.saturating_sub(1);
        while self.held.len() > waiting {
            let Some(frame_id) = self.held.pop_front() else {
                break;
            };
            self.send(ctl, VideoMsg::FrameAck { frame_id });
        }
    }
}

/// A server that speaks an older protocol refused ours: the fingerprint of its certificate
/// (already accepted for this connection) and the newest version it named.
#[derive(Debug)]
struct OldServer([u8; 32], Option<u32>);

impl std::fmt::Display for OldServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the server speaks an older protocol version")
    }
}

impl std::error::Error for OldServer {}

/// The connection was lost with the session open.
#[derive(Debug)]
struct Lost;

impl std::fmt::Display for Lost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the connection was lost")
    }
}

impl std::error::Error for Lost {}

/// What goes on in the next connection when one is lost.
#[derive(Default)]
struct Resume {
    /// The session, and the certificate of its server.
    session: Option<([u8; 16], [u8; 32])>,
    /// The size last asked for.
    size: Option<(u16, u16)>,
    microphone: bool,
}

impl Resume {
    fn note(&mut self, i: &Input) {
        match i {
            Input::Resize { width, height } => {
                let side = |v: u32| v.min(u32::from(u16::MAX)) as u16;
                self.size = Some((side(*width), side(*height)));
            }
            Input::Microphone(on) => self.microphone = *on,
            _ => {}
        }
    }
}

/// Waits until the server of a lost connection answers again. An error if the session is no
/// longer this client's: it must not be taken from whoever opened it meanwhile.
async fn find_again(opts: &NativeOptions, token: [u8; 16]) -> Result<()> {
    let since = Instant::now();
    loop {
        let tried = Instant::now();
        // A tunnel is only for the session of its token.
        match tokio::time::timeout(
            RESUME_TRY,
            attach(&opts.host, opts.port, &opts.trust, token),
        )
        .await
        {
            Ok(Ok(Ok(tunnel))) => {
                tunnel.mux.close();
                return Ok(());
            }
            Ok(Ok(Err(reason))) => {
                bail!("the connection was lost, and the session with it: {reason}")
            }
            Ok(Err(e)) => debug!(error = format!("{e:#}"), "Not there yet"),
            Err(_) => debug!("No answer yet"),
        }
        if since.elapsed() > RESUME_FOR {
            return Err(Lost.into());
        }
        tokio::time::sleep(Duration::from_secs(1).saturating_sub(tried.elapsed())).await;
    }
}

/// Runs a session until the server closes it or `input` sends [`Input::Disconnect`]. If the
/// connection is lost it connects again, unless another client has the session by then.
/// Returns the SHA-256 fingerprint of the server certificate (to pin next time).
pub async fn run(
    mut opts: NativeOptions,
    sink: SharedSink,
    mut input: mpsc::UnboundedReceiver<Input>,
) -> Result<[u8; 32]> {
    let mut version = glidedesk_proto::VERSION;
    let mut resume = Resume::default();
    loop {
        let r = session(&opts, &sink, &mut input, version, &mut resume).await;
        let lost = r.as_ref().is_err_and(|e| e.is::<Lost>());
        // Sessions have tokens from version 7.
        if let Some((token, fingerprint)) = resume.session
            && lost
            && version >= 7
        {
            warn!("Connection lost: connecting again");
            sink.lock()
                .unwrap()
                .link_warning(Some("connection lost, connecting again"));
            opts.trust.pinned = Some(fingerprint);
            {
                let found = find_again(&opts, token);
                tokio::pin!(found);
                loop {
                    tokio::select! {
                        r = &mut found => break r?,
                        i = input.recv() => match i {
                            None | Some(Input::Disconnect) => return Ok(fingerprint),
                            Some(i) => resume.note(&i),
                        },
                    }
                }
            }
            sink.lock().unwrap().link_warning(None);
            info!("Connected again");
            if let Some(size) = resume.size {
                (opts.width, opts.height) = size;
            }
            continue;
        }
        let old = match &r {
            Err(e) => e.downcast_ref::<OldServer>().map(|o| (o.0, o.1)),
            Ok(_) => None,
        };
        let Some((fingerprint, newest)) = old else {
            return r;
        };
        // glidedesk 0.3.0 says "server speaks 1 to 1", 0.3.1 "1 to 2"; anything else, the
        // oldest. The certificate was just accepted, so it is not asked about again.
        version = newest
            .filter(|&v| (glidedesk_proto::MIN_VERSION..version).contains(&v))
            .unwrap_or(glidedesk_proto::MIN_VERSION);
        info!(version, "Older server: speaking its protocol version");
        opts.trust.pinned = Some(fingerprint);
    }
}

/// The newest version in a refusal like "protocol version 3, server speaks 1 to 2".
fn newest_version(reason: &str) -> Option<u32> {
    reason.rsplit(' ').next()?.parse().ok()
}

/// A TLS connection to a glidedesk server, its address, and the fingerprint of its
/// certificate (which `trust` accepted).
pub async fn connect_tls(
    host: &str,
    port: u16,
    trust: &crate::trust::Trust,
) -> Result<(
    tokio_rustls::client::TlsStream<TcpStream>,
    SocketAddr,
    [u8; 32],
)> {
    let tcp = TcpStream::connect((host, port))
        .await
        .with_context(|| format!("connecting to {host}:{port}"))?;
    tcp.set_nodelay(true)?;
    let server = tcp.peer_addr()?;
    let provider = glidedesk_proto::tls::provider();
    let pin = Arc::new(Pin {
        trust: trust.clone(),
        seen: std::sync::Mutex::new(None),
        provider: Arc::clone(&provider),
    });
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(pin.clone())
        .with_no_client_auth();
    let name = rustls::pki_types::ServerName::try_from("glidedesk")?;
    let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .context("TLS handshake")?;
    let fingerprint = pin.seen.lock().unwrap().context("no server certificate")?;
    Ok((tls, server, fingerprint))
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Keeps the session's second connection, which carries the forwarded ports, for as long as
/// there are any.
async fn tunnel(
    (host, port): (String, u16),
    trust: crate::trust::Trust,
    token: [u8; 16],
    version: u32,
    forwards: Forwards,
    usb: Shares,
    folders: Folders,
) {
    let too_old = "this server is too old to share folders (it needs glidedesk 0.8)";
    let mut wait = Duration::from_secs(1);
    loop {
        tokio::select! {
            () = forwards.wanted() => {}
            () = usb.wanted() => {}
            () = folders.wanted() => if version < 8 {
                folders.fail_all(too_old);
                continue;
            }
        }
        if version < 7 {
            let reason = "this server is too old for it (it needs glidedesk 0.7)";
            forwards.fail_all(reason);
            usb.fail_all(reason);
            continue;
        }
        let up = Instant::now();
        match attach(&host, port, &trust, token).await {
            Ok(Ok(Tunnel {
                mux,
                incoming,
                takes_usb,
            })) => {
                info!("Tunnel open");
                let usb = async {
                    if takes_usb {
                        usb.run(mux.clone()).await;
                    }
                    loop {
                        usb.wanted().await;
                        usb.fail_all(
                            "this server does not take USB devices (its --usb allows them)",
                        );
                    }
                };
                let folders = async {
                    if version >= 8 {
                        folders.run(mux.clone()).await;
                    }
                    loop {
                        folders.wanted().await;
                        folders.fail_all(too_old);
                    }
                };
                tokio::select! {
                    // Ends with the connection; refuses each port if the server does.
                    () = forwards.run(mux.clone(), incoming) => {}
                    () = usb => {}
                    () = folders => {}
                }
                mux.close();
                info!("Tunnel closed");
            }
            Ok(Err(refused)) => {
                warn!(reason = refused, "The server refused the tunnel");
                forwards.fail_all(&refused);
                usb.fail_all(&refused);
                folders.fail_all(&refused);
                continue;
            }
            Err(e) => warn!(error = format!("{e:#}"), "No tunnel"),
        }
        wait = if up.elapsed() > Duration::from_secs(30) {
            Duration::from_secs(1)
        } else {
            (wait * 2).min(Duration::from_secs(30))
        };
        tokio::time::sleep(wait).await;
    }
}

struct Tunnel {
    mux: Mux,
    incoming: mpsc::Receiver<glidedesk_tunnel::mux::Incoming>,
    takes_usb: bool,
}

/// Opens it; the inner error is a refusal, which trying again would not change.
async fn attach(
    host: &str,
    port: u16,
    trust: &crate::trust::Trust,
    token: [u8; 16],
) -> Result<std::result::Result<Tunnel, String>> {
    let (mut tls, ..) = tokio::time::timeout(LOGIN_TIME, connect_tls(host, port, trust))
        .await
        .context("no answer")??;
    if !glidedesk_proto::tls::is_post_quantum(tls.get_ref().1) {
        return Ok(Err(
            "the server did not agree on post-quantum encryption, which tunnels need".into(),
        ));
    }
    glidedesk_proto::write_msg(&mut tls, &ClientMsg::Attach { token }).await?;
    let answer = tokio::time::timeout(LOGIN_TIME, glidedesk_proto::read_msg(&mut tls))
        .await
        .context("no answer")??;
    Ok(match answer {
        ServerMsg::Attached { usb, .. } => {
            let (mux, incoming) = Mux::start(tls, Side::Client);
            Ok(Tunnel {
                mux,
                incoming,
                takes_usb: usb,
            })
        }
        ServerMsg::Denied(reason) => Err(reason),
        other => bail!("unexpected answer {other:?}"),
    })
}

async fn session(
    opts: &NativeOptions,
    sink: &SharedSink,
    input: &mut mpsc::UnboundedReceiver<Input>,
    version: u32,
    resume: &mut Resume,
) -> Result<[u8; 32]> {
    let invalidation = version >= 2;
    let (tls, server, fingerprint) = connect_tls(&opts.host, opts.port, &opts.trust).await?;
    let encryption = glidedesk_proto::tls::describe(tls.get_ref().1);
    let (mut rd, mut wr) = tokio::io::split(tls);

    glidedesk_proto::write_msg(
        &mut wr,
        &ClientMsg::Hello {
            version,
            user: opts.username.clone(),
            password: opts.password.clone(),
            width: opts.width,
            height: opts.height,
            codecs: opts.codecs.clone(),
            refresh: opts.refresh,
        },
    )
    .await?;
    let (key, token, codec, width, height) = match glidedesk_proto::read_msg(&mut rd).await? {
        ServerMsg::Welcome {
            key,
            token,
            codec,
            width,
            height,
            ..
        } => (key, token, codec, width, height),
        ServerMsg::Denied(reason)
            if version > glidedesk_proto::MIN_VERSION && reason.starts_with("protocol version") =>
        {
            return Err(OldServer(fingerprint, newest_version(&reason)).into());
        }
        ServerMsg::Denied(reason) => bail!("the server refused the login: {reason}"),
        other => bail!("unexpected first message {other:?}"),
    };
    info!(?codec, width, height, version, encryption, "Logged in");
    resume.session = Some((token, fingerprint));
    let _tunnel = AbortOnDrop(tokio::spawn(tunnel(
        (opts.host.clone(), opts.port),
        // The server just accepted, whatever was trusted before.
        crate::trust::Trust {
            pinned: Some(fingerprint),
            ..opts.trust.clone()
        },
        token,
        version,
        opts.forwards.clone(),
        opts.usb.clone(),
        opts.folders.clone(),
    )));
    sink.lock()
        .unwrap()
        .reset(u32::from(width), u32::from(height), codec);
    // Version 5: HEVC 4:4:4 where this client shows it. Sent before the UDP hello, so the
    // server usually knows before its first picture (if not, it starts over with a
    // keyframe).
    if version >= 5 && codec == Codec::Hevc && sink.lock().unwrap().yuv444() {
        info!("Asking for HEVC 4:4:4");
        glidedesk_proto::write_msg(&mut wr, &ClientMsg::Formats { yuv444: true }).await?;
    }
    if let Some(app) = &opts.app {
        if version < 3 {
            bail!("this server is too old to open apps (it needs glidedesk 0.4 or newer)");
        }
        glidedesk_proto::write_msg(&mut wr, &ClientMsg::OpenApp(app.clone())).await?;
    }
    if opts.monitors.len() > 1 {
        if version >= 6 {
            info!(
                monitors = opts.monitors.len(),
                "Asking for several monitors"
            );
            glidedesk_proto::write_msg(&mut wr, &ClientMsg::Monitors(opts.monitors.clone()))
                .await?;
        } else {
            warn!(
                version,
                "This server shows one monitor (several need protocol version 6)"
            );
            sink.lock().unwrap().layout(&opts.monitors[..1]);
        }
    }

    let key = Arc::new(PacketKey::new(&key));
    let udp = {
        let s = socket2::Socket::new(
            socket2::Domain::for_address(server),
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )?;
        let _ = s.set_recv_buffer_size(UDP_BUFFER);
        let any: SocketAddr = if server.is_ipv4() {
            "0.0.0.0:0".parse()?
        } else {
            "[::]:0".parse()?
        };
        s.bind(&any.into())?;
        s.set_nonblocking(true)?;
        UdpSocket::from_std(s.into())?
    };
    // Not connected: a server with several addresses, or behind something that changes its
    // port, answers from another one. What counts is the seal of each packet.
    let udp = Arc::new(udp);

    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<ClientMsg>();
    let media_flowing = Arc::new(AtomicBool::new(false));
    let counts = Arc::new(std::sync::Mutex::new(LinkCount::default()));
    // The last round trip, in microseconds.
    let trip = Arc::new(AtomicU64::new(0));

    // The number of the last packet sent: one never repeats under the same key.
    let sent = Arc::new(AtomicU64::new(0));

    // UDP hello until media flows, then a keepalive every second (NAT mappings).
    let hello = {
        let (udp, key, flowing, sent) = (
            Arc::clone(&udp),
            Arc::clone(&key),
            Arc::clone(&media_flowing),
            Arc::clone(&sent),
        );
        tokio::spawn(async move {
            loop {
                let seq = sent.fetch_add(1, Ordering::Relaxed) + 1;
                let p = key.seal(Direction::ToServer, seq, &fec::hello_packet(&token));
                let _ = udp.send_to(&p, server).await;
                let wait = if flowing.load(Ordering::Relaxed) {
                    1000
                } else {
                    100
                };
                tokio::time::sleep(Duration::from_millis(wait)).await;
            }
        })
    };

    // Media.
    let media = {
        let (udp, key, sink, ctl) = (
            Arc::clone(&udp),
            Arc::clone(&key),
            sink.clone(),
            ctl_tx.clone(),
        );
        let flowing = Arc::clone(&media_flowing);
        let counts = Arc::clone(&counts);
        let (sent, trip) = (Arc::clone(&sent), Arc::clone(&trip));
        tokio::spawn(async move {
            let report = |s: &mut Stream| {
                for p in s.reports.drain(..) {
                    let seq = sent.fetch_add(1, Ordering::Relaxed) + 1;
                    // Lost or not sent, it goes over TCP too.
                    let _ = udp.try_send_to(&key.seal(Direction::ToServer, seq, &p), server);
                }
            };
            let mut buf = vec![0u8; 2048];
            let mut replay = ReplayWindow::default();
            // Monitor 0, and the others as their first packets come (version 6).
            let mut streams = vec![Stream::new(0)];
            // GLIDEDESK_DROP=PERCENT throws away that share of the packets, to test recovery.
            let drop: u64 = std::env::var("GLIDEDESK_DROP")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let mut rng = 0x9e37_79b9_7f4a_7c15u64;
            let (mut got, mut lost, mut since) = (0u32, 0u32, Instant::now());
            // Time the frames took to arrive (first packet to last), for the statistics.
            let mut spread_total = Duration::ZERO;
            loop {
                let received = if streams.iter().all(|s| s.held.is_empty()) {
                    udp.recv_from(&mut buf).await
                } else {
                    match tokio::time::timeout(ACK_POLL, udp.recv_from(&mut buf)).await {
                        Ok(r) => r,
                        Err(_) => {
                            for s in &mut streams {
                                s.release_acks(&sink, &ctl);
                                report(s);
                            }
                            continue;
                        }
                    }
                };
                let Ok((n, _)) = received else {
                    continue;
                };
                let Some((seq, plain)) = key.open(Direction::ToClient, &buf[..n]) else {
                    continue;
                };
                if !replay.accept(seq) {
                    continue;
                }
                if drop > 0 {
                    rng ^= rng << 13;
                    rng ^= rng >> 7;
                    rng ^= rng << 17;
                    if rng % 100 < drop {
                        continue;
                    }
                }
                // Counted after the simulated losses, so GLIDEDESK_DROP shows in the reports.
                counts.lock().unwrap().packets.packet(seq);
                flowing.store(true, Ordering::Relaxed);
                let video = match fec::video_monitor(&plain) {
                    Some(m) => Some((m, None)),
                    // The server waits for acknowledgements: frames it sent that have not
                    // come (and are not still coming) are lost.
                    None => fec::parse_sync_monitor(&plain).map(|(m, last)| (m, Some(last))),
                };
                if let Some((monitor, sync)) = video {
                    let i = match streams.iter().position(|s| s.monitor == monitor) {
                        Some(i) => i,
                        // More than any server has.
                        None if streams.len() >= 16 => continue,
                        None => {
                            streams.push(Stream::new(monitor));
                            streams.len() - 1
                        }
                    };
                    let stream = &mut streams[i];
                    let events = match sync {
                        None => stream.frames.push(&plain),
                        Some(last) => stream.frames.sync(last, SYNC_QUIET),
                    };
                    let trip = Duration::from_micros(trip.load(Ordering::Relaxed));
                    let retry = KEYFRAME_RETRY.max(trip.min(Duration::from_secs(1)) * 3 / 2);
                    let (g, l) =
                        stream.handle(events, invalidation, &sink, &ctl, &mut spread_total, retry);
                    got += g;
                    lost += l;
                    counts.lock().unwrap().frames_lost += l;
                } else if plain.first() == Some(&fec::AUDIO)
                    && let Some((_, pcm)) = fec::parse_audio(&plain)
                {
                    sink.lock().unwrap().audio(pcm);
                }
                for s in &mut streams {
                    s.release_acks(&sink, &ctl);
                    report(s);
                }
                if since.elapsed() >= Duration::from_secs(5) {
                    info!(
                        frames = got,
                        lost,
                        arrival_ms = format!(
                            "{:.2}",
                            spread_total.as_secs_f64() * 1000.0 / f64::from(got.max(1))
                        ),
                        "Media"
                    );
                    (got, lost, since) = (0, 0, Instant::now());
                    spread_total = Duration::ZERO;
                }
            }
        })
    };

    // Server messages are read by a task of their own: `read_msg` is not cancel safe, and a
    // message cut by another branch of the select below would lose the stream's framing.
    let (srv_tx, mut srv_rx) = mpsc::unbounded_channel();
    let heard = Arc::new(std::sync::Mutex::new(Instant::now()));
    let hears = Arc::clone(&heard);
    let reader = tokio::spawn(async move {
        loop {
            let m = glidedesk_proto::read_msg::<_, ServerMsg>(&mut rd).await;
            *hears.lock().unwrap() = Instant::now();
            let end = m.is_err();
            if srv_tx.send(m).is_err() || end {
                break;
            }
        }
    });

    // Control: server messages in, client messages out, and once a second the link.
    let mut tick = tokio::time::interval(LINK_PERIOD);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut rtt: Option<Duration> = None;
    let mut filter = link::QualityFilter::default();
    let mut shown: Option<String> = None;
    let began = Instant::now();
    // Files: ours as offered to the server, and the server's being fetched.
    let mut offers = files::Offers::default();
    let mut downloads = files::Downloads::default();
    let mut copied = clip::Assembly::default();
    let mut copies = 0u32;
    // The microphone: whether the user wants it, whether the server takes it.
    let (mut mic_wanted, mut mic_on, mut voice_seq) = (false, false, 0u32);
    if resume.microphone && version >= 7 {
        mic_wanted = true;
        let _ = ctl_tx.send(ClientMsg::Microphone(true));
    }
    let silent = async {
        loop {
            let left = SILENCE.saturating_sub(heard.lock().unwrap().elapsed());
            if left.is_zero() {
                break;
            }
            tokio::time::sleep(left).await;
        }
    };
    let talk = async {
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let (sample, frames_lost) = {
                        let mut c = counts.lock().unwrap();
                        (c.packets.take(), std::mem::take(&mut c.frames_lost))
                    };
                    if version >= 4
                        && let Some(s) = sample
                        && let Err(e) = glidedesk_proto::write_msg(
                            &mut wr,
                            &ClientMsg::LinkReport { received: s.received, lost: s.lost },
                        )
                        .await
                    {
                        break Err(e.into());
                    }
                    if let Err(e) =
                        glidedesk_proto::write_msg(&mut wr, &ClientMsg::Ping { t_us: now_us() }).await
                    {
                        break Err(e.into());
                    }
                    let stats = link::LinkStats {
                        loss: sample.map_or(0.0, |s| s.fraction()),
                        frames_lost,
                        rtt,
                    };
                    let quality = filter.update(stats.quality()).unwrap_or(filter.shown());
                    let blocked =
                        !media_flowing.load(Ordering::Relaxed) && began.elapsed() >= NO_MEDIA;
                    let warning = if blocked {
                        Some(NO_MEDIA_WARNING.to_owned())
                    } else if quality == link::Quality::Good {
                        None
                    } else {
                        // The numbers of this second, under the level the filter keeps.
                        stats.warning().or_else(|| shown.clone())
                    };
                    if warning != shown {
                        if let Some(w) = &warning {
                            info!(warning = w.as_str(), "Link");
                        }
                        sink.lock().unwrap().link_warning(warning.as_deref());
                        shown = warning;
                    }
                }
                msg = srv_rx.recv() => match msg.unwrap_or_else(|| {
                    Err(glidedesk_proto::Error::Io(std::io::ErrorKind::UnexpectedEof.into()))
                }) {
                    Ok(ServerMsg::Size { width, height }) => {
                        info!(width, height, "Desktop size");
                        sink.lock().unwrap().reset(u32::from(width), u32::from(height), codec);
                    }
                    Ok(ServerMsg::Layout(monitors)) => {
                        info!(?monitors, "Monitors");
                        sink.lock().unwrap().layout(&monitors);
                    }
                    Ok(ServerMsg::MonitorSize { monitor, width, height }) => {
                        info!(monitor, width, height, "Monitor size");
                        sink.lock()
                            .unwrap()
                            .reset_monitor(monitor, u32::from(width), u32::from(height), codec);
                    }
                    Ok(ServerMsg::Cursor(c)) => sink.lock().unwrap().cursor(&c),
                    Ok(ServerMsg::Pong { t_us }) => {
                        let us = now_us().saturating_sub(t_us);
                        debug!(rtt_us = us, "Pong");
                        rtt = Some(Duration::from_micros(us));
                        trip.store(us, Ordering::Relaxed);
                    }
                    Ok(ServerMsg::Clipboard(text)) => {
                        sink.lock().unwrap().content(clip::Content::text(text));
                    }
                    Ok(ServerMsg::Clip(part)) => {
                        if let Some(c) = copied.push(part) {
                            sink.lock().unwrap().content(c);
                        }
                    }
                    Ok(ServerMsg::Denied(reason)) => break Err(anyhow::anyhow!(reason)),
                    Ok(ServerMsg::Apps(names)) => {
                        info!(?names, "Apps on the server");
                        sink.lock().unwrap().apps(&names);
                    }
                    Ok(ServerMsg::AppStarted(name)) => info!(name, "App open"),
                    Ok(ServerMsg::Files { id, entries }) => {
                        let step = downloads.start(Purpose::Paste, id, entries, &files_cache());
                        after(step, &ctl_tx, sink);
                    }
                    Ok(ServerMsg::Send { id, entries }) => match &opts.downloads {
                        Some(dir) => {
                            info!(bytes = files::total(&entries), "The server sends files");
                            after(downloads.start(Purpose::Keep, id, entries, dir), &ctl_tx, sink);
                        }
                        None => {
                            let error = Some("this client takes no files".to_owned());
                            let _ = ctl_tx.send(ClientMsg::Received { id, error });
                        }
                    },
                    Ok(ServerMsg::FileData(data)) => after(downloads.on_data(&data), &ctl_tx, sink),
                    Ok(ServerMsg::Received { id, error }) => {
                        offers.remove(id);
                        let note = match error {
                            None => "Files sent".to_owned(),
                            Some(e) => format!("Files not sent: {e}"),
                        };
                        info!("{note}");
                        sink.lock().unwrap().notice(&note);
                    }
                    Ok(ServerMsg::Microphone { error }) => {
                        // Turned off again meanwhile: nothing to do.
                        if let Some(e) = error {
                            (mic_wanted, resume.microphone) = (false, false);
                            sink.lock().unwrap().notice(&format!("No microphone: {e}"));
                        } else if mic_wanted {
                            mic_on = true;
                        }
                        sink.lock().unwrap().microphone(mic_on);
                    }
                    Ok(ServerMsg::FileRead(r)) => {
                        let offer = offers.get(r.id);
                        let ctl = ctl_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let _ = ctl.send(ClientMsg::FileData(files::answer(offer.as_deref(), &r)));
                        });
                    }
                    Ok(ServerMsg::AppExited { name, reason }) if opts.app.as_deref() == Some(name.as_str()) => {
                        break match reason {
                            None => {
                                info!(name, "The app ended");
                                Ok(())
                            }
                            Some(r) => Err(anyhow::anyhow!("{name}: {r}")),
                        };
                    }
                    Ok(other) => warn!(?other, "Unexpected message"),
                    Err(e) => break Err(anyhow::Error::from(e).context("control channel")),
                },
                out = ctl_rx.recv() => {
                    if let Some(m) = out
                        && let Err(e) = glidedesk_proto::write_msg(&mut wr, &m).await
                    {
                        break Err(e.into());
                    }
                }
                i = async { input.recv().await.inspect(|i| resume.note(i)) } => match i {
                    Some(Input::Voice(pcm)) => {
                        if mic_on {
                            voice_seq = voice_seq.wrapping_add(1);
                            let seq = sent.fetch_add(1, Ordering::Relaxed) + 1;
                            let packet = fec::audio_packet(voice_seq, &pcm);
                            let _ = udp.send_to(&key.seal(Direction::ToServer, seq, &packet), server).await;
                        }
                    }
                    Some(Input::Microphone(on)) => {
                        if version >= 7 {
                            mic_wanted = on;
                            let _ = ctl_tx.send(ClientMsg::Microphone(on));
                        } else if on {
                            sink.lock().unwrap().notice("This server is too old to take the microphone");
                        }
                        if !on || version < 7 {
                            mic_on = false;
                            sink.lock().unwrap().microphone(false);
                        }
                    }
                    Some(Input::Content(c)) => {
                        if version >= 7 && !c.is_plain() {
                            copies = copies.wrapping_add(1);
                            match c.into_parts(copies) {
                                Some(parts) => parts.for_each(|p| {
                                    let _ = ctl_tx.send(ClientMsg::Clip(p));
                                }),
                                None => warn!("What was copied is too large to send"),
                            }
                        } else if let Some(text) = c.text {
                            let _ = ctl_tx.send(ClientMsg::Clipboard(text));
                        }
                    }
                    Some(i @ (Input::Files(_) | Input::SendFiles(_))) => {
                        let (paths, purpose, since) = match i {
                            Input::SendFiles(p) => (p, Purpose::Keep, 7),
                            Input::Files(p) => (p, Purpose::Paste, 4),
                            _ => unreachable!(),
                        };
                        if version < since {
                            if purpose == Purpose::Keep {
                                sink.lock().unwrap().notice("This server is too old to take files");
                            }
                            continue;
                        }
                        let offer = match tokio::task::spawn_blocking(move || files::Offer::new(&paths)).await {
                            Ok(Ok(o)) => o,
                            Ok(Err(e)) => {
                                warn!(%e, "Cannot offer the files");
                                if purpose == Purpose::Keep {
                                    sink.lock().unwrap().notice(&format!("Files not sent: {e}"));
                                }
                                continue;
                            }
                            Err(_) => continue,
                        };
                        let entries = offer.entries.clone();
                        debug!(files = entries.len(), bytes = offer.bytes(), ?purpose, "Offering files");
                        let id = offers.add(purpose, offer);
                        let _ = ctl_tx.send(match purpose {
                            Purpose::Paste => ClientMsg::Files { id, entries },
                            Purpose::Keep => {
                                sink.lock().unwrap().notice("Sending files");
                                ClientMsg::Send { id, entries }
                            }
                        });
                    }
                    other => match other.and_then(input_event) {
                        Some(m) => {
                            if let Err(e) = glidedesk_proto::write_msg(&mut wr, &m).await {
                                break Err(e.into());
                            }
                        }
                        None => break Ok(()),
                    },
                },
            }
        }
    };
    let result = tokio::select! {
        r = talk => r.map_err(|e| if gone(&e) { e.context(Lost) } else { e }),
        () = silent => Err(Lost.into()),
    };
    hello.abort();
    media.abort();
    reader.abort();
    if result.is_ok() {
        // Leaving on purpose: close TLS properly so the server sees a clean end.
        let _ = tokio::io::AsyncWriteExt::shutdown(&mut wr).await;
    }
    result.map(|()| fingerprint)
}

/// Whether the network ended the session, and not the server: that closes it.
fn gone(e: &anyhow::Error) -> bool {
    use std::io::ErrorKind::*;
    let io = e
        .chain()
        .find_map(|c| match c.downcast_ref::<glidedesk_proto::Error>() {
            Some(glidedesk_proto::Error::Io(e)) => Some(e.kind()),
            _ => c.downcast_ref::<std::io::Error>().map(std::io::Error::kind),
        });
    matches!(
        io,
        Some(TimedOut | ConnectionAborted | NetworkDown | NetworkUnreachable | HostUnreachable)
    )
}

/// Where the server's copied files are fetched to (one fresh folder per copy).
fn files_cache() -> std::path::PathBuf {
    std::env::temp_dir().join("glidedesk-clipboard")
}

/// A picture copied in the session as a file, for platforms where apps want one.
pub fn save_picture(png: &[u8]) -> std::io::Result<std::path::PathBuf> {
    let path = files::new_folder(&files_cache())?.join("picture.png");
    std::fs::write(&path, png)?;
    Ok(path)
}

/// Goes on with a transfer from the server: asks for the next range of its files, or hands
/// them over once they have all arrived.
fn after(step: files::Step, ctl: &mpsc::UnboundedSender<ClientMsg>, sink: &SharedSink) {
    match step {
        files::Step::Read(r) => {
            let _ = ctl.send(ClientMsg::FileRead(r));
        }
        files::Step::Done {
            id,
            purpose,
            paths,
            bytes,
        } => {
            info!(bytes, ?purpose, "The server's files are here");
            if purpose == Purpose::Paste {
                sink.lock().unwrap().files(paths);
            } else {
                sink.lock().unwrap().received(paths);
                let _ = ctl.send(ClientMsg::Received { id, error: None });
            }
        }
        files::Step::Failed { id, purpose, error } => {
            warn!(%error, "Fetching the server's files failed");
            if purpose == Purpose::Keep {
                let error = Some(error.to_string());
                let _ = ctl.send(ClientMsg::Received { id, error });
            }
        }
        files::Step::Nothing => {}
    }
}

fn now_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod version_tests {
    #[test]
    fn reads_the_newest_version_from_a_refusal() {
        assert_eq!(
            super::newest_version("protocol version 3, server speaks 1 to 2"),
            Some(2)
        );
        assert_eq!(super::newest_version("wrong user name or password"), None);
    }
}
