#!/usr/bin/env python3
"""Installs the host as a Windows service and uses it as a client would, on this same computer:
picture, keys, Ctrl+Alt+Del, folders, clipboard, files, ports, microphone and USB. For a machine that can
be lost, as administrator in its console session: it needs what windows_drivers.ps1 installs, formats a
disk that it makes, and ends on another desktop for a moment.

    windows_service.py glidedesk-host.exe glidedesk-dump.exe [test...]
"""
import array, ctypes, glob, hashlib, os, re, shutil, socket, subprocess, sys, tempfile, threading, time
from ctypes import wintypes as W
HOST, DUMP = map(os.path.abspath, sys.argv[1:3]); failed = []; PASSWORD = "Test-" + os.urandom(8).hex()
HOME = os.path.expanduser("~"); TMP = tempfile.mkdtemp(prefix="gd-", dir=HOME); LOG = r"C:\ProgramData\glidedesk\host.log"
POLICY = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System"
user32 = ctypes.WinDLL("user32", use_last_error=True); kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)

os.environ.pop("PSModulePath", None)  # PowerShell 7's, which Windows' own cannot use

def ok(name, good, extra=""):
    if not good: failed.append(name)
    print(("PASS " if good else "FAIL ") + name, extra, flush=True)
def sh(*c): return subprocess.run(c, capture_output=True, text=True, errors="replace")
def ps(c):
    r = sh("powershell", "-NoProfile", "-Command", "$ProgressPreference='SilentlyContinue';" + c); return (r.stdout + r.stderr).strip()
def wait(f, seconds=15):
    end = time.time() + seconds
    while time.time() < end:
        r = f()
        if r: return r
        time.sleep(0.1)
def telling(text): return "\n".join(l[:260] for l in re.sub(r"\x1b\[\d*m", "", text).splitlines() if not re.search("Motion|Video parity|Quality pass|pipeline|FFmpeg frame|libx26|No pipe|Media ", l))
def log(): return open(LOG, errors="replace").read()
def drives(): return {f"{chr(65 + i)}:\\" for i in range(26) if kernel32.GetLogicalDrives() >> i & 1}
def owner(path): return ps(f"(Get-Acl -LiteralPath '{path}').Owner")
def digest(p): return hashlib.sha256(open(p, "rb").read()).hexdigest()
def make(path, data): os.makedirs(os.path.dirname(path), exist_ok=True); open(path, "wb").write(data); return path

class Session:
    """A client, for as long as the block lasts."""
    port = "3391"
    def __init__(self, *args, seconds=60): self.args, self.seconds = args, seconds
    def __enter__(self):
        self.err = tempfile.NamedTemporaryFile(dir=TMP, suffix=".log", delete=False); self.out = os.path.join(TMP, f"{os.urandom(4).hex()}.h264")
        self.p = subprocess.Popen([DUMP, "127.0.0.1", "--native", "--port", self.port, "--user", "me", "--seconds", str(self.seconds), "--out", self.out, *self.args], stdout=self.err, stderr=self.err, env=dict(os.environ, GLIDEDESK_PASSWORD=PASSWORD)); return self
    def said(self): return open(self.err.name, errors="replace").read()
    def __exit__(self, *e):
        if self.p.poll() is None and self.seconds > 20: self.p.terminate()
        self.p.wait(30)
        if e[0]: print(self.said()[-2500:])

class Plain:
    """A second host, run by the user as an ordinary program; what is tried in it uses this one."""
    def __enter__(self):
        self.log = open(os.path.join(TMP, "second.log"), "wb"); env = dict(os.environ, GLIDEDESK_PASSWORD=PASSWORD, RUST_LOG="info,glidedesk_host=debug", NO_COLOR="1")
        self.p = subprocess.Popen([HOST, "serve", "--user", "me", "--bind", "127.0.0.1:3499", "--native-bind", "127.0.0.1:3491", "--no-web", "--usb"], env=env, stdout=self.log, stderr=self.log)
        wait(lambda: ":3491" in sh("netstat", "-ano").stdout, 20); Session.port = "3491"; return self
    def said(self): return open(self.log.name, errors="replace").read()
    def __exit__(self, *e): Session.port = "3391"; self.p.terminate(); self.p.wait()

def picture():
    with Session("--press", "e05b+13", seconds=8) as s:  # Win+R
        seen = wait(lambda: user32.FindWindowW("#32770", "Run"), 8); ok("keys reach the desktop", bool(seen))
        if seen: user32.PostMessageW(seen, 0x10, 0, 0)
        s.p.wait(30)
    t = s.said(); m = re.search(r"frames (\d+)", t); ok("picture", m and int(m[1]) > 5, t.splitlines()[-1:]); d = open(s.out, "rb").read()
    ok("it is H.264", d[:3] == b"\0\0\0"[:3] or d[:3] == b"\0\0\1", d[:5])

def desktop():
    """The desktop that has the input; None: the secure one, that a user cannot open."""
    user32.OpenInputDesktop.restype = ctypes.c_void_p; h = user32.OpenInputDesktop(0, False, 1); n = ctypes.create_unicode_buffer(64)
    if not h: return None
    user32.GetUserObjectInformationW(W.HANDLE(h), 2, n, 128, None); user32.CloseDesktop(W.HANDLE(h)); return n.value
def ctrl_alt_del():
    ok("on the user's desktop", desktop() == "Default", desktop())
    with Session("--press", "1d+38+e053", seconds=40) as s:
        ok("Ctrl+Alt+Del", wait(lambda: desktop() != "Default"), (desktop(), [l[-200:] for l in log().splitlines() if "Alt" in l][-2:]))
    with Session("--press", "01", "--press", "01", seconds=40): ok("Esc, there", wait(lambda: desktop() == "Default"), desktop())

def folders():
    mine, ro, theirs = (os.path.join(TMP, n) for n in ("mine", "only read", "theirs")); [os.makedirs(d) for d in (mine, ro, theirs)]
    make(ro + r"\x.txt", b"x"); secret = os.path.join(TMP, "secret"); make(secret + r"\s", b"s")
    sh("icacls", secret, "/inheritance:r", "/grant", "SYSTEM:(OI)(CI)F", "/T"); before = drives()
    with Session("--folder", mine, "--folder", "here-ro:" + ro, "--folder", "server:" + theirs, "--folder", "server:" + secret) as s:
        wait(lambda: len(drives() - before) == 4, 5); new = len(drives() - before) in (3, 4) and drives() - before; ok("the drives", new, (new, drives() - before))
        if not new: print(s.said()[-2000:], log()[-2000:]); return
        at = {}
        for d in new: at[ctypes.create_unicode_buffer(64) and ps(f"[IO.DriveInfo]::new('{d}').VolumeLabel")] = d
        ok("each with its name", {"mine", "only read", "theirs"} <= set(at), at); data = os.urandom(30 << 20)
        a = make(at["mine"] + r"a\big", data); ok("written in the server, here", digest(os.path.join(mine, r"a\big")) == hashlib.sha256(data).hexdigest())
        make(mine + r"\b", b"b" * 1000); ok("written here, in the server", open(at["mine"] + "b", "rb").read() == b"b" * 1000)
        try: open(at["only read"] + "y", "w"); ok("read-only", False)
        except OSError as e: ok("read-only", open(at["only read"] + "x.txt").read() == "x", e.strerror)
        # The service is SYSTEM, but what it does here is the user's.
        f = make(at["theirs"] + "new", b"1"); w = wait(lambda: os.path.exists(theirs + r"\new") and owner(theirs + r"\new")); o = owner(make(theirs + r"\own", b"1"))
        ok("the server's files are the user's", w == o, (w, o)); 
        if "secret" in at:
            try: r = os.listdir(at["secret"]), open(at["secret"] + "s", "rb").read()
            except OSError as e: r = e
            ok("what only SYSTEM can read is refused", isinstance(r, OSError), r)
        t = time.time(); make(at["mine"] + "speed", data * 5); w = time.time() - t; print("   150 MB written through a session: %.0f MB/s" % (157.3 / w))
    ok("no drive is left", wait(lambda: drives() == before), drives() - before)

def clipboard():
    a = make(os.path.join(TMP, "copy", "one ñ.bin"), os.urandom(3 << 20)); d = os.path.join(TMP, "copy", "dir"); make(d + r"\two.txt", b"two")
    with Session("--copy", a, "--copy", d) as s:
        got = wait(lambda: ps("Add-Type -AssemblyName System.Windows.Forms; [Windows.Forms.Clipboard]::GetFileDropList()").splitlines(), 20)
        ok("files to the session", got and digest(got[0]) == digest(a) and open(got[-1] + r"\two.txt").read() == "two", got)
        if got: ok("they are the user's", owner(got[0]) == owner(a), owner(got[0]))
        ps(f"Set-Clipboard -Path '{a}'"); ok("files from the session", wait(lambda: "copied files" in s.said()), re.findall("copied files.*", s.said()))
        ps("Set-Clipboard -Value '<b>bold ñ</b>' -AsHtml"); ok("HTML from the session", wait(lambda: "<b>bold" in s.said()), re.findall("copied: .*", s.said())[-1:])
        ps("Set-Clipboard 'plain ñ'"); ok("text from the session", wait(lambda: '"plain ñ"' in s.said() or "plain" in s.said()), re.findall("copied: .*", s.said())[-1:])
    png = os.path.join(TMP, "p.png"); ps(f"Add-Type -AssemblyName System.Drawing; $b=[Drawing.Bitmap]::new(40,30); $b.SetPixel(3,4,[Drawing.Color]::Red); $b.Save('{png}')")
    with Session("--copy-picture", png) as s:
        pic = "Add-Type -AssemblyName System.Windows.Forms; $i=[Windows.Forms.Clipboard]::GetImage(); if($i){\"$($i.Width)x$($i.Height) $($i.GetPixel(3,4).Name)\"}"
        ok("a picture to the session", wait(lambda: "40x30 ffff0000" in ps(pic)), ps(pic))

def files():
    f = make(os.path.join(TMP, "sent file.bin"), os.urandom(5 << 20)); to = os.path.join(HOME, "Downloads", "sent file.bin")
    with Session("--send", f): ok("a file to its downloads", wait(lambda: os.path.exists(to) and digest(to) == digest(f)), to); ok("it is the user's", owner(to) == owner(f), owner(to))
    os.remove(to); down = os.path.join(TMP, "down"); os.makedirs(down)
    with Session("--downloads", down) as s:
        wait(lambda: "reset " in s.said()); r = sh(HOST, "send", f); ok("a file from the server", wait(lambda: "received" in s.said()) and digest(os.path.join(down, "sent file.bin")) == digest(f), r.stderr.strip()[-300:])

def ports():
    l = socket.create_server(("127.0.0.1", 0)); p = l.getsockname()[1]
    def echo():
        while True:
            c, _ = l.accept(); threading.Thread(target=lambda: [c.sendall(b) for b in iter(lambda: c.recv(65536), b"")], daemon=True).start()
    threading.Thread(target=echo, daemon=True).start()
    with Session("-L", f"45101:127.0.0.1:{p}", "-R", f"45102:127.0.0.1:{p}"):
        for name, port in ("the server's port here", 45101), ("a port of here there", 45102):
            def go():
                try: c = socket.create_connection(("127.0.0.1", port), 2)
                except OSError: return
                c.sendall(b"hello"); c.settimeout(3); return c.recv(5) == b"hello"
            ok(name, wait(go))

def microphone():
    """A 440 Hz tone, recorded from the other end of VB-Cable."""
    mm = ctypes.WinDLL("winmm")
    class Caps(ctypes.Structure): _fields_ = [("mid", W.WORD), ("pid", W.WORD), ("version", W.UINT), ("name", W.WCHAR * 32), ("formats", W.DWORD), ("channels", W.WORD), ("x", W.WORD)]
    class Format(ctypes.Structure): _pack_ = 1; _fields_ = [("tag", W.WORD), ("channels", W.WORD), ("rate", W.DWORD), ("bytes", W.DWORD), ("align", W.WORD), ("bits", W.WORD), ("size", W.WORD)]
    class Header(ctypes.Structure): _fields_ = [("data", ctypes.c_void_p), ("length", W.DWORD), ("recorded", W.DWORD), ("user", ctypes.c_void_p), ("flags", W.DWORD), ("loops", W.DWORD), ("next", ctypes.c_void_p), ("reserved", ctypes.c_void_p)]
    names = []
    for i in range(mm.waveInGetNumDevs()): c = Caps(); mm.waveInGetDevCapsW(ctypes.c_size_t(i), ctypes.byref(c), ctypes.sizeof(c)); names.append(c.name)
    cables = [i for i, x in enumerate(names) if x.startswith("CABLE Output")]; ok("the cable is there", len(cables) > 1, names)
    if not cables: return print(ps("Get-Service Audiosrv, AudioEndpointBuilder; Get-PnpDevice -Class MEDIA, AudioEndpoint"))
    with Session("--tone") as s:
        wait(lambda: "into a virtual cable" in log() or "No microphone" in log()); time.sleep(1); h = ctypes.c_void_p(); f = Format(1, 1, 48000, 96000, 2, 16, 0)
        heard = []
        for n in cables:  # The one that is not the default output.
            r = mm.waveInOpen(ctypes.byref(h), n, ctypes.byref(f), None, None, 0); buf = ctypes.create_string_buffer(96000 * 3); d = Header(ctypes.addressof(buf), len(buf)); z = ctypes.sizeof(d)
            if r: print("   cannot record from", names[n], r); continue
            mm.waveInPrepareHeader(h, ctypes.byref(d), z); mm.waveInAddBuffer(h, ctypes.byref(d), z); mm.waveInStart(h); wait(lambda: d.flags & 1, 10); mm.waveInReset(h); mm.waveInUnprepareHeader(h, ctypes.byref(d), z); mm.waveInClose(h)
            v = array.array("h", buf.raw[:d.recorded])[24000:]; heard.append(((sum(x * x for x in v) / (len(v) or 1)) ** .5, v))
    if not heard: return ok("recording", False)
    rms, v = max(heard, key=lambda x: x[0]); hz = sum(a < 0 <= b for a, b in zip(v, v[1:])) / (len(v) / 48000 or 1)
    ok("the tone", abs(hz - 440) < 3 and rms > 1000, "%.1f Hz, rms %.0f, %d jumps" % (hz, rms, sum(abs(a - b) > 1500 for a, b in zip(v, v[1:]))))

def usb():
    img = os.path.join(TMP, "disk.img"); f = open(img, "wb"); f.truncate(64 << 20); f.close(); disks = lambda: ps("Get-Disk | ? BusType -eq USB | % Number")
    with Session("--usb", "disk:" + img, seconds=90) as s:
        n = wait(disks, 30); ok("a USB disk", bool(n), n or (s.said()[-1500:], log()[-1500:]))
        if not n: return
        if not ready(n, "U"): return
        data = os.urandom(20 << 20); t = time.time()
        with open("U:\\x", "wb") as o: o.write(data); o.flush(); os.fsync(o.fileno())
        print("   20 MB written: %.0f MB/s" % (21 / (time.time() - t))); ok("read", open("U:\\x", "rb").read() == data); ps("Write-VolumeCache U"); time.sleep(1)
    ok("unplugged", wait(lambda: not disks())); raw = open(img, "rb").read(); ok("it is in the image", data[:4096] in raw)

def ready(disk, letter):
    """Partitions and formats a new disk."""
    f = os.path.join(TMP, "diskpart.txt"); open(f, "w").write(f"select disk {disk}\nonline disk noerr\nattributes disk clear readonly noerr\nclean\ncreate partition primary\nformat fs=ntfs quick\nassign letter={letter}\n")
    r = sh("diskpart", "/s", f); v = ps(f"(Get-Volume {letter}).FileSystem"); ok("formatted", v == "NTFS", v if v == "NTFS" else r.stdout[-900:] + ps(f"Get-Disk {disk} | fl *")); return v == "NTFS"

def lent():
    """A device plugged into this computer, lent through usbipd-win: a disk that a second host puts there."""
    if not shutil.which("usbipd"): return ok("usbipd-win is there", False)
    img = os.path.join(TMP, "lent.img"); f = open(img, "wb"); f.truncate(64 << 20); f.close(); disks = lambda: ps("Get-Disk | ? BusType -eq USB | % Number").split(); bus = data = None
    try:
        with Plain() as second, Session("--usb", "disk:" + img, seconds=100) as plugged:
            Session.port = "3391"
            if not wait(disks, 30): return ok("a device to lend", False, plugged.said()[-1500:] + second.said()[-1500:])
            l = sh("usbipd", "list").stdout; m = re.search(r"^(\S+)\s+1d6b:0105", l, re.M); ok("usbipd-win sees it", bool(m), "" if m else l)
            if not m: return
            bus = m[1]; r = sh("usbipd", "bind", "--force", "--busid", bus); ok("bound", r.returncode == 0, (r.stdout + r.stderr).strip()); wait(lambda: not disks())
            with Session("--usb", "1d6b:0105", seconds=60) as s:
                n = wait(disks, 25); ok("in the server", bool(n), n or (s.said()[-1500:], log()[-1500:]))
                if n and ready(n[0], "V"): data = os.urandom(5 << 20); open("V:\\x", "wb").write(data); ps("Write-VolumeCache V"); ok("read", open("V:\\x", "rb").read() == data); time.sleep(1)
        if data: ok("it is in the image", data[:4096] in open(img, "rb").read())
    finally:
        if bus: sh("usbipd", "unbind", "--busid", bus)

print(ps("(Get-CimInstance Win32_OperatingSystem).Caption"), "session", ps("(Get-Process -Id $PID).SessionId"))
r = sh(HOST, "service", "install", "--ctrl-alt-del", "--", "serve", "--user", "me", "--password", PASSWORD, "--bind", "127.0.0.1:3399", "--native-bind", "127.0.0.1:3391", "--no-web", "--usb")
ok("installed", r.returncode == 0, (r.stdout + r.stderr).strip())
try:
    sh("reg", "add", r"HKLM\SYSTEM\CurrentControlSet\Services\glidedesk", "/v", "Environment", "/t", "REG_MULTI_SZ", "/d", "RUST_LOG=info,glidedesk_host=debug", "/f")  # a log with more in it
    sh("net", "stop", "glidedesk"); sh("net", "start", "glidedesk")
    up = wait(lambda: ":3391" in sh("netstat", "-ano").stdout, 30); ok("listening", up)
    for f in () if not up else (picture, folders, clipboard, files, ports, microphone, usb, lent, ctrl_alt_del):
        if sys.argv[3:] and f.__name__ not in sys.argv[3:]: continue
        print("==", f.__name__, flush=True)
        try: f()
        except Exception as e:
            import traceback; traceback.print_exc(); ok(f.__name__, False, repr(e))
finally:
    print("== log"); print(re.sub(r"\S+Z +", "", telling(log()))[-6000:])
    r = sh(HOST, "service", "uninstall"); ok("uninstalled", r.returncode == 0, (r.stdout + r.stderr).strip())
    ok("its policy is gone", "0x0" in sh("reg", "query", POLICY, "/v", "SoftwareSASGeneration").stdout); ok("its arguments too", not os.path.exists(r"C:\ProgramData\glidedesk\service.args"))
    shutil.rmtree(TMP, ignore_errors=True)
sys.exit(bool(failed) and "failed: " + ", ".join(failed))
