//! The start of a USB/IP connection, where a device is listed and imported, for the other
//! programs that speak it: usbipd-win, which lends this Windows computer's devices, and
//! usbip-win2, which attaches devices to it. Both only over the loopback: the way between
//! the computers is the session's tunnel.

use std::io;
use std::net::Ipv4Addr;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use super::{Local, Mux, Target, UsbDevice, kind};

const PORT: u16 = 3240;
const VERSION: u16 = 0x0111;
const REQ_DEVLIST: u16 = 0x8005;
const REP_DEVLIST: u16 = 0x0005;
const REQ_IMPORT: u16 = 0x8003;
const REP_IMPORT: u16 = 0x0003;
const BUS_ID: usize = 32;
const TIMEOUT: Duration = Duration::from_secs(10);

/// `struct usbip_usb_device`, and the interfaces that follow it in a list.
struct Description {
    bus_id: String,
    device: UsbDevice,
}

async fn text<R: AsyncRead + Unpin>(r: &mut R, len: usize) -> io::Result<String> {
    let mut b = vec![0; len];
    r.read_exact(&mut b).await?;
    let end = b.iter().position(|&c| c == 0).unwrap_or(len);
    Ok(String::from_utf8_lossy(&b[..end]).into_owned())
}

async fn read_device<R: AsyncRead + Unpin>(r: &mut R, list: bool) -> io::Result<Description> {
    let path = text(r, 256).await?;
    let bus_id = text(r, BUS_ID).await?;
    let mut device = UsbDevice {
        name: path,
        bus: r.read_u32().await?,
        address: r.read_u32().await?,
        speed: r.read_u32().await?,
        vendor: r.read_u16().await?,
        product: r.read_u16().await?,
        version: r.read_u16().await?,
        class: r.read_u8().await?,
        subclass: r.read_u8().await?,
        protocol: r.read_u8().await?,
        configuration: r.read_u8().await?,
        configurations: r.read_u8().await?,
        interfaces: Vec::new(),
    };
    let interfaces = r.read_u8().await?;
    for _ in 0..if list { interfaces } else { 0 } {
        let mut i = [0; 4];
        r.read_exact(&mut i).await?;
        device.interfaces.push((i[0], i[1], i[2]));
    }
    Ok(Description { bus_id, device })
}

/// The answer to a request: its number, and whether it worked.
async fn read_reply<R: AsyncRead + Unpin>(r: &mut R, code: u16) -> io::Result<u32> {
    let (_version, got, status) = (r.read_u16().await?, r.read_u16().await?, r.read_u32().await?);
    if got != code {
        return Err(io::Error::other("not a USB/IP server"));
    }
    Ok(status)
}

fn request(code: u16) -> Vec<u8> {
    let mut b = Vec::new();
    b.extend(VERSION.to_be_bytes());
    b.extend(code.to_be_bytes());
    b.extend(0u32.to_be_bytes());
    b
}

async fn local_server() -> io::Result<TcpStream> {
    let c = TcpStream::connect((Ipv4Addr::LOCALHOST, PORT));
    match tokio::time::timeout(Duration::from_secs(3), c).await {
        Ok(Ok(s)) => {
            let _ = s.set_nodelay(true);
            Ok(s)
        }
        _ => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "usbipd-win is not running (winget install usbipd)",
        )),
    }
}

async fn list_from<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S) -> io::Result<Vec<Local>> {
    s.write_all(&request(REQ_DEVLIST)).await?;
    if read_reply(s, REP_DEVLIST).await? != 0 {
        return Err(io::Error::other("the USB/IP server gives no list"));
    }
    let n = s.read_u32().await?;
    let mut list = Vec::new();
    for _ in 0..n.min(256) {
        let d = read_device(s, true).await?;
        let dev = &d.device;
        let what = match (dev.class, dev.interfaces.first()) {
            (0 | 0xef, Some(&i)) => i,
            _ => (dev.class, dev.subclass, dev.protocol),
        };
        list.push(Local {
            bus_id: d.bus_id,
            // The list has no names, only numbers.
            name: kind(what.0, what.1, what.2).to_owned(),
            vendor: dev.vendor,
            product: dev.product,
            kind: kind(what.0, what.1, what.2),
        });
    }
    Ok(list)
}

/// The devices the user shared with usbipd-win (`usbipd bind`).
pub async fn list() -> io::Result<Vec<Local>> {
    let mut s = local_server().await?;
    tokio::time::timeout(TIMEOUT, list_from(&mut s)).await?
}

async fn import<S: AsyncRead + AsyncWrite + Unpin>(
    s: &mut S,
    bus_id: &str,
) -> io::Result<UsbDevice> {
    let mut b = request(REQ_IMPORT);
    let at = b.len();
    b.extend(bus_id.bytes().take(BUS_ID - 1));
    b.resize(at + BUS_ID, 0);
    s.write_all(&b).await?;
    match read_reply(s, REP_IMPORT).await? {
        0 => Ok(read_device(s, false).await?.device),
        2 => Err(io::Error::other("another program is using it")),
        _ => Err(io::Error::other("usbipd-win does not lend it")),
    }
}

/// Lends a device through the server on this computer until either end is done.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub async fn share(d: &Local, mux: &Mux) -> io::Result<()> {
    let mut s = local_server().await?;
    let mut device = tokio::time::timeout(TIMEOUT, import(&mut s, &d.bus_id)).await??;
    // Its path here is nobody else's business.
    device.name.clone_from(&d.name);
    let mut stream = mux.open(&Target::Usb(device)).await?;
    tokio::io::copy_bidirectional(&mut stream, &mut s).await?;
    Ok(())
}

/// The name of the only device [`lend`] has.
const ONLY: &str = "1-1";

/// Answers a program that wants to import `device`; what follows on the connection are its
/// transfers.
async fn lend<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, device: &UsbDevice) -> io::Result<()> {
    let mut head = [0; 8 + BUS_ID];
    s.read_exact(&mut head).await?;
    if head[2..4] != REQ_IMPORT.to_be_bytes() || !head[8..].starts_with(b"1-1\0") {
        return Err(io::Error::other("not a request for the device"));
    }
    let mut b = request(REP_IMPORT);
    let mut put_text = |t: &str, len: usize| {
        let at = b.len();
        b.extend(t.bytes().take(len - 1));
        b.resize(at + len, 0);
    };
    put_text("/glidedesk", 256);
    put_text(ONLY, BUS_ID);
    for v in [1u32, 1, device.speed] {
        b.extend(v.to_be_bytes());
    }
    for v in [device.vendor, device.product, device.version] {
        b.extend(v.to_be_bytes());
    }
    b.extend([
        device.class,
        device.subclass,
        device.protocol,
        device.configuration,
        device.configurations,
        device.interfaces.len().min(255) as u8,
    ]);
    s.write_all(&b).await
}

/// Has `attach`, a USB/IP client told to connect to this loopback port, import the device.
#[cfg_attr(not(windows), allow(dead_code))]
async fn attach_with(
    device: &UsbDevice,
    mut attach: impl FnMut(u16) -> tokio::process::Command,
) -> io::Result<TcpStream> {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let mut program = attach(listener.local_addr()?.port())
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .spawn()
        .map_err(|e| {
            io::Error::new(e.kind(), format!("attaching USB devices takes usbip-win2: {e}"))
        })?;
    let connection = async {
        // It may knock first to see whether anybody is there.
        loop {
            let (mut s, _) = listener.accept().await?;
            let _ = s.set_nodelay(true);
            if lend(&mut s, device).await.is_ok() {
                return Ok::<_, io::Error>(s);
            }
        }
    };
    let s = tokio::select! {
        s = tokio::time::timeout(TIMEOUT, connection) => s??,
        r = program.wait() => {
            let code = r?.code().unwrap_or(-1);
            return Err(io::Error::other(format!("usbip failed (exit code {code})")));
        }
    };
    // It ends by itself once the driver has the connection.
    tokio::spawn(async move { tokio::time::timeout(TIMEOUT, program.wait()).await });
    Ok(s)
}

/// Attaches a device to this Windows system with usbip-win2.
#[cfg(windows)]
pub async fn attach(device: &UsbDevice) -> io::Result<TcpStream> {
    // By its full path: a program of the same name in the current folder must not run.
    let folder = std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
    let exe = std::path::Path::new(&folder).join("USBip").join("usbip.exe");
    attach_with(device, |port| {
        let mut c = tokio::process::Command::new(&exe);
        c.arg("--tcp-port")
            .arg(port.to_string())
            .args(["attach", "--remote", "127.0.0.1", "--bus-id", ONLY, "--once"])
            .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        c
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lent_and_imported() {
        let device = UsbDevice {
            name: "x".into(),
            bus: 1,
            address: 1,
            speed: 3,
            vendor: 0x046d,
            product: 0xc52b,
            version: 0x1201,
            class: 0xe0,
            subclass: 1,
            protocol: 1,
            configuration: 1,
            configurations: 1,
            interfaces: vec![(3, 1, 1)],
        };
        let (mut a, mut b) = tokio::io::duplex(4096);
        let (lent, got) = tokio::join!(lend(&mut a, &device), import(&mut b, ONLY));
        lent.unwrap();
        let got = got.unwrap();
        assert_eq!((got.vendor, got.product, got.version), (0x046d, 0xc52b, 0x1201));
        assert_eq!((got.speed, got.class, got.configurations), (3, 0xe0, 1));

        let (mut a, mut b) = tokio::io::duplex(4096);
        let (lent, _) = tokio::join!(lend(&mut a, &device), async {
            let mut r = request(REQ_IMPORT);
            r.resize(8 + BUS_ID, b'9');
            b.write_all(&r).await
        });
        assert!(lent.is_err());
    }

    #[tokio::test]
    async fn a_list() {
        let (mut a, mut b) = tokio::io::duplex(4096);
        let server = async {
            let mut r = [0; 8];
            a.read_exact(&mut r).await.unwrap();
            assert_eq!(r, [1, 0x11, 0x80, 5, 0, 0, 0, 0]);
            let mut out = request(REP_DEVLIST);
            out.extend(1u32.to_be_bytes());
            out.resize(out.len() + 256, 0);
            out.extend(b"2-3");
            out.resize(out.len() + 29, 0);
            out.extend([0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 3]);
            out.extend([0x05, 0x8f, 0x63, 0x87, 1, 0, 0, 0, 0, 1, 1, 1]);
            out.extend([8, 6, 0x50, 0]);
            a.write_all(&out).await.unwrap();
        };
        let ((), list) = tokio::join!(server, list_from(&mut b));
        let list = list.unwrap();
        assert_eq!((list[0].bus_id.as_str(), list[0].id()), ("2-3", "058f:6387".into()));
        assert_eq!(list[0].kind, "storage");
    }
}
