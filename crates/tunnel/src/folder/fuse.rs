//! Mounts a shared folder on Linux, through the kernel's FUSE: any user can, with the
//! `fusermount3` of the distribution, and only that user sees what is in it.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use fuser::{
    BackgroundSession, Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags,
    Generation, INodeNo, KernelConfig, LockOwner, Mode, MountOption, OpenAccMode, OpenFlags, Owner,
    RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyDirectoryPlus, ReplyEmpty,
    ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request, SecurityContext, SetAttr, TimeOrNow,
    WriteFlags,
};

use super::names;
use super::remote::{Handle, List, Remote};
use super::wire::{Answer, Attr, Change, Fault, Kind, Op, Result, When};

/// As the kernel names the file system (`fuse.glidedesk`).
const TYPE: &str = "glidedesk";
/// How long the kernel may believe what it was told: what the other computer changes is seen
/// after that.
const FRESH: Duration = Duration::from_secs(1);
/// Each waits for the answer to one question.
const THREADS: usize = 16;

fn errno(f: Fault) -> Errno {
    match f {
        Fault::Io => Errno::EIO,
        Fault::NotFound => Errno::ENOENT,
        Fault::Exists => Errno::EEXIST,
        Fault::Denied => Errno::EACCES,
        Fault::NotEmpty => Errno::ENOTEMPTY,
        Fault::IsDir => Errno::EISDIR,
        Fault::NotDir => Errno::ENOTDIR,
        Fault::Full => Errno::ENOSPC,
        Fault::ReadOnly => Errno::EROFS,
        Fault::Invalid | Fault::BadName => Errno::EINVAL,
        Fault::TooBig => Errno::EFBIG,
        Fault::Busy => Errno::EBUSY,
        Fault::OtherDisk => Errno::EXDEV,
        Fault::Unsupported => Errno::EOPNOTSUPP,
        Fault::TooManyOpen => Errno::EMFILE,
    }
}

/// The mounts of glidedesk in this system, of any of its programs.
pub fn mounted() -> Vec<PathBuf> {
    let text = std::fs::read("/proc/self/mountinfo").unwrap_or_default();
    text.split(|b| *b == b'\n').filter_map(mount_of_ours).collect()
}

/// `36 35 0:50 / /home/u/glidedesk/docs rw … - fuse.glidedesk docs rw`.
fn mount_of_ours(line: &[u8]) -> Option<PathBuf> {
    let mut f = line.split(|b| *b == b' ');
    let at = f.nth(4)?;
    f.find(|f| f == b"-")?;
    if f.next()?.strip_prefix(b"fuse.")? != TYPE.as_bytes() {
        return None;
    }
    // Spaces and the like come in octal.
    let mut path = Vec::new();
    let mut i = 0;
    while i < at.len() {
        let code = at[i..].strip_prefix(b"\\").and_then(|r| r.get(..3));
        let code = code.and_then(|c| u8::from_str_radix(std::str::from_utf8(c).ok()?, 8).ok());
        path.push(code.unwrap_or(at[i]));
        i += if code.is_some() { 4 } else { 1 };
    }
    Some(OsString::from_vec(path).into())
}

struct Node {
    parent: u64,
    name: Vec<u8>,
    /// How many times the kernel has been told of it.
    known: u64,
    /// Its name is not its any more: deleted, or something else took its place.
    gone: bool,
    /// Handles open on it.
    open: Vec<u64>,
}

/// The numbers the kernel uses for files, and where they are.
struct Nodes {
    nodes: HashMap<u64, Node>,
    numbers: HashMap<(u64, Vec<u8>), u64>,
    next: u64,
}

impl Nodes {
    fn new() -> Self {
        let root = Node {
            parent: 0,
            name: Vec::new(),
            known: 1,
            gone: false,
            open: Vec::new(),
        };
        Self {
            nodes: HashMap::from([(INodeNo::ROOT.0, root)]),
            numbers: HashMap::new(),
            next: INodeNo::ROOT.0 + 1,
        }
    }

    fn path(&self, mut n: u64) -> Result<Vec<u8>> {
        let mut names = Vec::new();
        while n != INodeNo::ROOT.0 {
            let node = self.nodes.get(&n).filter(|n| !n.gone).ok_or(Fault::NotFound)?;
            names.push(&node.name[..]);
            n = node.parent;
        }
        names.reverse();
        Ok(names.join(&b'/'))
    }

    /// The number of a file the kernel is about to be told of.
    fn tell(&mut self, parent: u64, name: &[u8]) -> u64 {
        let n = *self.numbers.entry((parent, name.to_vec())).or_insert(self.next);
        if n == self.next {
            self.next += 1;
        }
        let node = self.nodes.entry(n).or_insert_with(|| Node {
            parent,
            name: name.to_vec(),
            known: 0,
            gone: false,
            open: Vec::new(),
        });
        node.known += 1;
        n
    }

    fn forget(&mut self, n: u64, times: u64) {
        let Some(node) = self.nodes.get_mut(&n) else {
            return;
        };
        node.known = node.known.saturating_sub(times);
        if node.known == 0 && n != INodeNo::ROOT.0 {
            let node = self.nodes.remove(&n).expect("just seen");
            if !node.gone {
                self.numbers.remove(&(node.parent, node.name));
            }
        }
    }

    fn removed(&mut self, parent: u64, name: &[u8]) {
        if let Some(n) = self.numbers.remove(&(parent, name.to_vec()))
            && let Some(node) = self.nodes.get_mut(&n)
        {
            node.gone = true;
        }
    }

    fn renamed(&mut self, from: (u64, &[u8]), to: (u64, &[u8])) {
        if from == to {
            return;
        }
        self.removed(to.0, to.1);
        if let Some(n) = self.numbers.remove(&(from.0, from.1.to_vec())) {
            self.numbers.insert((to.0, to.1.to_vec()), n);
            if let Some(node) = self.nodes.get_mut(&n) {
                (node.parent, node.name) = (to.0, to.1.to_vec());
            }
        }
    }
}

/// A folder open to be listed.
struct Listing {
    list: Option<List>,
    names: Vec<(Vec<u8>, Attr)>,
    /// Somebody has read from it: from the start again is a new list.
    read: bool,
}

struct Fs {
    remote: Remote,
    nodes: Mutex<Nodes>,
    files: Mutex<HashMap<u64, Arc<Handle>>>,
    lists: Mutex<HashMap<u64, Arc<Mutex<Listing>>>>,
    next: AtomicU64,
    /// Whose everything is shown to be.
    owner: (u32, u32),
}

impl Fs {
    fn show(&self, n: u64, a: &Attr) -> FileAttr {
        let time = |(s, n): (i64, u32)| {
            let whole = Duration::from_secs(s.unsigned_abs());
            let t = match s < 0 {
                true => SystemTime::UNIX_EPOCH.checked_sub(whole),
                false => SystemTime::UNIX_EPOCH.checked_add(whole),
            };
            t.and_then(|t| t.checked_add(Duration::from_nanos(n.into())))
                .unwrap_or(SystemTime::UNIX_EPOCH)
        };
        FileAttr {
            ino: INodeNo(n),
            size: a.size,
            blocks: a.size.div_ceil(512),
            atime: time(a.accessed),
            mtime: time(a.modified),
            ctime: time(a.changed),
            crtime: time(a.created),
            kind: match a.kind {
                Kind::File => FileType::RegularFile,
                Kind::Dir => FileType::Directory,
                Kind::Link => FileType::Symlink,
            },
            perm: (a.mode & 0o777) as u16,
            nlink: a.links,
            uid: self.owner.0,
            gid: self.owner.1,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn path(&self, n: INodeNo) -> Result<Vec<u8>> {
        self.nodes.lock().unwrap().path(n.0)
    }

    fn child(&self, parent: INodeNo, name: &OsStr) -> Result<Vec<u8>> {
        Ok(names::join(&self.path(parent)?, name.as_bytes()))
    }

    /// Tells the kernel of a file.
    fn entry(&self, parent: INodeNo, name: &OsStr, a: Result<Attr>, reply: ReplyEntry) {
        match a {
            Ok(a) => {
                let n = self.nodes.lock().unwrap().tell(parent.0, name.as_bytes());
                reply.entry(&FRESH, &self.show(n, &a), Generation(0));
            }
            Err(e) => reply.error(errno(e)),
        }
    }

    fn file(&self, fh: FileHandle) -> Result<Arc<Handle>> {
        self.files.lock().unwrap().get(&fh.0).cloned().ok_or(Fault::Io)
    }

    /// An open handle on the file: one the kernel gave, or any, since a deleted file has no
    /// path to ask about.
    fn any_file(&self, n: INodeNo, fh: Option<FileHandle>) -> Option<Arc<Handle>> {
        let fh = fh.map(|f| f.0).or_else(|| {
            let nodes = self.nodes.lock().unwrap();
            nodes.nodes.get(&n.0)?.open.last().copied()
        })?;
        self.files.lock().unwrap().get(&fh).cloned()
    }

    fn keep(&self, n: u64, h: Arc<Handle>) -> FileHandle {
        let fh = self.next.fetch_add(1, Ordering::Relaxed);
        self.files.lock().unwrap().insert(fh, h);
        if let Some(node) = self.nodes.lock().unwrap().nodes.get_mut(&n) {
            node.open.push(fh);
        }
        FileHandle(fh)
    }

    fn set(&self, n: INodeNo, c: &SetAttr, fh: Option<FileHandle>) -> Result<Attr> {
        // Everything is shown as this user's, and stays the other's.
        if c.uid.is_some_and(|u| u != self.owner.0) || c.gid.is_some_and(|g| g != self.owner.1) {
            return Err(Fault::Denied);
        }
        let when = |t: TimeOrNow| match t {
            TimeOrNow::Now => When::Now,
            TimeOrNow::SpecificTime(t) => match t.duration_since(SystemTime::UNIX_EPOCH) {
                Ok(d) => When::At(d.as_secs() as i64, d.subsec_nanos()),
                Err(e) => {
                    let d = e.duration();
                    match d.subsec_nanos() {
                        0 => When::At(-(d.as_secs() as i64), 0),
                        n => When::At(-(d.as_secs() as i64) - 1, 1_000_000_000 - n),
                    }
                }
            },
        };
        let file = self.any_file(n, fh);
        let op = Op::Set {
            path: self.path(n).unwrap_or_default(),
            // Without one from the kernel it may not be open for writing.
            file: file.as_ref().filter(|_| fh.is_some() || c.size.is_none()).map(|h| h.file),
            change: Change {
                size: c.size,
                mode: c.mode.map(|m| m.bits().into()),
                writable: None,
                accessed: c.atime.map(when),
                modified: c.mtime.map(when),
            },
        };
        if let Op::Set { path, file: None, .. } = &op
            && path.is_empty()
            && n != INodeNo::ROOT
        {
            return Err(Fault::NotFound);
        }
        let a = self.remote.attr(&op);
        if let (Some(_), Some(h)) = (c.size, file) {
            h.resized();
        }
        a
    }

    /// Gives the names of a folder from `offset` on to `add`, which says when it is full.
    fn names(
        &self,
        n: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut add: impl FnMut(u64, &[u8], &Attr) -> bool,
    ) -> Result<()> {
        let l = self.lists.lock().unwrap().get(&fh.0).cloned().ok_or(Fault::Io)?;
        let mut l = l.lock().unwrap();
        if offset == 0 && l.read {
            *l = Listing {
                list: Some(self.remote.list(&self.path(n)?)?),
                names: Vec::new(),
                read: false,
            };
        }
        l.read = true;
        let mut i = offset as usize;
        loop {
            while i >= l.names.len() {
                let Some(list) = &l.list else { return Ok(()) };
                let more = list.more()?;
                if more.is_empty() {
                    l.list = None;
                }
                l.names.extend(more);
            }
            let (name, a) = &l.names[i];
            if add(i as u64 + 1, name, a) {
                return Ok(());
            }
            i += 1;
        }
    }
}

fn access(flags: OpenFlags) -> (bool, bool) {
    match flags.acc_mode() {
        OpenAccMode::O_RDONLY => (true, false),
        OpenAccMode::O_WRONLY => (false, true),
        OpenAccMode::O_RDWR => (true, true),
    }
}

fn empty(r: Result<()>, reply: ReplyEmpty) {
    match r {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(errno(e)),
    }
}

impl Filesystem for Fs {
    fn init(&mut self, _req: &Request, config: &mut KernelConfig) -> io::Result<()> {
        // What it does not take it says, and goes on with what it had.
        let _ = config.set_max_write(super::wire::MOST as u32);
        let _ = config.set_max_readahead(1 << 20).or_else(|most| config.set_max_readahead(most));
        let _ = config.set_max_background(64);
        for c in [
            fuser::InitFlags::FUSE_DO_READDIRPLUS,
            fuser::InitFlags::FUSE_READDIRPLUS_AUTO,
            fuser::InitFlags::FUSE_AUTO_INVAL_DATA,
            fuser::InitFlags::FUSE_PARALLEL_DIROPS,
            fuser::InitFlags::FUSE_MAX_PAGES,
        ] {
            let _ = config.add_capabilities(c);
        }
        Ok(())
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let a = self.child(parent, name).and_then(|path| self.remote.attr(&Op::Attr { path }));
        self.entry(parent, name, a, reply);
    }

    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        self.nodes.lock().unwrap().forget(ino.0, nlookup);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        let op = match self.any_file(ino, fh) {
            Some(h) => Ok(Op::AttrOf { file: h.file }),
            None => self.path(ino).map(|path| Op::Attr { path }),
        };
        match op.and_then(|op| self.remote.attr(&op)) {
            Ok(a) => reply.attr(&FRESH, &self.show(ino.0, &a)),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        changes: SetAttr,
        fh: Option<FileHandle>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        match self.set(ino, &changes, fh) {
            Ok(a) => reply.attr(&FRESH, &self.show(ino.0, &a)),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        match self.path(ino).and_then(|path| self.remote.ask(&Op::ReadLink { path })) {
            Ok(Answer::Link(to)) => reply.data(&to),
            Ok(_) => reply.error(Errno::EIO),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn mknod(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        kind: FileType,
        mode: Mode,
        _umask: Mode,
        _rdev: u32,
        _owner: Owner,
        _security_contexts: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        if kind != FileType::RegularFile {
            return reply.error(Errno::EPERM);
        }
        let a = self.child(parent, name).and_then(|path| {
            let (_, a) = self.remote.open(&Op::Create {
                path,
                mode: mode.bits().into(),
                read: false,
                write: true,
                exclusive: true,
            })?;
            Ok(a)
        });
        self.entry(parent, name, a, reply);
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: Mode,
        _umask: Mode,
        _owner: Owner,
        _security_contexts: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let mode = mode.bits().into();
        let a = self.child(parent, name);
        let a = a.and_then(|path| self.remote.attr(&Op::MakeDir { path, mode }));
        self.entry(parent, name, a, reply);
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let r = self.child(parent, name);
        let r = r.and_then(|path| self.remote.done(&Op::Remove { path, dir: false }));
        if r.is_ok() {
            self.nodes.lock().unwrap().removed(parent.0, name.as_bytes());
        }
        empty(r, reply);
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let r = self.child(parent, name);
        let r = r.and_then(|path| self.remote.done(&Op::Remove { path, dir: true }));
        if r.is_ok() {
            self.nodes.lock().unwrap().removed(parent.0, name.as_bytes());
        }
        empty(r, reply);
    }

    fn symlink(
        &self,
        _req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        _owner: Owner,
        _security_contexts: &[SecurityContext<'_>],
        reply: ReplyEntry,
    ) {
        let target = target.as_os_str().as_bytes().to_vec();
        let a = self.child(parent, link_name);
        let a = a.and_then(|path| self.remote.attr(&Op::SymLink { path, target }));
        self.entry(parent, link_name, a, reply);
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        if !(flags - RenameFlags::RENAME_NOREPLACE).is_empty() {
            return reply.error(Errno::EINVAL);
        }
        let r = self.child(parent, name).and_then(|from| {
            let to = self.child(newparent, newname)?;
            let replace = !flags.contains(RenameFlags::RENAME_NOREPLACE);
            self.remote.done(&Op::Rename { from, to, replace })
        });
        if r.is_ok() {
            let (from, to) = ((parent.0, name.as_bytes()), (newparent.0, newname.as_bytes()));
            self.nodes.lock().unwrap().renamed(from, to);
        }
        empty(r, reply);
    }

    fn link(
        &self,
        _req: &Request,
        ino: INodeNo,
        newparent: INodeNo,
        newname: &OsStr,
        reply: ReplyEntry,
    ) {
        let a = self.path(ino).and_then(|from| {
            let to = self.child(newparent, newname)?;
            self.remote.attr(&Op::HardLink { from, to })
        });
        self.entry(newparent, newname, a, reply);
    }

    fn open(
        &self,
        _req: &Request,
        ino: INodeNo,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        reply: ReplyOpen,
    ) {
        let (read, write) = access(flags);
        let r = self.path(ino);
        match r.and_then(|path| self.remote.open(&Op::Open { path, read, write })) {
            Ok((h, _)) => reply.opened(self.keep(ino.0, h), FopenFlags::empty()),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: Mode,
        _umask: Mode,
        flags: OpenFlags,
        _kill_suid_gid: bool,
        _owner: Owner,
        _security_contexts: &[SecurityContext<'_>],
        reply: ReplyCreate,
    ) {
        let (read, write) = access(flags);
        let r = self.child(parent, name).and_then(|path| {
            let exclusive = flags.0 & libc::O_EXCL != 0;
            self.remote.open(&Op::Create {
                path,
                mode: mode.bits().into(),
                read,
                write,
                exclusive,
            })
        });
        match r {
            Ok((h, a)) => {
                let n = self.nodes.lock().unwrap().tell(parent.0, name.as_bytes());
                let fh = self.keep(n, h);
                let a = self.show(n, &a);
                reply.created(&FRESH, &a, Generation(0), fh, FopenFlags::empty());
            }
            Err(e) => reply.error(errno(e)),
        }
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        match self.file(fh).and_then(|h| h.read(offset, size as usize)) {
            Ok(d) => reply.data(&d),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        match self.file(fh).and_then(|h| h.write_behind(offset, data)) {
            Ok(()) => reply.written(data.len() as u32),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        empty(self.file(fh).and_then(|h| h.flush()), reply);
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        datasync: bool,
        reply: ReplyEmpty,
    ) {
        empty(self.file(fh).and_then(|h| h.sync(datasync)), reply);
    }

    fn release(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        if let Some(node) = self.nodes.lock().unwrap().nodes.get_mut(&ino.0) {
            node.open.retain(|o| *o != fh.0);
        }
        drop(self.files.lock().unwrap().remove(&fh.0));
        reply.ok();
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        match self.path(ino).and_then(|p| self.remote.list(&p)) {
            Ok(list) => {
                let l = Listing {
                    list: Some(list),
                    names: Vec::new(),
                    read: false,
                };
                let fh = self.next.fetch_add(1, Ordering::Relaxed);
                self.lists.lock().unwrap().insert(fh, Arc::new(Mutex::new(l)));
                reply.opened(FileHandle(fh), FopenFlags::empty());
            }
            Err(e) => reply.error(errno(e)),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let r = self.names(ino, fh, offset, |next, name, a| {
            let known = self.nodes.lock().unwrap().numbers.get(&(ino.0, name.to_vec())).copied();
            let kind = self.show(0, a).kind;
            reply.add(INodeNo(known.unwrap_or(u64::MAX)), next, kind, OsStr::from_bytes(name))
        });
        match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn readdirplus(
        &self,
        _req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectoryPlus,
    ) {
        let r = self.names(ino, fh, offset, |next, name, a| {
            let n = self.nodes.lock().unwrap().tell(ino.0, name);
            let a = self.show(n, a);
            let full = reply.add(next, OsStr::from_bytes(name), &FRESH, &a, Generation(0));
            if full {
                self.nodes.lock().unwrap().forget(n, 1);
            }
            full
        });
        match r {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(errno(e)),
        }
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        drop(self.lists.lock().unwrap().remove(&fh.0));
        reply.ok();
    }

    fn fsyncdir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    // These the kernel asks once, and then does without.
    fn statx(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: Option<FileHandle>,
        _mask: fuser::StatxMask,
        reply: fuser::ReplyStatx,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn copy_file_range(
        &self,
        _req: &Request,
        _ino_in: INodeNo,
        _fh_in: FileHandle,
        _offset_in: u64,
        _ino_out: INodeNo,
        _fh_out: FileHandle,
        _offset_out: u64,
        _len: u64,
        _flags: fuser::CopyFileRangeFlags,
        reply: fuser::ReplyCopyFileRange,
    ) {
        reply.error(Errno::ENOSYS);
    }

    // Every time some program tries one: a file here has none.
    fn ioctl(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _flags: fuser::IoctlFlags,
        _cmd: u32,
        _in_data: &[u8],
        _out_size: u32,
        reply: fuser::ReplyIoctl,
    ) {
        reply.error(Errno::ENOTTY);
    }

    fn listxattr(&self, _req: &Request, _ino: INodeNo, _size: u32, reply: fuser::ReplyXattr) {
        reply.error(Errno::ENOSYS);
    }

    fn getxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _size: u32,
        reply: fuser::ReplyXattr,
    ) {
        reply.error(Errno::ENOSYS);
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        match self.remote.ask(&Op::Space) {
            Ok(Answer::Space(s)) => {
                const BLOCK: u32 = 4096;
                let b = |n: u64| n / u64::from(BLOCK);
                reply.statfs(b(s.total), b(s.free), b(s.available), 0, 0, BLOCK, 255, BLOCK);
            }
            Ok(_) => reply.error(Errno::EIO),
            Err(e) => reply.error(errno(e)),
        }
    }
}

/// A mounted folder; it is unmounted when dropped.
pub struct Mounted {
    session: Option<BackgroundSession>,
    pub at: PathBuf,
}

/// Mounts in `base`, under `name` or one like it.
pub fn mount(remote: &Remote, base: &Path, name: &str, read_only: bool) -> io::Result<Mounted> {
    std::fs::create_dir_all(base)?;
    // Left by a program that was killed: nobody answers there.
    for old in mounted().iter().filter(|m| m.parent() == Some(base)) {
        let gone = |e: io::Error| e.raw_os_error() == Some(libc::ENOTCONN);
        if std::fs::metadata(old).is_err_and(gone) {
            let mut c = std::process::Command::new("fusermount3");
            let _ = c.args(["-u", "-z", "--"]).arg(old).status();
        }
    }
    let mut at = base.join(name);
    for n in 2.. {
        let taken = mounted().contains(&at);
        match std::fs::create_dir(&at) {
            Ok(()) => break,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let free = || std::fs::read_dir(&at).is_ok_and(|mut d| d.next().is_none());
                if !taken && free() {
                    break;
                }
                at = base.join(format!("{name} ({n})"));
            }
            Err(e) => return Err(e),
        }
    }
    // SAFETY: neither can fail.
    let owner = unsafe { (libc::geteuid(), libc::getegid()) };
    let fs = Fs {
        remote: remote.clone(),
        nodes: Mutex::new(Nodes::new()),
        files: Mutex::default(),
        lists: Mutex::default(),
        next: AtomicU64::new(1),
        owner,
    };
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName(name.to_owned()),
        MountOption::Subtype(TYPE.into()),
        MountOption::NoDev,
        MountOption::NoSuid,
        MountOption::NoAtime,
    ];
    if read_only {
        config.mount_options.push(MountOption::RO);
    }
    config.n_threads = Some(THREADS);
    let session = fuser::spawn_mount(fs, &at, &config).map_err(|e| {
        let _ = std::fs::remove_dir(&at);
        io::Error::new(e.kind(), format!("mounting it takes FUSE (the package fuse3): {e}"))
    })?;
    Ok(Mounted {
        session: Some(session),
        at,
    })
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if let Some(s) = self.session.take()
            && let Err(e) = s.umount_and_join()
        {
            tracing::warn!(%e, at = %self.at.display(), "Unmounting");
        }
        // Only if it is empty.
        let _ = std::fs::remove_dir(&self.at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounts_of_ours() {
        let line = br"36 35 0:50 / /home/u/glidedesk/my\040docs rw,nosuid shared:1 - fuse.glidedesk my\040docs rw";
        assert_eq!(mount_of_ours(line), Some("/home/u/glidedesk/my docs".into()));
        assert_eq!(mount_of_ours(b"36 35 0:50 / /mnt rw - fuse.sshfs x rw"), None);
        assert_eq!(mount_of_ours(b""), None);
    }

    #[test]
    fn numbers_follow_names() {
        let mut n = Nodes::new();
        let a = n.tell(1, b"a");
        let b = n.tell(a, b"b");
        assert_eq!(n.tell(a, b"b"), b);
        assert_eq!(n.path(b).unwrap(), b"a/b");
        n.renamed((1, b"a"), (1, b"c"));
        assert_eq!(n.path(b).unwrap(), b"c/b");
        // Another one takes its place: the old one has no path, and its number is not reused.
        let d = n.tell(1, b"d");
        n.renamed((1, b"d"), (a, b"b"));
        assert_eq!(n.path(b), Err(Fault::NotFound));
        assert_eq!(n.path(d).unwrap(), b"c/b");
        n.forget(b, 2);
        assert_eq!(n.tell(a, b"b"), d);
        n.forget(d, 2);
        assert_ne!(n.tell(a, b"b"), d);
    }
}
