//! The driver's log lines go to SteamVR's own log (`vrserver.txt`).

use std::io::Write;

struct Line(Vec<u8>);

impl Write for Line {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for Line {
    fn drop(&mut self) {
        crate::ffi::log(&String::from_utf8_lossy(&self.0));
    }
}

pub fn init() {
    let filter = tracing_subscriber::EnvFilter::try_from_env("GLIDEDESK_LOG")
        .unwrap_or_else(|_| "info".into());
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .without_time()
        .with_writer(|| Line(Vec::new()))
        .try_init();
}
