//! Link-adaptive bitrate: no set bandwidth, unlike Moonlight.
//!
//! Frames are encoded at a constant quality, so a still or simple desktop costs little
//! whatever the link. Only the ceiling a frame may reach follows the link, from how long
//! frames take from sending to the client's acknowledgement:
//!
//! - The least delay seen recently is the link's floor (round trip plus decoding).
//! - When even the fastest frame of a period is clearly above the floor, frames are
//!   queuing somewhere (Wi-Fi, a mobile link, a slow uplink): the ceiling drops at once.
//! - While the delay stays near the floor and frames actually use the ceiling, it climbs
//!   back step by step, up to the user's limit (`--max-bitrate`) if any.
//!
//! When the ceiling is low for the picture size (a slow WAN link, mobile data), the frame
//! rate gives way too ([`frame_interval`]): fewer frames, each with enough bits to stay
//! legible, rather than many blurred ones.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Send times of frames until the client acknowledges them.
#[derive(Default)]
pub struct DelayMeter {
    sent: VecDeque<(u32, Instant, usize)>,
    /// Delay and size of each acknowledged frame since the last `take`.
    acked: Vec<(Duration, usize)>,
    /// Least delay of this connection.
    least: Option<Duration>,
}

impl DelayMeter {
    pub fn sent(&mut self, id: u32, bytes: usize) {
        self.sent.push_back((id, Instant::now(), bytes));
        if self.sent.len() > 1024 {
            self.sent.pop_front();
        }
    }

    /// Frame `id` was acknowledged; earlier frames that never were are forgotten.
    pub fn acked(&mut self, id: u32) {
        while let Some(&(sid, t, bytes)) = self.sent.front() {
            // Later than `id` (ids wrap): wait for its own acknowledgement.
            if (id.wrapping_sub(sid) as i32) < 0 {
                break;
            }
            self.sent.pop_front();
            if sid == id {
                let delay = t.elapsed();
                self.acked.push((delay, bytes));
                self.least = Some(self.least.map_or(delay, |l| l.min(delay)));
                break;
            }
        }
    }

    /// A new connection: its frame ids start over.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn least(&self) -> Option<Duration> {
        self.least
    }

    pub fn take(&mut self) -> Vec<(Duration, usize)> {
        std::mem::take(&mut self.acked)
    }
}

/// Lowest ceiling: a usable picture on a poor mobile link.
const MIN_BPS: u32 = 1_000_000;
/// Where a new session starts: fine for Wi-Fi and wired LANs, and quick to come down.
pub const START_BPS: u32 = 50_000_000;
/// Highest ceiling without a user limit.
const TOP_BPS: u32 = 400_000_000;
/// Delay above the floor that means frames are queuing.
const QUEUING: Duration = Duration::from_millis(25);
/// How often the delays are looked at.
const PERIOD: Duration = Duration::from_millis(200);
/// Time for a cut to show in the delays before the next one.
const CUT_HOLD: Duration = Duration::from_millis(400);
/// Clean time before each step up.
const RAISE_AFTER: Duration = Duration::from_secs(1);
/// The floor is the least delay over this long, so a slower route is learned.
const FLOOR_WINDOW: Duration = Duration::from_secs(10);
/// Share of lost packets that lowers the ceiling (below it, parity does the work).
const LOSS_CUT: f32 = 0.05;
/// Time for a cut to show in the client's reports, one a second.
const LOSS_ANSWER: Duration = Duration::from_millis(1500);
/// A cut after which this share of the losses remains did not help.
const LOSS_REMAINS: f32 = 0.7;
/// How far back the distance to the client is looked for. Longer than the floor's: frames
/// that queue for a while must not pass for a longer way, which would let more of them queue.
const TRIP_WINDOW: Duration = Duration::from_secs(60);
/// Most frames on their way at a time.
const MOST_IN_FLIGHT: u32 = 64;

/// How many frames may be sent and not yet acknowledged: `base` on a short link, and on a
/// longer one those that fit on the way there and back (`trip`) at a frame each `every`,
/// without which that would be all that arrives in that time. At most `room` more, which is
/// what the link has taken so far without queuing ([`Rate::room`]).
pub fn in_flight(base: u32, trip: Duration, every: Duration, room: u32) -> u32 {
    let way = trip.as_secs_f64() / every.as_secs_f64().max(1e-3);
    base.saturating_add((way as u32).min(room))
}

/// A cut because of the losses, until it is known whether it helped.
struct LossCut {
    at: Instant,
    /// The share lost before it.
    loss: f32,
    /// The ceiling before the first of the cuts that did not help.
    bps: u32,
    in_vain: u32,
}

pub struct Rate {
    bps: u32,
    max: u32,
    /// Least delay of each period, for the floor.
    mins: VecDeque<(Instant, Duration)>,
    delays: Vec<Duration>,
    bytes: usize,
    period_start: Instant,
    last_cut: Instant,
    clean_since: Instant,
    /// See [`Rate::room`].
    room: u32,
    loss_cut: Option<LossCut>,
    /// The share this link loses whatever is sent (a poor radio, not a full link).
    loses: Option<f32>,
}

impl Rate {
    pub fn new(max: Option<u32>) -> Self {
        let max = max.unwrap_or(TOP_BPS).max(MIN_BPS);
        let now = Instant::now();
        Self {
            bps: START_BPS.min(max),
            max,
            mins: VecDeque::new(),
            delays: Vec::new(),
            bytes: 0,
            period_start: now,
            last_cut: now,
            clean_since: now,
            room: 0,
            loss_cut: None,
            loses: None,
        }
    }

    pub fn bps(&self) -> u32 {
        self.bps
    }

    /// The least send-to-acknowledge delay of the last few seconds (the link's round trip
    /// plus the client's decoding), once frames have been acknowledged.
    pub fn floor(&self) -> Option<Duration> {
        self.floor_at(Instant::now())
    }

    fn floor_at(&self, now: Instant) -> Option<Duration> {
        let recent = |t: &Instant| now.duration_since(*t) <= FLOOR_WINDOW;
        self.mins.iter().filter(|(t, _)| recent(t)).map(|(_, d)| *d).min()
    }

    /// The same of the last minute, to tell how far the client is.
    pub fn trip(&self) -> Option<Duration> {
        self.mins.iter().map(|(_, d)| *d).min()
    }

    /// Frames in flight the link has room for, besides the least: doubled while they do not
    /// queue, halved when they do. A slow link looks like a long one until its queue is full.
    pub fn room(&self) -> u32 {
        self.room
    }

    /// Takes acknowledged frames; returns the new ceiling when it changes.
    pub fn update(&mut self, acked: Vec<(Duration, usize)>) -> Option<u32> {
        self.update_at(acked, Instant::now())
    }

    fn update_at(&mut self, acked: Vec<(Duration, usize)>, now: Instant) -> Option<u32> {
        for (d, b) in acked {
            self.delays.push(d);
            self.bytes += b;
        }
        let elapsed = now.duration_since(self.period_start);
        if elapsed < PERIOD {
            return None;
        }
        let mut delays = std::mem::take(&mut self.delays);
        let used_bps = (self.bytes as f64 * 8.0 / elapsed.as_secs_f64()) as u64;
        self.bytes = 0;
        self.period_start = now;
        if delays.is_empty() {
            // Nothing moved on screen: no news about the link.
            self.clean_since = now;
            return None;
        }
        delays.sort();
        // The fastest frame of the period: a large frame (a keyframe, a quality pass) takes
        // longer by itself, but when even the fastest one is late the link is queuing.
        let fastest = delays[0];
        self.mins.push_back((now, delays[0]));
        while self
            .mins
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > TRIP_WINDOW)
        {
            self.mins.pop_front();
        }
        let floor = self.floor_at(now).unwrap_or(delays[0]);

        if fastest > floor + QUEUING {
            self.clean_since = now;
            if now.duration_since(self.last_cut) < CUT_HOLD {
                return None;
            }
            self.last_cut = now;
            self.room /= 2;
            let bps = (self.bps / 10 * 7).max(MIN_BPS);
            return self.set(bps);
        }
        if fastest > floor + QUEUING / 2 {
            self.clean_since = now;
            return None;
        }
        self.room = (self.room * 2 + 1).min(MOST_IN_FLIGHT);
        // Only a ceiling that frames actually reach says anything about the link.
        if now.duration_since(self.clean_since) >= RAISE_AFTER
            && used_bps * 2 >= u64::from(self.bps)
        {
            self.clean_since = now;
            let bps = self
                .bps
                .saturating_add((self.bps / 10).max(1_000_000))
                .min(self.max);
            return self.set(bps);
        }
        None
    }

    /// The client's share of lost packets over its last report (native protocol, version
    /// 4). Parity covers random losses; this only reacts to losses parity cannot sensibly
    /// cover, which on most links mean the bitrate is above what gets through: the
    /// ceiling drops (no more often than the delay cuts), and the climb back waits for a
    /// clean second. If as much is lost after two cuts, the link loses that much whatever is
    /// sent: the ceiling goes back to where it was, and only more losses than that lower it.
    pub fn loss(&mut self, fraction: f32) -> Option<u32> {
        self.loss_at(fraction, Instant::now())
    }

    fn loss_at(&mut self, fraction: f32, now: Instant) -> Option<u32> {
        if let Some(loses) = self.loses {
            if fraction <= loses * 1.5 + 0.02 {
                // As usual here. Much less for a while: the link got better.
                if fraction < loses / 4.0 {
                    self.loses = (loses > LOSS_CUT / 2.0).then_some(loses * 0.8);
                }
                return None;
            }
            self.loses = None;
        }
        let mut before = (self.bps, 0);
        if let Some(cut) = &self.loss_cut {
            if now.duration_since(cut.at) < LOSS_ANSWER {
                return None;
            }
            if fraction > cut.loss * LOSS_REMAINS {
                before = (cut.bps, cut.in_vain + 1);
            }
            self.loss_cut = None;
            if before.1 >= 2 {
                self.loses = Some(fraction);
                return self.set(before.0);
            }
        }
        if fraction < LOSS_CUT && before.1 == 0 {
            return None;
        }
        self.clean_since = now;
        if now.duration_since(self.last_cut) < CUT_HOLD {
            return None;
        }
        self.last_cut = now;
        self.loss_cut = Some(LossCut {
            at: now,
            loss: fraction,
            bps: before.0,
            in_vain: before.1,
        });
        // Heavier losses, a deeper cut: 20 % lost takes the ceiling to 60 %.
        let keep = (1.0 - f64::from(fraction) * 2.0).clamp(0.5, 0.85);
        let bps = ((f64::from(self.bps) * keep).round() as u32).max(MIN_BPS);
        self.set(bps)
    }

    /// The transport's own estimate of the link (WebRTC's congestion control) instead of
    /// acknowledgement delays: the ceiling follows it, ignoring changes under 10 %.
    pub fn follow(&mut self, estimate_bps: u32) -> Option<u32> {
        let bps = estimate_bps.clamp(MIN_BPS, self.max);
        if bps.abs_diff(self.bps) * 10 < self.bps {
            return None;
        }
        self.set(bps)
    }

    fn set(&mut self, bps: u32) -> Option<u32> {
        (bps != self.bps).then(|| {
            self.bps = bps;
            bps
        })
    }
}

/// Bits per pixel a moving frame should get at least before the frame rate gives way:
/// about 100 kbit for a 1080p frame, a usable picture for text and video.
const MIN_BITS_PER_PIXEL: f64 = 0.05;
/// The frame rate is never capped below this (motion stays readable).
const MIN_CAPPED_FPS: f64 = 15.0;
/// Caps at or above this are no cap: no session produces more frames.
const NO_CAP_FPS: f64 = 240.0;

/// Least time between frames so that, at a ceiling of `bps`, each `width`×`height` frame
/// can get [`MIN_BITS_PER_PIXEL`]; `None` when the ceiling is high enough for any rate.
pub fn frame_interval(bps: u32, width: u32, height: u32) -> Option<Duration> {
    let pixels = f64::from(width) * f64::from(height);
    if pixels < 1.0 {
        return None;
    }
    let fps = (f64::from(bps) / (pixels * MIN_BITS_PER_PIXEL)).max(MIN_CAPPED_FPS);
    (fps < NO_CAP_FPS).then(|| Duration::from_secs_f64(1.0 / fps))
}

/// The part of the link's ceiling `total` that the stream of `monitor` gets when several
/// monitors share the link: in proportion to its pixels (`areas`: each monitor of the layout
/// and its width × height). With one monitor, or one not in the layout, all of it.
pub fn share(total: u32, areas: &[(u8, u64)], monitor: u8) -> u32 {
    let sum: u64 = areas.iter().map(|&(_, a)| a).sum();
    let Some(&(_, area)) = areas.iter().find(|&&(m, _)| m == monitor) else {
        return total;
    };
    if areas.len() < 2 || sum == 0 {
        return total;
    }
    let part = (u64::from(total) * area / sum) as u32;
    part.max(MIN_BPS.min(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitors_share_the_ceiling_by_area() {
        assert_eq!(share(50_000_000, &[], 0), 50_000_000);
        assert_eq!(share(50_000_000, &[(0, 100)], 0), 50_000_000);
        let two = [(0, 3840 * 2160), (1, 1920 * 1080)];
        assert_eq!(share(50_000_000, &two, 0), 40_000_000);
        assert_eq!(share(50_000_000, &two, 1), 10_000_000);
        // A monitor not (or no longer) in the layout keeps the whole ceiling.
        assert_eq!(share(50_000_000, &two, 7), 50_000_000);
        // Never below the least ceiling, unless the link itself is.
        assert_eq!(share(2_000_000, &[(0, 1000), (1, 1)], 1), MIN_BPS);
        assert_eq!(share(500_000, &[(0, 1000), (1, 1)], 1), 500_000);
    }

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    #[test]
    fn meter_matches_ids_and_forgets_lost_frames() {
        let mut m = DelayMeter::default();
        for id in [u32::MAX - 1, u32::MAX, 0, 1] {
            m.sent(id, 100);
        }
        m.acked(u32::MAX);
        m.acked(1);
        let acked = m.take();
        assert_eq!(acked.len(), 2);
        assert!(m.sent.is_empty());
        // An id never sent changes nothing.
        m.sent(5, 1);
        m.acked(4);
        assert_eq!(m.sent.len(), 1);
    }

    #[test]
    fn rate_cuts_on_queuing_and_climbs_back() {
        let t0 = Instant::now();
        let mut r = Rate::new(Some(60_000_000));
        assert_eq!(r.bps(), 50_000_000);
        let big = 2_000_000; // bytes per period: well above half the ceiling
        // Clean link at 10 ms: the floor.
        let mut t = t0;
        for _ in 0..3 {
            t += PERIOD;
            r.update_at(vec![(ms(10), big)], t);
        }
        // Queuing: 80 ms.
        t += PERIOD;
        assert_eq!(r.update_at(vec![(ms(80), big)], t), Some(35_000_000));
        // Within the hold: no second cut yet.
        t += PERIOD;
        assert_eq!(r.update_at(vec![(ms(80), big)], t), None);
        t += PERIOD;
        assert_eq!(r.update_at(vec![(ms(80), big)], t), Some(24_500_000));
        // Clean again: steps up after a second, never above the user's limit.
        let mut last = r.bps();
        for _ in 0..200 {
            t += PERIOD;
            if let Some(b) = r.update_at(vec![(ms(10), big)], t) {
                assert!(b > last);
                last = b;
            }
        }
        assert_eq!(r.bps(), 60_000_000);
    }

    #[test]
    fn rate_follows_a_transport_estimate() {
        let mut r = Rate::new(Some(80_000_000));
        assert_eq!(r.follow(52_000_000), None); // within 10 %
        assert_eq!(r.follow(20_000_000), Some(20_000_000));
        assert_eq!(r.follow(500_000_000), Some(80_000_000)); // the user's limit
        assert_eq!(r.follow(10), Some(MIN_BPS));
    }

    #[test]
    fn rate_cuts_on_heavy_losses_only() {
        let mut r = Rate::new(None);
        let t0 = Instant::now();
        // Within the hold after creation: nothing yet.
        assert_eq!(r.loss_at(0.2, t0), None);
        let t = t0 + CUT_HOLD;
        // Light losses are left to the parity.
        assert_eq!(r.loss_at(0.01, t), None);
        // 20 % lost: down to 60 %.
        assert_eq!(r.loss_at(0.2, t), Some(30_000_000));
        // Not again before the client can tell.
        assert_eq!(r.loss_at(0.2, t + CUT_HOLD), None);
        // It helped: 6 % lost is the mildest cut, to 85 %.
        assert_eq!(r.loss_at(0.06, t + LOSS_ANSWER), Some(25_500_000));
        assert_eq!(r.loss_at(0.0, t + LOSS_ANSWER * 2), None);
        assert!(r.loses.is_none());
    }

    #[test]
    fn a_link_that_always_loses_keeps_its_rate() {
        let mut r = Rate::new(None);
        let mut t = Instant::now() + CUT_HOLD;
        for loss in [0.15, 0.14, 0.16, 0.15, 0.13, 0.17] {
            r.loss_at(loss, t);
            t += Duration::from_secs(1);
        }
        for _ in 0..60 {
            assert_eq!(r.loss_at(0.15, t), None);
            t += Duration::from_secs(1);
        }
        assert_eq!(r.bps(), START_BPS);
        // More than it used to is a full link again.
        assert!(r.loss_at(0.4, t).is_some());
    }

    #[test]
    fn a_full_link_is_cut_until_it_fits() {
        let mut r = Rate::new(None);
        let mut t = Instant::now() + CUT_HOLD;
        for _ in 0..40 {
            // 10 Mbit/s get through, the rest is dropped.
            let loss = (1.0 - 10e6 / r.bps() as f32).max(0.0);
            r.loss_at(loss, t);
            t += Duration::from_secs(1);
        }
        assert!(r.bps() < 11_000_000, "{}", r.bps());
        assert!(r.loses.is_none());
    }

    #[test]
    fn more_frames_on_a_longer_way() {
        let every = Duration::from_millis(16);
        assert_eq!(in_flight(2, Duration::ZERO, every, 60), 2);
        assert_eq!(in_flight(2, ms(5), every, 60), 2);
        assert_eq!(in_flight(2, ms(100), every, 60), 8);
        assert_eq!(in_flight(2, ms(100), every, 3), 5);
        assert_eq!(in_flight(2, ms(100), Duration::ZERO, 60), 62);
    }

    #[test]
    fn room_grows_until_frames_queue() {
        let mut r = Rate::new(None);
        let mut t = Instant::now();
        let mut after = |r: &mut Rate, delay| {
            t += CUT_HOLD;
            r.update_at(vec![(ms(delay), 1000)], t);
            r.room()
        };
        assert_eq!([100; 4].map(|d| after(&mut r, d)), [1, 3, 7, 15]);
        assert_eq!([300, 300, 100].map(|d| after(&mut r, d)), [7, 3, 7]);
    }

    #[test]
    fn a_queue_does_not_pass_for_distance() {
        let mut r = Rate::new(None);
        let mut t = Instant::now();
        for i in 0..100 {
            t += PERIOD;
            r.update_at(vec![(ms(if i < 5 { 10 } else { 90 }), 1000)], t);
        }
        assert_eq!(r.floor_at(t), Some(ms(90)));
        assert_eq!(r.trip(), Some(ms(10)));
    }

    fn fps(interval: Option<Duration>) -> Option<u32> {
        interval.map(|d| (1.0 / d.as_secs_f64()).round() as u32)
    }

    #[test]
    fn frame_rate_gives_way_only_on_low_ceilings() {
        // LAN-like ceilings: no cap at any size.
        assert_eq!(frame_interval(START_BPS, 1920, 1080), None);
        assert_eq!(frame_interval(TOP_BPS, 3840, 2160), None);
        // 1080p: 10 Mbit/s still allows ~97 fps, 4 Mbit/s ~39.
        assert_eq!(fps(frame_interval(10_000_000, 1920, 1080)), Some(96));
        assert_eq!(fps(frame_interval(4_000_000, 1920, 1080)), Some(39));
        // 4K needs four times the bits for the same rate.
        assert_eq!(fps(frame_interval(20_000_000, 3840, 2160)), Some(48));
        // Never below the floor, even at the lowest ceiling.
        assert_eq!(fps(frame_interval(MIN_BPS, 1920, 1080)), Some(15));
        // A small window on the same link is not capped.
        assert_eq!(frame_interval(10_000_000, 640, 360), None);
        assert_eq!(frame_interval(1_000_000, 0, 0), None);
    }

    #[test]
    fn rate_holds_while_frames_do_not_use_the_ceiling() {
        let t0 = Instant::now();
        let mut r = Rate::new(None);
        let mut t = t0;
        for _ in 0..50 {
            t += PERIOD;
            assert_eq!(r.update_at(vec![(ms(5), 1000)], t), None);
        }
        assert_eq!(r.bps(), START_BPS);
    }
}
