//! The multiplexer of the tunnel, reading whatever comes, on either side.
#![no_main]

use glidedesk_tunnel::mux::{Mux, Side};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((first, data)) = data.split_first() else {
        return;
    };
    let side = if first & 1 == 0 {
        Side::Server
    } else {
        Side::Client
    };
    let accept = first & 2 == 0;
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    rt.block_on(async {
        let conn = tokio::io::join(std::io::Cursor::new(data.to_vec()), tokio::io::sink());
        let (mux, mut incoming) = Mux::start(conn, side);
        let mut streams = Vec::new();
        while let Some(i) = incoming.recv().await {
            if accept {
                streams.extend(i.accept().await);
            } else {
                i.refuse("no");
            }
        }
        mux.closed().await;
    });
});
