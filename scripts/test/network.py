#!/usr/bin/env python3
"""A session over bad networks: the host shows an X display with something moving, the client
is in a network of its own, and what is between them loses, delays, reorders or chokes the
packets (netem). It counts how much of the time the picture stood still.

    network.py path/to/glidedesk-host path/to/glidedesk-dump [case...]

The host is built with `--features x11`. Needs Linux with netem, iproute2, util-linux, Xvfb,
python3-tk and ffplay, and Chrome with chromedriver for the cases `web-...`; no root, where a user may make namespaces. Only its own network is touched.
"""
import json, os, re, signal, subprocess, sys, tempfile, time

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
sh("ip", "addr", "add", "10.9.0.1/24", "dev", "gd0"); sh("ip", "addr", "add", "10.9.0.3/24", "dev", "gd0"); sh("ip", "link", "set", "gd0", "up"); sh("ip", "link", "set", "lo", "up")
sh(*CLIENT, "ip", "addr", "add", "10.9.0.2/24", "dev", "gd1"); sh(*CLIENT, "ip", "link", "set", "gd1", "up"); sh(*CLIENT, "ip", "link", "set", "lo", "up")

def network(down="", up=None):
    """netem on the way to the client and on the way back; `None`: the same both ways."""
    for prefix, dev, how in ((), "gd0", down), (CLIENT, "gd1", down if up is None else up):
        sh(*prefix, "tc", "qdisc", "del", "dev", dev, "root", check=False)
        if how: sh(*prefix, "tc", "qdisc", "add", "dev", dev, "root", "netem", "limit", "20000", *how.split())

def dump(*args, seconds=SECONDS, at="10.9.0.1"):
    return [*CLIENT, DUMP, at, "--native", "--user", "gd", "--width", WIDTH, "--height", HEIGHT,
            "--seconds", str(seconds), "--no-input", "--out", "/dev/null", *args]

ENV = dict(GLIDEDESK_PASSWORD="network-test", DISPLAY=SCREEN, RUST_LOG="info,glidedesk_host=debug,glidedesk_client=debug")
HOST_ARGS = os.environ.get("GD_HOST_ARGS", "").split()
FRESH = dict(XDG_CONFIG_HOME=f"{TMP}/config", XDG_RUNTIME_DIR=TMP)

def run(name, *args, seconds=SECONDS, **more):
    p = subprocess.run(dump(*args, seconds=seconds, **more), capture_output=True, text=True, env=dict(os.environ, **ENV), timeout=seconds + 120)
    open(f"{TMP}/{name}.client.log", "w").write(p.stderr + p.stdout)
    return p.stdout

def watch(name, seconds=SECONDS, **more):
    """Something moving, for some seconds: frames a second, freezes, seconds frozen, longest gap."""
    out = run(name, seconds=seconds, **more)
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

def another():
    """The host's second address: it answers from the first."""
    p = moving()
    try: fps, *_, text = watch("another-address", 4, at="10.9.0.3"); ok("another-address", fps > 10, text)
    finally: stop(p)

class Browser:
    """Chrome, in the client's network, driven through chromedriver; a page of the host's."""
    def __enter__(self):
        self.driver = start("chromedriver", *CLIENT, os.environ.get("CHROMEDRIVER", "chromedriver"), "--port=9515", HOME=TMP); time.sleep(1.5)
        args = ["--headless=new", "--no-sandbox", "--ignore-certificate-errors", "--autoplay-policy=no-user-gesture-required", f"--window-size={WIDTH},{HEIGHT}"]
        chrome = {"args": args, **({"binary": os.environ["CHROME"]} if "CHROME" in os.environ else {})}
        self.at = "/session"; self.at += "/" + self.ask("", capabilities={"alwaysMatch": {"acceptInsecureCerts": True, "goog:chromeOptions": chrome}})["sessionId"]
        self.ask("/url", url="https://10.9.0.1:3390/")
        self.js("""$("user").value = "gd"; $("password").value = arguments[0]; $("form").requestSubmit(); window.times = [];
            const next = () => { times.push(performance.now()); video.requestVideoFrameCallback(next); }; video.requestVideoFrameCallback(next);""", ENV["GLIDEDESK_PASSWORD"])
        return self
    def ask(self, path, **body):
        r = subprocess.run([*CLIENT, "curl", "-sm60", "-d", json.dumps(body), f"http://127.0.0.1:9515{self.at}{path}"], capture_output=True, text=True).stdout
        v = json.loads(r)["value"]
        if isinstance(v, dict) and "error" in v: raise RuntimeError(v["message"].splitlines()[0])
        return v
    def js(self, script, *args): return self.ask("/execute/sync", script=script, args=args)
    def watch(self, seconds):
        self.js("times.length = 0"); time.sleep(seconds)
        fps, freezes, frozen, longest = self.js("""const t = [performance.now() - arguments[0] * 1000, ...times.slice(1), performance.now()];
            const gaps = t.slice(1).map((v, i) => v - t[i]), long = gaps.filter(g => g > 150);
            return [times.length / arguments[0], long.length, long.reduce((a, b) => a + b, 0) / 1000, Math.max(...gaps)]""", seconds)
        return fps, freezes, frozen, f"{fps:.1f} fps, freezes {freezes}, frozen {frozen:.2f} s, longest gap {longest:.0f} ms " + self.js("""return $("stats").textContent + $("error").textContent""")
    def __exit__(self, *_):
        try: self.ask("/url", url="about:blank"); subprocess.run([*CLIENT, "curl", "-sm9", "-X", "DELETE", f"http://127.0.0.1:9515{self.at}"], capture_output=True)
        finally: stop(self.driver)

def web(wanted):
    """The same in a browser, over WebRTC."""
    p = moving()
    try:
        with Browser() as b:
            time.sleep(4); clean, *_, text = b.watch(6); ok("web-clean", clean > 10, text)
            for name in wanted:
                if name == "web-cut-3":
                    network("loss 100%"); time.sleep(3); network(); fps = 0; end = time.time() + 25
                    # The browser's estimate of the link takes some seconds to come back.
                    while fps <= clean / 2 and time.time() < end: fps, _, _, text = b.watch(3)
                    ok(name, fps > clean / 2, text + f", {25 - end + time.time():.0f} s later"); continue
                down, up, *_ = CASES[name[4:]]; network(down, up); time.sleep(3)
                fps, _, _, text = b.watch(SECONDS); ok(name, fps > WEB[name], text); network(); time.sleep(3)
    finally: network(); stop(p)

# Frames a second a browser must show: it retransmits what is lost, so it takes less than ours.
WEB = {"web-loss-1": 15, "web-loss-5": 15, "web-loss-15": 0, "web-delay-100": 15, "web-wan": 15}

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

def blocked():
    """No UDP from the server, as behind a firewall: the user is told, and the picture comes once it passes."""
    p = moving()
    try:
        sh("tc", "qdisc", "add", "dev", "gd0", "clsact")
        sh("tc", "filter", "add", "dev", "gd0", "egress", "protocol", "ip", "u32", "match", "ip", "protocol", "17", "0xff", "action", "drop")
        c = subprocess.Popen(dump(seconds=14), stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=dict(os.environ, **ENV))
        time.sleep(8); sh("tc", "qdisc", "del", "dev", "gd0", "clsact")
        out, err = c.communicate(timeout=60); open(f"{TMP}/udp-blocked.client.log", "w").write(err + out)
        ok("udp-blocked, the user is told", "UDP from the server does not arrive" in err)
        ok("udp-blocked, the picture comes", int(re.search(r"frames (\d+)", out)[1]) > 30, out.splitlines()[0])
    finally: sh("tc", "qdisc", "del", "dev", "gd0", "clsact", check=False); stop(p)

def main():
    os.environ["DISPLAY"] = SCREEN
    wanted = sys.argv[3:] or [*CASES, "another-address", "udp-blocked", "latency", *WEB, "web-cut-3", "cut-3", "cut-20"]
    start("x", "Xvfb", SCREEN, "-screen", "0", f"{SIZE}x24", "-nolisten", "tcp"); time.sleep(1.5)
    host = start("host", HOST, "serve", "--x11", SCREEN, "--encoder", "software", "--web-bind", "0.0.0.0:3390", "--user", "gd", "--fps", FPS, *HOST_ARGS, **ENV, **FRESH)
    start("web", sys.executable, "-m", "http.server", "-b", "127.0.0.1", "-d", TMP, "7002")
    time.sleep(3)
    if host.poll() is not None: sys.exit(open(f"{TMP}/host.log").read())
    if set(wanted) & {*CASES}: pictures(wanted)
    if "another-address" in wanted: another()
    if "udp-blocked" in wanted: blocked()
    if "latency" in wanted: latency()
    if pages := [w for w in wanted if w.startswith("web-")]: web(pages)
    for w in wanted:
        if w.startswith("cut-"): cut(int(w[4:]))
    ok("the host is still there", host.poll() is None)

try: main()
finally:
    for p in reversed(running[:]): stop(p)
    print("logs in", TMP)
print(f"{len(failed)} failed", *failed)
sys.exit(bool(failed))
