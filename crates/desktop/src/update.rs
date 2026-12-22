//! Is there a newer release on GitHub? Asked by the connection window, which then links to its
//! page: nothing is downloaded or replaced from here. The Android app has the same check
//! (`update/Releases.kt`), and installs.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;

const API: &str = "https://api.github.com/repos/PabloSoage/glidedesk/releases";
/// Pages opened in the browser start with this, whatever the answer says.
const PAGES: &str = "https://github.com/PabloSoage/glidedesk/releases/";
/// This client's file in a release: one without it (only the Android app, say) is not offered.
const ASSET: &str = if cfg!(windows) {
    "glidedesk-windows-"
} else {
    "glidedesk-linux-"
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Newer {
    pub version: String,
    pub page: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Idle,
    Checking,
    UpToDate,
    Failed,
    Available(Newer),
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
}

/// Checks on a thread of its own; `wake` is called when there is an answer to show.
pub struct Checker {
    status: Arc<Mutex<Status>>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Checker {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            status: Arc::new(Mutex::new(Status::Idle)),
            wake: Arc::new(wake),
        }
    }

    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    /// Only a check the user asked for says that it failed: a computer without Internet, next
    /// to its server, is nothing to complain about.
    pub fn check(&self, asked: bool) {
        {
            let mut status = self.status.lock().unwrap();
            if *status == Status::Checking {
                return;
            }
            *status = Status::Checking;
        }
        let (status, wake) = (Arc::clone(&self.status), Arc::clone(&self.wake));
        std::thread::spawn(move || {
            let answer = match releases() {
                Ok(all) => match pick(&all, env!("CARGO_PKG_VERSION"), ASSET) {
                    Some(newer) => Status::Available(newer),
                    None => Status::UpToDate,
                },
                Err(e) => {
                    tracing::info!(error = %e, "No answer about updates");
                    if asked { Status::Failed } else { Status::Idle }
                }
            };
            *status.lock().unwrap() = answer;
            wake();
        });
    }
}

/// The list and the latest one: GitHub has served the list a day old, and the latest hides
/// pre-releases. Only failing to get both is an error.
fn releases() -> Result<Vec<Release>, ureq::Error> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(20)))
        .user_agent("glidedesk-updater")
        .build()
        .into();
    let list = agent
        .get(format!("{API}?per_page=30"))
        .call()
        .and_then(|mut r| r.body_mut().read_json::<Vec<Release>>());
    let latest = agent
        .get(format!("{API}/latest"))
        .call()
        .and_then(|mut r| r.body_mut().read_json::<Release>());
    match (list, latest) {
        (Ok(mut all), Ok(one)) => {
            all.push(one);
            Ok(all)
        }
        (Ok(all), Err(_)) => Ok(all),
        (Err(_), Ok(one)) => Ok(vec![one]),
        (Err(e), Err(_)) => Err(e),
    }
}

/// `[major, minor, patch]` of "v0.6.1" or "0.6.1-beta".
fn version(s: &str) -> Option<[u32; 3]> {
    let s = s.strip_prefix('v').unwrap_or(s);
    let core = s.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse().ok());
    let v = [
        parts.next()??,
        parts.next()??,
        parts.next().unwrap_or(Some(0))?,
    ];
    parts.next().is_none().then_some(v)
}

/// The newest release above `installed` with a file for this system, compared by number.
fn pick(all: &[Release], installed: &str, asset: &str) -> Option<Newer> {
    let installed = version(installed)?;
    all.iter()
        .filter(|r| !r.draft && r.html_url.starts_with(PAGES))
        .filter(|r| r.assets.iter().any(|a| a.name.starts_with(asset)))
        .filter_map(|r| Some((version(&r.tag_name)?, r)))
        .filter(|(v, _)| *v > installed)
        .max_by_key(|(v, _)| *v)
        .map(|([a, b, c], r)| Newer {
            version: format!("{a}.{b}.{c}"),
            page: r.html_url.clone(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, file: &str) -> Release {
        Release {
            tag_name: tag.into(),
            html_url: format!("{PAGES}tag/{tag}"),
            draft: false,
            assets: vec![Asset { name: file.into() }],
        }
    }

    #[test]
    fn the_newest_by_number_with_a_file_for_this_system() {
        let win = "glidedesk-windows-x86_64.exe";
        let all = [
            release("v0.9.0", win),
            release("v0.10.0", win),
            release("v0.11.0", "glidedesk-android.apk"),
            release("nightly", win),
        ];
        let new = pick(&all, "0.6.1", "glidedesk-windows-").unwrap();
        assert_eq!(new.version, "0.10.0");
        assert!(new.page.ends_with("/v0.10.0"));
        assert_eq!(pick(&all, "0.10.0", "glidedesk-windows-"), None);
    }

    #[test]
    fn drafts_and_foreign_pages_are_not_offered() {
        let mut draft = release("v9.0.0", "glidedesk-linux-x86_64");
        draft.draft = true;
        let mut foreign = release("v9.0.0", "glidedesk-linux-x86_64");
        foreign.html_url = "https://example.invalid/x".into();
        assert_eq!(pick(&[draft, foreign], "0.6.1", "glidedesk-linux-"), None);
    }

    /// Needs the network: `cargo test -p glidedesk-desktop -- --ignored github`.
    #[test]
    #[ignore = "asks GitHub"]
    fn github_answers() {
        let all = releases().unwrap();
        assert!(pick(&all, "0.5.0", ASSET).is_some());
    }
}
