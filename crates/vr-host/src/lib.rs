//! glidedesk VR, rendering side: a SteamVR driver whose headset is on another computer.
//!
//! SteamVR loads this library (`cpp/driver.cpp` implements OpenVR's driver classes, `ffi`
//! joins them to the rest). Games render as for a headset on this computer; each finished
//! frame is squeezed and converted on the GPU (`gpu`), encoded (`nvenc`) and sent (`hub`,
//! `server`) to the computer with the headset, whose `glidedesk-vr connect` sends back
//! poses, buttons and fingers. The protocol is `glidedesk_proto::vr`.
#![cfg_attr(not(windows), allow(dead_code))]

pub mod config;

#[cfg(windows)]
mod ffi;
#[cfg(windows)]
pub mod gpu;
#[cfg(windows)]
pub mod hub;
#[cfg(windows)]
mod logging;
#[cfg(windows)]
mod nvenc;
#[cfg(windows)]
mod server;
#[cfg(windows)]
pub mod timing;

/// The format of the host's sound blocks, which `winaudio` takes from its crate.
#[cfg(windows)]
mod sound {
    pub const RATE: u32 = 48_000;
    pub const CHANNELS: u16 = 2;
    /// 20 ms.
    pub const BLOCK: usize = (RATE as usize / 50) * CHANNELS as usize * 2;
}

#[cfg(windows)]
#[path = "../../host/src/winaudio.rs"]
mod winaudio;

#[cfg(windows)]
pub use server::{fingerprint, start};

/// The calling thread runs ahead of ordinary ones (a frame waits for it).
#[cfg(windows)]
pub fn raise_thread_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
    };
    // SAFETY: the pseudo handle of this thread.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
}
