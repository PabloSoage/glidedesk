//! What a copy holds besides plain text (version 7), the same in both directions: text with
//! its formatting (HTML) and pictures (PNG).
//!
//! It is sent as soon as it is copied, in parts ([`crate::ClipPart`]) small enough that the
//! input behind one is not noticeably late. A new copy replaces one still on its way.

use crate::ClipPart;

/// Bytes per part.
pub const PART: usize = 256 << 10;
/// A copy larger than this is not sent, nor taken.
pub const MAX_CONTENT: usize = 32 << 20;
/// Pictures with more points than this are not decoded: a small PNG can unpack to anything.
#[cfg(feature = "images")]
const MAX_PIXELS: u64 = 64 << 20;

/// One copy, in every form it has.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Content {
    pub text: Option<String>,
    /// A fragment or a whole document, as the app that copied it gave it.
    pub html: Option<String>,
    pub png: Option<Vec<u8>>,
}

/// The form a [`ClipPart`] belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Form {
    Text,
    Html,
    Png,
}

impl Content {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: Some(text.into()),
            ..Self::default()
        }
    }

    /// Just text (or nothing): the older message is enough.
    pub fn is_plain(&self) -> bool {
        self.html.is_none() && self.png.is_none()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_none() && self.is_plain()
    }

    fn len(&self) -> usize {
        self.text.as_ref().map_or(0, String::len)
            + self.html.as_ref().map_or(0, String::len)
            + self.png.as_ref().map_or(0, Vec::len)
    }

    /// The messages that carry it, numbered `id`; `None` if it is too large.
    pub fn into_parts(self, id: u32) -> Option<impl Iterator<Item = ClipPart> + Send> {
        if self.len() > MAX_CONTENT {
            return None;
        }
        let forms = [
            (Form::Text, self.text.map(String::into_bytes)),
            (Form::Html, self.html.map(String::into_bytes)),
            (Form::Png, self.png),
        ];
        let mut parts: Vec<(Form, Vec<u8>)> = Vec::new();
        for (form, bytes) in forms {
            for chunk in bytes.iter().flat_map(|b| b.chunks(PART)) {
                parts.push((form, chunk.to_vec()));
            }
        }
        let n = parts.len();
        Some(
            parts
                .into_iter()
                .enumerate()
                .map(move |(i, (form, data))| ClipPart {
                    id,
                    form,
                    data,
                    last: i + 1 == n,
                }),
        )
    }
}

/// Puts the other side's parts together.
#[derive(Debug, Default)]
pub struct Assembly {
    id: Option<u32>,
    text: Vec<u8>,
    html: Vec<u8>,
    png: Vec<u8>,
    /// Too large, or not text: the rest of it is ignored.
    refused: bool,
}

impl Assembly {
    /// The whole copy, with its last part.
    pub fn push(&mut self, part: ClipPart) -> Option<Content> {
        if self.id != Some(part.id) {
            *self = Self {
                id: Some(part.id),
                ..Self::default()
            };
        }
        let held = self.text.len() + self.html.len() + self.png.len();
        if self.refused || held + part.data.len() > MAX_CONTENT {
            *self = Self {
                id: self.id,
                refused: true,
                ..Self::default()
            };
            return None;
        }
        match part.form {
            Form::Text => &mut self.text,
            Form::Html => &mut self.html,
            Form::Png => &mut self.png,
        }
        .extend_from_slice(&part.data);
        if !part.last {
            return None;
        }
        let all = std::mem::take(self);
        let text = |b: Vec<u8>| (!b.is_empty()).then(|| String::from_utf8(b).ok()).flatten();
        let c = Content {
            text: text(all.text),
            html: text(all.html),
            png: (!all.png.is_empty()).then_some(all.png),
        };
        (!c.is_empty()).then_some(c)
    }
}

/// A picture as rows of RGBA, top-down, straight alpha.
#[cfg(feature = "images")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[cfg(feature = "images")]
impl Picture {
    /// `None` if it is no PNG, or one that would unpack to too much.
    pub fn from_png(data: &[u8]) -> Option<Self> {
        let limit = png::Limits {
            bytes: MAX_PIXELS as usize * 4,
        };
        let mut d = png::Decoder::new_with_limits(std::io::Cursor::new(data), limit);
        d.set_transformations(png::Transformations::ALPHA | png::Transformations::STRIP_16);
        let mut r = d.read_info().ok()?;
        let (width, height) = (r.info().width, r.info().height);
        if u64::from(width) * u64::from(height) > MAX_PIXELS {
            return None;
        }
        let mut buf = vec![0; r.output_buffer_size()?];
        let info = r.next_frame(&mut buf).ok()?;
        buf.truncate(info.buffer_size());
        let rgba = match info.color_type {
            png::ColorType::Rgba => buf,
            png::ColorType::GrayscaleAlpha => buf
                .as_chunks::<2>()
                .0
                .iter()
                .flat_map(|&[g, a]| [g, g, g, a])
                .collect(),
            _ => return None,
        };
        (rgba.len() as u64 == u64::from(width) * u64::from(height) * 4).then_some(Self {
            width,
            height,
            rgba,
        })
    }

    pub fn to_png(&self) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        let mut e = png::Encoder::new(&mut out, self.width, self.height);
        e.set_color(png::ColorType::Rgba);
        e.set_depth(png::BitDepth::Eight);
        e.set_compression(png::Compression::Fast);
        let mut w = e.write_header().ok()?;
        w.write_image_data(&self.rgba).ok()?;
        w.finish().ok()?;
        Some(out)
    }
}

/// The clipboard of this computer.
#[cfg(all(feature = "clipboard", not(target_os = "android")))]
pub mod local {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use changes::{Changes, Ours};

    use super::{Content, Picture};

    /// How often the system is asked whether something was copied.
    const POLL: Duration = Duration::from_millis(250);

    /// Something copied here.
    pub enum Copied {
        Content(Content),
        Files(Vec<PathBuf>),
    }

    /// The clipboard, watched and set. It is read only when the system says that it changed
    /// ([`Changes`]), and not when we changed it, so that neither side of a session echoes
    /// the other's copy back.
    pub struct Shared {
        ours: Arc<Ours>,
        /// Kept open: on X11 what we put on the clipboard is served by this object and
        /// disappears with it.
        owner: Mutex<arboard::Clipboard>,
    }

    impl Shared {
        /// `on_copy` gets each new copy, and `None` now and then; it stops with `false`.
        pub fn start(
            mut on_copy: impl FnMut(Option<Copied>) -> bool + Send + 'static,
        ) -> Result<Self, String> {
            let open = || arboard::Clipboard::new().map_err(|e| e.to_string());
            let (owner, ours) = (Mutex::new(open()?), Arc::<Ours>::default());
            // What is on the clipboard at start is not a new copy.
            let mut changes = Changes::new(Arc::clone(&ours))
                .ok_or("the system does not say when something is copied")?;
            let mut cb = open()?;
            std::thread::Builder::new()
                .name("clipboard".into())
                .spawn(move || {
                    loop {
                        std::thread::sleep(POLL);
                        let copied = if changes.any() { take(&mut cb) } else { None };
                        if !on_copy(copied) {
                            return;
                        }
                    }
                })
                .map_err(|e| e.to_string())?;
            Ok(Self { ours, owner })
        }

        pub fn set(&self, content: &Content) -> Result<(), String> {
            let mut cb = self.owner.lock().unwrap();
            self.ours.change(|| write(&mut cb, content))
        }

        pub fn set_files(&self, paths: &[PathBuf]) -> Result<(), String> {
            let mut cb = self.owner.lock().unwrap();
            let put = || cb.set().file_list(paths).map_err(|e| e.to_string());
            self.ours.change(put)
        }
    }

    fn take(cb: &mut arboard::Clipboard) -> Option<Copied> {
        if let Ok(files) = cb.get().file_list()
            && !files.is_empty()
        {
            return Some(Copied::Files(files));
        }
        let c = read(cb);
        (!c.is_empty()).then_some(Copied::Content(c))
    }

    /// What was copied. The picture only when there is no text: spreadsheets and the like
    /// add one of the text itself.
    pub fn read(cb: &mut arboard::Clipboard) -> Content {
        let text = cb.get_text().ok().filter(|t| !t.is_empty());
        let png = if text.is_none() { picture(cb) } else { None };
        Content {
            html: cb.get().html().ok().filter(|h| !h.is_empty()),
            text,
            png,
        }
    }

    fn picture(cb: &mut arboard::Clipboard) -> Option<Vec<u8>> {
        let i = cb.get_image().ok()?;
        Picture {
            width: i.width.try_into().ok()?,
            height: i.height.try_into().ok()?,
            rgba: i.bytes.into_owned(),
        }
        .to_png()
    }

    /// Puts it there, in the form that keeps the most of it.
    pub fn write(cb: &mut arboard::Clipboard, c: &Content) -> Result<(), String> {
        let done = if let Some(png) = &c.png {
            let p = Picture::from_png(png).ok_or("the picture cannot be read")?;
            cb.set_image(arboard::ImageData {
                width: p.width as usize,
                height: p.height as usize,
                bytes: p.rgba.into(),
            })
        } else if let Some(html) = &c.html {
            cb.set_html(html.as_str(), c.text.as_deref())
        } else if let Some(text) = &c.text {
            cb.set_text(text)
        } else {
            return Ok(());
        };
        done.map_err(|e| e.to_string())
    }

    /// Windows counts the changes: ours are the ones up to the number after setting it.
    #[cfg(windows)]
    mod changes {
        use std::sync::{Arc, Mutex};

        use windows_sys::Win32::System::DataExchange::GetClipboardSequenceNumber;

        fn sequence() -> u32 {
            // SAFETY: no preconditions.
            unsafe { GetClipboardSequenceNumber() }
        }

        /// The last change seen.
        #[derive(Default)]
        pub struct Ours(Mutex<u32>);

        impl Ours {
            pub fn change<T, E>(&self, set: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
                let mut seen = self.0.lock().unwrap();
                let r = set();
                *seen = sequence();
                r
            }
        }

        pub struct Changes(Arc<Ours>);

        impl Changes {
            pub fn new(ours: Arc<Ours>) -> Option<Self> {
                *ours.0.lock().unwrap() = sequence();
                Some(Self(ours))
            }

            /// Whether someone else copied something since the last call.
            pub fn any(&mut self) -> bool {
                let mut seen = self.0.0.lock().unwrap();
                let now = sequence();
                std::mem::replace(&mut *seen, now) != now
            }
        }
    }

    /// X11 (and Xwayland) sends an event for each new owner of the clipboard: as many of them are
    /// ours as times we set it.
    #[cfg(not(windows))]
    mod changes {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};

        use x11rb::connection::Connection;
        use x11rb::protocol::Event;
        use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
        use x11rb::protocol::xproto::ConnectionExt as _;
        use x11rb::rust_connection::RustConnection;

        #[derive(Default)]
        pub struct Ours(AtomicU32);

        impl Ours {
            pub fn change<T, E>(&self, set: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
                // Before: its event may come before `set` returns.
                self.0.fetch_add(1, Ordering::SeqCst);
                set().inspect_err(|_| {
                    self.one();
                })
            }

            /// Takes one of our changes off the count; `false` if there was none.
            fn one(&self) -> bool {
                self.0
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok()
            }
        }

        pub struct Changes {
            x: RustConnection,
            ours: Arc<Ours>,
        }

        impl Changes {
            pub fn new(ours: Arc<Ours>) -> Option<Self> {
                let (x, screen) = x11rb::connect(None).ok()?;
                let root = x.setup().roots.get(screen)?.root;
                let clipboard = x.intern_atom(false, b"CLIPBOARD").ok()?.reply().ok()?.atom;
                x.xfixes_query_version(5, 0).ok()?.reply().ok()?;
                x.xfixes_select_selection_input(
                    root,
                    clipboard,
                    SelectionEventMask::SET_SELECTION_OWNER,
                )
                .ok()?
                .check()
                .ok()?;
                Some(Self { x, ours })
            }

            /// Whether someone else copied something since the last call.
            pub fn any(&mut self) -> bool {
                let mut theirs = false;
                while let Ok(Some(e)) = self.x.poll_for_event() {
                    if let Event::XfixesSelectionNotify(e) = e
                        && e.owner != x11rb::NONE
                    {
                        // The last one counts.
                        theirs = !self.ours.one();
                    }
                }
                theirs
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send(c: &Content, id: u32) -> Vec<ClipPart> {
        c.clone().into_parts(id).unwrap().collect()
    }

    #[test]
    fn a_copy_arrives_whole() {
        let c = Content {
            text: Some("hola".into()),
            html: Some("<b>hola</b>".repeat(50_000)),
            png: Some((0..PART * 2 + 9).map(|i| i as u8).collect()),
        };
        let parts = send(&c, 3);
        assert!(parts.len() > 5 && parts.iter().all(|p| p.data.len() <= PART));
        let mut a = Assembly::default();
        let done: Vec<_> = parts.into_iter().filter_map(|p| a.push(p)).collect();
        assert_eq!(done, [c]);
    }

    #[test]
    fn a_newer_copy_replaces_one_on_its_way() {
        let old = Content {
            png: Some(vec![1; PART * 2]),
            ..Content::default()
        };
        let mut a = Assembly::default();
        assert_eq!(a.push(send(&old, 1).remove(0)), None);
        assert_eq!(
            a.push(send(&Content::text("new"), 2).remove(0)),
            Some(Content::text("new"))
        );
    }

    #[test]
    fn too_much_is_refused() {
        let big = Content {
            png: Some(vec![0; MAX_CONTENT + 1]),
            ..Content::default()
        };
        assert!(big.into_parts(1).is_none());
        // From a peer that sends it all the same, up to its last part.
        let mut a = Assembly::default();
        for i in 0..=MAX_CONTENT / PART + 1 {
            let part = ClipPart {
                id: 1,
                form: Form::Html,
                data: vec![b'x'; PART],
                last: i > MAX_CONTENT / PART,
            };
            assert_eq!(a.push(part), None);
        }
        assert!(a.html.is_empty());
    }

    #[cfg(feature = "images")]
    #[test]
    fn pictures_round_trip() {
        let p = Picture {
            width: 5,
            height: 3,
            rgba: (0..60).collect(),
        };
        let png = p.to_png().unwrap();
        assert_eq!(Picture::from_png(&png), Some(p));
        assert_eq!(Picture::from_png(&png[..20]), None);
        assert_eq!(Picture::from_png(b"no picture"), None);
        // A header that claims far more than there is.
        let mut bomb = png.clone();
        bomb[16..24].copy_from_slice(&[0, 1, 0, 0, 0, 1, 0, 0]);
        assert_eq!(Picture::from_png(&bomb), None);
    }
}
