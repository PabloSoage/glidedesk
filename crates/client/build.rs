//! Windows: WinFsp's library is loaded when a folder is mounted (glidedesk-tunnel).

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rustc-link-arg=/DELAYLOAD:winfsp-x64.dll");
    }
}
