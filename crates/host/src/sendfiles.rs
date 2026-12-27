//! `glidedesk-host send FILE…`: from inside the session, files to the client that is
//! connected; they end up in its downloads folder.
//!
//! The command asks the host of the session over a socket in the user's runtime folder (a
//! named pipe on Windows) that only that user can open. The host reads the files as the user
//! ([`crate::userfiles`]) and the client fetches them over the session's encrypted
//! connection, as with copied files.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, warn};

/// Files to send; the client's connection says how it went.
pub struct Job {
    pub paths: Vec<PathBuf>,
    pub done: mpsc::UnboundedSender<Result<(), String>>,
}

/// Where the clients' connections take the jobs from.
pub type Jobs = broadcast::Sender<Arc<Job>>;

/// Time to say what to send: it is one short message.
const ASK_TIME: Duration = Duration::from_secs(5);

/// Takes the requests of `send` for as long as the host runs.
pub fn listen() -> Jobs {
    let (jobs, _) = broadcast::channel(16);
    let tx = jobs.clone();
    tokio::spawn(async move {
        if let Err(e) = platform::serve(tx).await {
            warn!(error = format!("{e:#}"), "No `send` from the session");
        }
    });
    jobs
}

async fn answer<S: AsyncRead + AsyncWrite + Unpin>(mut s: S, jobs: Jobs) {
    let ask = tokio::time::timeout(ASK_TIME, glidedesk_proto::read_msg(&mut s)).await;
    let Ok(Ok(paths)) = ask else { return };
    let paths: Vec<PathBuf> = paths;
    debug!(items = paths.len(), "The session sends files");
    let (done, mut result) = mpsc::unbounded_channel();
    let sent = jobs.send(Arc::new(Job { paths, done })).is_ok();
    let r = match result.recv().await {
        Some(r) => r,
        None if sent => Err("the client left before it had them".to_owned()),
        None => Err("no client is connected".to_owned()),
    };
    let _ = glidedesk_proto::write_msg(&mut s, &r).await;
}

/// The command: asks the host, and waits until the client has the files.
pub async fn send(files: Vec<PathBuf>) -> Result<()> {
    let mut paths = Vec::new();
    for f in &files {
        let p = std::path::absolute(f)?;
        if !p.exists() {
            bail!("{} does not exist", f.display());
        }
        paths.push(p);
    }
    let mut s = platform::connect().await.context(
        "no glidedesk host is running in this session (a host before 0.7 does not take files)",
    )?;
    glidedesk_proto::write_msg(&mut s, &paths).await?;
    let r: Result<(), String> = glidedesk_proto::read_msg(&mut s).await?;
    r.map_err(|e| anyhow::anyhow!(e))
}

/// Tells the session's user that files have arrived.
pub fn tell(paths: &[PathBuf]) {
    let names: Vec<_> = paths
        .iter()
        .filter_map(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .collect();
    tracing::info!(files = names.join(", "), "Received from the client");
    // The body takes markup.
    #[cfg(unix)]
    let _ = std::process::Command::new("notify-send")
        .args(["--app-name=glidedesk", "--", "Received from the client"])
        .arg(names.join("\n").replace('&', "&amp;").replace('<', "&lt;"))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|mut c| std::thread::spawn(move || c.wait()));
}

#[cfg(unix)]
mod platform {
    use super::*;
    use tokio::net::UnixStream;

    fn path() -> Result<PathBuf> {
        let dir = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
        Ok(PathBuf::from(dir).join("glidedesk").join("send.sock"))
    }

    pub async fn serve(jobs: Jobs) -> Result<()> {
        let listener = crate::handover::listen(&path()?)?;
        // SAFETY: getuid cannot fail.
        let own = unsafe { libc::getuid() };
        loop {
            let (s, _) = listener.accept().await?;
            if s.peer_cred().is_ok_and(|c| c.uid() == own) {
                tokio::spawn(answer(s, jobs.clone()));
            }
        }
    }

    pub async fn connect() -> Result<UnixStream> {
        Ok(UnixStream::connect(path()?).await?)
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use tokio::net::windows::named_pipe::{
        ClientOptions, NamedPipeClient, NamedPipeServer, PipeMode, ServerOptions,
    };
    use windows::Win32::Security::SECURITY_ATTRIBUTES;

    fn name() -> Result<String> {
        Ok(format!(
            r"\\.\pipe\glidedesk-send-{}",
            crate::userfiles::session()?
        ))
    }

    /// A pipe for SYSTEM and this user, and nobody from the network.
    fn open(name: &str, sid: &str, first: bool) -> Result<NamedPipeServer> {
        let sd = crate::winservice::Descriptor::from_text(&format!(
            "D:P(D;;GA;;;NU)(A;;GA;;;SY)(A;;GA;;;{sid})"
        ))?;
        let mut attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0.0,
            bInheritHandle: false.into(),
        };
        // SAFETY: valid attributes that outlive the call.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .pipe_mode(PipeMode::Byte)
                .create_with_security_attributes_raw(name, (&raw mut attrs).cast())
        }
        .with_context(|| format!("opening {name}"))
    }

    pub async fn serve(jobs: Jobs) -> Result<()> {
        let name = name()?;
        let mut first = true;
        loop {
            // Nobody may be signed in yet, and the user may change: looked up each time.
            let sid = match crate::userfiles::sid() {
                Ok(s) => s,
                Err(_) => {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            };
            // The one before takes a moment to go, and until then there is no other first one.
            let pipe = match open(&name, &sid, first) {
                Ok(p) => p,
                Err(e) => {
                    tracing::debug!(error = format!("{e:#}"), "No pipe for `send` yet");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            first = false;
            // Now and then a new one, for a user that signed in since.
            let wait = tokio::time::timeout(Duration::from_secs(60), pipe.connect()).await;
            if let Ok(r) = wait {
                r?;
                tokio::spawn(answer(pipe, jobs.clone()));
            } else {
                first = true;
            }
        }
    }

    pub async fn connect() -> Result<NamedPipeClient> {
        Ok(ClientOptions::new().open(name()?)?)
    }
}
