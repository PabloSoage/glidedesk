//! A serial port of the board (the TX and RX pins of a Raspberry Pi), as a USB modem of the
//! standard class (CDC ACM): `/dev/ttyACM0` in Linux, a COM port in Windows. Speed, parity
//! and control lines are those that the program in the server sets.

use std::io;
use std::os::fd::AsRawFd;

use super::*;

const DATA: u8 = 1;
const NOTICES: u8 = 3;

/// The Linux Foundation's, for composite devices.
const ID: (u16, u16) = (0x1d6b, 0x0104);
const CLASS: (u8, u8, u8) = (2, 0, 0);

const TCGETS2: u32 = 0x802c_542a;
const TCSETS2: u32 = 0x402c_542b;
const BOTHER: u32 = 0o10000;
const CBAUD: u32 = 0o10017;

/// Written by the server and not yet sent.
const MOST: usize = 16 << 10;

/// `struct termios2`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Termios {
    input: u32,
    output: u32,
    control: u32,
    local: u32,
    line: u8,
    characters: [u8; 19],
    speed_in: u32,
    speed_out: u32,
}

pub struct Serial {
    fd: Watched,
    path: String,
    before: Termios,
    /// Speed, stop bits, parity and data bits, as USB has them.
    coding: [u8; 7],
    out: Vec<u8>,
    lines: u8,
    look: tokio::time::Instant,
}

/// The settings for a speed and format, over the ones that were there.
fn settings(before: &Termios, coding: [u8; 7]) -> Option<Termios> {
    let speed = u32::from_le_bytes(coding[..4].try_into().expect("four bytes"));
    let mut t = *before;
    // No translations, no echo, no signals: bytes as they are.
    (t.input, t.output, t.local) = (0, 0, 0);
    t.control &= !(CBAUD | CBAUD << 16 | libc::CSIZE | libc::CSTOPB | libc::PARENB | libc::PARODD);
    t.control &= !(libc::CMSPAR | libc::CRTSCTS);
    t.control |= BOTHER | libc::CREAD | libc::CLOCAL;
    t.control |= match coding[4] {
        0 => 0,
        1 | 2 => libc::CSTOPB,
        _ => return None,
    };
    t.control |= match coding[5] {
        0 => 0,
        1 => libc::PARENB | libc::PARODD,
        2 => libc::PARENB,
        3 => libc::PARENB | libc::PARODD | libc::CMSPAR,
        4 => libc::PARENB | libc::CMSPAR,
        _ => return None,
    };
    t.control |= match coding[6] {
        5 => libc::CS5,
        6 => libc::CS6,
        7 => libc::CS7,
        8 => libc::CS8,
        _ => return None,
    };
    t.characters[libc::VMIN] = 1;
    t.characters[libc::VTIME] = 0;
    // 0 hangs up.
    (t.speed_in, t.speed_out) = (speed.max(1), speed.max(1));
    Some(t)
}

pub fn list() -> Vec<Local> {
    let console = text("/sys/class/tty/console/active").unwrap_or_default();
    let mut l = Vec::new();
    for prefix in ["ttyAMA", "ttyS", "ttyTHS", "ttymxc", "ttySAC"] {
        for n in names("/sys/class/tty", prefix) {
            // PCs list ports that are not there; those have no type. Those with a device on
            // them (the Bluetooth of a Raspberry Pi) have no file.
            let real = text(format!("/sys/class/tty/{n}/type")).is_none_or(|t| t != "0");
            let path = format!("/dev/{n}");
            if real
                && std::path::Path::new(&path).exists()
                && !console.split(' ').any(|c| c == n)
            {
                let name = format!("Serial port {path}");
                l.push(local(format!("serial:{path}"), name, ID, CLASS, Some("serial port")));
            }
        }
    }
    l
}

impl Serial {
    pub fn take(path: &str) -> io::Result<Self> {
        let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.into());
        let name = real.file_name().unwrap_or_default().to_string_lossy();
        let console = text("/sys/class/tty/console/active").unwrap_or_default();
        if console.split(' ').any(|c| c == name) {
            return Err(io::Error::other(format!(
                "{path} is the console of this system: free it first \
                 (raspi-config, Interface Options, Serial Port)"
            )));
        }
        let fd = open(path, "is the port enabled? (raspi-config, Interface Options, Serial Port)")?;
        let mut before = Termios::default();
        ioctl(&fd, TCGETS2, &mut before)
            .map_err(|_| io::Error::other(format!("{path} is not a serial port")))?;
        // What programs that use serial ports agree on.
        // SAFETY: plain arguments.
        if unsafe { libc::flock(fd.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } < 0 {
            return Err(io::Error::other(format!("{path} is in use")));
        }
        let _ = ioctl_value(&fd, libc::TIOCEXCL as u32, 0);
        let mut s = Self {
            fd: Watched::new(fd),
            path: path.to_owned(),
            before,
            coding: [0; 7],
            out: Vec::new(),
            lines: 0,
            look: tokio::time::Instant::now(),
        };
        let [a, b, c, d] = 115_200u32.to_le_bytes();
        s.set([a, b, c, d, 0, 0, 8])?;
        Ok(s)
    }

    fn set(&mut self, coding: [u8; 7]) -> io::Result<()> {
        let mut t = settings(&self.before, coding).ok_or(io::ErrorKind::InvalidInput)?;
        ioctl(&self.fd, TCSETS2, &mut t)?;
        self.coding = coding;
        Ok(())
    }

    /// Sends what fits.
    fn flush(&mut self) -> io::Result<()> {
        while !self.out.is_empty() {
            let Some(n) = self.fd.write(&self.out)? else {
                break;
            };
            self.out.drain(..n);
        }
        Ok(())
    }

    /// The lines of the other end, in the bits of the USB class.
    fn status(&self) -> Option<u8> {
        let mut m = 0i32;
        ioctl(&self.fd, libc::TIOCMGET as u32, &mut m).ok()?;
        let bit = |line, b| if m & line != 0 { b } else { 0 };
        Some(bit(libc::TIOCM_CAR, 1) | bit(libc::TIOCM_DSR, 2) | bit(libc::TIOCM_RNG, 8))
    }
}

impl Drop for Serial {
    fn drop(&mut self) {
        let mut t = self.before;
        let _ = ioctl(&self.fd, TCSETS2, &mut t);
        let _ = ioctl_value(&self.fd, libc::TIOCNXCL as u32, 0);
    }
}

impl Board for Serial {
    fn description(&self) -> Description {
        // Protocol 0: ModemManager leaves alone what does not say it takes AT commands.
        let mut body = vec![9, 4, 0, 0, 1, 2, 2, 0, 0];
        body.extend([5, 0x24, 0, 0x10, 1]);
        body.extend([5, 0x24, 1, 0, 1]);
        body.extend([4, 0x24, 2, 6]); // speed, lines and break
        body.extend([5, 0x24, 6, 0, 1]);
        body.extend(endpoint(0x83, INTERRUPT, 16, 9));
        body.extend([9, 4, 1, 0, 2, 10, 0, 0, 0]);
        body.extend(endpoint(0x81, BULK, 512, 0));
        body.extend(endpoint(0x02, BULK, 512, 0));
        Description {
            speed: SPEED_HIGH,
            vendor: ID.0,
            product: ID.1,
            version: 0x0100,
            class: CLASS,
            interfaces: 2,
            body,
            name: format!("Serial port {}", self.path),
        }
    }

    fn control(&mut self, setup: [u8; 8], data: &[u8], _: &mut Pipes) -> Option<Vec<u8>> {
        let value = u16::from_le_bytes([setup[2], setup[3]]);
        match (setup[0], setup[1]) {
            // SET_LINE_CODING, GET_LINE_CODING
            (0x21, 0x20) => self.set(data.try_into().ok()?).ok().map(|()| Vec::new()),
            (0xa1, 0x21) => Some(self.coding.to_vec()),
            // SET_CONTROL_LINE_STATE. Ports of three wires have none, and that is fine.
            (0x21, 0x22) => {
                for (line, on) in [(libc::TIOCM_DTR, value & 1), (libc::TIOCM_RTS, value & 2)] {
                    let code = if on != 0 { libc::TIOCMBIS } else { libc::TIOCMBIC };
                    let mut line = line;
                    let _ = ioctl(&self.fd, code as u32, &mut line);
                }
                Some(Vec::new())
            }
            // SEND_BREAK: 0 ends it. A timed one is as long as the server says next.
            (0x21, 0x23) => {
                let code = if value == 0 { libc::TIOCCBRK } else { libc::TIOCSBRK };
                let _ = ioctl_value(&self.fd, code as u32, 0);
                Some(Vec::new())
            }
            _ => None,
        }
    }

    fn write(&mut self, endpoint: u8, data: &[u8], _: &mut Pipes) -> io::Result<bool> {
        if endpoint != 2 {
            return Ok(true);
        }
        self.flush()?;
        if !self.out.is_empty() && self.out.len() + data.len() > MOST {
            return Ok(false);
        }
        self.out.extend(data);
        self.flush()?;
        Ok(true)
    }

    async fn event(&mut self, pipes: &mut Pipes) -> io::Result<()> {
        /// How often the lines of the other end are looked at.
        const LOOK: std::time::Duration = std::time::Duration::from_millis(50);
        let pending = !self.out.is_empty();
        let look = self.look;
        let fd = self.fd.get()?;
        enum What {
            Read,
            Write,
            Look,
        }
        // What is ready stays so until reading or writing says otherwise.
        let what = tokio::select! {
            r = fd.readable() => {
                r?.retain_ready();
                What::Read
            }
            r = fd.writable(), if pending => {
                r?.retain_ready();
                What::Write
            }
            () = tokio::time::sleep_until(look) => What::Look,
        };
        match what {
            What::Read => {
                let mut b = vec![0u8; 4096];
                match self.fd.read(&mut b)? {
                    None => self.fd.get()?.readable().await?.clear_ready(),
                    Some(0) => return Err(io::Error::other("the port is gone")),
                    // Nobody reads: lost, as in any serial port.
                    Some(_) if pipes.queued(DATA) > FULL => {}
                    Some(n) => {
                        b.truncate(n);
                        pipes.send(DATA, b);
                    }
                }
            }
            What::Write => {
                self.flush()?;
                if !self.out.is_empty() {
                    self.fd.get()?.writable().await?.clear_ready();
                }
            }
            What::Look => {
                self.look = tokio::time::Instant::now() + LOOK;
                if let Some(s) = self.status()
                    && s != self.lines
                {
                    self.lines = s;
                    pipes.clear(NOTICES);
                    pipes.send(NOTICES, vec![0xa1, 0x20, 0, 0, 0, 0, 2, 0, s, 0]);
                }
            }
        }
        Ok(())
    }

    fn reset(&mut self, endpoint: u8, pipes: &mut Pipes) {
        if endpoint == 0x81 {
            pipes.clear(DATA);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        let coding = |speed: u32, stop, parity, bits| {
            let s = speed.to_le_bytes();
            [s[0], s[1], s[2], s[3], stop, parity, bits]
        };
        let t = settings(&Termios::default(), coding(250_000, 2, 2, 7)).unwrap();
        assert_eq!((t.speed_in, t.speed_out), (250_000, 250_000));
        assert_eq!(t.control & libc::CSIZE, libc::CS7);
        assert_ne!(t.control & libc::CSTOPB, 0);
        assert_eq!(t.control & (libc::PARENB | libc::PARODD), libc::PARENB);
        assert!(settings(&t, coding(9600, 0, 5, 8)).is_none());
        assert!(settings(&t, coding(9600, 0, 0, 16)).is_none());
        assert_eq!(size_of::<Termios>(), 44);
    }
}
