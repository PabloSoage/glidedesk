//! What the two sides of a shared folder say to each other, and the paths in it: whatever
//! comes, no name of a path leads out of the folder or means something else to the system.
#![no_main]

use glidedesk_tunnel::folder::names;
use glidedesk_tunnel::folder::wire::{self, Answer, Hello, Op, Result, Welcome};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = wire::parse::<Op>(data);
    let _ = wire::parse::<Result<Answer>>(data);
    let _ = wire::parse::<Welcome>(data);
    let _ = wire::parse::<Hello>(data);
    if let Ok(parts) = names::parts(data) {
        for n in parts {
            assert!(!n.is_empty() && n != b"." && n != b"..");
            assert!(!n.contains(&b'/') && !n.contains(&0));
            if let Ok(w) = names::to_windows(n) {
                assert!(!w.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|', '\0']));
                assert_eq!(names::from_windows(&w), n);
            }
        }
    }
});
