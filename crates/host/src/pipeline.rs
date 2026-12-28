//! The encode loop shared by the front ends.
//!
//! One thread takes the newest captured frame, decides what to send (H-002 views, quality
//! passes over a still image), encodes it through the [`encoder::Backend`] and hands the
//! pictures to the [`Output`] of whichever front end has the client: RDP (EGFX) or the
//! native protocol. The last client to connect, on either, gets the session.
//!
//! With several monitors ([`crate::layout`]) each monitor after the first has a pipeline of
//! its own (its capture, mailbox, encoder and outputs, on its own thread). Monitor 0's
//! pipeline runs the rate control of the link; every stream's encoder gets a share of the
//! ceiling in proportion to its pixels ([`crate::rate::share`]).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::Result;
use glidedesk_proto::Monitor;
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::encoder::{self, Codec, EncodedFrame};
use crate::frame::{Frame, FrameData, FrameReceiver, Source};
use crate::rate::Rate;

/// State shared by the front ends and the pipeline thread.
#[derive(Default)]
pub struct Shared {
    /// Size a client asked for (initial size or a resize).
    pub wanted_size: Mutex<Option<(u32, u32)>>,
    /// Size currently being captured.
    pub current_size: Mutex<(u32, u32)>,
    /// Refresh rate of the client's screen (native clients say it; RDP does not).
    pub wanted_refresh: Mutex<Option<u32>>,
    pub stop: AtomicBool,
    /// Bumped when a client takes over the session; the pipeline then starts over (new
    /// surface, IDR) on the output in `active`.
    generation: AtomicU64,
    active: AtomicUsize,
    /// Monitors a client asked for (see [`Shared::request_layout`]); [`crate::layout`]
    /// sets them up.
    pub layout_request: watch::Sender<Vec<Monitor>>,
    /// The monitors set up, monitor 0 first (one, unless a client asked for more); empty
    /// until a request has been handled.
    pub layout: watch::Sender<Vec<Monitor>>,
    /// The link's bitrate ceiling, from monitor 0's rate control.
    link_bps: AtomicU32,
    /// The way to the client and back in microseconds, from the same.
    trip_us: AtomicU64,
    /// [`Rate::room`], from the same.
    room: AtomicU32,
    /// Each monitor of the layout and its pixels, for sharing the ceiling; empty with one.
    pub(crate) areas: Mutex<Vec<(u8, u64)>>,
    /// Send-to-acknowledge delays of the other monitors' frames, for the rate control.
    extra_delays: Mutex<Vec<(Duration, usize)>>,
}

impl Shared {
    /// A client of output `index` is ready for frames.
    pub fn take_over(&self, index: usize) {
        self.active.store(index, Ordering::SeqCst);
        self.generation.fetch_add(1, Ordering::SeqCst);
    }

    /// Asks for a new desktop size (even, within what the encoders and RDP accept).
    pub fn request_size(&self, w: u32, h: u32) -> (u32, u32) {
        let size = clamp_size(w, h);
        *self.wanted_size.lock().unwrap() = Some(size);
        size
    }

    /// Asks for the desktop on these monitors (monitor 0 first is the one of
    /// [`Shared::request_size`]); none or one: a single monitor.
    pub fn request_layout(&self, monitors: Vec<Monitor>) {
        self.layout_request.send_replace(monitors);
    }

    /// The share of the link's ceiling `total` for the stream of `monitor`.
    fn share(&self, total: u32, monitor: u8) -> u32 {
        crate::rate::share(total, &self.areas.lock().unwrap(), monitor)
    }
}

/// Even size within what NVENC and MS-RDPEDISP accept.
pub fn clamp_size(w: u32, h: u32) -> (u32, u32) {
    let w = w.clamp(200, 4096) & !1;
    let h = h.clamp(200, 4096) & !1;
    (w, h)
}

/// What an AVC444v2 frame carries (MS-RDPEGFX 2.2.4.5, the LC field). Other outputs only
/// ever get `Full`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Both views (LC=0), or the only picture of a 4:2:0 stream.
    Full,
    /// Main view only (LC=1): luma and 4:2:0 chroma, half the encoding work.
    LumaOnly,
    /// Auxiliary view only (LC=2): the rest of the chroma, for a still image.
    ChromaOnly,
}

pub enum Prepared {
    /// No client on this output.
    Absent,
    /// The client has as many frames as it may have in flight.
    Busy,
    Ready {
        /// A new surface (first frame, new size): the next picture must be an IDR.
        new_surface: bool,
        /// The client takes AVC444v2.
        avc444: bool,
        codec: Codec,
    },
}

/// A front end's side of the pipeline.
pub trait Output: Send {
    /// Gets ready for a frame of `w`×`h`.
    fn prepare(&mut self, w: u32, h: u32, max_in_flight: u32) -> Result<Prepared>;
    /// Sends the pictures of one frame; false if the client could not take it after all.
    fn send(&mut self, mode: Mode, main: &EncodedFrame, aux: &EncodedFrame) -> Result<bool>;
    /// Frames the client acknowledged since the last call.
    fn take_acked(&mut self) -> u64;
    /// Send-to-acknowledge delay and size of the frames acknowledged since the last call,
    /// for the rate control.
    fn take_delays(&mut self) -> Vec<(Duration, usize)>;
    /// The client changed: forget its surface.
    fn reset(&mut self);
    /// The client needs the current image again (it lost a frame and asked for an IDR),
    /// even if nothing changed on screen.
    fn wants_refresh(&self) -> bool {
        false
    }
    /// The transport's own estimate of the link in bits per second (WebRTC), used instead
    /// of the acknowledgement delays when there is one.
    fn link_estimate(&mut self) -> Option<u32> {
        None
    }
    /// The client lost the picture with this [`EncodedFrame::index`] (and so the ones
    /// after it) and asks for references to be invalidated instead of a keyframe.
    fn take_lost(&mut self) -> Option<u64> {
        None
    }
    /// The client's share of lost packets since the last call (native protocol, version
    /// 4), 0 to 1.
    fn take_loss(&mut self) -> Option<f32> {
        None
    }
    /// The bitrate ceiling changed (the native front end paces its packets to it).
    fn set_ceiling(&mut self, _bps: u32) {}
    /// The client asked for HEVC 4:4:4 and the session uses HEVC (native protocol,
    /// version 5).
    fn yuv444(&self) -> bool {
        false
    }
}

/// A front end that shows more than one monitor: the output for the stream of each further
/// monitor ([`crate::layout`]).
pub trait MonitorOutputs: Send + Sync {
    fn output(&self, monitor: u8) -> Box<dyn Output>;
}

/// The output of a front end that shows one monitor, in the pipelines of the others.
pub struct NoOutput;

impl Output for NoOutput {
    fn prepare(&mut self, _w: u32, _h: u32, _max_in_flight: u32) -> Result<Prepared> {
        Ok(Prepared::Absent)
    }

    fn send(&mut self, _mode: Mode, _main: &EncodedFrame, _aux: &EncodedFrame) -> Result<bool> {
        Ok(false)
    }

    fn take_acked(&mut self) -> u64 {
        0
    }

    fn take_delays(&mut self) -> Vec<(Duration, usize)> {
        Vec::new()
    }

    fn reset(&mut self) {}
}

#[derive(Clone)]
pub struct Options {
    /// Send AVC444v2 (4:4:4) when the client supports it.
    pub avc444: bool,
    /// Send HEVC 4:4:4 to native clients that ask for it, where the encoder can.
    pub yuv444: bool,
    /// Quality by region (H-002b): lower QP on small damaged areas (NVENC).
    pub region_quality: bool,
    /// H-002: luma-only frames while things move, chroma once still.
    pub hybrid: bool,
    /// Re-encode the still image after motion until its quality settles.
    pub refine: bool,
    /// Frames sent and not yet acknowledged; beyond this the newest frame waits. A distant
    /// client gets more ([`crate::rate::in_flight`]).
    pub max_in_flight: u32,
    /// Highest bitrate the rate control may reach (`--max-bitrate`); none: the link decides.
    pub max_bitrate: Option<u32>,
    /// Lower the frame rate when the ceiling is too low for the picture size
    /// ([`crate::rate::frame_interval`]).
    pub fps_adapt: bool,
}

pub struct Pipeline {
    shared: std::sync::Arc<Shared>,
    /// The monitor this pipeline encodes (0: the first, which also runs the rate control).
    monitor: u8,
    /// Ends a further monitor's pipeline (when the layout changes).
    stop: Option<Arc<AtomicBool>>,
    source: Box<dyn Source>,
    frames: FrameReceiver,
    backend: Box<dyn encoder::Backend>,
    outputs: Vec<Box<dyn Output>>,
    opts: Options,
    generation: u64,
    last_frame: Option<Frame>,
    /// The newest frame could not be sent (back pressure) and is waiting for a slot.
    pending: bool,
    /// The newest frame came sooner than the frame-rate cap allows and waits until then.
    held_until: Option<Instant>,
    /// When the last picture went out, for the frame-rate cap.
    last_sent: Option<Instant>,
    /// When the last new frame arrived from the compositor.
    last_new_frame: Instant,
    /// Time between new frames while things move, on average.
    frame_gap: Duration,
    /// Frames went out luma-only (AVC444 LC=1) while things moved; the chroma of the
    /// still image is owed (LC=2).
    chroma_owed: bool,
    /// The next AVC444 frame must carry both views (after a new surface).
    need_full: bool,
    /// Quality passes left over the still image (see `REFINE_QPS`).
    refine_left: u32,
    /// QP of the quality pass being sent; `None` for normal frames.
    refine_qp: Option<u32>,
    rate: Rate,
    /// Ceiling last given to the encoder and the output: this stream's share of the link's.
    applied_bps: u32,
    stats: Stats,
}

/// Per-stage times of the frames of one statistics period (see the "Stream" log line).
struct Stats {
    at: Instant,
    frames: u32,
    encode_us: u128,
    bytes: usize,
    refines: u32,
    /// New frames (not repeats or quality passes): capture to encoder start (the frame
    /// waited in the mailbox or for a slot), and how many.
    wait_us: u128,
    fresh: u32,
    /// Handing the encoded frame to the front end (packetising, encryption, pacing).
    send_us: u128,
}

impl Stats {
    fn new() -> Self {
        Self {
            at: Instant::now(),
            frames: 0,
            encode_us: 0,
            bytes: 0,
            refines: 0,
            wait_us: 0,
            fresh: 0,
            send_us: 0,
        }
    }
}

impl Pipeline {
    pub fn new(
        shared: std::sync::Arc<Shared>,
        source: Box<dyn Source>,
        frames: FrameReceiver,
        backend: Box<dyn encoder::Backend>,
        outputs: Vec<Box<dyn Output>>,
        opts: Options,
    ) -> Self {
        let max_bitrate = opts.max_bitrate;
        Self {
            shared,
            monitor: 0,
            stop: None,
            source,
            frames,
            backend,
            outputs,
            opts,
            generation: 0,
            last_frame: None,
            pending: false,
            held_until: None,
            last_sent: None,
            last_new_frame: Instant::now(),
            frame_gap: Duration::from_secs(1) / 60,
            chroma_owed: false,
            need_full: true,
            refine_left: 0,
            refine_qp: None,
            rate: Rate::new(max_bitrate),
            applied_bps: 0,
            stats: Stats::new(),
        }
    }

    /// The pipeline of a further monitor (see [`crate::layout`]): its size is set when its
    /// capture starts; `stop` ends it.
    #[allow(clippy::too_many_arguments)]
    pub fn for_monitor(
        shared: std::sync::Arc<Shared>,
        monitor: u8,
        stop: Arc<AtomicBool>,
        source: Box<dyn Source>,
        frames: FrameReceiver,
        backend: Box<dyn encoder::Backend>,
        outputs: Vec<Box<dyn Output>>,
        opts: Options,
    ) -> Self {
        let mut p = Self::new(shared, source, frames, backend, outputs, opts);
        p.monitor = monitor;
        p.stop = Some(stop);
        p
    }

    fn stopped(&self) -> bool {
        self.shared.stop.load(Ordering::Relaxed)
            || self.stop.as_ref().is_some_and(|s| s.load(Ordering::Relaxed))
    }

    pub fn run(mut self) -> Result<()> {
        if self.monitor == 0 {
            self.shared.link_bps.store(self.rate.bps(), Ordering::Relaxed);
        }
        self.applied_bps = self.shared.share(self.link_bps(), self.monitor);
        self.backend.set_max_bitrate(self.applied_bps)?;
        while !self.stopped() {
            self.adapt_rate();
            // The refresh rate and the size of monitor 0 follow the client; the others are
            // set by their layout.
            let refresh = if self.monitor == 0 {
                self.shared.wanted_refresh.lock().unwrap().take()
            } else {
                None
            };
            if let Some(hz) = refresh
                && self.source.set_refresh(hz)
            {
                info!(hz, "Refresh rate follows the client");
                let (w, h) = *self.shared.current_size.lock().unwrap();
                self.source.resize(w, h);
            }
            let wanted = if self.monitor == 0 {
                self.shared.wanted_size.lock().unwrap().take()
            } else {
                None
            };
            if let Some((w, h)) = wanted {
                let cur = *self.shared.current_size.lock().unwrap();
                if self.last_frame.as_ref().map(|f| (f.width, f.height)) != Some((w, h))
                    || cur != (w, h)
                {
                    self.source.resize(w, h);
                    *self.shared.current_size.lock().unwrap() = (w, h);
                }
            }

            let generation = self.shared.generation.load(Ordering::SeqCst);
            let new_client = generation != self.generation;
            let wait = if self.pending {
                2
            } else if let Some(due) = self.held_until {
                due.saturating_duration_since(Instant::now())
                    .as_millis()
                    .clamp(1, 50) as u64
            } else if self.refine_left > 0 {
                REFINE_INTERVAL.as_millis() as u64
            } else {
                50
            };
            let frame = match self.frames.recv_timeout(Duration::from_millis(wait)) {
                Ok(f) => Some(f),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            let mut mode = Mode::Full;
            if let Some(f) = frame {
                // H-002: frames closer than this are motion; they go luma-only and the
                // full chroma follows once the image is still.
                if self.opts.hybrid && self.last_new_frame.elapsed() < MOTION_GAP {
                    mode = Mode::LumaOnly;
                }
                let gap = self.last_new_frame.elapsed();
                if gap < MOTION_GAP {
                    self.frame_gap = (self.frame_gap * 15 + gap) / 16;
                }
                self.last_new_frame = Instant::now();
                debug_dump_frame(&f);
                self.last_frame = Some(f);
                self.refine_left = if self.opts.refine {
                    REFINE_QPS.len() as u32
                } else {
                    0
                };
                // Too soon for the frame-rate cap: it waits (a newer frame replaces it).
                if !new_client
                    && !self.pending
                    && let Some(due) = self.next_frame_due()
                    && due > Instant::now()
                {
                    self.held_until = Some(due);
                    continue;
                }
            } else if let Some(due) = self.held_until {
                if Instant::now() < due && !new_client {
                    continue;
                }
                // The held frame is due: same choice as when it came in.
                if self.opts.hybrid && self.last_new_frame.elapsed() < MOTION_GAP {
                    mode = Mode::LumaOnly;
                }
            } else if self.pending {
                // Retrying a frame held back by back pressure: same choice as when it came in.
                if self.opts.hybrid && self.last_new_frame.elapsed() < MOTION_GAP {
                    mode = Mode::LumaOnly;
                }
            } else if self.chroma_owed && self.last_new_frame.elapsed() >= STILL_AFTER {
                mode = Mode::ChromaOnly;
            } else if self.refine_left > 0 && self.last_new_frame.elapsed() >= REFINE_AFTER {
                // The image is still: frames encoded during motion got one frame's worth of
                // bits each and the compositor sends nothing new, so the client would keep
                // that quality. Encode the same image again at fixed, finer QPs.
                self.refine_left -= 1;
                self.refine_qp = Some(REFINE_QPS[REFINE_QPS.len() - self.refine_left as usize - 1]);
            } else if !new_client && !self.active_wants_refresh() {
                continue;
            }
            // Mutter only sends frames on damage: a client that connects to an idle
            // desktop gets the last frame again.
            let Some(frame) = self.last_frame.take() else {
                continue;
            };
            if new_client {
                self.generation = generation;
                self.source.client_arrived();
                for o in &mut self.outputs {
                    o.reset();
                }
                // Another client, maybe on another link: learn it from the start.
                if self.monitor == 0 {
                    self.rate = Rate::new(self.opts.max_bitrate);
                    self.shared.link_bps.store(self.rate.bps(), Ordering::Relaxed);
                }
                let bps = self.shared.share(self.link_bps(), self.monitor);
                self.applied_bps = bps;
                for o in &mut self.outputs {
                    o.set_ceiling(bps);
                }
                if let Err(e) = self.backend.set_max_bitrate(bps) {
                    warn!(%e, "Setting the bitrate failed");
                }
                mode = Mode::Full;
            }
            self.held_until = None;
            if let Err(e) = self.send(&frame, mode) {
                warn!(%e, "Sending a frame failed");
            }
            self.refine_qp = None;
            self.last_frame = Some(frame);
        }
        Ok(())
    }

    /// The link's ceiling: this pipeline's own rate control for monitor 0, the one monitor
    /// 0 publishes for the others.
    fn link_bps(&self) -> u32 {
        if self.monitor == 0 {
            self.rate.bps()
        } else {
            self.shared.link_bps.load(Ordering::Relaxed)
        }
    }

    /// Feeds the active client's acknowledgements to the rate control (monitor 0; the
    /// other monitors hand theirs over), and gives the encoder and the output this stream's
    /// share of the ceiling.
    fn adapt_rate(&mut self) {
        let index = self.shared.active.load(Ordering::SeqCst);
        let Some(output) = self.outputs.get_mut(index) else {
            return;
        };
        if self.monitor == 0 {
            let mut changed = match output.link_estimate() {
                Some(estimate) => self.rate.follow(estimate),
                None => {
                    let mut delays = output.take_delays();
                    delays.append(&mut self.shared.extra_delays.lock().unwrap());
                    self.rate.update(delays)
                }
            };
            if let Some(loss) = output.take_loss()
                && let Some(bps) = self.rate.loss(loss)
            {
                debug!(loss, "Losses lower the bitrate");
                changed = Some(bps);
            }
            if let Some(bps) = changed {
                debug!(mbps = bps / 1_000_000, "Bitrate ceiling");
                self.shared.link_bps.store(bps, Ordering::Relaxed);
            }
            let trip = self.rate.trip().unwrap_or_default().as_micros() as u64;
            self.shared.trip_us.store(trip, Ordering::Relaxed);
            self.shared.room.store(self.rate.room(), Ordering::Relaxed);
        } else {
            let delays = output.take_delays();
            if !delays.is_empty() {
                let mut extra = self.shared.extra_delays.lock().unwrap();
                // Nobody takes them while monitor 0's output has no client.
                if extra.len() < 4096 {
                    extra.extend(delays);
                }
            }
        }
        let total = if self.monitor == 0 {
            self.rate.bps()
        } else {
            self.shared.link_bps.load(Ordering::Relaxed)
        };
        let bps = self.shared.share(total, self.monitor);
        if bps != self.applied_bps {
            self.applied_bps = bps;
            output.set_ceiling(bps);
            if let Err(e) = self.backend.set_max_bitrate(bps) {
                warn!(%e, "Changing the bitrate failed");
            }
        }
    }

    /// How many frames may be on their way to this client.
    fn max_in_flight(&self) -> u32 {
        let capped = self.frame_interval().unwrap_or_default();
        let trip = Duration::from_micros(self.shared.trip_us.load(Ordering::Relaxed));
        let room = self.shared.room.load(Ordering::Relaxed);
        crate::rate::in_flight(self.opts.max_in_flight, trip, self.frame_gap.max(capped), room)
    }

    /// When the next new frame may go out under the frame-rate cap, if there is one.
    fn next_frame_due(&self) -> Option<Instant> {
        Some(self.last_sent? + self.frame_interval()?)
    }

    /// The least time between frames, if the ceiling is too low for all of them.
    fn frame_interval(&self) -> Option<Duration> {
        if !self.opts.fps_adapt {
            return None;
        }
        // This stream's size and share of the ceiling (the whole of both with one monitor).
        let (w, h) = match (self.monitor, &self.last_frame) {
            (0, _) | (_, None) => *self.shared.current_size.lock().unwrap(),
            (_, Some(f)) => (f.width, f.height),
        };
        crate::rate::frame_interval(self.applied_bps, w, h)
    }

    fn active_wants_refresh(&self) -> bool {
        let index = self.shared.active.load(Ordering::SeqCst);
        self.outputs.get(index).is_some_and(|o| o.wants_refresh())
    }

    fn send(&mut self, frame: &Frame, mode: Mode) -> Result<()> {
        let index = self.shared.active.load(Ordering::SeqCst);
        let max_in_flight = self.max_in_flight();
        let Some(output) = self.outputs.get_mut(index) else {
            return Ok(());
        };
        let (avc444, codec, yuv444) =
            match output.prepare(frame.width, frame.height, max_in_flight)? {
                Prepared::Absent => {
                    self.source.client_left();
                    return Ok(());
                }
                Prepared::Busy => {
                    // Skip before encoding: a P-frame that is encoded but never sent would
                    // break the reference chain on the client. The run loop retries this
                    // frame every few milliseconds until an acknowledgement frees a slot.
                    self.pending = true;
                    return Ok(());
                }
                Prepared::Ready {
                    new_surface,
                    avc444,
                    codec,
                } => {
                    self.source.client_arrived();
                    let lost = output.take_lost();
                    if new_surface {
                        self.need_full = true;
                        self.backend.request_keyframe();
                    } else if let Some(index) = lost
                        && !self.backend.invalidate_from(index)
                    {
                        debug!(index, "Cannot invalidate the lost picture: keyframe");
                        self.backend.request_keyframe();
                    }
                    let avc444 = avc444 && self.opts.avc444 && self.backend.supports_avc444();
                    // HEVC 4:4:4 (both sides opted in). A change starts a new encoder,
                    // hence a keyframe.
                    let yuv444 = !avc444
                        && codec == Codec::Hevc
                        && self.opts.yuv444
                        && output.yuv444()
                        && self.backend.supports_yuv444();
                    (avc444, codec, yuv444)
                }
            };
        // Which AVC444 views this frame carries (H-002): luma-only while things move,
        // chroma-only once still, both otherwise. The first frame on a surface has both.
        let mode = if !avc444 || self.need_full {
            Mode::Full
        } else {
            mode
        };
        let t = Instant::now();
        // A frame met for the first time, or retried after back pressure; not a quality pass
        // or the old image again for a new client (those keep the old capture time).
        let waited = t.duration_since(frame.captured);
        let fresh = self.refine_qp.is_none() && waited < Duration::from_millis(500);
        let (main, aux) = self.backend.encode(
            frame,
            &encoder::Request {
                codec,
                avc444,
                main: mode != Mode::ChromaOnly,
                aux: avc444 && mode != Mode::LumaOnly,
                const_qp: self.refine_qp,
                yuv444,
                region_quality: self.opts.region_quality,
            },
        )?;
        let encode_us = t.elapsed().as_micros();
        let damaged: Option<u32> = frame
            .damage
            .as_ref()
            .map(|d| d.iter().map(|r| r.w * r.h).sum());
        debug!(
            bytes = main.data.len(),
            qp = main.qp,
            ?mode,
            ?damaged,
            "Frame"
        );
        let t_send = Instant::now();
        if !output.send(mode, &main, &aux)? {
            return Ok(());
        }
        let send_us = t_send.elapsed().as_micros();
        self.need_full = false;
        self.chroma_owed = avc444 && mode == Mode::LumaOnly;
        self.pending = false;
        if self.refine_qp.is_none() {
            self.last_sent = Some(t_send);
        }

        let bytes = main.data.len() + aux.data.len();
        let s = &mut self.stats;
        s.frames += 1;
        s.encode_us += encode_us;
        s.send_us += send_us;
        s.bytes += bytes;
        if fresh {
            s.fresh += 1;
            s.wait_us += waited.as_micros();
        }
        if let Some(qp) = self.refine_qp {
            debug!(bytes, qp, used_qp = main.qp, "Quality pass");
            s.refines += 1;
        }
        if s.at.elapsed() >= Duration::from_secs(5) {
            let secs = s.at.elapsed().as_secs_f64();
            let acked = output.take_acked();
            info!(
                fps = format!("{:.1}", f64::from(s.frames) / secs),
                client_fps = format!("{:.1}", acked as f64 / secs),
                mbps = format!("{:.1}", s.bytes as f64 * 8.0 / secs / 1e6),
                encode_ms = format!(
                    "{:.2}",
                    s.encode_us as f64 / f64::from(s.frames.max(1)) / 1000.0
                ),
                // Stages: captured -> encoder (wait), encoding, sending, and the least
                // send-to-acknowledge delay (network both ways plus the client's decoding).
                wait_ms = format!(
                    "{:.2}",
                    s.wait_us as f64 / f64::from(s.fresh.max(1)) / 1000.0
                ),
                send_ms = format!(
                    "{:.2}",
                    s.send_us as f64 / f64::from(s.frames.max(1)) / 1000.0
                ),
                ack_floor_ms = self
                    .rate
                    .floor()
                    .map(|d| format!("{:.1}", d.as_secs_f64() * 1000.0)),
                refines = s.refines,
                ceiling_mbps = self.applied_bps / 1_000_000,
                monitor = self.monitor,
                ?codec,
                "Stream"
            );
            *s = Stats::new();
        }
        Ok(())
    }
}

/// GLIDEDESK_DEBUG_FRAME=PATH: keep the newest captured frame (system-memory captures only)
/// in PATH as raw BGRx, the lossless reference for image quality tests.
fn debug_dump_frame(f: &Frame) {
    static PATH: std::sync::LazyLock<Option<String>> =
        std::sync::LazyLock::new(|| std::env::var("GLIDEDESK_DEBUG_FRAME").ok());
    let (Some(path), FrameData::Cpu { data, stride }) = (PATH.as_ref(), &f.data) else {
        return;
    };
    let row = f.width as usize * 4;
    let mut out = Vec::with_capacity(row * f.height as usize);
    for y in 0..f.height as usize {
        let start = y * *stride as usize;
        out.extend_from_slice(&data[start..start + row]);
    }
    let _ = std::fs::write(path, out);
}

/// Frames that arrive closer together than this count as motion (H-002).
const MOTION_GAP: Duration = Duration::from_millis(50);
/// After this long without a new frame, the image counts as still and its full chroma is
/// sent.
const STILL_AFTER: Duration = Duration::from_millis(60);
/// Quality passes over a still image: once nothing new has arrived for `REFINE_AFTER`, the
/// image is encoded again at these constant QPs, one pass every `REFINE_INTERVAL`.
/// The low-latency rate control cannot do it: it gives a static image the same coarse QP.
const REFINE_QPS: [u32; 2] = [20, 14];
const REFINE_AFTER: Duration = Duration::from_millis(120);
const REFINE_INTERVAL: Duration = Duration::from_millis(16);
