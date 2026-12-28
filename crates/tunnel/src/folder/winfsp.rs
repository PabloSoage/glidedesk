//! Mounts a shared folder on Windows as a network drive, through WinFsp
//! (<https://winfsp.dev>), which is installed apart as usbip-win2 is.

use std::io;
use std::sync::{Arc, Mutex};

use winfsp::filesystem::{
    DirBuffer, DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext,
    ModificationDescriptor, OpenFileInfo, VolumeInfo, WideNameInfo,
};
use winfsp::host::{FileSystemHost, VolumeParams};
use winfsp::{FspError, U16CStr};

use super::names;
use super::remote::{Handle, Remote};
use super::wire::{Answer, Attr, Change, Fault, Kind, Op, Welcome, When};

type Done<T> = winfsp::Result<T>;

const READ_ONLY: u32 = 0x1;
const DIRECTORY: u32 = 0x10;
const NORMAL: u32 = 0x80;
/// Of `create_options`.
const AS_DIRECTORY: u32 = 0x1;
/// Of the access asked for: write, append.
const WRITE: u32 = 0x2 | 0x4;
/// Read, execute.
const READ: u32 = 0x1 | 0x20;
/// Of `cleanup`.
const DELETE: u32 = 0x1;
/// Seconds from 1601, where Windows starts, to 1970.
const EPOCH: i64 = 11_644_473_600;

struct Status(u32);

impl From<Status> for FspError {
    fn from(s: Status) -> Self {
        Self::NTSTATUS(s.0 as i32)
    }
}

const END_OF_FILE: Status = Status(0xc000_0011);
const NOT_EMPTY: Status = Status(0xc000_0101);

impl From<Fault> for FspError {
    fn from(f: Fault) -> Self {
        Status(match f {
            Fault::Io => 0xc000_0185,
            Fault::NotFound => 0xc000_0034,
            Fault::Exists => 0xc000_0035,
            Fault::Denied => 0xc000_0022,
            Fault::NotEmpty => return NOT_EMPTY.into(),
            Fault::IsDir => 0xc000_00ba,
            Fault::NotDir => 0xc000_0103,
            Fault::Full => 0xc000_007f,
            Fault::ReadOnly => 0xc000_00a2,
            Fault::Invalid => 0xc000_000d,
            Fault::BadName => 0xc000_0033,
            Fault::TooBig => 0xc000_0904,
            Fault::Busy => 0xc000_0043,
            Fault::OtherDisk => 0xc000_00d4,
            Fault::Unsupported => 0xc000_00bb,
            Fault::TooManyOpen => 0xc000_011f,
        })
        .into()
    }
}

fn time((s, n): (i64, u32)) -> u64 {
    let t = s.saturating_add(EPOCH).max(0) as u64;
    t.saturating_mul(10_000_000)
        .saturating_add(u64::from(n) / 100)
}

/// 0 is for no change, and so are the numbers that stop Windows from updating it.
fn when(t: u64) -> Option<When> {
    if t == 0 || t > i64::MAX as u64 {
        return None;
    }
    let s = (t / 10_000_000) as i64 - EPOCH;
    Some(When::At(s, (t % 10_000_000) as u32 * 100))
}

fn attributes(a: &Attr) -> u32 {
    match a.kind {
        Kind::Dir => DIRECTORY,
        _ if a.mode & 0o222 == 0 => READ_ONLY,
        _ => NORMAL,
    }
}

fn tell(a: &Attr, info: &mut FileInfo) {
    info.file_attributes = attributes(a);
    info.reparse_tag = 0;
    info.file_size = if a.kind == Kind::Dir { 0 } else { a.size };
    info.allocation_size = info.file_size.next_multiple_of(4096);
    info.creation_time = time(a.created);
    info.last_access_time = time(a.accessed);
    info.last_write_time = time(a.modified);
    info.change_time = time(a.changed);
    info.index_number = 0;
    info.hard_links = 0;
    info.ea_size = 0;
}

/// `\a\b` as the protocol has it.
fn path(name: &U16CStr) -> Done<Vec<u8>> {
    let name = name.to_string().map_err(|_| Fault::BadName)?;
    let names: Vec<_> = name
        .split('\\')
        .filter(|n| !n.is_empty())
        .map(names::from_windows)
        .collect();
    Ok(names.join(&b'/'))
}

/// An open file or folder.
pub struct Context {
    path: Mutex<Vec<u8>>,
    dir: bool,
    /// Only when it was opened for its contents.
    file: Option<Arc<Handle>>,
    names: DirBuffer,
}

impl Context {
    fn new(path: Vec<u8>, dir: bool, file: Option<Arc<Handle>>) -> Self {
        Self {
            path: Mutex::new(path),
            dir,
            file,
            names: DirBuffer::new(),
        }
    }

    fn path(&self) -> Vec<u8> {
        self.path.lock().unwrap().clone()
    }

    fn file(&self) -> Done<&Arc<Handle>> {
        Ok(self.file.as_ref().ok_or(Fault::Denied)?)
    }
}

struct Fs {
    remote: Remote,
    label: String,
    /// Who may use it, as Windows keeps it.
    security: Vec<u8>,
    read_only: bool,
}

impl Fs {
    fn attr(&self, c: &Context) -> Done<Attr> {
        Ok(self.remote.attr(&match &c.file {
            Some(h) => Op::AttrOf { file: h.file },
            None => Op::Attr { path: c.path() },
        })?)
    }

    fn set(&self, c: &Context, change: Change, info: &mut FileInfo) -> Done<()> {
        let resized = change.size.is_some();
        let a = self.remote.attr(&Op::Set {
            path: c.path(),
            file: c.file.as_ref().map(|h| h.file),
            change,
        })?;
        if let (true, Some(h)) = (resized, &c.file) {
            h.resized();
        }
        tell(&a, info);
        Ok(())
    }

    fn put_security(&self, to: Option<&mut [std::ffi::c_void]>) -> u64 {
        if let Some(to) = to
            && to.len() >= self.security.len()
        {
            // SAFETY: as many bytes as both have.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.security.as_ptr(),
                    to.as_mut_ptr().cast::<u8>(),
                    self.security.len(),
                );
            }
        }
        self.security.len() as u64
    }

    fn volume(&self, info: &mut VolumeInfo) -> Done<()> {
        let Answer::Space(s) = self.remote.ask(&Op::Space)? else {
            return Err(Fault::Io.into());
        };
        info.total_size = s.total;
        info.free_size = s.available;
        info.set_volume_label(&self.label);
        Ok(())
    }

    /// Reads the whole list again.
    fn fill(&self, c: &Context) -> Done<()> {
        let path = c.path();
        let list = self.remote.list(&path)?;
        let buffer = c.names.acquire(true, None)?;
        let add = |name: &str, a: &Attr| -> Done<()> {
            let mut d = DirInfo::<255>::new();
            // Longer than Windows can have.
            if d.set_name(name).is_ok() {
                tell(a, d.file_info_mut());
                buffer.write(&mut d)?;
            }
            Ok(())
        };
        if !path.is_empty() {
            let a = self.remote.attr(&Op::Attr { path })?;
            add(".", &a)?;
            add("..", &a)?;
        }
        loop {
            let more = list.more()?;
            if more.is_empty() {
                return Ok(());
            }
            for (name, a) in &more {
                if let Ok(name) = names::to_windows(name) {
                    add(&name, a)?;
                }
            }
        }
    }
}

impl FileSystemContext for Fs {
    type FileContext = Context;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        security_descriptor: Option<&mut [std::ffi::c_void]>,
        _resolve: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> Done<FileSecurity> {
        let a = self.remote.attr(&Op::Attr {
            path: path(file_name)?,
        })?;
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: self.put_security(security_descriptor),
            attributes: attributes(&a),
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        _create_options: u32,
        granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> Done<Context> {
        let path = path(file_name)?;
        let a = self.remote.attr(&Op::Attr { path: path.clone() })?;
        if a.kind == Kind::Dir {
            tell(&a, file_info.as_mut());
            return Ok(Context::new(path, true, None));
        }
        let write = granted_access & WRITE != 0;
        if !write && granted_access & READ == 0 {
            tell(&a, file_info.as_mut());
            return Ok(Context::new(path, false, None));
        }
        let open = |read| {
            self.remote.open(&Op::Open {
                path: path.clone(),
                read,
                write,
            })
        };
        // What is mapped into memory is read too.
        let (h, a) = match open(true) {
            Err(Fault::Denied) if write => open(false)?,
            r => r?,
        };
        tell(&a, file_info.as_mut());
        Ok(Context::new(path, false, Some(h)))
    }

    fn close(&self, context: Context) {
        drop(context);
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: u32,
        file_attributes: u32,
        _security_descriptor: Option<&[std::ffi::c_void]>,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> Done<Context> {
        let path = path(file_name)?;
        if create_options & AS_DIRECTORY != 0 {
            let a = self.remote.attr(&Op::MakeDir {
                path: path.clone(),
                mode: 0o755,
            })?;
            tell(&a, file_info.as_mut());
            return Ok(Context::new(path, true, None));
        }
        let (h, a) = self.remote.open(&Op::Create {
            path: path.clone(),
            mode: if file_attributes & READ_ONLY != 0 {
                0o444
            } else {
                0o644
            },
            read: true,
            write: true,
            exclusive: true,
        })?;
        tell(&a, file_info.as_mut());
        Ok(Context::new(path, false, Some(h)))
    }

    fn cleanup(&self, context: &Context, _file_name: Option<&U16CStr>, flags: u32) {
        if flags & DELETE != 0 {
            let (path, dir) = (context.path(), context.dir);
            if let Err(e) = self.remote.done(&Op::Remove { path, dir }) {
                tracing::warn!(?e, "A file of a shared folder was not deleted");
            }
        }
    }

    fn flush(&self, context: Option<&Context>, file_info: &mut FileInfo) -> Done<()> {
        let Some(c) = context else { return Ok(()) };
        if let Some(h) = &c.file {
            h.sync(false)?;
        }
        tell(&self.attr(c)?, file_info);
        Ok(())
    }

    fn get_file_info(&self, context: &Context, file_info: &mut FileInfo) -> Done<()> {
        tell(&self.attr(context)?, file_info);
        Ok(())
    }

    fn get_security(
        &self,
        _context: &Context,
        security_descriptor: Option<&mut [std::ffi::c_void]>,
    ) -> Done<u64> {
        Ok(self.put_security(security_descriptor))
    }

    fn set_security(
        &self,
        _context: &Context,
        _security_information: u32,
        _modification_descriptor: ModificationDescriptor,
    ) -> Done<()> {
        Err(Fault::Unsupported.into())
    }

    fn overwrite(
        &self,
        context: &Context,
        _file_attributes: u32,
        _replace_file_attributes: bool,
        _allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> Done<()> {
        let change = Change {
            size: Some(0),
            ..Change::default()
        };
        self.set(context, change, file_info)
    }

    fn read_directory(
        &self,
        context: &Context,
        _pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> Done<u32> {
        if marker.is_none() {
            self.fill(context)?;
        }
        Ok(context.names.read(marker, buffer))
    }

    fn rename(
        &self,
        context: &Context,
        file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> Done<()> {
        let to = path(new_file_name)?;
        self.remote.done(&Op::Rename {
            from: path(file_name)?,
            to: to.clone(),
            replace: replace_if_exists,
        })?;
        *context.path.lock().unwrap() = to;
        Ok(())
    }

    fn set_basic_info(
        &self,
        context: &Context,
        file_attributes: u32,
        _creation_time: u64,
        last_access_time: u64,
        last_write_time: u64,
        _last_change_time: u64,
        file_info: &mut FileInfo,
    ) -> Done<()> {
        // All ones, and also none, mean no change.
        let same = matches!(file_attributes, 0 | u32::MAX) || context.dir;
        let mut change = Change {
            accessed: when(last_access_time),
            modified: when(last_write_time),
            ..Change::default()
        };
        if !same {
            let writable = file_attributes & READ_ONLY == 0;
            // Asked for with every copy: only what is different is changed.
            if (self.attr(context)?.mode & 0o222 != 0) != writable {
                change.writable = Some(writable);
            }
        }
        if change == Change::default() {
            tell(&self.attr(context)?, file_info);
            return Ok(());
        }
        self.set(context, change, file_info)
    }

    fn set_delete(&self, context: &Context, _file_name: &U16CStr, delete_file: bool) -> Done<()> {
        // It is done when the file is closed, which cannot fail: what can be known, now.
        if delete_file && self.read_only {
            return Err(Fault::ReadOnly.into());
        }
        if !delete_file || !context.dir {
            return Ok(());
        }
        let path = context.path();
        if path.is_empty() {
            return Err(Fault::Denied.into());
        }
        if !self.remote.list(&path)?.more()?.is_empty() {
            return Err(NOT_EMPTY.into());
        }
        Ok(())
    }

    fn set_file_size(
        &self,
        context: &Context,
        new_size: u64,
        set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> Done<()> {
        // Room to grow is not reserved; less of it than what there is cuts the file.
        if set_allocation_size {
            let a = self.attr(context)?;
            if new_size >= a.size {
                tell(&a, file_info);
                return Ok(());
            }
        }
        let change = Change {
            size: Some(new_size),
            ..Change::default()
        };
        self.set(context, change, file_info)
    }

    fn read(&self, context: &Context, buffer: &mut [u8], offset: u64) -> Done<u32> {
        let h = context.file()?;
        let mut n = 0;
        while n < buffer.len() {
            let left = (buffer.len() - n).min(super::wire::MOST);
            let d = h.read(offset + n as u64, left)?;
            buffer[n..n + d.len()].copy_from_slice(&d);
            n += d.len();
            if d.len() < left {
                break;
            }
        }
        if n == 0 && !buffer.is_empty() {
            return Err(END_OF_FILE.into());
        }
        Ok(n as u32)
    }

    fn write(
        &self,
        context: &Context,
        mut buffer: &[u8],
        mut offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> Done<u32> {
        let h = context.file()?;
        if write_to_eof || constrained_io {
            let size = self.attr(context)?.size;
            if write_to_eof {
                offset = size;
            }
            if constrained_io {
                let left = size.saturating_sub(offset).min(buffer.len() as u64);
                buffer = &buffer[..left as usize];
            }
        }
        for (i, part) in buffer.chunks(super::wire::MOST).enumerate() {
            h.write_behind(offset + (i * super::wire::MOST) as u64, part)?;
        }
        // One question more, and its answer comes after theirs: unlike on Linux, here
        // closing a file cannot fail, so the program is told now.
        let a = self.attr(context);
        h.flush()?;
        tell(&a?, file_info);
        Ok(buffer.len() as u32)
    }

    fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> Done<()> {
        self.volume(out_volume_info)
    }

    fn set_volume_label(&self, _volume_label: &U16CStr, info: &mut VolumeInfo) -> Done<()> {
        self.volume(info)
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// WinFsp's library, from where its installer says it is and from nowhere else.
fn load() -> io::Result<()> {
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;
    use windows_sys::Win32::System::Registry::{
        HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6432KEY, RegGetValueW,
    };
    let mut dir = [0u16; 512];
    let mut bytes = size_of_val(&dir) as u32;
    // SAFETY: strings that end in zero, and a buffer with its size.
    let found = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            wide(r"SOFTWARE\WinFsp").as_ptr(),
            wide("InstallDir").as_ptr(),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6432KEY,
            std::ptr::null_mut(),
            dir.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    let missing = || {
        io::Error::other(
            "mounting it on Windows takes WinFsp (https://winfsp.dev, or winget install WinFsp.WinFsp)",
        )
    };
    if found != 0 {
        return Err(missing());
    }
    let end = dir.iter().position(|c| *c == 0).unwrap_or(0);
    let dir = String::from_utf16_lossy(&dir[..end]);
    let arch = if cfg!(target_arch = "aarch64") {
        "a64"
    } else {
        "x64"
    };
    let dll = format!(r"{}\bin\winfsp-{arch}.dll", dir.trim_end_matches('\\'));
    // SAFETY: the whole path of a library that only an administrator can have put there.
    if unsafe { LoadLibraryW(wide(&dll).as_ptr()) }.is_null() {
        return Err(missing());
    }
    Ok(())
}

/// The user this program runs as, as SDDL names it.
pub fn myself() -> io::Result<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token = std::ptr::null_mut();
    // A TOKEN_USER and the longest SID after it.
    let mut buf = [0u64; 32];
    let (mut len, mut text) = (0, std::ptr::null_mut());
    // SAFETY: out parameters; the buffer is aligned and its size given, and the string is
    // freed after it is copied.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let size = size_of_val(&buf) as u32;
        let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), size, &mut len);
        let e = io::Error::last_os_error();
        CloseHandle(token);
        if ok == 0 {
            return Err(e);
        }
        let user = &*buf.as_ptr().cast::<TOKEN_USER>();
        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let len = (0..).take_while(|i| *text.add(*i) != 0).count();
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Ok(s)
    }
}

/// For that user and the system, and nobody else.
fn security(user: &str) -> io::Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    let sddl = format!("O:{user}G:{user}D:P(A;;FA;;;{user})(A;;FA;;;SY)");
    let sddl: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
    let (mut sd, mut len) = (std::ptr::null_mut(), 0);
    // SAFETY: a string that ends in zero; what is allocated is copied, by its length, and
    // freed.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            &mut len,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let v = std::slice::from_raw_parts(sd.cast::<u8>(), len as usize).to_vec();
        LocalFree(sd);
        Ok(v)
    }
}

/// A mounted folder; it is unmounted when dropped.
pub struct Mounted {
    host: FileSystemHost<Fs>,
    /// `Z:`.
    pub at: std::path::PathBuf,
}

/// Whether the user keeps a network drive on that letter: a service does not see it among the
/// drives, and it would hide the service's.
fn network_drive(user: &str, letter: u8) -> bool {
    use windows_sys::Win32::System::Registry::{HKEY_USERS, KEY_READ, RegCloseKey, RegOpenKeyExW};
    let path = wide(&format!(r"{user}\Network\{}", char::from(letter)));
    let mut key = std::ptr::null_mut();
    // SAFETY: a string that ends in zero and an out parameter, closed when it is filled.
    unsafe {
        let found = RegOpenKeyExW(HKEY_USERS, path.as_ptr(), 0, KEY_READ, &mut key) == 0;
        if found {
            RegCloseKey(key);
        }
        found
    }
}

/// How many volumes there are on `at` (`Z:`), one on top of the other.
fn owners(at: &str) -> usize {
    let mut buf = [0u16; 2048];
    // SAFETY: a string that ends in zero; the buffer's size is given.
    let n = unsafe {
        windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW(
            wide(at).as_ptr(),
            buf.as_mut_ptr(),
            buf.len() as u32,
        )
    };
    let names = buf[..n as usize].split(|&c| c == 0);
    names.filter(|n| !n.is_empty()).count()
}

/// Mounts it on the last free drive letter, for `user` ([`myself`]).
pub fn mount(remote: &Remote, name: &str, w: &Welcome, user: &str) -> io::Result<Mounted> {
    load()?;
    fn err(e: impl Into<FspError>) -> io::Error {
        let e: FspError = e.into();
        io::Error::other(format!("WinFsp: {e} {:#x}", e.to_ntstatus()))
    }
    let fs = Fs {
        remote: remote.clone(),
        label: name.to_owned(),
        security: security(user)?,
        read_only: w.read_only,
    };
    let mut p = VolumeParams::new();
    p.filesystem_name("glidedesk")
        // With a name of the network it is a network drive.
        .prefix(format!(r"\glidedesk\{name}"))
        .sector_size(4096)
        .sectors_per_allocation_unit(1)
        .max_component_length(255)
        .file_info_timeout(1000)
        .case_preserved_names(true)
        .case_sensitive_search(w.case_sensitive)
        .unicode_on_disk(true)
        .persistent_acls(false)
        .post_cleanup_when_modified_only(true)
        .read_only_volume(w.read_only);
    let mut host: FileSystemHost<Fs> = FileSystemHost::new(p, fs).map_err(err)?;
    host.start().map_err(err)?;
    // One at a time: Windows gives a letter to whoever asks, on top of who had it.
    static LETTERS: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = LETTERS.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: no parameters.
    let used = unsafe { windows_sys::Win32::Storage::FileSystem::GetLogicalDrives() };
    let mut last = io::Error::other("no drive letter is free");
    for letter in (b'D'..=b'Z').rev() {
        if used & (1 << (letter - b'A')) != 0 || network_drive(user, letter) {
            continue;
        }
        let at = format!("{}:", char::from(letter));
        match host.mount(&at) {
            // Another program took it at the same time.
            Ok(()) if owners(&at) > 1 => host.unmount(),
            Ok(()) => {
                return Ok(Mounted {
                    host,
                    at: at.into(),
                });
            }
            Err(e) => last = err(e),
        }
    }
    host.stop();
    Err(last)
}

impl Drop for Mounted {
    fn drop(&mut self) {
        self.host.unmount();
        self.host.stop();
    }
}
