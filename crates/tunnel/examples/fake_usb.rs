//! A made-up USB device to try sharing without hardware (Linux, root): a small disk, and an
//! interface with an isochronous endpoint.
//!
//! - `fake_usb disk`: plugs it into this system until Enter or the end of its input; the
//!   disk's contents are in memory.
//! - `fake_usb iso 1-1`: reads the isochronous endpoint of the device plugged in there and
//!   checks what comes; with `alternate`, that of the interface's other setting.
//! - `fake_usb share gpio:0`: plugs that part of this computer into this same system, as a
//!   USB device, or a USB device again (`share 1-2`), as if it were a client's, until Enter or the end of its input. `fake_usb list` says which there are.
//! - `fake_usb daemon 1000`: attaches devices for that user's hosts, as `glidedesk-host
//!   daemon --usb` does.

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["disk"] => linux::disk().await,
        ["iso", bus_id] => linux::iso(bus_id, 4).await,
        ["iso", bus_id, "alternate"] => linux::iso(bus_id, 3).await,
        ["list"] => {
            for d in glidedesk_tunnel::usb::list().await? {
                println!("{}  {}  ({})", d.bus_id, d.name, d.kind);
            }
            Ok(())
        }
        ["share", id] => linux::share(id).await,
        ["daemon", uid] => {
            let uid: u32 = uid.parse().map_err(std::io::Error::other)?;
            glidedesk_tunnel::usb::vhci::serve_hosts(move |u| u == uid).await
        }
        _ => {
            eprintln!("fake_usb disk | list | share ID | iso BUS-PORT [alternate] | daemon UID");
            std::process::exit(2);
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::io;

    use glidedesk_tunnel::usb::ip::{Command, Done, Packet, Reply, Submit};
    use glidedesk_tunnel::usb::{ip, usbfs, vhci};
    use tokio::io::AsyncReadExt;

    const BLOCK: usize = 512;
    const BLOCKS: usize = 16 << 11; // 16 MB
    const ISO_PACKET: usize = 192;

    const DEVICE: [u8; 18] = [
        18, 1, 0, 2, 0, 0, 0, 64, 0x09, 0x12, 0x01, 0x00, 0, 1, 1, 2, 3, 1,
    ];
    const CONFIGURATION: [u8; 64] = [
        9, 2, 64, 0, 2, 1, 0, 0x80, 50, // two interfaces
        9, 4, 0, 0, 2, 8, 6, 0x50, 0, // mass storage, SCSI, bulk only
        7, 5, 0x81, 2, 0, 2, 0, //
        7, 5, 0x02, 2, 0, 2, 0, //
        9, 4, 1, 0, 1, 0xff, 0, 0, 0, //
        7, 5, 0x84, 1, ISO_PACKET as u8, 0, 1, //
        9, 4, 1, 1, 1, 0xff, 0, 0, 0, //
        7, 5, 0x83, 1, ISO_PACKET as u8, 0, 1,
    ];

    fn string(i: u8) -> Vec<u8> {
        let s = match i {
            0 => return vec![4, 3, 9, 4],
            1 => "glidedesk",
            2 => "Fake disk",
            _ => "0123456789AB",
        };
        let mut b = vec![0, 3];
        b.extend(s.encode_utf16().flat_map(u16::to_le_bytes));
        b[0] = b.len() as u8;
        b
    }

    struct Disk {
        data: Vec<u8>,
        /// What the next reads get.
        out: Vec<u8>,
        /// Where the next writes go, and how much is left.
        write: Option<(usize, usize)>,
        tag: [u8; 4],
        frame: u32,
    }

    impl Disk {
        fn command(&mut self, cbw: &[u8]) {
            self.tag.copy_from_slice(&cbw[4..8]);
            let length = u32::from_le_bytes(cbw[8..12].try_into().unwrap()) as usize;
            let c = &cbw[15..];
            let at = u32::from_be_bytes(c[2..6].try_into().unwrap()) as usize * BLOCK;
            let bytes = usize::from(u16::from_be_bytes([c[7], c[8]])) * BLOCK;
            self.out.clear();
            let mut status = 0;
            match c[0] {
                0x00 | 0x35 | 0x1b | 0x1e => {}
                0x03 => self.out = vec![0x70, 0, 5, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0x20, 0, 0, 0, 0, 0],
                0x12 => {
                    self.out = vec![0, 0x80, 4, 2, 31, 0, 0, 0];
                    self.out.extend(b"glidedskFake disk       1.0 ");
                }
                0x1a => self.out = vec![3, 0, 0, 0],
                0x25 => {
                    self.out.extend((BLOCKS as u32 - 1).to_be_bytes());
                    self.out.extend((BLOCK as u32).to_be_bytes());
                }
                0x28 => self.out.extend(&self.data[at..at + bytes]),
                0x2a => {
                    self.write = Some((at, bytes));
                    return;
                }
                _ => status = 1,
            }
            self.out.truncate(length);
            // Padded, so that no stall is needed for short answers.
            if status == 0 {
                self.out.resize(length, 0);
            }
            self.status(status);
        }

        fn status(&mut self, status: u8) {
            self.out.extend(b"USBS");
            self.out.extend(self.tag);
            self.out.extend([0, 0, 0, 0, status]);
        }

        fn control(&self, s: &Submit) -> Result<Vec<u8>, i32> {
            Ok(match (s.setup[0], s.setup[1], s.setup[3]) {
                (0x80, 6, 1) => DEVICE.to_vec(),
                (0x80, 6, 2) => CONFIGURATION.to_vec(),
                (0x80, 6, 3) => string(s.setup[2]),
                (0x80, 8, _) => vec![1],
                (0x80, 0, _) => vec![0, 0],
                (0xa1, 0xfe, _) => vec![0], // GET_MAX_LUN
                (0x00 | 0x01, 9 | 11, _) => vec![],
                (0x21, 0xff, _) | (0x02, 1, _) | (0x23, ..) => vec![],
                _ => return Err(-libc::EPIPE),
            })
        }

        fn submit(&mut self, s: Submit) -> Done {
            let mut d = Done {
                seq: s.seq,
                ..Default::default()
            };
            match (s.endpoint, s.input) {
                (0, _) => match self.control(&s) {
                    Ok(b) if s.input => d.data = b,
                    Ok(_) => d.actual = s.length,
                    Err(e) => d.status = e,
                },
                (1, true) => {
                    // The data and its status are transfers apart: cut before the status.
                    let status_at = self.out.len().saturating_sub(13);
                    let n = match status_at {
                        0 => self.out.len(),
                        n => n,
                    };
                    d.data = self.out.drain(..n.min(s.length as usize)).collect();
                }
                (2, false) => {
                    d.actual = s.length;
                    match self.write {
                        Some((at, left)) => {
                            self.data[at..at + s.data.len()].copy_from_slice(&s.data);
                            let left = left - s.data.len();
                            self.write = (left > 0).then_some((at + s.data.len(), left));
                            if left == 0 {
                                self.status(0);
                            }
                        }
                        None => self.command(&s.data),
                    }
                }
                (3 | 4, true) => {
                    d.packets = s.packets.clone();
                    for p in &mut d.packets {
                        // Of different sizes, and some empty, as real ones.
                        p.actual = (self.frame * 8) % (ISO_PACKET as u32 + 1);
                        d.data.extend((0..p.actual).map(|_| self.frame as u8));
                        self.frame += 1;
                    }
                }
                _ => d.status = -libc::EPIPE,
            }
            if s.input {
                d.data.truncate(s.length as usize);
                d.actual = d.data.len() as u32;
            }
            d
        }
    }

    pub async fn disk() -> io::Result<()> {
        let system = vhci::attach(3).await?;
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        // Through the same checks as a client's device.
        tokio::spawn(ip::relay(system, theirs));
        let (mut rd, mut wr) = tokio::io::split(ours);
        let mut disk = Disk {
            data: vec![0; BLOCKS * BLOCK],
            out: Vec::new(),
            write: None,
            tag: [0; 4],
            frame: 0,
        };
        println!("plugged in");
        let serve = async {
            while let Some(c) = ip::read_command(&mut rd).await? {
                let r = match c {
                    Command::Submit(s) => Reply::Done(disk.submit(s)),
                    Command::Unlink { seq, .. } => Reply::Unlinked { seq, status: 0 },
                };
                ip::write_reply(&mut wr, &r).await?;
            }
            Ok(())
        };
        let mut stdin = tokio::io::stdin();
        tokio::select! {
            r = serve => r,
            _ = stdin.read_u8() => Ok(()),
        }
    }

    pub async fn share(id: &str) -> io::Result<()> {
        use glidedesk_tunnel::usb::{board, list, open, parse_id};
        let id = parse_id(id).map_err(io::Error::other)?;
        let found = list().await?.into_iter().find(|d| d.is(&id) && !d.board());
        let (usb, part) = match found {
            Some(d) => (Some(open(&d)?), None),
            None => (None, Some(board::take(&id)?)),
        };
        let info = match (&usb, &part) {
            (Some(d), _) => d.info.clone(),
            (_, Some(d)) => d.info(),
            _ => unreachable!(),
        };
        let system = vhci::attach(info.speed).await?;
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        tokio::spawn(ip::relay(system, theirs));
        println!("plugged in: {}", info.name);
        let (stop, stopped) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let _ = tokio::io::stdin().read_u8().await;
            drop(stop);
        });
        let r = match (usb, part) {
            (Some(d), _) => usbfs::serve(d, ours, stopped).await,
            (_, Some(d)) => d.serve(ours, stopped).await,
            _ => unreachable!(),
        };
        // Unplugged: the read of the input would keep the program waiting.
        std::process::exit(match r {
            Ok(()) => 0,
            Err(e) => {
                println!("{e}");
                1
            }
        })
    }

    pub async fn iso(bus_id: &str, endpoint: u8) -> io::Result<()> {
        let number = |f: &str| {
            std::fs::read_to_string(format!("/sys/bus/usb/devices/{bus_id}/{f}"))
                .map(|s| s.trim().parse::<u32>().unwrap())
        };
        let node = format!("/dev/bus/usb/{:03}/{:03}", number("busnum")?, number("devnum")?);
        let file = std::fs::OpenOptions::new().read(true).write(true).open(node)?;
        let device = usbfs::Device::take(file.into(), "test")?;
        let (mut ours, theirs) = tokio::io::duplex(1 << 20);
        let (_stop, stopped) = tokio::sync::oneshot::channel();
        tokio::spawn(usbfs::serve(device, theirs, stopped));
        let on = Submit {
            seq: 1,
            // SET_INTERFACE: endpoint 3 is in the second setting.
            setup: match endpoint {
                3 => [1, 11, 1, 0, 1, 0, 0, 0],
                _ => [0x80, 0, 0, 0, 0, 0, 0, 0],
            },
            ..Default::default()
        };
        ip::write_command(&mut ours, 0, &Command::Submit(on)).await?;
        let packets: Vec<Packet> = (0..32)
            .map(|i| Packet {
                offset: i * ISO_PACKET as u32,
                length: ISO_PACKET as u32,
                ..Default::default()
            })
            .collect();
        for seq in 2..34 {
            let s = Submit {
                seq,
                input: true,
                endpoint,
                flags: 2,
                length: (packets.len() * ISO_PACKET) as u32,
                interval: 1,
                packets: packets.clone(),
                ..Default::default()
            };
            ip::write_command(&mut ours, 0, &Command::Submit(s)).await?;
        }
        // Replies as the kernel would read them.
        let (mut frame, mut count) = (None, 0);
        for n in 1..34 {
            let mut h = [0u8; 48];
            ours.read_exact(&mut h).await?;
            let word = |i: usize| u32::from_be_bytes(h[i * 4..i * 4 + 4].try_into().unwrap());
            assert_eq!((word(0), word(5)), (3, 0), "reply {n}: {h:?}");
            if word(1) == 1 {
                continue;
            }
            let mut data = vec![0; word(6) as usize];
            ours.read_exact(&mut data).await?;
            let mut at = 0;
            for _ in 0..word(8) {
                let mut p = [0u8; 16];
                ours.read_exact(&mut p).await?;
                let actual = u32::from_be_bytes(p[8..12].try_into().unwrap());
                let got = &data[at..at + actual as usize];
                // Another reader may have been there before: starts where the first one is.
                let f = frame.unwrap_or(match got {
                    [] => 0,
                    b => u32::from(b[0]),
                });
                assert!(got.iter().all(|&b| b == f as u8), "packet {f}");
                count += 1;
                at += actual as usize;
                frame = Some(f + 1);
            }
        }
        println!("{count} isochronous packets, all as sent");
        Ok(())
    }
}
