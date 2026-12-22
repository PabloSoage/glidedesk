//! What joins SteamVR, the GPU and the network: poses come in from the client, frames go
//! out to it.

use std::collections::VecDeque;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use glidedesk_proto::crypto::{Direction, PacketKey};
use glidedesk_proto::vr::{
    self, FrameHeader, Headset, MAX_TRACKERS, Pose, ServerMsg, Skeleton, StreamSettings, Tracking,
    VideoFormat,
};
use glidedesk_proto::{fec, link};
use tokio::sync::mpsc;
use tracing::{debug, error, info, trace, warn};

use crate::ffi;
use crate::gpu::{Gpu, SLOTS, Slots};
use crate::nvenc::Encoder;
use crate::timing::Vsync;

/// Poses remembered to find the one a frame was rendered with.
const HISTORY: usize = 512;
/// Lowest ceiling a bad link brings the video down to.
const LEAST_BITRATE: u32 = 15_000_000;
/// Packets sent back to back; between groups the sender keeps to its rate.
const GROUP: usize = 8;

/// One layer of a frame, as SteamVR submits it.
#[derive(Clone, Debug)]
pub struct Layer {
    pub texture: [u64; 2],
    /// u min, v min, u max, v max.
    pub bounds: [[f32; 4]; 2],
    pub pose: [f32; 12],
    /// How far ahead SteamVR predicts, in seconds from now.
    pub prediction: f32,
}

/// The connected client.
pub struct Link {
    pub key: PacketKey,
    pub token: [u8; 16],
    pub peer: Mutex<Option<SocketAddr>>,
    pub control: mpsc::UnboundedSender<ServerMsg>,
    pub stream: StreamSettings,
    seq: AtomicU64,
    fec: Mutex<link::FecControl>,
    fec_percent: AtomicU32,
    bitrate: AtomicU32,
    keyframe: AtomicBool,
    /// First lost frame to invalidate, if any (as `u64` above `u32::MAX`: none).
    lost: AtomicU64,
}

const NONE: u64 = u64::MAX;

impl Link {
    pub fn new(
        key: &[u8; 32],
        token: [u8; 16],
        control: mpsc::UnboundedSender<ServerMsg>,
        stream: StreamSettings,
    ) -> Self {
        Self {
            key: PacketKey::new(key),
            token,
            peer: Mutex::new(None),
            control,
            stream,
            seq: AtomicU64::new(1),
            fec: Mutex::default(),
            fec_percent: AtomicU32::new(link::FEC_START),
            bitrate: AtomicU32::new(stream.max_bitrate.max(LEAST_BITRATE)),
            keyframe: AtomicBool::new(true),
            lost: AtomicU64::new(NONE),
        }
    }

    fn send(&self, udp: &UdpSocket, to: SocketAddr, plain: &[u8]) {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let _ = udp.send_to(&self.key.seal(Direction::ToClient, seq, plain), to);
    }

    pub fn request_keyframe(&self) {
        self.keyframe.store(true, Ordering::Relaxed);
    }

    pub fn invalidate(&self, first: u32) {
        // The oldest one covers the rest.
        let _ = self
            .lost
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |l| {
                let newer = l != NONE && first.wrapping_sub(l as u32) < u32::MAX / 2;
                (!newer).then_some(u64::from(first))
            });
    }

    /// A second of the client's reception: sizes the parity and the bitrate.
    pub fn report(&self, received: u32, lost: u32, frames_lost: u32) {
        let sample = link::LossSample { received, lost };
        if let Some(p) = self.fec.lock().unwrap().report(sample) {
            self.fec_percent.store(p, Ordering::Relaxed);
        }
        let now = self.bitrate.load(Ordering::Relaxed);
        let max = self.stream.max_bitrate.max(LEAST_BITRATE);
        let next = if frames_lost > 0 || sample.fraction() > 0.03 {
            (now / 5 * 4).max(LEAST_BITRATE)
        } else {
            (now + max / 40).min(max)
        };
        if next != now {
            self.bitrate.store(next, Ordering::Relaxed);
            if next < now {
                info!(
                    mbps = next / 1_000_000,
                    lost, frames_lost, "Losses: lower bitrate"
                );
            }
        }
    }
}

struct Sample {
    pose: [f32; 12],
    sample_us: u64,
    arrived: Instant,
}

struct Job {
    slot: usize,
    slots: Arc<Slots>,
    header: FrameHeader,
    composed: Instant,
}

/// Which slots are taken, and the picture waiting for the encoder.
#[derive(Default)]
struct Queue {
    waiting: Option<Job>,
    encoding: Option<usize>,
}

pub struct Hub {
    pub gpu: Arc<Gpu>,
    pub vsync: Arc<Vsync>,
    pub udp: UdpSocket,
    /// Bits per second at which the packets of a frame leave.
    send_rate: f64,
    headset: Mutex<Arc<Headset>>,
    /// Every headset shown to SteamVR: its driver keeps pointers into them.
    shown: Mutex<Vec<Arc<Headset>>>,
    link: Mutex<Option<Arc<Link>>>,
    poses: Mutex<VecDeque<Sample>>,
    layers: Mutex<Vec<Layer>>,
    slots: Mutex<Option<Arc<Slots>>>,
    queue: Mutex<Queue>,
    work: Condvar,
    last_tracking: Mutex<u64>,
    stop: AtomicBool,
}

impl Hub {
    pub fn new(
        gpu: Arc<Gpu>,
        udp: UdpSocket,
        headset: Headset,
        send_mbps: u32,
    ) -> Result<Arc<Self>> {
        let headset = Arc::new(headset);
        let hub = Arc::new(Self {
            gpu,
            vsync: Vsync::start(headset.refresh, ffi::vsync),
            udp,
            send_rate: f64::from(send_mbps) * 1e6,
            shown: Mutex::new(vec![Arc::clone(&headset)]),
            headset: Mutex::new(headset),
            link: Mutex::default(),
            poses: Mutex::default(),
            layers: Mutex::default(),
            slots: Mutex::default(),
            queue: Mutex::default(),
            work: Condvar::new(),
            last_tracking: Mutex::new(0),
            stop: AtomicBool::new(false),
        });
        let h = Arc::clone(&hub);
        std::thread::Builder::new()
            .name("vr-encoder".into())
            .spawn(move || h.encode_loop())?;
        Ok(hub)
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.vsync.stop();
        self.work.notify_all();
        *self.link.lock().unwrap() = None;
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub fn headset(&self) -> Arc<Headset> {
        Arc::clone(&self.headset.lock().unwrap())
    }

    pub fn link(&self) -> Option<Arc<Link>> {
        self.link.lock().unwrap().clone()
    }

    /// Shows SteamVR another headset, if it is not the same one.
    pub fn set_headset(&self, headset: &Headset) {
        {
            let mut current = self.headset.lock().unwrap();
            if **current == *headset {
                return;
            }
            let new = Arc::new(headset.clone());
            self.shown.lock().unwrap().push(Arc::clone(&new));
            *current = new;
        }
        info!(
            model = headset.model,
            refresh = headset.refresh,
            render = ?headset.render,
            ipd_mm = headset.ipd * 1000.0,
            "Headset"
        );
        self.vsync.set_rate(headset.refresh);
        ffi::headset_changed();
        if let Err(e) = crate::config::save_headset(headset) {
            warn!(error = format!("{e:#}"), "Not saving the headset");
        }
    }

    /// A client logged in: it replaces the previous one.
    pub fn connect(&self, link: Arc<Link>, format: &VideoFormat) -> Result<()> {
        let slots = Arc::new(self.gpu.slots(format)?);
        *self.last_tracking.lock().unwrap() = 0;
        self.poses.lock().unwrap().clear();
        *self.slots.lock().unwrap() = Some(slots);
        let old = self.link.lock().unwrap().replace(link);
        if let Some(old) = old {
            let _ = old
                .control
                .send(ServerMsg::Denied("another headset connected".into()));
        }
        Ok(())
    }

    /// `link` ended: SteamVR sees the headset put down.
    pub fn disconnect(&self, link: &Arc<Link>) {
        {
            let mut current = self.link.lock().unwrap();
            if !current.as_ref().is_some_and(|l| Arc::ptr_eq(l, link)) {
                return;
            }
            *current = None;
        }
        self.idle_pose();
        for hand in 0..2 {
            ffi::controller(hand, None);
        }
        for id in 0..MAX_TRACKERS as u8 {
            ffi::tracker(id, None);
        }
    }

    /// Standing still, for when nobody is connected.
    pub fn idle_pose(&self) {
        let p = Pose {
            position: [0.0, 1.6, 0.0],
            rotation: [1.0, 0.0, 0.0, 0.0],
            ..Pose::default()
        };
        ffi::head(&p, false);
    }

    pub fn tracking(&self, t: &Tracking) {
        {
            // Packets can overtake each other: only newer ones count.
            let mut last = self.last_tracking.lock().unwrap();
            if t.sample_us <= *last {
                return;
            }
            *last = t.sample_us;
        }
        {
            let mut poses = self.poses.lock().unwrap();
            if poses.len() >= HISTORY {
                poses.pop_front();
            }
            poses.push_back(Sample {
                pose: t.head.matrix(),
                sample_us: t.sample_us,
                arrived: Instant::now(),
            });
        }
        if t.sample_us % 700_000 < 2500 {
            debug!(worn = t.worn, hands = ?t.hands, "Tracking");
        }
        ffi::head(&t.head, t.worn);
        for (i, h) in t.hands.iter().enumerate() {
            ffi::controller(i as u8, h.as_ref());
        }
        for id in 0..MAX_TRACKERS as u8 {
            let pose = t.trackers.iter().find(|(n, _)| *n == id).map(|(_, p)| p);
            ffi::tracker(id, pose);
        }
    }

    /// The newest head pose, as SteamVR would render with it (for the test picture).
    pub fn newest_pose(&self) -> Option<[f32; 12]> {
        self.poses.lock().unwrap().back().map(|s| s.pose)
    }

    pub fn skeleton(&self, s: &Skeleton) {
        if s.bones.len() == vr::BONES {
            trace!(hand = s.hand, bone = ?s.bones[7], "Skeleton");
            ffi::skeleton(s.hand, &s.bones);
        }
    }

    pub fn haptic(&self, hand: u8, seconds: f32, hz: f32, amplitude: f32) {
        if let Some(l) = self.link() {
            let _ = l.control.send(ServerMsg::Haptic {
                hand,
                seconds,
                hz,
                amplitude,
            });
        }
    }

    pub fn submit(&self, layer: Layer) {
        self.layers.lock().unwrap().push(layer);
    }

    /// The frame's layers are all here: draws them for the encoder.
    pub fn present(&self, sync: u64) {
        let layers = std::mem::take(&mut *self.layers.lock().unwrap());
        let watched = self
            .link()
            .is_some_and(|l| l.peer.lock().unwrap().is_some());
        let slots = self.slots.lock().unwrap().clone();
        let (Some(first), true, Some(slots)) = (layers.first(), watched, slots) else {
            // SteamVR waits for its picture to be taken, even if nobody looks.
            self.gpu.take(sync);
            return;
        };
        let header = self.header(first);
        let slot = {
            // Neither the one being encoded nor the one waiting; if the encoder has not
            // taken that one by the time this is drawn, this one replaces it.
            let q = self.queue.lock().unwrap();
            let waiting = q.waiting.as_ref().map(|j| j.slot);
            (0..SLOTS)
                .find(|s| Some(*s) != q.encoding && Some(*s) != waiting)
                .unwrap_or(0)
        };
        if let Err(e) = self.gpu.compose(sync, &layers, &slots, slot) {
            error!(error = format!("{e:#}"), "Composing a frame failed");
            return;
        }
        let composed = Instant::now();
        let mut q = self.queue.lock().unwrap();
        if q.waiting
            .replace(Job {
                slot,
                slots,
                header,
                composed,
            })
            .is_some()
        {
            debug!("The encoder is behind: a frame was skipped");
        }
        self.work.notify_one();
    }

    /// Which sample a frame was rendered with: SteamVR gives back its pose, not its number.
    fn header(&self, layer: &Layer) -> FrameHeader {
        let poses = self.poses.lock().unwrap();
        let far = |p: &[f32; 12]| -> f32 {
            p.iter()
                .zip(&layer.pose)
                .map(|(a, b)| (a - b) * (a - b))
                .sum()
        };
        let best = poses
            .iter()
            .rev()
            .map(|s| (far(&s.pose), s))
            .min_by(|a, b| a.0.total_cmp(&b.0));
        let mut h = FrameHeader {
            pose: layer.pose,
            ..FrameHeader::default()
        };
        if let Some((_, s)) = best {
            let since = s.arrived.elapsed();
            h.sample_us = s.sample_us;
            h.render_us = since.as_micros() as u32;
            h.horizon_us = h.render_us + (layer.prediction.clamp(0.0, 0.2) * 1e6) as u32;
        }
        h
    }

    fn encode_loop(&self) {
        crate::raise_thread_priority();
        let mut current: Option<(Arc<Link>, Arc<Slots>, Encoder)> = None;
        let mut frame_id = 0u32;
        while !self.stopped() {
            let job = {
                let q = self.queue.lock().unwrap();
                let (mut q, _) = self
                    .work
                    .wait_timeout_while(q, Duration::from_millis(500), |q| {
                        q.waiting.is_none() && !self.stopped()
                    })
                    .unwrap();
                let job = q.waiting.take();
                q.encoding = job.as_ref().map(|j| j.slot);
                job
            };
            let link = self.link();
            let (Some(job), Some(link)) = (job, link) else {
                if self.link().is_none() {
                    current = None; // frees the encoder session
                }
                continue;
            };
            let same = current
                .as_ref()
                .is_some_and(|(l, s, _)| Arc::ptr_eq(l, &link) && Arc::ptr_eq(s, &job.slots));
            if !same {
                current = None;
                let fps = self.headset().refresh;
                let bps = link.bitrate.load(Ordering::Relaxed);
                match Encoder::new(&self.gpu, &job.slots, fps, bps, frame_id) {
                    Ok(e) => current = Some((Arc::clone(&link), Arc::clone(&job.slots), e)),
                    Err(e) => {
                        let reason = format!("the encoder did not start: {e:#}");
                        error!(reason);
                        let _ = link.control.send(ServerMsg::Denied(reason));
                        self.disconnect(&link);
                        continue;
                    }
                }
            }
            let (_, _, encoder) = current.as_mut().expect("just set");
            if let Err(e) = self.encode(encoder, &link, &job, &mut frame_id) {
                warn!(error = format!("{e:#}"), "Encoding failed: starting over");
                current = None;
            }
            self.queue.lock().unwrap().encoding = None;
        }
    }

    fn encode(
        &self,
        encoder: &mut Encoder,
        link: &Link,
        job: &Job,
        frame_id: &mut u32,
    ) -> Result<()> {
        encoder.set_bitrate(link.bitrate.load(Ordering::Relaxed))?;
        let lost = link.lost.swap(NONE, Ordering::Relaxed);
        if lost != NONE {
            encoder.invalidate_from(lost as u32);
        }
        if link.keyframe.swap(false, Ordering::Relaxed) {
            encoder.request_keyframe();
        }
        let out = encoder.encode(job.slot)?;
        let header = FrameHeader {
            encode_us: job.composed.elapsed().as_micros() as u32,
            ..job.header
        };
        let id = *frame_id;
        *frame_id = id.wrapping_add(1);
        let Some(peer) = *link.peer.lock().unwrap() else {
            // Nobody got it, so nothing may reference it.
            encoder.request_keyframe();
            return Ok(());
        };
        let packets = fec::packetize_frame(
            id,
            out.keyframe,
            out.recovery,
            &vr::join_frame(&header, &out.data),
            link.fec_percent.load(Ordering::Relaxed),
        );
        let mut next = Instant::now();
        for group in packets.chunks(GROUP) {
            while Instant::now() < next {
                std::hint::spin_loop();
            }
            let bytes: usize = group.iter().map(|p| p.len() + 66).sum();
            for p in group {
                link.send(&self.udp, peer, p);
            }
            next += Duration::from_secs_f64(bytes as f64 * 8.0 / self.send_rate);
        }
        Ok(())
    }

    pub fn send_audio(&self, seq: &mut u32, block: &[u8]) {
        let Some(link) = self.link() else { return };
        let Some(peer) = *link.peer.lock().unwrap() else {
            return;
        };
        for chunk in block.chunks(960) {
            *seq = seq.wrapping_add(1);
            link.send(&self.udp, peer, &fec::audio_packet(*seq, chunk));
        }
    }
}
