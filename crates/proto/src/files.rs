//! Files over the native protocol, the same in both directions: on the clipboard (version 4)
//! and sent on purpose (version 7).
//!
//! - The side that copied files sends their list ([`crate::FileEntry`]: folders walked,
//!   paths relative to the copied items, `/`-separated) as `Files` with a fresh id.
//! - The other side reads them, when it needs them, with `FileRead` (one range of one
//!   file) and gets `FileData` back; [`Download`] drives that and writes to disk.
//! - Ranges are small ([`CHUNK`]) so the control channel keeps carrying input between them.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use crate::{FileData, FileEntry, FileRead};

/// Bytes per read: small enough that input queued behind one is not noticeably late.
pub const CHUNK: u32 = 256 << 10;
/// Entries offered at most (folders walked).
pub const MAX_ENTRIES: usize = 50_000;

/// Total size of a list, which may come from the other side: sizes that overflow count as
/// too large, not as small.
pub fn total(entries: &[FileEntry]) -> u64 {
    entries.iter().fold(0, |n, e| n.saturating_add(e.size))
}

/// Our copied files and folders, flattened.
#[derive(Debug, Default)]
pub struct Offer {
    pub entries: Vec<FileEntry>,
    /// The local path behind each entry.
    paths: Vec<PathBuf>,
}

impl Offer {
    pub fn new(items: &[PathBuf]) -> io::Result<Self> {
        let mut offer = Self::default();
        for item in items {
            let name = item
                .file_name()
                .ok_or_else(|| io::Error::other(format!("{} has no name", item.display())))?
                .to_string_lossy()
                .into_owned();
            offer.add(item, name)?;
        }
        Ok(offer)
    }

    fn add(&mut self, path: &Path, rel: String) -> io::Result<()> {
        if self.entries.len() >= MAX_ENTRIES {
            return Err(io::Error::other(format!("more than {MAX_ENTRIES} files")));
        }
        let meta = std::fs::metadata(path)?;
        self.entries.push(FileEntry {
            path: rel.clone(),
            size: if meta.is_dir() { 0 } else { meta.len() },
            dir: meta.is_dir(),
        });
        self.paths.push(path.to_owned());
        if meta.is_dir() {
            let mut children: Vec<_> = std::fs::read_dir(path)?.filter_map(Result::ok).collect();
            children.sort_by_key(std::fs::DirEntry::file_name);
            for child in children {
                let name = child.file_name().to_string_lossy().into_owned();
                self.add(&child.path(), format!("{rel}/{name}"))?;
            }
        }
        Ok(())
    }

    /// Total bytes of the files.
    pub fn bytes(&self) -> u64 {
        total(&self.entries)
    }

    /// Up to `len` bytes (at most [`CHUNK`]) of entry `index` from `offset`.
    pub fn read(&self, index: u32, offset: u64, len: u32) -> io::Result<Vec<u8>> {
        let (Some(entry), Some(path)) = (
            self.entries.get(index as usize),
            self.paths.get(index as usize),
        ) else {
            return Err(io::Error::other("no such file"));
        };
        if entry.dir {
            return Err(io::Error::other("a folder has no contents"));
        }
        let mut f = File::open(path)?;
        f.seek(SeekFrom::Start(offset))?;
        let mut buf = vec![0u8; len.min(CHUNK) as usize];
        let mut n = 0;
        while n < buf.len() {
            match f.read(&mut buf[n..])? {
                0 => break,
                k => n += k,
            }
        }
        buf.truncate(n);
        Ok(buf)
    }
}

/// `rel` as a path under `dir`, refusing anything that would leave it (absolute paths,
/// `..`, drive prefixes) or is empty.
pub fn safe_join(dir: &Path, rel: &str) -> io::Result<PathBuf> {
    if rel.starts_with('/') || rel.starts_with('\\') {
        return Err(io::Error::other(format!("unsafe path {rel:?}")));
    }
    let mut out = dir.to_owned();
    let mut parts = 0;
    for part in rel.split('/') {
        let p = Path::new(part);
        match p.components().next() {
            None => continue,
            Some(Component::Normal(_)) if p.components().count() == 1 => {
                out.push(part);
                parts += 1;
            }
            _ => return Err(io::Error::other(format!("unsafe path {rel:?}"))),
        }
        // Windows would read these as a stream or a device.
        if part.contains([':', '\\', '\0']) || (cfg!(windows) && reserved_on_windows(part)) {
            return Err(io::Error::other(format!("unsafe path {rel:?}")));
        }
    }
    if parts == 0 {
        return Err(io::Error::other("empty path"));
    }
    Ok(out)
}

/// Names Windows opens as a device (`NUL`, `com1.txt`), or as another file (it drops dots
/// and spaces at the end).
fn reserved_on_windows(name: &str) -> bool {
    if name.ends_with(['.', ' ']) {
        return true;
    }
    let stem = name.split('.').next().unwrap_or("").trim_end();
    let stem = stem.to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || ["COM", "LPT"].iter().any(|d| {
            stem.strip_prefix(d).is_some_and(|n| {
                let mut c = n.chars();
                matches!(c.next(), Some('0'..='9' | '¹' | '²' | '³')) && c.next().is_none()
            })
        })
}

/// Fetches the other side's files into a folder, range by range.
#[derive(Debug)]
pub struct Download {
    pub id: u32,
    dir: PathBuf,
    entries: Vec<FileEntry>,
    /// The file being fetched, and how much of it has arrived.
    current: usize,
    offset: u64,
    file: Option<File>,
    /// A read is out and not answered yet.
    waiting: bool,
    pub bytes: u64,
}

impl Download {
    /// Checks every path and creates the folders up front.
    pub fn new(dir: &Path, id: u32, entries: Vec<FileEntry>) -> io::Result<Self> {
        if entries.len() > MAX_ENTRIES {
            return Err(io::Error::other(format!("more than {MAX_ENTRIES} files")));
        }
        std::fs::create_dir_all(dir)?;
        for e in &entries {
            let path = safe_join(dir, &e.path)?;
            if e.dir {
                std::fs::create_dir_all(&path)?;
            }
        }
        Ok(Self {
            id,
            dir: dir.to_owned(),
            entries,
            current: 0,
            offset: 0,
            file: None,
            waiting: false,
            bytes: 0,
        })
    }

    /// The next read to ask for (`index`, `offset`, `len`); `None` when everything is here
    /// or a read is already out.
    pub fn next_request(&mut self) -> io::Result<Option<(u32, u64, u32)>> {
        if self.waiting {
            return Ok(None);
        }
        while let Some(e) = self.entries.get(self.current) {
            if e.dir {
                self.current += 1;
                continue;
            }
            if self.file.is_none() {
                let path = safe_join(&self.dir, &e.path)?;
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                self.file = Some(File::create(&path)?);
                self.offset = 0;
            }
            if self.offset >= e.size {
                self.file = None;
                self.current += 1;
                continue;
            }
            let len = (e.size - self.offset).min(u64::from(CHUNK)) as u32;
            self.waiting = true;
            return Ok(Some((self.current as u32, self.offset, len)));
        }
        Ok(None)
    }

    /// All files have arrived.
    pub fn done(&self) -> bool {
        !self.waiting && self.current >= self.entries.len()
    }

    /// The answer to the read that is out.
    pub fn on_data(&mut self, index: u32, offset: u64, data: &[u8]) -> io::Result<()> {
        if !self.waiting || index as usize != self.current || offset != self.offset {
            return Err(io::Error::other("an answer to a read that was not asked for"));
        }
        let size = self.entries[self.current].size;
        if data.is_empty() && self.offset < size {
            return Err(io::Error::other("the file got shorter while it was read"));
        }
        let take = data.len().min((size - self.offset) as usize);
        self.file
            .as_mut()
            .ok_or_else(|| io::Error::other("no file open"))?
            .write_all(&data[..take])?;
        self.offset += take as u64;
        self.bytes += take as u64;
        self.waiting = false;
        Ok(())
    }

    /// Removes what has arrived.
    fn discard(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    /// The copied items themselves (the top level of the list), in order.
    pub fn top_paths(&self) -> Vec<PathBuf> {
        let mut seen: Vec<&str> = Vec::new();
        for e in &self.entries {
            let top = e.path.split('/').find(|p| !p.is_empty()).unwrap_or("");
            if !top.is_empty() && !seen.contains(&top) {
                seen.push(top);
            }
        }
        seen.into_iter().map(|t| self.dir.join(t)).collect()
    }
}

/// Copies nobody will paste any more.
const OLD: u64 = 24 * 3600;

/// Removes from `base` the folders of [`new_folder`] older than a day.
fn prune(base: &Path, now: u64) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let stamp = name
            .to_str()
            .and_then(|n| n.strip_prefix("glidedesk-")?.split_once('-'))
            .and_then(|(secs, _)| secs.parse::<u64>().ok());
        if stamp.is_some_and(|t| t.saturating_add(OLD) < now) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// The user's downloads folder (in Termux too; the Android app has its own).
#[cfg(not(windows))]
pub fn downloads() -> Option<PathBuf> {
    let home = std::env::home_dir()?;
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map_or_else(|| home.join(".config"), PathBuf::from)
        .join("user-dirs.dirs");
    // XDG_DOWNLOAD_DIR="$HOME/Descargas"
    let named = std::fs::read_to_string(config).ok().and_then(|t| {
        let line = t.lines().find_map(|l| l.trim().strip_prefix("XDG_DOWNLOAD_DIR="))?;
        let dir = line.trim_matches('"');
        Some(match dir.strip_prefix("$HOME") {
            Some(rest) => home.join(rest.trim_start_matches('/')),
            None => PathBuf::from(dir),
        })
    });
    let dir = named.filter(|d| d.is_absolute()).unwrap_or_else(|| home.join("Downloads"));
    Some(if dir.is_dir() { dir } else { home })
}

/// What files are moved for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    /// Copied on the other side (`Files`): kept aside until they are pasted. A new copy
    /// replaces the one before.
    Paste,
    /// Sent to the other side (`Send`): they go to its downloads folder.
    Keep,
}

/// Copies larger than this are not fetched, as they are fetched whether pasted or not.
pub const PASTE_LIMIT: u64 = 4 << 30;
/// Files sent on purpose, all together.
pub const KEEP_LIMIT: u64 = 256 << 30;
/// Lists of sent files under way at a time, each way.
const MAX_KEEPS: usize = 16;

/// Our files the other side may read.
#[derive(Debug, Default)]
pub struct Offers {
    last_id: u32,
    list: Vec<(u32, Purpose, Arc<Offer>)>,
}

impl Offers {
    /// Offers these under the id returned.
    pub fn add(&mut self, purpose: Purpose, offer: Offer) -> u32 {
        self.last_id = self.last_id.wrapping_add(1);
        match purpose {
            Purpose::Paste => self.list.retain(|(_, p, _)| *p != Purpose::Paste),
            Purpose::Keep => {
                let keeps = self.list.iter().filter(|(_, p, _)| *p == Purpose::Keep);
                if keeps.count() >= MAX_KEEPS
                    && let Some(i) = self.list.iter().position(|(_, p, _)| *p == Purpose::Keep)
                {
                    self.list.remove(i);
                }
            }
        }
        self.list.push((self.last_id, purpose, Arc::new(offer)));
        self.last_id
    }

    pub fn get(&self, id: u32) -> Option<Arc<Offer>> {
        let found = self.list.iter().find(|(i, ..)| *i == id);
        found.map(|(.., o)| Arc::clone(o))
    }

    /// The other side has them, or does not want them.
    pub fn remove(&mut self, id: u32) {
        self.list.retain(|(i, ..)| *i != id);
    }
}

/// The answer to a read of one of our files.
pub fn answer(offer: Option<&Offer>, r: &FileRead) -> FileData {
    let result = match offer {
        Some(o) => o.read(r.index, r.offset, r.len),
        None => Err(io::Error::other("the files are no longer offered")),
    };
    let (data, error) = match result {
        Ok(d) => (d, None),
        Err(e) => (Vec::new(), Some(e.to_string())),
    };
    FileData {
        id: r.id,
        index: r.index,
        offset: r.offset,
        data,
        error,
    }
}

/// What comes next in a transfer.
#[derive(Debug)]
pub enum Step {
    /// Ask for this.
    Read(FileRead),
    /// All here, at these paths (the items themselves, not what is in them).
    Done { id: u32, purpose: Purpose, paths: Vec<PathBuf>, bytes: u64 },
    /// It ended here; nothing of it is left on the disk.
    Failed { id: u32, purpose: Purpose, error: io::Error },
    /// An answer to something given up.
    Nothing,
}

/// The other side's files on their way here.
#[derive(Debug, Default)]
pub struct Downloads {
    list: Vec<Incoming>,
}

#[derive(Debug)]
struct Incoming {
    purpose: Purpose,
    /// Where files to keep end up; until they are complete they are in a folder inside.
    base: PathBuf,
    files: Download,
}

impl Downloads {
    /// Starts fetching a list into a fresh folder in `base`.
    pub fn start(
        &mut self,
        purpose: Purpose,
        id: u32,
        entries: Vec<FileEntry>,
        base: &Path,
    ) -> Step {
        let limit = match purpose {
            Purpose::Paste => {
                self.list.retain(|d| d.purpose != Purpose::Paste);
                PASTE_LIMIT
            }
            Purpose::Keep => KEEP_LIMIT,
        };
        let failed = |error| Step::Failed { id, purpose, error };
        let bytes = total(&entries);
        if bytes > limit {
            return failed(io::Error::other(format!("{bytes} bytes are too many")));
        }
        if self.list.len() > MAX_KEEPS || self.list.iter().any(|d| d.files.id == id) {
            return failed(io::Error::other("too many transfers at a time"));
        }
        let files = new_folder(base).and_then(|dir| {
            Download::new(&dir, id, entries).inspect_err(|_| {
                let _ = std::fs::remove_dir_all(&dir);
            })
        });
        match files {
            Ok(files) => {
                self.list.push(Incoming {
                    purpose,
                    base: base.to_owned(),
                    files,
                });
                self.step(self.list.len() - 1)
            }
            Err(e) => failed(e),
        }
    }

    /// The answer to a read.
    pub fn on_data(&mut self, d: &FileData) -> Step {
        let Some(i) = self.list.iter().position(|x| x.files.id == d.id) else {
            return Step::Nothing;
        };
        let r = match &d.error {
            Some(e) => Err(io::Error::other(e.clone())),
            None => self.list[i].files.on_data(d.index, d.offset, &d.data),
        };
        match r {
            Ok(()) => self.step(i),
            Err(e) => self.fail(i, e),
        }
    }

    fn step(&mut self, i: usize) -> Step {
        let id = self.list[i].files.id;
        match self.list[i].files.next_request() {
            Ok(Some((index, offset, len))) => Step::Read(FileRead {
                id,
                index,
                offset,
                len,
            }),
            Ok(None) if self.list[i].files.done() => {
                let d = &self.list[i];
                let paths = match d.purpose {
                    Purpose::Paste => Ok(d.files.top_paths()),
                    Purpose::Keep => settle(&d.files, &d.base),
                };
                match paths {
                    Ok(paths) => {
                        let d = self.list.remove(i);
                        Step::Done {
                            id,
                            purpose: d.purpose,
                            paths,
                            bytes: d.files.bytes,
                        }
                    }
                    Err(e) => self.fail(i, e),
                }
            }
            Ok(None) => Step::Nothing,
            Err(e) => self.fail(i, e),
        }
    }

    fn fail(&mut self, i: usize, error: io::Error) -> Step {
        let d = self.list.remove(i);
        d.files.discard();
        Step::Failed {
            id: d.files.id,
            purpose: d.purpose,
            error,
        }
    }
}

impl Drop for Downloads {
    /// The connection ended: what was half done is of no use.
    fn drop(&mut self) {
        for d in &self.list {
            d.files.discard();
        }
    }
}

/// Moves a complete download from its own folder to `base`, under names free there.
fn settle(d: &Download, base: &Path) -> io::Result<Vec<PathBuf>> {
    #[cfg(windows)]
    for e in d.entries.iter().filter(|e| !e.dir) {
        mark_downloaded(&safe_join(&d.dir, &e.path)?);
    }
    let mut moved = Vec::new();
    for from in d.top_paths() {
        let to = free_name(base, &from)?;
        std::fs::rename(&from, &to)?;
        moved.push(to);
    }
    let _ = std::fs::remove_dir(&d.dir);
    Ok(moved)
}

/// `name.txt`, or `name (1).txt` if there is one.
fn free_name(base: &Path, item: &Path) -> io::Result<PathBuf> {
    let part = |p: Option<&std::ffi::OsStr>| p.map(|s| s.to_string_lossy().into_owned());
    let name = part(item.file_name()).ok_or_else(|| io::Error::other("a file with no name"))?;
    let (stem, ext) = match (part(item.file_stem()), part(item.extension())) {
        (Some(s), Some(e)) if !item.is_dir() => (s, format!(".{e}")),
        _ => (name.clone(), String::new()),
    };
    (0..10_000)
        .map(|n| match n {
            0 => base.join(&name),
            n => base.join(format!("{stem} ({n}){ext}")),
        })
        .find(|p| std::fs::symlink_metadata(p).is_err())
        .ok_or_else(|| io::Error::other("no free name"))
}

/// Tells Windows that a file comes from another computer, as browsers do: it then warns
/// before running it.
#[cfg(windows)]
fn mark_downloaded(path: &Path) {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    // Not every file system has streams.
    let _ = std::fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n");
}

/// A fresh folder under `base` for one transfer: `glidedesk-<seconds>-<n>`.
pub fn new_folder(base: &Path) -> io::Result<PathBuf> {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    prune(base, secs);
    for n in 0..1000 {
        let dir = base.join(format!("glidedesk-{secs}-{n}"));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                std::fs::create_dir_all(base)?;
                if n > 0 {
                    return Err(e);
                }
            }
        }
    }
    Err(io::Error::other("no free folder name"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "glidedesk-files-test-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn unsafe_paths_are_refused() {
        let d = Path::new("/base");
        assert_eq!(safe_join(d, "a/b.txt").unwrap(), Path::new("/base/a/b.txt"));
        for bad in ["../x", "a/../../x", "/etc/passwd", "", "a/c:x", "a\\..\\x"] {
            assert!(safe_join(d, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn device_names() {
        for bad in ["NUL", "nul.txt", "Com1", "LPT9.a.b", "x.", "x ", "aux .c", "com¹"] {
            assert!(reserved_on_windows(bad), "{bad}");
        }
        for ok in ["null", "com", "com10", "a.nul", "console.log", ".bashrc"] {
            assert!(!reserved_on_windows(ok), "{ok}");
        }
    }

    #[test]
    fn sizes_that_overflow_are_large() {
        let e = |size| FileEntry {
            path: "a".into(),
            size,
            dir: false,
        };
        assert_eq!(total(&[e(u64::MAX), e(2)]), u64::MAX);
    }

    #[test]
    fn a_folder_round_trips() {
        let src = temp("src");
        std::fs::create_dir_all(src.join("folder/sub")).unwrap();
        let big: Vec<u8> = (0..(CHUNK as usize * 2 + 17)).map(|i| i as u8).collect();
        std::fs::write(src.join("folder/sub/big.bin"), &big).unwrap();
        std::fs::write(src.join("folder/empty"), b"").unwrap();
        std::fs::write(src.join("one.txt"), b"hello").unwrap();
        let offer = Offer::new(&[src.join("folder"), src.join("one.txt")]).unwrap();
        assert_eq!(offer.bytes(), big.len() as u64 + 5);
        assert!(offer.entries.iter().any(|e| e.path == "folder/sub/big.bin"));

        let dst = temp("dst");
        let mut d = Download::new(&dst, 7, offer.entries.clone()).unwrap();
        let mut reads = 0;
        while let Some((index, offset, len)) = d.next_request().unwrap() {
            // Only one read at a time.
            assert!(d.next_request().unwrap().is_none());
            let data = offer.read(index, offset, len).unwrap();
            d.on_data(index, offset, &data).unwrap();
            reads += 1;
        }
        assert!(d.done());
        assert_eq!(reads, 4); // three ranges of the big file, one of one.txt
        assert_eq!(std::fs::read(dst.join("folder/sub/big.bin")).unwrap(), big);
        assert_eq!(std::fs::read(dst.join("folder/empty")).unwrap(), b"");
        assert_eq!(std::fs::read(dst.join("one.txt")).unwrap(), b"hello");
        assert_eq!(d.top_paths(), vec![dst.join("folder"), dst.join("one.txt")]);
        // An answer nobody asked for is refused.
        assert!(d.on_data(0, 0, b"x").is_err());
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dst);
    }

    fn fetch(downloads: &mut Downloads, offers: &Offers, mut step: Step) -> Step {
        while let Step::Read(r) = &step {
            step = downloads.on_data(&answer(offers.get(r.id).as_deref(), r));
        }
        step
    }

    #[test]
    fn sent_files_get_free_names() {
        let (src, dst) = (temp("send"), temp("kept"));
        std::fs::write(src.join("a.txt"), b"new").unwrap();
        std::fs::write(dst.join("a.txt"), b"old").unwrap();
        let (mut offers, mut downloads) = (Offers::default(), Downloads::default());
        let offer = Offer::new(&[src.join("a.txt")]).unwrap();
        let entries = offer.entries.clone();
        let id = offers.add(Purpose::Keep, offer);
        let first = downloads.start(Purpose::Keep, id, entries, &dst);
        let Step::Done { paths, bytes, .. } = fetch(&mut downloads, &offers, first) else {
            panic!("not done");
        };
        assert_eq!((paths, bytes), (vec![dst.join("a (1).txt")], 3));
        assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), b"old");
        // The folder it came through is gone.
        assert_eq!(std::fs::read_dir(&dst).unwrap().count(), 2);
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dst);
    }

    #[test]
    fn a_failed_transfer_leaves_nothing() {
        let (src, dst) = (temp("gone"), temp("partial"));
        std::fs::write(src.join("a"), vec![7; CHUNK as usize + 1]).unwrap();
        let (mut offers, mut downloads) = (Offers::default(), Downloads::default());
        let offer = Offer::new(&[src.join("a")]).unwrap();
        let entries = offer.entries.clone();
        let id = offers.add(Purpose::Keep, offer);
        let Step::Read(r) = downloads.start(Purpose::Keep, id, entries, &dst) else {
            panic!("nothing to read");
        };
        assert!(matches!(
            downloads.on_data(&answer(offers.get(id).as_deref(), &r)),
            Step::Read(_)
        ));
        offers.remove(id);
        let r = FileRead { offset: u64::from(CHUNK), ..r };
        assert!(matches!(
            downloads.on_data(&answer(offers.get(id).as_deref(), &r)),
            Step::Failed { .. }
        ));
        assert_eq!(std::fs::read_dir(&dst).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dst);
    }
}
