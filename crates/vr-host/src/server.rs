//! The network side of the driver: logins and control messages over TLS, tracking and
//! feedback over UDP.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use glidedesk_proto::crypto::{Direction, ReplayWindow};
use glidedesk_proto::limit::{Gate, Pending, RateLimiter};
use glidedesk_proto::vr::{self, ClientMsg, Feedback, ServerMsg, Skeleton, Tracking, VideoFormat};
use glidedesk_proto::{MAX_LOGIN_MSG, fec, read_msg, read_msg_max, write_msg};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, info, warn};

use crate::config::{self, Config};
use crate::gpu::Gpu;
use crate::hub::{Hub, Link};

/// How long a new connection has to log in.
const LOGIN_TIME: Duration = Duration::from_secs(10);
/// The client pings every second: without one for this long it is gone.
const SILENCE: Duration = Duration::from_secs(5);

type Identity = (
    Vec<rustls::pki_types::CertificateDer<'static>>,
    rustls::pki_types::PrivateKeyDer<'static>,
);

/// The certificate and key of this computer (made on the first use).
fn identity(dir: &Path) -> Result<Identity> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let (cert, key) = (dir.join("vr-cert.pem"), dir.join("vr-key.pem"));
    if !cert.exists() || !key.exists() {
        std::fs::create_dir_all(dir)?;
        let ck = rcgen::generate_simple_self_signed(vec!["glidedesk".into()])?;
        std::fs::write(&cert, ck.cert.pem())?;
        glidedesk_proto::tls::write_private(&key, ck.signing_key.serialize_pem().as_bytes())?;
    }
    let certs = CertificateDer::pem_file_iter(&cert)?.collect::<Result<Vec<_>, _>>()?;
    Ok((certs, PrivateKeyDer::from_pem_file(&key)?))
}

/// SHA-256 of this computer's certificate, for the user to compare.
pub fn fingerprint() -> Result<String> {
    let (certs, _) = identity(&config::dir())?;
    let cert = certs.first().context("empty certificate")?;
    Ok(hex::encode(ring::digest::digest(
        &ring::digest::SHA256,
        cert,
    )))
}

fn tls(dir: &Path) -> Result<Arc<rustls::ServerConfig>> {
    let (certs, key) = identity(dir)?;
    Ok(glidedesk_proto::tls::server_config(certs, key)?)
}

/// Opens the GPU and the ports and starts the threads. SteamVR's driver and glidedesk-vr's
/// test server both begin here.
pub fn start() -> Result<Arc<Hub>> {
    let config = Config::load()?;
    let bind = SocketAddr::from((Ipv4Addr::UNSPECIFIED, config.port()));
    let tls = tls(&config::dir())?;
    info!(sha256 = fingerprint()?, "Certificate");
    let udp = {
        let s = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
        let _ = s.set_send_buffer_size(4 << 20);
        let _ = s.set_recv_buffer_size(1 << 20);
        s.bind(&bind.into())
            .with_context(|| format!("binding UDP {bind}"))?;
        UdpSocket::from(s)
    };
    udp.set_read_timeout(Some(Duration::from_millis(500)))?;
    let tcp = std::net::TcpListener::bind(bind).with_context(|| format!("binding TCP {bind}"))?;
    tcp.set_nonblocking(true)?;
    let gpu = Gpu::new(&config.gpu)?;
    let hub = Hub::new(
        gpu,
        udp,
        config::load_headset(),
        config.send_mbps.unwrap_or(900),
    )?;

    let h = Arc::clone(&hub);
    std::thread::Builder::new()
        .name("vr-udp".into())
        .spawn(move || udp_loop(&h))?;
    let h = Arc::clone(&hub);
    std::thread::Builder::new()
        .name("vr-control".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(r) => r,
                Err(e) => return warn!(%e, "No runtime"),
            };
            runtime.block_on(async {
                let sound = crate::winaudio::start()
                    .inspect_err(|e| warn!(error = format!("{e:#}"), "No sound"))
                    .ok();
                if let Some(s) = &sound {
                    tokio::spawn(sound_task(Arc::clone(&h), s.subscribe()));
                }
                tokio::select! {
                    r = accept_loop(&h, tcp, tls, config, sound.is_some()) => {
                        if let Err(e) = r {
                            warn!(error = format!("{e:#}"), "Not listening any more");
                        }
                    }
                    () = async {
                        while !h.stopped() {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                    } => {}
                }
            });
        })?;
    info!(%bind, "Waiting for the computer with the headset");
    Ok(hub)
}

async fn sound_task(hub: Arc<Hub>, mut rx: broadcast::Receiver<Vec<u8>>) {
    let mut seq = 0;
    loop {
        match rx.recv().await {
            Ok(block) => hub.send_audio(&mut seq, &block),
            Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

async fn accept_loop(
    hub: &Arc<Hub>,
    tcp: std::net::TcpListener,
    tls: Arc<rustls::ServerConfig>,
    config: Config,
    audio: bool,
) -> Result<()> {
    let tcp = TcpListener::from_std(tcp)?;
    let acceptor = tokio_rustls::TlsAcceptor::from(tls);
    let shared = Arc::new((config, RateLimiter::new()));
    let gate = Gate::new();
    loop {
        let (stream, peer) = match tcp.accept().await {
            Ok(c) => c,
            Err(e) => {
                debug!(%e, "Accepting a connection failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Some(pending) = gate.enter(peer.ip()) else {
            continue;
        };
        let _ = stream.set_nodelay(true);
        let (hub, acceptor, shared) = (Arc::clone(hub), acceptor.clone(), Arc::clone(&shared));
        tokio::spawn(async move {
            if let Err(e) =
                connection(&hub, stream, (peer, pending), &acceptor, &shared.0, &shared.1, audio)
                    .await
            {
                info!(%peer, reason = format!("{e:#}"), "Headset disconnected");
            }
        });
    }
}

async fn connection(
    hub: &Arc<Hub>,
    stream: TcpStream,
    (peer, pending): (SocketAddr, Pending),
    acceptor: &tokio_rustls::TlsAcceptor,
    config: &Config,
    limiter: &RateLimiter,
    audio: bool,
) -> Result<()> {
    let (stream, hello) = tokio::time::timeout(LOGIN_TIME, async {
        let mut s = acceptor.accept(stream).await.context("TLS handshake")?;
        let m: ClientMsg = read_msg_max(&mut s, MAX_LOGIN_MSG).await?;
        anyhow::Ok((s, m))
    })
    .await
    .context("no login in time")??;
    let (mut rd, mut wr) = tokio::io::split(stream);
    let ClientMsg::Hello {
        version,
        password,
        headset,
        stream,
    } = hello
    else {
        bail!("expected Hello");
    };
    let deny = if let Err(wait) = limiter.attempt(peer.ip()) {
        Some(format!(
            "too many failed attempts; try again in {:.0}s",
            wait.as_secs_f64().max(1.0)
        ))
    } else if !config.check_password(&password) {
        Some("wrong password".to_owned())
    } else if version != vr::VERSION {
        Some(format!(
            "VR protocol version {version}, this side has {}: update both",
            vr::VERSION
        ))
    } else {
        limiter.record_success(peer.ip());
        None
    };
    if let Some(reason) = deny {
        write_msg(&mut wr, &ServerMsg::Denied(reason.clone())).await?;
        bail!("denied: {reason}");
    }
    drop(pending);
    let format = VideoFormat::new(&headset, &stream);
    let (key, token): ([u8; 32], [u8; 16]) = (glidedesk_proto::random(), glidedesk_proto::random());
    let (tx, mut rx) = mpsc::unbounded_channel();
    let link = Arc::new(Link::new(&key, token, tx, stream));
    hub.set_headset(&headset);
    if let Err(e) = hub.connect(Arc::clone(&link), &format) {
        write_msg(&mut wr, &ServerMsg::Denied(format!("{e:#}"))).await?;
        return Err(e);
    }
    info!(%peer, video = ?format.size(), picture = ?format.eye, refresh = headset.refresh, "Headset connected");
    let r = async {
        write_msg(
            &mut wr,
            &ServerMsg::Welcome {
                key,
                token,
                video: format,
                audio,
            },
        )
        .await?;
        let send = async {
            while let Some(m) = rx.recv().await {
                let last = matches!(m, ServerMsg::Denied(_));
                write_msg(&mut wr, &m).await?;
                if last {
                    bail!("ended by this side");
                }
            }
            Ok(())
        };
        let receive = async {
            loop {
                let m = tokio::time::timeout(SILENCE, read_msg::<_, ClientMsg>(&mut rd))
                    .await
                    .context("nothing heard from the client")??;
                match m {
                    ClientMsg::Hello { .. } => bail!("second Hello"),
                    ClientMsg::Headset(h) => hub.set_headset(&h),
                    ClientMsg::RequestKeyframe => link.request_keyframe(),
                    ClientMsg::InvalidateFrames { first } => link.invalidate(first),
                    ClientMsg::LinkReport {
                        received,
                        lost,
                        frames_lost,
                    } => link.report(received, lost, frames_lost),
                    ClientMsg::Ping { t_us } => {
                        let _ = link.control.send(ServerMsg::Pong { t_us });
                    }
                }
            }
        };
        tokio::select! { r = send => r, r = receive => r }
    }
    .await;
    hub.disconnect(&link);
    r
}

fn udp_loop(hub: &Arc<Hub>) {
    crate::raise_thread_priority();
    let mut buf = vec![0u8; 2048];
    let mut of: Option<Arc<Link>> = None;
    let mut window = ReplayWindow::default();
    while !hub.stopped() {
        // (Windows also reports here that an earlier packet found nobody listening.)
        let Ok((n, from)) = hub.udp.recv_from(&mut buf) else {
            continue;
        };
        let Some(link) = hub.link() else { continue };
        if !of.as_ref().is_some_and(|l| Arc::ptr_eq(l, &link)) {
            window = ReplayWindow::default();
            of = Some(Arc::clone(&link));
        }
        let Some((seq, plain)) = link.key.open(Direction::ToServer, &buf[..n]) else {
            continue;
        };
        if !window.accept(seq) {
            continue;
        }
        match plain.first() {
            Some(&fec::HELLO) if fec::parse_hello(&plain) == Some(link.token) => {
                let mut peer = link.peer.lock().unwrap();
                if *peer != Some(from) {
                    debug!(%from, "Media path open");
                    *peer = Some(from);
                    link.request_keyframe();
                }
            }
            Some(&vr::TRACKING) => {
                if let Some(t) = vr::body::<Tracking>(&plain) {
                    hub.tracking(&t);
                }
            }
            Some(&vr::SKELETON) => {
                if let Some(s) = vr::body::<Skeleton>(&plain) {
                    hub.skeleton(&s);
                }
            }
            Some(&vr::FEEDBACK) => {
                if let Some(f) = vr::body::<Feedback>(&plain) {
                    hub.vsync.feedback(f.wait_us);
                }
            }
            _ => {}
        }
    }
}
