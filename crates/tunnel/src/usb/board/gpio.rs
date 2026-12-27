//! GPIO lines, as Diolan's DLN-2 adapter, for which Linux has a driver: in the server they
//! are one more `/dev/gpiochipN`, with inputs, outputs and edges.
//!
//! Only lines that nothing uses here can be taken, and only those that were chosen when the
//! name says which (`gpio:0=17+27`).

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

use super::*;

const ID: (u16, u16) = (0xa257, 0x2013);
const CLASS: (u8, u8, u8) = (0xff, 0, 0);
/// Those that the driver takes.
const MOST: u32 = 32;

const IN: u8 = 1;

// The modules of the adapter, in the messages' `handle`.
const EVENTS: u16 = 0;
const CONTROL: u16 = 1;
const GPIO: u16 = 2;

const VERSION: u16 = 0x0030;
const SERIAL: u16 = 0x0031;
const PIN_COUNT: u16 = 0x0101;
const DEBOUNCE: u16 = 0x0104;
const GET_VALUE: u16 = 0x010b;
const SET_OUTPUT: u16 = 0x010c;
const GET_OUTPUT: u16 = 0x010d;
const CHANGED: u16 = 0x010f;
const ENABLE: u16 = 0x0110;
const DISABLE: u16 = 0x0111;
const SET_DIRECTION: u16 = 0x0113;
const GET_DIRECTION: u16 = 0x0114;
const SET_EVENTS: u16 = 0x011e;

const OK: u16 = 0;
/// Above 0x80 are errors; the driver does not tell them apart.
const FAILED: u16 = 0x81;

const GET_LINE: u32 = 0xc250_b407;
const GET_LINE_INFO: u32 = 0xc100_b405;
const GET_CHIP_INFO: u32 = 0x8044_b401;
const SET_CONFIG: u32 = 0xc110_b40d;
const GET_VALUES: u32 = 0xc010_b40e;
const SET_VALUES: u32 = 0xc010_b40f;

const USED: u64 = 1;
const INPUT: u64 = 1 << 2;
const OUTPUT: u64 = 1 << 3;
const RISING: u64 = 1 << 4;
const FALLING: u64 = 1 << 5;

#[repr(C)]
struct ChipInfo {
    name: [u8; 32],
    label: [u8; 32],
    lines: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Attribute {
    id: u32,
    padding: u32,
    value: u64,
    mask: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Config {
    flags: u64,
    count: u32,
    padding: [u32; 5],
    attributes: [Attribute; 10],
}

#[repr(C)]
struct Request {
    offsets: [u32; 64],
    consumer: [u8; 32],
    config: Config,
    lines: u32,
    buffer: u32,
    padding: [u32; 5],
    fd: i32,
}

#[repr(C)]
struct LineInfo {
    name: [u8; 32],
    consumer: [u8; 32],
    offset: u32,
    count: u32,
    flags: u64,
    attributes: [[u64; 2]; 10],
    padding: [u32; 4],
}

#[repr(C)]
#[derive(Default)]
struct Values {
    bits: u64,
    mask: u64,
}

const _: () = assert!(
    size_of::<Request>() == 0x250
        && size_of::<LineInfo>() == 0x100
        && size_of::<Config>() == 0x110
        && size_of::<ChipInfo>() == 0x44
);

/// A line taken.
struct Line {
    fd: OwnedFd,
    output: bool,
    /// What it gives when it is an output.
    value: bool,
}

impl Line {
    fn config(&mut self, flags: u64, value: bool) -> io::Result<()> {
        let mut c = Config {
            flags,
            ..Default::default()
        };
        if flags & OUTPUT != 0 {
            c.count = 1;
            c.attributes[0] = Attribute {
                id: 2, // the values of outputs
                value: value.into(),
                mask: 1,
                ..Default::default()
            };
        }
        ioctl(&self.fd, SET_CONFIG, &mut c)?;
        self.output = flags & OUTPUT != 0;
        self.value = value;
        Ok(())
    }

    fn get(&self) -> io::Result<bool> {
        let mut v = Values { bits: 0, mask: 1 };
        ioctl(&self.fd, GET_VALUES, &mut v)?;
        Ok(v.bits & 1 != 0)
    }

    fn set(&mut self, value: bool) -> io::Result<()> {
        // Before being an output, it is what it will give when it is.
        if self.output {
            let mut v = Values {
                bits: value.into(),
                mask: 1,
            };
            ioctl(&self.fd, SET_VALUES, &mut v)?;
        }
        self.value = value;
        Ok(())
    }
}

pub struct Gpio {
    chip: OwnedFd,
    name: String,
    count: u32,
    /// Empty: all.
    allowed: Vec<u32>,
    /// Tells which lines have changed.
    poll: Watched,
    lines: HashMap<u32, Line>,
    events: u16,
}

fn info(chip: &OwnedFd) -> io::Result<ChipInfo> {
    let mut i = ChipInfo {
        name: [0; 32],
        label: [0; 32],
        lines: 0,
    };
    ioctl(chip, GET_CHIP_INFO, &mut i)?;
    Ok(i)
}

fn title(which: &str, i: &ChipInfo) -> String {
    let label: Vec<u8> = i.label.iter().copied().take_while(|b| *b != 0).collect();
    format!("GPIO chip {which} ({}, {} lines)", String::from_utf8_lossy(&label), i.lines.min(MOST))
}

fn number(which: &str) -> &str {
    which.trim_start_matches("/dev/").trim_start_matches("gpiochip")
}

pub fn list() -> Vec<Local> {
    names("/dev", "gpiochip")
        .iter()
        .filter(|n| !std::path::Path::new("/dev").join(n).is_symlink())
        .filter_map(|n| {
            let i = info(&open(&format!("/dev/{n}"), "").ok()?).ok()?;
            let n = number(n);
            Some(local(format!("gpio:{n}"), title(n, &i), ID, CLASS, Some("GPIO lines")))
        })
        .collect()
}

impl Gpio {
    pub fn take(which: &str) -> io::Result<Self> {
        let (which, lines) = which.split_once('=').unwrap_or((which, ""));
        let which = number(which);
        let allowed = lines
            .split('+')
            .filter(|l| !l.is_empty())
            .map(str::parse)
            .collect::<Result<Vec<u32>, _>>()
            .map_err(io::Error::other)?;
        let chip = open(&format!("/dev/gpiochip{which}"), "is the number right? (gpiodetect)")?;
        let i = info(&chip)?;
        if let Some(l) = allowed.iter().find(|l| **l >= i.lines.min(MOST)) {
            return Err(io::Error::other(format!("no line {l} among the first {MOST}")));
        }
        // SAFETY: a plain argument.
        let poll = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if poll < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            name: title(which, &i),
            count: i.lines.min(MOST),
            chip,
            allowed,
            // SAFETY: just opened, and nobody else has it.
            poll: Watched::new(unsafe { OwnedFd::from_raw_fd(poll) }),
            lines: HashMap::new(),
            events: 0,
        })
    }

    fn enable(&mut self, pin: u32) -> io::Result<()> {
        if pin >= self.count || !(self.allowed.is_empty() || self.allowed.contains(&pin)) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if self.lines.contains_key(&pin) {
            return Ok(());
        }
        // SAFETY: plain numbers, for which zeros are fine.
        let (mut i, mut r): (LineInfo, Request) = unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
        i.offset = pin;
        ioctl(&self.chip, GET_LINE_INFO, &mut i)?;
        if i.flags & USED != 0 {
            return Err(io::ErrorKind::ResourceBusy.into());
        }
        r.offsets[0] = pin;
        r.lines = 1;
        r.consumer[..9].copy_from_slice(b"glidedesk");
        // No flags: as it is, until the server says otherwise.
        ioctl(&self.chip, GET_LINE, &mut r)?;
        // SAFETY: the kernel has just opened it for us.
        let fd = unsafe { OwnedFd::from_raw_fd(r.fd) };
        nonblocking(&fd)?;
        let mut line = Line {
            fd,
            output: i.flags & OUTPUT != 0,
            value: false,
        };
        line.value = line.output && line.get().unwrap_or_default();
        let mut e = libc::epoll_event {
            events: libc::EPOLLIN as u32,
            u64: pin.into(),
        };
        // SAFETY: descriptors of ours and an event of the right type. Closing the line takes
        // it out.
        let ok = unsafe {
            libc::epoll_ctl(self.poll.as_raw_fd(), libc::EPOLL_CTL_ADD, line.fd.as_raw_fd(), &mut e)
        };
        if ok < 0 {
            return Err(io::Error::last_os_error());
        }
        self.lines.insert(pin, line);
        Ok(())
    }

    /// The answer to a command, after its result.
    fn command(&mut self, id: u16, data: &[u8]) -> io::Result<Vec<u8>> {
        let bad = || io::Error::from(io::ErrorKind::InvalidInput);
        match id {
            PIN_COUNT => return Ok((self.count as u16).to_le_bytes().to_vec()),
            // For the whole chip, and the kernel of the server can do it.
            DEBOUNCE => return Err(io::ErrorKind::Unsupported.into()),
            _ => {}
        }
        let (pin, rest) = data.split_first_chunk::<2>().ok_or_else(bad)?;
        let n = u32::from(u16::from_le_bytes(*pin));
        match id {
            ENABLE => {
                self.enable(n)?;
                return Ok(Vec::new());
            }
            DISABLE => {
                self.lines.remove(&n);
                return Ok(Vec::new());
            }
            _ => {}
        }
        let line = self.lines.get_mut(&n).ok_or_else(bad)?;
        let given = rest.first().copied().ok_or_else(bad);
        let answer = |v: bool| Ok(vec![pin[0], pin[1], v.into()]);
        match id {
            GET_VALUE => answer(line.get()?),
            GET_OUTPUT => answer(line.value),
            GET_DIRECTION => answer(line.output),
            SET_OUTPUT => line.set(given? != 0).map(|()| Vec::new()),
            SET_DIRECTION => {
                let flags = if given? != 0 { OUTPUT } else { INPUT };
                line.config(flags, line.value).map(|()| Vec::new())
            }
            SET_EVENTS => {
                let edges = match given? {
                    0 => 0,
                    // Any change: the driver picks out the edge asked for.
                    1 => RISING | FALLING,
                    // Levels: the kernel does not tell programs about them.
                    _ => return Err(io::ErrorKind::Unsupported.into()),
                };
                if !line.output || edges != 0 {
                    line.config(INPUT | edges, line.value)?;
                }
                Ok(Vec::new())
            }
            _ => Err(io::ErrorKind::Unsupported.into()),
        }
    }
}

fn message(id: u16, echo: u16, handle: u16, data: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(8 + data.len());
    for v in [8 + data.len() as u16, id, echo, handle] {
        m.extend(v.to_le_bytes());
    }
    m.extend(data);
    m
}

impl Board for Gpio {
    fn description(&self) -> Description {
        let mut body = vec![9, 4, 0, 0, 2, 0xff, 0, 0, 0];
        body.extend(endpoint(0x81, BULK, 512, 0));
        body.extend(endpoint(0x02, BULK, 512, 0));
        Description {
            speed: SPEED_HIGH,
            vendor: ID.0,
            product: ID.1,
            version: 0x0100,
            class: CLASS,
            interfaces: 1,
            body,
            name: self.name.clone(),
        }
    }

    fn control(&mut self, _: [u8; 8], _: &[u8], _: &mut Pipes) -> Option<Vec<u8>> {
        None
    }

    fn write(&mut self, _: u8, data: &[u8], pipes: &mut Pipes) -> io::Result<bool> {
        if pipes.queued(IN) > FULL {
            return Ok(false);
        }
        let Some((head, data)) = data.split_first_chunk::<8>() else {
            return Ok(true);
        };
        let word = |i: usize| u16::from_le_bytes([head[i], head[i + 1]]);
        let (id, echo, handle) = (word(2), word(4), word(6));
        let (result, answer) = match (handle, id) {
            (CONTROL, VERSION) => (OK, 0x200u32.to_le_bytes().to_vec()),
            (CONTROL, SERIAL) => (OK, 1u32.to_le_bytes().to_vec()),
            (GPIO, _) => match self.command(id, data) {
                Ok(a) => (OK, a),
                Err(e) => {
                    tracing::debug!(id, %e, "GPIO command refused");
                    (FAILED, Vec::new())
                }
            },
            // The I2C, SPI and analog parts of the adapter, which are not there.
            _ => (FAILED, Vec::new()),
        };
        let mut m = result.to_le_bytes().to_vec();
        m.extend(answer);
        pipes.send(IN, message(id, echo, handle, &m));
        Ok(true)
    }

    async fn event(&mut self, pipes: &mut Pipes) -> io::Result<()> {
        let fd = self.poll.get()?;
        let mut guard = fd.readable().await?;
        // SAFETY: zeros are a valid event, and the array and its length go together.
        let (n, ready) = unsafe {
            let mut e: [libc::epoll_event; 8] = std::mem::zeroed();
            (libc::epoll_wait(fd.as_raw_fd(), e.as_mut_ptr(), 8, 0), e)
        };
        if n <= 0 {
            guard.clear_ready();
            return Ok(());
        }
        for e in &ready[..n as usize] {
            let pin = e.u64 as u32;
            let Some(line) = self.lines.get(&pin) else {
                continue;
            };
            // `struct gpio_v2_line_event`: 48 bytes, the edge in the third word.
            let mut b = [0u8; 48 * 16];
            // SAFETY: a buffer of ours and its length.
            let n = unsafe { libc::read(line.fd.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) };
            for e in b[..n.max(0) as usize].as_chunks::<48>().0 {
                if pipes.queued(IN) > FULL {
                    break; // nobody reads
                }
                self.events = self.events.wrapping_add(1);
                let mut data = self.events.to_le_bytes().to_vec();
                data.push(1);
                data.extend((pin as u16).to_le_bytes());
                data.push((e[8] == 1).into());
                pipes.send(IN, message(CHANGED, 0, EVENTS, &data));
            }
        }
        Ok(())
    }
}
