//! The camera of a Raspberry Pi, as a USB webcam (UVC) that sends JPEG pictures.
//!
//! Those cameras are not on USB or on a bus that could be lent: they go through the
//! system's own image processor. `rpicam-vid` runs it, only while a program in the server
//! has the webcam open.

use std::io;
use std::process::Stdio;
use std::sync::OnceLock;

use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStdout};

use super::*;

const ID: (u16, u16) = (0x1d6b, 0x0102);
const CLASS: (u8, u8, u8) = (0xef, 2, 1);

const VIDEO: u8 = 1;
/// A payload, with its header. The size of the transfers that Linux does.
const PAYLOAD: u32 = 16 << 10;
/// More than any picture of these sizes takes.
const PICTURE: usize = 8 << 20;

const SIZES: [(u16, u16); 5] = [(1280, 720), (640, 480), (800, 600), (1920, 1080), (320, 240)];
const RATES: [u32; 3] = [30, 15, 5];
/// Units of 100 ns in a second.
const SECOND: u32 = 10_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Choice {
    /// From 1, in `SIZES`.
    size: u8,
    interval: u32,
}

const FIRST: Choice = Choice {
    size: 1,
    interval: SECOND / RATES[0],
};

struct Running {
    /// Killed when dropped.
    _child: Child,
    out: ChildStdout,
    data: Vec<u8>,
    jpeg: Jpeg,
}

pub struct Camera {
    program: &'static str,
    number: u8,
    name: String,
    probe: Choice,
    running: Option<Running>,
    /// The bit that tells one picture from the next.
    odd: bool,
}

fn program() -> Option<&'static str> {
    static FOUND: OnceLock<Option<&str>> = OnceLock::new();
    *FOUND.get_or_init(|| {
        ["/usr/bin/rpicam-vid", "/usr/bin/libcamera-vid"]
            .into_iter()
            .find(|p| std::path::Path::new(p).exists())
    })
}

/// The cameras in what `--list-cameras` prints: `0 : ov5647 [2592x1944 10-bit GBRG] (…)`.
fn parse(list: &str) -> Vec<(u8, String)> {
    list.lines()
        .filter_map(|l| {
            let (n, rest) = l.split_once(" : ")?;
            Some((n.trim().parse().ok()?, rest.split(" [").next()?.trim().to_owned()))
        })
        .collect()
}

/// Looking for them takes a second and starts the camera system: once.
fn cameras() -> &'static [(u8, String)] {
    static FOUND: OnceLock<Vec<(u8, String)>> = OnceLock::new();
    FOUND.get_or_init(|| {
        let Some(p) = program() else {
            return Vec::new();
        };
        let r = std::process::Command::new(p)
            .arg("--list-cameras")
            .stdin(Stdio::null())
            .output();
        r.map_or_else(
            |_| Vec::new(),
            |o| parse(&(String::from_utf8_lossy(&o.stdout) + String::from_utf8_lossy(&o.stderr))),
        )
    })
}

fn title(n: u8, model: &str) -> String {
    format!("Camera {n} ({model})")
}

pub fn list() -> Vec<Local> {
    cameras()
        .iter()
        .map(|(n, m)| local(format!("camera:{n}"), title(*n, m), ID, CLASS, Some("webcam")))
        .collect()
}

/// Finds where a JPEG picture ends, however its bytes arrive.
#[derive(Default)]
struct Jpeg {
    at: usize,
    /// In the compressed data, after the headers.
    scan: bool,
}

impl Jpeg {
    /// The length of the picture that `b` starts with, `None` if there is more to come.
    fn end(&mut self, b: &[u8]) -> io::Result<Option<usize>> {
        let bad = || io::Error::other("the camera sent something that is not a picture");
        if b.len() < 2 {
            return Ok(None);
        }
        if !b.starts_with(&[0xff, 0xd8]) {
            return Err(bad());
        }
        self.at = self.at.max(2);
        loop {
            let rest = &b[self.at..];
            if self.scan {
                let Some(i) = rest.iter().position(|x| *x == 0xff) else {
                    self.at = b.len();
                    return Ok(None);
                };
                self.at += i;
                match rest.get(i + 1) {
                    None => return Ok(None),
                    Some(0xd9) => return Ok(Some(self.at + 2)),
                    // An 0xff of the data, and marks that have nothing after them.
                    Some(0 | 0xd0..=0xd7) => self.at += 2,
                    Some(0xff) => self.at += 1,
                    Some(_) => self.scan = false,
                }
            } else {
                let [0xff, mark, high, low, ..] = *rest else {
                    return if rest.first().is_some_and(|x| *x != 0xff) { Err(bad()) } else { Ok(None) };
                };
                if mark == 0xd9 {
                    return Ok(Some(self.at + 2));
                }
                let next = self.at + 2 + usize::from(u16::from_be_bytes([high, low]));
                if next > b.len() {
                    return Ok(None);
                }
                self.at = next;
                self.scan = mark == 0xda;
            }
        }
    }
}

impl Camera {
    pub fn take(which: &str) -> io::Result<Self> {
        let program = program()
            .ok_or_else(|| io::Error::other("cameras of this computer need rpicam-vid (rpicam-apps)"))?;
        let number = if which.is_empty() { 0 } else { which.parse().map_err(io::Error::other)? };
        let (_, model) = cameras()
            .iter()
            .find(|c| c.0 == number)
            .ok_or_else(|| io::Error::other(format!("no camera {number}")))?;
        Ok(Self::with(program, number, title(number, model)))
    }

    fn with(program: &'static str, number: u8, name: String) -> Self {
        Self {
            program,
            number,
            name,
            probe: FIRST,
            running: None,
            odd: false,
        }
    }

    fn start(&mut self) -> io::Result<()> {
        // Before the new one: there is only one camera.
        self.running = None;
        let (width, height) = SIZES[usize::from(self.probe.size) - 1];
        let mut child = tokio::process::Command::new(self.program)
            .args(["--timeout", "0", "--nopreview", "--codec", "mjpeg", "--quality", "80"])
            .args(["--flush", "--output", "-"])
            .args(["--camera", &self.number.to_string()])
            .args(["--width", &width.to_string(), "--height", &height.to_string()])
            .args(["--framerate", &(SECOND / self.probe.interval).to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let out = child.stdout.take().expect("piped");
        self.running = Some(Running {
            _child: child,
            out,
            data: Vec::new(),
            jpeg: Jpeg::default(),
        });
        Ok(())
    }

    /// The structure in which size and rate are agreed on.
    fn terms(&self, c: Choice) -> Vec<u8> {
        let (w, h) = SIZES[usize::from(c.size) - 1];
        let mut t = vec![1, 0, 1, c.size];
        t.extend(c.interval.to_le_bytes());
        t.extend([0; 10]);
        t.extend((u32::from(w) * u32::from(h) * 2).to_le_bytes());
        t.extend(PAYLOAD.to_le_bytes());
        t.extend(48_000_000u32.to_le_bytes());
        t.extend([0, 1, 1, 0]);
        t
    }

    fn picture(&mut self, jpeg: &[u8], pipes: &mut Pipes) {
        // The server is behind: better to lose one than to be late from then on.
        if pipes.queued(VIDEO) > 0 {
            return;
        }
        self.odd = !self.odd;
        let mut parts = jpeg.chunks(PAYLOAD as usize - 2).peekable();
        while let Some(p) = parts.next() {
            let last = parts.peek().is_none();
            let mut m = Vec::with_capacity(2 + p.len());
            m.extend([2, 0x80 | u8::from(last) << 1 | u8::from(self.odd)]);
            m.extend(p);
            pipes.send(VIDEO, m);
        }
    }
}

/// What the server asks for, to the nearest there is.
fn choose(data: &[u8]) -> Option<Choice> {
    let size = *data.get(3)?;
    let interval = u32::from_le_bytes(data.get(4..8)?.try_into().ok()?);
    let rate = |r: &u32| (SECOND / *r).abs_diff(interval);
    Some(Choice {
        size: if (1..=SIZES.len() as u8).contains(&size) { size } else { 1 },
        interval: SECOND / RATES.into_iter().min_by_key(rate)?,
    })
}

impl Board for Camera {
    fn description(&self) -> Description {
        // The two interfaces are one function.
        let mut body = vec![8, 11, 0, 2, 0x0e, 3, 0, 0];
        body.extend([9, 4, 0, 0, 0, 0x0e, 1, 0, 0]);
        body.extend([13, 0x24, 1, 0x10, 1, 40, 0]);
        body.extend(48_000_000u32.to_le_bytes());
        body.extend([1, 1]);
        // From the camera (1) to USB (2).
        body.extend([18, 0x24, 2, 1, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0]);
        body.extend([9, 0x24, 3, 2, 1, 1, 0, 1, 0]);

        body.extend([9, 4, 1, 0, 1, 0x0e, 2, 0, 0]);
        let mut formats = vec![11, 0x24, 6, 1, SIZES.len() as u8, 1, 1, 0, 0, 0, 0];
        for (i, (w, h)) in SIZES.into_iter().enumerate() {
            let pixels = u32::from(w) * u32::from(h);
            formats.extend([26 + 4 * RATES.len() as u8, 0x24, 7, i as u8 + 1, 0]);
            formats.extend(w.to_le_bytes());
            formats.extend(h.to_le_bytes());
            for v in [
                pixels * RATES[2],
                pixels * 4 * RATES[0] / 2,
                pixels * 2,
                SECOND / RATES[0],
            ] {
                formats.extend(v.to_le_bytes());
            }
            formats.push(RATES.len() as u8);
            formats.extend(RATES.iter().flat_map(|r| (SECOND / r).to_le_bytes()));
        }
        formats.extend([6, 0x24, 13, 1, 1, 4]);
        let [low, high] = (14 + formats.len() as u16).to_le_bytes();
        body.extend([14, 0x24, 1, 1, low, high, 0x81, 0, 2, 0, 0, 0, 1, 0]);
        body.extend(formats);
        body.extend(endpoint(0x81, BULK, 512, 0));
        Description {
            speed: SPEED_HIGH,
            vendor: ID.0,
            product: ID.1,
            version: 0x0100,
            class: CLASS,
            interfaces: 2,
            body,
            name: self.name.clone(),
        }
    }

    fn control(&mut self, setup: [u8; 8], data: &[u8], pipes: &mut Pipes) -> Option<Vec<u8>> {
        let [kind, request, _, what, interface, ..] = setup;
        // Agreeing on a picture (1) and starting with it (2).
        if interface != 1 || !matches!(what, 1 | 2) {
            return None;
        }
        match (kind, request) {
            (0x21, 0x01) => {
                self.probe = choose(data)?;
                if what == 2 {
                    pipes.clear(VIDEO);
                    if let Err(e) = self.start() {
                        tracing::warn!(%e, "The camera does not start");
                        return None;
                    }
                }
                Some(Vec::new())
            }
            (0xa1, 0x81) => Some(self.terms(self.probe)),
            (0xa1, 0x82) => Some(self.terms(Choice {
                interval: SECOND / RATES[0],
                ..self.probe
            })),
            (0xa1, 0x83) => Some(self.terms(Choice {
                interval: SECOND / RATES[2],
                ..self.probe
            })),
            (0xa1, 0x87) => Some(self.terms(FIRST)),
            (0xa1, 0x85) => Some(vec![34, 0]),
            (0xa1, 0x86) => Some(vec![3]),
            _ => None,
        }
    }

    fn write(&mut self, _: u8, _: &[u8], _: &mut Pipes) -> io::Result<bool> {
        Ok(true)
    }

    async fn event(&mut self, pipes: &mut Pipes) -> io::Result<()> {
        let Some(r) = &mut self.running else {
            return std::future::pending().await;
        };
        r.data.reserve(64 << 10);
        // Loses nothing if it is dropped before it is done.
        if r.out.read_buf(&mut r.data).await? == 0 {
            // Somebody else has it, or it failed: the webcam stays, without a picture.
            tracing::warn!("The camera stopped: is another program using it?");
            self.running = None;
            return Ok(());
        }
        while let Some(r) = &mut self.running {
            match r.jpeg.end(&r.data) {
                Ok(Some(n)) => {
                    let rest = r.data.split_off(n);
                    let picture = std::mem::replace(&mut r.data, rest);
                    r.jpeg = Jpeg::default();
                    self.picture(&picture, pipes);
                }
                Ok(None) if r.data.len() < PICTURE => break,
                Ok(None) => return Err(io::Error::other("a picture that does not end")),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// How a webcam like this one is told that nobody is looking.
    fn reset(&mut self, endpoint: u8, pipes: &mut Pipes) {
        if endpoint == 0x81 {
            self.running = None;
            pipes.clear(VIDEO);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_cameras() {
        let l = "Available cameras\n-----\n0 : ov5647 [2592x1944 10-bit GBRG] (/base/soc)\n    \
                 Modes: 'SGBRG10_CSI2P' : 640x480 [62.50 fps - (16, 0)/2560x1920 crop]\n";
        assert_eq!(parse(l), [(0, "ov5647".to_owned())]);
    }

    #[test]
    fn pictures_from_a_stream() {
        // A header whose data has an end mark in it, and data with an 0xff and a restart.
        let one = [
            0xff, 0xd8, 0xff, 0xe0, 0, 4, 0xff, 0xd9, 0xff, 0xda, 0, 3, 1, 7, 0xff, 0, 9, 0xff,
            0xd3, 8, 0xff, 0xd9,
        ];
        let stream = [&one[..], &one[..]].concat();
        let mut j = Jpeg::default();
        // Byte by byte, as it might come.
        for n in 0..one.len() {
            assert_eq!(j.end(&stream[..n]).unwrap(), None, "{n}");
        }
        assert_eq!(j.end(&stream).unwrap(), Some(one.len()));
        assert!(Jpeg::default().end(b"no picture").is_err());
    }

    #[test]
    fn terms_agreed_on() {
        let c = Camera::with("", 0, "x".into());
        let mut asked = c.terms(FIRST);
        assert_eq!(asked.len(), 34);
        assert_eq!(choose(&asked), Some(FIRST));
        asked[3] = 99;
        asked[4..8].copy_from_slice(&(SECOND / 12).to_le_bytes());
        let got = choose(&asked).unwrap();
        assert_eq!((got.size, got.interval), (1, SECOND / 15));
        assert_eq!(choose(&asked[..6]), None);
        assert_eq!(c.description().info().interfaces.len(), 2);
    }

    #[test]
    fn late_pictures_are_dropped() {
        let mut c = Camera::with("", 0, "x".into());
        let mut p = Pipes::default();
        c.picture(&[1; 40_000], &mut p);
        c.picture(&[2; 40_000], &mut p);
        let sent = &p.ready[&VIDEO];
        assert_eq!(sent.iter().map(|m| m.0[1] & 2 != 0).collect::<Vec<_>>(), [false, false, true]);
        assert_eq!(p.queued(VIDEO), 40_006);
    }
}
