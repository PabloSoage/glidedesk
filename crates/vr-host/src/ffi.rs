//! The calls between OpenVR's classes (cpp/driver.cpp) and the rest of the driver: the Rust
//! side of cpp/bridge.h.

use std::ffi::{CString, c_char, c_int, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, OnceLock};

use glidedesk_proto::vr::{Bone, Controller, Headset, Pose};
use tracing::{error, info};

use crate::hub::{Hub, Layer};

#[repr(C)]
pub struct GdPose {
    position: [f32; 3],
    rotation: [f32; 4],
    velocity: [f32; 3],
    angular_velocity: [f32; 3],
}

impl From<&Pose> for GdPose {
    fn from(p: &Pose) -> Self {
        Self {
            position: p.position,
            rotation: p.rotation,
            velocity: p.velocity,
            angular_velocity: p.angular_velocity,
        }
    }
}

#[repr(C)]
struct GdController {
    pose: GdPose,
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
struct GdBone {
    position: [f32; 3],
    rotation: [f32; 4],
}

#[repr(C)]
pub struct GdHeadset {
    manufacturer: [c_char; 64],
    model: [c_char; 64],
    refresh: f32,
    render: [u32; 2],
    ipd: f32,
    projection: [[f32; 4]; 2],
    to_head: [[f32; 12]; 2],
    hidden: [*const f32; 2],
    hidden_vertices: [u32; 2],
    play_area: [f32; 2],
    adapter_luid: u64,
}

#[repr(C)]
pub struct GdLayer {
    texture: [u64; 2],
    bounds: [[f32; 4]; 2],
    pose: [f32; 12],
    prediction: f32,
}

unsafe extern "C" {
    fn gdx_factory(name: *const c_char, error: *mut c_int) -> *mut c_void;
    fn gdx_log(text: *const c_char);
    fn gdx_vsync();
    fn gdx_head(pose: *const GdPose, worn: bool);
    fn gdx_controller(hand: u8, state: *const GdController);
    fn gdx_skeleton(hand: u8, bones: *const GdBone, count: u32);
    fn gdx_tracker(id: u8, pose: *const GdPose);
    fn gdx_headset_changed();
}

// What the rest of the driver tells SteamVR. Outside SteamVR (glidedesk-vr's test server)
// none of these does anything.

pub fn log(text: &str) {
    let text = CString::new(text.replace('\0', "")).expect("no NUL");
    // SAFETY: a valid C string, copied by the callee.
    unsafe { gdx_log(text.as_ptr()) }
}

pub fn vsync() {
    // SAFETY: no arguments; checks that the driver is running.
    unsafe { gdx_vsync() }
}

pub fn head(pose: &Pose, worn: bool) {
    // SAFETY: the pose outlives the call.
    unsafe { gdx_head(&GdPose::from(pose), worn) }
}

pub fn controller(hand: u8, state: Option<&Controller>) {
    let c = state.map(|c| GdController {
        pose: GdPose::from(&c.pose),
        buttons: c.buttons,
        trigger: c.trigger,
        trackpad: c.trackpad,
        trackpad_force: c.trackpad_force,
        stick: c.stick,
        grip: c.grip,
        grip_force: c.grip_force,
        fingers: c.fingers,
        battery: c.battery,
    });
    // SAFETY: null or a value that outlives the call.
    unsafe { gdx_controller(hand, c.as_ref().map_or(std::ptr::null(), |c| c)) }
}

pub fn skeleton(hand: u8, bones: &[Bone]) {
    let b: Vec<GdBone> = bones
        .iter()
        .map(|b| GdBone {
            position: b.position,
            rotation: b.rotation,
        })
        .collect();
    // SAFETY: `b` outlives the call and has that many bones.
    unsafe { gdx_skeleton(hand, b.as_ptr(), b.len() as u32) }
}

pub fn tracker(id: u8, pose: Option<&Pose>) {
    let p = pose.map(GdPose::from);
    // SAFETY: null or a value that outlives the call.
    unsafe { gdx_tracker(id, p.as_ref().map_or(std::ptr::null(), |p| p)) }
}

pub fn headset_changed() {
    // SAFETY: no arguments; checks that the driver is running.
    unsafe { gdx_headset_changed() }
}

// What SteamVR asks. A panic must not unwind into C++.

static HUB: OnceLock<Arc<Hub>> = OnceLock::new();

fn guarded<T: Default>(what: &str, f: impl FnOnce(&Arc<Hub>) -> T) -> T {
    let Some(hub) = HUB.get() else {
        return T::default();
    };
    catch_unwind(AssertUnwindSafe(|| f(hub))).unwrap_or_else(|_| {
        error!(what, "Panic in the driver");
        T::default()
    })
}

/// SteamVR's entry point into the driver.
///
/// # Safety
/// Called by SteamVR with a C string and a place for an error code (or null).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn HmdDriverFactory(name: *const c_char, error: *mut c_int) -> *mut c_void {
    // SAFETY: as received.
    unsafe { gdx_factory(name, error) }
}

#[unsafe(no_mangle)]
extern "C" fn gd_init() {
    let _ = catch_unwind(|| {
        crate::logging::init();
        match crate::start() {
            Ok(hub) => {
                info!(version = env!("CARGO_PKG_VERSION"), "glidedesk VR driver");
                let _ = HUB.set(hub);
            }
            Err(e) => error!(error = format!("{e:#}"), "The driver could not start"),
        }
    });
}

#[unsafe(no_mangle)]
extern "C" fn gd_shutdown() {
    guarded("shutdown", |h| h.stop());
}

#[unsafe(no_mangle)]
extern "C" fn gd_activated() {
    guarded("activated", |h| h.idle_pose());
}

fn c_text(s: &str) -> [c_char; 64] {
    let mut out = [0; 64];
    for (o, b) in out[..63].iter_mut().zip(s.bytes()) {
        *o = b as c_char;
    }
    out
}

/// # Safety
/// `out` is a valid place for a [`GdHeadset`].
#[unsafe(no_mangle)]
unsafe extern "C" fn gd_headset(out: *mut GdHeadset) {
    let (headset, luid): (Arc<Headset>, u64) = HUB
        .get()
        .map_or_else(Default::default, |h| (h.headset(), h.gpu.luid));
    let hidden = |i: usize| {
        (
            headset.eyes[i].hidden.as_ptr() as *const f32,
            headset.eyes[i].hidden.len() as u32,
        )
    };
    // SAFETY: `out` is valid. The vertex pointers stay valid because every headset shown to
    // SteamVR is kept (Hub::headset), and there are only a few per session.
    unsafe {
        out.write(GdHeadset {
            manufacturer: c_text(&headset.manufacturer),
            model: c_text(&headset.model),
            refresh: headset.refresh,
            render: headset.render,
            ipd: headset.ipd,
            projection: [headset.eyes[0].projection, headset.eyes[1].projection],
            to_head: [headset.eyes[0].to_head, headset.eyes[1].to_head],
            hidden: if HUB.get().is_some() {
                [hidden(0).0, hidden(1).0]
            } else {
                [std::ptr::null(); 2]
            },
            hidden_vertices: [hidden(0).1, hidden(1).1],
            play_area: headset.play_area,
            adapter_luid: luid,
        });
    }
}

/// # Safety
/// `out` has room for three handles.
#[unsafe(no_mangle)]
unsafe extern "C" fn gd_create_textures(
    pid: u32,
    w: u32,
    h: u32,
    format: u32,
    samples: u32,
    out: *mut [u64; 3],
) -> bool {
    guarded("create textures", |hub| {
        match hub.gpu.create_set(pid, w, h, format, samples) {
            Ok(handles) => {
                // SAFETY: as promised by the caller.
                unsafe { *out = handles };
                true
            }
            Err(e) => {
                error!(
                    w,
                    h,
                    format,
                    samples,
                    error = format!("{e:#}"),
                    "Creating shared textures failed"
                );
                false
            }
        }
    })
}

#[unsafe(no_mangle)]
extern "C" fn gd_destroy_textures(handle: u64) {
    guarded("destroy textures", |h| h.gpu.destroy_set(handle));
}

#[unsafe(no_mangle)]
extern "C" fn gd_destroy_process_textures(pid: u32) {
    guarded("destroy textures", |h| h.gpu.destroy_process(pid));
}

/// # Safety
/// Two handles in, room for two indices out.
#[unsafe(no_mangle)]
unsafe extern "C" fn gd_next_index(handles: *const [u64; 2], out: *mut [u32; 2]) {
    guarded("next index", |h| {
        // SAFETY: as promised by the caller.
        unsafe { *out = (*handles).map(|t| h.gpu.next_index(t)) }
    });
}

/// # Safety
/// `layer` is valid for the call.
#[unsafe(no_mangle)]
unsafe extern "C" fn gd_submit_layer(layer: *const GdLayer) {
    // SAFETY: as promised by the caller.
    let l = unsafe { &*layer };
    guarded("submit", |h| {
        h.submit(Layer {
            texture: l.texture,
            bounds: l.bounds,
            pose: l.pose,
            prediction: l.prediction,
        });
    });
}

#[unsafe(no_mangle)]
extern "C" fn gd_present(sync: u64) {
    guarded("present", |h| h.present(sync));
}

#[unsafe(no_mangle)]
extern "C" fn gd_wait_vsync() {
    guarded("vsync", |h| h.vsync.wait());
}

#[unsafe(no_mangle)]
extern "C" fn gd_haptic(hand: u8, seconds: f32, hz: f32, amplitude: f32) {
    guarded("haptic", |h| h.haptic(hand, seconds, hz, amplitude));
}
