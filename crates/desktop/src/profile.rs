//! Profiles (.glidedesk), connection history, and known host fingerprints. The history and
//! the fingerprints change in memory; `save` writes them.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;

pub use glidedesk_client::known::{KnownHosts, config_dir};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Profile {
    pub host: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub rdp: Option<bool>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fullscreen: Option<bool>,
    pub mute: Option<bool>,
    pub software_decode: Option<bool>,
    pub gpu: Option<String>,
    pub fingerprint: Option<String>,
    pub codec: Option<crate::CodecChoice>,
    pub clipboard: Option<bool>,
    /// Start with the microphone on.
    pub microphone: Option<bool>,
    /// An app of the server to open instead of the desktop.
    pub app: Option<String>,
    /// Monitors of this computer to show the desktop on: `all`, or numbers such as `1,2`
    /// (see `--monitors`).
    pub monitors: Option<String>,
    /// Ask for HEVC 4:4:4.
    pub yuv444: Option<bool>,
    /// Ports to forward: `local:8080:localhost:80` brings the server's port 80 here as 8080
    /// (`-L`), `remote:…` takes one of this side there (`-R`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forwards: Vec<String>,
    /// USB devices to plug into the server: `046d:c52b`, or where it is plugged in (`1-4`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usb: Vec<String>,
    /// Folders to share: `here:/home/ana/docs` is mounted in the server, `server:/data` here;
    /// with `here-ro:` and `server-ro:` nobody can write (`--folder`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<String>,
}

impl Profile {
    pub fn load_file(path: &std::path::Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .with_context(|| format!("reading profile {}", path.display()))?;
        let p: Profile =
            toml::from_str(&text).with_context(|| format!("parsing profile {}", path.display()))?;
        Ok(p)
    }

    pub fn save_file(&self, path: &std::path::Path) -> Result<()> {
        let text = toml::to_string_pretty(self).context("serializing profile")?;
        fs::write(path, text).with_context(|| format!("writing profile {}", path.display()))?;
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct History {
    pub hosts: Vec<String>,
    pub last_user: Option<String>,
    /// Do not ask GitHub for a newer version when the connection window opens.
    #[serde(default)]
    pub no_update_check: bool,
}

impl History {
    pub fn load() -> Self {
        let file = config_dir().join("history.toml");
        fs::read_to_string(file)
            .ok()
            .and_then(|t| toml::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn add(&mut self, host: &str, user: Option<&str>) {
        if host.is_empty() {
            return;
        }
        self.hosts.retain(|h| h != host);
        self.hosts.insert(0, host.to_owned());
        if self.hosts.len() > 10 {
            self.hosts.truncate(10);
        }
        if let Some(u) = user {
            self.last_user = Some(u.to_owned());
        }
    }

    pub fn save(&self) -> Result<()> {
        let dir = config_dir();
        fs::create_dir_all(&dir)?;
        let text = toml::to_string_pretty(self)?;
        fs::write(dir.join("history.toml"), text)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_profile_roundtrip() {
        let p = Profile {
            host: "test.local".into(),
            user: Some("pablo".into()),
            port: Some(3391),
            rdp: Some(false),
            width: Some(1920),
            height: Some(1080),
            fullscreen: Some(true),
            mute: Some(false),
            software_decode: Some(false),
            gpu: Some("nvidia".into()),
            codec: Some(crate::CodecChoice::Hevc),
            clipboard: Some(false),
            microphone: Some(true),
            app: Some("Firefox".into()),
            fingerprint: Some(
                "eeeecd4bc30d461bd13e236cb674a734b3f2198ccf60ccfac11fe740c4ee9573".into(),
            ),
            monitors: Some("1,2".into()),
            yuv444: Some(true),
            forwards: vec!["local:8080:localhost:80".into()],
            usb: vec!["046d:c52b".into()],
            folders: vec!["here:C:\\docs".into()],
        };

        let temp_dir = std::env::temp_dir().join(format!("glidedesk-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&temp_dir);
        let file = temp_dir.join("test.glidedesk");

        p.save_file(&file).expect("save profile");
        let loaded = Profile::load_file(&file).expect("load profile");

        assert_eq!(loaded.host, "test.local");
        assert_eq!(loaded.user.as_deref(), Some("pablo"));
        assert_eq!(loaded.port, Some(3391));
        assert_eq!(loaded.width, Some(1920));
        assert_eq!(loaded.height, Some(1080));
        assert_eq!(loaded.gpu.as_deref(), Some("nvidia"));
        assert_eq!(loaded.codec, Some(crate::CodecChoice::Hevc));
        assert_eq!(loaded.clipboard, Some(false));
        assert_eq!(loaded.monitors.as_deref(), Some("1,2"));
        assert_eq!(loaded.forwards, ["local:8080:localhost:80"]);
        assert_eq!(loaded.usb, ["046d:c52b"]);
        assert_eq!(loaded.folders, ["here:C:\\docs"]);
        assert_eq!(
            loaded.fingerprint.as_deref(),
            Some("eeeecd4bc30d461bd13e236cb674a734b3f2198ccf60ccfac11fe740c4ee9573")
        );

        let _ = fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn test_history_truncate() {
        let mut h = History::default();
        for i in 1..=15 {
            h.add(&format!("host{}", i), Some("user"));
        }
        assert_eq!(h.hosts.len(), 10);
        assert_eq!(h.hosts[0], "host15");
    }
}
