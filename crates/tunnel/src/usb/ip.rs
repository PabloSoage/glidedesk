//! The part of USB/IP (Documentation/usb/usbip_protocol.rst of the Linux kernel) that runs
//! once a device is imported: transfers, their results, and their cancellation. Everything
//! is big-endian, after a 48-byte header.
//!
//! [`relay`] stands between the server's kernel and the client, and passes on only results
//! that fit the transfer they answer: the kernel's own parser trusts them more than one
//! should trust what comes from a network.

use std::collections::HashMap;
use std::io;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};

/// Largest transfer accepted. usbfs itself allows 16 MB in all.
pub const MAX_TRANSFER: u32 = 16 << 20;
/// Packets of an isochronous transfer (`USBIP_MAX_ISO_PACKETS`).
const MAX_PACKETS: u32 = 1024;

const HEADER: usize = 48;
const PACKET: usize = 16;

const CMD_SUBMIT: u32 = 1;
const CMD_UNLINK: u32 = 2;
const RET_SUBMIT: u32 = 3;
const RET_UNLINK: u32 = 4;

/// `-ECONNRESET`, the status of a transfer that was cancelled.
pub const CANCELLED: i32 = -104;

/// One packet of an isochronous transfer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Packet {
    pub offset: u32,
    pub length: u32,
    pub actual: u32,
    pub status: i32,
}

/// A transfer to do.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Submit {
    pub seq: u32,
    pub input: bool,
    pub endpoint: u8,
    pub flags: u32,
    /// Bytes to send, or at most to receive.
    pub length: u32,
    pub start_frame: i32,
    pub interval: i32,
    pub setup: [u8; 8],
    /// Only of outgoing transfers.
    pub data: Vec<u8>,
    /// Only of isochronous transfers.
    pub packets: Vec<Packet>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Submit(Submit),
    /// Cancel transfer `target`.
    Unlink { seq: u32, target: u32 },
}

/// What came of a transfer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Done {
    pub seq: u32,
    pub status: i32,
    pub actual: u32,
    pub start_frame: i32,
    pub errors: i32,
    /// Only of incoming transfers. For isochronous ones, the packets' bytes one after
    /// another without the gaps of the short ones.
    pub data: Vec<u8>,
    pub packets: Vec<Packet>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reply {
    Done(Done),
    /// [`CANCELLED`], or 0 if it was already done.
    Unlinked { seq: u32, status: i32 },
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("USB/IP: {what}"))
}

struct Fields<'a>(&'a [u8]);

impl Fields<'_> {
    fn u32(&mut self) -> u32 {
        let (v, rest) = self.0.split_first_chunk().expect("within the header");
        self.0 = rest;
        u32::from_be_bytes(*v)
    }

    fn i32(&mut self) -> i32 {
        self.u32() as i32
    }
}

async fn read_vec<R: AsyncRead + Unpin>(r: &mut R, len: usize) -> io::Result<Vec<u8>> {
    // Grows as it arrives: a length alone reserves nothing.
    let mut v = Vec::with_capacity(len.min(64 << 10));
    if AsyncReadExt::take(r, len as u64).read_to_end(&mut v).await? != len {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(v)
}

async fn read_packets<R: AsyncRead + Unpin>(r: &mut R, n: u32) -> io::Result<Vec<Packet>> {
    let raw = read_vec(r, n as usize * PACKET).await?;
    Ok(raw
        .as_chunks::<PACKET>()
        .0
        .iter()
        .map(|c| {
            let mut f = Fields(c);
            Packet {
                offset: f.u32(),
                length: f.u32(),
                actual: f.u32(),
                status: f.i32(),
            }
        })
        .collect())
}

fn put_packets(out: &mut Vec<u8>, packets: &[Packet]) {
    for p in packets {
        for v in [p.offset, p.length, p.actual, p.status as u32] {
            out.extend(v.to_be_bytes());
        }
    }
}

/// `number_of_packets`: 0 or -1 for transfers that are not isochronous.
fn packet_count(n: i32) -> io::Result<u32> {
    match n {
        -1 | 0 => Ok(0),
        n if n > 0 && n as u32 <= MAX_PACKETS => Ok(n as u32),
        _ => Err(bad("too many packets")),
    }
}

/// The next command, or `None` at the end of the stream.
pub async fn read_command<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<Command>> {
    let mut h = [0u8; HEADER];
    if r.read(&mut h[..1]).await? == 0 {
        return Ok(None);
    }
    r.read_exact(&mut h[1..]).await?;
    let mut f = Fields(&h);
    let (command, seq, _devid, direction, endpoint) =
        (f.u32(), f.u32(), f.u32(), f.u32(), f.u32());
    match command {
        CMD_SUBMIT => {
            let (flags, length, start_frame, packets, interval) =
                (f.u32(), f.u32(), f.i32(), f.i32(), f.i32());
            let setup: [u8; 8] = f.0[..8].try_into().expect("within the header");
            if length > MAX_TRANSFER {
                return Err(bad("transfer too large"));
            }
            if endpoint > 15 || direction > 1 {
                return Err(bad("no such endpoint"));
            }
            let packets = packet_count(packets)?;
            let input = direction == 1;
            let data = match input {
                true => Vec::new(),
                false => read_vec(r, length as usize).await?,
            };
            let packets = read_packets(r, packets).await?;
            if packets.iter().any(|p| !p.within(length)) {
                return Err(bad("packet outside its transfer"));
            }
            Ok(Some(Command::Submit(Submit {
                seq,
                input,
                endpoint: endpoint as u8,
                flags,
                length,
                start_frame,
                interval,
                setup,
                data,
                packets,
            })))
        }
        CMD_UNLINK => Ok(Some(Command::Unlink {
            seq,
            target: f.u32(),
        })),
        _ => Err(bad("unknown command")),
    }
}

impl Packet {
    fn within(&self, length: u32) -> bool {
        self.offset
            .checked_add(self.length)
            .is_some_and(|end| end <= length)
    }
}

pub async fn write_command<W: AsyncWrite + Unpin>(
    w: &mut W,
    devid: u32,
    c: &Command,
) -> io::Result<()> {
    let mut out = Vec::with_capacity(HEADER);
    let mut put = |v: u32| out.extend(v.to_be_bytes());
    match c {
        Command::Submit(s) => {
            let packets = match s.packets.len() {
                0 => u32::MAX,
                n => n as u32,
            };
            for v in [
                CMD_SUBMIT,
                s.seq,
                devid,
                u32::from(s.input),
                u32::from(s.endpoint),
                s.flags,
                s.length,
                s.start_frame as u32,
                packets,
                s.interval as u32,
            ] {
                put(v);
            }
            out.extend(s.setup);
            out.extend(&s.data);
            put_packets(&mut out, &s.packets);
        }
        Command::Unlink { seq, target } => {
            for v in [CMD_UNLINK, *seq, devid, 0, 0, *target] {
                put(v);
            }
            out.resize(HEADER, 0);
        }
    }
    w.write_all(&out).await
}

pub async fn write_reply<W: AsyncWrite + Unpin>(w: &mut W, r: &Reply) -> io::Result<()> {
    let mut out = Vec::with_capacity(HEADER);
    let mut put = |v: u32| out.extend(v.to_be_bytes());
    match r {
        Reply::Done(d) => {
            // The device, direction and endpoint are 0 in replies.
            for v in [
                RET_SUBMIT,
                d.seq,
                0,
                0,
                0,
                d.status as u32,
                d.actual,
                d.start_frame as u32,
                d.packets.len() as u32,
                d.errors as u32,
            ] {
                put(v);
            }
            out.resize(HEADER, 0);
            out.extend(&d.data);
            put_packets(&mut out, &d.packets);
        }
        Reply::Unlinked { seq, status } => {
            for v in [RET_UNLINK, *seq, 0, 0, 0, *status as u32] {
                put(v);
            }
            out.resize(HEADER, 0);
        }
    }
    w.write_all(&out).await
}

/// What was asked and not answered yet.
#[derive(Default)]
struct Pending {
    submits: HashMap<u32, Asked>,
    /// Cancellations, and what each cancels.
    unlinks: HashMap<u32, u32>,
}

struct Asked {
    input: bool,
    length: u32,
    packets: Vec<Packet>,
}

impl Pending {
    fn asked(&mut self, c: &Command) -> io::Result<()> {
        // A kernel has a few of them at a time.
        if self.submits.len() + self.unlinks.len() > 1 << 16 {
            return Err(bad("too many transfers at once"));
        }
        match c {
            Command::Submit(s) => {
                self.submits.insert(
                    s.seq,
                    Asked {
                        input: s.input,
                        length: s.length,
                        packets: s.packets.clone(),
                    },
                );
            }
            Command::Unlink { seq, target } => {
                self.unlinks.insert(*seq, *target);
            }
        }
        Ok(())
    }

    /// Reads a reply, which must be the answer to one of them.
    async fn answer<R: AsyncRead + Unpin>(
        this: &std::sync::Mutex<Self>,
        r: &mut R,
    ) -> io::Result<Option<Reply>> {
        let mut h = [0u8; HEADER];
        if r.read(&mut h[..1]).await? == 0 {
            return Ok(None);
        }
        r.read_exact(&mut h[1..]).await?;
        let mut f = Fields(&h);
        let (command, seq, ..) = (f.u32(), f.u32(), f.u32(), f.u32(), f.u32());
        match command {
            RET_SUBMIT => {
                let (status, actual, start_frame, packets, errors) =
                    (f.i32(), f.u32(), f.i32(), f.i32(), f.i32());
                let asked = this.lock().unwrap().submits.remove(&seq);
                let asked = asked.ok_or_else(|| bad("an answer to nothing"))?;
                if actual > asked.length {
                    return Err(bad("more data than asked for"));
                }
                let packets = packet_count(packets)?;
                // A transfer that failed as a whole may come without them.
                if packets as usize != asked.packets.len() && (packets != 0 || status == 0) {
                    return Err(bad("other packets than asked for"));
                }
                let data = match asked.input {
                    true => read_vec(r, actual as usize).await?,
                    false => Vec::new(),
                };
                let packets = read_packets(r, packets).await?;
                let mut sum = 0;
                for (p, a) in packets.iter().zip(&asked.packets) {
                    if p.offset != a.offset || p.length != a.length || p.actual > a.length {
                        return Err(bad("other packets than asked for"));
                    }
                    sum += u64::from(p.actual);
                }
                if asked.input && !packets.is_empty() && sum != u64::from(actual) {
                    return Err(bad("packets do not add up"));
                }
                Ok(Some(Reply::Done(Done {
                    seq,
                    status,
                    actual,
                    start_frame,
                    errors,
                    data,
                    packets,
                })))
            }
            RET_UNLINK => {
                let status = f.i32();
                let mut this = this.lock().unwrap();
                let target = this.unlinks.remove(&seq);
                let target = target.ok_or_else(|| bad("an answer to nothing"))?;
                // It gets no answer of its own.
                if status != 0 {
                    this.submits.remove(&target);
                }
                Ok(Some(Reply::Unlinked { seq, status }))
            }
            _ => Err(bad("unknown reply")),
        }
    }
}

/// Carries a device between the server's `system`, which asks for transfers, and the
/// `client`, which has the device and does them. Returns when either is gone; an error if
/// one broke the protocol.
pub async fn relay<S, C>(system: S, client: C) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite,
    C: AsyncRead + AsyncWrite,
{
    // A disk's transfers come by the hundred, of 4 kB each: together both ways, and sent as
    // soon as there are no more at hand.
    const BUFFER: usize = 128 << 10;
    let (system_rd, system_wr) = tokio::io::split(system);
    let (client_rd, client_wr) = tokio::io::split(client);
    let mut system_rd = BufReader::with_capacity(BUFFER, system_rd);
    let mut client_rd = BufReader::with_capacity(BUFFER, client_rd);
    let mut system_wr = BufWriter::with_capacity(BUFFER, system_wr);
    let mut client_wr = BufWriter::with_capacity(BUFFER, client_wr);
    let pending = std::sync::Mutex::new(Pending::default());
    let commands = async {
        while let Some(c) = read_command(&mut system_rd).await? {
            pending.lock().unwrap().asked(&c)?;
            // The client has one device on this stream: it needs no number.
            write_command(&mut client_wr, 0, &c).await?;
            if system_rd.buffer().is_empty() {
                client_wr.flush().await?;
            }
        }
        Ok(())
    };
    let replies = async {
        while let Some(r) = Pending::answer(&pending, &mut client_rd).await? {
            write_reply(&mut system_wr, &r).await?;
            if client_rd.buffer().is_empty() {
                system_wr.flush().await?;
            }
        }
        Ok(())
    };
    tokio::select! {
        r = commands => r,
        r = replies => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iso(input: bool) -> Submit {
        let packets = (0..4)
            .map(|i| Packet {
                offset: i * 100,
                length: 100,
                ..Default::default()
            })
            .collect();
        Submit {
            seq: 7,
            input,
            endpoint: 3,
            flags: 2,
            length: 400,
            interval: 1,
            data: if input { Vec::new() } else { vec![9; 400] },
            packets,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn commands_round_trip() {
        let control = Submit {
            seq: 1,
            input: true,
            length: 18,
            setup: [0x80, 6, 0, 1, 0, 0, 18, 0],
            ..Default::default()
        };
        let all = [
            Command::Submit(control),
            Command::Submit(iso(true)),
            Command::Submit(iso(false)),
            Command::Unlink { seq: 9, target: 7 },
        ];
        let mut wire = Vec::new();
        for c in &all {
            write_command(&mut wire, 5, c).await.unwrap();
        }
        let mut r = wire.as_slice();
        for c in &all {
            assert_eq!(read_command(&mut r).await.unwrap().as_ref(), Some(c));
        }
        assert_eq!(read_command(&mut r).await.unwrap(), None);
    }

    #[tokio::test]
    async fn oversized_commands_are_refused() {
        let mut big = iso(true);
        big.length = MAX_TRANSFER + 1;
        let mut outside = iso(true);
        outside.packets[3].length = 101;
        let mut wraps = iso(true);
        wraps.packets[3].offset = u32::MAX;
        for s in [big, outside, wraps] {
            let mut wire = Vec::new();
            write_command(&mut wire, 0, &Command::Submit(s)).await.unwrap();
            assert!(read_command(&mut wire.as_slice()).await.is_err());
        }
    }

    /// What the relay passes to the system after the client answers `reply` to `asked`.
    async fn through(asked: Submit, reply: Reply) -> io::Result<Reply> {
        let (mut system, system_far) = tokio::io::duplex(1 << 20);
        let (mut client, client_far) = tokio::io::duplex(1 << 20);
        let relay = tokio::spawn(relay(system_far, client_far));
        let pending = std::sync::Mutex::new(Pending::default());
        let asked = Command::Submit(asked);
        pending.lock().unwrap().asked(&asked)?;
        write_command(&mut system, 0, &asked).await?;
        assert_eq!(read_command(&mut client).await?, Some(asked));
        write_reply(&mut client, &reply).await?;
        match Pending::answer(&pending, &mut system).await {
            Ok(Some(r)) => Ok(r),
            _ => Err(relay.await.unwrap().unwrap_err()),
        }
    }

    #[tokio::test]
    async fn only_fitting_answers_reach_the_system() {
        let good = Done {
            seq: 7,
            actual: 250,
            data: vec![1; 250],
            packets: iso(true)
                .packets
                .iter()
                .zip([100, 50, 0, 100])
                .map(|(p, actual)| Packet { actual, ..*p })
                .collect(),
            ..Default::default()
        };
        let r = through(iso(true), Reply::Done(good.clone())).await;
        assert_eq!(r.unwrap(), Reply::Done(good.clone()));

        let change = |f: fn(&mut Done)| {
            let mut d = good.clone();
            f(&mut d);
            Reply::Done(d)
        };
        for wrong in [
            change(|d| d.seq = 8),
            change(|d| d.actual = 401),
            change(|d| d.packets[1].actual = 101),
            change(|d| d.packets[1].offset = 4000),
            change(|d| d.packets[2].actual = 1),
            change(|d| {
                d.packets.pop();
            }),
            Reply::Unlinked { seq: 7, status: 0 },
        ] {
            let e = through(iso(true), wrong).await.unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        }
    }
}
