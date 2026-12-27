//! A folder of the other side, mounted in this system.

use std::io;

use tokio::io::AsyncWriteExt;
use tracing::info;

use super::Place;
use super::remote::{Pump, Remote};
use super::wire::{self, Hello, Welcome};
use crate::mux::Stream;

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
pub struct Using {
    // In this order: once nobody waits for the other side, it can be unmounted.
    pump: Option<Pump>,
    #[cfg(target_os = "linux")]
    mounted: super::fuse::Mounted,
    #[cfg(windows)]
    mounted: super::winfsp::Mounted,
    _away: crate::away::Guard,
}

impl Using {
    pub async fn mount(w: Welcome, place: Place) -> io::Result<Self> {
        let mount = move || {
            let (remote, pump) = Remote::new();
            let name = tidy(&w.name);
            #[cfg(target_os = "linux")]
            let mounted = super::fuse::mount(&remote, &(place.home)()?.join("glidedesk"), &name, w.read_only)?;
            #[cfg(windows)]
            let mounted = super::winfsp::mount(&remote, &name, &w, &(place.user)()?)?;
            info!(name, at = %mounted.at.display(), "Folder mounted");
            Ok(Self {
                pump: Some(pump),
                mounted,
                _away: crate::away::Guard::new(),
            })
        };
        tokio::task::spawn_blocking(mount).await?
    }

    pub fn at(&self) -> String {
        self.mounted.at.display().to_string()
    }

    pub async fn run(mut self, mut stream: Stream) -> io::Result<()> {
        let hello = Hello {
            follow: cfg!(windows),
        };
        stream.write_all(&wire::message(0, &hello, &[])).await?;
        stream.flush().await?;
        self.pump.take().expect("runs once").run(stream).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_mounts() {
        assert_eq!(tidy("docs"), "docs");
        assert_eq!(tidy("../../etc"), "etc");
        assert_eq!(tidy(".."), "folder");
        assert_eq!(tidy("a\nb\0:"), "ab");
    }
}
