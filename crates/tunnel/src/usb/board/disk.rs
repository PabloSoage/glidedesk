//! A disk inside this computer, or the image of one, as a USB drive (mass storage, bulk
//! only). The server's system reads and writes its blocks and does the rest: partitions,
//! file systems, errors.
//!
//! Two systems with the same file system mounted would destroy it, so a disk has to be free:
//! on Linux, nothing of it mounted or in use (the kernel sees to that, `O_EXCL`); on
//! Windows, offline in Disk Management. A folder of a disk in use is shared as a folder.

use std::fs::File;
use std::io;

use super::*;

const ID: (u16, u16) = (0x1d6b, 0x0105);
const CLASS: (u8, u8, u8) = (0, 0, 0);

const IN: u8 = 1;
/// Of a command, by its own rules or by those of USB/IP.
const MOST: usize = 16 << 20;

const GOOD: u8 = 0;
const FAILED: u8 = 1;

/// Why a command failed: sense key, code and qualifier.
type Sense = (u8, u8, u8);
const NONE: Sense = (0, 0, 0);
const UNKNOWN: Sense = (5, 0x20, 0);
const BAD_FIELD: Sense = (5, 0x24, 0);
const OUT_OF_RANGE: Sense = (5, 0x21, 0);
const PROTECTED: Sense = (7, 0x27, 0);
const UNREADABLE: Sense = (3, 0x11, 0);
const UNWRITABLE: Sense = (3, 0x0c, 0);

struct Write {
    at: u64,
    data: Vec<u8>,
    /// How much of it is still to come, of what the command said.
    left: usize,
    /// `Err`: it has failed already, and the data is only taken.
    fate: Result<(), Sense>,
    /// Has to be on the disk before answering.
    through: bool,
}

pub struct Disk {
    file: File,
    name: String,
    serial: String,
    block: u32,
    blocks: u64,
    read_only: bool,
    sense: Sense,
    tag: [u8; 4],
    write: Option<Write>,
}

#[cfg(unix)]
mod system {
    use super::*;
    use std::os::unix::fs::{FileExt, FileTypeExt, OpenOptionsExt};

    const BLKSSZGET: u32 = 0x1268;
    const BLKGETSIZE64: u32 = 0x8008_1272;

    pub fn read(f: &File, b: &mut [u8], at: u64) -> io::Result<()> {
        f.read_exact_at(b, at)
    }

    pub fn write(f: &File, b: &[u8], at: u64) -> io::Result<()> {
        f.write_all_at(b, at)
    }

    /// The file, the size of its blocks and how many bytes it has.
    pub fn open(path: &str, read_only: bool) -> io::Result<(File, u32, u64)> {
        let device = std::fs::metadata(path)?.file_type().is_block_device();
        let f = File::options()
            .read(true)
            .write(!read_only)
            .custom_flags(if device { libc::O_EXCL } else { 0 })
            .open(path)
            .map_err(|e| match e.raw_os_error() {
                Some(libc::EBUSY) => io::Error::new(
                    e.kind(),
                    format!("{path} is in use: unmount it first, or share a folder instead"),
                ),
                Some(libc::EACCES) => {
                    io::Error::new(e.kind(), format!("no permission for {path}: it takes root"))
                }
                _ => e,
            })?;
        if !device {
            let n = f.metadata()?.len();
            return Ok((f, 512, n));
        }
        let (mut block, mut bytes) = (0i32, 0u64);
        ioctl(&f, BLKSSZGET, &mut block)?;
        ioctl(&f, BLKGETSIZE64, &mut bytes)?;
        Ok((f, block as u32, bytes))
    }

    pub fn list() -> Vec<Local> {
        names("/sys/block", "")
            .into_iter()
            .filter(|n| !["loop", "ram", "zram", "dm-", "md", "sr", "fd"].iter().any(|p| n.starts_with(p)))
            .filter_map(|n| {
                let dir = format!("/sys/block/{n}");
                // Those on USB are shared as such.
                if std::fs::canonicalize(&dir).ok()?.to_string_lossy().contains("/usb") {
                    return None;
                }
                let sectors: u64 = text(format!("{dir}/size"))?.parse().ok()?;
                if sectors == 0 {
                    return None;
                }
                let model = text(format!("{dir}/device/model")).unwrap_or_else(|| n.clone());
                Some(entry(format!("/dev/{n}"), &model, sectors * 512))
            })
            .collect()
    }
}

#[cfg(windows)]
mod system {
    use super::*;
    use std::os::windows::fs::FileExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        DISK_GEOMETRY_EX, GET_DISK_ATTRIBUTES, IOCTL_DISK_GET_DISK_ATTRIBUTES,
        IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
    };

    const OFFLINE: u64 = 1;
    const READ_ONLY: u64 = 2;

    pub fn read(f: &File, mut b: &mut [u8], mut at: u64) -> io::Result<()> {
        while !b.is_empty() {
            let n = f.seek_read(b, at)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            b = &mut b[n..];
            at += n as u64;
        }
        Ok(())
    }

    pub fn write(f: &File, mut b: &[u8], mut at: u64) -> io::Result<()> {
        while !b.is_empty() {
            let n = f.seek_write(b, at)?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            b = &b[n..];
            at += n as u64;
        }
        Ok(())
    }

    /// Asks the driver for a structure of plain numbers.
    fn ask<T>(f: &File, code: u32) -> io::Result<T> {
        // Geometry comes with more after it.
        #[repr(C)]
        struct Room<T>(T, [u64; 32]);
        let mut n = 0;
        // SAFETY: the only types asked for are structures of numbers, valid as zeros, and the
        // length is that of the room given.
        unsafe {
            let mut room: Room<T> = std::mem::zeroed();
            let ok = DeviceIoControl(
                f.as_raw_handle(),
                code,
                std::ptr::null(),
                0,
                (&raw mut room).cast(),
                size_of::<Room<T>>() as u32,
                &mut n,
                std::ptr::null_mut(),
            );
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(room.0)
        }
    }

    fn device(path: &str) -> Option<String> {
        let n = path.trim_start_matches(r"\\.\").to_ascii_lowercase();
        let n = n.strip_prefix("physicaldrive").unwrap_or(&n);
        let n: u32 = n.parse().ok()?;
        Some(format!(r"\\.\PhysicalDrive{n}"))
    }

    pub fn open(path: &str, read_only: bool) -> io::Result<(File, u32, u64)> {
        let Some(path) = device(path) else {
            let f = File::options().read(true).write(!read_only).open(path)?;
            let n = f.metadata()?.len();
            return Ok((f, 512, n));
        };
        let f = File::options()
            .read(true)
            .write(!read_only)
            .open(&path)
            .map_err(|e| match e.kind() {
                io::ErrorKind::PermissionDenied => {
                    io::Error::new(e.kind(), format!("{path} takes running as administrator"))
                }
                _ => e,
            })?;
        let a: GET_DISK_ATTRIBUTES = ask(&f, IOCTL_DISK_GET_DISK_ATTRIBUTES)?;
        if a.Attributes & OFFLINE == 0 {
            return Err(io::Error::other(format!(
                "{path} is in use: take it offline in Disk Management, or share a folder instead"
            )));
        }
        if a.Attributes & READ_ONLY != 0 && !read_only {
            return Err(io::Error::other(format!(
                "{path} is read-only: share it as disk-ro, or allow writing with diskpart"
            )));
        }
        let g: DISK_GEOMETRY_EX = ask(&f, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX)?;
        Ok((f, g.Geometry.BytesPerSector, g.DiskSize as u64))
    }

    pub fn list() -> Vec<Local> {
        use std::os::windows::fs::OpenOptionsExt;
        (0..32)
            .filter_map(|n| {
                // No access asked for: enough for the size, and anybody may.
                let f = File::options().access_mode(0).open(format!(r"\\.\PhysicalDrive{n}")).ok()?;
                let g: DISK_GEOMETRY_EX = ask(&f, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX).ok()?;
                Some(entry(n.to_string(), &format!("Disk {n}"), g.DiskSize as u64))
            })
            .collect()
    }
}

fn entry(path: String, model: &str, bytes: u64) -> Local {
    let name = format!("{model} ({:.0} GB)", bytes as f64 / 1e9);
    local(format!("disk:{path}"), name, ID, CLASS, Some("internal disk"))
}

pub fn list() -> Vec<Local> {
    system::list()
}

impl Disk {
    pub fn take(path: &str, read_only: bool) -> io::Result<Self> {
        let (file, block, bytes) = system::open(path, read_only)?;
        if !(512..=4096).contains(&block) || !block.is_power_of_two() || bytes < u64::from(block) {
            return Err(io::Error::other(format!("{path}: not a disk that can be shared")));
        }
        // The same one each time, for the systems that remember drives.
        let hash = path.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
        let short = path.rsplit(['/', '\\']).next().unwrap_or(path);
        Ok(Self {
            file,
            name: format!("Disk {short}"),
            serial: format!("{hash:016X}"),
            block,
            blocks: bytes / u64::from(block),
            read_only,
            sense: NONE,
            tag: [0; 4],
            write: None,
        })
    }

    /// Where the blocks of a command are, in bytes.
    fn range(&self, at: u64, count: u32) -> Result<(u64, usize), Sense> {
        let end = at.checked_add(count.into()).ok_or(OUT_OF_RANGE)?;
        if end > self.blocks {
            return Err(OUT_OF_RANGE);
        }
        let n = count as usize * self.block as usize;
        if n > MOST {
            return Err(BAD_FIELD);
        }
        Ok((at * u64::from(self.block), n))
    }

    fn inquiry(&self, c: &[u8; 16]) -> Result<Vec<u8>, Sense> {
        if c[1] & 1 == 0 {
            let mut d = vec![0, 0x80, 6, 2, 31, 0, 0, 2];
            d.extend(b"glidedsk");
            let name = self.name.chars().filter(char::is_ascii).chain(std::iter::repeat(' '));
            d.extend(name.take(16).map(|c| c as u8));
            d.extend(b"1.00");
            return Ok(d);
        }
        let page: Vec<u8> = match c[2] {
            0x00 => vec![0x00, 0x80, 0x83, 0xb0],
            0x80 => self.serial.clone().into_bytes(),
            0x83 => {
                let mut p = vec![2, 1, 0, 24];
                p.extend(b"glidedsk");
                p.extend(self.serial.bytes());
                p
            }
            // The most to ask for at once.
            0xb0 => {
                let mut p = vec![0; 60];
                p[4..8].copy_from_slice(&(1024 * 1024 / self.block).to_be_bytes());
                p
            }
            _ => return Err(BAD_FIELD),
        };
        let mut d = vec![0, c[2], 0, page.len() as u8];
        d.extend(page);
        Ok(d)
    }

    fn mode(&self, long: bool, page: u8) -> Vec<u8> {
        let mut pages = Vec::new();
        if matches!(page & 0x3f, 0x08 | 0x3f) {
            // Writes are cached: the server's system asks for them to be saved.
            pages.extend([0x08, 18, 4]);
            pages.extend([0; 17]);
        }
        let flags = if self.read_only { 0x90 } else { 0x10 };
        let mut d = if long {
            let [high, low] = (6 + pages.len() as u16).to_be_bytes();
            vec![high, low, 0, flags, 0, 0, 0, 0]
        } else {
            vec![3 + pages.len() as u8, 0, flags, 0]
        };
        d.extend(pages);
        d
    }

    /// What a command answers, or why it fails. Writing starts here and ends with its data.
    fn command(&mut self, c: &[u8; 16], length: usize) -> Result<Vec<u8>, Sense> {
        let be32 = |i: usize| u32::from_be_bytes(c[i..i + 4].try_into().expect("four bytes"));
        let be64 = |i: usize| u64::from_be_bytes(c[i..i + 8].try_into().expect("eight bytes"));
        let short = u32::from(u16::from_be_bytes([c[7], c[8]]));
        Ok(match c[0] {
            // Ready, start or stop, keep the medium in, verify.
            0x00 | 0x1b | 0x1e | 0x2f => Vec::new(),
            0x03 => {
                let (key, code, qualifier) = std::mem::replace(&mut self.sense, NONE);
                let mut d = vec![0x70, 0, key, 0, 0, 0, 0, 10, 0, 0, 0, 0, code, qualifier];
                d.resize(18, 0);
                d
            }
            0x12 => self.inquiry(c)?,
            0x1a => self.mode(false, c[2]),
            0x5a => self.mode(true, c[2]),
            0x23 => {
                let mut d = vec![0, 0, 0, 8];
                d.extend(u32::try_from(self.blocks).unwrap_or(u32::MAX).to_be_bytes());
                d.extend((self.block | 2 << 24).to_be_bytes());
                d
            }
            0x25 => {
                let last = u32::try_from(self.blocks - 1).unwrap_or(u32::MAX);
                [last.to_be_bytes(), self.block.to_be_bytes()].concat()
            }
            0x9e if c[1] & 0x1f == 0x10 => {
                let mut d = (self.blocks - 1).to_be_bytes().to_vec();
                d.extend(self.block.to_be_bytes());
                d.resize(32, 0);
                d
            }
            // Save what was written.
            0x35 | 0x91 => {
                if !self.read_only {
                    self.file.sync_data().map_err(|_| UNWRITABLE)?;
                }
                Vec::new()
            }
            op @ (0x28 | 0xa8 | 0x88 | 0x2a | 0xaa | 0x8a) => {
                let (at, count) = match op >> 5 {
                    1 => (be32(2).into(), short),
                    5 => (be32(2).into(), be32(6)),
                    _ => (be64(2), be32(10)),
                };
                let range = self.range(at, count);
                if op & 2 == 0 {
                    let (at, n) = range?;
                    let mut d = vec![0; n];
                    system::read(&self.file, &mut d, at).map_err(|e| {
                        tracing::warn!(%e, disk = self.name, at, "Reading failed");
                        UNREADABLE
                    })?;
                    d
                } else {
                    let fate = match range {
                        _ if self.read_only => Err(PROTECTED),
                        Err(s) => Err(s),
                        Ok((_, n)) if n != length => Err(BAD_FIELD),
                        Ok(_) => Ok(()),
                    };
                    self.write = Some(Write {
                        at: range.map_or(0, |r| r.0),
                        data: Vec::new(),
                        left: length,
                        fate,
                        through: c[1] & 8 != 0,
                    });
                    Vec::new()
                }
            }
            _ => return Err(UNKNOWN),
        })
    }

    fn status(&mut self, result: Result<(), Sense>, residue: usize, pipes: &mut Pipes) {
        let mut s = b"USBS".to_vec();
        s.extend(self.tag);
        s.extend((residue as u32).to_le_bytes());
        s.push(match result {
            Ok(()) => GOOD,
            Err(sense) => {
                self.sense = sense;
                FAILED
            }
        });
        pipes.send(IN, s);
    }

    /// The end of a write, if all of its data has come.
    fn written(&mut self, pipes: &mut Pipes) {
        let Some(w) = self.write.take_if(|w| w.left == 0) else {
            return;
        };
        let r = w.fate.and_then(|()| {
            system::write(&self.file, &w.data, w.at)
                .and_then(|()| if w.through { self.file.sync_data() } else { Ok(()) })
                .map_err(|e| {
                    tracing::warn!(%e, disk = self.name, at = w.at, "Writing failed");
                    UNWRITABLE
                })
        });
        self.status(r, 0, pipes);
    }
}

impl Drop for Disk {
    fn drop(&mut self) {
        if !self.read_only {
            let _ = self.file.sync_all();
        }
    }
}

impl Board for Disk {
    fn description(&self) -> Description {
        let mut body = vec![9, 4, 0, 0, 2, 8, 6, 0x50, 0];
        for address in [0x81, 0x02] {
            body.extend(endpoint(address, BULK, 1024, 0));
            body.extend([6, 48, 15, 0, 0, 0]); // bursts of 16
        }
        Description {
            // Linux asks for 1 MB at a time instead of the 120 kB of slower drives.
            speed: SPEED_SUPER,
            vendor: ID.0,
            product: ID.1,
            version: 0x0100,
            class: CLASS,
            interfaces: 1,
            body,
            name: self.name.clone(),
        }
    }

    fn control(&mut self, setup: [u8; 8], _: &[u8], pipes: &mut Pipes) -> Option<Vec<u8>> {
        match (setup[0], setup[1]) {
            (0xa1, 0xfe) => Some(vec![0]), // the last unit
            // Start over.
            (0x21, 0xff) => {
                self.write = None;
                pipes.clear(IN);
                Some(Vec::new())
            }
            _ => None,
        }
    }

    fn write(&mut self, _: u8, data: &[u8], pipes: &mut Pipes) -> io::Result<bool> {
        if let Some(w) = &mut self.write {
            let n = data.len().min(w.left);
            w.left -= n;
            if w.fate.is_ok() {
                w.data.extend(&data[..n]);
            }
            self.written(pipes);
            return Ok(true);
        }
        // A server that asks and does not read what it is given.
        if pipes.queued(IN) > FULL {
            return Ok(false);
        }
        // Anything but a command is ignored, and the server starts over.
        let Ok(b) = <&[u8; 31]>::try_from(data) else {
            return Ok(true);
        };
        if !b.starts_with(b"USBC") {
            return Ok(true);
        }
        self.tag.copy_from_slice(&b[4..8]);
        let length = u32::from_le_bytes(b[8..12].try_into().expect("four bytes")) as usize;
        let input = b[12] & 0x80 != 0;
        let command: &[u8; 16] = b[15..].try_into().expect("sixteen bytes");
        let r = self.command(command, length);
        if self.write.is_some() {
            self.written(pipes); // of nothing
            return Ok(true);
        }
        let (mut answer, r) = match r {
            Ok(a) => (a, Ok(())),
            Err(s) => (Vec::new(), Err(s)),
        };
        answer.truncate(length);
        let residue = length - answer.len();
        if input && length > 0 {
            pipes.send(IN, answer);
        } else if length > 0 {
            // A command that takes data and is not known: the data still comes.
            self.write = Some(Write {
                at: 0,
                data: Vec::new(),
                left: length,
                fate: Err(r.err().unwrap_or(UNKNOWN)),
                through: false,
            });
            return Ok(true);
        }
        self.status(r, residue, pipes);
        Ok(true)
    }

    async fn event(&mut self, _: &mut Pipes) -> io::Result<()> {
        std::future::pending().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs a command and gives its data and its status.
    fn run(d: &mut Disk, input: bool, length: u32, command: &[u8], data: &[u8]) -> (Vec<u8>, u8) {
        let mut p = Pipes::default();
        let mut b = b"USBC\x01\x02\x03\x04".to_vec();
        b.extend(length.to_le_bytes());
        b.extend([if input { 0x80 } else { 0 }, 0, command.len() as u8]);
        b.extend(command);
        b.resize(31, 0);
        assert!(d.write(2, &b, &mut p).unwrap());
        for c in data.chunks(1000) {
            assert!(d.write(2, c, &mut p).unwrap());
        }
        let mut out: Vec<_> = p.ready.remove(&IN).unwrap().into();
        let mut out: Vec<_> = out.drain(..).map(|m| m.0).collect();
        let status = out.pop().unwrap();
        assert_eq!((&status[..8], status.len()), (&b"USBS\x01\x02\x03\x04"[..], 13));
        (out.concat(), status[12])
    }

    fn sense(d: &mut Disk) -> Sense {
        let s = run(d, true, 18, &[3, 0, 0, 0, 18, 0], &[]).0;
        (s[2], s[12], s[13])
    }

    /// With a disk that can be lost, made for it (`.github/workflows/ci.yml`): `ONLINE` or
    /// `OFFLINE`, and its number.
    #[cfg(windows)]
    #[test]
    #[ignore = "needs a disk to write on"]
    fn windows_disk() {
        let test = std::env::var("GLIDEDESK_TEST_DISK").unwrap();
        let (state, n) = test.split_once(' ').unwrap();
        assert!(list().iter().any(|l| l.bus_id == format!("disk:{n}")));
        let d = Disk::take(n, false);
        if state == "ONLINE" {
            assert!(d.err().unwrap().to_string().contains("take it offline"));
            return;
        }
        let d = &mut d.unwrap();
        assert!(d.blocks > 1000 && d.block == 512, "{} of {}", d.blocks, d.block);
        let data: Vec<u8> = (0..1024u32).map(|i| (i * 7) as u8).collect();
        let c = |code| [code, 0, 0, 0, 3, 0, 0, 0, 2, 0];
        assert_eq!(run(d, false, 1024, &c(0x2a), &data).1, GOOD);
        assert_eq!(run(d, false, 0, &[0x35], &[]).1, GOOD);
        assert_eq!(run(d, true, 1024, &c(0x28), &[]), (data, GOOD));
    }

    #[test]
    fn blocks() {
        let path = std::env::temp_dir().join(format!("glidedesk-disk-{}", std::process::id()));
        std::fs::write(&path, vec![7u8; 512 * 100 + 5]).unwrap();
        let name = path.to_str().unwrap();
        {
            let d = &mut Disk::take(name, false).unwrap();
            // The bytes that do not fill a block are left out.
            assert_eq!(run(d, true, 8, &[0x25], &[]).0, [0, 0, 0, 99, 0, 0, 2, 0]);
            assert_eq!(run(d, true, 36, &[0x12, 0, 0, 0, 36, 0], &[]).0.len(), 36);
            let data: Vec<u8> = (0..1024u32).map(|i| i as u8).collect();
            let write = |at, n| [0x2a, 0, 0, 0, 0, at, 0, 0, n, 0];
            let read = |at, n| [0x28, 0, 0, 0, 0, at, 0, 0, n, 0];
            assert_eq!(run(d, false, 1024, &write(98, 2), &data), (vec![], GOOD));
            assert_eq!(run(d, true, 1024, &read(98, 2), &[]), (data.clone(), GOOD));
            assert_eq!(run(d, true, 512, &read(97, 1), &[]), (vec![7; 512], GOOD));
            // Past the end, both ways.
            assert_eq!(run(d, true, 1024, &read(99, 2), &[]), (vec![], FAILED));
            assert_eq!(sense(d), OUT_OF_RANGE);
            assert_eq!(run(d, false, 1024, &write(99, 2), &data).1, FAILED);
            assert_eq!(sense(d), OUT_OF_RANGE);
            // A length that is not that of the blocks, and a command that does not exist.
            assert_eq!(run(d, false, 512, &write(0, 2), &data[..512]).1, FAILED);
            assert_eq!(run(d, false, 512, &[0xee], &data[..512]).1, FAILED);
            assert_eq!(sense(d), UNKNOWN);
            assert_eq!(run(d, false, 0, &[0x35], &[]).1, GOOD);
            let far = [0x88, 0, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0, 1, 0, 0];
            assert_eq!(run(d, true, 512, &far, &[]).1, FAILED);
        }
        let d = &mut Disk::take(name, true).unwrap();
        assert_eq!(run(d, false, 512, &[0x2a, 0, 0, 0, 0, 0, 0, 0, 1, 0], &[0; 512]).1, FAILED);
        assert_eq!(sense(d), PROTECTED);
        assert_eq!(run(d, true, 192, &[0x1a, 0, 0x3f, 0, 192, 0], &[]).0[2] & 0x80, 0x80);
        let after = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(after[..98 * 512].iter().chain(&after[100 * 512..]).all(|b| *b == 7));
    }
}
