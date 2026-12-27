//! The side that has the folder: does what the other asks for, one thing after another, on a
//! thread of its own.
//!
//! Nothing outside the folder can be reached: every path is opened relative to it and the
//! system is told not to leave it (`cap-std`; on Linux `openat2` with `RESOLVE_BENEATH`), so
//! neither `..` nor a symbolic link leads out, not even one made in between.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt, SystemTimeSpec};
use cap_std::fs::{Dir, DirEntry, File, Metadata, OpenOptions};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::mpsc;

use super::names;
use super::wire::{self, Answer, Attr, Change, Fault, Hello, Kind, MOST, Op, Result, Space, Welcome, When};

// (Android's shared storage is not.)
pub const CASE_SENSITIVE: bool = cfg!(not(any(windows, target_os = "android")));
/// Files and lists open at once.
const OPEN: usize = 4096;
/// Names in an answer to `More`.
const NAMES: usize = 256;

enum Open {
    File(File),
    List(Vec<u8>, Box<cap_std::fs::ReadDir>),
}

/// A folder to share.
pub struct Folder {
    dir: Dir,
    path: PathBuf,
    pub name: String,
    read_only: bool,
    follow: bool,
    open: HashMap<u32, Open>,
    next: u32,
    /// What is mounted by us in it, and when that was looked at.
    ours: Option<(Instant, Vec<Vec<u8>>)>,
}

/// A path as a person writes it: `~` is the home folder.
pub fn expand(path: &str, home: impl FnOnce() -> io::Result<PathBuf>) -> io::Result<PathBuf> {
    let path = path.trim();
    if path.is_empty() || path == "~" {
        return home();
    }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        return Ok(home()?.join(rest));
    }
    // Relative to nowhere the user knows.
    if !Path::new(path).is_absolute() {
        return Ok(home()?.join(path));
    }
    Ok(path.into())
}

impl Folder {
    pub fn new(path: &Path, read_only: bool) -> io::Result<Self> {
        let say = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", path.display()));
        let full = path.canonicalize().map_err(say)?;
        let dir = Dir::open_ambient_dir(&full, cap_std::ambient_authority()).map_err(say)?;
        let name = full.file_name().map_or_else(
            || full.to_string_lossy().chars().filter(char::is_ascii_alphanumeric).collect(),
            |n| n.to_string_lossy().into_owned(),
        );
        Ok(Self {
            dir,
            name: if name.is_empty() { "disk".into() } else { name },
            path: full,
            read_only,
            follow: false,
            open: HashMap::new(),
            next: 1,
            ours: None,
        })
    }

    /// Whether it is, or is in, something that glidedesk has mounted inside the folder. Two
    /// computers that share their home folders would each find the other's in its own,
    /// without end, and each would wait for the other.
    fn ours(&mut self, path: &[u8]) -> bool {
        #[cfg(target_os = "linux")]
        {
            const FRESH: Duration = Duration::from_secs(1);
            if self.ours.as_ref().is_none_or(|(t, _)| t.elapsed() > FRESH) {
                use std::os::unix::ffi::OsStrExt;
                let inside = super::fuse::mounted()
                    .iter()
                    .filter_map(|m| Some(m.strip_prefix(&self.path).ok()?.as_os_str().as_bytes().to_vec()))
                    .collect();
                self.ours = Some((Instant::now(), inside));
            }
        }
        let list = self.ours.as_ref().map_or(&[][..], |(_, l)| l);
        list.iter().any(|m| {
            path.strip_prefix(&m[..])
                .is_some_and(|rest| m.is_empty() || rest.is_empty() || rest[0] == b'/')
        })
    }

    /// A path of the protocol as this system has it.
    fn local(&mut self, path: &[u8]) -> Result<PathBuf> {
        let mut p = PathBuf::new();
        for n in names::parts(path)? {
            #[cfg(unix)]
            p.push(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(n));
            #[cfg(windows)]
            p.push(names::to_windows(n)?);
        }
        if self.ours(path) {
            return Err(Fault::NotFound);
        }
        Ok(if path.is_empty() { ".".into() } else { p })
    }

    fn attr(&mut self, path: &[u8]) -> Result<Attr> {
        let p = self.local(path)?;
        let m = match self.follow {
            true => self.dir.metadata(p)?,
            false => self.dir.symlink_metadata(p)?,
        };
        attr(&m).ok_or(Fault::NotFound)
    }

    fn file(&self, n: u32) -> Result<&File> {
        match self.open.get(&n) {
            Some(Open::File(f)) => Ok(f),
            _ => Err(Fault::Invalid),
        }
    }

    fn keep(&mut self, o: Open) -> Result<u32> {
        if self.open.len() >= OPEN {
            return Err(Fault::TooManyOpen);
        }
        while self.open.contains_key(&self.next) {
            self.next = self.next.wrapping_add(1);
        }
        let n = self.next;
        self.next = n.wrapping_add(1);
        self.open.insert(n, o);
        Ok(n)
    }

    fn open(&mut self, path: &[u8], o: &mut OpenOptions) -> Result<Answer> {
        let p = self.local(path)?;
        o.follow(if self.follow { FollowSymlinks::Yes } else { FollowSymlinks::No });
        // Opening a pipe would wait for its other end.
        #[cfg(unix)]
        cap_std::fs::OpenOptionsExt::custom_flags(o, libc::O_NONBLOCK | libc::O_NOCTTY);
        let f = self.dir.open_with(p, o)?;
        let m = f.metadata()?;
        let attr = attr(&m).ok_or(Fault::NotFound)?;
        if attr.kind != Kind::File {
            return Err(Fault::IsDir);
        }
        let id = m.ino() ^ m.dev().rotate_left(40);
        let file = self.keep(Open::File(f))?;
        Ok(Answer::Opened { file, id, attr })
    }

    /// The next names of a list, with what a program is likely to ask next about each.
    fn more(&mut self, list: u32) -> Result<Answer> {
        let Some(Open::List(at, mut entries)) = self.open.remove(&list) else {
            return Err(Fault::Invalid);
        };
        let mut names = Vec::new();
        for e in entries.by_ref() {
            let e = e?;
            if let Some(n) = self.entry(&at, &e) {
                names.push(n);
                if names.len() == NAMES {
                    break;
                }
            }
        }
        self.open.insert(list, Open::List(at, entries));
        Ok(Answer::Names(names))
    }

    /// `None` for what is not shown: devices and pipes, names the protocol cannot carry, and
    /// what went away in between.
    fn entry(&mut self, at: &[u8], e: &DirEntry) -> Option<(Vec<u8>, Attr)> {
        #[cfg(unix)]
        let name = std::os::unix::ffi::OsStringExt::into_vec(e.file_name());
        #[cfg(windows)]
        let name = names::from_windows(e.file_name().to_str()?);
        let path = names::join(at, &name);
        if self.ours(&path) {
            return None;
        }
        let a = attr(&e.metadata().ok()?)?;
        if a.kind != Kind::Link || !self.follow {
            return Some((name, a));
        }
        // A link to a folder would be emptied by who deletes it as one.
        let a = self.attr(&path).ok()?;
        (a.kind == Kind::File).then_some((name, a))
    }

    fn set(&mut self, path: &[u8], file: Option<u32>, c: &Change) -> Result<Answer> {
        let time = |w: When| match w {
            When::Now => SystemTime::now(),
            When::At(s, n) => {
                let n = Duration::from_nanos(n.min(999_999_999).into());
                let s0 = Duration::from_secs(s.unsigned_abs());
                let at = match s < 0 {
                    true => SystemTime::UNIX_EPOCH.checked_sub(s0),
                    false => SystemTime::UNIX_EPOCH.checked_add(s0),
                };
                at.and_then(|t| t.checked_add(n)).unwrap_or(SystemTime::UNIX_EPOCH)
            }
        };
        let (accessed, modified) = (c.accessed.map(time), c.modified.map(time));
        // By Windows' rules only a file open for writing can have its times changed.
        let open = file.filter(|_| cfg!(unix) || c.size.is_some());
        if let Some(size) = c.size {
            match open {
                Some(f) => self.file(f)?.set_len(size)?,
                None => {
                    let p = self.local(path)?;
                    self.dir.open_with(p, OpenOptions::new().write(true))?.set_len(size)?;
                }
            }
        }
        if c.mode.is_some() || c.writable.is_some() {
            let p = self.local(path);
            let m = match open {
                Some(f) => self.file(f)?.metadata()?,
                None => self.dir.metadata(p.clone()?)?,
            };
            let mut perm = m.permissions();
            #[cfg(unix)]
            {
                use cap_std::fs::PermissionsExt;
                let mode = c.mode.unwrap_or(match c.writable {
                    Some(false) => perm.mode() & !0o222,
                    _ => perm.mode() | 0o200,
                });
                // Nobody becomes somebody else through a shared folder.
                perm.set_mode(mode & 0o1777);
            }
            #[cfg(windows)]
            perm.set_readonly(!c.writable.unwrap_or_else(|| c.mode.unwrap_or(0) & 0o200 != 0));
            match open {
                Some(f) => self.file(f)?.set_permissions(perm)?,
                None => self.dir.set_permissions(p?, perm)?,
            }
        }
        if accessed.is_some() || modified.is_some() {
            if let (Some(f), true) = (open, cfg!(unix)) {
                let mut t = std::fs::FileTimes::new();
                t = accessed.map_or(t, |a| t.set_accessed(a));
                t = modified.map_or(t, |m| t.set_modified(m));
                self.file(f)?.try_clone()?.into_std().set_times(t)?;
            } else {
                let spec = |t| SystemTimeSpec::Absolute(cap_std::time::SystemTime::from_std(t));
                let (a, m) = (accessed.map(spec), modified.map(spec));
                let p = self.local(path)?;
                match self.follow {
                    true => self.dir.set_times(p, a, m)?,
                    false => self.dir.set_symlink_times(p, a, m)?,
                }
            }
        }
        Ok(Answer::Attr(match open {
            Some(f) => attr(&self.file(f)?.metadata()?).ok_or(Fault::NotFound)?,
            None => self.attr(path)?,
        }))
    }

    /// Does it; what is read goes to `out`.
    fn run(&mut self, op: Op, data: &[u8], out: &mut Vec<u8>) -> Result<Answer> {
        let writes = match &op {
            Op::Open { write, .. } => *write,
            Op::Set { .. }
            | Op::Create { .. }
            | Op::Write { .. }
            | Op::MakeDir { .. }
            | Op::SymLink { .. }
            | Op::HardLink { .. }
            | Op::Remove { .. }
            | Op::Rename { .. } => true,
            _ => false,
        };
        if writes && self.read_only {
            return Err(Fault::ReadOnly);
        }
        Ok(match op {
            Op::Space => Answer::Space(space(&self.path)?),
            Op::Attr { path } => Answer::Attr(self.attr(&path)?),
            Op::AttrOf { file } => {
                Answer::Attr(attr(&self.file(file)?.metadata()?).ok_or(Fault::NotFound)?)
            }
            Op::Set { path, file, change } => self.set(&path, file, &change)?,
            Op::ReadLink { path } => {
                let p = self.local(&path)?;
                let to = self.dir.read_link_contents(p)?;
                #[cfg(unix)]
                let to = std::os::unix::ffi::OsStringExt::into_vec(to.into_os_string());
                #[cfg(windows)]
                let to = to.to_str().ok_or(Fault::BadName)?.replace('\\', "/").into_bytes();
                Answer::Link(to)
            }
            Op::List { path } => {
                let p = self.local(&path)?;
                let entries = Box::new(self.dir.read_dir(p)?);
                Answer::Listing {
                    list: self.keep(Open::List(path, entries))?,
                }
            }
            Op::More { list } => self.more(list)?,
            Op::Open { path, read, write } => {
                self.open(&path, OpenOptions::new().read(read || !write).write(write))?
            }
            Op::Create {
                path,
                mode,
                read,
                write: _,
                exclusive,
            } => {
                let mut o = OpenOptions::new();
                o.read(read).write(true).create(true).create_new(exclusive);
                #[cfg(unix)]
                cap_std::fs::OpenOptionsExt::mode(&mut o, mode & 0o777);
                #[cfg(windows)]
                let _ = mode;
                self.open(&path, &mut o)?
            }
            Op::Read { file, at, length } => {
                let length = (length as usize).min(MOST);
                let start = out.len();
                out.resize(start + length, 0);
                let mut n = 0;
                while n < length {
                    match read_at(self.file(file)?, &mut out[start + n..], at + n as u64)? {
                        0 => break,
                        m => n += m,
                    }
                }
                out.truncate(start + n);
                Answer::Data
            }
            Op::Write { file, at } => {
                let f = self.file(file)?;
                let mut n = 0;
                while n < data.len() {
                    match write_at(f, &data[n..], at + n as u64)? {
                        0 => return Err(Fault::Io),
                        m => n += m,
                    }
                }
                Answer::Done
            }
            Op::Sync { file, data } => {
                let f = self.file(file)?;
                match data {
                    true => f.sync_data()?,
                    false => f.sync_all()?,
                }
                Answer::Done
            }
            Op::Close { file } => {
                self.open.remove(&file);
                Answer::Done
            }
            Op::MakeDir { path, mode } => {
                let p = self.local(&path)?;
                #[cfg(unix)]
                {
                    let mut b = cap_std::fs::DirBuilder::new();
                    cap_std::fs::DirBuilderExt::mode(&mut b, mode & 0o1777);
                    self.dir.create_dir_with(p, &b)?;
                }
                #[cfg(windows)]
                {
                    let _ = mode;
                    self.dir.create_dir(p)?;
                }
                Answer::Attr(self.attr(&path)?)
            }
            Op::SymLink { path, target } => {
                let p = self.local(&path)?;
                #[cfg(unix)]
                {
                    let to: std::ffi::OsString = std::os::unix::ffi::OsStringExt::from_vec(target);
                    self.dir.symlink_contents(to, p)?;
                    Answer::Attr(self.attr(&path)?)
                }
                // It takes a privilege there, and to know what it leads to.
                #[cfg(windows)]
                {
                    let _ = (p, target);
                    return Err(Fault::Unsupported);
                }
            }
            Op::HardLink { from, to } => {
                let (from, p) = (self.local(&from)?, self.local(&to)?);
                self.dir.hard_link(from, &self.dir, p)?;
                Answer::Attr(self.attr(&to)?)
            }
            Op::Remove { path, dir } => {
                if path.is_empty() {
                    return Err(Fault::Busy);
                }
                let p = self.local(&path)?;
                match dir {
                    true => self.dir.remove_dir(p)?,
                    false => self.dir.remove_file_or_symlink(p)?,
                }
                Answer::Done
            }
            Op::Rename { from, to, replace } => {
                if from.is_empty() || to.is_empty() {
                    return Err(Fault::Busy);
                }
                // Only the case may change, where that is the same file.
                let same = cfg!(windows) && from.eq_ignore_ascii_case(&to);
                let (a, b) = (self.local(&from)?, self.local(&to)?);
                if !replace && !same && self.dir.symlink_metadata(&b).is_ok() {
                    return Err(Fault::Exists);
                }
                self.dir.rename(a, &self.dir, b)?;
                Answer::Done
            }
        })
    }
}

#[cfg(unix)]
fn read_at(f: &File, b: &mut [u8], at: u64) -> io::Result<usize> {
    cap_std::fs::FileExt::read_at(f, b, at)
}

#[cfg(unix)]
fn write_at(f: &File, b: &[u8], at: u64) -> io::Result<usize> {
    cap_std::fs::FileExt::write_at(f, b, at)
}

#[cfg(windows)]
fn read_at(f: &File, b: &mut [u8], at: u64) -> io::Result<usize> {
    cap_std::fs::FileExt::seek_read(f, b, at)
}

#[cfg(windows)]
fn write_at(f: &File, b: &[u8], at: u64) -> io::Result<usize> {
    cap_std::fs::FileExt::seek_write(f, b, at)
}

/// `None` for what is not a file, a folder or a link.
fn attr(m: &Metadata) -> Option<Attr> {
    let t = m.file_type();
    let kind = match () {
        () if t.is_symlink() => Kind::Link,
        () if t.is_dir() => Kind::Dir,
        () if t.is_file() => Kind::File,
        () => return None,
    };
    let time = |t: io::Result<cap_std::time::SystemTime>| {
        let t = t.map_or(SystemTime::UNIX_EPOCH, cap_std::time::SystemTime::into_std);
        match t.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
            Err(e) => {
                let d = e.duration();
                match d.subsec_nanos() {
                    0 => (-(d.as_secs() as i64), 0),
                    n => (-(d.as_secs() as i64) - 1, 1_000_000_000 - n),
                }
            }
        }
    };
    let modified = time(m.modified());
    #[cfg(unix)]
    let (mode, links, changed) = {
        use cap_std::fs::MetadataExt;
        let links = cap_fs_ext::MetadataExt::nlink(m) as u32;
        (m.mode() & 0o777, links, (m.ctime(), m.ctime_nsec() as u32))
    };
    #[cfg(windows)]
    let (mode, links, changed) = {
        let mode = if kind == Kind::Dir { 0o755 } else { 0o644 };
        // Of a folder it says something else.
        let read_only = m.permissions().readonly() && kind != Kind::Dir;
        (if read_only { mode & 0o555 } else { mode }, 1, modified)
    };
    Some(Attr {
        kind,
        size: m.len(),
        mode,
        links,
        modified,
        accessed: time(m.accessed()),
        changed,
        created: time(m.created()),
    })
}

#[cfg(unix)]
fn space(path: &Path) -> io::Result<Space> {
    let p = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str()))?;
    // SAFETY: a structure of numbers, valid as zeros, that the call fills in.
    let s = unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(p.as_ptr(), &mut s) != 0 {
            return Err(io::Error::last_os_error());
        }
        s
    };
    #[allow(clippy::unnecessary_cast)] // narrower on some systems
    let of = |blocks| blocks as u64 * s.f_frsize as u64;
    Ok(Space {
        total: of(s.f_blocks),
        free: of(s.f_bfree),
        available: of(s.f_bavail),
    })
}

#[cfg(windows)]
fn space(path: &Path) -> io::Result<Space> {
    use std::os::windows::ffi::OsStrExt;
    let p: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut s = Space::default();
    // SAFETY: a string that ends in zero and three numbers to fill in.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
            p.as_ptr(),
            &mut s.available,
            &mut s.total,
            &mut s.free,
        )
    };
    match ok {
        0 => Err(io::Error::last_os_error()),
        _ => Ok(s),
    }
}

/// Runs what it is given as whom the folder is read and written: the user of the session,
/// where this program is not.
pub type AsUser = fn(&mut dyn FnMut());

/// Shares the folder until `stream` ends, or the result is no longer awaited.
pub async fn serve<S>(mut folder: Folder, stream: S, as_user: AsUser) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite,
{
    const BUFFER: usize = 128 << 10;
    let (rd, wr) = tokio::io::split(stream);
    let mut rd = BufReader::with_capacity(BUFFER, rd);
    let mut wr = BufWriter::with_capacity(BUFFER, wr);
    let welcome = Welcome {
        name: folder.name.clone(),
        read_only: folder.read_only,
        case_sensitive: CASE_SENSITIVE,
    };
    wr.write_all(&wire::message(0, &welcome, &[])).await?;
    wr.flush().await?;
    let hello: Hello = wire::first(&mut rd).await?;
    folder.follow = hello.follow;
    // Bounded, so that nobody makes this side keep more than some megabytes.
    let (asked, mut ask) = mpsc::channel::<Vec<u8>>(16);
    let (answer, mut answers) = mpsc::channel::<Vec<u8>>(16);
    let work = tokio::task::spawn_blocking(move || {
        let mut result = Ok(());
        as_user(&mut || {
            while let Some(m) = ask.blocking_recv() {
                let (id, op, data) = match wire::parse::<Op>(&m) {
                    Ok(p) => p,
                    Err(e) => {
                        result = Err(e);
                        return;
                    }
                };
                let mut out = Vec::new();
                let a = folder.run(op, data, &mut out);
                if a.is_err() {
                    out.clear();
                }
                if answer.blocking_send(wire::message(id, &a, &out)).is_err() {
                    return;
                }
            }
        });
        result
    });
    let read = async {
        while let Some(m) = wire::read(&mut rd).await? {
            if asked.send(m).await.is_err() {
                break; // it says why itself
            }
        }
        drop(asked);
        std::future::pending::<io::Result<()>>().await
    };
    let write = async {
        while let Some(m) = answers.recv().await {
            wr.write_all(&m).await?;
            if answers.is_empty() {
                wr.flush().await?;
            }
        }
        wr.shutdown().await
    };
    tokio::select! {
        r = read => r?,
        r = write => r?,
    }
    work.await.map_err(io::Error::other)?
}
