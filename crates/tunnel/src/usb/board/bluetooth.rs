//! The Bluetooth of the board, as a USB adapter (Bluetooth Core, volume 4, part B).
//!
//! The kernel lends the controller whole to a program (`HCI_CHANNEL_USER`): this system
//! stops seeing it, and gets it back when the socket closes. Voice (SCO: the microphone of
//! headsets) is not carried, and many boards do not wire it to this interface either.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;

use super::*;

const COMMAND: u8 = 1;
const ACL: u8 = 2;
const EVENT: u8 = 4;

const EVENTS: u8 = 1;
const DATA: u8 = 2;

const ID: (u16, u16) = (0x1d6b, 0x0246);
const CLASS: (u8, u8, u8) = (0xe0, 1, 1);

const HCIDEVUP: u32 = 0x4004_48c9;
const HCIDEVDOWN: u32 = 0x4004_48ca;
const HCIGETDEVINFO: u32 = 0x8004_48d3;

const SYSFS: &str = "/sys/class/bluetooth";

#[repr(C)]
struct Address {
    family: u16,
    device: u16,
    channel: u16,
}

/// `struct hci_dev_info`.
#[repr(C)]
struct Info {
    id: u16,
    name: [u8; 8],
    address: [u8; 6],
    flags: u32,
    /// Its length is not the same in all kernels: more than any needs.
    rest: [u8; 128],
}

fn socket(flags: i32) -> io::Result<OwnedFd> {
    // SAFETY: plain arguments; 1 is BTPROTO_HCI.
    let fd = unsafe { libc::socket(libc::AF_BLUETOOTH, libc::SOCK_RAW | libc::SOCK_CLOEXEC | flags, 1) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: just opened, and nobody else has it.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// What it takes to leave the adapter as it was. After the socket that has it is closed.
struct Before {
    index: u16,
    up: bool,
    /// The switch in sysfs that had turned it off.
    blocked: Option<PathBuf>,
}

impl Drop for Before {
    fn drop(&mut self) {
        if self.up
            && let Ok(s) = socket(0)
        {
            let _ = ioctl_value(&s, HCIDEVUP, self.index.into());
        }
        if let Some(b) = &self.blocked {
            let _ = std::fs::write(b, "1");
        }
    }
}

pub struct Bluetooth {
    fd: Watched,
    _before: Before,
    name: String,
    /// The data of a packet that comes in several transfers.
    partial: Vec<u8>,
}

fn index(which: &str) -> io::Result<u16> {
    let name = if which.is_empty() { "hci0" } else { which };
    name.strip_prefix("hci")
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| io::Error::other(format!("{name}: not a Bluetooth adapter (hci0)")))
}

fn title(name: &str) -> String {
    format!("Bluetooth of this computer ({name})")
}

pub fn list() -> Vec<Local> {
    names(SYSFS, "hci")
        .into_iter()
        // `hci0:11` are connections.
        .filter(|n| index(n).is_ok())
        // Those that are USB devices are shared as such.
        .filter(|n| {
            std::fs::canonicalize(format!("{SYSFS}/{n}/device/subsystem"))
                .map_or(true, |p| !p.ends_with("usb"))
        })
        .map(|n| local(format!("bluetooth:{n}"), title(&n), ID, CLASS, None))
        .collect()
}

impl Bluetooth {
    pub fn take(which: &str) -> io::Result<Self> {
        let index = index(which)?;
        let name = format!("hci{index}");
        let folder = PathBuf::from(SYSFS).join(&name);
        if !folder.exists() {
            return Err(io::Error::other(format!("no Bluetooth adapter {name}")));
        }
        let explain = |e: io::Error| match e.raw_os_error() {
            Some(libc::EPERM | libc::EACCES) => io::Error::new(
                e.kind(),
                "taking the Bluetooth needs root, or: setcap cap_net_admin+ep on glidedesk",
            ),
            Some(libc::EBUSY) => io::Error::new(e.kind(), format!("{name} is in use")),
            Some(libc::ERFKILL) => {
                io::Error::new(e.kind(), format!("{name} is turned off: rfkill unblock bluetooth"))
            }
            _ => e,
        };
        let control = socket(0).map_err(explain)?;
        let mut info = Info {
            id: index,
            name: [0; 8],
            address: [0; 6],
            flags: 0,
            rest: [0; 128],
        };
        ioctl(&control, HCIGETDEVINFO, &mut info).map_err(explain)?;
        let mut before = Before {
            index,
            up: info.flags & 1 != 0,
            blocked: None,
        };
        if before.up {
            ioctl_value(&control, HCIDEVDOWN, index.into()).map_err(explain)?;
        }
        // The switch that keeps radios off: sharing it is asking for it to be on.
        for r in names(&folder.to_string_lossy(), "rfkill") {
            let soft = folder.join(r).join("soft");
            if text(&soft).as_deref() == Some("1") && std::fs::write(&soft, "0").is_ok() {
                before.blocked = Some(soft);
            }
        }
        let fd = socket(libc::SOCK_NONBLOCK)?;
        let address = Address {
            family: libc::AF_BLUETOOTH as u16,
            device: index,
            channel: 1, // HCI_CHANNEL_USER
        };
        // SAFETY: a `struct sockaddr_hci` and its length.
        let r = unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&raw const address).cast(),
                size_of::<Address>() as u32,
            )
        };
        if r < 0 {
            return Err(explain(io::Error::last_os_error()));
        }
        Ok(Self {
            fd: Watched::new(fd),
            _before: before,
            name: title(&name),
            partial: Vec::new(),
        })
    }

    /// `false`: the controller's queue is full.
    fn packet(&mut self, kind: u8, data: &[u8]) -> io::Result<bool> {
        let mut p = Vec::with_capacity(1 + data.len());
        p.push(kind);
        p.extend(data);
        match self.fd.write(&p) {
            Ok(n) => Ok(n.is_some()),
            Err(e) if e.raw_os_error() == Some(libc::ENOBUFS) => Ok(false),
            // A packet that makes no sense is the server's problem, not the end.
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(true),
            Err(e) => Err(e),
        }
    }
}

impl Board for Bluetooth {
    fn description(&self) -> Description {
        let mut body = vec![9, 4, 0, 0, 3, CLASS.0, CLASS.1, CLASS.2, 0];
        body.extend(endpoint(0x81, INTERRUPT, 16, 1));
        body.extend(endpoint(0x82, BULK, 64, 0));
        body.extend(endpoint(0x02, BULK, 64, 0));
        // Voice, with no room for any: drivers expect the interface.
        body.extend([9, 4, 1, 0, 2, CLASS.0, CLASS.1, CLASS.2, 0]);
        body.extend(endpoint(0x83, 1, 0, 1));
        body.extend(endpoint(0x03, 1, 0, 1));
        Description {
            speed: SPEED_FULL,
            vendor: ID.0,
            product: ID.1,
            version: 0x0100,
            class: CLASS,
            interfaces: 2,
            body,
            name: self.name.clone(),
        }
    }

    fn control(&mut self, setup: [u8; 8], data: &[u8], _: &mut Pipes) -> Option<Vec<u8>> {
        // A command: opcode, length and that many bytes.
        if setup[0] != 0x20 || data.len() < 3 || data.len() != 3 + usize::from(data[2]) {
            return None;
        }
        self.packet(COMMAND, data).ok()?.then(Vec::new)
    }

    fn write(&mut self, endpoint: u8, data: &[u8], _: &mut Pipes) -> io::Result<bool> {
        if endpoint != DATA {
            return Ok(true);
        }
        let mut whole = std::mem::take(&mut self.partial);
        let before = whole.len();
        whole.extend(data);
        while let [_, _, low, high, ..] = whole[..] {
            let n = 4 + usize::from(u16::from_le_bytes([low, high]));
            if whole.len() < n {
                break;
            }
            if !self.packet(ACL, &whole[..n])? {
                if whole.len() == before + data.len() {
                    // None sent: the same data again later.
                    whole.truncate(before);
                    self.partial = whole;
                    return Ok(false);
                }
                break;
            }
            whole.drain(..n);
        }
        self.partial = whole;
        Ok(true)
    }

    async fn event(&mut self, pipes: &mut Pipes) -> io::Result<()> {
        if pipes.queued(DATA) + pipes.queued(EVENTS) > FULL {
            // The kernel keeps some more, and the radio's own flow control does the rest.
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            return Ok(());
        }
        self.fd.get()?.readable().await?.retain_ready();
        let mut b = [0u8; 4096];
        let Some(n) = self.fd.read(&mut b)? else {
            // Not there after all: wait for it to be.
            self.fd.get()?.readable().await?.clear_ready();
            return Ok(());
        };
        match &b[..n] {
            [] => return Err(io::Error::other("the adapter is gone")),
            [EVENT, rest @ ..] => pipes.send(EVENTS, rest.to_vec()),
            [ACL, rest @ ..] => pipes.send(DATA, rest.to_vec()),
            _ => {}
        }
        Ok(())
    }
}
