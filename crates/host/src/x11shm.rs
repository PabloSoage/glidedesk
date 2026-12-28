//! Reads an X display through memory shared with its server (MIT-SHM 1.2): over the socket a
//! 4K picture is 33 MB copied in pieces for every frame.

use std::os::fd::AsRawFd as _;

use anyhow::{Context, Result, ensure};
use x11rb::connection::Connection as _;
use x11rb::protocol::shm::{ConnectionExt as _, Seg};
use x11rb::protocol::xproto::ImageFormat;
use x11rb::rust_connection::RustConnection;

/// Memory both sides see, of the server's making.
pub struct Shared {
    segment: Seg,
    at: *const u8,
    len: usize,
}

impl Shared {
    /// For pictures of up to `len` bytes. An error where the server cannot (an old one, or one
    /// on another computer).
    pub fn new(conn: &RustConnection, len: usize) -> Result<Self> {
        let v = conn.shm_query_version()?.reply()?;
        ensure!(
            (v.major_version, v.minor_version) >= (1, 2),
            "the X server's MIT-SHM is too old"
        );
        let segment = conn.generate_id()?;
        let size = u32::try_from(len)?;
        let reply = conn.shm_create_segment(segment, size, false)?.reply()?;
        // SAFETY: a new mapping, of memory the server made this large.
        let at = unsafe {
            let fd = reply.shm_fd.as_raw_fd();
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if at == libc::MAP_FAILED {
            let e = std::io::Error::last_os_error();
            let _ = conn.shm_detach(segment);
            return Err(e).context("mapping the X server's memory");
        }
        Ok(Self {
            segment,
            at: at.cast(),
            len,
        })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// Appends the pixels of `window`, `w`×`h`, to `to`.
    pub fn read(
        &self,
        conn: &RustConnection,
        window: u32,
        (w, h): (u32, u32),
        to: &mut Vec<u8>,
    ) -> Result<()> {
        let len = w as usize * h as usize * 4;
        ensure!(len <= self.len, "a larger picture than the memory for it");
        let format = ImageFormat::Z_PIXMAP.into();
        conn.shm_get_image(
            window,
            0,
            0,
            w as u16,
            h as u16,
            !0,
            format,
            self.segment,
            0,
        )?
        .reply()?;
        // SAFETY: mapped for `self.len` bytes until dropped; the server writes there only when
        // asked, by the call above, which it has answered.
        to.extend_from_slice(unsafe { std::slice::from_raw_parts(self.at, len) });
        Ok(())
    }

    pub fn close(self, conn: &RustConnection) {
        let _ = conn.shm_detach(self.segment);
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // SAFETY: mapped in `new`, and nothing borrowed from it is left.
        unsafe { libc::munmap(self.at.cast_mut().cast(), self.len) };
    }
}

// SAFETY: plain memory, only read.
unsafe impl Send for Shared {}
