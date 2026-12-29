# glidedesk

<img src="assets/logo/glidedesk-512.png" alt="" width="96" align="right">

A remote desktop for Linux that aims to feel like Windows RDP, or better:

- **The whole session is GPU-rendered**: each user gets a headless GNOME Shell (Wayland)
  composited on the GPU, with no physical monitor, dummy plug or virtual display driver.
- **The desktop follows the client window**: resize the window and the remote resolution
  changes.
- **Hardware video end to end**: NVENC on NVIDIA, VA-API on AMD and Intel (Quick Sync and
  AMF on Windows; x264 on the CPU when there is no usable GPU), low-latency settings, frames
  encoded as soon as the compositor produces them, up to the client's refresh rate (144 Hz
  and more).
- **Two ways in, at the same time**:
  - **Standard RDP** (port 3389): the Windows Remote Desktop client (`mstsc`), Microsoft's
    Windows App (macOS, iOS, Android) and FreeRDP/Remmina work without installing anything.
  - **glidedesk's own low-latency protocol** (port 3391): video over UDP with Reed-Solomon
    FEC (a lost packet never stalls the picture; a lost frame is recovered without a new
    keyframe on NVENC), HEVC or H.264, everything else over TLS.
    Used by the glidedesk clients for Windows, Linux, Android and Termux.
  - **Any web browser** (port 3390): open `https://<server>:3390`, log in, done. WebRTC
    carries the same hardware-encoded video (HEVC where the browser decodes it, else H.264),
    Opus sound, and the input; WebRTC's congestion control sets the bitrate.
- **Ports, folders, devices, microphone and clipboard** go through the same encrypted session:
  forward ports either way as `ssh -L`/`-R`, mount a folder of either computer in the other, plug
  a USB device of the client into the server as in a virtual machine, copy text, pictures and
  files, or drop files on the window ([below](#ports-folders-devices-and-files)).
- **Encrypted throughout**, with post-quantum key agreement in the native protocol
  ([Security](#security)).
- **VR** (preview, Windows): play SteamVR games rendered on this PC with a Valve Index plugged
  into another one ([below](#vr-the-games-on-one-pc-the-headset-on-another-preview)).
- **No fixed bandwidth**: frames are encoded at a constant quality, so a still desktop costs
  almost nothing; only the ceiling a frame may reach follows the link, from the measured
  delay (it drops as soon as frames queue, and climbs back while the link is clean).

**Status: usable; still young.** The Linux server is tested on Ubuntu 24.04 (GNOME 46)
and 26.04 (GNOME 50) with NVIDIA GPUs (VA-API encoding on AMD and Intel through WSL only). The
clients run on Windows, Linux, Android and Termux, plus anything with Moonlight or a browser.
The Windows server is a preview (see below).

## How it works

```mermaid
flowchart LR
  subgraph server["Server: Linux or Windows"]
    desk["Desktop<br>headless GNOME on Linux,<br>the signed-in user's on Windows"]
    cap["Capture<br>PipeWire / Desktop Duplication"]
    enc["Hardware encoder<br>NVENC, VA-API, AMF, Quick Sync<br>x264 without a GPU"]
    rdp["RDP<br>3389/tcp"]
    nat["glidedesk protocol<br>3391, video over UDP + FEC"]
    web["Web, WebRTC<br>3390"]
    gs["Moonlight, GameStream<br>47984-48010"]
    desk --> cap --> enc
    enc --> rdp & nat & web & gs
  end
  subgraph clients["Clients"]
    c1["mstsc, Windows App,<br>FreeRDP, Remmina"]
    c2["glidedesk for Windows,<br>Linux, Android, Termux"]
    c3["any browser"]
    c4["Moonlight: Switch, TVs,<br>phones, PCs"]
  end
  rdp --> c1
  nat --> c2
  web --> c3
  gs --> c4
  clients -.->|"keyboard, mouse, gamepads, clipboard"| desk
```

With NVENC each frame goes from the GPU that composed it to the encoder without passing through
the CPU, and is sent as soon as the desktop changes; a still desktop sends almost nothing.

## Quick start

Files are on the [releases page](https://github.com/PabloSoage/glidedesk/releases). Pick the
server for the machine you want to reach, start it by hand to try it, then (if you like) let
it start with the system. Clients log in with the user name and password shown for each one.

**1. Start the server**

| Server | Try it (by hand) | Start with the system |
|---|---|---|
| **Linux** (Ubuntu 24.04 / 26.04, GNOME) | `glidedesk-session.sh -- glidedesk-host serve` | systemd service, every user logs in with their own account |
| **Windows 10/11** (preview) | `glidedesk-host-windows-x86_64.exe serve` | Windows service, also at the lock screen and sign-in |
| **Android phone** (preview) | the **glidedesk server** app | Shizuku (no prompt); with the ADB helper, again after each reboot |
| **An X11 display** (Termux, X desktops) | `glidedesk-host serve --x11 :0` | — |

**Linux**, by hand (take the host built for your Ubuntu; 24.04 or 26.04):

```sh
sudo apt install gnome-shell pipewire wireplumber dbus-daemon ffmpeg libopus0
chmod +x glidedesk-host-linux-x86_64-ubuntu26.04 glidedesk-session.sh
export GLIDEDESK_PASSWORD='choose-a-password'      # clients log in with your Linux user name and this
./glidedesk-session.sh -- ./glidedesk-host-linux-x86_64-ubuntu26.04 serve --gamestream
sudo ufw allow 3389/tcp && sudo ufw allow 3390 && sudo ufw allow 3391   # if ufw is on
```

**Linux**, with the system (each user logs in with their **own Linux user name and
password** and gets a GNOME session of their own, kept when they disconnect; glidedesk
clients only, see [As a system service](#as-a-system-service-preview-native-protocol-only)):

```sh
tar xf glidedesk-service-linux.tar.gz          # systemd/, pam.d/ and udev/
sudo install glidedesk-host-linux-x86_64-ubuntu26.04 /usr/local/bin/glidedesk-host
sudo install glidedesk-session.sh /usr/local/bin/
sudo cp systemd/*.service /etc/systemd/system/ && sudo cp pam.d/* /etc/pam.d/
sudo systemctl daemon-reload && sudo systemctl enable --now glidedesk
```

**Windows**, by hand (shares the signed-in user's desktop; clients log in with the Windows
user name and this password), in PowerShell:

```powershell
$env:GLIDEDESK_PASSWORD = 'choose-a-password'
.\glidedesk-host-windows-x86_64.exe serve --bind 0.0.0.0:3392 --gamestream
```

Windows asks to allow it through the firewall: allow it. (3389 is Windows' own Remote
Desktop, hence 3392.)

**Windows**, with the system, from an **administrator** PowerShell (the service runs a copy in
`C:\Program Files\glidedesk`, so the download can go afterwards):

```powershell
.\glidedesk-host-windows-x86_64.exe service install -- serve --user <you> --password 'choose-a-password' --bind 0.0.0.0:3392 --gamestream
New-NetFirewallRule -DisplayName glidedesk -Direction Inbound -Action Allow -Program "C:\Program Files\glidedesk\glidedesk-host.exe"
```

Add `--virtual-display` to serve a monitor of the client's size (needs the SudoVDA driver,
see [Virtual display](#virtual-display-the-clients-size-a-pc-without-a-monitor)); `service
uninstall` removes it.

**Android phone**: install `glidedesk-android.apk`, open **glidedesk server** (its second
icon), set a user name and password, choose Shizuku, the ADB helper or screen capture, and
press **Start** ([details](#serving-an-android-phones-own-screen-preview)).

`--gamestream` is only needed for Moonlight; for Moonlight also open 47984, 47989 and
48010/tcp and 47998-48000/udp.

**2. Connect**

| Client device | Use | How |
|---|---|---|
| Windows | `glidedesk-windows-x86_64.exe` (lowest latency) | run it, type the server and user, **Connect** |
| Windows | Remote Desktop, built in | `mstsc /v:<server>` (Windows server: `<server>:3392`) |
| Linux | `glidedesk-linux-x86_64-ubuntu24.04` or `-ubuntu26.04` | `glidedesk <server> --user <user>` |
| Linux | FreeRDP / Remmina | `xfreerdp3 /v:<server> /u:<user> /dynamic-resolution` |
| Android | `glidedesk-android.apk` | install, type server, user and password, **Low latency** |
| Termux (Android) | `glidedesk-x11-termux-aarch64` | `glidedesk-x11 --user <user> <server>` in termux-x11 ([details](#termux-android-with-termux-x11)) |
| macOS, iOS, Android | Microsoft's Windows App (RDP) | add the server as a PC |
| Any device with a browser | nothing to install | `https://<server>:3390` |
| Nintendo Switch, TVs, iOS, macOS, Android | Moonlight (server with `--gamestream`) | add the server, then on the server: `glidedesk-host pair <PIN>` (with `GLIDEDESK_PASSWORD` set) |

A Linux server started as a system service, and an Android phone, take only the glidedesk
clients (Windows, Linux, Android and Termux apps), not RDP, browsers or Moonlight. The first time, accept
the server's self-signed certificate (the glidedesk clients show its fingerprint). The details
of every server and client follow below.

## Which client?

| | `mstsc` / Windows App / FreeRDP (RDP) | glidedesk clients (native protocol) | Web browser (WebRTC) |
|---|---|---|---|
| Install | nothing (built into Windows) | one program (Windows, Linux, Android, Termux) | nothing |
| Transport | TCP (TLS) | video over UDP with FEC, the rest over TLS | WebRTC (UDP, DTLS-SRTP) |
| On a lossy link (Wi-Fi, mobile) | a lost packet stalls everything until it is resent | the picture keeps going | lost packets are sent again: fine with few losses, slower with many |
| Codec | H.264 4:2:0 | HEVC (where the client decodes it in hardware) or H.264 | HEVC (Chrome, Edge, Safari with hardware support) or H.264 |
| Decoding | the client's | on the GPU (D3D11VA on Windows, VA-API or NVDEC on Linux, MediaCodec on Android) | the browser's (GPU where available) |
| Refresh rate | the server's (`--refresh`, default 120) | the client's screen (60, 120, 144 Hz...) | the server's |
| Desktop follows the window | FreeRDP: yes. `mstsc`: not yet | yes | yes |
| Sound | yes | yes | yes (Opus) |
| Clipboard | text, formatted text, pictures and files | the same (desktop and Android clients) | text |
| Microphone | no | yes (desktop and Android clients; Windows servers with a virtual cable) | no |
| Forwarded ports, USB devices, parts of the computer | no | yes (desktop client; USB on Android too) | no |
| Folders and drives | not yet (see below) | yes, both ways (from Android, the phone's) | no |
| Printers | not yet (see below) | USB ones | no |
| Pointer | drawn by the client | drawn by the client | drawn by the browser |

Use RDP or the browser when you cannot install anything; use the glidedesk client for the
lowest latency, especially over Wi-Fi or the Internet.

## Download

Prebuilt binaries are on the [releases page](https://github.com/PabloSoage/glidedesk/releases):

| File | What |
|---|---|
| `glidedesk-host-linux-x86_64-ubuntu24.04` | the server for Ubuntu 24.04 (GNOME 46, FFmpeg 6), x86-64 |
| `glidedesk-host-linux-x86_64-ubuntu26.04` | the server for Ubuntu 26.04 (GNOME 50, FFmpeg 8), x86-64 |
| `glidedesk-session.sh` | starts the headless GNOME session the server runs in |
| `glidedesk-service-linux.tar.gz` | the systemd units and PAM files to run the Linux server as a system service, and the udev rule to share USB devices from a Linux client |
| `glidedesk-host-windows-x86_64.exe` | the server for Windows 10/11 (preview: shares the signed-in user's desktop) |
| `glidedesk-windows-x86_64.exe` | desktop client for Windows |
| `glidedesk-vr-windows-x86_64.zip` | VR, both sides ([preview](#vr-the-games-on-one-pc-the-headset-on-another-preview)): extract the whole folder on each PC |
| `glidedesk-linux-x86_64-ubuntu24.04`, `glidedesk-linux-x86_64-ubuntu26.04` | desktop client for Linux (Wayland or X11; uses the system FFmpeg: 6 on 24.04, 8 on 26.04) |
| `glidedesk-android.apk` | Android client (RDP or native protocol) |
| `glidedesk-x11-termux-aarch64` | client for Termux with termux-x11 (Android, arm64) |
| `glidedesk-x11-linux-x86_64` | the same small X11 client for Linux machines without a GPU |

**Updates** (from 0.6.1): the Android app and the desktop client ask GitHub for a newer release
when they open. The app shows what changed, downloads the APK and hands it to the installer you
choose; the desktop client links to the release page. Both can be turned off (on the first screen
of the app; in **Show options > Advanced** on the desktop) or asked by hand. The servers and the
VR programs do not check.

## Server

Requirements: Ubuntu 24.04 (GNOME 46) or 26.04 (GNOME 50); other distributions with GNOME 46+
should work when built from source. For hardware encoding, the NVIDIA driver (570 or later)
or Mesa / Intel media VA-API drivers.

```sh
sudo apt install gnome-shell pipewire wireplumber dbus-daemon ffmpeg libopus0
chmod +x glidedesk-host-linux-x86_64-ubuntu26.04 glidedesk-session.sh
# Your Linux user name and a password for remote clients (not your login password,
# unless you want it to be):
export GLIDEDESK_PASSWORD='choose-a-password'
./glidedesk-session.sh -- ./glidedesk-host-linux-x86_64-ubuntu26.04 serve
```

`glidedesk-session.sh` starts a private headless GNOME Shell on its own D-Bus session (it does
not touch a desktop session you may already have) and runs the server next to it. Clients log
in with your Linux user name and `GLIDEDESK_PASSWORD`.

Open the ports if a firewall is active: **3389/tcp** (RDP), **3391/tcp + 3391/udp**
(native protocol) and **3390/tcp + 3390/udp** (web client), e.g.
`sudo ufw allow 3389/tcp && sudo ufw allow 3391 && sudo ufw allow 3390`.

Useful options of `serve` (`--help` lists them all):

| Option | Default | |
|---|---|---|
| `--encoder auto\|nvenc\|vaapi\|software` | `auto` | NVENC if there is an NVIDIA GPU, else VA-API, else x264; an encoder that cannot do HEVC (or hangs on it) serves H.264 |
| `--max-bitrate BPS` | none | a ceiling for metered or slow links (e.g. `8000000` for mobile data); without it the link decides |
| `--no-fps-adapt` | off | keep the full frame rate on slow links; by default a low ceiling for the picture size also lowers the frame rate (down to 15 fps) so frames stay sharp |
| `--refresh HZ` | 120 | refresh rate for RDP clients (native clients use their own screen's) |
| `--bind`, `--native-bind`, `--web-bind` | `0.0.0.0:3389`, `0.0.0.0:3391`, `0.0.0.0:3390` | addresses; `--no-native` and `--no-web` turn those off |
| `--avc444` | off | full-chroma AVC444 for RDP clients (experimental: `mstsc` shows it blurred) |
| `--region-quality` | off | NVENC: small updates (typing, menus) at a lower QP than the rest, from GNOME's damage rectangles |
| `--yuv444` | off | HEVC 4:4:4 for native clients started with `--yuv444` (NVENC on a GPU that encodes it; others get 4:2:0) |
| `--x11 :0` | | serve an existing X11 display instead of a GNOME session (see Termux below) |
| `--gamestream` | off | also answer Moonlight clients (see below) |
| `--usb` | off | let native clients plug their USB devices in ([below](#ports-folders-devices-and-files)) |
| `--no-folders` | | do not mount clients' folders, nor share the server user's |
| `--no-port-forward`, `--forward-public` | | refuse forwarded ports; or let `-R` listen on the network too, not only on loopback |

The TLS certificate is self-signed, created in `~/.config/glidedesk/` on first start.

### Vulkan Video encoder (experimental)

A build with `--features vulkan-video` adds `--encoder vulkan`: H.264 (and HEVC where the
driver offers it) through Vulkan Video (`VK_KHR_video_encode_queue`), on AMD, Intel and
NVIDIA alike. It is never picked by `auto`. `--gpu N` chooses the N-th Vulkan device that can
encode (the log lists them). Frames are converted to NV12 on the CPU and copied to the GPU, as
with VA-API; full-chroma AVC444 is not offered. Drivers that expose it:

- NVIDIA 550 or later (Linux and Windows).
- AMD with Mesa's radv: H.264/HEVC encode since Mesa 24.1, built with the `h264enc` and
  `h265enc` video codecs; some releases and GPUs still hide it behind
  `RADV_PERFTEST=video_encode`.
- Intel with Mesa's anv (and Intel's Windows driver): availability depends on the Mesa release
  and the GPU generation.

`vulkaninfo | grep video_encode` shows whether a driver offers it. To check one:
`cargo test --release -p glidedesk-host --features vulkan-video vulkan_encodes_frames -- --ignored --nocapture`.

### Apps instead of the whole desktop

List apps in `~/.config/glidedesk/apps.conf` (Windows: `%APPDATA%\glidedesk\apps.conf`), one
per line:

```text
# Name = command line, run in the session
Firefox = firefox
Terminal = gnome-terminal
```

A client that asks for one (`glidedesk <server> --app Firefox`, the **App** field of the
connection window, or `app = "Firefox"` in a `.glidedesk` profile) gets it started in the
session, and the session ends when the app does. An app that is already running is reused. On
Windows the app's window is maximized. On GNOME it opens as a normal window on the desktop; for
a host that serves only apps, start the session with GNOME Kiosk instead (every window full
screen, no desktop): `glidedesk-session.sh --kiosk -- glidedesk-host serve` (package
`gnome-kiosk`). The native protocol, the web page and Moonlight can choose an app; RDP clients
get the desktop (IronRDP does not pass on the client's alternate shell). Apps that start another
process and exit at once (launchers) keep the session open.

### Moonlight

With `--gamestream` the server listens on 47989/tcp and 47984/tcp like Sunshine, so Moonlight
(desktop, Android, iOS, TVs, Nintendo Switch, …) can find it and pair. Add the server in
Moonlight, which shows a PIN, and type it on the server:

```sh
GLIDEDESK_PASSWORD='...' glidedesk-host pair 1234    # without a PIN: lists who is waiting
```

When Sunshine (or another GameStream server) already has the usual ports, start the server
with `--gamestream-port 57989` (the other ports move with it), add it in Moonlight as
`<server>:57989`, and pair with `glidedesk-host pair --port 57989 1234`.

Paired clients see the apps from `apps.conf` (plus **Desktop**) and can stream them: video in
H.264 or HEVC at the resolution, frame rate and bitrate chosen in Moonlight, stereo, 5.1 or 7.1
sound, keyboard and mouse. Streaming also uses 48010/tcp (RTSP), 47998/udp (video), 47999/udp
(control and input) and 48000/udp (sound). Video carries 20% Reed-Solomon parity, as Sunshine's,
so lost packets are rebuilt on Wi-Fi. Input, sound and video are encrypted
(video only by clients that can: Moonlight from 2024 on). On GNOME the session's sound output is 7.1, so games and players can
send surround; RDP and browsers get it mixed down to stereo.

Each controller on the client becomes a virtual Xbox 360 pad in the session, with rumble going
back to the client. On Linux, a controller with motion sensors (or a PlayStation one) becomes a
virtual DualSense instead, made through UHID so the kernel's `hid-playstation` driver gives games
its gyroscope and accelerometer; if that fails it falls back to an Xbox 360 pad without motion.
This needs write access to `/dev/uinput` and, for the DualSense, `/dev/uhid`; both are root's
only by default. Udev rules like Sunshine's give them to a group:

```sh
printf '%s\n' \
  'KERNEL=="uinput", SUBSYSTEM=="misc", OPTIONS+="static_node=uinput", GROUP="uinput", MODE="0660"' \
  'KERNEL=="uhid", SUBSYSTEM=="misc", OPTIONS+="static_node=uhid", GROUP="uinput", MODE="0660"' |
  sudo tee /etc/udev/rules.d/60-glidedesk-uinput.rules
sudo groupadd -f uinput && sudo usermod -aG uinput "$USER"   # then log in again
sudo udevadm control --reload
sudo udevadm trigger --name-match=uinput && sudo udevadm trigger --name-match=uhid
```

Anyone in that group can create input devices, so add only the user the server runs as. Without
the `uhid` rule, controllers still work as Xbox 360 pads, only without motion. On Windows the
pads need the [ViGEmBus](https://github.com/nefarius/ViGEmBus/releases) driver and are always
Xbox 360 pads, without motion. Touch works with several fingers on GNOME (on X11 and Windows the
first finger moves the mouse), and a pen works as the pointer.

If the "Stop screen sharing" button in GNOME's top bar is pressed, the server starts a new
session by itself within about a second; clients stay connected. Windows that were full
screen or maximized come back as normal windows (Mutter moves them off the closed monitor).

### As a system service (preview, native protocol only)

Instead of starting the server by hand in a session, `glidedesk-host daemon` can run as a
systemd service: clients then log in with **their own Linux user name and password**, and
each user gets a headless GNOME session of their own, started on their first login and kept
when they disconnect (the next login takes it over). As root:

```sh
tar xf glidedesk-service-linux.tar.gz        # from the release (scripts/systemd and scripts/pam.d here)
install glidedesk-host-linux-x86_64-ubuntu26.04 /usr/local/bin/glidedesk-host
install glidedesk-session.sh /usr/local/bin/  # scripts/dev-session.sh when built from source
cp systemd/*.service /etc/systemd/system/
cp pam.d/* /etc/pam.d/                        # Fedora, Arch: see the files
systemctl daemon-reload && systemctl enable --now glidedesk
```

To remove it: `systemctl disable --now glidedesk`, then delete those files. With `--usb`
(`systemctl edit glidedesk`) users can plug in the USB devices of their own computer.

The daemon listens on 3391 (TCP and UDP) and checks passwords through PAM; system accounts
(below uid 1000) and root cannot log in. A session runs as
`glidedesk-session@USER.service` (`systemctl stop glidedesk-session@USER` ends it,
`journalctl -u glidedesk-session@USER` shows its log). The certificate clients pin is in
`/var/lib/glidedesk/`. With several GPUs, `--gpus 0,1` (CUDA devices) or
`--gpus /dev/dri/renderD128,/dev/dri/renderD129` (VA-API) gives each new session the GPU
with the fewest sessions, and `--pin-gpu USER=INDEX` keeps a user on one of them (add them
with `systemctl edit glidedesk`). GNOME Shell itself still draws every session on its
primary GPU; if a session on another GPU shows no picture, add `GLIDEDESK_NO_DMABUF=1` to
the session unit (`systemctl edit glidedesk-session@`), which copies frames through memory.

Not in this mode yet: RDP (its NLA has to check the password itself, which PAM does not
allow), the web client and Moonlight; they keep working from a plain `serve` in a user
session, with `--no-native` since the daemon holds 3391.

## Clients

### Windows: Remote Desktop (`mstsc`)

`mstsc /v:<server>`, user name = your Linux user, password = `GLIDEDESK_PASSWORD`. Accept the
self-signed certificate the first time. Full screen works; resizing the `mstsc` window does
not change the remote resolution yet (FreeRDP's `/dynamic-resolution` does).

Sound and the clipboard (text and files) work over RDP. The client's drives and
printers are not offered in the session yet: the IronRDP version glidedesk is built on never
tells the client that the user has logged on (`PAKID_CORE_USER_LOGGEDON`), which FreeRDP (and,
as the protocol describes, `mstsc`) waits for before announcing them, and it keeps the kind of
each announced device to itself. Newer IronRDP has both; the plan for drives is then a folder
in the session (a FUSE mount, as xrdp does). Printing will stay limited even so: `mstsc`
prints through Easy Print (XPS over a channel of its own, which IronRDP does not implement)
or wants data in the printer driver's own language, so only clients that take PDF or
PostScript, such as FreeRDP printing through CUPS, could get print jobs.

### Windows and Linux: `glidedesk`

Started with no arguments it opens a connection window in the manner of `mstsc`: computer
(with the recent ones), user, and the options in tabs (protocol and port, size and full
screen, codec, GPU, sound, clipboard, trusted servers). The options can be saved as a
`.glidedesk` file and opened again, or given on the command line:

```sh
glidedesk                                    # the connection window
glidedesk work.glidedesk                     # a saved connection
glidedesk <server> --user <user>             # native protocol (UDP), the default
glidedesk <server> --user <user> --rdp       # RDP instead
glidedesk <server> --user <user> --fullscreen --width 1920 --height 1080
```

On Windows it asks for the password with the standard Windows sign-in dialog and can remember
it (Credential Manager); a wrong password is forgotten. A shortcut with those arguments is all
you need. On Linux give it with `--password` or the `GLIDEDESK_PASSWORD` variable. The window
menu (right click on the title bar) has **Full screen** and **Show log**; the log is in
`%LOCALAPPDATA%\glidedesk\glidedesk.log` (Linux: `~/.local/state/glidedesk/glidedesk.log`).

The remote desktop takes the window's size and follows it when you resize. Video is decoded
on the GPU (D3D11VA on Windows, with NVIDIA, AMD and Intel alike; VA-API or NVDEC on Linux),
in HEVC when the GPU decodes HEVC, else H.264; without a usable GPU decoder FFmpeg decodes in
software. `--software-decode` forces the CPU (and H.264). With more than one GPU, `--gpu amd`,
`--gpu intel` or `--gpu nvidia` picks the one that decodes and draws (a laptop's integrated GPU,
say); the picture still shows on whichever screen the window is on. `--codec h264` or
`--codec hevc` overrides the automatic choice; `--no-clipboard` keeps the clipboard local.
`--yuv444` asks a server started with `--yuv444` for HEVC 4:4:4 (sharp coloured text); FFmpeg
decodes it on VA-API or NVDEC where the GPU can, in software otherwise (on Windows, that is
without an NVIDIA GPU: D3D11VA has no HEVC 4:4:4 in FFmpeg).

`--monitors all` (or `--monitors 1,2`, numbered left to right as the log lists them; the
**Monitors** field of the connection window) spreads the desktop over several monitors of this
computer, like `mstsc /multimon`: a full-screen window on each, each a monitor of the remote
desktop with its own video stream. It needs the native protocol and a GNOME server of this
version; other servers show one monitor.

The first connection to a server shows the SHA-256 fingerprint of its certificate and asks
whether to trust it, before any password is sent; the answer is remembered
(`%APPDATA%\glidedesk\known_hosts.toml`; on Linux, `~/.config/glidedesk/known_hosts.toml`,
where there is no dialog yet and the first certificate is trusted). A server that later shows
a different certificate is refused until it is forgotten (the **Advanced** tab of the
connection window). `--fingerprint <hex>` pins one without asking. To read it on the server:
`openssl x509 -in ~/.config/glidedesk/cert.pem -outform der | sha256sum`.

### Ports, folders, devices and files

With the native protocol. All of these can be given on the command line, saved in a `.glidedesk`
file, or added and removed during the session in the **Ports, devices and folders** window
(Ctrl+Alt+P, or the window menu on Windows), which also shows what is using them.

```sh
glidedesk <server> --user <user> -L 8080              # the server's port 8080, here
glidedesk <server> --user <user> -L 5432:db.lan:5432  # a machine the server can reach
glidedesk <server> --user <user> -R 3000              # this computer's port 3000, there
glidedesk <server> --user <user> --usb 1-4            # a USB device: bus-port or vendor:product
glidedesk <server> --user <user> --folder ~/Documents # this computer's folder, in the server
glidedesk <server> --user <user> --folder server:/srv # the server's folder, in this computer
```

They listen on loopback unless an address is given, and share one connection of their own,
which must be post-quantum: with an older server the ports stay closed.

**Folders.** A folder, or a whole disk by its root, is mounted in the other computer while the
session lasts and works there with any program: on a drive letter on Windows, in
`~/glidedesk/<name>` on Linux. Repeat `--folder` for more; `here-ro:PATH` and `server-ro:PATH` let
nobody write. Reads run ahead and writes do not wait for each other, so a distant server is
nearly as fast as its link; saving a file (`fsync`, closing it) waits until the other side has it,
and says so if it could not. Nothing outside the folder can be reached, not even through a
symbolic link. If the connection ends, what was being written fails, as with a disk that is
pulled out, and the folder comes back with the next one. A change made by the other computer
is seen within a second.

| | Needs |
|---|---|
| Sharing one | nothing: the user's own permissions |
| Mounting it on Linux | FUSE (package `fuse3`, in every desktop) |
| Mounting it on Windows | [WinFsp](https://winfsp.dev) (`winget install WinFsp.WinFsp`) |

For a disk that is not mounted, `--usb disk:` below gives it whole instead, with its own file
system.

**USB.** The device leaves this computer and appears on the server as if plugged in there,
until you let go of it or disconnect: storage, printers, serial adapters, security keys, or a
whole Bluetooth adapter (with everything paired to it). Its drivers run on the server, so the
latency of the link matters: cameras and sound cards want a LAN. A shared device reaches the
server's kernel and all of its users, which is why it is off until the server runs with
`--usb`.

| | Needs |
|---|---|
| Client on Linux | access to the device: `scripts/udev/70-glidedesk-usb.rules` (in `glidedesk-service-linux.tar.gz`), or root |
| Client on Windows | [usbipd-win](https://github.com/dorssel/usbipd-win), with the device bound (`usbipd bind`). Its installer opens port 3240 to the network, unencrypted; glidedesk only uses it from the same computer, so disable that firewall rule |
| Client on Android | nothing: the USB button, and Android's own permission |
| Server on Linux | the kernel's `vhci-hcd` module, and root: the daemon with `--usb` does it for its sessions |
| Server on Windows | [usbip-win2](https://github.com/vadimgrn/usbip-win2) |

**Parts of the computer.** What is not on USB is presented as the USB device that does the
same, with drivers the server's system already has, so a Raspberry Pi can lend its hardware to
a desktop elsewhere. `--usb` takes these too, and the window lists them:

| `--usb` | On the server | Client needs |
|---|---|---|
| `bluetooth` or `bluetooth:hci0` | a Bluetooth adapter (no call audio) | Linux, root |
| `serial:/dev/ttyS0` | a serial port, `/dev/ttyACM0` or COM (TX, RX, DTR, RTS, break) | Linux, access to the port |
| `i2c:1` | an I2C bus (Linux servers) | Linux, access to `/dev/i2c-1` |
| `gpio:0`, `gpio:0=17+27` | a GPIO chip with those lines (Linux servers): outputs, inputs and edges | Linux, access to `/dev/gpiochip0` |
| `camera` | a webcam, up to 1080p | Linux with `rpicam-vid` |
| `disk:/dev/sdb`, `disk:2`, `disk:file.img` | a USB drive, block by block | the disk unmounted (offline on Windows), root or administrator |

`disk-ro:` instead of `disk:` lets nobody write. The kernel's driver for GPIO (`dln2`) is in
Ubuntu's and Debian's x86 kernels, but not in Raspberry Pi OS or WSL.

**Clipboard.** Text, formatted text, pictures and files, both ways, between Linux, Windows and
Android (Android: text, formatted text and files). `--no-clipboard` turns it off.

**Microphone.** `--microphone`, its box in the connection window, or Ctrl+Alt+M during the
session: the session gets a microphone with this computer's sound, for calls and dictation,
while it is on. Android has a button for it. Linux servers, GNOME and X11, make it the
default input. Windows servers need a virtual cable, [VB-Cable](https://vb-audio.com/Cable/) for
example (Steam's streaming microphone does too): choose its output as the microphone there, and
keep another device as the server's default output, whose sound is what the client hears. Wear
headphones: the desktop client has no echo cancellation.

**Sending files.** Drop files or folders on the client's window, or share them from any
Android app to glidedesk, and they land in the server user's downloads folder. The other way,
in a terminal of the session: `glidedesk-host send FILE...`. A file never replaces another of
the same name, and Windows marks what arrives as coming from another computer.

### Any browser

Open `https://<server>:3390` (accept the self-signed certificate the first time), enter the
user name and `GLIDEDESK_PASSWORD`. The desktop takes the browser window's size; **Full
screen** (top right, where the frame rate and bitrate also show) also captures keys such as
Alt+Tab where the browser allows it (Chrome, Edge). Works on phones and tablets too.

### Android

Install `glidedesk-android.apk`, enter the server, user and password, and choose **Low
latency** (native protocol, hardware HEVC/H.264 decoding, the phone's refresh rate) or plain
RDP. Touch moves the pointer; the keyboard button opens the on-screen keyboard, the USB button
plugs a device connected to the phone into the server, the folder button mounts one of the
phone's folders, or all its files, in the session (read-only if you want), the microphone button
gives the session the phone's, and other apps can share files to it. The session stays open while
you use another app, with a notification to disconnect it.

### Termux (Android) with termux-x11

A small client that draws into an X11 display, for phones and tablets where you already use
[Termux](https://termux.dev) and [termux-x11](https://github.com/termux/termux-x11):

```sh
pkg install x11-repo && pkg install termux-x11-nightly pulseaudio
pulseaudio --start --exit-idle-time=-1
termux-x11 :0 &        # then open the Termux:X11 app
chmod +x glidedesk-x11-termux-aarch64
DISPLAY=:0 GLIDEDESK_PASSWORD='...' ./glidedesk-x11-termux-aarch64 --user <user> <server>
```

It fills the screen (`--width`/`--height` for a window), plays sound through PulseAudio
(`--mute` to turn it off), and takes `--rdp` too. The same program runs on any X11 desktop
(`glidedesk-x11-linux-x86_64`).

## Serving an X11 display (Termux, X11 desktops)

The server can also share an existing X11 display instead of starting a GNOME session: an
XFCE desktop in termux-x11 on a phone, or a Linux desktop running on X.

```sh
# Termux: build it on the device (no prebuilt binary yet)
pkg install rust clang ffmpeg pulseaudio
cargo build --release -p glidedesk-host --no-default-features --features x11
GLIDEDESK_PASSWORD='...' target/release/glidedesk-host serve --x11 :0 --encoder software --user phone
```

The display keeps its own size (termux-x11 changes it when the phone rotates, and the clients
follow); input goes through XTEST, sound through PulseAudio. Give `--user`: the user name
otherwise comes from `$USER`, which Termux may leave unset (the server would then expect an
empty one, which the Android client cannot send).

## Serving an Android phone's own screen (preview)

The Android app can also share the phone itself with any glidedesk client (low latency
mode): open **glidedesk server** (a second launcher entry), set a user name and password,
choose how, and press Start. Clients connect to the phone's address, port 3391 (TCP and
UDP), and trust its certificate the first time (its fingerprint is shown in the app).

| How | Setup | What you get |
|---|---|---|
| **Shizuku** (recommended) | install [Shizuku](https://shizuku.rikka.app), start it (wireless debugging, or root), allow glidedesk in it | no prompt; a copy of the screen or a display of its own at the client's size; real touch, mouse wheel and keyboard |
| **ADB helper** | run the command the app shows (again after a reboot, or when the app was closed) from a computer or from Termux connected to the phone's wireless debugging (`pkg install android-tools`, `adb pair`, `adb connect`) | the same as Shizuku |
| **Screen capture** | nothing; for input, turn on *glidedesk server input* in the accessibility settings | Android asks each time; a copy of the screen; taps and swipes, Back, Home, Recents, typing into text fields |

With the helper, the left button is a finger, the right one Back, the middle one Home, the
side ones Recents and the notifications. The video is H.264, or HEVC where the phone has a
hardware HEVC encoder. No sound or clipboard yet.

## Serving a Windows desktop (preview)

The server also runs on Windows 10/11 and shares the desktop of the signed-in user: Desktop
Duplication for the picture, NVENC, Quick Sync or AMF for the video (x264 without them), the
default output for sound, the clipboard (text and, with RDP clients, files), Moonlight with `--gamestream` and gamepads through ViGEmBus. When the desktop is drawn on the NVENC GPU
(also inside a Remote Desktop session on Windows Server with an NVIDIA GPU), frames go to the
encoder without leaving the GPU. Clients connect with the native protocol, RDP or a browser (`https://<PC>:3390`).

```powershell
$env:GLIDEDESK_PASSWORD = '...'
glidedesk-host serve --bind 0.0.0.0:3392    # 3389 belongs to Windows' own Remote Desktop
```

The user name is the Windows one. Allow the program in the firewall (3391 TCP and UDP, 3390 TCP and UDP for browsers, and
the RDP port). Run like this it is an ordinary program: it cannot see or drive the lock screen
or UAC prompts (run it as a service for that, below), and without `--virtual-display` the
desktop keeps the monitor's size (with several monitors, the primary one is shared) and the
PC needs a monitor or a dummy plug. Inside a Remote Desktop session it works only while that
session is shown: a minimized `mstsc` window stops its drawing.

### As a service: lock screen, sign-in and UAC

Installed as a service, the host starts with Windows and runs as SYSTEM in the console
session, so the lock screen, the sign-in screen and UAC prompts are shown and can be used,
also before anyone has signed in. From an administrator PowerShell:

```powershell
.\glidedesk-host-windows-x86_64.exe service install -- serve --user <you> --password '...' --bind 0.0.0.0:3392
.\glidedesk-host-windows-x86_64.exe service uninstall
```

`service install --ctrl-alt-del -- serve ...` also lets clients send Ctrl+Alt+Del, for computers
that ask for it to sign in: in the desktop client it is Ctrl+Alt+End, as in Remote Desktop. It
sets the Windows policy that allows it (`SoftwareSASGeneration`, for services), and uninstalling
puts back the one there was.

Everything after `--` is the `serve` command line; the service does not see your shell's
environment, so give options as arguments (a `GLIDEDESK_PASSWORD` set in the shell is saved
with them). `--user` is needed: the service's own account name is no use for logging in.
The program copies itself to `C:\Program Files\glidedesk\glidedesk-host.exe` and the service
runs that copy, which only administrators can change. Installing again updates it and the
arguments, and restarts the service. The arguments are kept in
`%ProgramData%\glidedesk\service.args`, and both the service and the host log to
`%ProgramData%\glidedesk\host.log`; both files are readable only by administrators. When the
console session changes (signing out, switching users) the host is restarted there, which
drops the connection for a moment. Files are read and written as the signed-in user, and a
short process of theirs reads the clipboard, which Windows does not show whole to SYSTEM. The firewall does not ask for a service: allow the program
yourself, e.g. `New-NetFirewallRule -DisplayName glidedesk -Direction Inbound -Program
"C:\Program Files\glidedesk\glidedesk-host.exe" -Action Allow`. As a service the host cannot start the apps of
`apps.conf` (they would run as SYSTEM), and its state folder is SYSTEM's
(`C:\Windows\System32\config\systemprofile\AppData\Roaming\glidedesk`): clients see a new
certificate and Moonlight pairs again.

The host asks for realtime GPU priority, so that a game keeping the GPU busy does not delay
the stream; as a service (or as administrator) it gets it. `GLIDEDESK_GPU_PRIORITY=high` stops
at high priority (Sunshine does so on NVIDIA GPUs with hardware-accelerated GPU scheduling,
where realtime has frozen the encoder); for the service it has to be a system environment
variable, which services see after Windows restarts.

### Virtual display: the client's size, a PC without a monitor

With `--virtual-display` the host adds a virtual monitor of the client's size and refresh
rate, serves it instead of the physical ones, follows the client's resizes and removes it 30 s
after the client leaves (another client brings it back). It needs the
[SudoVDA](https://github.com/SudoMaker/SudoVDA) virtual display driver (MIT), installed
separately. It has no installer of its own: [Apollo](https://github.com/ClassicOldSong/Apollo)'s
installer puts it in (`drivers\sudovda\install.bat`, which also trusts the driver's own
certificate); uninstalling Apollo afterwards asks whether to remove the driver too: answer
No, so that Apollo's service does not run beside glidedesk. Without the driver the host says
so and serves the monitors. With NVENC the host asks the driver to draw the virtual monitor
on the encoder's GPU, so that frames go to NVENC without leaving it. With a physical monitor
too, the virtual one extends the desktop: windows on it are not seen on the physical one. The
driver's settings (its watchdog, the GPU by name) are in `HKLM\SOFTWARE\SudoMaker\SudoVDA`.

## VR: the games on one PC, the headset on another (preview)

SteamVR and the game run on the PC with the fast GPU; a Valve Index is plugged into another
one, a laptop for example, that only decodes video. The game sees an Index with its
controllers: poses, buttons, finger tracking, vibration, trackers, sound and the headset's own
lenses and refresh rate (80 to 144 Hz) are the real ones, from the other side.

| | PC that renders | PC with the headset |
|---|---|---|
| System | Windows 10/11, SteamVR | Windows 10/11, SteamVR |
| GPU | NVIDIA with NVENC HEVC (two encoders, as in an RTX 5070 Ti, share each frame) | one that decodes 10-bit HEVC (`--eight-bit` if it does not) and has the DisplayPort the Index needs |
| Network | gigabit cable | gigabit cable (the Index is wired anyway) |

Both sides use the same folder, `glidedesk-vr` (in `glidedesk-vr-windows-x86_64.zip`): extract
it on each PC and keep its files together. Opening
`glidedesk-vr.exe` with a double click asks what the computer is for; or, on the command line:

```powershell
# On the PC that renders, once, with SteamVR closed. Asks for a password.
glidedesk-vr host install
# Then start SteamVR there: it waits for the headset. Unlock the PC (see below).

# On the PC with the headset, with its SteamVR set up as always:
glidedesk-vr connect <the other PC>
```

Allow `vrserver.exe` in the Windows firewall of the first PC when it asks (port 3392, TCP and
UDP). The first connection shows the certificate's fingerprint, as SSH does.

- **System button**: the one of the real controllers opens the menu of the SteamVR beside the
  headset. For the menu of the PC that renders, hold **A and B** of one controller for half a
  second.
- **A flat greenish picture**: Windows is locked on the PC that renders, and SteamVR covers the
  headset's picture then. Unlock it.
- **Room**: the limits of the play area are drawn by the PC with the headset; do the room setup
  there.
- `--resolution` (percent), `--bitrate` (most Mbit/s, 200 by default), `--edges` (sharpness kept
  at the sides) trade quality for time. Every second the client prints where the time goes:
  the game, the encoder, the network, the decoder and the wait for the display.
- `glidedesk-vr host uninstall` takes the driver out of SteamVR.

Without a headset, `glidedesk-vr connect <host> --simulate` pretends to be one that looks
around, and `glidedesk-vr host test` sends a test picture without SteamVR: together they
measure a network and a pair of GPUs.

How it keeps up: SteamVR renders with the head pose the client predicts for the moment the
picture will be seen, from the delay it measures frame by frame; SteamVR beside the headset
corrects what is left at the last moment (each picture carries the pose it was drawn with), so
looking around does not depend on the network. The sides of each eye, blurred by the lenses
anyway, are sent with less detail (about half the pixels), lost packets are rebuilt from
parity, and a lost frame does not need a keyframe.

**Tested so far**: the whole path through the real SteamVR on one PC (RTX 5070 Ti rendering, a
simulated headset decoding on an RTX 2060 SUPER, network over loopback), at 90 Hz through
SteamVR and up to 144 Hz with the test picture; and two PCs over gigabit Ethernet, with the
simulated headset on a 2017 integrated GPU (Intel HD 630), up to 144 Hz with the test picture
(22 to 31 ms from movement to picture). **Not yet**: a real headset, whose SteamVR also needs
some of that GPU, and laptop GPUs.

## Over the Internet

The bitrate follows the link by itself (see above), and when the link is too slow for the
picture size the frame rate drops too (to 15 fps at the least) rather than every frame
blurring; `--max-bitrate` caps it for metered links. For the lowest latency over the
Internet use the glidedesk clients: their video goes over UDP with error correction, where
RDP's TCP stalls on every lost packet. When the connection is lost they look for the server
for up to ten minutes and go on with the same session, forwarded ports included.

Measured on a simulated network (720p at 60 Hz, software encoder, `scripts/test/network.py`,
which also runs on every push; Chrome drawing without a GPU), frames a second shown:

| Network | glidedesk client | Chrome |
|---|---|---|
| No losses | 60 | 55 |
| 1 % lost | 60 | 53 |
| 5 % lost | 60 | 30 |
| 15 % lost | 51 | 20 |
| 100 ms round trip | 56 | 57 |
| 50 ms round trip, jitter and 1 % lost | 58 | 55 |
| 300 ms round trip | 49 | not measured |
| 3 Mbit/s | 40 | not measured |

And on a real one, a Windows laptop away from home over WireGuard (about 60 ms round trip and
14 Mbit/s): 54 frames a second at 720p and 44 at 1080p, where the software encoder was the limit,
with nothing lost, and a median of 86 ms from a key to its picture.

### Through WireGuard (recommended)

A [WireGuard](https://www.wireguard.com/) tunnel needs one UDP port open and keeps the
server's own ports off the Internet. On the server (`/etc/wireguard/wg0.conf`, keys from
`wg genkey | tee private.key | wg pubkey > public.key` on each side):

```ini
[Interface]
Address = 10.66.0.1/24
ListenPort = 51820
PrivateKey = <server private key>

[Peer]
PublicKey = <client public key>
AllowedIPs = 10.66.0.2/32
```

On the client (the WireGuard app on Windows, Android, macOS and iOS, or `wg-quick` on Linux):

```ini
[Interface]
Address = 10.66.0.2/32
PrivateKey = <client private key>

[Peer]
PublicKey = <server public key>
Endpoint = <your public address or DNS name>:51820
AllowedIPs = 10.66.0.1/32
PersistentKeepalive = 25
```

Start it on the server with `sudo systemctl enable --now wg-quick@wg0`, forward **51820/udp**
on the router to the server, and connect every client to `10.66.0.1` as on a LAN: native
protocol, RDP, the browser and Moonlight all work through it. The native protocol's datagrams
(about 1.2 kB) fit WireGuard's default MTU, so nothing is fragmented. Tailscale and other
WireGuard-based VPNs work the same way.

### Forwarding ports

Without a VPN, forward on the router the ports of the clients you use, to the server:

| Clients | Ports |
|---|---|
| glidedesk (native) | 3391/tcp and 3391/udp: the same port number for both (login and control over TCP, video and sound over UDP) |
| RDP (`mstsc`, FreeRDP) | 3389/tcp; also 3389/udp for RDP's UDP transport |
| Moonlight (`--gamestream`) | 47984, 47989 and 48010/tcp; 47998, 47999 and 48000/udp |

If you can log in but the client says *no video: UDP from the server does not arrive*, the TCP
port passes and the UDP one does not: open 3391/udp as well. A server inside WSL 2 with mirrored
networking gives the same, as its answers leave from another port and firewalls drop them.

The browser client is not reachable through port forwarding: its media goes to the address
the server sees on its own side of the router, so use a VPN for it (or a server with a public
address). Anything forwarded is open to the whole Internet behind just a password (wrong
passwords are slowed down per address), so prefer WireGuard.

glidedesk does not open router ports itself with UPnP or NAT-PMP: a remote desktop should
not become reachable from the Internet without you deciding it, many routers have UPnP off
(or are behind the provider's carrier-grade NAT, where it cannot help), and a forwarding rule
or a VPN you set up yourself stays the same across restarts.

## Security

The whole session is encrypted, whatever the client; the only exception is the video of
Moonlight versions from before 2024. What protects each part:

| | Encryption | Key agreement | Who the server is |
|---|---|---|---|
| Native: login, input, clipboard, files | TLS 1.3 | X25519 + ML-KEM-768 (post-quantum) | certificate pinned on first use, or `--fingerprint` |
| Native: video, sound, microphone | ChaCha20-Poly1305 with its own key per session, sent inside that TLS; replays are dropped | the same | the same |
| Native: forwarded ports, folders, USB devices | a second TLS 1.3 connection, refused unless post-quantum | the same | the same |
| RDP | TLS, only with NLA; never RDP's own encryption | what the client offers | what the client checks (`mstsc` asks) |
| Browser | HTTPS and DTLS-SRTP | classical for the media: browsers offer nothing else | self-signed, or `--tls-cert` |
| Moonlight (`--gamestream`, off by default) | HTTPS, then AES-128-GCM (sound: AES-CBC, unauthenticated, as the protocol has it) | classical | pairing PIN |

Post-quantum key agreement keeps a session recorded today from being decrypted by a future
quantum computer. The certificates are still signed with ECDSA, as in SSH today: breaking that
needs the quantum computer at the time of the connection. For the strictest setting use the
glidedesk clients, close the rest (`--no-web`, and no RDP), and pin the fingerprint.

Not hidden: that there is a session, and the sizes and times of its packets. Someone who watches
the network can tell typing from video.

The rest: wrong passwords are slowed down per address; passwords are compared in constant time
and are never logged; the network-facing code is Rust, fuzzed (`fuzz/`), and the C libraries
that remain (FFmpeg, OpenSSL for the browser's media, Opus) see only what an authenticated
peer sends, FFmpeg's decoder on the client being the largest of them. Dependencies are checked for known
vulnerabilities on every change. It has not been audited by anyone else.

To report a vulnerability, see [SECURITY.md](.github/SECURITY.md).

## Building from source

```sh
# Server (Ubuntu 24.04):
sudo apt install libpipewire-0.3-dev libspa-0.2-dev libclang-dev clang libegl-dev libgbm-dev \
  libavcodec-dev libavformat-dev libavutil-dev libswscale-dev libavfilter-dev \
  libavdevice-dev libswresample-dev libva-dev libasound2-dev libssl-dev libopus-dev \
  cmake pkg-config
cargo build --release -p glidedesk-host --features x11
# Desktop client, Linux (FFmpeg from the system: libavcodec-dev, plus libva for VA-API):
cargo build --release -p glidedesk-desktop
# Desktop client, Windows: FFmpeg is linked in from vcpkg (vcpkg.json). Needs Visual Studio
# or Build Tools with the "vcpkg package manager" component, and LLVM (winget install
# LLVM.LLVM) for the bindings. The first run builds FFmpeg (~10 minutes).
scripts\build-windows.ps1
# Server, Windows: the same, with FFmpeg's encoders (the "host" feature of vcpkg.json).
scripts\build-windows.ps1 --host
# VR (both sides), Windows: target\release\glidedesk-vr\
scripts\build-windows.ps1 --vr
# Termux client, cross-compiled:
cargo ndk -t arm64-v8a build --release -p glidedesk-x11
# Android app (Gradle; builds the Rust core with cargo-ndk):
cd android && ./gradlew assembleRelease
```

For development, `scripts/dev-serve.sh` restarts the server and its session in the background
(log in `$XDG_RUNTIME_DIR/glidedesk-serve.log`) and `scripts/dev-session.sh` runs any command
next to a private headless GNOME Shell (it is the release's `glidedesk-session.sh`).

## Design

```mermaid
flowchart TB
  session["gnome-shell --headless<br>Wayland, rendered on the GPU through GBM"]
  capture["Mutter ScreenCast RecordVirtual<br>PipeWire into CUDA, zero copy"]
  encoder["Encoder: NVENC, colour conversion in CUDA<br>or VA-API / x264 through FFmpeg"]
  rate["Rate control: constant quality under a ceiling<br>that follows the link, or WebRTC's estimate"]
  input["Mutter RemoteDesktop<br>keyboard, mouse, clipboard; uinput for gamepads"]
  session --> capture --> encoder
  rate -.-> encoder
  encoder --> rdp["RDP front end, IronRDP<br>TLS, EGFX H.264"]
  encoder --> nat["native front end<br>TLS control + UDP video with FEC"]
  encoder --> web["web front end<br>str0m WebRTC + HTTPS page"]
  encoder --> gs["GameStream front end<br>RTSP, ENet control, RTP video with FEC"]
  rdp & nat & web & gs -.-> input -.-> session
```

The last client to connect, on either protocol, gets the session; the previous one is told
why it was disconnected.

## Support

This is made in spare time and given away. If it is useful to you, you can
[buy me a coffee on Ko-fi](https://ko-fi.com/pablosoage) or
[sponsor me on GitHub](https://github.com/sponsors/PabloSoage). Nothing is locked behind it.

[![Ko-fi](https://img.shields.io/badge/Ko--fi-FF6433?style=for-the-badge&logo=kofi&logoColor=white)](https://ko-fi.com/pablosoage)
[![GitHub Sponsors](https://img.shields.io/badge/GitHub_Sponsors-EA4AAA?style=for-the-badge&logo=githubsponsors&logoColor=white)](https://github.com/sponsors/PabloSoage)

## License

GPL-3.0-or-later. See [THIRD_PARTY.md](THIRD_PARTY.md) for bundled and derived code.
