//! glidedesk VR: play VR games rendered by another computer.
//!
//! On the computer with the fast GPU, `glidedesk-vr host install` adds a driver to SteamVR.
//! On the one with the headset, `glidedesk-vr connect <host>`.

// Windows for now: SteamVR's driver encodes with Direct3D 11, and so does the headset's side
// decode.
#[cfg(windows)]
#[path = "../../desktop/src/audio.rs"]
mod audio;
#[cfg(windows)]
mod headset;
#[cfg(windows)]
mod pattern;
#[cfg(windows)]
mod session;
#[cfg(windows)]
mod setup;
#[cfg(windows)]
mod steamvr;
#[cfg(windows)]
mod video;

#[cfg(windows)]
mod app;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    app::main()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("glidedesk-vr runs on Windows only for now");
    std::process::exit(1);
}
