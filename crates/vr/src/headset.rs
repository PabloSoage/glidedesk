//! What the session needs from a headset, and a simulated one to try everything without it.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use driver_glidedesk::timing::sleep_until;
use glidedesk_proto::vr::{BONES, Bone, Controller, Headset, Pose, button};
use tracing::info;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

#[derive(Clone, Debug, Default)]
pub struct Sample {
    /// `None` while the headset is not tracked.
    pub head: Option<Pose>,
    pub worn: bool,
    pub hands: [Option<Controller>; 2],
    pub trackers: Vec<(u8, Pose)>,
}

pub trait Device: Send + Sync {
    fn headset(&self) -> Headset;
    /// The GPU (its DXGI number) whose textures the headset takes.
    fn adapter(&self) -> Option<u32>;
    /// Poses this many seconds from now, and the controllers as they are.
    fn sample(&self, head_ahead: f32, hands_ahead: f32) -> Sample;
    fn skeleton(&self, hand: u8) -> Option<Vec<Bone>>;
    /// Until the next frame can be drawn.
    fn wait(&self);
    /// Seconds until a picture submitted now is seen.
    fn photons(&self) -> f32;
    /// Shows both eyes, side by side in one texture, drawn with the head at `pose`.
    fn submit(&self, texture: &ID3D11Texture2D, pose: &[f32; 12]);
    fn haptic(&self, hand: u8, seconds: f32, hz: f32, amplitude: f32);
    /// The headset's software is closing.
    fn quit(&self) -> bool;
}

/// A headset that looks around, with hands that wave and press buttons.
pub struct Simulated {
    refresh: f32,
    start: Instant,
    vsync: Mutex<Instant>,
}

/// The simulated right hand turns around its own x axis (rad/s), which points here.
pub const SPIN: f32 = 2.0;
const YAW: f32 = 0.7;

impl Simulated {
    pub fn new(refresh: f32) -> Self {
        Self {
            refresh,
            start: Instant::now(),
            vsync: Mutex::new(Instant::now()),
        }
    }

    fn period(&self) -> Duration {
        Duration::from_secs_f32(1.0 / self.refresh)
    }
}

/// Rotation by `angle` around a unit axis.
fn turn(axis: [f32; 3], angle: f32) -> [f32; 4] {
    let (s, c) = (angle / 2.0).sin_cos();
    [c, axis[0] * s, axis[1] * s, axis[2] * s]
}

/// The turn `b` and then `a`.
fn times(a: [f32; 4], b: [f32; 4]) -> [f32; 4] {
    [
        a[0] * b[0] - a[1] * b[1] - a[2] * b[2] - a[3] * b[3],
        a[0] * b[1] + a[1] * b[0] + a[2] * b[3] - a[3] * b[2],
        a[0] * b[2] - a[1] * b[3] + a[2] * b[0] + a[3] * b[1],
        a[0] * b[3] + a[1] * b[2] - a[2] * b[1] + a[3] * b[0],
    ]
}

impl Device for Simulated {
    fn headset(&self) -> Headset {
        Headset {
            refresh: self.refresh,
            ..Headset::default()
        }
    }

    fn adapter(&self) -> Option<u32> {
        None
    }

    fn sample(&self, head_ahead: f32, hands_ahead: f32) -> Sample {
        let now = self.start.elapsed().as_secs_f32();
        let t = now + head_ahead;
        let head = Pose {
            position: [0.1 * (t * 0.7).sin(), 1.6 + 0.02 * (t * 1.3).sin(), 0.0],
            rotation: turn([0.0, 1.0, 0.0], 0.6 * (t * 0.9).sin()),
            ..Pose::default()
        };
        let t = now + hands_ahead;
        let hand = |side: f32| Controller {
            pose: Pose {
                position: [side * 0.25, 1.2 + 0.1 * (t * 2.0).sin(), -0.4],
                rotation: if side > 0.0 {
                    times(turn([0.0, 1.0, 0.0], YAW), turn([1.0, 0.0, 0.0], t * SPIN))
                } else {
                    turn([1.0, 0.0, 0.0], 0.0)
                },
                velocity: [0.0, 0.2 * (t * 2.0).cos(), 0.0],
                angular_velocity: if side > 0.0 {
                    [SPIN * YAW.cos(), 0.0, -SPIN * YAW.sin()]
                } else {
                    [0.0; 3]
                },
            },
            buttons: if now % 2.0 < 0.5 {
                button::A | button::A_TOUCH
            } else {
                button::STICK_TOUCH
            },
            trigger: (now % 1.0).min(1.0),
            stick: [now.sin(), now.cos()],
            grip: 0.5,
            fingers: [now.sin().abs(); 4],
            battery: 0.8,
            ..Controller::default()
        };
        Sample {
            head: Some(head),
            worn: true,
            hands: [Some(hand(-1.0)), Some(hand(1.0))],
            trackers: Vec::new(),
        }
    }

    fn skeleton(&self, _hand: u8) -> Option<Vec<Bone>> {
        let bend = self.start.elapsed().as_secs_f32().sin().abs() * 0.5;
        let bone = |i: usize| Bone {
            position: [if i < 2 { 0.0 } else { 0.03 }, 0.0, 0.0],
            rotation: turn([0.0, 0.0, 1.0], if i < 2 { 0.0 } else { bend }),
        };
        Some((0..BONES).map(bone).collect())
    }

    fn wait(&self) {
        // SteamVR hands out the next frame some milliseconds before the vsync that shows it
        // is over; here, right at the vsync.
        let next = {
            let mut v = self.vsync.lock().unwrap();
            *v += self.period();
            if *v < Instant::now() {
                *v = Instant::now();
            }
            *v
        };
        sleep_until(next);
    }

    fn photons(&self) -> f32 {
        let next = *self.vsync.lock().unwrap() + self.period();
        next.saturating_duration_since(Instant::now()).as_secs_f32()
    }

    fn submit(&self, _texture: &ID3D11Texture2D, _pose: &[f32; 12]) {}

    fn haptic(&self, hand: u8, seconds: f32, hz: f32, amplitude: f32) {
        info!(hand, seconds, hz, amplitude, "Haptic pulse");
    }

    fn quit(&self) -> bool {
        false
    }
}
