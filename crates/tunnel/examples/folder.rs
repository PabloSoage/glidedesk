//! Shares a folder of this computer with itself, to try it without a session: both sides of
//! the tunnel, connected to each other.
//!
//! `folder SPEC...`, each as in a profile (`here:PATH`, `here-ro:PATH`, `server:PATH`,
//! `server-ro:PATH`), until Enter or the end of its input. Mounted under the home folder on
//! Linux, on a drive letter on Windows.

use std::io;
use std::time::Duration;

use glidedesk_tunnel::folder::{Folders, Spec};
use glidedesk_tunnel::forward::{self, State};
use glidedesk_tunnel::mux::{Incoming, Mux, Side};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

type End = (Mux, mpsc::Receiver<Incoming>);

/// The server's side and the client's. With `FOLDER_TCP` set, over the loopback, where a slow
/// network can be simulated.
async fn connect() -> io::Result<(End, End)> {
    #[cfg(unix)]
    if std::env::var_os("FOLDER_TCP").is_none() {
        let (server, client) = tokio::net::UnixStream::pair()?;
        return Ok((Mux::start(server, Side::Server), Mux::start(client, Side::Client)));
    }
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let client = TcpStream::connect(listener.local_addr()?).await?;
    let (server, _) = listener.accept().await?;
    client.set_nodelay(true)?;
    server.set_nodelay(true)?;
    Ok((Mux::start(server, Side::Server), Mux::start(client, Side::Client)))
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let specs = std::env::args().skip(1).map(|s| Spec::parse(&s));
    let specs: Vec<Spec> = specs.collect::<Result<_, _>>().map_err(io::Error::other)?;
    let ((mux, incoming), (client, _incoming)) = connect().await?;
    let server = tokio::spawn(forward::serve(mux, incoming, forward::Policy::default()));
    let folders = Folders::of(specs);
    let run = tokio::spawn({
        let folders = folders.clone();
        async move { folders.run(client).await }
    });
    while folders.list().iter().any(|f| f.state == State::Waiting) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for f in folders.list() {
        println!("{}: {:?} {}", f.spec, f.state, f.at.unwrap_or_default());
    }
    let _ = tokio::io::stdin().read_u8().await;
    run.abort();
    server.abort();
    let _ = tokio::join!(run, server);
    tokio::task::spawn_blocking(glidedesk_tunnel::away::wait_until_back).await?;
    Ok(())
}
