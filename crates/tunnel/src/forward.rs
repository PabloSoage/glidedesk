//! Ports forwarded through the session, as `ssh -L` and `ssh -R` do.
//!
//! The client decides everything: the server opens connections and listens only where the
//! client asks, within its [`Policy`]; and the client connects, for the server, only to the
//! addresses of its own remote forwards, never to one the server names.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tracing::{debug, info};

use crate::mux::{Incoming, Mux, Target};

const LOCALHOST: &str = "127.0.0.1";
/// How long a connection to a forwarded port's target may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Direction {
    /// A port of the server's side, here (`ssh -L`).
    Local,
    /// A port of this side, on the server (`ssh -R`).
    Remote,
}

/// One forwarded port: where to listen, and where its connections go.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Forward {
    pub direction: Direction,
    pub listen_host: String,
    pub listen_port: u16,
    pub host: String,
    pub port: u16,
}

impl Forward {
    /// [`Self::parse`] for a `-L` option.
    pub fn local(s: &str) -> Result<Self, String> {
        Self::parse(Direction::Local, s)
    }

    /// [`Self::parse`] for a `-R` option.
    pub fn remote(s: &str) -> Result<Self, String> {
        Self::parse(Direction::Remote, s)
    }

    /// `[[address:]port:]host:port`, or just a port (the same one at both ends), as ssh
    /// writes them; IPv6 addresses in brackets. Without an address it listens on the
    /// loopback only.
    pub fn parse(direction: Direction, s: &str) -> Result<Self, String> {
        let bad = || format!("{s:?}: not a port, port:host:port or address:port:host:port");
        let parts = split(s.trim()).ok_or_else(bad)?;
        let port = |p: &str| p.parse::<u16>().ok().filter(|&p| p != 0).ok_or_else(bad);
        let host = |h: &str| {
            let ok = !h.is_empty()
                && h.len() <= 253
                && h.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'));
            ok.then(|| h.to_owned()).ok_or_else(bad)
        };
        let (listen_host, listen_port, host, port) = match parts.as_slice() {
            [p] => (LOCALHOST.into(), port(p)?, LOCALHOST.into(), port(p)?),
            [h, p] => (LOCALHOST.into(), port(p)?, host(h)?, port(p)?),
            [l, h, p] => (LOCALHOST.into(), port(l)?, host(h)?, port(p)?),
            [a, l, h, p] => (
                if a == "*" { "0.0.0.0".into() } else { host(a)? },
                port(l)?,
                host(h)?,
                port(p)?,
            ),
            _ => return Err(bad()),
        };
        Ok(Self {
            direction,
            listen_host,
            listen_port,
            host,
            port,
        })
    }

    /// The address as [`Forward::parse`] reads it.
    pub fn spec(&self) -> String {
        let b = |h: &str| {
            if h.contains(':') {
                format!("[{h}]")
            } else {
                h.to_owned()
            }
        };
        let listen = if self.listen_host == LOCALHOST {
            String::new()
        } else {
            format!("{}:", b(&self.listen_host))
        };
        format!("{listen}{}:{}:{}", self.listen_port, b(&self.host), self.port)
    }
}

/// `local:8080:host:80` or `remote:…`: how profiles store them.
impl fmt::Display for Forward {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let d = match self.direction {
            Direction::Local => "local",
            Direction::Remote => "remote",
        };
        write!(f, "{d}:{}", self.spec())
    }
}

impl FromStr for Forward {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s.trim().split_once(':') {
            Some(("local", rest)) => Self::parse(Direction::Local, rest),
            Some(("remote", rest)) => Self::parse(Direction::Remote, rest),
            _ => Err(format!("{s:?}: it starts with neither local: nor remote:")),
        }
    }
}

/// The parts between colons, brackets taken off.
fn split(s: &str) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    let mut rest = s;
    loop {
        let (part, after) = if let Some(r) = rest.strip_prefix('[') {
            let (inside, after) = r.split_once(']')?;
            (inside, after)
        } else {
            let end = rest.find(':').unwrap_or(rest.len());
            rest.split_at(end)
        };
        parts.push(part.to_owned());
        if after.is_empty() {
            return Some(parts);
        }
        rest = after.strip_prefix(':')?;
    }
}

/// What a server lets its clients do. They have logged in as the user of the session, who
/// could open the same connections from the desktop; still, an owner may want a session
/// that gives the screen and nothing more.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    /// Forward ports at all.
    pub allow: bool,
    /// Listen on addresses other than the loopback (ssh's `GatewayPorts`).
    pub public_listeners: bool,
    /// Take the client's USB devices. Off unless the owner asks for it: a device reaches
    /// the kernel's drivers, and everyone who uses the machine.
    pub usb: bool,
    /// Mount the client's folders and share the server's, as this user.
    pub folders: Option<crate::folder::Place>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            allow: true,
            public_listeners: false,
            usb: false,
            folders: Some(crate::folder::Place::default()),
        }
    }
}

/// Listens on `host`, which must be an address or `localhost` (never a name to resolve: it
/// could turn out to be anything).
async fn bind(host: &str, port: u16, public: bool) -> io::Result<TcpListener> {
    let ip: IpAddr = if host.eq_ignore_ascii_case("localhost") {
        IpAddr::from([127, 0, 0, 1])
    } else {
        host.parse()
            .map_err(|_| io::Error::other(format!("{host}: not an address to listen on")))?
    };
    if !public && !ip.is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the server forwards ports on its loopback only (--forward-public allows more)",
        ));
    }
    TcpListener::bind((ip, port)).await
}

async fn connect(host: &str, port: u16) -> io::Result<TcpStream> {
    let s = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host, port)))
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
    let _ = s.set_nodelay(true);
    Ok(s)
}

/// Takes what clients ask for on `incoming` that is about ports; what is not goes to
/// `other`. Returns when the connection ends.
pub async fn serve(
    mux: Mux,
    mut incoming: mpsc::Receiver<Incoming>,
    policy: Policy,
) {
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        let inc = tokio::select! {
            i = incoming.recv() => match i { Some(i) => i, None => break },
            Some(_) = tasks.join_next() => continue,
        };
        match inc.target.clone() {
            Target::Tcp { .. } | Target::Listen { .. } if !policy.allow => {
                inc.refuse("this server does not forward ports");
            }
            Target::Tcp { host, port } => {
                tasks.spawn(async move {
                    match connect(&host, port).await {
                        Ok(mut tcp) => {
                            debug!(host, port, "Forwarding a connection");
                            if let Ok(mut s) = inc.accept().await {
                                let _ = crate::mux::carry(&mut s, &mut tcp).await;
                            }
                        }
                        Err(e) => inc.refuse(&e.to_string()),
                    }
                });
            }
            Target::Listen { host, port } => {
                let mux = mux.clone();
                tasks.spawn(async move {
                    match bind(&host, port, policy.public_listeners).await {
                        Ok(l) => {
                            let _ = listen_for_client(mux, l, inc).await;
                        }
                        Err(e) => inc.refuse(&e.to_string()),
                    }
                });
            }
            Target::Usb(_) if !policy.usb => {
                inc.refuse("this server does not take USB devices (its --usb allows them)");
            }
            Target::Usb(device) => {
                tasks.spawn(crate::usb::plug(device, inc));
            }
            Target::Folder {
                name,
                read_only,
                case_sensitive,
            } => match policy.folders {
                Some(place) => {
                    tasks.spawn(crate::folder::take(name, read_only, case_sensitive, inc, place));
                }
                None => inc.refuse("this server does not share folders"),
            },
            Target::OpenFolder { path, read_only } => match policy.folders {
                Some(place) => {
                    tasks.spawn(crate::folder::give(path, read_only, inc, place));
                }
                None => inc.refuse("this server does not share folders"),
            },
            Target::Accepted { .. } => inc.refuse("not a server's request"),
        }
    }
}

/// Hands every connection to `listener` to the client until it closes the stream.
async fn listen_for_client(mux: Mux, listener: TcpListener, inc: Incoming) -> io::Result<()> {
    let id = inc.id();
    let addr = listener.local_addr()?;
    let mut control = inc.accept().await?;
    control.write_all(&addr.port().to_le_bytes()).await?;
    info!(%addr, "Listening for the client");
    let mut conns = tokio::task::JoinSet::new();
    let mut b = [0u8; 1];
    loop {
        tokio::select! {
            r = control.read(&mut b) => match r {
                Ok(n) if n > 0 => {}
                _ => break,
            },
            Some(_) = conns.join_next() => {}
            c = listener.accept() => {
                let Ok((mut tcp, _)) = c else {
                    // Out of file descriptors: not a reason to spin.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let _ = tcp.set_nodelay(true);
                let mux = mux.clone();
                conns.spawn(async move {
                    if let Ok(mut s) = mux.open(&Target::Accepted { listener: id }).await {
                        let _ = crate::mux::carry(&mut tcp, &mut s).await;
                    }
                });
            }
        }
    }
    info!(%addr, "No longer listening for the client");
    Ok(())
}

/// How a forward is doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    /// Until the session is up.
    Waiting,
    Active,
    Failed(String),
}

/// A forward and how it is doing, for the user.
#[derive(Clone, Debug)]
pub struct Entry {
    pub forward: Forward,
    pub state: State,
    /// Connections open now.
    pub connections: usize,
}

struct Item {
    entry: Entry,
    task: Option<tokio::task::AbortHandle>,
}

#[derive(Default)]
struct Items {
    list: Vec<Item>,
    /// Told when there is something new to forward.
    added: Arc<tokio::sync::Notify>,
    /// The session's connection, once there is one.
    up: Option<(Mux, tokio::runtime::Handle, Listeners)>,
}

/// The client's remote forwards by the stream of their listener.
type Listeners = Arc<Mutex<HashMap<u32, Forward>>>;

/// The client's forwarded ports: they can be added and removed at any time, before the
/// session or during it.
#[derive(Clone, Default)]
pub struct Forwards(Arc<Mutex<Items>>);

impl Forwards {
    pub fn of(list: impl IntoIterator<Item = Forward>) -> Self {
        let forwards = Self::default();
        for f in list {
            forwards.add(f);
        }
        forwards
    }

    pub fn list(&self) -> Vec<Entry> {
        let items = self.0.lock().unwrap();
        items.list.iter().map(|i| i.entry.clone()).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.0.lock().unwrap().list.is_empty()
    }

    pub fn add(&self, forward: Forward) {
        let mut items = self.0.lock().unwrap();
        if items.list.iter().any(|i| i.entry.forward == forward) {
            return;
        }
        let task = items.up.as_ref().map(|up| self.start(up, &forward));
        items.list.push(Item {
            entry: Entry {
                forward,
                state: State::Waiting,
                connections: 0,
            },
            task,
        });
        items.added.notify_one();
    }

    /// Returns when there is a forward that waits for a connection.
    pub async fn wanted(&self) {
        loop {
            let added = {
                let items = self.0.lock().unwrap();
                if items.list.iter().any(|i| i.entry.state == State::Waiting) {
                    return;
                }
                Arc::clone(&items.added)
            };
            added.notified().await;
        }
    }

    /// Stops it; its open connections end.
    pub fn remove(&self, forward: &Forward) {
        let mut items = self.0.lock().unwrap();
        items.list.retain(|i| {
            let keep = i.entry.forward != *forward;
            if !keep && let Some(t) = &i.task {
                t.abort();
            }
            keep
        });
    }

    /// Runs the forwards over the session's connection until it ends.
    pub async fn run(&self, mux: Mux, mut incoming: mpsc::Receiver<Incoming>) {
        /// Also when the session is given up midway: the next one starts them again.
        struct Down<'a>(&'a Forwards);
        impl Drop for Down<'_> {
            fn drop(&mut self) {
                let mut items = self.0.0.lock().unwrap();
                items.up = None;
                for i in &mut items.list {
                    if let Some(t) = i.task.take() {
                        t.abort();
                    }
                    i.entry.state = State::Waiting;
                    i.entry.connections = 0;
                }
            }
        }
        let _down = Down(self);
        let listeners = Listeners::default();
        let up = (
            mux.clone(),
            tokio::runtime::Handle::current(),
            Arc::clone(&listeners),
        );
        {
            let mut items = self.0.lock().unwrap();
            for i in &mut items.list {
                i.task = Some(self.start(&up, &i.entry.forward));
            }
            items.up = Some(up);
        }
        let mut conns = tokio::task::JoinSet::new();
        loop {
            let inc = tokio::select! {
                i = incoming.recv() => match i { Some(i) => i, None => break },
                Some(_) = conns.join_next() => continue,
            };
            // Only connections to our own listeners: a server must not get into this
            // side's network.
            let forward = match &inc.target {
                Target::Accepted { listener } => listeners.lock().unwrap().get(listener).cloned(),
                _ => None,
            };
            let Some(f) = forward else {
                inc.refuse("not asked for");
                continue;
            };
            let this = self.clone();
            conns.spawn(async move {
                match connect(&f.host, f.port).await {
                    Ok(mut tcp) => {
                        let _count = this.count(&f);
                        if let Ok(mut s) = inc.accept().await {
                            let _ = crate::mux::carry(&mut s, &mut tcp).await;
                        }
                    }
                    Err(e) => inc.refuse(&e.to_string()),
                }
            });
        }
    }

    /// Every forward shows this instead of starting (the server cannot do it).
    pub fn fail_all(&self, reason: &str) {
        for i in &mut self.0.lock().unwrap().list {
            i.entry.state = State::Failed(reason.to_owned());
        }
    }

    fn start(
        &self,
        (mux, rt, listeners): &(Mux, tokio::runtime::Handle, Listeners),
        f: &Forward,
    ) -> tokio::task::AbortHandle {
        let (this, mux, listeners, f) =
            (self.clone(), mux.clone(), Arc::clone(listeners), f.clone());
        rt.spawn(async move {
            let r = match f.direction {
                Direction::Local => this.local(&mux, &f).await,
                Direction::Remote => this.remote(&mux, &f, &listeners).await,
            };
            if let Err(e) = r {
                info!(forward = %f, %e, "Port not forwarded");
                this.set(&f, State::Failed(e.to_string()));
            }
        })
        .abort_handle()
    }

    async fn local(&self, mux: &Mux, f: &Forward) -> io::Result<()> {
        // The user's own computer and own choice: any address.
        let listener = bind(&f.listen_host, f.listen_port, true).await?;
        self.set(f, State::Active);
        info!(forward = %f, "Forwarding a port");
        let mut conns = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                Some(_) = conns.join_next() => {}
                c = listener.accept() => {
                    let Ok((mut tcp, _)) = c else {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    };
                    let _ = tcp.set_nodelay(true);
                    let (this, mux, f) = (self.clone(), mux.clone(), f.clone());
                    conns.spawn(async move {
                        let to = Target::Tcp { host: f.host.clone(), port: f.port };
                        match mux.open(&to).await {
                            Ok(mut s) => {
                                let _count = this.count(&f);
                                let _ = crate::mux::carry(&mut tcp, &mut s).await;
                            }
                            Err(e) => info!(forward = %f, %e, "Connection not forwarded"),
                        }
                    });
                }
            }
        }
    }

    async fn remote(&self, mux: &Mux, f: &Forward, listeners: &Listeners) -> io::Result<()> {
        let mut control = mux
            .open(&Target::Listen {
                host: f.listen_host.clone(),
                port: f.listen_port,
            })
            .await?;
        struct Gone(Listeners, u32);
        impl Drop for Gone {
            fn drop(&mut self) {
                self.0.lock().unwrap().remove(&self.1);
            }
        }
        listeners.lock().unwrap().insert(control.id(), f.clone());
        let _gone = Gone(Arc::clone(listeners), control.id());
        let mut port = [0u8; 2];
        control.read_exact(&mut port).await?;
        self.set(f, State::Active);
        info!(forward = %f, "Forwarding a port");
        let mut b = [0u8; 1];
        while control.read(&mut b).await? > 0 {}
        Err(io::Error::other("the server stopped listening"))
    }

    fn set(&self, f: &Forward, state: State) {
        self.with(f, |e| e.state = state);
    }

    fn with(&self, f: &Forward, change: impl FnOnce(&mut Entry)) {
        let mut items = self.0.lock().unwrap();
        if let Some(i) = items.list.iter_mut().find(|i| i.entry.forward == *f) {
            change(&mut i.entry);
        }
    }

    /// One more open connection, until the result is dropped.
    fn count(&self, f: &Forward) -> Counted {
        self.with(f, |e| e.connections += 1);
        Counted(self.clone(), f.clone())
    }
}

struct Counted(Forwards, Forward);

impl Drop for Counted {
    fn drop(&mut self) {
        self.0
            .with(&self.1, |e| e.connections = e.connections.saturating_sub(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mux::Side;

    #[test]
    fn specs_read_as_ssh_writes_them() {
        let f = |s: &str| Forward::parse(Direction::Local, s).map(|f| f.spec());
        assert_eq!(f("8080").unwrap(), "8080:127.0.0.1:8080");
        assert_eq!(f("db:5432").unwrap(), "5432:db:5432");
        assert_eq!(f("8080:web.lan:80").unwrap(), "8080:web.lan:80");
        assert_eq!(f("*:8080:web:80").unwrap(), "0.0.0.0:8080:web:80");
        assert_eq!(f("[::1]:80:[fe80::1]:81").unwrap(), "[::1]:80:[fe80::1]:81");
        for bad in ["", "0", "70000", "a:b", ":80", "1:2:3:4:5", "[::1", "80:a b:1", "x:1:a:2:"] {
            assert!(f(bad).is_err(), "{bad}");
        }
        let r: Forward = "remote:9000:localhost:3000".parse().unwrap();
        assert_eq!(r.direction, Direction::Remote);
        assert_eq!(r.to_string().parse::<Forward>().unwrap(), r);
    }

    async fn echo() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                tokio::spawn(async move {
                    let (mut r, mut w) = s.split();
                    let _ = tokio::io::copy(&mut r, &mut w).await;
                });
            }
        });
        port
    }

    async fn free_port() -> u16 {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        l.local_addr().unwrap().port()
    }

    fn session(policy: Policy) -> Forwards {
        let (a, b) = tokio::io::duplex(64 << 10);
        let (server, incoming) = Mux::start(b, Side::Server);
        tokio::spawn(serve(server, incoming, policy));
        let forwards = Forwards::default();
        let run = forwards.clone();
        tokio::spawn(async move {
            let (mux, incoming) = Mux::start(a, Side::Client);
            run.run(mux, incoming).await;
        });
        forwards
    }

    async fn settled(f: &Forwards) -> State {
        for _ in 0..500 {
            match f.list().pop().expect("no port to listen on").state {
                State::Waiting => tokio::time::sleep(Duration::from_millis(10)).await,
                s => return s,
            }
        }
        panic!("still waiting");
    }

    async fn round_trip(port: u16) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let data: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
        let (mut r, mut w) = s.split();
        let mut back = vec![0; data.len()];
        let (a, b) = tokio::join!(w.write_all(&data), r.read_exact(&mut back));
        a.unwrap();
        b.unwrap();
        assert!(back == data);
    }

    /// Whether what is sent there comes back. A connection alone says little: WSL accepts
    /// them for some seconds on ports already closed.
    async fn answers(port: u16) -> bool {
        let Ok(mut s) = TcpStream::connect((LOCALHOST, port)).await else {
            return false;
        };
        let mut b = [0; 1];
        s.write_all(b"x").await.is_ok()
            && matches!(
                tokio::time::timeout(Duration::from_secs(1), s.read(&mut b)).await,
                Ok(Ok(1))
            )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn both_directions() {
        for direction in [Direction::Local, Direction::Remote] {
            let forwards = session(Policy::default());
            let mut f = Forward {
                direction,
                listen_host: LOCALHOST.into(),
                listen_port: 0,
                host: LOCALHOST.into(),
                port: echo().await,
            };
            // Someone else may take the port between finding it free and listening on it.
            for _ in 0..5 {
                f.listen_port = free_port().await;
                forwards.add(f.clone());
                if settled(&forwards).await == State::Active {
                    break;
                }
                forwards.remove(&f);
            }
            assert_eq!(settled(&forwards).await, State::Active);
            let listen = f.listen_port;
            tokio::join!(round_trip(listen), round_trip(listen), round_trip(listen));
            // Removed during the session: the port closes.
            forwards.remove(&f);
            let mut open = true;
            for _ in 0..200 {
                open = answers(listen).await;
                if !open {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(!open, "{direction:?} still forwarding");
        }
    }

    #[tokio::test]
    async fn the_server_keeps_to_its_policy() {
        let public = Forward::parse(Direction::Remote, "0.0.0.0:45123:localhost:1").unwrap();
        let forwards = session(Policy::default());
        forwards.add(public);
        assert!(matches!(settled(&forwards).await, State::Failed(e) if e.contains("loopback")));
        let forwards = session(Policy {
            allow: false,
            public_listeners: true,
            usb: false,
            folders: None,
        });
        forwards.add(Forward::parse(Direction::Remote, "45124:localhost:1").unwrap());
        assert!(matches!(settled(&forwards).await, State::Failed(e) if e.contains("not forward")));
    }

    /// A server that asks the client to connect somewhere gets nothing.
    #[tokio::test]
    async fn a_server_does_not_reach_the_clients_network() {
        let (a, b) = tokio::io::duplex(64 << 10);
        let (server, _incoming) = Mux::start(b, Side::Server);
        tokio::spawn(async move {
            let (mux, incoming) = Mux::start(a, Side::Client);
            Forwards::default().run(mux, incoming).await;
        });
        let port = echo().await;
        let host = LOCALHOST.to_owned();
        for t in [
            Target::Tcp {
                host: host.clone(),
                port,
            },
            Target::Listen { host, port: 0 },
            Target::Accepted { listener: 1 },
        ] {
            assert!(server.open(&t).await.is_err(), "{t:?}");
        }
    }
}
