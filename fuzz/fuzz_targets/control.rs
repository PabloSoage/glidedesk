//! The messages of the control channel, before and after the login.
#![no_main]

use glidedesk_proto::{ClientMsg, ServerMsg, files, vr};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let names = |entries: &[glidedesk_proto::FileEntry]| {
        let base = std::path::Path::new("/base");
        for e in entries {
            if let Ok(p) = files::safe_join(base, &e.path) {
                assert!(p.starts_with(base) && p != base);
                assert!(!p.components().any(|c| c == std::path::Component::ParentDir));
            }
        }
        files::total(entries);
    };
    if let Ok(ClientMsg::Files { entries, .. } | ClientMsg::Send { entries, .. }) =
        postcard::from_bytes(data)
    {
        names(&entries);
    }
    if let Ok(ServerMsg::Files { entries, .. } | ServerMsg::Send { entries, .. }) =
        postcard::from_bytes(data)
    {
        names(&entries);
    }
    let _ = postcard::from_bytes::<vr::ClientMsg>(data);
    let _ = postcard::from_bytes::<vr::ServerMsg>(data);
    let _ = vr::split_frame(data);
});
