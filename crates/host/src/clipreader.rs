//! What was copied in Windows, also for the service.
//!
//! Windows shows a process of SYSTEM only the text of what a user copied: files, HTML and
//! pictures are left out, even for a thread that acts as the user (Windows Server 2025). The
//! service's helper has a process of the user read it (`service clipboard`), one for each copy.

use std::io::{self, Write as _};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

use glidedesk_proto::clip::{Content, local};
use tracing::debug;

use crate::userfiles;

/// More than any copy that is sent ([`glidedesk_proto::clip::MAX_CONTENT`]).
const MAX: usize = 64 << 20;

#[derive(Debug, Default, PartialEq)]
pub struct Copied {
    /// With files there is nothing else.
    pub files: Vec<PathBuf>,
    pub content: Content,
}

pub fn read(clipboard: &mut arboard::Clipboard) -> Copied {
    if crate::winservice::is_helper() {
        match userfiles::output_of("service clipboard", MAX).and_then(|b| unpack(&b)) {
            Ok(c) => return c,
            // Nobody signed in, say: what SYSTEM sees.
            Err(e) => debug!(%e, "The user's clipboard cannot be read as the user"),
        }
    }
    own(clipboard)
}

fn own(clipboard: &mut arboard::Clipboard) -> Copied {
    match clipboard.get().file_list() {
        Ok(files) if !files.is_empty() => Copied {
            files,
            ..Copied::default()
        },
        _ => Copied {
            files: Vec::new(),
            content: local::read(clipboard),
        },
    }
}

/// `service clipboard`: writes the clipboard to the standard output, for [`read`].
pub fn print() -> anyhow::Result<()> {
    let copied = own(&mut arboard::Clipboard::new()?);
    io::stdout().write_all(&pack(&copied))?;
    Ok(io::stdout().flush()?)
}

/// Each item: a letter, its length (u32, little endian) and its bytes. The last one is a dot: a
/// process that failed writes none.
fn pack(c: &Copied) -> Vec<u8> {
    let mut out = Vec::new();
    let mut item = |kind: u8, data: &[u8]| {
        out.push(kind);
        out.extend((data.len() as u32).to_le_bytes());
        out.extend(data);
    };
    for f in &c.files {
        let wide = f.as_os_str().encode_wide();
        item(b'f', &wide.flat_map(u16::to_le_bytes).collect::<Vec<_>>());
    }
    if let Some(t) = &c.content.text {
        item(b't', t.as_bytes());
    }
    if let Some(h) = &c.content.html {
        item(b'h', h.as_bytes());
    }
    if let Some(p) = &c.content.png {
        item(b'p', p);
    }
    item(b'.', &[]);
    out
}

/// It comes from a process that the user controls.
fn unpack(mut data: &[u8]) -> io::Result<Copied> {
    let bad = || io::Error::other("the answer makes no sense");
    let text = |b: &[u8]| String::from_utf8(b.to_vec()).map_err(io::Error::other);
    let mut c = Copied::default();
    while let Some((&kind, rest)) = data.split_first() {
        let (len, rest) = rest.split_first_chunk::<4>().ok_or_else(bad)?;
        let (item, rest) = rest
            .split_at_checked(u32::from_le_bytes(*len) as usize)
            .ok_or_else(bad)?;
        data = rest;
        match kind {
            b'f' => {
                let wide: Vec<u16> = item
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&b| u16::from_le_bytes(b))
                    .collect();
                c.files.push(std::ffi::OsString::from_wide(&wide).into());
            }
            b't' => c.content.text = Some(text(item)?),
            b'h' => c.content.html = Some(text(item)?),
            b'p' => c.content.png = Some(item.to_vec()),
            b'.' => return Ok(c),
            _ => return Err(bad()),
        }
    }
    Err(bad())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_and_unpacks() {
        let c = Copied {
            files: vec![r"C:\ñ\a b.txt".into(), r"D:\x".into()],
            content: Content {
                text: Some("canción €".into()),
                html: Some(String::new()),
                png: Some(vec![0, 255, 3]),
            },
        };
        let packed = pack(&c);
        assert_eq!(unpack(&packed).unwrap(), c);
        assert_eq!(
            unpack(&pack(&Copied::default())).unwrap(),
            Copied::default()
        );
        for n in [0, 1, 4, 7, packed.len() - 1] {
            assert!(unpack(&packed[..n]).is_err(), "{n}");
        }
        assert!(unpack(b"t\xff\xff\xff\xffabc").is_err());
        assert!(unpack(b"x\0\0\0\0").is_err());
    }
}
