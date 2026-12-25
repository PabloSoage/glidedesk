//! Attaches a USB device to this Linux system through the kernel's virtual host controller
//! (`vhci-hcd`), as `usbip attach` does. Only root may: a host that is not asks the
//! glidedesk daemon, handing it the kernel's end of the connection over a Unix socket.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::net::{UnixListener, UnixStream};

const CONTROLLER: &str = "/sys/devices/platform/vhci_hcd.0";
/// Where the daemon takes devices to attach.
pub const SOCKET: &str = "/run/glidedesk/usb.sock";
const MAGIC: &str = "GLIDEDESK-USB 1";
/// A line of the daemon's protocol.
const MAX_LINE: usize = 256;

/// Port states in `status`: free.
const FREE: u32 = 4;

/// A free port for a device of this speed in the text of a `status` file:
/// `hub port sta spd dev sockfd local_busid`, with a heading.
fn free_port(status: &str, speed: u32) -> Option<u32> {
    let hub = if speed >= 5 { "ss" } else { "hs" };
    status.lines().find_map(|l| {
        let mut f = l.split_whitespace();
        (f.next()? == hub).then_some(())?;
        let port = f.next()?.parse().ok()?;
        (f.next()?.parse() == Ok(FREE)).then_some(port)
    })
}

/// Attaches the device at the other end of `kernel_end`. It is detached when the connection
/// closes.
fn attach_as_root(kernel_end: &OwnedFd, speed: u32) -> io::Result<u32> {
    let controller = Path::new(CONTROLLER);
    if !controller.exists() {
        // Fails without the module: the next step says so.
        let _ = std::process::Command::new("modprobe").arg("vhci-hcd").status();
    }
    if !(1..=6).contains(&speed) {
        return Err(io::Error::other("unknown USB speed"));
    }
    // One attachment at a time per process, and another program's may still get in between:
    // then the write fails and the next free port is tried.
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE.lock().unwrap();
    let mut last = io::Error::other("every virtual USB port is taken");
    for _ in 0..4 {
        let mut port = None;
        for n in 0..16 {
            let file = match n {
                0 => controller.join("status"),
                n => controller.join(format!("status.{n}")),
            };
            match std::fs::read_to_string(&file) {
                Ok(s) => port = free_port(&s, speed),
                Err(_) if n > 0 => break,
                Err(e) => {
                    return Err(io::Error::new(
                        e.kind(),
                        format!("no virtual USB controller (the kernel module vhci-hcd): {e}"),
                    ));
                }
            }
            if port.is_some() {
                break;
            }
        }
        let Some(port) = port else { return Err(last) };
        // `port socket devid speed`; the device's number only shows in the port's status.
        let line = format!("{port} {} {} {speed}", kernel_end.as_raw_fd(), 1 << 16 | 1);
        match std::fs::write(controller.join("attach"), line) {
            Ok(()) => return Ok(port),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Err(e),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Attaches a device that answers at the other end of the returned stream.
pub async fn attach(speed: u32) -> io::Result<UnixStream> {
    let (ours, kernels) = std::os::unix::net::UnixStream::pair()?;
    ours.set_nonblocking(true)?;
    let kernels = OwnedFd::from(kernels);
    // SAFETY: geteuid cannot fail.
    if unsafe { libc::geteuid() } == 0 {
        tokio::task::spawn_blocking(move || attach_as_root(&kernels, speed)).await??;
    } else {
        tokio::time::timeout(Duration::from_secs(10), ask_daemon(&kernels, speed))
            .await
            .map_err(|_| io::Error::other("the glidedesk daemon does not answer"))??;
    }
    UnixStream::from_std(ours)
}

async fn ask_daemon(kernel_end: &OwnedFd, speed: u32) -> io::Result<()> {
    let daemon = UnixStream::connect(SOCKET).await.map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "attaching USB devices takes root: run the server through `glidedesk-host \
                 daemon --usb` ({e})"
            ),
        )
    })?;
    if daemon.peer_cred()?.uid() != 0 {
        return Err(io::Error::other("the USB socket is not root's"));
    }
    let line = format!("{MAGIC} {speed}\n");
    daemon
        .async_io(tokio::io::Interest::WRITABLE, || {
            send_with_fd(daemon.as_raw_fd(), line.as_bytes(), kernel_end.as_raw_fd())
        })
        .await?;
    let mut answer = String::new();
    let mut limited = tokio::io::AsyncReadExt::take(daemon, MAX_LINE as u64);
    tokio::io::AsyncReadExt::read_to_string(&mut limited, &mut answer).await?;
    match answer.trim_end().split_once(' ') {
        Some(("OK", _)) => Ok(()),
        Some(("ERR", why)) => Err(io::Error::other(why.to_owned())),
        _ => Err(io::Error::other("the glidedesk daemon gave no answer")),
    }
}

/// Takes devices to attach from the hosts of the users for whom `allowed` says so, for as
/// long as the result is awaited. Root only.
pub async fn serve_hosts(allowed: impl Fn(u32) -> bool) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let path = PathBuf::from(SOCKET);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = UnixListener::bind(&path)?;
    // Anyone may ask; who asks is checked below.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666))?;
    loop {
        let Ok((host, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        let uid = match host.peer_cred() {
            Ok(c) => c.uid(),
            Err(_) => continue,
        };
        if uid != 0 && !allowed(uid) {
            // Its request is read first: closing with it unread would lose the answer.
            let _ = tokio::time::timeout(Duration::from_secs(1), host.readable()).await;
            let _ = receive_with_fd(host.as_raw_fd());
            let _ = host.try_write(b"ERR no client of yours is connected\n");
            continue;
        }
        // One after another, and none for long: it is a line and an ioctl.
        let r = tokio::time::timeout(Duration::from_secs(5), take_one(&host)).await;
        let answer = match r.unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into())) {
            Ok(port) => {
                tracing::info!(uid, port, "USB device attached");
                format!("OK {port}\n")
            }
            Err(e) => {
                tracing::warn!(uid, %e, "USB device not attached");
                format!("ERR {e}\n")
            }
        };
        let _ = host.try_write(answer.as_bytes());
    }
}

async fn take_one(host: &UnixStream) -> io::Result<u32> {
    let (line, fd) = host
        .async_io(tokio::io::Interest::READABLE, || {
            receive_with_fd(host.as_raw_fd())
        })
        .await?;
    let speed = std::str::from_utf8(&line)
        .ok()
        .and_then(|l| l.strip_prefix(MAGIC)?.trim().parse().ok())
        .ok_or_else(|| io::Error::other("not a request"))?;
    let fd = fd.ok_or_else(|| io::Error::other("no connection came with the request"))?;
    tokio::task::spawn_blocking(move || attach_as_root(&fd, speed)).await?
}

/// Room for one descriptor's control message.
#[repr(C, align(8))]
struct ControlBuffer([u8; 64]);

fn send_with_fd(socket: RawFd, data: &[u8], fd: RawFd) -> io::Result<()> {
    let mut control = ControlBuffer([0; 64]);
    let mut iov = libc::iovec {
        iov_base: data.as_ptr().cast_mut().cast(),
        iov_len: data.len(),
    };
    // SAFETY: the message points at `iov` and `control`, both alive for the call; the
    // control buffer is aligned and has room for one descriptor.
    let n = unsafe {
        let mut m: libc::msghdr = std::mem::zeroed();
        m.msg_iov = &mut iov;
        m.msg_iovlen = 1;
        m.msg_control = control.0.as_mut_ptr().cast();
        m.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as _;
        let c = libc::CMSG_FIRSTHDR(&m);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
        libc::CMSG_DATA(c).cast::<RawFd>().write_unaligned(fd);
        libc::sendmsg(socket, &m, libc::MSG_NOSIGNAL)
    };
    match n {
        n if n < 0 => Err(io::Error::last_os_error()),
        n if n as usize == data.len() => Ok(()),
        _ => Err(io::ErrorKind::WriteZero.into()),
    }
}

fn receive_with_fd(socket: RawFd) -> io::Result<(Vec<u8>, Option<OwnedFd>)> {
    let mut control = ControlBuffer([0; 64]);
    let mut data = vec![0u8; MAX_LINE];
    let mut iov = libc::iovec {
        iov_base: data.as_mut_ptr().cast(),
        iov_len: data.len(),
    };
    let mut fd = None;
    // SAFETY: as in `send_with_fd`; each descriptor received is ours, and owned at once.
    let n = unsafe {
        let mut m: libc::msghdr = std::mem::zeroed();
        m.msg_iov = &mut iov;
        m.msg_iovlen = 1;
        m.msg_control = control.0.as_mut_ptr().cast();
        // For exactly one: the kernel closes any more.
        m.msg_controllen = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
        let n = libc::recvmsg(socket, &mut m, libc::MSG_CMSG_CLOEXEC);
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let c = libc::CMSG_FIRSTHDR(&m);
        if !c.is_null()
            && (*c).cmsg_level == libc::SOL_SOCKET
            && (*c).cmsg_type == libc::SCM_RIGHTS
            && (*c).cmsg_len as usize >= libc::CMSG_LEN(size_of::<RawFd>() as u32) as usize
        {
            let raw = libc::CMSG_DATA(c).cast::<RawFd>().read_unaligned();
            fd = Some(OwnedFd::from_raw_fd(raw));
        }
        n as usize
    };
    data.truncate(n);
    Ok((data, fd))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ports() {
        let status = "hub port sta spd dev      sockfd local_busid\n\
                      hs  0000 006 003 00010002 000003 1-1\n\
                      hs  0001 004 000 00000000 000000 0-0\n\
                      ss  0008 004 000 00000000 000000 0-0\n";
        assert_eq!(free_port(status, 3), Some(1));
        assert_eq!(free_port(status, 5), Some(8));
        assert_eq!(free_port("hub port sta\nhs 0000 006 003", 2), None);
    }

    #[test]
    fn descriptors_cross_the_socket() {
        use std::io::{Read, Write};
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let (mut far, near) = std::os::unix::net::UnixStream::pair().unwrap();
        send_with_fd(a.as_raw_fd(), b"hello", near.as_raw_fd()).unwrap();
        drop(near);
        let (data, fd) = receive_with_fd(b.as_raw_fd()).unwrap();
        assert_eq!(data, b"hello");
        std::os::unix::net::UnixStream::from(fd.unwrap())
            .write_all(b"x")
            .unwrap();
        let mut got = [0];
        far.read_exact(&mut got).unwrap();
        (&a).write_all(b"none").unwrap();
        assert!(receive_with_fd(b.as_raw_fd()).unwrap().1.is_none());
    }
}
