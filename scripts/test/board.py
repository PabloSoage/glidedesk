#!/usr/bin/env python3
"""Shares simulated hardware of this Linux system with itself (`fake_usb share`) and checks
the USB devices that come out through the kernel's own drivers. As root, in a machine that
can be lost (a virtual one, CI): it makes disks and mounts them.

    board.py path/to/fake_usb [gpio] [serial] [disk]

What the kernel has no driver or simulator for is skipped, and said.
"""
import os,sys,time,struct,fcntl,subprocess,glob,select,hashlib,termios,pty,re
F=os.path.abspath(sys.argv[1]); failed=[]; os.umask(0o22)
def share(id):
    p=subprocess.Popen([F,"share",id],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,text=True)
    l=p.stdout.readline().strip(); return p,l
def end(p):
    p.stdin.write("x"); p.stdin.close(); r=p.wait(10); rest=p.stdout.read().strip()
    ok("ended well",r==0,rest)
def wait(f,t=6):
    e=time.time()+t
    while time.time()<e:
        r=f()
        if r: return r
        time.sleep(0.05)
def new(pattern,before): return wait(lambda: sorted(set(glob.glob(pattern))-before))
def ok(n,c,extra=""):
    if not c: failed.append(n)
    print(("PASS " if c else "FAIL ")+n,extra,flush=True)
def sh(c): return subprocess.run(c,shell=True,capture_output=True,text=True)
def section(f):
    print("==",f.__name__,flush=True)
    try: f()
    except Exception as e:
        import traceback; traceback.print_exc(); ok(f.__name__,False,repr(e))

LINE,SETV,GETV,CONF=0xc250b407,0xc010b40f,0xc010b40e,0xc110b40d
def conf(flags,val=None):
    n=0 if val is None else 1
    return struct.pack("<QI20x",flags,n)+(struct.pack("<IIQQ",2,0,val,1) if n else b"").ljust(240,b"\0")
def line(chip,off,flags,val=None):
    b=bytearray(struct.pack("<I",off).ljust(256,b"\0")+b"test".ljust(32,b"\0")+conf(flags,val)+struct.pack("<II20xi",1,0,0))
    fd=os.open(chip,os.O_RDWR); fcntl.ioctl(fd,LINE,b); os.close(fd); return struct.unpack_from("<i",b,588)[0]
def get(l): b=bytearray(struct.pack("<QQ",0,1)); fcntl.ioctl(l,GETV,b); return struct.unpack("<QQ",b)[0]
def put(l,v): fcntl.ioctl(l,SETV,bytearray(struct.pack("<QQ",v,1)))

def gpio():
    c="/sys/kernel/config/gpio-sim/t"; os.makedirs(c+"/bank0"); open(c+"/bank0/num_lines","w").write("40"); open(c+"/live","w").write("1")
    dev=open(c+"/dev_name").read().strip(); chip=open(c+"/bank0/chip_name").read().strip()
    sim=f"/sys/devices/platform/{dev}/{chip}/sim_gpio%d/%s"
    before=set(glob.glob("/dev/gpiochip*"))
    p,l=share("gpio:"+chip[8:]+"=3+4+5"); print("  ",l)
    n=new("/dev/gpiochip*",before); ok("a new chip",bool(n),n)
    n=n[0]; time.sleep(0.5)
    o=line(n,3,1<<3,1); ok("output starts at 1",open(sim%(3,"value")).read().strip()=="1")
    put(o,0); ok("output to 0",open(sim%(3,"value")).read().strip()=="0")
    t=time.time(); [put(o,i&1) for i in range(500)]; print("   one change: %.0f us"%((time.time()-t)*2000))
    i=line(n,4,1<<2); a=get(i); open(sim%(4,"pull"),"w").write("pull-up"); b=get(i); ok("input",(a,b)==(0,1),(a,b))
    e=line(n,5,1<<2|1<<4|1<<5); got=[]
    for v in ("pull-up","pull-down","pull-up"):
        open(sim%(5,"pull"),"w").write(v)
        if select.select([e],[],[],2)[0]: got.append(struct.unpack_from("<QI",os.read(e,48))[1])
    ok("edges",got==[1,2,1],got)
    try: line(n,6,1<<2); ok("a line not chosen is refused",False)
    except OSError as x: ok("a line not chosen is refused",True,x)
    try: line("/dev/"+chip,3,1<<2); ok("taken lines are busy here",False)
    except OSError as x: ok("taken lines are busy here",True,x)
    for f in (o,i,e): os.close(f)
    time.sleep(0.2); x=line("/dev/"+chip,3,1<<2); os.close(x); ok("a line let go is free",True)
    end(p); ok("gone",wait(lambda: not os.path.exists(n)))

def serial():
    m,s=pty.openpty(); path=os.ttyname(s); before=set(glob.glob("/dev/ttyACM*"))
    p,l=share("serial:"+path); print("  ",l)
    n=new("/dev/ttyACM*",before); ok("a new port",bool(n),n)
    f=os.open(n[0],os.O_RDWR|os.O_NOCTTY)
    a=termios.tcgetattr(f); a[0]=a[1]=a[3]=0; a[2]=termios.CS8|termios.CREAD|termios.CLOCAL; a[4]=a[5]=termios.B57600; termios.tcsetattr(f,termios.TCSANOW,a); time.sleep(0.3)
    q=sh(f"stty -F {path} -a").stdout; ok("its speed is set here","57600" in q,q.split(";")[0])
    os.write(m,b"\x00\xff\r\nhello"); got=b""
    while select.select([f],[],[],1)[0]:
        got+=os.read(f,100)
        if len(got)>=9: break
    ok("from the port",got==b"\x00\xff\r\nhello",got)
    data=os.urandom(200000); out=b""; sent=0; os.set_blocking(f,False); e=time.time()+20
    while len(out)<len(data) and time.time()<e:
        r,w,_=select.select([m],[f] if sent<len(data) else [],[],1)
        if w:
            try: sent+=os.write(f,data[sent:sent+4096])
            except BlockingIOError: pass
        if r: out+=os.read(m,65536)
    ok("200 kB to the port",out==data,(len(out),"%.1f s"%(20-(e-time.time()))))
    os.close(f); end(p)

def disk():
    img="/tmp/d.img"; f=open(img,"wb"); f.truncate(400<<20); f.close(); before=set(glob.glob("/dev/sd*"))
    p,l=share("disk:"+img); print("  ",l)
    n=new("/dev/sd*",before); ok("a new drive",bool(n),n); d=n[0]
    r=sh(f"mkfs.ext4 -q {d} && mkdir -p /tmp/a && mount {d} /tmp/a"); ok("made and mounted",r.returncode==0,r.stderr)
    b=os.urandom(1<<20); h=hashlib.sha256(); t=time.time()
    with open("/tmp/a/big","wb") as o:
        for i in range(200): x=b[i:]+b[:i]; o.write(x); h.update(x)
        o.flush(); os.fsync(o.fileno())
    print("   written: %.0f MB/s"%(200*1.048/(time.time()-t))); open("/proc/sys/vm/drop_caches","w").write("3"); t=time.time()
    g=hashlib.sha256()
    with open("/tmp/a/big","rb") as o:
        while x:=o.read(1<<20): g.update(x)
    print("   read: %.0f MB/s"%(200*1.048/(time.time()-t))); ok("the same bytes",g.digest()==h.digest())
    ok("unmounted",sh("umount /tmp/a").returncode==0); end(p); wait(lambda: not os.path.exists(d))
    r=sh(f"fsck.ext4 -fn {img}"); ok("the image is sound",r.returncode==0,r.stdout.splitlines()[-1:])
    lo=sh(f"losetup -f --show {img}").stdout.strip(); sh(f"mount {lo} /tmp/a")
    ok("here with the data",hashlib.sha256(open("/tmp/a/big","rb").read()).digest()==h.digest())
    q=subprocess.run([F,"share","disk:"+lo],stdin=subprocess.DEVNULL,capture_output=True,text=True); ok("a mounted disk is refused",q.returncode!=0 and "unmount" in q.stderr,q.stderr.strip())
    sh("umount /tmp/a"); before=set(glob.glob("/dev/sd*"))
    p,l=share("disk-ro:"+lo); n=new("/dev/sd*",before); ok("read-only",sh(f"blockdev --getro {n[0]}").stdout.strip()=="1")
    q=sh(f"mount {lo} /tmp/a"); ok("while shared it cannot be mounted here",q.returncode!=0,q.stderr.strip()[:90]); end(p)

print(sh(F+" list").stdout)
NEEDS={"gpio":["gpio-sim","gpio-dln2"],"serial":["cdc-acm"],"disk":["usb-storage","loop"]}
def there(m): return sh("modprobe "+m).returncode==0 or os.path.exists("/sys/module/"+m.replace("-","_"))
if not there("vhci-hcd"): sys.exit("no vhci-hcd in this kernel")
for f in (gpio,serial,disk):
    if sys.argv[2:] and f.__name__ not in sys.argv[2:]: continue
    missing=[m for m in NEEDS[f.__name__] if not there(m)]
    if missing: print("SKIP",f.__name__,"- this kernel has no",*missing); continue
    section(f)
print("== kernel"); print("\n".join(l for l in sh("dmesg").stdout.splitlines() if re.search(r"BUG|Oops|WARN|refcount|error|dln2|Call Trace",l) and "ACPI" not in l)[-2500:])
sys.exit(bool(failed) and "failed: "+", ".join(failed))
