//! Settings of the rendering side, and where they are: `%LOCALAPPDATA%\glidedesk`.

use std::num::NonZeroU32;
use std::path::PathBuf;

use anyhow::{Context, Result};
use glidedesk_proto::vr::Headset;
use ring::pbkdf2;
use serde::{Deserialize, Serialize};

const ROUNDS: NonZeroU32 = NonZeroU32::new(200_000).unwrap();

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub port: Option<u16>,
    /// Part of the name of the GPU to use (the largest NVIDIA one otherwise).
    pub gpu: String,
    /// Hex: PBKDF2-HMAC-SHA256 of the password, and its salt.
    pub password: String,
    pub salt: String,
    /// Fastest the packets of a frame leave, in Mbit/s (just under the slowest cable on the
    /// way, usually the 1 Gbit/s of a switch).
    pub send_mbps: Option<u32>,
}

pub fn dir() -> PathBuf {
    std::env::var_os("GLIDEDESK_VR_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("glidedesk")))
        .unwrap_or_else(|| std::env::temp_dir().join("glidedesk"))
}

impl Config {
    fn path() -> PathBuf {
        dir().join("vr-host.toml")
    }

    pub fn load() -> Result<Self> {
        let path = Self::path();
        let text = std::fs::read_to_string(&path).with_context(|| {
            format!(
                "reading {} (run: glidedesk-vr host install)",
                path.display()
            )
        })?;
        toml::from_str(&text).with_context(|| format!("in {}", path.display()))
    }

    pub fn save(&self) -> Result<()> {
        std::fs::create_dir_all(dir())?;
        std::fs::write(Self::path(), toml::to_string_pretty(self)?).context("saving the settings")
    }

    pub fn port(&self) -> u16 {
        self.port.unwrap_or(glidedesk_proto::vr::DEFAULT_PORT)
    }

    pub fn set_password(&mut self, password: &str) {
        let salt: [u8; 16] = glidedesk_proto::random();
        let mut out = [0u8; 32];
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            ROUNDS,
            &salt,
            password.as_bytes(),
            &mut out,
        );
        self.salt = hex::encode(salt);
        self.password = hex::encode(out);
    }

    pub fn check_password(&self, password: &str) -> bool {
        let (Ok(salt), Ok(hash)) = (hex::decode(&self.salt), hex::decode(&self.password)) else {
            return false;
        };
        !hash.is_empty()
            && pbkdf2::verify(
                pbkdf2::PBKDF2_HMAC_SHA256,
                ROUNDS,
                &salt,
                password.as_bytes(),
                &hash,
            )
            .is_ok()
    }
}

/// The last headset that connected: SteamVR starts with it, before the client comes back.
pub fn load_headset() -> Headset {
    std::fs::read_to_string(dir().join("vr-headset.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub fn save_headset(h: &Headset) -> Result<()> {
    std::fs::create_dir_all(dir())?;
    std::fs::write(dir().join("vr-headset.json"), serde_json::to_string(h)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords() {
        let mut c = Config::default();
        assert!(!c.check_password(""));
        c.set_password("correct horse");
        assert!(c.check_password("correct horse"));
        assert!(!c.check_password("correct hors"));
        assert!(!c.check_password(""));
        assert!(!toml::to_string(&c).unwrap().contains("horse"));
    }
}
