#!/usr/bin/env python3
"""A session over bad networks: the host shows an X display with something moving, the client
is in a network of its own, and what is between them loses, delays, reorders or chokes the
packets (netem). It counts how much of the time the picture stood still.

    network.py path/to/glidedesk-host path/to/glidedesk-dump [case...]

The host is built with `--features x11`. Needs Linux with netem, iproute2, util-linux, Xvfb,
python3-tk and ffplay; no root, where a user may make namespaces. Only its own network is touched.
"""
import os, re, signal, subprocess, sys, tempfile, time

HOST, DUMP = (os.path.abspath(p) for p in sys.argv[1:3])
HERE = os.path.abspath(__file__)
if not os.environ.get("GD_NETNS"):
    os.environ["GD_NETNS"] = "1"
    os.execvp("unshare", ["unshare", *([] if os.geteuid() == 0 else ["-r"]), "-n", sys.executable, HERE, *sys.argv[1:]])

TMP = tempfile.mkdtemp(prefix="gd-net-")
SCREEN = f":{100 + os.getpid() % 30000}"
SECONDS = int(os.environ.get("GD_SECONDS", "12"))
SIZE = os.environ.get("GD_SIZE", "1280x720")
FPS = os.environ.get("GD_FPS", "60")
WIDTH, HEIGHT = SIZE.split("x")
failed, running = [], []

def ok(name, good, extra=""):
    if not good: failed.append(name)
    print(("PASS " if good else "FAIL ") + name, extra, flush=True)

def sh(*a, check=True): return subprocess.run(a, check=check, capture_output=True, text=True).stdout

def start(name, *a, **env):
    p = subprocess.Popen(a, stdout=open(f"{TMP}/{name}.log", "a"), stderr=subprocess.STDOUT, env=dict(os.environ, **env))
    running.append(p)
    return p

def stop(p):
    p.send_signal(signal.SIGTERM)
    try: p.wait(5)
    except subprocess.TimeoutExpired: p.kill(); p.wait()
    running.remove(p)

other = start("client-net", "unshare", "-n", "sleep", "infinity")
time.sleep(.5)
sh("ip", "link", "add", "gd0", "type", "veth", "peer", "name", "gd1", "netns", str(other.pid))
CLIENT = ["nsenter", "-t", str(other.pid), "-n"]
sh("ip", "addr", "add", "10.9.0.1/24", "dev", "gd0"); sh("ip", "link", "set", "gd0", "up"); sh("ip", "link", "set", "lo", "up")
sh(*CLIENT, "ip", "addr", "add", "10.9.0.2/24", "dev", "gd1"); sh(*CLIENT, "ip", "link", "set", "gd1", "up"); sh(*CLIENT, "ip", "link", "set", "lo", "up")

def network(down="", up=None):
    """netem on the way to the client and on the way back; `None`: the same both ways."""
    for prefix, dev, how in ((), "gd0", down), (CLIENT, "gd1", down if up is None else up):
        sh(*prefix, "tc", "qdisc", "del", "dev", dev, "root", check=False)
        if how: sh(*prefix, "tc", "qdisc", "add", "dev", dev, "root", "netem", "limit", "20000", *how.split())

def dump(*args, seconds=SECONDS):
    return [*CLIENT, DUMP, "10.9.0.1", "--native", "--user", "gd", "--width", WIDTH, "--height", HEIGHT,
            "--seconds", str(seconds), "--no-input", "--out", "/dev/null", *args]

ENV = dict(GLIDEDESK_PASSWORD="network-test", DISPLAY=SCREEN, RUST_LOG="info,glidedesk_host=debug,glidedesk_client=debug")
HOST_ARGS = os.environ.get("GD_HOST_ARGS", "").split()
FRESH = dict(XDG_CONFIG_HOME=f"{TMP}/config", XDG_RUNTIME_DIR=TMP)

def run(name, *args, seconds=SECONDS):
    p = subprocess.run(dump(*args, seconds=seconds), capture_output=True, text=True, env=dict(os.environ, **ENV), timeout=seconds + 120)
    open(f"{TMP}/{name}.client.log", "w").write(p.stderr + p.stdout)
    return p.stdout

def watch(name, seconds=SECONDS):
    """Something moving, for some seconds: frames a second, freezes, seconds frozen, longest gap."""
    out = run(name, seconds=seconds)
    fps = re.search(r"\(([\d.]+) fps\)", out); f = re.search(r"freezes (\d+), frozen ([\d.]+) s, longest gap (\d+) ms", out)
    if not f: return 0.0, 0, float(seconds), seconds * 1000, out.strip()
    return float(fps[1]), int(f[1]), float(f[2]), int(f[3]), f"{fps[1]} fps, {f[0]}"

def moving():
    p = start("picture", "ffplay", "-loglevel", "error", "-an", "-noborder", "-left", "0", "-top", "0",
              "-f", "lavfi", f"testsrc2=size={SIZE}:rate={FPS}", DISPLAY=SCREEN, SDL_AUDIODRIVER="dummy")
    time.sleep(1.5)
    return p

# down, up (None: as down), least share of the clean frame rate, most seconds frozen in ten
CASES = {
    "clean":        ("", None, 1, .2),
    "loss-1":       ("loss 1%", "", .9, .2),
    "loss-5":       ("loss 5%", "", .8, .5),
    "loss-15":      ("loss 15%", "", .4, 2),
    "loss-5-both":  ("loss 5%", None, .7, 1),
    "bursts":       ("loss gemodel 1% 25% 80% 0.1%", "", .7, 1),
    "jitter":       ("delay 15ms 8ms", None, .8, .5),
    "delay-100":    ("delay 50ms", None, .8, .5),
    "delay-300":    ("delay 150ms", None, .7, .8),
    "delay-700":    ("delay 350ms", None, .5, 1.5),
    "wan":          ("delay 25ms 5ms loss 1%", None, .8, .5),
    "10mbit":       ("rate 10mbit delay 10ms", "delay 10ms", .5, 1.5),
    "3mbit":        ("rate 3mbit delay 20ms", "delay 20ms", .2, 3),
}

def pictures(wanted):
    p = moving(); clean = None
    try:
        for name, (down, up, share, frozen) in CASES.items():
            if name not in wanted and name != "clean": continue
            network(down, up)
            fps, _, still, _, text = watch(name)
            if name == "clean": clean = fps; ok(name, fps > 10, text); continue
            ok(name, fps >= share * clean and still <= frozen * SECONDS / 10, text)
    finally: network(); stop(p)

KEYS = """
import tkinter
t = tkinter.Tk(); t.geometry("400x300+0+0"); t.configure(bg="black")
t.bind("<KeyPress>", lambda _: t.configure(bg="white" if t["bg"] == "black" else "black"))
t.update(); t.focus_force(); t.mainloop()
"""

def latency():
    """From a key to the picture it changes."""
    p = start("keys", sys.executable, "-c", KEYS, DISPLAY=SCREEN); time.sleep(1.5)
    try:
        for name, how, trip in ("latency", "", 0), ("latency-100", "delay 50ms", 100):
            network(how)
            out = run(name, "--latency", "15", seconds=1)
            m = re.search(r"median ([\d.]+)", out)
            ok(name, bool(m) and float(m[1]) < trip + 60, out.splitlines()[0] if out else "")
    finally: network(); stop(p)

def cut(seconds):
    """No network at all for some seconds, in the middle of a session with a forwarded port."""
    name = f"cut-{seconds}"; p = moving()
    try:
        c = subprocess.Popen(dump("-L", "7001:127.0.0.1:7002", seconds=seconds + 15), stdout=subprocess.PIPE, stderr=open(f"{TMP}/{name}.client.log", "w"), text=True, env=dict(os.environ, **ENV))
        time.sleep(8); network("loss 100%"); time.sleep(seconds); network()
        time.sleep(4); web = subprocess.run([*CLIENT, "curl", "-sm5", "http://127.0.0.1:7001/"], capture_output=True, text=True).stdout
        out = c.communicate(timeout=60)[0]
        m = re.search(r"freezes (\d+), frozen ([\d.]+) s, longest gap (\d+) ms", out)
        ok(name, bool(m) and c.returncode == 0 and float(m[2]) < seconds + 3, m[0] if m else out)
        ok(name + ", its port", "client-net.log" in web)
    finally: network(); stop(p)

def main():
    os.environ["DISPLAY"] = SCREEN
    wanted = sys.argv[3:] or [*CASES, "latency", "cut-3", "cut-20"]
    start("x", "Xvfb", SCREEN, "-screen", "0", f"{SIZE}x24", "-nolisten", "tcp"); time.sleep(1.5)
    host = start("host", HOST, "serve", "--x11", SCREEN, "--encoder", "software", "--no-web", "--user", "gd", "--fps", FPS, *HOST_ARGS, **ENV, **FRESH)
    start("web", sys.executable, "-m", "http.server", "-b", "127.0.0.1", "-d", TMP, "7002")
    time.sleep(3)
    if host.poll() is not None: sys.exit(open(f"{TMP}/host.log").read())
    if set(wanted) & {*CASES}: pictures(wanted)
    if "latency" in wanted: latency()
    for w in wanted:
        if w.startswith("cut-"): cut(int(w[4:]))
    ok("the host is still there", host.poll() is None)

try: main()
finally:
    for p in reversed(running[:]): stop(p)
    print("logs in", TMP)
print(f"{len(failed)} failed", *failed)
sys.exit(bool(failed))
