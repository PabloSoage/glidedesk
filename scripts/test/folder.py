#!/usr/bin/env python3
"""Shares folders of this computer with itself (`folder`, an example of glidedesk-tunnel) and
uses them as any program would: what is written on one side has to be on the other, byte by
byte, and what fails has to say so.

    folder.py path/to/folder [test...]

Linux needs FUSE (fuse3), Windows WinFsp. Only folders made for it are touched.
"""
import hashlib, mmap, os, random, shutil, stat, subprocess, sys, tempfile, threading, time

EXE = os.path.abspath(sys.argv[1])
WIN = os.name == "nt"
HOME = tempfile.mkdtemp(prefix="gd-folder-")
failed = []

def ok(name, good, extra=""):
    if not good: failed.append(name)
    print(("PASS " if good else "FAIL ") + name, extra, flush=True)

def fails(name, f, *codes):
    try: f()
    except OSError as e: return ok(name, not codes or e.errno in codes, e.strerror)
    ok(name, False, "nothing failed")

class Shared:
    """A folder and where it is mounted."""
    def __init__(self, spec="here", src=None, name=None):
        self.src = src or os.path.join(HOME, "src", name or f"d{random.randrange(10**9)}")
        os.makedirs(self.src, exist_ok=True)
        env = dict(os.environ, HOME=HOME, RUST_LOG="info")
        drives = self.drives()
        self.p = subprocess.Popen([EXE, f"{spec}:{self.src}"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, env=env)
        self.line = self.p.stdout.readline().strip()
        if "Active" not in self.line: raise RuntimeError(self.line)
        if WIN: self.at = self.line.rsplit(" ", 1)[-1] if spec.startswith("server") else (self.drives() - drives).pop()
        else: self.at = os.path.join(HOME, "glidedesk", os.path.basename(self.src))
        if WIN: self.at += "\\"
    @staticmethod
    def drives():
        return {f"{c}:" for c in "DEFGHIJKLMNOPQRSTUVWXYZ" if os.path.exists(f"{c}:\\")} if WIN else set()
    def __enter__(self): return self
    def __exit__(self, *_):
        try: self.p.stdin.write("\n"); self.p.stdin.close()
        except OSError: pass
        self.code = self.p.wait(20)
    def here(self, *p): return os.path.join(self.src, *p)
    def there(self, *p): return os.path.join(self.at, *p)

def digest(path):
    with open(path, "rb") as f: return hashlib.file_digest(f, "sha256").hexdigest()

def basics():
    with Shared("here") as s:
        os.makedirs(s.there("a/b c")); open(s.there("a/b c/ñandú.txt"), "w").write("hola")
        ok("written there, read here", open(s.here("a/b c/ñandú.txt")).read() == "hola")
        open(s.here("other"), "w").write("x" * 5000)
        ok("written here, read there", open(s.there("other")).read() == "x" * 5000)
        ok("listed", sorted(os.listdir(s.there())) == ["a", "other"], os.listdir(s.there()))
        os.replace(s.there("other"), s.there("a/moved")); ok("moved", os.path.getsize(s.here("a/moved")) == 5000)
        open(s.there("new"), "w").write("new"); os.replace(s.there("new"), s.there("a/moved"))
        ok("moved over another", open(s.there("a/moved")).read() == "new")
        fails("a folder that is not empty is not deleted", lambda: os.rmdir(s.there("a")))
        fails("what is not there", lambda: open(s.there("nothing")), 2)
        fails("a new one that exists", lambda: open(s.there("a/moved"), "x"), 17)
        os.utime(s.there("a/moved"), (1_000_000_000, 1_111_111_111))
        ok("times", int(os.stat(s.here("a/moved")).st_mtime) == 1_111_111_111 == int(os.stat(s.there("a/moved")).st_mtime))
        with open(s.there("a/moved"), "a") as f: f.write("er")
        ok("added to", open(s.here("a/moved")).read() == "newer")
        os.truncate(s.there("a/moved"), 2); ok("cut", open(s.here("a/moved")).read() == "ne")
        t, h = shutil.disk_usage(s.there()), shutil.disk_usage(s.here())
        ok("free space", abs(t.free - h.free) < 1 << 30 and abs(t.total - h.total) < 1 << 20, f"{t.free >> 30} GB")
        shutil.rmtree(s.there("a")); ok("deleted", os.listdir(s.here()) == [])
        for i in range(3000): open(s.here(f"f{i:04}"), "w").close()
        t = time.time(); n = [e.stat().st_size for e in os.scandir(s.there())]; ok("3000 files listed", len(n) == 3000, f"{time.time() - t:.2f} s")
    ok("ended well", s.code == 0)
    if not WIN: ok("nothing left mounted", not os.path.exists(s.at))

def server():
    with Shared("server") as s:
        open(s.there("x"), "w").write("from the client"); ok("the other way", open(s.here("x")).read() == "from the client")
    with Shared("server-ro", s.src) as s:
        ok("read-only: read", open(s.there("x")).read() == "from the client")
        fails("read-only: not written", lambda: open(s.there("x"), "w"))
        fails("read-only: not made", lambda: os.mkdir(s.there("y")))
        fails("read-only: not deleted", lambda: os.remove(s.there("x")))
        ok("still there", open(s.here("x")).read() == "from the client")

def chaos():
    """The same changes at random to a shared file and to one of memory."""
    rnd = random.Random(7); size = 0; ref = bytearray()
    with Shared("here") as s:
        fd = os.open(s.there("f"), os.O_RDWR | os.O_CREAT | getattr(os, "O_BINARY", 0)); bad = 0; end = time.time() + 12; n = 0
        def at(p): os.lseek(fd, p, 0)
        while time.time() < end and not bad:
            n += 1; k = rnd.random(); p = rnd.randrange(0, 3 << 20); l = rnd.choice([1, 100, 4096, 5000, 70000, 300000])
            if k < .45:
                d = rnd.randbytes(l); at(p); w = 0
                while w < l: w += os.write(fd, d[w:])
                if len(ref) < p: ref.extend(bytes(p - len(ref)))
                ref[p:p + l] = d
            elif k < .85:
                at(p); got = b""
                while len(got) < l:
                    r = os.read(fd, l - len(got))
                    if not r: break
                    got += r
                if got != ref[p:p + l]: bad = f"read {l} at {p} after {n} changes"
            elif k < .92:
                os.ftruncate(fd, p); del ref[p:]; ref.extend(bytes(p - len(ref)))
            elif k < .95: os.fsync(fd)
            elif k < .98:
                if os.fstat(fd).st_size != len(ref): bad = f"size after {n}"
            else:
                os.close(fd); fd = os.open(s.there("f"), os.O_RDWR | getattr(os, "O_BINARY", 0))
                if open(s.here("f"), "rb").read() != ref: bad = f"on the other side after {n}"
        os.close(fd); ok("changes at random", not bad and open(s.here("f"), "rb").read() == ref, bad or f"{n} of them")

def together():
    """Several programs at once, each with its files."""
    with Shared("here") as s:
        errors = []
        def one(i):
            r = random.Random(i)
            for j in range(25):
                d = r.randbytes(r.randrange(1, 400000)); p = s.there(f"{i}-{j}")
                open(p, "wb").write(d); os.replace(p, p + "k")
                if open(p + "k", "rb").read() != d or open(s.here(f"{i}-{j}k"), "rb").read() != d: errors.append((i, j))
        ts = [threading.Thread(target=one, args=(i,)) for i in range(8)]; [t.start() for t in ts]; [t.join() for t in ts]
        ok("eight at once", not errors and len(os.listdir(s.here())) == 200, errors[:3])

def speed():
    with Shared("here") as s:
        n = 400; block = os.urandom(1 << 20); h = hashlib.sha256()
        for where, name in ((s.here, "directly"), (s.there, "shared")):
            t = time.time()
            with open(where("big"), "wb") as f:
                for i in range(n): f.write(block[i:] + block[:i])
                f.flush(); os.fsync(f.fileno())
            w = n / (time.time() - t)
            if not WIN: subprocess.run(["sync"]); os.posix_fadvise(fd := os.open(where("big"), 0), 0, 0, os.POSIX_FADV_DONTNEED); os.close(fd)
            t = time.time()
            with open(where("big"), "rb") as f:
                while f.read(1 << 20): pass
            print(f"   {name}: written at {w:.0f} MB/s, read at {n / (time.time() - t):.0f}", flush=True)
        ok("the same bytes", digest(s.here("big")) == digest(s.there("big")))
        def each(f, most):
            t = time.time(); i = 0
            while i < most and time.time() - t < 2: f(i); i += 1
            return i, (time.time() - t) * 1000 / i
        n, w = each(lambda i: open(s.there(f"s{i}"), "wb").write(b"x" * 2000), 500)
        time.sleep(1.1)
        r = each(lambda i: open(s.there(f"s{i}"), "rb").read(), n)[1]
        print(f"   small files: {w:.2f} ms to write one, {r:.2f} to read it", flush=True)

def linux():
    with Shared("here") as s:
        out = os.path.join(HOME, "outside"); os.makedirs(out, exist_ok=True); open(out + "/secret", "w").write("secret")
        os.symlink("a", s.there("l")); ok("a link", os.readlink(s.here("l")) == "a" == os.readlink(s.there("l")))
        open(s.there("a"), "w").write("1"); ok("followed", open(s.there("l")).read() == "1")
        os.chmod(s.there("a"), 0o4700); ok("permissions, but nobody else's", stat.S_IMODE(os.stat(s.here("a")).st_mode) == 0o700)
        os.link(s.there("a"), s.there("b")); ok("a second name", os.stat(s.there("b")).st_nlink == 2)
        fails("not given to another", lambda: os.chown(s.there("a"), 12345, -1))
        f = open(s.there("gone"), "w+"); f.write("still"); f.flush(); os.unlink(s.there("gone")); f.seek(0)
        ok("deleted while open", f.read() == "still" and os.fstat(f.fileno()).st_size == 5); f.close()
        os.mkfifo(s.here("pipe")); ok("pipes are not shown", "pipe" not in os.listdir(s.there()))
        fails("nor opened", lambda: open(s.there("pipe")), 2)
        with open(s.there("m"), "wb+") as f:
            f.truncate(100000); m = mmap.mmap(f.fileno(), 0); m[50000:50004] = b"mmap"; m.flush(); m.close()
        ok("through memory", open(s.here("m"), "rb").read()[50000:50004] == b"mmap")
        open(s.here("fresh"), "w").write("1"); open(s.there("fresh")).read(); open(s.here("fresh"), "w").write("changed"); time.sleep(1.2)
        ok("a change on the other side is seen", open(s.there("fresh")).read() == "changed")
        for c in ("git init -q r", "cd r && git config user.email a@b && git config user.name a", "cd r && for i in $(seq 200); do echo $i > f$i; done && git add . && git commit -qm x && git gc -q", "cd r && git fsck --full --strict && test -z \"$(git status --porcelain)\""):
            r = subprocess.run(c, shell=True, cwd=s.there(), capture_output=True, text=True)
            if r.returncode: break
        ok("git", r.returncode == 0, r.stderr[-200:])
    ok("ended well", s.code == 0)

def cut():
    """The connection ends in the middle of things."""
    s = Shared("here"); f = open(s.there("x"), "wb"); f.write(b"1" * 100000); f.flush(); os.fsync(f.fileno())
    s.p.kill(); s.p.wait(); time.sleep(0.3)
    def go(): f.write(b"2" * 100000); f.flush(); os.fsync(f.fileno())
    fails("writing after the cut fails", go)
    try: f.close()
    except OSError: pass
    with Shared("here", s.src) as t: ok("mounted again in its place", t.at == s.at and os.path.getsize(t.there("x")) == 100000, t.at)

def full():
    d = os.path.join(HOME, "small"); os.makedirs(d); subprocess.run(["mount", "-t", "tmpfs", "-o", "size=4m", "tmpfs", d], check=True)
    try:
        with Shared("here", d) as s:
            def go():
                f = os.open(s.there("x"), os.O_WRONLY | os.O_CREAT)
                try: [os.write(f, bytes(1 << 20)) for _ in range(8)]
                finally: os.close(f)
            fails("a full disk is told", go, 28)
    finally: subprocess.run(["umount", "-l", d])

TESTS = [basics, server, chaos, together, speed] + ([] if WIN else [linux, cut] + ([full] if os.geteuid() == 0 else []))
try:
    for f in TESTS:
        if sys.argv[2:] and f.__name__ not in sys.argv[2:]: continue
        print("==", f.__name__, flush=True)
        try: f()
        except Exception as e:
            import traceback; traceback.print_exc(); ok(f.__name__, False, repr(e))
finally:
    if not WIN: subprocess.run("grep -oE '[^ ]+ rw[^-]*- fuse.glidedesk' /proc/self/mountinfo | cut -d' ' -f1 | grep -F " + HOME + " | xargs -r -n1 fusermount3 -uz", shell=True)
    shutil.rmtree(HOME, ignore_errors=True)
sys.exit(bool(failed) and "failed: " + ", ".join(failed))
