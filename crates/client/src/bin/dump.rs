//! Connects like a client (RDP, or the native protocol with `--native`), writes the video
//! stream to a file and reports frame rate.
//! A test tool for the client core (no decoder, no window).

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::Parser;
use glidedesk_client::gfx::{VideoCodec, VideoSink};
use glidedesk_client::session::{ConnectOptions, Input, run};
use glidedesk_client::trust::Trust;
use glidedesk_tunnel::folder::{Folders, Spec};
use glidedesk_tunnel::forward::{Forward, Forwards};

#[derive(Parser)]
struct Args {
    host: String,
    /// Default 3389, or 3391 with --native.
    #[arg(long)]
    port: Option<u16>,
    /// Use the native low-latency protocol instead of RDP.
    #[arg(long)]
    native: bool,
    /// With --native: ask for HEVC instead of H.264.
    #[arg(long)]
    hevc: bool,
    /// With --native: open this app of the server instead of the desktop.
    #[arg(long)]
    app: Option<String>,
    #[arg(long)]
    user: String,
    #[arg(long, env = "GLIDEDESK_PASSWORD", hide_env_values = true)]
    password: String,
    #[arg(long, default_value_t = 1280)]
    width: u16,
    #[arg(long, default_value_t = 720)]
    height: u16,
    /// The refresh rate of the screen this pretends to have.
    #[arg(long, default_value_t = 60)]
    refresh: u32,
    #[arg(long, default_value_t = 8)]
    seconds: u64,
    /// Ask for this size half way through (WxH), to test resizing.
    #[arg(long)]
    resize: Option<String>,
    #[arg(long, default_value = "glidedesk-dump.h264")]
    out: std::path::PathBuf,
    /// With --native: ask for this many monitors of the size above, side by side; the video
    /// of monitor N (not 0) goes to `<out>.monN.h264`.
    #[arg(long, default_value_t = 1)]
    monitors: u8,
    /// Only watch: no pointer moves (for a host serving a desktop someone is using).
    #[arg(long)]
    no_input: bool,
    /// With --native --hevc: ask for HEVC 4:4:4.
    #[arg(long)]
    yuv444: bool,
    /// With --native: as `ssh -L`.
    #[arg(short = 'L', value_parser = Forward::local)]
    local: Vec<Forward>,
    /// With --native: as `ssh -R`.
    #[arg(short = 'R', value_parser = Forward::remote)]
    remote: Vec<Forward>,
    /// Plug a USB device of this side into the server: vendor:product (046d:c52b) or where it
    /// is plugged in (1-4). Repeatable. For servers with --usb. Parts of this computer go as
    /// USB devices too: `bluetooth`, `serial:/dev/ttyS0`, `i2c:1`, `gpio:0=17+27` (lines 17
    /// and 27 of chip 0), `camera` (Linux), and `disk:/dev/sdb` or `disk:2` (Windows), a disk
    /// that is not mounted; `disk-ro:` lets nobody write.
    #[arg(long, value_name = "DEVICE", value_parser = glidedesk_tunnel::usb::parse_id)]
    usb: Vec<String>,
    /// Share a folder with the server, where it is mounted for as long as the session lasts (in
    /// ~/glidedesk, or on a drive letter): PATH, or `here-ro:PATH` to let nobody write.
    /// `server:PATH` and `server-ro:PATH` mount one of the server's in this computer.
    /// Repeatable. Native protocol, servers from version 8; mounting takes FUSE on Linux and
    /// WinFsp on Windows.
    #[arg(long, value_name = "FOLDER", value_parser = Spec::parse)]
    folder: Vec<Spec>,
    /// With --native: send this file to the server's downloads folder. Repeatable.
    #[arg(long, value_name = "FILE")]
    send: Vec<std::path::PathBuf>,
    /// With --native: take the files the server sends, into this folder.
    #[arg(long, value_name = "FOLDER")]
    downloads: Option<std::path::PathBuf>,
    /// With --native: copy this file to the session's clipboard. Repeatable.
    #[arg(long, value_name = "FILE")]
    copy: Vec<std::path::PathBuf>,
    /// With --native: copy this PNG to the session; what is copied there is described on
    /// stderr.
    #[arg(long, value_name = "FILE")]
    copy_picture: Option<std::path::PathBuf>,
    /// Press these keys together, as scan codes in hexadecimal: `1d+38+e053` is
    /// Ctrl+Alt+Del. Repeatable, a second from one to the next.
    #[arg(long, value_name = "KEYS", value_parser = chord)]
    press: Vec<Chord>,
    /// With --native: a 440 Hz tone as the microphone.
    #[arg(long)]
    tone: bool,
    /// Press a key this many times over a still picture (a terminal in the session, say) and
    /// report the time until the next frame is here.
    #[arg(long, value_name = "TIMES", default_value_t = 0)]
    latency: usize,
}

/// Longer without a new frame than this, while the picture moves, is a freeze.
const FREEZE: Duration = Duration::from_millis(150);
/// Without a frame for this long the picture is still, quality passes included.
const STILL: Duration = Duration::from_millis(500);

/// Scan codes, and whether they are extended.
#[derive(Clone)]
struct Chord(Vec<(u16, bool)>);

fn chord(s: &str) -> Result<Chord, std::num::ParseIntError> {
    let key = |k| u16::from_str_radix(k, 16).map(|c| (c & 0xff, c > 0xff));
    s.split('+').map(key).collect::<Result<_, _>>().map(Chord)
}

/// The video of one monitor other than monitor 0.
#[derive(Default)]
struct MonitorFile {
    file: Option<std::fs::File>,
    frames: u64,
    resets: Vec<(u32, u32)>,
}

struct FileSink {
    file: std::fs::File,
    frames: u64,
    bytes: u64,
    resets: Vec<(u32, u32)>,
    out: std::path::PathBuf,
    layout: Vec<glidedesk_proto::Monitor>,
    others: std::collections::BTreeMap<u8, MonitorFile>,
    yuv444: bool,
    /// When each frame of monitor 0 could be decoded.
    arrivals: Vec<Instant>,
}

impl FileSink {
    /// How long and how often the picture stood still from `start` to `end`, for a session
    /// that shows something moving all the time.
    fn freezes(&self, start: Instant, end: Instant) -> String {
        let times: Vec<_> = std::iter::once(start)
            .chain(self.arrivals.iter().copied())
            .chain([end])
            .collect();
        let gaps = || times.windows(2).map(|w| w[1].saturating_duration_since(w[0]));
        let long: Vec<_> = gaps().filter(|g| *g > FREEZE).collect();
        format!(
            "freezes {}, frozen {:.2} s, longest gap {} ms",
            long.len(),
            long.iter().sum::<Duration>().as_secs_f64(),
            gaps().max().unwrap_or_default().as_millis()
        )
    }
}

impl VideoSink for FileSink {
    fn content(&mut self, c: glidedesk_client::Content) {
        let len = |b: Option<&[u8]>| b.map_or(0, <[u8]>::len);
        eprintln!(
            "copied: text {:?}, HTML {:?}, picture of {} bytes",
            c.text,
            c.html,
            len(c.png.as_deref())
        );
    }
    fn files(&mut self, paths: Vec<std::path::PathBuf>) {
        eprintln!("copied files {paths:?}");
    }
    fn received(&mut self, paths: Vec<std::path::PathBuf>) {
        eprintln!("received {paths:?}");
    }
    fn notice(&mut self, text: &str) {
        eprintln!("notice: {text}");
    }
    fn yuv444(&self) -> bool {
        self.yuv444
    }
    fn layout(&mut self, monitors: &[glidedesk_proto::Monitor]) {
        eprintln!("layout {monitors:?}");
        self.layout = monitors.to_vec();
    }
    fn reset_monitor(&mut self, monitor: u8, width: u32, height: u32, codec: VideoCodec) {
        eprintln!("reset monitor {monitor} {width}x{height} {codec:?}");
        let out = &self.out;
        let m = self.others.entry(monitor).or_default();
        m.resets.push((width, height));
        if m.file.is_none() {
            let mut path = out.clone().into_os_string();
            path.push(format!(".mon{monitor}.h264"));
            m.file = std::fs::File::create(path).ok();
        }
    }
    fn frame_monitor(&mut self, monitor: u8, data: &[u8]) {
        let m = self.others.entry(monitor).or_default();
        m.frames += 1;
        self.bytes += data.len() as u64;
        if let Some(f) = m.file.as_mut() {
            let _ = f.write_all(data);
        }
    }
    fn reset(&mut self, width: u32, height: u32, codec: VideoCodec) {
        self.resets.push((width, height));
        eprintln!("reset {width}x{height} {codec:?}");
    }
    fn frame(&mut self, data: &[u8]) {
        self.frames += 1;
        self.arrivals.push(Instant::now());
        self.bytes += data.len() as u64;
        let _ = self.file.write_all(data);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let a = Args::parse();
    let sink = Arc::new(Mutex::new(FileSink {
        file: std::fs::File::create(&a.out)?,
        frames: 0,
        bytes: 0,
        resets: Vec::new(),
        out: a.out.clone(),
        layout: Vec::new(),
        others: Default::default(),
        yuv444: a.yuv444,
        arrivals: Vec::new(),
    }));
    let monitors = if a.monitors > 1 {
        (0..a.monitors)
            .map(|id| glidedesk_proto::Monitor {
                id,
                x: i32::from(id) * i32::from(a.width),
                y: 0,
                width: a.width,
                height: a.height,
                refresh: a.refresh,
                primary: id == 0,
            })
            .collect()
    } else {
        Vec::new()
    };
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let shared: glidedesk_client::gfx::SharedSink = sink.clone();
    let session = if a.native {
        let opts = glidedesk_client::native::NativeOptions {
            host: a.host,
            port: a.port.unwrap_or(glidedesk_proto::DEFAULT_PORT),
            username: a.user,
            password: a.password,
            width: a.width,
            height: a.height,
            codecs: if a.hevc {
                vec![VideoCodec::Hevc, VideoCodec::H264]
            } else {
                vec![VideoCodec::H264]
            },
            refresh: a.refresh,
            trust: Trust::anyone(),
            app: a.app,
            monitors,
            forwards: Forwards::of(a.local.into_iter().chain(a.remote)),
            usb: glidedesk_tunnel::usb::Shares::of(a.usb),
            folders: Folders::of(a.folder),
            downloads: a.downloads,
        };
        tokio::spawn(async move {
            glidedesk_client::native::run(opts, shared, rx)
                .await
                .map(|_| ())
        })
    } else {
        let opts = ConnectOptions {
            host: a.host,
            port: a.port.unwrap_or(3389),
            username: a.user,
            password: a.password,
            width: a.width,
            height: a.height,
            trust: Trust::anyone(),
        };
        tokio::spawn(run(opts, shared, rx))
    };
    // Read once the session is up.
    if !a.send.is_empty() {
        let _ = tx.send(Input::SendFiles(a.send));
    }
    if !a.copy.is_empty() {
        let _ = tx.send(Input::Files(a.copy));
    }
    if let Some(p) = a.copy_picture {
        let _ = tx.send(Input::Content(glidedesk_client::Content {
            png: Some(std::fs::read(p)?),
            ..Default::default()
        }));
    }
    if a.tone {
        let _ = tx.send(Input::Microphone(true));
        let tx = tx.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_millis(10));
            for n in 0u32.. {
                every.tick().await;
                let pcm = (n * 480..(n + 1) * 480).flat_map(|i| {
                    let t = f64::from(i) / 48_000.0;
                    ((t * 440.0 * std::f64::consts::TAU).sin() * 16_000.0) as i16
                }.to_le_bytes());
                if tx.send(Input::Voice(pcm.collect())).is_err() {
                    break;
                }
            }
        });
    }
    if !a.press.is_empty() {
        let tx = tx.clone();
        tokio::spawn(async move {
            for Chord(keys) in a.press {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let down = keys.iter().map(|k| (k, true));
                for (&(scancode, extended), pressed) in down.chain(keys.iter().rev().map(|k| (k, false))) {
                    let _ = tx.send(Input::Key {
                        scancode,
                        extended,
                        pressed,
                    });
                }
            }
        });
    }
    if a.latency > 0 {
        let times = key_to_frame(&sink, &tx, a.latency).await;
        match (times.first(), times.last()) {
            (Some(least), Some(most)) => println!(
                "key to frame, ms: least {least:.1}, median {:.1}, most {most:.1} ({} of {})",
                times[times.len() / 2],
                times.len(),
                a.latency
            ),
            _ => println!("key to frame: no frame came"),
        }
    }
    let start = Instant::now();
    let total = Duration::from_secs(a.seconds);
    let mut resized = false;
    while start.elapsed() < total {
        tokio::time::sleep(Duration::from_millis(100)).await;
        // Keep moving the pointer so the remote cursor and input path get exercised.
        let t = start.elapsed().as_millis() as u16;
        if !a.no_input {
            let _ = tx.send(Input::MouseMove {
                x: 100 + t % 400,
                y: 100,
            });
        }
        if !resized && start.elapsed() > total / 2 {
            if let Some((w, h)) = a.resize.as_deref().and_then(|s| s.split_once('x')) {
                let _ = tx.send(Input::Resize {
                    width: w.parse()?,
                    height: h.parse()?,
                });
            }
            resized = true;
        }
        if session.is_finished() {
            break;
        }
    }
    let end = Instant::now();
    let _ = tx.send(Input::Disconnect);
    let ended = tokio::time::timeout(Duration::from_secs(3), session).await;
    let s = sink.lock().unwrap();
    println!(
        "frames {} ({:.1} fps), {:.2} MB, resets {:?}, out {}",
        s.frames,
        s.frames as f64 / end.duration_since(start).as_secs_f64(),
        s.bytes as f64 / 1e6,
        s.resets,
        a.out.display()
    );
    // From the first picture on.
    if let Some(&first) = s.arrivals.iter().find(|t| **t >= start) {
        println!("{}", s.freezes(first, end));
    }
    if !s.layout.is_empty() {
        println!("layout {} monitors", s.layout.len());
    }
    for (id, m) in &s.others {
        println!("monitor {id}: frames {}, resets {:?}", m.frames, m.resets);
    }
    glidedesk_tunnel::away::wait_until_back();
    match ended {
        Ok(session) => session?,
        // Still closing.
        Err(_) => Ok(()),
    }
}

/// The round trip as the user feels it, without decoding and showing: milliseconds from a key
/// to the frame it causes, sorted.
async fn key_to_frame(
    sink: &Mutex<FileSink>,
    tx: &tokio::sync::mpsc::UnboundedSender<Input>,
    times: usize,
) -> Vec<f64> {
    const LIMIT: Duration = Duration::from_secs(5);
    let last = || sink.lock().unwrap().arrivals.last().copied();
    let mut all = Vec::new();
    for _ in 0..times {
        let begin = Instant::now();
        while last().is_none_or(|t| t.elapsed() < STILL) && begin.elapsed() < LIMIT {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let sent = Instant::now();
        for pressed in [true, false] {
            let _ = tx.send(Input::Key {
                scancode: 0x1e,
                extended: false,
                pressed,
            });
        }
        while sent.elapsed() < LIMIT {
            let after = sink.lock().unwrap().arrivals.iter().rev().take_while(|t| **t > sent).last().copied();
            if let Some(t) = after {
                all.push(t.duration_since(sent).as_secs_f64() * 1e3);
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    all.sort_by(f64::total_cmp);
    all
}
