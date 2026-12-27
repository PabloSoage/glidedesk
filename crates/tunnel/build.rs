//! Windows: WinFsp's library is only there if the user has installed it, so it is loaded
//! when a folder is mounted and not when the program starts.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        // For the tests and examples of this crate; each program says it in its own.
        println!("cargo:rustc-link-arg=/DELAYLOAD:winfsp-x64.dll");
        // As the programs do, so that what works here works in them.
        println!("cargo:rustc-link-arg=/DEPENDENTLOADFLAG:0x800");
        println!("cargo:rustc-link-arg=/DELAYLOAD:winfsp-a64.dll");
        println!("cargo:rustc-link-arg=/IGNORE:4199"); // the one that is not linked
    }
}
