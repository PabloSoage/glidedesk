//! One connection: tracking out, video in, and when to show it.
//!
//! Latency is measured, not guessed: every frame comes back with the time its head pose was
//! sampled, so the client knows how long passes from a movement to the picture that shows
//! it, and asks SteamVR to predict the head that far ahead. What the prediction misses, the
//! headset's own compositor corrects: each picture is submitted with the pose it was
//! rendered with.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use glidedesk_client::trust::Trust;
use glidedesk_proto::crypto::{Direction, PacketKey, ReplayWindow};
use glidedesk_proto::vr::{
    self, ClientMsg, Feedback, FrameHeader, MAX_TRACKERS, ServerMsg, Skeleton, StreamSettings,
    Tracking,
};
use glidedesk_proto::{fec, link, read_msg, write_msg};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::headset::Device;
use crate::video::{Decoder, Gpu, Picture, Pictures};

/// How often poses are sent: SteamVR on the other side takes the newest when a frame starts.
const TRACKING_PERIOD: Duration = Duration::from_micros(2500);
/// While waiting for a frame that can be decoded, ask for a keyframe after this long.
const KEYFRAME_RETRY: Duration = Duration::from_millis(100);
/// Movement-to-picture time assumed until it is measured, and the most predicted ahead.
const FIRST_LATENCY_US: u32 = 50_000;
const MOST_AHEAD_US: u32 = 120_000;

pub struct Options {
    pub host: String,
    pub port: u16,
    pub password: String,
    pub trust: Trust,
    pub stream: StreamSettings,
    pub gpu: String,
    pub sound: bool,
    /// Stop after this long.
    pub seconds: Option<u64>,
    /// Save the picture shown at the end here.
    pub save: Option<PathBuf>,
    /// Drop this share of the packets (tests).
    pub drop: f32,
}

/// A received frame waiting for the decoder.
struct Coded {
    frame_id: u32,
    keyframe: bool,
    data: Vec<u8>,
    spread: Duration,
}

/// A second of measurements.
#[derive(Default)]
struct Stats {
    shown: u32,
    repeated: u32,
    skipped: u32,
    latency: Vec<u32>,
    render: Vec<u32>,
    encode: Vec<u32>,
    spread: Vec<u32>,
    decode: Vec<u32>,
    wait: Vec<u32>,
    bytes: usize,
    frames_lost: u32,
}

/// The pictures in use. One lock for both, so that the decoder never takes one that is on
/// its way from ready to shown.
#[derive(Default)]
struct Screen {
    ready: Option<Picture>,
    /// Index of the picture being shown.
    showing: Option<usize>,
    /// Those the GPU is working on.
    drawing: Vec<usize>,
}

/// A frame the GPU is decoding and drawing.
struct Drawing {
    index: usize,
    frame_id: u32,
    header: FrameHeader,
    begin: Instant,
    bytes: usize,
    spread: Duration,
}

struct Shared {
    device: Arc<dyn Device>,
    key: PacketKey,
    seq: AtomicU64,
    udp: std::net::UdpSocket,
    start: Instant,
    stop: AtomicBool,
    control: mpsc::UnboundedSender<ClientMsg>,
    /// From sampling a pose to showing its picture (microseconds, smoothed).
    latency: AtomicU32,
    /// How far ahead SteamVR on the other side predicts the controllers by itself.
    horizon: AtomicU32,
    coded: Mutex<VecDeque<Coded>>,
    arrived: Condvar,
    screen: Mutex<Screen>,
    packets: Mutex<link::LossCounter>,
    lost_frames: AtomicU32,
    need_keyframe: AtomicBool,
    stats: Mutex<Stats>,
    /// What ended the session, if not the user.
    failure: Mutex<Option<anyhow::Error>>,
}

impl Shared {
    fn now_us(&self) -> u64 {
        // Never 0: the server takes it for "before everything".
        self.start.elapsed().as_micros() as u64 + 1
    }

    fn send(&self, plain: &[u8]) {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let _ = self
            .udp
            .send(&self.key.seal(Direction::ToServer, seq, plain));
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn end(&self, why: Option<anyhow::Error>) {
        if let Some(e) = why {
            self.failure.lock().unwrap().get_or_insert(e);
        }
        self.stop.store(true, Ordering::Relaxed);
        self.arrived.notify_all();
    }

    /// Runs `f` on a thread of its own; its failure ends the session.
    fn spawn(
        self: &Arc<Self>,
        name: &str,
        f: impl FnOnce(&Self) -> Result<()> + Send + 'static,
    ) -> Result<std::thread::JoinHandle<()>> {
        let s = Arc::clone(self);
        Ok(std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                driver_glidedesk::raise_thread_priority();
                if let Err(e) = f(&s) {
                    s.end(Some(e));
                }
            })?)
    }
}

/// Follows `sample` slowly: one odd frame must not move the prediction.
fn smooth(value: &AtomicU32, sample: u32) {
    let old = value.load(Ordering::Relaxed) as f32;
    value.store(
        (old + (sample as f32 - old) * 0.05) as u32,
        Ordering::Relaxed,
    );
}

/// Connects and stays connected until the user, the headset or the other side ends it.
/// `known` gets the server's certificate fingerprint once the password was accepted.
pub fn run(opts: &Options, device: Arc<dyn Device>, known: impl FnOnce(&[u8; 32])) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(connect(opts, device, known))
}

async fn connect(
    opts: &Options,
    device: Arc<dyn Device>,
    known: impl FnOnce(&[u8; 32]),
) -> Result<()> {
    let (tls, server, fingerprint) =
        glidedesk_client::native::connect_tls(&opts.host, opts.port, &opts.trust).await?;
    let (mut rd, mut wr) = tokio::io::split(tls);
    let mut headset = device.headset();
    // What the game renders is the stream's business, not what SteamVR recommends for this
    // computer's GPU.
    headset.render = opts.stream.eye;
    let hello = ClientMsg::Hello {
        version: vr::VERSION,
        password: opts.password.clone(),
        headset: headset.clone(),
        stream: opts.stream,
    };
    write_msg(&mut wr, &hello).await?;
    let (key, token, format, audio) = match read_msg(&mut rd).await? {
        ServerMsg::Welcome {
            key,
            token,
            video,
            audio,
        } => (key, token, video, audio),
        ServerMsg::Denied(why) => bail!("the other computer refused: {why}"),
        other => bail!("unexpected answer {other:?}"),
    };
    known(&fingerprint);
    info!(
        headset = headset.model,
        refresh = headset.refresh,
        picture = ?format.eye,
        video = ?format.size(),
        ten_bit = format.ten_bit,
        "Connected"
    );

    let gpu = Gpu::new(device.adapter(), &opts.gpu)?;
    let pictures = Arc::new(Pictures::new(&gpu, &format)?);
    let mut decoder = Decoder::new(&gpu, &format)?;
    let (control, mut outgoing) = mpsc::unbounded_channel();
    let shared = Arc::new(Shared {
        device: Arc::clone(&device),
        key: PacketKey::new(&key),
        seq: AtomicU64::new(1),
        udp: open_udp(server)?,
        start: Instant::now(),
        stop: AtomicBool::new(false),
        control,
        latency: AtomicU32::new(FIRST_LATENCY_US),
        horizon: AtomicU32::new(0),
        coded: Mutex::default(),
        arrived: Condvar::new(),
        screen: Mutex::default(),
        packets: Mutex::default(),
        lost_frames: AtomicU32::new(0),
        need_keyframe: AtomicBool::new(false),
        stats: Mutex::default(),
        failure: Mutex::default(),
    });

    // The stream must live as long as the session; it is not Send, so it stays here.
    let sound = (audio && opts.sound)
        .then(|| {
            crate::audio::start()
                .inspect_err(|e| warn!(error = format!("{e:#}"), "No sound"))
                .ok()
        })
        .flatten();
    let player = sound.as_ref().map(|(p, _)| p.clone());
    let hello = fec::hello_packet(&token);
    let drop = opts.drop;
    let p = Arc::clone(&pictures);
    let p2 = Arc::clone(&pictures);
    // No room: at most one frame waits for the GPU to end the one before.
    let (drawing, drawn) = sync_channel(0);
    let threads = [
        shared.spawn("vr-tracking", move |s| track(s, &hello))?,
        shared.spawn("vr-network", move |s| receive(s, player.as_ref(), drop))?,
        shared.spawn("vr-decoder", move |s| decode(s, &mut decoder, &p, &drawing))?,
        {
            let (gpu, p) = (gpu.clone(), Arc::clone(&pictures));
            shared.spawn("vr-finisher", move |s| finish(s, &gpu, &p, &drawn))?
        },
        {
            let save = opts.save.clone();
            shared.spawn("vr-display", move |s| {
                display(s, &gpu, &p2, save.as_deref())
            })?
        },
    ];

    let r = async {
        let mut second = tokio::time::interval(Duration::from_secs(1));
        second.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut ticks = 0u64;
        loop {
            tokio::select! {
                m = outgoing.recv() => {
                    if let Some(m) = m {
                        write_msg(&mut wr, &m).await?;
                    }
                }
                _ = second.tick() => {
                    if shared.stopped() || opts.seconds.is_some_and(|s| ticks >= s) {
                        return Ok(());
                    }
                    ticks += 1;
                    let sample = shared.packets.lock().unwrap().take();
                    let frames_lost = shared.lost_frames.swap(0, Ordering::Relaxed);
                    if let Some(s) = sample {
                        let m = ClientMsg::LinkReport { received: s.received, lost: s.lost, frames_lost };
                        write_msg(&mut wr, &m).await?;
                    }
                    write_msg(&mut wr, &ClientMsg::Ping { t_us: shared.now_us() }).await?;
                    let mut now = device.headset();
                    now.render = opts.stream.eye;
                    if now != headset {
                        info!(ipd_mm = now.ipd * 1000.0, refresh = now.refresh, "The headset changed");
                        headset = now;
                        write_msg(&mut wr, &ClientMsg::Headset(headset.clone())).await?;
                    }
                    report(&shared, sample);
                }
            }
        }
    };
    let incoming = async {
        loop {
            // Not cancelled half way through a message: this future lives as long as `r`.
            match read_msg(&mut rd)
                .await
                .context("the other computer closed the connection")?
            {
                ServerMsg::Haptic {
                    hand,
                    seconds,
                    hz,
                    amplitude,
                } => device.haptic(hand, seconds, hz, amplitude),
                ServerMsg::Denied(why) => bail!("the other computer ended the session: {why}"),
                ServerMsg::Pong { t_us } => {
                    debug!(ms = (shared.now_us() - t_us) as f32 / 1000.0, "Round trip")
                }
                ServerMsg::Welcome { .. } => bail!("second Welcome"),
            }
        }
    };
    let r: Result<()> = tokio::select! { r = r => r, r = incoming => r };
    // Says goodbye, so that the other side does not wait for this one.
    let _ = tokio::time::timeout(
        Duration::from_millis(500),
        tokio::io::AsyncWriteExt::shutdown(&mut wr),
    )
    .await;
    shared.end(None);
    for t in threads {
        let _ = t.join();
    }
    match shared.failure.lock().unwrap().take() {
        Some(e) => Err(e),
        None => r,
    }
}

fn open_udp(server: SocketAddr) -> Result<std::net::UdpSocket> {
    let s = socket2::Socket::new(
        socket2::Domain::for_address(server),
        socket2::Type::DGRAM,
        None,
    )?;
    let _ = s.set_recv_buffer_size(glidedesk_client::native::UDP_BUFFER);
    let any: SocketAddr = if server.is_ipv4() {
        "0.0.0.0:0".parse()?
    } else {
        "[::]:0".parse()?
    };
    s.bind(&any.into())?;
    s.connect(&server.into())?;
    s.set_read_timeout(Some(Duration::from_millis(200)))?;
    Ok(s.into())
}

/// Sends where everything is. The first packets, and one a second, are the hello that opens
/// the way back for the video.
fn track(s: &Shared, hello: &[u8]) -> Result<()> {
    let mut next = Instant::now();
    let mut n = 0u32;
    while !s.stopped() {
        if n.is_multiple_of(400) || (n < 400 && n.is_multiple_of(20)) {
            s.send(hello);
        }
        let ahead = s.latency.load(Ordering::Relaxed).min(MOST_AHEAD_US);
        let hands = ahead.saturating_sub(s.horizon.load(Ordering::Relaxed));
        let sample_us = s.now_us();
        let now = s.device.sample(ahead as f32 / 1e6, hands as f32 / 1e6);
        if let Some(head) = now.head {
            let mut trackers = now.trackers;
            trackers.truncate(MAX_TRACKERS);
            s.send(&vr::packet(
                vr::TRACKING,
                &Tracking {
                    sample_us,
                    head,
                    worn: now.worn,
                    hands: now.hands,
                    trackers,
                },
            ));
        }
        if n.is_multiple_of(3) {
            for hand in 0..2 {
                if let Some(bones) = s.device.skeleton(hand) {
                    s.send(&vr::packet(vr::SKELETON, &Skeleton { hand, bones }));
                }
            }
        }
        n = n.wrapping_add(1);
        next += TRACKING_PERIOD;
        match next.checked_duration_since(Instant::now()) {
            Some(d) => std::thread::sleep(d),
            None => next = Instant::now(),
        }
    }
    Ok(())
}

/// What the video waits for before frames can be decoded again.
#[derive(Clone, Copy, PartialEq)]
enum Wait {
    Nothing,
    Keyframe,
    /// A frame that references nothing lost.
    Recovery,
}

fn receive(s: &Shared, player: Option<&crate::audio::Player>, drop: f32) -> Result<()> {
    let mut buf = vec![0u8; 2048];
    let mut window = ReplayWindow::default();
    let mut frames = fec::Reassembler::default();
    let mut wait = Wait::Keyframe;
    let mut asked = Instant::now();
    let mut heard = Instant::now();
    let mut random = 0x2545_f491u32;
    let ask = |wait: &mut Wait, how: Wait, m: ClientMsg| {
        *wait = how;
        let _ = s.control.send(m);
        Instant::now()
    };
    while !s.stopped() {
        if s.need_keyframe.swap(false, Ordering::Relaxed) {
            asked = ask(&mut wait, Wait::Keyframe, ClientMsg::RequestKeyframe);
        }
        let n = match s.udp.recv(&mut buf) {
            Ok(n) => n,
            Err(_) => {
                // SteamVR on the other side may send nothing for a while, but its sound
                // never stops; this is for when all of it is gone.
                if heard.elapsed() > Duration::from_secs(10) {
                    bail!("no video from the other computer: is UDP open in its firewall?");
                }
                continue;
            }
        };
        if drop > 0.0 {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            if (random as f32 / u32::MAX as f32) < drop {
                continue;
            }
        }
        let Some((seq, plain)) = s.key.open(Direction::ToClient, &buf[..n]) else {
            continue;
        };
        if !window.accept(seq) {
            continue;
        }
        heard = Instant::now();
        s.packets.lock().unwrap().packet(seq);
        if let Some((_, pcm)) = fec::parse_audio(&plain) {
            if let Some(p) = player {
                p.push(pcm);
            }
            continue;
        }
        for event in frames.push(&plain) {
            match event {
                fec::Event::Lost { frame_id } => {
                    s.lost_frames.fetch_add(1, Ordering::Relaxed);
                    s.stats.lock().unwrap().frames_lost += 1;
                    if wait == Wait::Nothing {
                        asked = ask(
                            &mut wait,
                            Wait::Recovery,
                            ClientMsg::InvalidateFrames { first: frame_id },
                        );
                    }
                }
                fec::Event::Frame {
                    frame_id,
                    keyframe,
                    recovery,
                    data,
                    spread,
                } => {
                    let usable = match wait {
                        Wait::Nothing => true,
                        Wait::Keyframe => keyframe,
                        Wait::Recovery => keyframe || recovery,
                    };
                    if usable {
                        wait = Wait::Nothing;
                        s.coded.lock().unwrap().push_back(Coded {
                            frame_id,
                            keyframe,
                            data,
                            spread,
                        });
                        s.arrived.notify_one();
                    }
                }
            }
        }
        if wait != Wait::Nothing && asked.elapsed() > KEYFRAME_RETRY {
            asked = ask(&mut wait, Wait::Keyframe, ClientMsg::RequestKeyframe);
        }
    }
    Ok(())
}

fn decode(
    s: &Shared,
    decoder: &mut Decoder,
    pictures: &Pictures,
    drawing: &SyncSender<Drawing>,
) -> Result<()> {
    let mut failures = 0;
    // After giving up on some frames, those that need them do not decode either.
    let mut broken = false;
    while !s.stopped() {
        let coded = {
            let q = s.coded.lock().unwrap();
            let (mut q, _) = s
                .arrived
                .wait_timeout_while(q, Duration::from_millis(200), |q| {
                    q.is_empty() && !s.stopped()
                })
                .unwrap();
            // Far behind (the GPU was busy with something else): jump to a keyframe.
            if q.len() > 6 {
                match q.iter().rposition(|c| c.keyframe) {
                    Some(k) => drop(q.drain(..k)),
                    None => {
                        q.clear();
                        broken = true;
                        s.need_keyframe.store(true, Ordering::Relaxed);
                    }
                }
            }
            q.pop_front()
        };
        let Some(coded) = coded else { continue };
        broken &= !coded.keyframe;
        if broken {
            continue;
        }
        let Some((header, bits)) = vr::split_frame(&coded.data) else {
            continue;
        };
        let begin = Instant::now();
        let index = {
            let mut on = s.screen.lock().unwrap();
            let index = pictures.free(|i| {
                on.showing == Some(i)
                    || on.ready.as_ref().is_some_and(|p| p.index == i)
                    || on.drawing.contains(&i)
            });
            on.drawing.push(index);
            index
        };
        let drawn = decoder.decode(bits, pictures, index);
        if !matches!(drawn, Ok(true)) {
            s.screen.lock().unwrap().drawing.retain(|i| *i != index);
        }
        match drawn {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                failures += 1;
                if failures > 20 {
                    return Err(
                        e.context("the video cannot be decoded on this GPU (try --eight-bit)")
                    );
                }
                warn!(error = format!("{e:#}"), "A frame did not decode");
                broken = true;
                s.need_keyframe.store(true, Ordering::Relaxed);
                continue;
            }
        }
        failures = 0;
        let sent = drawing.send(Drawing {
            index,
            frame_id: coded.frame_id,
            header,
            begin,
            bytes: coded.data.len(),
            spread: coded.spread,
        });
        if sent.is_err() {
            break; // the session is over
        }
    }
    Ok(())
}

/// Waits for the GPU, so that the decoder can go on with the next frame meanwhile.
fn finish(s: &Shared, gpu: &Gpu, pictures: &Pictures, drawing: &Receiver<Drawing>) -> Result<()> {
    for d in drawing {
        pictures.wait(gpu, d.index)?;
        let picture = Picture {
            index: d.index,
            frame_id: d.frame_id,
            header: d.header,
            ready: Instant::now(),
        };
        let skipped = {
            let mut on = s.screen.lock().unwrap();
            on.drawing.retain(|i| *i != d.index);
            on.ready.replace(picture).is_some()
        };
        let mut st = s.stats.lock().unwrap();
        st.skipped += u32::from(skipped);
        st.bytes += d.bytes;
        st.spread.push(d.spread.as_micros() as u32);
        st.decode.push(d.begin.elapsed().as_micros() as u32);
    }
    Ok(())
}

fn display(
    s: &Shared,
    gpu: &Gpu,
    pictures: &Pictures,
    save: Option<&std::path::Path>,
) -> Result<()> {
    let mut shown: Option<(FrameHeader, usize)> = None;
    while !s.stopped() {
        s.device.wait();
        if s.device.quit() {
            info!("SteamVR is closing");
            s.end(None);
            break;
        }
        let new = {
            let mut on = s.screen.lock().unwrap();
            let new = on.ready.take();
            if let Some(p) = &new {
                on.showing = Some(p.index);
            }
            new
        };
        if let Some(p) = &new {
            let wait_us = p.ready.elapsed().as_micros() as u32;
            s.send(&vr::packet(
                vr::FEEDBACK,
                &Feedback {
                    frame_id: p.frame_id,
                    wait_us,
                },
            ));
            shown = Some((p.header, p.index));
            let seen = s.now_us() + (s.device.photons().max(0.0) * 1e6) as u64;
            let mut st = s.stats.lock().unwrap();
            st.shown += 1;
            st.wait.push(wait_us);
            st.render.push(p.header.render_us);
            st.encode.push(p.header.encode_us);
            if p.header.sample_us != 0 {
                let latency = seen.saturating_sub(p.header.sample_us).min(1_000_000) as u32;
                st.latency.push(latency);
                smooth(&s.latency, latency);
                smooth(&s.horizon, p.header.horizon_us);
            }
        } else if shown.is_some() {
            s.stats.lock().unwrap().repeated += 1;
        }
        // Without a new picture the last one again: its pose keeps it still in the world
        // while the head moves.
        if let Some((h, index)) = &shown {
            s.device.submit(pictures.texture(*index), &h.pose);
        }
    }
    if let (Some(path), Some((_, index))) = (save, &shown) {
        pictures.save(gpu, *index, path)?;
        info!(path = %path.display(), "Saved the last picture");
    }
    Ok(())
}

/// The middle and the 99th percentile, in milliseconds.
fn spread_of(v: &mut [u32]) -> String {
    if v.is_empty() {
        return "-".into();
    }
    v.sort_unstable();
    let at = |q: usize| v[(v.len() * q / 100).min(v.len() - 1)] as f32 / 1000.0;
    format!("{:.1}/{:.1}", at(50), at(99))
}

fn report(s: &Shared, link: Option<link::LossSample>) {
    let mut st = std::mem::take(&mut *s.stats.lock().unwrap());
    if st.shown + st.repeated == 0 {
        return;
    }
    info!(
        fps = st.shown,
        repeated = st.repeated,
        skipped = st.skipped,
        latency = spread_of(&mut st.latency),
        game = spread_of(&mut st.render),
        encode = spread_of(&mut st.encode),
        network = spread_of(&mut st.spread),
        decode = spread_of(&mut st.decode),
        wait = spread_of(&mut st.wait),
        mbps = format!("{:.0}", st.bytes as f32 * 8.0 / 1e6),
        lost = format!("{:.1}%", link.map_or(0.0, |l| l.fraction() * 100.0)),
        frames_lost = st.frames_lost,
        "ms, median/99%"
    );
}
