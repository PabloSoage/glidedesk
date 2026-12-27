//! A USB device of this computer or phone through the kernel's usbfs (`/dev/bus/usb`),
//! without a driver of ours: transfers of every kind, isochronous ones too (sound, webcams,
//! Bluetooth voice). usbfs takes the same transfers USB/IP carries.
//!
//! The kernel's drivers are detached from the device while it is away, and attached again
//! when [`Device`] is dropped.

use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};

use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};
use tracing::debug;

use super::ip::{self, CANCELLED, Command, Done, Reply, Submit};
use crate::mux::UsbDevice;

// linux/usbdevice_fs.h
#[repr(C)]
struct Urb {
    kind: u8,
    endpoint: u8,
    status: i32,
    flags: u32,
    buffer: *mut c_void,
    buffer_length: i32,
    actual_length: i32,
    start_frame: i32,
    number_of_packets: i32,
    error_count: i32,
    signr: u32,
    usercontext: *mut c_void,
    // followed by the packets
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IsoPacket {
    length: u32,
    actual_length: u32,
    status: u32,
}

#[repr(C)]
struct Control {
    request_type: u8,
    request: u8,
    value: u16,
    index: u16,
    length: u16,
    timeout: u32,
    data: *mut c_void,
}

#[repr(C)]
struct SetInterface {
    interface: u32,
    alternate: u32,
}

#[repr(C)]
struct DriverIoctl {
    interface: i32,
    code: i32,
    data: *mut c_void,
}

const fn io_(n: u32) -> u32 {
    (b'U' as u32) << 8 | n
}
const fn ior<T>(n: u32) -> u32 {
    2 << 30 | (size_of::<T>() as u32) << 16 | io_(n)
}
const fn iow<T>(n: u32) -> u32 {
    1 << 30 | (size_of::<T>() as u32) << 16 | io_(n)
}
const fn iowr<T>(n: u32) -> u32 {
    3 << 30 | (size_of::<T>() as u32) << 16 | io_(n)
}

const CONTROL: u32 = iowr::<Control>(0);
const SET_INTERFACE: u32 = ior::<SetInterface>(4);
const SET_CONFIGURATION: u32 = ior::<u32>(5);
const SUBMIT_URB: u32 = ior::<Urb>(10);
const DISCARD_URB: u32 = io_(11);
const REAP_URB_NDELAY: u32 = iow::<*mut c_void>(13);
const CLAIM_INTERFACE: u32 = ior::<u32>(15);
const RELEASE_INTERFACE: u32 = ior::<u32>(16);
const DRIVER_IOCTL: u32 = iowr::<DriverIoctl>(18);
const RESET: u32 = io_(20);
const CLEAR_HALT: u32 = ior::<u32>(21);
const DISCONNECT: u32 = io_(22);
const CONNECT: u32 = io_(23);
const GET_SPEED: u32 = io_(31);

/// `USBDEVFS_URB_*`: the flags USB/IP has too, with the same values (short is an error,
/// isochronous as soon as possible, end with an empty packet).
const FLAGS: u32 = 0x1 | 0x2 | 0x40;

/// Endpoint kinds as usbfs numbers them, from the two bits of a descriptor.
const KINDS: [u8; 4] = [2, 0, 3, 1];
const KIND_ISO: u8 = 0;
const KIND_CONTROL: u8 = 2;

fn ioctl<T>(fd: &impl AsRawFd, code: u32, arg: *mut T) -> io::Result<i32> {
    // SAFETY: every caller passes the type that `code` takes, alive for the call; what the
    // kernel keeps after it (URBs) lives in `Transfer`.
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), code as _, arg) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(r)
}

/// `-errno` of a failed call, as a transfer's status.
fn status_of(e: &io::Error) -> i32 {
    -e.raw_os_error().unwrap_or(libc::EIO)
}

/// One configuration of a device, from its descriptors.
#[derive(Debug, Default, PartialEq)]
struct Configuration {
    value: u8,
    /// Number, and class, subclass and protocol of the first setting.
    interfaces: Vec<(u8, (u8, u8, u8))>,
    /// Interface, setting, endpoint address, usbfs's kind.
    endpoints: Vec<(u8, u8, u8, u8)>,
}

/// The device descriptor and the configurations, as usbfs returns them one after another.
fn parse(raw: &[u8]) -> Option<(&[u8], Vec<Configuration>)> {
    let device = raw.get(..18).filter(|d| d[0] == 18 && d[1] == 1)?;
    let mut configurations: Vec<Configuration> = Vec::new();
    let mut at = &raw[18..];
    let mut setting = (0, 0);
    while let [len, kind, ..] = *at {
        let len = usize::from(len);
        if len < 2 || len > at.len() {
            break;
        }
        let (d, rest) = at.split_at(len);
        at = rest;
        match (kind, configurations.last_mut()) {
            (2, _) if len >= 9 => configurations.push(Configuration {
                value: d[5],
                ..Default::default()
            }),
            (4, Some(c)) if len >= 9 => {
                setting = (d[2], d[3]);
                if !c.interfaces.iter().any(|i| i.0 == d[2]) {
                    c.interfaces.push((d[2], (d[5], d[6], d[7])));
                }
            }
            (5, Some(c)) if len >= 7 => {
                let kind = KINDS[usize::from(d[3] & 3)];
                c.endpoints.push((setting.0, setting.1, d[2], kind));
            }
            _ => {}
        }
    }
    Some((device, configurations))
}

/// A transfer the kernel has, with the memory it uses.
struct Transfer {
    /// The `Urb` and its packets, aligned for them; its address is the transfer's name in
    /// the kernel.
    urb: Box<[u64]>,
    buffer: Vec<u8>,
    submit: Submit,
    /// The system's request to cancel it, to be answered when the kernel returns it.
    unlink: Option<u32>,
}

// SAFETY: the pointers inside `urb` are to memory the same value owns.
unsafe impl Send for Transfer {}

impl Transfer {
    fn new(mut submit: Submit, kind: u8) -> Self {
        let control = kind == KIND_CONTROL;
        let mut buffer;
        if control {
            buffer = submit.setup.to_vec();
            // What the setup says and what the system asked for are the same number, or the
            // kernel reads the smaller.
            buffer[6..8].copy_from_slice(&(submit.length.min(0xffff) as u16).to_le_bytes());
            buffer.append(&mut submit.data);
        } else {
            buffer = std::mem::take(&mut submit.data);
        }
        if submit.input {
            let setup = if control { 8 } else { 0 };
            buffer.resize(setup + submit.length as usize, 0);
        } else if !submit.packets.is_empty() {
            // usbfs has the packets one after another; USB/IP could have gaps.
            buffer = submit
                .packets
                .iter()
                .flat_map(|p| &buffer[p.offset as usize..(p.offset + p.length) as usize])
                .copied()
                .collect();
        }
        let n = submit.packets.len();
        let bytes = size_of::<Urb>() + n * size_of::<IsoPacket>();
        let mut urb = vec![0u64; bytes.div_ceil(8)].into_boxed_slice();
        let address = submit.endpoint | if submit.input { 0x80 } else { 0 };
        let head = Urb {
            kind,
            endpoint: if control { 0 } else { address },
            status: 0,
            flags: submit.flags & FLAGS,
            buffer: buffer.as_mut_ptr().cast(),
            buffer_length: buffer.len() as i32,
            actual_length: 0,
            start_frame: submit.start_frame,
            number_of_packets: n as i32,
            error_count: 0,
            signr: 0,
            usercontext: submit.seq as usize as *mut c_void,
        };
        // SAFETY: `urb` has room for the header and `n` packets, and u64's alignment is
        // enough for both.
        unsafe {
            let p = urb.as_mut_ptr().cast::<Urb>();
            p.write(head);
            let iso = p.add(1).cast::<IsoPacket>();
            for (i, packet) in submit.packets.iter().enumerate() {
                iso.add(i).write(IsoPacket {
                    length: packet.length,
                    actual_length: 0,
                    status: 0,
                });
            }
        }
        Self {
            urb,
            buffer,
            submit,
            unlink: None,
        }
    }

    fn as_ptr(&mut self) -> *mut Urb {
        self.urb.as_mut_ptr().cast()
    }

    /// The answer, once the kernel has returned it.
    fn done(mut self) -> Done {
        // SAFETY: written in `new`, and by the kernel when it returned the transfer.
        let urb = unsafe { self.as_ptr().read() };
        let submit = self.submit;
        let actual = (urb.actual_length.max(0) as u32).min(submit.length);
        let mut packets = submit.packets;
        // SAFETY: `new` made room for as many packets after the header.
        let iso = unsafe { self.urb.as_ptr().cast::<Urb>().add(1).cast::<IsoPacket>() };
        let mut data = Vec::new();
        let mut at = 0;
        let mut sum = 0;
        for (i, p) in packets.iter_mut().enumerate() {
            // SAFETY: as above.
            let got = unsafe { iso.add(i).read() };
            p.actual = got.actual_length.min(p.length);
            p.status = got.status as i32;
            if submit.input {
                data.extend(&self.buffer[at..at + p.actual as usize]);
            }
            at += p.length as usize;
            sum += p.actual;
        }
        if packets.is_empty() && submit.input {
            data = self.buffer;
            if urb.kind == KIND_CONTROL {
                data.drain(..8);
            }
            data.truncate(actual as usize);
        }
        Done {
            seq: submit.seq,
            status: urb.status,
            actual: if packets.is_empty() { actual } else { sum },
            start_frame: urb.start_frame,
            errors: urb.error_count,
            data,
            packets,
        }
    }
}

/// An open device, taken from the system's drivers.
pub struct Device {
    fd: OwnedFd,
    configurations: Vec<Configuration>,
    /// The value of the configuration in use, 0 for none.
    active: u8,
    /// The setting in use of each interface claimed. In order, as their drivers are attached
    /// again: the numbers of a serial adapter's ports (ttyUSB0...) come from it.
    settings: BTreeMap<u8, u8>,
    /// Transfers the kernel has. After `fd`: closing it gives their memory back.
    transfers: HashMap<u32, Transfer>,
    pub info: UsbDevice,
}

impl Device {
    /// Takes the device behind an open usbfs node (on Android, the descriptor of a
    /// `UsbDeviceConnection`).
    pub fn take(fd: OwnedFd, name: &str) -> io::Result<Self> {
        let mut raw = vec![0u8; 64 << 10];
        // SAFETY: a buffer of ours and its length.
        let n = unsafe { libc::pread(fd.as_raw_fd(), raw.as_mut_ptr().cast(), raw.len(), 0) };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        raw.truncate(n as usize);
        let (d, configurations) =
            parse(&raw).ok_or_else(|| io::Error::other("the device has no descriptor"))?;
        let word = |i: usize| u16::from_le_bytes([d[i], d[i + 1]]);
        let mut active = [0u8];
        ioctl(
            &fd,
            CONTROL,
            &mut Control {
                request_type: 0x80,
                request: 8, // GET_CONFIGURATION
                value: 0,
                index: 0,
                length: 1,
                timeout: 1000,
                data: active.as_mut_ptr().cast(),
            },
        )?;
        // Before Linux 4.13 there was no asking: high speed is the usual one.
        let speed = ioctl(&fd, GET_SPEED, std::ptr::null_mut::<c_void>()).unwrap_or(3) as u32;
        let info = UsbDevice {
            name: name.to_owned(),
            bus: 1,
            address: 1,
            speed,
            vendor: word(8),
            product: word(10),
            version: word(12),
            class: d[4],
            subclass: d[5],
            protocol: d[6],
            configuration: active[0],
            configurations: d[17],
            interfaces: configurations
                .iter()
                .find(|c| c.value == active[0])
                .map(|c| c.interfaces.iter().map(|i| i.1).collect())
                .unwrap_or_default(),
        };
        let mut device = Self {
            fd,
            configurations,
            active: active[0],
            settings: BTreeMap::new(),
            transfers: HashMap::new(),
            info,
        };
        device.claim()?;
        Ok(device)
    }

    fn driver(&self, interface: u8, code: u32) -> io::Result<i32> {
        let mut arg = DriverIoctl {
            interface: i32::from(interface),
            code: code as i32,
            data: std::ptr::null_mut(),
        };
        ioctl(&self.fd, DRIVER_IOCTL, &mut arg)
    }

    /// Detaches the drivers of the active configuration's interfaces and takes them.
    fn claim(&mut self) -> io::Result<()> {
        let interfaces: Vec<u8> = self
            .configurations
            .iter()
            .filter(|c| c.value == self.active)
            .flat_map(|c| c.interfaces.iter().map(|i| i.0))
            .collect();
        for i in interfaces {
            // Fails when it has no driver, which is as good.
            let _ = self.driver(i, DISCONNECT);
            ioctl(&self.fd, CLAIM_INTERFACE, &mut u32::from(i))?;
            self.settings.insert(i, 0);
        }
        Ok(())
    }

    fn release(&mut self) -> Vec<u8> {
        let mut released = Vec::new();
        for i in std::mem::take(&mut self.settings).into_keys() {
            let _ = ioctl(&self.fd, RELEASE_INTERFACE, &mut u32::from(i));
            released.push(i);
        }
        released
    }

    fn kind(&self, address: u8) -> Option<u8> {
        let c = self.configurations.iter().find(|c| c.value == self.active)?;
        c.endpoints
            .iter()
            .find(|e| e.2 == address && self.settings.get(&e.0) == Some(&e.1))
            .map(|e| e.3)
    }

    fn set_interface(&mut self, interface: u8, alternate: u8) -> io::Result<()> {
        let mut arg = SetInterface {
            interface: u32::from(interface),
            alternate: u32::from(alternate),
        };
        ioctl(&self.fd, SET_INTERFACE, &mut arg)?;
        self.settings.insert(interface, alternate);
        Ok(())
    }

    /// Requests that change the state the kernel keeps about the device: it does them, or
    /// it would not know. `None`: an ordinary request.
    fn special(&mut self, s: &Submit) -> Option<io::Result<()>> {
        let [kind, request, value, _, index, index_high, ..] = s.setup;
        let index16 = u16::from_le_bytes([index, index_high]);
        Some(match (kind, request) {
            // The only one there is, and in use already: its interfaces go back to their
            // first setting. Setting it again upsets some devices (QEMU does not either).
            (0x00, 9) if value == self.active && self.configurations.len() == 1 => {
                let changed: Vec<u8> = self
                    .settings
                    .iter()
                    .filter(|s| *s.1 != 0)
                    .map(|s| *s.0)
                    .collect();
                changed.into_iter().try_for_each(|i| self.set_interface(i, 0))
            }
            (0x00, 9) => {
                self.release();
                let r = ioctl(&self.fd, SET_CONFIGURATION, &mut u32::from(value));
                if r.is_ok() {
                    self.active = value;
                }
                r.and(self.claim())
            }
            (0x01, 11) => self.set_interface(index, value),
            // CLEAR_FEATURE(ENDPOINT_HALT)
            (0x02, 1) if value == 0 => {
                ioctl(&self.fd, CLEAR_HALT, &mut u32::from(index16)).map(|_| ())
            }
            // SET_FEATURE(PORT_RESET), as USB/IP says that the system resets the device.
            (0x23, 3) if value == 4 => {
                ioctl(&self.fd, RESET, std::ptr::null_mut::<c_void>()).map(|_| ())
            }
            _ => return None,
        })
    }

    /// Starts a transfer; the reply, if it is over already.
    fn submit(&mut self, s: Submit) -> Option<Reply> {
        let seq = s.seq;
        let failed = |e: &io::Error, s: &Submit| {
            Some(Reply::Done(Done {
                seq,
                status: status_of(e),
                packets: s.packets.clone(),
                ..Default::default()
            }))
        };
        if self.transfers.contains_key(&seq) {
            return failed(&io::Error::from_raw_os_error(libc::EINVAL), &s);
        }
        let kind = if s.endpoint == 0 {
            if let Some(r) = self.special(&s) {
                return match r {
                    Ok(()) => Some(Reply::Done(Done {
                        seq,
                        ..Default::default()
                    })),
                    Err(e) => failed(&e, &s),
                };
            }
            Some(KIND_CONTROL)
        } else {
            self.kind(s.endpoint | if s.input { 0x80 } else { 0 })
        };
        let kind = match kind {
            Some(k) if (k == KIND_ISO) != s.packets.is_empty() => k,
            _ => return failed(&io::Error::from_raw_os_error(libc::EPIPE), &s),
        };
        let mut t = Transfer::new(s, kind);
        match ioctl(&self.fd, SUBMIT_URB, t.as_ptr()) {
            Ok(_) => {
                self.transfers.insert(seq, t);
                None
            }
            Err(e) => {
                debug!(endpoint = t.submit.endpoint, kind, %e, "USB transfer refused");
                failed(&e, &t.submit)
            }
        }
    }

    /// Cancels a transfer; the reply, if it was over already.
    fn unlink(&mut self, seq: u32, target: u32) -> Option<Reply> {
        let Some(t) = self.transfers.get_mut(&target) else {
            return Some(Reply::Unlinked { seq, status: 0 });
        };
        t.unlink = Some(seq);
        // An error means it has just finished: it is returned all the same.
        let _ = ioctl(&self.fd, DISCARD_URB, t.as_ptr());
        None
    }

    /// The next transfer the kernel has finished, `WouldBlock` for none.
    fn reap(&mut self) -> io::Result<Reply> {
        let mut urb: *mut Urb = std::ptr::null_mut();
        ioctl(&self.fd, REAP_URB_NDELAY, &mut urb)?;
        // SAFETY: the kernel returns an address it was given, of a transfer kept until now.
        let seq = unsafe { (*urb).usercontext } as usize as u32;
        let t = self
            .transfers
            .remove(&seq)
            .ok_or_else(|| io::Error::other("an unknown transfer"))?;
        Ok(match t.unlink {
            Some(seq) => Reply::Unlinked {
                seq,
                status: CANCELLED,
            },
            None => Reply::Done(t.done()),
        })
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        for t in self.transfers.values_mut() {
            let _ = ioctl(&self.fd, DISCARD_URB, t.as_ptr());
        }
        for i in self.release() {
            let _ = self.driver(i, CONNECT);
        }
    }
}

/// Does the transfers that `stream` asks for, until the stream or the device is gone or
/// `stop` is dropped.
pub async fn serve<S>(device: Device, stream: S, mut stop: oneshot::Receiver<()>) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    /// The kernel says with writability that there are finished transfers.
    struct Ready(std::os::fd::RawFd);
    impl AsRawFd for Ready {
        fn as_raw_fd(&self) -> std::os::fd::RawFd {
            self.0
        }
    }
    let mut device = device;
    let fd = Ready(device.fd.as_raw_fd());
    // SAFETY: `ready` is dropped before `device`, declared earlier, closes the descriptor.
    let ready = unsafe { AsyncFd::register_with_interest(fd, tokio::io::Interest::WRITABLE) }?;
    let (rd, wr) = tokio::io::split(stream);
    let mut rd = tokio::io::BufReader::with_capacity(64 << 10, rd);
    let mut wr = tokio::io::BufWriter::with_capacity(64 << 10, wr);
    let (tx, mut commands) = mpsc::channel(64);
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
    loop {
        let reply = tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            r = ready.writable() => {
                let mut guard = r?;
                match device.reap() {
                    Ok(r) => Some(r),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        guard.clear_ready();
                        None
                    }
                    Err(e) => return Err(e),
                }
            }
            c = commands.recv() => match c {
                Some(Ok(Some(Command::Submit(s)))) => device.submit(s),
                Some(Ok(Some(Command::Unlink { seq, target }))) => device.unlink(seq, target),
                Some(Err(e)) => return Err(e),
                Some(Ok(None)) | None => return Ok(()),
            },
        };
        if let Some(r) = reply {
            ip::write_reply(&mut wr, &r).await?;
        }
        tokio::io::AsyncWriteExt::flush(&mut wr).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::super::ip::Packet;
    use super::*;

    #[test]
    fn ioctl_numbers() {
        // As the kernel's header gives them on 64-bit.
        #[cfg(target_pointer_width = "64")]
        assert_eq!(
            [CONTROL, SUBMIT_URB, REAP_URB_NDELAY, DRIVER_IOCTL, SET_INTERFACE],
            [0xc018_5500, 0x8038_550a, 0x4008_550d, 0xc010_5512, 0x8008_5504]
        );
        assert_eq!([RESET, CLEAR_HALT], [0x5514, 0x8004_5515]);
    }

    #[test]
    fn descriptors() {
        let mut raw = vec![18, 1, 0, 2, 0xef, 2, 1, 64, 1, 2, 3, 4, 5, 6, 0, 0, 0, 1];
        raw.extend([9, 2, 0, 0, 2, 1, 0, 0x80, 50]);
        raw.extend([9, 4, 0, 0, 1, 0xe0, 1, 1, 0]);
        raw.extend([7, 5, 0x81, 3, 16, 0, 1]);
        raw.extend([9, 4, 1, 0, 0, 0xe0, 1, 1, 0]);
        raw.extend([9, 4, 1, 1, 1, 0xe0, 1, 1, 0]);
        raw.extend([7, 5, 0x83, 1, 9, 0, 1]);
        // Cut short.
        raw.extend([9, 4, 2]);
        let (_, c) = parse(&raw).unwrap();
        assert_eq!(
            c,
            [Configuration {
                value: 1,
                interfaces: vec![(0, (0xe0, 1, 1)), (1, (0xe0, 1, 1))],
                endpoints: vec![(0, 0, 0x81, 1), (1, 1, 0x83, 0)],
            }]
        );
        assert!(parse(&raw[..10]).is_none());
    }

    #[test]
    fn isochronous_results_have_no_gaps() {
        let packet = |offset| Packet {
            offset,
            length: 4,
            ..Default::default()
        };
        let s = Submit {
            seq: 1,
            input: true,
            endpoint: 3,
            length: 8,
            packets: vec![packet(0), packet(4)],
            ..Default::default()
        };
        let mut t = Transfer::new(s, KIND_ISO);
        t.buffer.copy_from_slice(b"ab--cdef");
        // SAFETY: what the kernel would write.
        unsafe {
            let iso = t.as_ptr().add(1).cast::<IsoPacket>();
            (*iso).actual_length = 2;
            (*iso.add(1)).actual_length = 4;
        }
        let d = t.done();
        assert_eq!((d.actual, d.data.as_slice()), (6, &b"abcdef"[..]));
        assert_eq!(d.packets[1].actual, 4);
    }
}
