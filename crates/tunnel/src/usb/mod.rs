//! USB devices of the client, plugged into the server: as with a virtual machine, the device
//! leaves this computer and appears in the other with that system's own driver. A Bluetooth
//! adapter goes the same way, with everything paired to it.
//!
//! The transfers travel in USB/IP's format ([`ip`]) through the session's tunnel, never in
//! USB/IP's own unencrypted connection.
//!
//! - The client's side ([`Shares`]) is `usbfs` on Linux and Android. On Windows it is
//!   usbipd-win, whose service lends devices on this computer's port 3240.
//! - The server's side ([`plug`]) is `vhci` on Linux. On Windows it is usbip-win2, whose
//!   driver connects to a port of the loopback that is open just for it.
//!
//! What is not a USB device but can pass for one goes the same way ([`board`]): the
//! Bluetooth, serial ports, I2C, GPIO and camera of a Raspberry Pi, and internal disks.

#[cfg(any(target_os = "linux", windows))]
pub mod board;
pub mod ip;
#[cfg(target_os = "linux")]
pub mod vhci;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub mod usbfs;
pub mod usbip;

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tracing::{info, warn};

use crate::forward::State;
use crate::mux::{Incoming, Mux, Target, UsbDevice};

/// How often a device that is not plugged in is looked for.
#[cfg(not(target_os = "android"))]
const LOOK_AGAIN: Duration = Duration::from_secs(2);

/// A USB device of this computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Local {
    /// Where it is plugged in (`1-4.2`), as USB/IP names devices.
    pub bus_id: String,
    pub name: String,
    pub vendor: u16,
    pub product: u16,
    /// What it is, from its class: "keyboard or mouse", "storage"…
    pub kind: &'static str,
}

impl Local {
    /// Whether `id` (`046d:c52b`, or where it is plugged in) means this device.
    pub fn is(&self, id: &str) -> bool {
        id == self.bus_id || !is_board(&self.bus_id) && id.eq_ignore_ascii_case(&self.id())
    }

    /// Whether it is not a USB device, but a part of this computer that passes for one.
    pub fn board(&self) -> bool {
        is_board(&self.bus_id)
    }

    /// `vendor:product`, which stays the same in another port.
    pub fn id(&self) -> String {
        format!("{:04x}:{:04x}", self.vendor, self.product)
    }
}

/// The parts of a computer that can be shared as USB devices.
const BOARD: [&str; 7] = ["bluetooth", "serial", "i2c", "gpio", "camera", "disk", "disk-ro"];

fn is_board(id: &str) -> bool {
    id.split_once(':').is_some_and(|(what, _)| BOARD.contains(&what))
}

/// The whole name of a part of this computer; `None` if it is not the name of one.
fn parse_board(s: &str) -> Option<Result<String, String>> {
    let (what, which) = s.split_once(':').unwrap_or((s, ""));
    let what = what.to_ascii_lowercase();
    if !BOARD.contains(&what.as_str()) {
        return None;
    }
    let number = |n: &str| !n.is_empty() && n.len() < 6 && n.bytes().all(|b| b.is_ascii_digit());
    let after = |prefix: &str| {
        let w = which.strip_prefix("/dev/").unwrap_or(which);
        w.strip_prefix(prefix).unwrap_or(w).to_owned()
    };
    let (which, ok, like) = match what.as_str() {
        "bluetooth" => {
            let n = if which.is_empty() { "0".into() } else { after("hci") };
            (format!("hci{n}"), number(&n), "bluetooth or bluetooth:hci0")
        }
        "camera" => {
            let n = if which.is_empty() { "0" } else { which };
            (n.to_owned(), number(n), "camera or camera:0")
        }
        "i2c" => {
            let n = after("i2c-");
            (n.clone(), number(&n), "i2c:1")
        }
        "gpio" => {
            let n = after("gpiochip");
            let (chip, lines) = n.split_once('=').unwrap_or((&n, "0"));
            let ok = number(chip) && lines.split('+').all(number);
            (n, ok, "gpio:0, or gpio:0=17+27 for those lines")
        }
        "serial" if which.starts_with('/') => (which.to_owned(), true, ""),
        "serial" => (format!("/dev/{which}"), !which.is_empty(), "serial:/dev/serial0"),
        _ => (which.to_owned(), !which.is_empty(), "disk:/dev/sdb, or disk:1 on Windows"),
    };
    Some(if ok {
        Ok(format!("{what}:{which}"))
    } else {
        Err(format!("{s:?}: write it as {like}"))
    })
}

/// Checks a device's name on the command line or in a profile.
pub fn parse_id(s: &str) -> Result<String, String> {
    let s = s.trim();
    if let Some(r) = parse_board(s) {
        return r;
    }
    let hex = |p: &str| p.len() == 4 && p.bytes().all(|b| b.is_ascii_hexdigit());
    let number = |p: &str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    let ok = match (s.split_once(':'), s.split_once('-')) {
        (Some((v, p)), _) => hex(v) && hex(p),
        (_, Some((bus, ports))) => s.len() < 32 && number(bus) && ports.split('.').all(number),
        _ => false,
    };
    if ok {
        Ok(s.to_ascii_lowercase())
    } else {
        Err(format!(
            "{s:?}: not vendor:product (046d:c52b), a port (1-4) or one of {}",
            BOARD.join(", ")
        ))
    }
}

/// What devices of this class are.
fn kind(class: u8, subclass: u8, protocol: u8) -> &'static str {
    match (class, subclass, protocol) {
        (0xe0, 1, 1) => "Bluetooth adapter",
        (0xe0, ..) => "wireless adapter",
        (1, ..) => "sound",
        (2 | 10, ..) => "serial port or network",
        (3, ..) => "keyboard, mouse or controller",
        (6, ..) => "camera or phone",
        (7, ..) => "printer",
        (8, ..) => "storage",
        (0x0b, ..) => "smart card reader",
        (0x0e, ..) => "webcam",
        _ => "device",
    }
}

/// The devices that can be shared from here, and the parts of this computer that can pass
/// for one.
pub async fn list() -> io::Result<Vec<Local>> {
    let usb = list_usb().await;
    #[cfg(any(target_os = "linux", windows))]
    {
        let mut board = tokio::task::spawn_blocking(board::list).await?;
        match usb {
            Ok(l) => {
                board.splice(..0, l);
                Ok(board)
            }
            // What stops USB devices (no usbipd-win) does not stop these.
            Err(e) if board.is_empty() => Err(e),
            Err(_) => Ok(board),
        }
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    usb
}

async fn list_usb() -> io::Result<Vec<Local>> {
    #[cfg(target_os = "linux")]
    return tokio::task::spawn_blocking(sysfs::list).await?;
    #[cfg(not(target_os = "linux"))]
    usbip::list().await
}

/// The devices of a Linux system, in sysfs.
#[cfg(target_os = "linux")]
mod sysfs {
    use super::*;
    use std::path::{Path, PathBuf};

    const DEVICES: &str = "/sys/bus/usb/devices";

    fn text(dir: &Path, name: &str) -> Option<String> {
        let s = std::fs::read_to_string(dir.join(name)).ok()?;
        Some(s.trim().to_owned())
    }

    fn hex<T: TryFrom<u32> + Default>(dir: &Path, name: &str) -> T {
        text(dir, name)
            .and_then(|t| u32::from_str_radix(&t, 16).ok())
            .and_then(|v| v.try_into().ok())
            .unwrap_or_default()
    }

    pub fn list() -> io::Result<Vec<Local>> {
        let dir = match std::fs::read_dir(DEVICES) {
            Ok(d) => d,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut list: Vec<Local> = dir
            .flatten()
            .filter_map(|d| {
                let bus_id = d.file_name().into_string().ok()?;
                // `usb1` are the controllers and `1-4:1.0` interfaces.
                if !bus_id.starts_with(|c: char| c.is_ascii_digit()) || bus_id.contains(':') {
                    return None;
                }
                let dir = d.path();
                let class = hex::<u8>(&dir, "bDeviceClass");
                if class == 9 {
                    return None; // a hub
                }
                let mut what = (
                    class,
                    hex(&dir, "bDeviceSubClass"),
                    hex(&dir, "bDeviceProtocol"),
                );
                // Those say so in their interfaces.
                if matches!(class, 0 | 0xef) {
                    let first = dir.join(format!(
                        "{bus_id}:{}.0",
                        text(&dir, "bConfigurationValue").unwrap_or_default()
                    ));
                    what = (
                        hex(&first, "bInterfaceClass"),
                        hex(&first, "bInterfaceSubClass"),
                        hex(&first, "bInterfaceProtocol"),
                    );
                }
                let kind = kind(what.0, what.1, what.2);
                let name = [text(&dir, "manufacturer"), text(&dir, "product")]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" ");
                Some(Local {
                    name: if name.is_empty() { kind.into() } else { name },
                    vendor: hex(&dir, "idVendor"),
                    product: hex(&dir, "idProduct"),
                    kind,
                    bus_id,
                })
            })
            .collect();
        list.sort_by(|a, b| a.bus_id.cmp(&b.bus_id));
        Ok(list)
    }

    /// Where a disk of the device is mounted: taking it away would lose what is not
    /// written yet.
    fn mounted(device: &Path) -> Option<String> {
        let device = device.canonicalize().ok()?;
        let mounts = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
        mounts.lines().find_map(|l| {
            // `36 35 98:0 /mnt1 /mnt2 …`: the disk's number, and where it is.
            let mut f = l.split(' ');
            let (disk, at) = (f.nth(2)?, f.nth(1)?);
            let disk = PathBuf::from("/sys/dev/block").join(disk).canonicalize().ok()?;
            disk.starts_with(&device).then(|| at.to_owned())
        })
    }

    pub fn open(local: &Local) -> io::Result<usbfs::Device> {
        let dir = Path::new(DEVICES).join(&local.bus_id);
        if let Some(at) = mounted(&dir) {
            return Err(io::Error::other(format!("in use: unmount {at} first")));
        }
        let number = |name| {
            text(&dir, name)
                .and_then(|t| t.parse::<u32>().ok())
                .ok_or_else(|| io::Error::other("unplugged"))
        };
        let node = format!("/dev/bus/usb/{:03}/{:03}", number("busnum")?, number("devnum")?);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&node)
            .map_err(|e| match e.kind() {
                io::ErrorKind::PermissionDenied => io::Error::new(
                    e.kind(),
                    format!("no permission for {node}: install 70-glidedesk-usb.rules"),
                ),
                _ => e,
            })?;
        usbfs::Device::take(file.into(), &local.name)
    }
}

/// Devices of this computer that are away, taken from its drivers.
static AWAY: (Mutex<usize>, std::sync::Condvar) = (Mutex::new(0), std::sync::Condvar::new());

/// To be called before the program ends, once the session is over: the devices go back to
/// this computer's drivers, which takes a moment.
pub fn wait_until_back() {
    let away = AWAY.0.lock().unwrap();
    let _ = AWAY
        .1
        .wait_timeout_while(away, Duration::from_secs(3), |n| *n > 0);
}

/// A device that this program runs itself.
#[cfg(any(target_os = "linux", target_os = "android", windows))]
enum Own {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    Usb(usbfs::Device),
    #[cfg(any(target_os = "linux", windows))]
    Board(board::Device),
}

/// Runs a device of ours until `stream` ends or the future is dropped, on a thread of its
/// own: resetting a device takes the kernel some time, and nothing else should wait for it.
/// `opened` gets its name.
#[cfg(any(target_os = "linux", target_os = "android", windows))]
async fn run_own(
    open: impl FnOnce() -> io::Result<Own> + Send + 'static,
    mux: &Mux,
    opened: impl FnOnce(&str),
) -> io::Result<()> {
    /// Counts as away until dropped, which is after the device is.
    struct Away;
    impl Drop for Away {
        fn drop(&mut self) {
            *AWAY.0.lock().unwrap() -= 1;
            AWAY.1.notify_all();
        }
    }
    *AWAY.0.lock().unwrap() += 1;
    let away = Away;
    let device = tokio::task::spawn_blocking(open).await??;
    let info = match &device {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        Own::Usb(d) => d.info.clone(),
        #[cfg(any(target_os = "linux", windows))]
        Own::Board(d) => d.info(),
    };
    opened(&info.name);
    let stream = mux.open(&Target::Usb(info)).await?;
    let (_stop, stopped) = tokio::sync::oneshot::channel();
    let (result, ended) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("usb".into())
        .spawn(move || {
            let _away = away;
            let r = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .and_then(|rt| {
                    rt.block_on(async {
                        match device {
                            #[cfg(any(target_os = "linux", target_os = "android"))]
                            Own::Usb(d) => usbfs::serve(d, stream, stopped).await,
                            #[cfg(any(target_os = "linux", windows))]
                            Own::Board(d) => d.serve(stream, stopped).await,
                        }
                    })
                });
            let _ = result.send(r);
        })?;
    ended.await.map_err(io::Error::other)?
}

/// A device that is to be in the server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Share {
    /// As in [`parse_id`].
    pub id: String,
    pub name: String,
    pub state: State,
}

struct Item {
    share: Share,
    #[cfg(target_os = "android")]
    fd: Arc<std::os::fd::OwnedFd>,
    task: Option<tokio::task::AbortHandle>,
}

#[derive(Default)]
struct Items {
    list: Vec<Item>,
    /// While the session is on.
    up: Option<(Mux, tokio::runtime::Handle)>,
    added: Arc<Notify>,
}

/// The devices to share, which can change at any time.
#[derive(Clone, Default)]
pub struct Shares(Arc<Mutex<Items>>);

impl Shares {
    pub fn of(ids: impl IntoIterator<Item = String>) -> Self {
        let this = Self::default();
        #[cfg(not(target_os = "android"))]
        for id in ids {
            this.add(&id, &id);
        }
        // There the app opens each device, after asking the user.
        #[cfg(target_os = "android")]
        let _ = ids;
        this
    }

    pub fn list(&self) -> Vec<Share> {
        let items = self.0.lock().unwrap();
        items.list.iter().map(|i| i.share.clone()).collect()
    }

    pub fn add(
        &self,
        id: &str,
        name: &str,
        #[cfg(target_os = "android")] fd: std::os::fd::OwnedFd,
    ) {
        let mut items = self.0.lock().unwrap();
        if items.list.iter().any(|i| i.share.id == id) {
            return;
        }
        let mut item = Item {
            share: Share {
                id: id.to_owned(),
                name: name.to_owned(),
                state: State::Waiting,
            },
            #[cfg(target_os = "android")]
            fd: Arc::new(fd),
            task: None,
        };
        item.task = items.up.as_ref().map(|up| self.start(up, &item));
        items.list.push(item);
        items.added.notify_one();
    }

    /// Gives the device back to this computer.
    pub fn remove(&self, id: &str) {
        self.0.lock().unwrap().list.retain(|i| {
            let keep = i.share.id != id;
            if !keep && let Some(t) = &i.task {
                t.abort();
            }
            keep
        });
    }

    /// Returns when there is a device that waits for a connection.
    pub async fn wanted(&self) {
        loop {
            let added = {
                let items = self.0.lock().unwrap();
                if items.list.iter().any(|i| i.share.state == State::Waiting) {
                    return;
                }
                Arc::clone(&items.added)
            };
            added.notified().await;
        }
    }

    /// Shares them over the session's connection, for as long as the result is awaited.
    pub async fn run(&self, mux: Mux) {
        struct Down<'a>(&'a Shares);
        impl Drop for Down<'_> {
            fn drop(&mut self) {
                let mut items = self.0.0.lock().unwrap();
                items.up = None;
                for i in &mut items.list {
                    if let Some(t) = i.task.take() {
                        t.abort();
                    }
                    i.share.state = State::Waiting;
                }
            }
        }
        let _down = Down(self);
        {
            let mut items = self.0.lock().unwrap();
            let up = (mux, tokio::runtime::Handle::current());
            for i in &mut items.list {
                i.task = Some(self.start(&up, i));
            }
            items.up = Some(up);
        }
        std::future::pending().await
    }

    /// Every device shows this instead of being shared (the server cannot do it).
    pub fn fail_all(&self, reason: &str) {
        for i in &mut self.0.lock().unwrap().list {
            i.share.state = State::Failed(reason.to_owned());
        }
    }

    fn set(&self, id: &str, name: Option<&str>, state: State) {
        let mut items = self.0.lock().unwrap();
        if let Some(i) = items.list.iter_mut().find(|i| i.share.id == id) {
            i.share.state = state;
            if let Some(n) = name {
                i.share.name = n.to_owned();
            }
        }
    }

    fn start(
        &self,
        (mux, rt): &(Mux, tokio::runtime::Handle),
        item: &Item,
    ) -> tokio::task::AbortHandle {
        let (this, mux, id) = (self.clone(), mux.clone(), item.share.id.clone());
        #[cfg(target_os = "android")]
        let (fd, name) = (Arc::clone(&item.fd), item.share.name.clone());
        rt.spawn(async move {
            #[cfg(target_os = "android")]
            {
                this.set(&id, None, State::Active);
                let open = move || usbfs::Device::take(fd.try_clone()?, &name).map(Own::Usb);
                let why = match run_own(open, &mux, |_| {}).await {
                    Ok(()) => "the server let it go".to_owned(),
                    Err(e) => e.to_string(),
                };
                this.set(&id, None, State::Failed(why));
            }
            #[cfg(not(target_os = "android"))]
            let mut failures = 0u32;
            #[cfg(any(target_os = "linux", windows))]
            while is_board(&id) {
                let which = id.clone();
                let opened = |name: &str| {
                    info!(device = name, "Sharing a part of this computer as a USB device");
                    this.set(&id, Some(name), State::Active);
                };
                match run_own(move || board::take(&which).map(Own::Board), &mux, opened).await {
                    Ok(()) => failures = 0,
                    Err(e) => {
                        warn!(device = id, %e, "Not shared");
                        this.set(&id, None, State::Failed(e.to_string()));
                        failures += 1;
                    }
                }
                tokio::time::sleep(LOOK_AGAIN * (1 << failures.min(5))).await;
            }
            #[cfg(not(target_os = "android"))]
            loop {
                let found = match list_usb().await {
                    Ok(l) => l.into_iter().find(|d| d.is(&id)),
                    Err(e) => {
                        this.set(&id, None, State::Failed(e.to_string()));
                        tokio::time::sleep(LOOK_AGAIN).await;
                        continue;
                    }
                };
                let Some(d) = found else {
                    this.set(&id, None, State::Failed("not plugged in".into()));
                    tokio::time::sleep(LOOK_AGAIN).await;
                    continue;
                };
                info!(device = d.name, id = d.id(), bus = d.bus_id, "Sharing a USB device");
                this.set(&id, Some(&d.name), State::Active);
                #[cfg(target_os = "linux")]
                let r = {
                    let d = d.clone();
                    run_own(move || sysfs::open(&d).map(Own::Usb), &mux, |_| {}).await
                };
                #[cfg(not(target_os = "linux"))]
                let r = usbip::share(&d, &mux).await;
                match r {
                    // Unplugged, or the server's side ended: look for it again.
                    Ok(()) => {
                        info!(device = d.name, "USB device back here");
                        failures = 0;
                    }
                    Err(e) => {
                        warn!(device = d.name, %e, "USB device not shared");
                        this.set(&id, None, State::Failed(e.to_string()));
                        failures += 1;
                    }
                }
                // Each attempt takes the device from this computer for a moment: after
                // some failures in a row, less and less often (a minute at most).
                tokio::time::sleep(LOOK_AGAIN * (1 << failures.min(5))).await;
            }
        })
        .abort_handle()
    }
}

/// Plugs a client's device into this system for as long as the stream lasts.
pub async fn plug(device: UsbDevice, inc: Incoming) {
    // Of the client's making: it goes to the log.
    let name: String = device
        .name
        .chars()
        .filter(|c| !c.is_control())
        .take(80)
        .collect();
    let id = format!("{:04x}:{:04x}", device.vendor, device.product);
    #[cfg(target_os = "linux")]
    let system = vhci::attach(device.speed).await;
    #[cfg(windows)]
    let system = usbip::attach(&device).await;
    #[cfg(not(any(target_os = "linux", windows)))]
    let system: io::Result<crate::mux::Stream> = Err(io::ErrorKind::Unsupported.into());
    let system = match system {
        Ok(s) => s,
        Err(e) => {
            warn!(device = name, id, %e, "USB device not attached");
            inc.refuse(&e.to_string());
            return;
        }
    };
    let Ok(client) = inc.accept().await else {
        return;
    };
    info!(device = name, id, "USB device of the client plugged in");
    if let Err(e) = ip::relay(system, client).await {
        warn!(device = name, id, %e, "USB device cut off");
    }
    info!(device = name, id, "USB device of the client unplugged");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert_eq!(parse_id(" 046D:c52b ").unwrap(), "046d:c52b");
        assert_eq!(parse_id("1-4.2").unwrap(), "1-4.2");
        for bad in ["", "46d:c52b", "046d:c52g", "1-", "-1", "1-4..2", "../x", "1-4/2"] {
            assert!(parse_id(bad).is_err(), "{bad}");
        }
        let d = Local {
            bus_id: "1-4".into(),
            name: "x".into(),
            vendor: 0x46d,
            product: 0xc52b,
            kind: "device",
        };
        assert!(d.is("046d:c52b") && d.is("1-4") && !d.is("1-4.1"));
    }

    #[test]
    fn parts_of_the_computer() {
        for (given, whole) in [
            ("bluetooth", "bluetooth:hci0"),
            ("Bluetooth:hci1", "bluetooth:hci1"),
            ("camera", "camera:0"),
            ("serial:ttyAMA0", "serial:/dev/ttyAMA0"),
            ("serial:/dev/pts/3", "serial:/dev/pts/3"),
            ("i2c:/dev/i2c-1", "i2c:1"),
            ("gpio:gpiochip0=17+27", "gpio:0=17+27"),
            ("disk:C:\\Images\\A.img", "disk:C:\\Images\\A.img"),
        ] {
            assert_eq!(parse_id(given).unwrap(), whole);
            assert!(is_board(whole));
        }
        for bad in ["i2c", "gpio:0=", "gpio:x", "camera:front", "serial", "disk:", "bluetooth:x"] {
            assert!(parse_id(bad).is_err(), "{bad}");
        }
        // A real adapter of the kind that one of them passes for.
        let d = Local {
            bus_id: "i2c:1".into(),
            name: "x".into(),
            vendor: 0x403,
            product: 0xc631,
            kind: "I2C bus",
        };
        assert!(d.is("i2c:1") && !d.is("0403:c631"));
    }
}
