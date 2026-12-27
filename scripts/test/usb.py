#!/usr/bin/env python3
"""Shares USB devices with this same system (`fake_usb share`) and checks them through the
kernel's drivers, before, meanwhile and after. As root, in the machine of `vm.sh`, where QEMU
has plugged in a memory stick, a UAS disk and a sound card; the kernel itself plays a
controller and a security key.

    usb.py path/to/fake_usb [stick] [uas] [sound] [controller] [key]
"""
import glob, hashlib, math, os, re, select, socket, struct, subprocess, sys, threading, time, wave
F = os.path.abspath(sys.argv[1]); failed = []; os.umask(0o22)
SYS = "/sys/bus/usb/devices/"

def ok(name, good, extra=""):
    if not good: failed.append(name)
    print(("PASS " if good else "FAIL ") + name, extra, flush=True)
def sh(c): return subprocess.run(c, shell=True, capture_output=True, text=True)
def text(path):
    try: return open(path).read().strip()
    except OSError: return ""
def wait(f, seconds=8):
    end = time.time() + seconds
    while time.time() < end:
        r = f()
        if r: return r
        time.sleep(0.05)
def under(pattern, bus_id):
    """The nodes of a class (`block/sd*`) that belong to the device plugged in there."""
    return sorted(p for p in glob.glob("/sys/class/" + pattern) if f"/{bus_id}/" in os.path.realpath(p) + "/")
def plugged(name): return [os.path.basename(p[:-8]) for p in glob.glob(SYS + "*/product") if text(p) == name]
def driver(bus_id): return os.path.basename(os.path.realpath(f"{SYS}{bus_id}:1.0/driver"))

class Shared:
    """The device in `bus_id`, plugged in again as a client's; `self.at` is its new place."""
    def __init__(self, bus_id): self.id = bus_id
    def __enter__(self):
        name = text(f"{SYS}{self.id}/product"); before = set(plugged(name))
        self.p = subprocess.Popen([F, "share", self.id], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        print("  ", self.p.stdout.readline().strip())
        new = wait(lambda: set(plugged(name)) - before)
        if not new: raise RuntimeError("it has not come: " + (self.p.poll() is not None and self.p.stdout.read() or ""))
        self.at = new.pop(); return self
    def __exit__(self, *e):
        if self.p.poll() is None: self.p.stdin.write("x")
        try: self.p.stdin.close()
        except OSError: pass
        self.status = self.p.wait(10)
        ok("gone from there", wait(lambda: not os.path.exists(SYS + self.at)))

def disk(bus_id): return "/dev/" + os.path.basename((wait(lambda: under("block/sd*", bus_id)) or ["none"])[0])
def ready(d): return wait(lambda: sh(f"blockdev --getsize64 {d}").stdout.strip() not in ("", "0"))

def storage(name, expected):
    here = plugged(name)[0]; d = disk(here); ready(d); print("  ", here, driver(here), d, text(f"{SYS}{here}/speed"), "Mb/s"); os.makedirs("/tmp/a", exist_ok=True)
    def speeds(d):
        b = os.urandom(1 << 20); t = time.time(); f = os.open(d, os.O_WRONLY)
        for i in range(100): os.pwrite(f, b, i << 20)
        os.fsync(f); w = time.time() - t; os.close(f); sh(f"blockdev --flushbufs {d}"); t = time.time(); f = os.open(d, os.O_RDONLY)
        for i in range(100):
            if os.pread(f, 1 << 20, i << 20) != b: return "other bytes"
        os.close(f); return "%.0f MB/s written, %.0f read" % (104.9 / w, 104.9 / (time.time() - t))
    print("   direct:", speeds(d))
    with Shared(here) as s:
        n = disk(s.at); ok("its disk", ready(n), (n, driver(s.at))); ok("with its driver", driver(s.at) == expected)
        ok("not here meanwhile", not under("block/sd*", here))
        x = speeds(n); ok("whole disk", "MB" in x, x)
        r = sh(f"mkfs.ext4 -qF {n} && mount {n} /tmp/a"); ok("made and mounted", r.returncode == 0, r.stderr)
        h = hashlib.sha256()
        with open("/tmp/a/big", "wb") as f:
            for i in range(60): b = os.urandom(1 << 20); f.write(b); h.update(b)
        for i in range(300): open(f"/tmp/a/{i}", "w").write(str(i) * 100)
        ok("unmounted", sh("umount /tmp/a").returncode == 0)
    ok("ended well", s.status == 0); d = disk(here); ok("back here", ready(d), (d, driver(here)))
    r = sh(f"fsck.ext4 -fn {d} && mount {d} /tmp/a"); ok("sound", r.returncode == 0, r.stderr.splitlines()[-1:])
    ok("the same files", hashlib.sha256(open("/tmp/a/big", "rb").read()).digest() == h.digest() and all(open(f"/tmp/a/{i}").read() == str(i) * 100 for i in range(300)))
    q = subprocess.run([F, "share", here], stdin=subprocess.DEVNULL, capture_output=True, text=True)
    ok("mounted, it is refused", q.returncode != 0 and "unmount" in q.stderr, q.stderr.strip()); sh("umount /tmp/a")

def stick(): storage("QEMU USB HARDDRIVE", "usb-storage")
def uas(): storage("QEMU USB UAS", "uas") if plugged("QEMU USB UAS") else storage("USB Attached SCSI HBA", "uas")

def sound():
    here = plugged("QEMU USB Audio")[0]; rate = 48000; wav = "/tmp/tone.wav"
    with wave.open(wav, "wb") as w:
        w.setnchannels(2); w.setsampwidth(2); w.setframerate(rate)
        w.writeframes(b"".join(struct.pack("<hh", *[int(16000 * math.sin(2 * math.pi * 1000 * i / rate))] * 2) for i in range(rate * 3)))
    def play(at):
        card = os.path.basename(wait(lambda: under("sound/card*", at))[0])[4:]; time.sleep(0.3)
        t = time.time(); r = sh(f"aplay -q -D hw:{card},0 {wav}"); return r, time.time() - t
    def heard(start):
        """How much of what QEMU has played since `start` is the tone, and seconds of it."""
        time.sleep(0.5); b = open("/run/vm/sound.wav", "rb").read()[44:]; s = [v[0] for v in struct.iter_unpack("<hh", b[start:len(b) & ~3])]
        good = total = 0
        for i in range(0, len(s) - 480, 480):
            x = s[i:i + 480]; e = sum(v * v for v in x)
            if e < 480 * 1e4: continue
            c = sum(v * math.cos(2 * math.pi * k / 48) for k, v in enumerate(x)); q = sum(v * math.sin(2 * math.pi * k / 48) for k, v in enumerate(x))
            total += 1; good += (c * c + q * q) * 2 / 480 > 0.98 * e
        return good, total
    def size(): return (max(os.path.getsize("/run/vm/sound.wav") - 44, 0)) & ~3
    a = size(); r, t = play(here); g0 = heard(a); print("   direct: %.1f s, clean blocks of 10 ms:" % t, g0, r.stderr.strip())
    with Shared(here) as s:
        a = size(); r, t = play(s.at); g = heard(a)
        ok("played at its pace", r.returncode == 0 and 2.7 < t < 3.6, ("%.2f s" % t, r.stderr.strip()))
        ok("as clean as direct", g[1] > 250 and g[0] >= min(g0[0], g[1]) * 0.97, g)
    ok("back here", wait(lambda: under("sound/card*", here)))

class Gadget:
    """A USB device that this kernel plays, with a HID function."""
    def __init__(self, name, report, length, protocol=0): self.name, self.report, self.length = name, report, length
    def __enter__(self):
        g = self.g = "/sys/kernel/config/usb_gadget/t"; f = g + "/functions/hid.0"
        for d in ("/strings/0x409", "/configs/c.1/strings/0x409", "/functions/hid.0"): os.makedirs(g + d, exist_ok=True)
        for n, v in (("idVendor", "0x1209"), ("idProduct", "0x0002"), ("bcdUSB", "0x0200"), ("strings/0x409/manufacturer", "glidedesk"), ("strings/0x409/product", self.name), ("strings/0x409/serialnumber", "1")): open(f"{g}/{n}", "w").write(v)
        for n, v in (("protocol", "0"), ("subclass", "0"), ("report_length", str(self.length))): open(f"{f}/{n}", "w").write(v)
        open(f + "/report_desc", "wb").write(self.report); os.symlink(f, g + "/configs/c.1/hid.0")
        udc = wait(lambda: os.listdir("/sys/class/udc"))[0]; open(g + "/UDC", "w").write(udc)
        a, b = socket.socketpair(); open(f"/sys/devices/platform/{udc}/usbip_sockfd", "w").write(str(a.fileno()))
        port = next(l.split()[1] for l in text("/sys/devices/platform/vhci_hcd.0/status").splitlines()[1:] if l.startswith("hs") and l.split()[2] == "004")
        open("/sys/devices/platform/vhci_hcd.0/attach", "w").write(f"{int(port)} {b.fileno()} 65537 3"); self.ends = (a, b); self.port = int(port)
        self.here = wait(lambda: plugged(self.name))[0]; dev = "/dev/hidg0"; wait(lambda: os.path.exists(dev)); wait(lambda: driver(self.here) == "usbhid"); self.fd = os.open(dev, os.O_RDWR); return self
    def unplug(self): os.write(f := os.open("/sys/devices/platform/vhci_hcd.0/detach", os.O_WRONLY), b"%d" % self.port); os.close(f)
    def __exit__(self, *e):
        try: self.unplug()
        except OSError: pass
        wait(lambda: not plugged(self.name)); os.close(self.fd); [s.close() for s in self.ends]; open(self.g + "/UDC", "w").write("\n")
        os.remove(self.g + "/configs/c.1/hid.0")
        for d in ("/configs/c.1/strings/0x409", "/configs/c.1", "/functions/hid.0", "/strings/0x409", ""): os.rmdir(self.g + d)

# Four axes and sixteen buttons; two motors.
PAD = bytes.fromhex("05010905a101" "1500 26ff00 7508 9504 0930 0931 0932 0935 8102" "0509 1901 2910 1500 2501 7501 9510 8102" "0600ff 0901 1500 26ff00 7508 9502 9102" "c0")
def controller():
    with Gadget("Test controller", PAD, 6) as g:
        def events(f, seconds=0.3):
            out = []
            while select.select([f], [], [], seconds)[0]:
                d = os.read(f, 24 * 64); out += [struct.unpack("<qqHHi", d[i:i + 24])[2:] for i in range(0, len(d), 24)]
            return [e for e in out if e[0]]
        def use(at, what):
            node = wait(lambda: under("input/event*", at)); f = os.open("/dev/input/" + os.path.basename(node[0]), os.O_RDONLY); time.sleep(0.2)
            os.write(g.fd, bytes([200, 10, 128, 128, 0b101, 0])); a = events(f); os.write(g.fd, bytes([200, 10, 128, 128, 0b100, 0])); b = events(f)
            keys = lambda l: [(c, v) for t, c, v in l if t == 1]
            ok(what + ": sticks and buttons", {(3, 0, 200), (3, 1, 10)} <= set(a) and keys(a) == [(0x130, 1), (0x132, 1)] and keys(b) == [(0x130, 0)], (a, b))
            t = []
            for i in range(200):
                x = time.perf_counter(); os.write(g.fd, bytes([i, 10, 128, 128, 4, 0])); os.read(f, 24 * 64); t.append(time.perf_counter() - x)
            t.sort(); print("   one press to its event: %.2f ms, 99%% under %.2f" % (t[100] * 1e3, t[198] * 1e3)); os.close(f)
            h = os.open("/dev/" + os.path.basename(under("hidraw/hidraw*", at)[0]), os.O_RDWR); os.write(h, b"\0\x55\xaa"); os.close(h)
            r = select.select([g.fd], [], [], 2)[0] and os.read(g.fd, 64); ok(what + ": its motors", r == b"\x55\xaa", r)
            os.write(g.fd, bytes([128, 128, 128, 128, 0, 0]))
        use(g.here, "direct")
        with Shared(g.here) as s: use(s.at, "shared")
        ok("ended well", s.status == 0); wait(lambda: under("input/event*", g.here)); use(g.here, "back here")
        with Shared(g.here) as s:
            g.unplug(); ok("unplugged while shared", wait(lambda: not os.path.exists(SYS + s.at)) and s.p.wait(5) == 1, s.p.stdout.read().strip()[:200])

FIDO = bytes.fromhex("06d0f1 0901 a101 0920 1500 26ff00 7508 9540 8102 0921 1500 26ff00 7508 9540 9102 c0")
def key():
    with Gadget("Test security key", FIDO, 64) as g:
        # {1: ["FIDO_2_0"], 3: 16 bytes, 4: {"rk": true}, 5: 1200}
        info = b"\0\xa4\x01\x81\x68FIDO_2_0\x03\x50" + b"glidedesk-test-k" + b"\x04\xa1\x62rk\xf5\x05\x19\x04\xb0"; asked = []
        def send(cid, cmd, data):
            os.write(g.fd, (cid + bytes([cmd]) + struct.pack(">H", len(data)) + data[:57]).ljust(64, b"\0"))
            for i, at in enumerate(range(57, len(data), 59)): os.write(g.fd, (cid + bytes([i]) + data[at:at + 59]).ljust(64, b"\0"))
        def answer():
            while True:
                try: r = os.read(g.fd, 64)
                except OSError: return
                cid, cmd, n = r[:4], r[4], struct.unpack(">H", r[5:7])[0]; asked.append(cmd)
                if cmd == 0x86: send(cid, cmd, r[7:15] + b"\0\0\0\x07" + b"\x02\x01\0\0\x0c")
                elif cmd == 0x90: send(cid, cmd, info if r[7] == 4 else b"\x01")
                elif cmd == 0x81:
                    d = r[7:]
                    while len(d) < n: d += os.read(g.fd, 64)[5:]
                    send(cid, cmd, d[:n])
        threading.Thread(target=answer, daemon=True).start()
        def use(at, what):
            node = "/dev/" + os.path.basename(wait(lambda: under("hidraw/hidraw*", at))[0]); r = sh(f"timeout 10 fido2-token -I {node}")
            ok(what + ": libfido2 reads it", "FIDO_2_0" in r.stdout and b"glidedesk-test-k".hex() in r.stdout.replace("-", ""), r.stdout.splitlines()[:3] or r.stderr.strip())
            f = os.open(node, os.O_RDWR); data = os.urandom(1000); cid = b"\0\0\0\x07"; os.write(f, b"\0" + cid + b"\x81" + struct.pack(">H", 1000) + data[:57])
            for i, p in enumerate(range(57, 1000, 59)): os.write(f, b"\0" + (cid + bytes([i]) + data[p:p + 59]).ljust(64, b"\0"))
            got = b""
            while len(got) < 1000 and select.select([f], [], [], 2)[0]: r = os.read(f, 64); got += r[7:] if not got else r[5:]
            os.close(f); ok(what + ": a message of 1000 bytes and back", got[:1000] == data, len(got))
        use(g.here, "direct")
        with Shared(g.here) as s: use(s.at, "shared")
        wait(lambda: under("hidraw/hidraw*", g.here)); use(g.here, "back here")

for m in ("vhci-hcd", "usbip-vudc", "libcomposite", "usb_f_hid", "snd-usb-audio", "uas"): sh("modprobe " + m)
print(sh(F + " list").stdout)
for f in (stick, uas, sound, controller, key):
    if sys.argv[2:] and f.__name__ not in sys.argv[2:]: continue
    print("==", f.__name__, flush=True)
    try: f()
    except Exception as e:
        import traceback; traceback.print_exc(); ok(f.__name__, False, repr(e))
print("== kernel"); print("\n".join(l for l in sh("dmesg").stdout.splitlines() if re.search(r"BUG|Oops|WARN|refcount|Call Trace|usbfs|reset ", l))[-2500:])
sys.exit(bool(failed) and "failed: " + ", ".join(failed))
