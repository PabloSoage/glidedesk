//! The servers trusted before (their certificates' fingerprints), as SSH's `known_hosts`, and
//! the folder of the user's glidedesk settings.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::trust::Trust;

pub fn config_dir() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| ".".into())
            .join("glidedesk")
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|| ".".into())
            .join("glidedesk")
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct KnownHosts {
    #[serde(default)]
    pub hosts: std::collections::HashMap<String, String>,
}

impl KnownHosts {
    pub fn load() -> Self {
        let file = config_dir().join("known_hosts.toml");
        fs::read_to_string(file)
            .ok()
            .and_then(|t| toml::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn get(&self, host: &str, port: u16) -> Option<[u8; 32]> {
        let key = format!("{host}:{port}");
        crate::trust::parse_fingerprint(self.hosts.get(&key)?).ok()
    }

    pub fn set(&mut self, host: &str, port: u16, fp: &[u8; 32]) {
        let key = format!("{host}:{port}");
        self.hosts.insert(key, crate::trust::hex(fp));
    }

    pub fn forget(&mut self, host: &str, port: u16) {
        let key = format!("{host}:{port}");
        self.hosts.remove(&key);
    }

    pub fn save(&self) -> Result<()> {
        let dir = config_dir();
        fs::create_dir_all(&dir)?;
        let text = toml::to_string_pretty(self)?;
        fs::write(dir.join("known_hosts.toml"), text)?;
        Ok(())
    }
}

/// Trusts `host` with the fingerprint saved for it; without one, `ask` decides (whether to
/// trust this fingerprint) and a yes is saved.
pub fn trust(
    host: &str,
    port: u16,
    ask: impl Fn(&[u8; 32]) -> bool + Send + Sync + 'static,
) -> Trust {
    let host = host.to_owned();
    Trust {
        pinned: KnownHosts::load().get(&host, port),
        confirm: Some(Arc::new(move |fp| {
            let ok = ask(fp);
            if ok {
                let mut known = KnownHosts::load();
                known.set(&host, port, fp);
                if let Err(e) = known.save() {
                    warn!(
                        error = format!("{e:#}"),
                        "Could not save the server fingerprint"
                    );
                }
            }
            ok
        })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_by_host() {
        let mut kh = KnownHosts::default();
        let fp: [u8; 32] = [42u8; 32];
        let key = "192.168.1.136:3391";
        kh.hosts.insert(key.into(), crate::trust::hex(&fp));

        let retrieved = kh.get("192.168.1.136", 3391);
        assert_eq!(retrieved, Some(fp));

        kh.forget("192.168.1.136", 3391);
        assert!(kh.get("192.168.1.136", 3391).is_none());
    }
}
