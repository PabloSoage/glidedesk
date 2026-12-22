//! VR streaming: SteamVR renders on one computer, the headset is on another.
//!
//! The headset side (`glidedesk-vr connect`) describes its headset, sends poses and inputs,
//! and shows the video; the rendering side (the SteamVR driver of `crates/vr-host`) shows
//! SteamVR a headset with those properties. The transport is the one of the native protocol:
//! TLS over TCP for control ([`ClientMsg`], [`ServerMsg`], through [`crate::write_msg`]),
//! sealed UDP datagrams on the same port number for the rest:
//!
//! ```text
//! to the client   VIDEO, AUDIO                      (crate::fec; a video frame starts with
//!                                                    its FrameHeader, see `join_frame`)
//! to the server   HELLO                             (crate::fec)
//!                 TRACKING u8 | postcard Tracking   (several per frame; only the newest counts)
//!                 SKELETON u8 | postcard Skeleton
//!                 FEEDBACK u8 | postcard Feedback   (once per displayed frame)
//! ```
//!
//! Times are microseconds of the client's clock. The server only hands them back, so the
//! clocks need no synchronisation: [`FrameHeader::sample_us`] says when the pose a frame was
//! rendered with was sampled, and the client compares it with when that frame is seen.

use serde::{Deserialize, Serialize};

pub const VERSION: u32 = 1;
/// Default TCP and UDP port.
pub const DEFAULT_PORT: u16 = 3392;

pub const TRACKING: u8 = 16;
pub const SKELETON: u8 = 17;
pub const FEEDBACK: u8 = 18;

/// Bones of a SteamVR hand skeleton.
pub const BONES: usize = 31;
/// Trackers besides the headset and the two controllers.
pub const MAX_TRACKERS: usize = 8;

/// Position in metres and rotation (w, x, y, z) in the standing space (origin on the floor,
/// y up, -z forward), with velocities in m/s and rad/s.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Pose {
    pub position: [f32; 3],
    pub rotation: [f32; 4],
    pub velocity: [f32; 3],
    pub angular_velocity: [f32; 3],
}

impl Pose {
    /// Row-major 3×4 matrix, as OpenVR's `HmdMatrix34_t`.
    pub fn matrix(&self) -> [f32; 12] {
        let [w, x, y, z] = self.rotation;
        let [px, py, pz] = self.position;
        [
            1.0 - 2.0 * (y * y + z * z),
            2.0 * (x * y - w * z),
            2.0 * (x * z + w * y),
            px,
            2.0 * (x * y + w * z),
            1.0 - 2.0 * (x * x + z * z),
            2.0 * (y * z - w * x),
            py,
            2.0 * (x * z - w * y),
            2.0 * (y * z + w * x),
            1.0 - 2.0 * (x * x + y * y),
            pz,
        ]
    }

    /// Position and rotation of a 3×4 matrix (no velocities).
    pub fn from_matrix(m: &[f32; 12]) -> Self {
        // The component with the largest magnitude is computed first: the others divide by it.
        let (m00, m01, m02) = (m[0], m[1], m[2]);
        let (m10, m11, m12) = (m[4], m[5], m[6]);
        let (m20, m21, m22) = (m[8], m[9], m[10]);
        let q = if m00 + m11 + m22 > 0.0 {
            let s = (1.0 + m00 + m11 + m22).sqrt() * 2.0;
            [s / 4.0, (m21 - m12) / s, (m02 - m20) / s, (m10 - m01) / s]
        } else if m00 > m11 && m00 > m22 {
            let s = (1.0 + m00 - m11 - m22).sqrt() * 2.0;
            [(m21 - m12) / s, s / 4.0, (m01 + m10) / s, (m02 + m20) / s]
        } else if m11 > m22 {
            let s = (1.0 + m11 - m00 - m22).sqrt() * 2.0;
            [(m02 - m20) / s, (m01 + m10) / s, s / 4.0, (m12 + m21) / s]
        } else {
            let s = (1.0 + m22 - m00 - m11).sqrt() * 2.0;
            [(m10 - m01) / s, (m02 + m20) / s, (m12 + m21) / s, s / 4.0]
        };
        let n = q.iter().map(|v| v * v).sum::<f32>().sqrt().max(1e-6);
        Self {
            position: [m[3], m[7], m[11]],
            rotation: q.map(|v| v / n),
            ..Self::default()
        }
    }
}

/// One eye of the headset.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Eye {
    /// Tangents of the half angles: left, right, top, bottom (`GetProjectionRaw`).
    pub projection: [f32; 4],
    /// Row-major 3×4 (`GetEyeToHeadTransform`): the Index's displays are canted, so this is
    /// more than a translation.
    pub to_head: [f32; 12],
    /// Triangles (three vertices each, 0..1 over the eye) the lenses never show: the game
    /// does not draw them.
    pub hidden: Vec<[f32; 2]>,
}

/// What the server shows SteamVR as its headset.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Headset {
    pub manufacturer: String,
    pub model: String,
    /// Hz.
    pub refresh: f32,
    /// Pixels per eye the game should render.
    pub render: [u32; 2],
    /// Metres.
    pub ipd: f32,
    pub eyes: [Eye; 2],
    /// Width and depth of the play area in metres (0: not set up).
    pub play_area: [f32; 2],
}

impl Default for Headset {
    /// About a Valve Index, until the first real headset connects (it is remembered).
    fn default() -> Self {
        let eye = |side: f32| {
            let (out, inner) = (1.4, 1.1);
            // Displays canted five degrees outwards.
            let (sin, cos) = (side * 5f32.to_radians()).sin_cos();
            Eye {
                projection: if side < 0.0 {
                    [-out, inner, -1.4, 1.4]
                } else {
                    [-inner, out, -1.4, 1.4]
                },
                to_head: [
                    cos, 0.0, -sin, side * 0.0315, //
                    0.0, 1.0, 0.0, 0.0, //
                    sin, 0.0, cos, 0.0,
                ],
                hidden: Vec::new(),
            }
        };
        Self {
            manufacturer: "Valve".into(),
            model: "Index".into(),
            refresh: 90.0,
            render: [2016, 2240],
            ipd: 0.063,
            eyes: [eye(-1.0), eye(1.0)],
            play_area: [0.0, 0.0],
        }
    }
}

/// How the client wants the video.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct StreamSettings {
    /// Pixels per eye of the picture the client shows, before foveation.
    pub eye: [u32; 2],
    /// Sharpness kept at the edges of the view: the share of the pixels sent there, per
    /// axis (1: no foveation).
    pub edge: f32,
    /// Share of each axis sent at full resolution, around the optical centre.
    pub center: f32,
    /// Most bits per second.
    pub max_bitrate: u32,
    /// HEVC Main 10 instead of Main.
    pub ten_bit: bool,
}

/// The video the server sends: both eyes side by side, the left one first.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct VideoFormat {
    /// Pixels per eye before foveation.
    pub eye: [u32; 2],
    /// Pixels per eye in the video.
    pub coded: [u32; 2],
    /// Horizontal foveation of the left and the right eye.
    pub x: [Foveation; 2],
    /// Vertical foveation (both eyes).
    pub y: Foveation,
    pub ten_bit: bool,
}

impl VideoFormat {
    pub fn new(headset: &Headset, s: &StreamSettings) -> Self {
        // Where each eye looks straight ahead, as a share of its picture.
        let ahead = |lo: f32, hi: f32| (lo.abs() / (lo.abs() + hi.abs()).max(1e-3)).clamp(0.1, 0.9);
        let [l, r] = [&headset.eyes[0].projection, &headset.eyes[1].projection];
        let eye = s.eye.map(|v| v.clamp(256, 4096) & !1);
        let coded = eye.map(|v| Foveation::coded(v, s.center, s.edge));
        let axis = |i: usize, ahead| {
            Foveation::new(ahead, s.center, coded[i] as f32 / eye[i] as f32)
        };
        Self {
            eye,
            coded,
            x: [axis(0, ahead(l[0], l[1])), axis(0, ahead(r[0], r[1]))],
            y: axis(1, ahead(l[2], l[3])),
            ten_bit: s.ten_bit,
        }
    }

    /// Size of the video.
    pub fn size(&self) -> (u32, u32) {
        (self.coded[0] * 2, self.coded[1])
    }
}

/// Fixed foveated encoding along one axis: the middle at full resolution, the sides squeezed
/// more and more towards the edges, where the lenses blur the picture anyway.
///
/// Positions are shares of the axis (0..1), `x` in the picture and `u` in the video. With
/// `e = u · total`, the video position in picture units, a side is `d + bend · d²` picture
/// units long for `d` video units: no jump in scale where it meets the middle, and it
/// inverts exactly.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Foveation {
    /// The part at full resolution, in the picture.
    pub start: f32,
    pub end: f32,
    /// Length of the low side in the video, in picture units.
    pub low: f32,
    /// Length of the whole video axis, in picture units (at most 1).
    pub total: f32,
    /// Bend of each side.
    pub bend: [f32; 2],
}

/// Video sizes are multiples of this (an HEVC coding block of NVENC): no padding.
const ALIGN: u32 = 32;

impl Foveation {
    /// Video pixels for an axis of `size` pixels.
    fn coded(size: u32, center: f32, edge: f32) -> u32 {
        let (center, edge) = (center.clamp(0.1, 1.0), edge.clamp(0.2, 1.0));
        let share = center + (1.0 - center) * edge;
        let coded = ((size as f32 * share) as u32).next_multiple_of(ALIGN);
        // Never more pixels than the picture has, whatever the rounding.
        coded.min(size.next_multiple_of(ALIGN))
    }

    /// `ahead`: the optical centre; `center`: the share at full resolution; `total`: video
    /// pixels per picture pixel over the whole axis.
    fn new(ahead: f32, center: f32, total: f32) -> Self {
        let total = total.clamp(0.2, 1.0);
        let center = center.clamp(0.1, 1.0).min(total);
        let start = (ahead - center / 2.0).clamp(0.0, 1.0 - center);
        let end = start + center;
        let sides = 1.0 - center;
        let edge = if sides > 1e-4 { (total - center) / sides } else { 1.0 };
        let bend = |len: f32| {
            let video = len * edge;
            if video > 1e-4 { (len - video) / (video * video) } else { 0.0 }
        };
        Self {
            start,
            end,
            low: start * edge,
            total,
            bend: [bend(start), bend(1.0 - end)],
        }
    }

    /// Picture position of video position `u`.
    pub fn to_picture(&self, u: f32) -> f32 {
        let e = u * self.total;
        let middle_end = self.low + (self.end - self.start);
        if e < self.low {
            let d = self.low - e;
            self.start - (d + self.bend[0] * d * d)
        } else if e > middle_end {
            let d = e - middle_end;
            self.end + d + self.bend[1] * d * d
        } else {
            self.start + (e - self.low)
        }
    }

    /// Video position of picture position `x`.
    pub fn to_video(&self, x: f32) -> f32 {
        // Solves len = d + bend · d² for d, written so that bend = 0 needs no special case.
        let side = |len: f32, bend: f32| 2.0 * len / (1.0 + (1.0 + 4.0 * bend * len).sqrt());
        let middle = self.end - self.start;
        let e = if x < self.start {
            self.low - side(self.start - x, self.bend[0])
        } else if x > self.end {
            self.low + middle + side(x - self.end, self.bend[1])
        } else {
            self.low + (x - self.start)
        };
        e / self.total
    }

    /// The numbers the shaders need, as two vectors.
    pub fn constants(&self) -> [f32; 8] {
        [
            self.start,
            self.end,
            self.low,
            self.total,
            self.bend[0],
            self.bend[1],
            0.0,
            0.0,
        ]
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ClientMsg {
    Hello {
        version: u32,
        password: String,
        headset: Headset,
        stream: StreamSettings,
    },
    /// The headset changed (IPD slider, play area, refresh rate).
    Headset(Headset),
    /// A frame could not be recovered and nothing older is usable: send an IDR.
    RequestKeyframe,
    /// Frames from `first` on were lost: stop referencing them.
    InvalidateFrames { first: u32 },
    /// About once a second (see [`crate::link`]).
    LinkReport { received: u32, lost: u32, frames_lost: u32 },
    Ping { t_us: u64 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ServerMsg {
    Welcome {
        /// Key for the UDP packets of this session (both directions).
        key: [u8; 32],
        /// Sent back in the UDP hello.
        token: [u8; 16],
        video: VideoFormat,
        /// PCM 48 kHz stereo S16 in AUDIO packets.
        audio: bool,
    },
    Denied(String),
    Haptic {
        /// 0 left, 1 right.
        hand: u8,
        seconds: f32,
        hz: f32,
        amplitude: f32,
    },
    Pong { t_us: u64 },
}

/// Bits of [`Controller::buttons`].
pub mod button {
    pub const SYSTEM: u32 = 1 << 0;
    pub const A: u32 = 1 << 1;
    pub const A_TOUCH: u32 = 1 << 2;
    pub const B: u32 = 1 << 3;
    pub const B_TOUCH: u32 = 1 << 4;
    pub const TRIGGER: u32 = 1 << 5;
    pub const TRIGGER_TOUCH: u32 = 1 << 6;
    pub const TRACKPAD_TOUCH: u32 = 1 << 7;
    pub const STICK: u32 = 1 << 8;
    pub const STICK_TOUCH: u32 = 1 << 9;
    pub const GRIP_TOUCH: u32 = 1 << 10;
}

/// An Index controller (the names follow SteamVR's `/input/...` components).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Controller {
    pub pose: Pose,
    /// [`button`] bits.
    pub buttons: u32,
    pub trigger: f32,
    pub trackpad: [f32; 2],
    pub trackpad_force: f32,
    pub stick: [f32; 2],
    pub grip: f32,
    pub grip_force: f32,
    /// Curl of the index, middle, ring and little fingers.
    pub fingers: [f32; 4],
    /// 0..1.
    pub battery: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Tracking {
    /// When the poses were sampled.
    pub sample_us: u64,
    /// The headset, already predicted to when the frame will be seen.
    pub head: Pose,
    /// Someone is wearing it.
    pub worn: bool,
    /// Left and right, while tracked.
    pub hands: [Option<Controller>; 2],
    /// Other trackers, by a number that stays the same for the session.
    pub trackers: Vec<(u8, Pose)>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Bone {
    pub position: [f32; 3],
    /// w, x, y, z.
    pub rotation: [f32; 4],
}

/// A hand as SteamVR's finger tracking sees it ([`BONES`] bones, relative to their parents).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Skeleton {
    pub hand: u8,
    pub bones: Vec<Bone>,
}

/// About one displayed frame.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Feedback {
    pub frame_id: u32,
    /// How long the decoded picture waited for the headset's compositor to take it: the
    /// server moves its own frames in time to keep this short.
    pub wait_us: u32,
}

/// What comes before the bitstream in a video frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FrameHeader {
    /// The head pose the frame was rendered with (row-major 3×4).
    pub pose: [f32; 12],
    /// When the client sampled that pose.
    pub sample_us: u64,
    /// How far ahead of the pose's arrival SteamVR here predicts the other devices.
    pub horizon_us: u32,
    /// From the pose's arrival to the finished picture (the game and SteamVR).
    pub render_us: u32,
    /// From the finished picture to the encoded one.
    pub encode_us: u32,
}

/// A packet of `kind` ([`TRACKING`]...) with `body` in it.
pub fn packet<T: Serialize>(kind: u8, body: &T) -> Vec<u8> {
    postcard::to_extend(body, vec![kind]).expect("plain data")
}

/// The body of a packet made by [`packet`].
pub fn body<'a, T: Deserialize<'a>>(packet: &'a [u8]) -> Option<T> {
    postcard::from_bytes(packet.get(1..)?).ok()
}

/// A video frame as it goes into [`crate::fec::packetize_frame`].
pub fn join_frame(header: &FrameHeader, bitstream: &[u8]) -> Vec<u8> {
    let head = postcard::to_stdvec(header).expect("plain data");
    let mut out = Vec::with_capacity(1 + head.len() + bitstream.len());
    out.push(head.len() as u8);
    out.extend_from_slice(&head);
    out.extend_from_slice(bitstream);
    out
}

pub fn split_frame(data: &[u8]) -> Option<(FrameHeader, &[u8])> {
    let (&len, rest) = data.split_first()?;
    let (head, bitstream) = rest.split_at_checked(len as usize)?;
    Some((postcard::from_bytes(head).ok()?, bitstream))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(edge: f32) -> StreamSettings {
        StreamSettings {
            eye: [2016, 2240],
            edge,
            center: 0.45,
            max_bitrate: 150_000_000,
            ten_bit: true,
        }
    }

    #[test]
    fn foveation_inverts_and_covers_the_picture() {
        let f = VideoFormat::new(&Headset::default(), &settings(0.45));
        for axis in [f.x[0], f.x[1], f.y] {
            assert!(axis.to_picture(0.0).abs() < 1e-4, "{axis:?}");
            assert!((axis.to_picture(1.0) - 1.0).abs() < 1e-4, "{axis:?}");
            let mut last = -1.0;
            for i in 0..=1000 {
                let u = i as f32 / 1000.0;
                let x = axis.to_picture(u);
                assert!(x > last, "not increasing at {u}");
                last = x;
                assert!((axis.to_video(x) - u).abs() < 1e-3, "{u} -> {x}");
            }
        }
    }

    #[test]
    fn the_middle_keeps_every_pixel() {
        let f = VideoFormat::new(&Headset::default(), &settings(0.45));
        // One video pixel in the middle is one picture pixel.
        let u = f.y.to_video(0.5);
        let step = 1.0 / f.coded[1] as f32;
        let px = (f.y.to_picture(u + step) - f.y.to_picture(u)) * f.eye[1] as f32;
        assert!((px - 1.0).abs() < 0.01, "{px}");
        assert_eq!(f.coded[0] % ALIGN, 0);
        let share = (f.coded[0] * f.coded[1]) as f32 / (f.eye[0] * f.eye[1]) as f32;
        assert!(share < 0.55, "{share}");
    }

    #[test]
    fn no_foveation_is_the_identity() {
        let f = VideoFormat::new(&Headset::default(), &settings(1.0));
        assert_eq!(f.coded, [2016, 2240]);
        for i in 0..=10 {
            let u = i as f32 / 10.0;
            assert!((f.x[0].to_picture(u) - u).abs() < 1e-5);
        }
    }

    #[test]
    fn poses_survive_the_matrix() {
        for q in [
            [1.0f32, 0.0, 0.0, 0.0],
            [0.1, 0.9, 0.3, -0.2],
            [0.1, 0.2, -0.9, 0.3],
            [0.0, 0.1, 0.2, 0.95],
        ] {
            let n = q.iter().map(|v| v * v).sum::<f32>().sqrt();
            let p = Pose {
                position: [1.0, 2.0, -3.0],
                rotation: q.map(|v| v / n),
                ..Pose::default()
            };
            let back = Pose::from_matrix(&p.matrix());
            let dot: f32 = p.rotation.iter().zip(back.rotation).map(|(a, b)| a * b).sum();
            assert!(dot.abs() > 0.9999, "{q:?} {back:?}");
            assert_eq!(back.position, p.position);
        }
    }

    #[test]
    fn packets_fit_in_a_datagram() {
        let hand = Controller {
            pose: Pose::default(),
            buttons: u32::MAX,
            ..Controller::default()
        };
        let t = Tracking {
            sample_us: u64::MAX,
            head: Pose::default(),
            worn: true,
            hands: [Some(hand); 2],
            trackers: (0..MAX_TRACKERS as u8).map(|i| (i, Pose::default())).collect(),
        };
        let p = packet(TRACKING, &t);
        assert!(p.len() < crate::fec::SHARD, "{}", p.len());
        assert_eq!(body::<Tracking>(&p), Some(t));
        let s = Skeleton {
            hand: 1,
            bones: vec![Bone::default(); BONES],
        };
        assert!(packet(SKELETON, &s).len() < crate::fec::SHARD);
    }

    #[test]
    fn frames_carry_their_header() {
        let h = FrameHeader {
            sample_us: 123_456_789,
            pose: Pose::default().matrix(),
            ..FrameHeader::default()
        };
        let data = join_frame(&h, b"bits");
        assert_eq!(split_frame(&data), Some((h, &b"bits"[..])));
        assert_eq!(split_frame(&[]), None);
        assert_eq!(split_frame(&[200, 1]), None);
    }
}
