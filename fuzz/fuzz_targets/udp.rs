//! Media packets once decrypted: what a hostile server could send. The input is split in
//! packets by their length (u16).
#![no_main]

use std::time::Duration;

use glidedesk_proto::fec;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut r = fec::Reassembler::default();
    let mut rest = data;
    while let Some((len, tail)) = rest.split_first_chunk::<2>() {
        let n = usize::from(u16::from_le_bytes(*len)).min(tail.len());
        let (packet, tail) = tail.split_at(n);
        rest = tail;
        r.push(packet);
        if let Some(last) = fec::parse_sync(packet) {
            r.sync(last, Duration::from_millis(5));
        }
        let _ = fec::parse_sync_monitor(packet);
        let _ = fec::parse_audio(packet);
        let _ = fec::parse_hello(packet);
        let _ = fec::video_monitor(packet);
    }
});
