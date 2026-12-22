//! Compiles the C++ side of the SteamVR driver (cpp/driver.cpp) against Valve's header.

fn main() {
    println!("cargo:rerun-if-changed=cpp");
    println!("cargo:rerun-if-changed=../../third_party/openvr");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    cc::Build::new()
        .cpp(true)
        .std("c++17")
        .include("../../third_party/openvr")
        .file("cpp/driver.cpp")
        .warnings(false)
        .compile("glidedesk_vr_driver");
}
