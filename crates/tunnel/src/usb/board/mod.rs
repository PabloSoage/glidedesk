//! Parts of this computer that are not USB devices, shared as if they were: its Bluetooth,
//! a serial port, an I2C bus, GPIO lines, a Raspberry Pi's camera.
//!
//! Each is presented as a USB device of a kind that systems already have a driver for, so
//! the server needs nothing new and its programs find what they expect: `hci0`,
//! `/dev/ttyACM0`, `/dev/i2c-1`, `/dev/gpiochip1`, `/dev/video0`.
//!
//! The transfers asked for come from the server: nothing here trusts their contents.

#[cfg(target_os = "linux")]
mod bluetooth;
#[cfg(target_os = "linux")]
mod camera;
mod disk;
#[cfg(target_os = "linux")]
mod gpio;
#[cfg(target_os = "linux")]
mod i2c;
#[cfg(target_os = "linux")]
mod serial;

use std::collections::{HashMap, VecDeque};
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, OwnedFd};

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};

use super::ip::{self, CANCELLED, Command, Done, Reply, Submit};
use super::{Local, kind};
use crate::mux::UsbDevice;

/// `-EPIPE`: the device refuses the request.
const STALL: i32 = -32;
/// Bytes waiting for the server to read them, from which on no more are taken from the
/// hardware (or are lost, where it does not wait).
const FULL: usize = 256 << 10;

#[cfg(target_os = "linux")]
const SPEED_FULL: u32 = 2;
#[cfg(any(target_os = "linux", test))]
const SPEED_HIGH: u32 = 3;
const SPEED_SUPER: u32 = 5;

/// What the device tells about itself.
struct Description {
    speed: u32,
    vendor: u16,
    product: u16,
    version: u16,
    class: (u8, u8, u8),
    interfaces: u8,
    /// The descriptors after the configuration's own.
    body: Vec<u8>,
    name: String,
}

impl Description {
    fn device(&self) -> Vec<u8> {
        // USB 3 gives the size of endpoint 0 as a power of two.
        let (usb, size) = if self.speed == SPEED_SUPER { (3, 9) } else { (2, 64) };
        let mut d = vec![18, 1, 0, usb, self.class.0, self.class.1, self.class.2, size];
        for v in [self.vendor, self.product, self.version] {
            d.extend(v.to_le_bytes());
        }
        d.extend([1, 2, 0, 1]);
        d
    }

    fn configuration(&self) -> Vec<u8> {
        let mut c = vec![9, 2];
        c.extend((9 + self.body.len() as u16).to_le_bytes());
        c.extend([self.interfaces, 1, 0, 0x80, 50]);
        c.extend(&self.body);
        c
    }

    /// What a USB 3 device can do: nothing but run at that speed.
    fn capabilities(&self) -> Option<Vec<u8>> {
        (self.speed == SPEED_SUPER)
            .then(|| vec![5, 15, 15, 0, 1, 10, 16, 3, 0, 8, 0, 3, 0, 0, 0])
    }

    fn string(&self, index: u8) -> Option<Vec<u8>> {
        let s = match index {
            0 => return Some(vec![4, 3, 9, 4]),
            1 => "glidedesk",
            2 => &self.name,
            _ => return None,
        };
        // The length is a byte.
        let mut b = vec![0, 3];
        b.extend(s.encode_utf16().take(120).flat_map(u16::to_le_bytes));
        b[0] = b.len() as u8;
        Some(b)
    }

    fn info(&self) -> UsbDevice {
        let mut interfaces = Vec::new();
        let mut rest = &self.body[..];
        while let [len, kind, ..] = *rest {
            if kind == 4 && rest[3] == 0 {
                interfaces.push((rest[5], rest[6], rest[7]));
            }
            rest = &rest[usize::from(len)..];
        }
        UsbDevice {
            name: self.name.clone(),
            bus: 1,
            address: 1,
            speed: self.speed,
            vendor: self.vendor,
            product: self.product,
            version: self.version,
            class: self.class.0,
            subclass: self.class.1,
            protocol: self.class.2,
            configuration: 1,
            configurations: 1,
            interfaces,
        }
    }
}

/// What goes to the server: messages of the device, and the transfers that wait for them.
#[derive(Default)]
struct Pipes {
    waiting: HashMap<u8, VecDeque<Submit>>,
    /// Messages, and how much of each has gone.
    ready: HashMap<u8, VecDeque<(Vec<u8>, usize)>>,
    replies: Vec<Reply>,
}

impl Pipes {
    /// Sends a message, which ends with a short transfer unless it fills the last one.
    fn send(&mut self, endpoint: u8, message: Vec<u8>) {
        self.ready.entry(endpoint).or_default().push_back((message, 0));
        self.settle(endpoint);
    }

    fn queued(&self, endpoint: u8) -> usize {
        self.ready
            .get(&endpoint)
            .map_or(0, |q| q.iter().map(|(m, sent)| m.len() - sent).sum())
    }

    /// Forgets the messages not yet sent.
    fn clear(&mut self, endpoint: u8) {
        self.ready.remove(&endpoint);
    }

    fn settle(&mut self, endpoint: u8) {
        let (Some(ready), Some(waiting)) =
            (self.ready.get_mut(&endpoint), self.waiting.get_mut(&endpoint))
        else {
            return;
        };
        while !waiting.is_empty() {
            let Some((message, sent)) = ready.front_mut() else {
                break;
            };
            let s = waiting.pop_front().expect("not empty");
            let length = s.length as usize;
            let data = if message.len() - *sent > length {
                *sent += length;
                message[*sent - length..*sent].to_vec()
            } else {
                let (mut message, sent) = ready.pop_front().expect("there is one");
                message.drain(..sent);
                message
            };
            self.replies.push(Reply::Done(Done {
                seq: s.seq,
                actual: data.len() as u32,
                data,
                ..Default::default()
            }));
        }
    }

    fn cancel(&mut self, target: u32) -> bool {
        self.waiting.values_mut().any(|q| {
            let at = q.iter().position(|s| s.seq == target);
            at.and_then(|i| q.remove(i)).is_some()
        })
    }
}

/// A part of this computer behind the USB device that the server sees.
trait Board {
    fn description(&self) -> Description;

    /// A request on endpoint 0 that is not one of the standard ones: what to answer, `None`
    /// to refuse it.
    fn control(&mut self, setup: [u8; 8], data: &[u8], pipes: &mut Pipes) -> Option<Vec<u8>>;

    /// Data for an endpoint. `false`: not now, ask again after the next event.
    fn write(&mut self, endpoint: u8, data: &[u8], pipes: &mut Pipes) -> io::Result<bool>;

    /// Waits for something to happen in the hardware and deals with it. It is dropped
    /// whenever a transfer arrives, so nothing may be lost at an `await`.
    async fn event(&mut self, pipes: &mut Pipes) -> io::Result<()>;

    /// The server is no longer reading, or starts over.
    fn reset(&mut self, _endpoint: u8, _pipes: &mut Pipes) {}
}

/// A part of this computer taken for the server.
pub enum Device {
    #[cfg(target_os = "linux")]
    Bluetooth(bluetooth::Bluetooth),
    #[cfg(target_os = "linux")]
    Serial(serial::Serial),
    #[cfg(target_os = "linux")]
    I2c(i2c::I2c),
    #[cfg(target_os = "linux")]
    Gpio(gpio::Gpio),
    #[cfg(target_os = "linux")]
    Camera(camera::Camera),
    Disk(disk::Disk),
}

impl Device {
    pub fn info(&self) -> UsbDevice {
        match self {
            #[cfg(target_os = "linux")]
            Self::Bluetooth(d) => d.description(),
            #[cfg(target_os = "linux")]
            Self::Serial(d) => d.description(),
            #[cfg(target_os = "linux")]
            Self::I2c(d) => d.description(),
            #[cfg(target_os = "linux")]
            Self::Gpio(d) => d.description(),
            #[cfg(target_os = "linux")]
            Self::Camera(d) => d.description(),
            Self::Disk(d) => d.description(),
        }
        .info()
    }

    /// Does what `stream` asks for until it ends, the hardware is gone or `stop` is dropped.
    pub async fn serve<S>(self, stream: S, stop: oneshot::Receiver<()>) -> io::Result<()>
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        match self {
            #[cfg(target_os = "linux")]
            Self::Bluetooth(d) => serve(d, stream, stop).await,
            #[cfg(target_os = "linux")]
            Self::Serial(d) => serve(d, stream, stop).await,
            #[cfg(target_os = "linux")]
            Self::I2c(d) => serve(d, stream, stop).await,
            #[cfg(target_os = "linux")]
            Self::Gpio(d) => serve(d, stream, stop).await,
            #[cfg(target_os = "linux")]
            Self::Camera(d) => serve(d, stream, stop).await,
            Self::Disk(d) => serve(d, stream, stop).await,
        }
    }
}

struct Session<B> {
    board: B,
    description: Description,
    pipes: Pipes,
    /// Data the board could not take yet.
    held: VecDeque<Submit>,
}

impl<B: Board> Session<B> {
    fn control(&mut self, s: &Submit) -> Option<Vec<u8>> {
        let [kind, request, value, value_high, index, ..] = s.setup;
        match (kind, request) {
            (0x80, 6) => match value_high {
                1 => Some(self.description.device()),
                2 if value == 0 => Some(self.description.configuration()),
                3 => self.description.string(value),
                15 => self.description.capabilities(),
                _ => None,
            },
            (0x80, 8) => Some(vec![1]),
            (0x80..=0x82, 0) => Some(vec![0, 0]),
            (0x81, 10) => Some(vec![0]),
            // The only configuration, and every interface has one setting.
            (0x00, 9) if value <= 1 => Some(Vec::new()),
            (0x01, 11) if value == 0 => Some(Vec::new()),
            // SET_SEL and SET_ISOCH_DELAY, of USB 3.
            (0x00, 48 | 49) => Some(Vec::new()),
            // The end of a halt.
            (0x02, 1) if value == 0 => {
                self.board.reset(index, &mut self.pipes);
                Some(Vec::new())
            }
            (0x00..=0x02, 1 | 3) => Some(Vec::new()),
            _ => self.board.control(s.setup, &s.data, &mut self.pipes),
        }
    }

    fn submit(&mut self, s: Submit) -> io::Result<()> {
        if s.endpoint == 0 {
            let answer = self.control(&s);
            let mut d = Done {
                seq: s.seq,
                ..Default::default()
            };
            match answer {
                Some(mut data) if s.input => {
                    let asked = u16::from_le_bytes([s.setup[6], s.setup[7]]).into();
                    data.truncate(s.length.min(asked) as usize);
                    d.actual = data.len() as u32;
                    d.data = data;
                }
                Some(_) => d.actual = s.length,
                None => d.status = STALL,
            }
            self.pipes.replies.push(Reply::Done(d));
        } else if !s.packets.is_empty() {
            // None of these devices has isochronous endpoints with room for data.
            self.pipes.replies.push(Reply::Done(Done {
                seq: s.seq,
                status: STALL,
                packets: s.packets,
                ..Default::default()
            }));
        } else if s.input {
            let endpoint = s.endpoint;
            self.pipes.waiting.entry(endpoint).or_default().push_back(s);
            self.pipes.settle(endpoint);
        } else {
            self.held.push_back(s);
            self.offer()?;
        }
        Ok(())
    }

    /// Gives the board what it can take of the data that waits.
    fn offer(&mut self) -> io::Result<()> {
        while let Some(s) = self.held.front() {
            if !self.board.write(s.endpoint, &s.data, &mut self.pipes)? {
                break;
            }
            self.pipes.replies.push(Reply::Done(Done {
                seq: s.seq,
                actual: s.length,
                ..Default::default()
            }));
            self.held.pop_front();
        }
        Ok(())
    }

    fn command(&mut self, c: Command) -> io::Result<()> {
        match c {
            Command::Submit(s) => self.submit(s)?,
            Command::Unlink { seq, target } => {
                let held = self.held.iter().position(|s| s.seq == target);
                let cancelled =
                    held.and_then(|i| self.held.remove(i)).is_some() || self.pipes.cancel(target);
                self.pipes.replies.push(Reply::Unlinked {
                    seq,
                    status: if cancelled { CANCELLED } else { 0 },
                });
            }
        }
        Ok(())
    }
}

async fn serve<B, S>(board: B, stream: S, mut stop: oneshot::Receiver<()>) -> io::Result<()>
where
    B: Board,
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (rd, wr) = tokio::io::split(stream);
    let mut rd = tokio::io::BufReader::with_capacity(128 << 10, rd);
    let mut wr = tokio::io::BufWriter::with_capacity(128 << 10, wr);
    let (tx, mut commands) = mpsc::channel(512);
    // Apart, as half a command read cannot be put back.
    let mut reader = tokio::task::JoinSet::new();
    reader.spawn(async move {
        loop {
            let c = ip::read_command(&mut rd).await;
            let last = !matches!(c, Ok(Some(_)));
            if tx.send(c).await.is_err() || last {
                break;
            }
        }
    });
    let mut s = Session {
        description: board.description(),
        board,
        pipes: Pipes::default(),
        held: VecDeque::new(),
    };
    loop {
        let command = tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            c = commands.recv() => Some(c),
            r = s.board.event(&mut s.pipes) => {
                r?;
                None
            }
        };
        match command {
            Some(Some(Ok(Some(c)))) => {
                s.command(c)?;
                // It may have made room.
                s.offer()?;
            }
            Some(Some(Err(e))) => return Err(e),
            Some(Some(Ok(None)) | None) => return Ok(()),
            None => s.offer()?,
        }
        for r in s.pipes.replies.drain(..) {
            ip::write_reply(&mut wr, &r).await?;
        }
        // Together with the answers to those that have come already.
        if commands.is_empty() {
            wr.flush().await?;
        }
    }
}

/// An endpoint's descriptor.
fn endpoint(address: u8, kind: u8, packet: u16, interval: u8) -> [u8; 7] {
    let [low, high] = packet.to_le_bytes();
    [7, 5, address, kind, low, high, interval]
}

const BULK: u8 = 2;
#[cfg(target_os = "linux")]
const INTERRUPT: u8 = 3;

#[cfg(target_os = "linux")]
/// `ioctl` with a pointer to `arg`.
fn ioctl<T>(fd: &impl AsRawFd, code: u32, arg: *mut T) -> io::Result<i32> {
    // SAFETY: each caller gives the type that the kernel documents for `code`.
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), code as _, arg) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(r)
}

#[cfg(target_os = "linux")]
/// `ioctl` with a number.
fn ioctl_value(fd: &impl AsRawFd, code: u32, value: usize) -> io::Result<i32> {
    ioctl(fd, code, value as *mut libc::c_void)
}

/// A descriptor to wait for. It is opened on one thread and used on another, whose runtime
/// it is registered with at the first use.
#[cfg(target_os = "linux")]
struct Watched {
    registered: Option<tokio::io::unix::AsyncFd<Raw>>,
    /// After what waits for it.
    fd: OwnedFd,
}

#[cfg(target_os = "linux")]
struct Raw(std::os::fd::RawFd);

#[cfg(target_os = "linux")]
impl AsRawFd for Raw {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.0
    }
}

#[cfg(target_os = "linux")]
impl AsRawFd for Watched {
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        self.fd.as_raw_fd()
    }
}

#[cfg(target_os = "linux")]
impl Watched {
    fn new(fd: OwnedFd) -> Self {
        Self {
            registered: None,
            fd,
        }
    }

    fn get(&mut self) -> io::Result<&tokio::io::unix::AsyncFd<Raw>> {
        if self.registered.is_none() {
            let raw = Raw(self.fd.as_raw_fd());
            let both = tokio::io::Interest::READABLE | tokio::io::Interest::WRITABLE;
            // SAFETY: `registered` is dropped before `fd`, declared later, closes it, and
            // nothing takes `fd` out.
            let r = unsafe { tokio::io::unix::AsyncFd::register_with_interest(raw, both) };
            self.registered = Some(r?);
        }
        Ok(self.registered.as_ref().expect("just registered"))
    }

    /// Reads what there is, `None` for nothing.
    fn read(&self, b: &mut [u8]) -> io::Result<Option<usize>> {
        // SAFETY: a buffer of ours and its length.
        let n = unsafe { libc::read(self.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) };
        done(n)
    }

    /// Writes what fits, `None` for nothing.
    fn write(&self, b: &[u8]) -> io::Result<Option<usize>> {
        // SAFETY: a buffer of ours and its length.
        let n = unsafe { libc::write(self.as_raw_fd(), b.as_ptr().cast(), b.len()) };
        done(n)
    }
}

#[cfg(target_os = "linux")]
fn done(n: isize) -> io::Result<Option<usize>> {
    if n >= 0 {
        return Ok(Some(n as usize));
    }
    match io::Error::last_os_error() {
        e if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
        e => Err(e),
    }
}

#[cfg(target_os = "linux")]
fn nonblocking(fd: &OwnedFd) -> io::Result<()> {
    // SAFETY: a descriptor of ours.
    let ok = unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    };
    if ok { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(target_os = "linux")]
/// Opens a device file, saying what to do when it cannot be.
fn open(path: &str, missing: &str) -> io::Result<OwnedFd> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(path)
        .map(Into::into)
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => io::Error::new(e.kind(), format!("no {path}: {missing}")),
            io::ErrorKind::PermissionDenied => io::Error::new(
                e.kind(),
                format!("no permission for {path}: add your user to its group, or use sudo"),
            ),
            _ => e,
        })
}

#[cfg(target_os = "linux")]
fn text(path: impl AsRef<std::path::Path>) -> Option<String> {
    let s = std::fs::read_to_string(path).ok()?;
    let s = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    (!s.is_empty()).then(|| s.to_owned())
}

#[cfg(target_os = "linux")]
/// The names in a folder of `/sys` or `/dev` that start with `prefix`, in order.
fn names(dir: &str, prefix: &str) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with(prefix))
        .collect();
    names.sort_by_key(|n| (n.len(), n.clone()));
    names
}

/// How a part of this computer is listed among the USB devices.
fn local(id: String, name: String, d: (u16, u16), class: (u8, u8, u8), what: Option<&'static str>) -> Local {
    Local {
        bus_id: id,
        name,
        vendor: d.0,
        product: d.1,
        kind: what.unwrap_or_else(|| kind(class.0, class.1, class.2)),
    }
}

/// The parts of this computer that can be shared.
pub fn list() -> Vec<Local> {
    #[cfg(target_os = "linux")]
    let mut l = [bluetooth::list(), serial::list(), i2c::list(), gpio::list(), camera::list()].concat();
    #[cfg(not(target_os = "linux"))]
    let mut l = Vec::new();
    l.extend(disk::list());
    l
}

/// Takes the part of this computer that `id` names, as [`super::parse_id`] gives it.
pub fn take(id: &str) -> io::Result<Device> {
    let (what, which) = id.split_once(':').unwrap_or((id, ""));
    Ok(match what {
        #[cfg(target_os = "linux")]
        "bluetooth" => Device::Bluetooth(bluetooth::Bluetooth::take(which)?),
        #[cfg(target_os = "linux")]
        "serial" => Device::Serial(serial::Serial::take(which)?),
        #[cfg(target_os = "linux")]
        "i2c" => Device::I2c(i2c::I2c::take(which)?),
        #[cfg(target_os = "linux")]
        "gpio" => Device::Gpio(gpio::Gpio::take(which)?),
        #[cfg(target_os = "linux")]
        "camera" => Device::Camera(camera::Camera::take(which)?),
        "disk" => Device::Disk(disk::Disk::take(which, false)?),
        "disk-ro" => Device::Disk(disk::Disk::take(which, true)?),
        _ => return Err(io::Error::other("only clients on Linux can share this")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    /// Sends back what it gets, once it has been told to with a request.
    struct Echo {
        open: bool,
    }

    impl Board for Echo {
        fn description(&self) -> Description {
            let mut body = vec![9, 4, 0, 0, 2, 0xff, 1, 2, 0];
            body.extend(endpoint(0x81, BULK, 512, 0));
            body.extend(endpoint(0x02, BULK, 512, 0));
            Description {
                speed: SPEED_HIGH,
                vendor: 1,
                product: 2,
                version: 3,
                class: (0, 0, 0),
                interfaces: 1,
                body,
                name: "Echo".into(),
            }
        }
        fn control(&mut self, setup: [u8; 8], _: &[u8], _: &mut Pipes) -> Option<Vec<u8>> {
            self.open = setup[1] == 1;
            self.open.then(Vec::new)
        }
        fn write(&mut self, _: u8, data: &[u8], pipes: &mut Pipes) -> io::Result<bool> {
            if self.open {
                pipes.send(1, data.to_vec());
            }
            Ok(self.open)
        }
        async fn event(&mut self, _: &mut Pipes) -> io::Result<()> {
            if self.open {
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            Ok(())
        }
    }

    /// The header of a reply (sequence number, status, length) and its data.
    async fn reply(r: &mut (impl AsyncRead + Unpin), input: bool) -> (u32, i32, Vec<u8>) {
        let mut h = [0u8; 48];
        r.read_exact(&mut h).await.unwrap();
        let word = |i: usize| u32::from_be_bytes(h[i * 4..i * 4 + 4].try_into().unwrap());
        let length = if input && word(0) == 3 { word(6) } else { 0 };
        let mut data = vec![0; length as usize];
        r.read_exact(&mut data).await.unwrap();
        (word(1), word(5) as i32, data)
    }

    #[tokio::test]
    async fn transfers() {
        let (mut ours, theirs) = tokio::io::duplex(1 << 16);
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(serve(Echo { open: false }, theirs, stopped));
        let submit = |seq, endpoint, input, length, setup, data: &[u8]| {
            Command::Submit(Submit {
                seq,
                endpoint,
                input,
                length,
                setup,
                data: data.to_vec(),
                ..Default::default()
            })
        };
        let none = [0; 8];
        for c in [
            submit(1, 0, true, 9, [0x80, 6, 0, 2, 0, 0, 9, 0], &[]),
            submit(2, 0, true, 255, [0x80, 6, 9, 3, 0, 0, 255, 0], &[]),
            submit(3, 1, true, 4, none, &[]),
            submit(4, 1, true, 4, none, &[]),
            submit(5, 1, true, 4, none, &[]),
            submit(6, 2, false, 6, none, b"abcdef"),
            Command::Unlink { seq: 7, target: 5 },
            submit(8, 0, false, 0, [0x40, 1, 0, 0, 0, 0, 0, 0], &[]),
        ] {
            ip::write_command(&mut ours, 0, &c).await.unwrap();
        }
        assert_eq!(reply(&mut ours, true).await, (1, 0, vec![9, 2, 32, 0, 1, 1, 0, 0x80, 50]));
        assert_eq!(reply(&mut ours, true).await, (2, STALL, vec![]));
        assert_eq!(reply(&mut ours, true).await, (7, CANCELLED, vec![]));
        assert_eq!(reply(&mut ours, false).await, (8, 0, vec![]));
        // The data held until the request, in two transfers as they fit.
        assert_eq!(reply(&mut ours, true).await, (3, 0, b"abcd".to_vec()));
        assert_eq!(reply(&mut ours, true).await, (4, 0, b"ef".to_vec()));
        assert_eq!(reply(&mut ours, false).await, (6, 0, vec![]));
        drop(stop);
        task.await.unwrap().unwrap();
    }

    #[test]
    fn what_the_server_is_told() {
        let i = Echo { open: true }.description().info();
        assert_eq!((i.vendor, i.interfaces), (1, vec![(0xff, 1, 2)]));
    }
}
