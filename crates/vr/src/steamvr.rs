//! The real headset, through SteamVR on this computer (OpenVR; cpp/client.cpp).
//!
//! OpenVR rather than OpenXR: the other side is SteamVR too, so bones, finger curls, canted
//! eyes, hidden areas and trackers cross as they are, with nothing converted in between.

use std::ffi::{CStr, CString, c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use glidedesk_proto::vr::{BONES, Bone, Controller, Eye, Headset, Pose, button};
use serde_json::{Value, json};
use tracing::warn;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::core::Interface;

use crate::headset::{Device, Sample};

#[repr(C)]
#[derive(Clone, Copy)]
struct GdcPose {
    matrix: [f32; 12],
    velocity: [f32; 3],
    angular_velocity: [f32; 3],
    valid: u32,
}

#[repr(C)]
struct GdcHeadset {
    manufacturer: [c_char; 64],
    model: [c_char; 64],
    refresh: f32,
    render: [u32; 2],
    ipd: f32,
    projection: [[f32; 4]; 2],
    to_head: [[f32; 12]; 2],
    play_area: [f32; 2],
    adapter: i32,
    hidden_triangles: [u32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GdcHand {
    pose: GdcPose,
    buttons: u32,
    trigger: f32,
    trackpad: [f32; 2],
    trackpad_force: f32,
    stick: [f32; 2],
    grip: f32,
    grip_force: f32,
    fingers: [f32; 4],
    battery: f32,
}

#[repr(C)]
struct GdcTracking {
    head: GdcPose,
    worn: u32,
    hands: [GdcHand; 2],
    trackers: [GdcPose; 8],
}

unsafe extern "C" {
    fn gdc_init(vrclient: *const u16) -> *const c_char;
    fn gdc_shutdown();
    fn gdc_actions(manifest: *const c_char) -> *const c_char;
    fn gdc_headset(out: *mut GdcHeadset, hidden: *const [*mut f32; 2], room: u32);
    fn gdc_track(head_ahead: f32, hands_ahead: f32, out: *mut GdcTracking);
    fn gdc_skeleton(hand: u8, out: *mut f32) -> bool;
    fn gdc_wait() -> i32;
    fn gdc_photons() -> f32;
    fn gdc_submit(texture: *mut c_void, pose: *const f32) -> i32;
    fn gdc_quit() -> bool;
    fn gdc_haptic(hand: u8, seconds: f32, hz: f32, amplitude: f32);
}

/// Vertices of a hidden area mesh there is room for.
const HIDDEN_ROOM: usize = 3 * 2048;
/// A and B of one controller together for this long are its system button: the real one
/// opens the menu of this computer's SteamVR.
const SYSTEM_HOLD: Duration = Duration::from_millis(500);

/// Where SteamVR is installed (`openvrpaths.vrpath`, as OpenVR's own library does it).
pub fn runtime() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("VR_OVERRIDE") {
        return Ok(p.into());
    }
    let file = PathBuf::from(std::env::var_os("LOCALAPPDATA").context("no LOCALAPPDATA")?)
        .join("openvr")
        .join("openvrpaths.vrpath");
    let text = std::fs::read_to_string(&file)
        .context("SteamVR is not installed on this computer (or never ran)")?;
    let v: Value = serde_json::from_str(&text).with_context(|| format!("in {}", file.display()))?;
    v["runtime"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p.as_str().map(PathBuf::from))
        .find(|p| p.join("bin").exists())
        .context("SteamVR is not installed on this computer")
}

/// The actions this program reads and their bindings for the Index controllers, as the
/// files SteamVR wants. Returns the manifest's path.
fn write_actions() -> Result<PathBuf> {
    let dir = driver_glidedesk::config::dir().join("vr-actions");
    std::fs::create_dir_all(&dir)?;
    let (mut actions, mut sources, mut haptics, mut skeletons) = (vec![], vec![], vec![], vec![]);
    for side in ["left", "right"] {
        let mut action = |name: &str, kind: &str| {
            let path = format!("/actions/main/in/{side}_{name}");
            actions.push(json!({"name": path, "type": kind, "requirement": "optional"}));
            json!({"output": path})
        };
        let mut source = |path: &str, mode: &str, inputs: Value| {
            sources.push(json!({"path": format!("/user/hand/{side}/input/{path}"), "mode": mode, "inputs": inputs}));
        };
        source(
            "system",
            "button",
            json!({"click": action("system", "boolean")}),
        );
        source(
            "a",
            "button",
            json!({"click": action("a", "boolean"), "touch": action("a_touch", "boolean")}),
        );
        source(
            "b",
            "button",
            json!({"click": action("b", "boolean"), "touch": action("b_touch", "boolean")}),
        );
        source(
            "trigger",
            "trigger",
            json!({
                "click": action("trigger_click", "boolean"),
                "touch": action("trigger_touch", "boolean"),
                "pull": action("trigger", "vector1"),
            }),
        );
        source(
            "trackpad",
            "trackpad",
            json!({"position": action("trackpad", "vector2"), "touch": action("trackpad_touch", "boolean")}),
        );
        source(
            "trackpad",
            "force_sensor",
            json!({"force": action("trackpad_force", "vector1")}),
        );
        source(
            "thumbstick",
            "joystick",
            json!({
                "position": action("stick", "vector2"),
                "click": action("stick_click", "boolean"),
                "touch": action("stick_touch", "boolean"),
            }),
        );
        source(
            "grip",
            "trigger",
            json!({"pull": action("grip", "vector1"), "touch": action("grip_touch", "boolean")}),
        );
        source(
            "grip",
            "force_sensor",
            json!({"force": action("grip_force", "vector1")}),
        );
        let skeleton = format!("/actions/main/in/{side}_skeleton");
        actions.push(json!({
            "name": skeleton, "type": "skeleton", "requirement": "optional",
            "skeleton": format!("/skeleton/hand/{side}"),
        }));
        skeletons.push(
            json!({"output": skeleton, "path": format!("/user/hand/{side}/input/skeleton/{side}")}),
        );
        let haptic = format!("/actions/main/out/{side}_haptic");
        actions.push(json!({"name": haptic, "type": "vibration", "requirement": "optional"}));
        haptics.push(json!({"output": haptic, "path": format!("/user/hand/{side}/output/haptic")}));
    }
    let bindings = json!({
        "action_manifest_version": 0,
        "alias_info": {},
        "bindings": {"/actions/main": {
            "chords": [], "poses": [], "haptics": haptics, "skeleton": skeletons, "sources": sources,
        }},
        "controller_type": "knuckles",
        "description": "Every control goes to the other computer as it is",
        "name": "glidedesk VR",
        "options": {},
        "simulated_actions": [],
    });
    let manifest = json!({
        "actions": actions,
        "action_sets": [{"name": "/actions/main", "usage": "leftright"}],
        "default_bindings": [{"controller_type": "knuckles", "binding_url": "knuckles.json"}],
        "localization": [],
    });
    std::fs::write(
        dir.join("knuckles.json"),
        serde_json::to_string_pretty(&bindings)?,
    )?;
    let path = dir.join("actions.json");
    std::fs::write(&path, serde_json::to_string_pretty(&manifest)?)?;
    Ok(path)
}

pub struct SteamVr {
    /// Since when A and B are held together, per hand.
    both: Mutex<[Option<Instant>; 2]>,
    adapter: i32,
}

/// An error text of the C++ side.
fn check(e: *const c_char) -> Result<()> {
    if !e.is_null() {
        // SAFETY: a NUL-terminated text that stays valid until the next failing call.
        bail!("{}", unsafe { CStr::from_ptr(e) }.to_string_lossy());
    }
    Ok(())
}

fn text(s: &[c_char; 64]) -> String {
    let bytes: Vec<u8> = s
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn pose(p: &GdcPose) -> Option<Pose> {
    (p.valid != 0).then(|| Pose {
        velocity: p.velocity,
        angular_velocity: p.angular_velocity,
        ..Pose::from_matrix(&p.matrix)
    })
}

impl SteamVr {
    /// Starts SteamVR if it is not running, and becomes its running application.
    pub fn new() -> Result<Self> {
        let dll = runtime()?.join("bin").join("vrclient_x64.dll");
        ensure!(
            dll.exists(),
            "SteamVR's installation has no {}",
            dll.display()
        );
        let dll: Vec<u16> = dll.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: a NUL-terminated path; the calls that follow only run after this works.
        check(unsafe { gdc_init(dll.as_ptr()) }).context("SteamVR on this computer")?;
        let mut this = Self {
            both: Mutex::default(),
            adapter: -1,
        };
        let manifest = CString::new(write_actions()?.to_string_lossy().into_owned())?;
        // SAFETY: a NUL-terminated path.
        check(unsafe { gdc_actions(manifest.as_ptr()) })?;
        this.adapter = this.describe().1;
        Ok(this)
    }

    fn describe(&self) -> (Headset, i32) {
        let mut hidden = [vec![[0f32; 2]; HIDDEN_ROOM], vec![[0f32; 2]; HIDDEN_ROOM]];
        let pointers = [hidden[0].as_mut_ptr().cast(), hidden[1].as_mut_ptr().cast()];
        let mut h = std::mem::MaybeUninit::<GdcHeadset>::uninit();
        // SAFETY: the callee fills all of `h` and at most HIDDEN_ROOM vertices per eye.
        let h = unsafe {
            gdc_headset(h.as_mut_ptr(), &pointers, HIDDEN_ROOM as u32);
            h.assume_init()
        };
        let mut hidden = hidden
            .into_iter()
            .zip(h.hidden_triangles)
            .map(|(mut v, n)| {
                v.truncate(n as usize * 3);
                v
            });
        let mut eye = |i: usize| Eye {
            projection: h.projection[i],
            to_head: h.to_head[i],
            hidden: hidden.next().unwrap_or_default(),
        };
        let eyes = [eye(0), eye(1)];
        (
            Headset {
                manufacturer: text(&h.manufacturer),
                model: text(&h.model),
                refresh: h.refresh,
                render: h.render,
                ipd: h.ipd,
                eyes,
                play_area: h.play_area,
            },
            h.adapter,
        )
    }

    fn hand(&self, i: usize, h: &GdcHand) -> Option<Controller> {
        let mut buttons = h.buttons;
        let mut both = self.both.lock().unwrap();
        if buttons & (button::A | button::B) == button::A | button::B {
            let since = *both[i].get_or_insert_with(Instant::now);
            if since.elapsed() > SYSTEM_HOLD {
                buttons = (buttons & !(button::A | button::B)) | button::SYSTEM;
            }
        } else {
            both[i] = None;
        }
        Some(Controller {
            pose: pose(&h.pose)?,
            buttons,
            trigger: h.trigger,
            trackpad: h.trackpad,
            trackpad_force: h.trackpad_force,
            stick: h.stick,
            grip: h.grip,
            grip_force: h.grip_force,
            fingers: h.fingers,
            battery: h.battery,
        })
    }
}

impl Device for SteamVr {
    fn headset(&self) -> Headset {
        self.describe().0
    }

    fn adapter(&self) -> Option<u32> {
        u32::try_from(self.adapter).ok()
    }

    fn sample(&self, head_ahead: f32, hands_ahead: f32) -> Sample {
        let mut t = std::mem::MaybeUninit::<GdcTracking>::uninit();
        // SAFETY: the callee fills all of `t`.
        let t = unsafe {
            gdc_track(head_ahead, hands_ahead, t.as_mut_ptr());
            t.assume_init()
        };
        Sample {
            head: pose(&t.head),
            worn: t.worn != 0,
            hands: [self.hand(0, &t.hands[0]), self.hand(1, &t.hands[1])],
            trackers: t
                .trackers
                .iter()
                .enumerate()
                .filter_map(|(i, p)| Some((i as u8, pose(p)?)))
                .collect(),
        }
    }

    fn skeleton(&self, hand: u8) -> Option<Vec<Bone>> {
        let mut b = [[0f32; 7]; BONES];
        // SAFETY: room for 31 bones of 7 floats.
        unsafe { gdc_skeleton(hand, b.as_mut_ptr().cast()) }.then(|| {
            b.iter()
                .map(|v| Bone {
                    position: [v[0], v[1], v[2]],
                    rotation: [v[3], v[4], v[5], v[6]],
                })
                .collect()
        })
    }

    fn wait(&self) {
        // SAFETY: SteamVR is initialised.
        let e = unsafe { gdc_wait() };
        if e != 0 {
            // 101: another application has the focus; SteamVR slows these calls down then.
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn photons(&self) -> f32 {
        // SAFETY: SteamVR is initialised.
        unsafe { gdc_photons() }
    }

    fn submit(&self, texture: &ID3D11Texture2D, pose: &[f32; 12]) {
        // SAFETY: a live texture on the headset's GPU and 12 floats.
        let e = unsafe { gdc_submit(texture.as_raw(), pose.as_ptr()) };
        if e != 0 && e != 101 {
            warn!(error = e, "SteamVR did not take the picture");
        }
    }

    fn haptic(&self, hand: u8, seconds: f32, hz: f32, amplitude: f32) {
        // SAFETY: SteamVR is initialised.
        unsafe { gdc_haptic(hand, seconds, hz, amplitude) }
    }

    fn quit(&self) -> bool {
        // SAFETY: SteamVR is initialised.
        unsafe { gdc_quit() }
    }
}

impl Drop for SteamVr {
    fn drop(&mut self) {
        // SAFETY: called once, after the threads that use SteamVR have ended.
        unsafe { gdc_shutdown() }
    }
}
