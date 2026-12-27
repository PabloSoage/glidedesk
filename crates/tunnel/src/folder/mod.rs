//! Folders shared between the two computers, in both directions: what is shared on one is
//! mounted on the other as a network drive, for any program.
//!
//! The side that has the folder ([`serve`]) does what the other asks, and nothing outside
//! the folder; the one that uses it ([`remote`]) is a file system for its kernel: [`fuse`]
//! on Linux, [`winfsp`] on Windows. They speak [`wire`] over a stream of the session's
//! tunnel, whose encryption also makes sure that not a bit changes on the way.
//!
//! When the connection ends the folder is unmounted; what was being done with it fails, as
//! with a disk that is pulled out, and it is mounted again in the next one.

#[cfg(target_os = "linux")]
pub mod fuse;
pub mod names;
pub mod remote;
pub mod serve;
pub mod wire;
#[cfg(windows)]
pub mod winfsp;

use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::sync::Notify;
use tracing::{info, warn};

use crate::forward::State;
use crate::mux::{Incoming, Mux, Stream, Target};
use remote::{Pump, Remote};
use serve::{AsUser, Folder};
use wire::{Hello, Welcome};

/// Whose files these are, for a program that does not run as that user.
#[derive(Clone, Copy, Debug)]
pub struct Place {
    /// Runs something as the user.
    pub as_user: AsUser,
    pub home: fn() -> io::Result<PathBuf>,
    /// The user as SDDL names it (Windows).
    pub user: fn() -> io::Result<String>,
}

impl Default for Place {
    /// The user this program runs as.
    fn default() -> Self {
        Self {
            as_user: |f| f(),
            home: || std::env::home_dir().ok_or_else(|| io::Error::other("no home folder")),
            #[cfg(windows)]
            user: winfsp::myself,
            #[cfg(not(windows))]
            user: || Ok(String::new()),
        }
    }
}

/// Runs `f` as the user of the place.
fn there<T>(place: Place, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let (mut f, mut r) = (Some(f), None);
    (place.as_user)(&mut || r = f.take().map(|f| f()));
    r.unwrap_or_else(|| Err(io::Error::other("nobody is signed in")))
}

/// Opens a folder to share, as a person writes its path.
async fn open(path: String, read_only: bool, place: Place) -> io::Result<Folder> {
    let open = move || {
        let path = serve::expand(&path, place.home)?;
        there(place, || Folder::new(&path, read_only))
    };
    tokio::task::spawn_blocking(open).await?
}

/// A name for the mount: the other side chose it.
fn tidy(name: &str) -> String {
    let ok = |c: &char| !c.is_control() && !r#"/\<>:"|?*"#.contains(*c);
    let name: String = name.chars().filter(ok).take(64).collect();
    match name.trim_matches(['.', ' ']) {
        "" => "folder".into(),
        n => n.into(),
    }
}

/// A folder of the other side, mounted here until dropped.
struct Using {
    // In this order: once nobody waits for the other side, it can be unmounted.
    pump: Option<Pump>,
    #[cfg(target_os = "linux")]
    mounted: fuse::Mounted,
    #[cfg(windows)]
    mounted: winfsp::Mounted,
    _away: crate::away::Guard,
}

#[cfg(any(target_os = "linux", windows))]
impl Using {
    async fn mount(w: Welcome, place: Place) -> io::Result<Self> {
        let mount = move || {
            let (remote, pump) = Remote::new();
            let name = tidy(&w.name);
            #[cfg(target_os = "linux")]
            let mounted = fuse::mount(&remote, &(place.home)()?.join("glidedesk"), &name, w.read_only)?;
            #[cfg(windows)]
            let mounted = winfsp::mount(&remote, &name, &w, &(place.user)()?)?;
            info!(name, at = %mounted.at.display(), "Folder mounted");
            Ok(Self {
                pump: Some(pump),
                mounted,
                _away: crate::away::Guard::new(),
            })
        };
        tokio::task::spawn_blocking(mount).await?
    }

    fn at(&self) -> String {
        self.mounted.at.display().to_string()
    }

    async fn run(mut self, mut stream: Stream) -> io::Result<()> {
        let hello = Hello {
            follow: cfg!(windows),
        };
        stream.write_all(&wire::message(0, &hello, &[])).await?;
        stream.flush().await?;
        self.pump.take().expect("runs once").run(stream).await
    }
}

/// For a server: mounts a folder of the client for as long as the stream lasts.
pub async fn take(name: String, read_only: bool, case_sensitive: bool, inc: Incoming, place: Place) {
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (name, read_only, case_sensitive, place);
        inc.refuse("folders cannot be mounted on this system");
    }
    #[cfg(any(target_os = "linux", windows))]
    {
        let w = Welcome {
            name,
            read_only,
            case_sensitive,
        };
        let using = match Using::mount(w, place).await {
            Ok(u) => u,
            Err(e) => {
                warn!(%e, "Folder of the client not mounted");
                return inc.refuse(&e.to_string());
            }
        };
        let Ok(mut stream) = inc.accept().await else {
            return;
        };
        let at = using.at();
        let r = match wire::first::<Welcome, _>(&mut stream).await {
            Ok(_) => using.run(stream).await,
            Err(e) => Err(e),
        };
        match r {
            Ok(()) => info!(at, "Folder of the client unmounted"),
            Err(e) => warn!(at, %e, "Folder of the client cut off"),
        }
    }
}

/// For a server: gives the client one of its folders for as long as the stream lasts.
pub async fn give(path: String, read_only: bool, inc: Incoming, place: Place) {
    match open(path, read_only, place).await {
        Err(e) => inc.refuse(&e.to_string()),
        Ok(folder) => {
            let name = folder.name.clone();
            let Ok(stream) = inc.accept().await else {
                return;
            };
            info!(name, read_only, "Sharing a folder with the client");
            if let Err(e) = serve::serve(folder, stream, place.as_user).await {
                warn!(name, %e, "Folder shared with the client cut off");
            }
        }
    }
}

/// Which folder, and which way.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Spec {
    /// A folder of the server mounted here, and not one of here in the server.
    pub from_server: bool,
    pub read_only: bool,
    pub path: String,
}

impl Spec {
    /// `here:PATH` or only `PATH`, `here-ro:PATH`, `server:PATH` or `server-ro:PATH`.
    pub fn parse(s: &str) -> Result<Self, String> {
        let ((from_server, read_only), path) = match s.split_once(':') {
            Some(("here", p)) => ((false, false), p),
            Some(("here-ro", p)) => ((false, true), p),
            Some(("server", p)) => ((true, false), p),
            Some(("server-ro", p)) => ((true, true), p),
            // `C:\x` has a colon too.
            _ => ((false, false), s),
        };
        let path = path.trim().to_owned();
        if path.is_empty() || path.contains('\0') {
            return Err("which folder?".into());
        }
        Ok(Self {
            from_server,
            read_only,
            path,
        })
    }
}

impl std::fmt::Display for Spec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let way = if self.from_server { "server" } else { "here" };
        let ro = if self.read_only { "-ro" } else { "" };
        write!(f, "{way}{ro}:{}", self.path)
    }
}

/// A folder that is to be shared.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Share {
    pub spec: Spec,
    /// Where it is mounted here.
    pub at: Option<String>,
    pub state: State,
}

struct Item {
    share: Share,
    task: Option<tokio::task::AbortHandle>,
}

#[derive(Default)]
struct Items {
    list: Vec<Item>,
    /// While the session is on.
    up: Option<(Mux, tokio::runtime::Handle)>,
    added: Arc<Notify>,
}

/// The folders of a client's session, which can change at any time.
#[derive(Clone, Default)]
pub struct Folders(Arc<Mutex<Items>>);

impl Folders {
    pub fn of(specs: impl IntoIterator<Item = Spec>) -> Self {
        let this = Self::default();
        specs.into_iter().for_each(|s| this.add(s));
        this
    }

    pub fn list(&self) -> Vec<Share> {
        self.0.lock().unwrap().list.iter().map(|i| i.share.clone()).collect()
    }

    pub fn add(&self, spec: Spec) {
        let mut items = self.0.lock().unwrap();
        if items.list.iter().any(|i| i.share.spec == spec) {
            return;
        }
        let task = items.up.as_ref().map(|up| self.start(up, &spec));
        let share = Share {
            spec,
            at: None,
            state: State::Waiting,
        };
        items.list.push(Item { share, task });
        items.added.notify_one();
    }

    pub fn remove(&self, spec: &Spec) {
        self.0.lock().unwrap().list.retain(|i| {
            let keep = i.share.spec != *spec;
            if !keep && let Some(t) = &i.task {
                t.abort();
            }
            keep
        });
    }

    /// Returns when there is a folder that waits for a connection.
    pub async fn wanted(&self) {
        loop {
            let added = {
                let items = self.0.lock().unwrap();
                if items.list.iter().any(|i| i.share.state == State::Waiting) {
                    return;
                }
                Arc::clone(&items.added)
            };
            added.notified().await;
        }
    }

    /// Shares them over the session's connection, for as long as the result is awaited.
    pub async fn run(&self, mux: Mux) {
        struct Down<'a>(&'a Folders);
        impl Drop for Down<'_> {
            fn drop(&mut self) {
                let mut items = self.0.0.lock().unwrap();
                items.up = None;
                for i in &mut items.list {
                    if let Some(t) = i.task.take() {
                        t.abort();
                    }
                    (i.share.state, i.share.at) = (State::Waiting, None);
                }
            }
        }
        let _down = Down(self);
        {
            let mut items = self.0.lock().unwrap();
            let up = (mux, tokio::runtime::Handle::current());
            for i in &mut items.list {
                i.task = Some(self.start(&up, &i.share.spec));
            }
            items.up = Some(up);
        }
        std::future::pending().await
    }

    /// Every folder shows this instead of being shared (the server cannot do it).
    pub fn fail_all(&self, reason: &str) {
        for i in &mut self.0.lock().unwrap().list {
            i.share.state = State::Failed(reason.to_owned());
        }
    }

    fn set(&self, spec: &Spec, state: State, at: Option<String>) {
        let mut items = self.0.lock().unwrap();
        if let Some(i) = items.list.iter_mut().find(|i| i.share.spec == *spec) {
            (i.share.state, i.share.at) = (state, at);
        }
    }

    fn start(&self, (mux, rt): &(Mux, tokio::runtime::Handle), spec: &Spec) -> tokio::task::AbortHandle {
        /// A folder that could not be shared is tried again, less and less often.
        const AGAIN: Duration = Duration::from_secs(4);
        let (this, mux, spec) = (self.clone(), mux.clone(), spec.clone());
        rt.spawn(async move {
            let mut failures = 0u32;
            loop {
                let up = std::time::Instant::now();
                let why = match this.share(&mux, &spec).await {
                    Ok(()) => "the server let it go".to_owned(),
                    Err(e) => e.to_string(),
                };
                warn!(folder = %spec, why, "Folder not shared");
                this.set(&spec, State::Failed(why), None);
                failures = if up.elapsed() > AGAIN * 8 { 0 } else { failures + 1 };
                tokio::time::sleep(AGAIN * (1 << failures.min(4))).await;
            }
        })
        .abort_handle()
    }

    async fn share(&self, mux: &Mux, spec: &Spec) -> io::Result<()> {
        let place = Place::default();
        if !spec.from_server {
            let folder = open(spec.path.clone(), spec.read_only, place).await?;
            let target = Target::Folder {
                name: folder.name.clone(),
                read_only: spec.read_only,
                case_sensitive: serve::CASE_SENSITIVE,
            };
            let stream = mux.open(&target).await?;
            info!(folder = %spec, "Sharing a folder with the server");
            self.set(spec, State::Active, None);
            return serve::serve(folder, stream, place.as_user).await;
        }
        #[cfg(any(target_os = "linux", windows))]
        {
            let target = Target::OpenFolder {
                path: spec.path.clone(),
                read_only: spec.read_only,
            };
            let mut stream = mux.open(&target).await?;
            let w: Welcome = wire::first(&mut stream).await?;
            let using = Using::mount(w, place).await?;
            self.set(spec, State::Active, Some(using.at()));
            using.run(stream).await
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        Err(io::Error::other("folders cannot be mounted on this system"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs() {
        for s in ["here:/home/u/My docs", "here-ro:C:\\x", "server:~", "server-ro:/"] {
            assert_eq!(Spec::parse(s).unwrap().to_string(), s);
        }
        assert_eq!(Spec::parse("C:\\x").unwrap().to_string(), "here:C:\\x");
        for s in ["", "here:", "server: "] {
            assert!(Spec::parse(s).is_err(), "{s}");
        }
    }

    #[test]
    fn names_of_mounts() {
        assert_eq!(tidy("docs"), "docs");
        assert_eq!(tidy("../../etc"), "etc");
        assert_eq!(tidy(".."), "folder");
        assert_eq!(tidy("a\nb\0:"), "ab");
    }
}
