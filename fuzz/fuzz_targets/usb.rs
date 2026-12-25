//! USB/IP from the client: it must not reach the server's kernel unless it answers something
//! the kernel asked for. The input holds the kernel's commands (length u16) and then the
//! client's answers.
#![no_main]

use std::io::Cursor;
use std::time::Duration;

use glidedesk_tunnel::usb::ip;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((len, rest)) = data.split_first_chunk::<2>() else {
        return;
    };
    let (system, client) = rest.split_at(usize::from(u16::from_le_bytes(*len)).min(rest.len()));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();
    rt.block_on(async {
        let mut r = Cursor::new(client.to_vec());
        while let Ok(Some(_)) = ip::read_command(&mut r).await {}
        let system = tokio::io::join(Cursor::new(system.to_vec()), tokio::io::sink());
        let client = tokio::io::join(Cursor::new(client.to_vec()), tokio::io::sink());
        let _ = tokio::time::timeout(Duration::from_millis(50), ip::relay(system, client)).await;
    });
});
