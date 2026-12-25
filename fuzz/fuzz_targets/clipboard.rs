//! Pictures copied on the other side, and the parts they come in.
#![no_main]

use glidedesk_proto::ClipPart;
use glidedesk_proto::clip::{Assembly, Form, Picture};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Some(p) = Picture::from_png(data) {
        assert_eq!(p.rgba.len(), p.width as usize * p.height as usize * 4);
    }
    let mut a = Assembly::default();
    for c in data.chunks(7) {
        a.push(ClipPart {
            id: u32::from(c[0] >> 6),
            form: [Form::Text, Form::Html, Form::Png][usize::from(c[0] % 3)],
            data: c[1..].to_vec(),
            last: c[0] & 32 != 0,
        });
    }
});
