//! An I2C bus, as the adapter of the i2c-tiny-usb project, for which Linux has a driver: in
//! the server it is one more `/dev/i2c-N`, with the chips that are on it here.

use std::io;
use std::os::fd::OwnedFd;

use super::*;

const ID: (u16, u16) = (0x0403, 0xc631);
const CLASS: (u8, u8, u8) = (0xff, 0, 0);

const I2C_FUNCS: u32 = 0x0705;
const I2C_RDWR: u32 = 0x0707;
/// Plain transfers, 10-bit addresses and the SMBus ones made of them, except those in which
/// the chip says how much to read.
const FUNCTIONS: libc::c_ulong = 0x0eff_000b;
const READ: u16 = 1;
const TEN_BITS: u16 = 0x10;
/// Of `I2C_RDWR`.
const MESSAGES: usize = 42;
const BYTES: usize = 8192;

const BEGIN: u8 = 1;
const END: u8 = 2;

const ACK: u8 = 1;
const NAK: u8 = 2;

#[repr(C)]
struct Raw {
    address: u16,
    flags: u16,
    length: u16,
    data: *mut u8,
}

#[repr(C)]
struct Transaction {
    messages: *mut Raw,
    count: u32,
}

struct Message {
    address: u16,
    flags: u16,
    data: Vec<u8>,
}

pub struct I2c {
    fd: OwnedFd,
    name: String,
    /// Of a transaction that goes on: they go to the bus together, or there would be a stop
    /// between writing a register's number and reading it.
    messages: Vec<Message>,
    status: u8,
}

fn number(which: &str) -> &str {
    which.trim_start_matches("/dev/").trim_start_matches("i2c-")
}

fn title(n: &str) -> String {
    match text(format!("/sys/class/i2c-dev/i2c-{n}/name")) {
        Some(t) => format!("I2C bus {n} ({t})"),
        None => format!("I2C bus {n}"),
    }
}

pub fn list() -> Vec<Local> {
    names("/dev", "i2c-")
        .iter()
        .map(|n| number(n))
        .map(|n| local(format!("i2c:{n}"), title(n), ID, CLASS, Some("I2C bus")))
        .collect()
}

impl I2c {
    pub fn take(which: &str) -> io::Result<Self> {
        let n = number(which);
        let fd = open(
            &format!("/dev/i2c-{n}"),
            "is the bus enabled? (raspi-config, Interface Options, I2C; or modprobe i2c-dev)",
        )?;
        let mut f: libc::c_ulong = 0;
        ioctl(&fd, I2C_FUNCS, &mut f)?;
        if f & 1 == 0 {
            // Those of a PC's own chips, and best left alone.
            return Err(io::Error::other(format!("{} only does SMBus", title(n))));
        }
        Ok(Self {
            fd,
            name: title(n),
            messages: Vec::new(),
            status: 0,
        })
    }

    /// Does the messages kept, and leaves the result in `status`.
    fn run(&mut self) -> Vec<u8> {
        let mut messages = std::mem::take(&mut self.messages);
        let mut raw: Vec<Raw> = messages
            .iter_mut()
            .map(|m| Raw {
                address: m.address,
                flags: m.flags,
                length: m.data.len() as u16,
                data: m.data.as_mut_ptr(),
            })
            .collect();
        let mut t = Transaction {
            messages: raw.as_mut_ptr(),
            count: raw.len() as u32,
        };
        // Blocks as long as the bus takes, on the thread of this device alone.
        self.status = match ioctl(&self.fd, I2C_RDWR, &mut t) {
            Ok(_) => ACK,
            Err(_) => NAK,
        };
        messages.pop().map(|m| m.data).unwrap_or_default()
    }

    fn message(&mut self, step: u8, m: Message) -> Option<Vec<u8>> {
        if step & BEGIN != 0 {
            self.messages.clear();
        }
        if self.messages.len() >= MESSAGES || m.data.len() > BYTES {
            return None;
        }
        let read = m.flags & READ != 0;
        self.messages.push(m);
        // What is read has to be answered now.
        if step & END != 0 || read {
            let data = self.run();
            Some(if read { data } else { Vec::new() })
        } else {
            self.status = ACK;
            Some(Vec::new())
        }
    }
}

impl Board for I2c {
    fn description(&self) -> Description {
        Description {
            speed: SPEED_FULL,
            vendor: ID.0,
            product: ID.1,
            version: 0x0205,
            class: CLASS,
            interfaces: 1,
            body: vec![9, 4, 0, 0, 0, 0xff, 0, 0, 0],
            name: self.name.clone(),
        }
    }

    fn control(&mut self, setup: [u8; 8], data: &[u8], _: &mut Pipes) -> Option<Vec<u8>> {
        let [kind, request, ..] = setup;
        let word = |i: usize| u16::from_le_bytes([setup[i], setup[i + 1]]);
        if kind & 0x60 != 0x40 {
            return None;
        }
        let input = kind & 0x80 != 0;
        match request {
            0 if input => Some(setup[2..4].to_vec()),
            1 if input => {
                let mut f: libc::c_ulong = 0;
                ioctl(&self.fd, I2C_FUNCS, &mut f).ok()?;
                Some(((f & FUNCTIONS) as u32).to_le_bytes().to_vec())
            }
            // The speed is that of the bus here.
            2 => Some(Vec::new()),
            3 if input => Some(vec![self.status]),
            4..=7 => {
                let flags = word(2) & TEN_BITS;
                let m = Message {
                    address: word(4),
                    flags: if input { flags | READ } else { flags },
                    data: if input {
                        vec![0; usize::from(word(6))]
                    } else {
                        data.to_vec()
                    },
                };
                self.message(request & 3, m)
            }
            _ => None,
        }
    }

    fn write(&mut self, _: u8, _: &[u8], _: &mut Pipes) -> io::Result<bool> {
        Ok(true)
    }

    async fn event(&mut self, _: &mut Pipes) -> io::Result<()> {
        std::future::pending().await
    }
}
