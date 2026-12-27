//! Many streams over one connection, each with its own flow control: a stream nobody reads
//! holds up neither the others nor more than [`WINDOW`] bytes of memory.
//!
//! A frame is `kind u8 | stream u32 LE | length u32 LE | payload`:
//!
//! ```text
//! OPEN    postcard Target    a new stream (odd numbers from the client, even from the server)
//! ACCEPT  -                  the answer to OPEN
//! REFUSE  UTF-8 reason       the other answer: the stream is over
//! DATA    bytes              at most as many as the other side gave credit for
//! CREDIT  u32 LE             the reader took this many bytes
//! END     -                  no more DATA from this side (the other may go on)
//! RESET   -                  the stream is over
//! ```
//!
//! A peer that breaks these rules ends the connection.

use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_util::sync::{PollSemaphore, PollSender};

/// Bytes a side may send on a stream before the other has read them.
pub const WINDOW: usize = 1 << 20;
/// The same for folders, which are read and written as fast as the network goes, however far
/// the other side is.
const FOLDER_WINDOW: usize = 8 << 20;
/// Largest DATA payload: small, so that streams take turns.
const CHUNK: usize = 16 << 10;
/// Buffer between a stream and the connection it carries, each way.
const CARRY: usize = 64 << 10;
/// Largest payload of any frame.
const MAX_PAYLOAD: usize = 64 << 10;
/// Streams open at once, both sides' together.
pub const MAX_STREAMS: usize = 512;
/// How long the other side may take to answer an OPEN (it may be connecting somewhere).
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);

const OPEN: u8 = 1;
const ACCEPT: u8 = 2;
const REFUSE: u8 = 3;
const DATA: u8 = 4;
const CREDIT: u8 = 5;
const END: u8 = 6;
const RESET: u8 = 7;

/// What a stream is for. New variants go last: the encoding numbers them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Target {
    /// Connect to this address from the server and carry the connection.
    Tcp { host: String, port: u16 },
    /// Listen on this address of the server for as long as the stream is open (port 0: any
    /// free one). The stream itself carries only the port that was bound (u16 LE).
    Listen { host: String, port: u16 },
    /// From the server: somebody connected to the listener of stream `listener`.
    Accepted { listener: u32 },
    /// A USB device of the client, for the server's system: from here on the stream is a
    /// USB/IP connection after its import request.
    Usb(UsbDevice),
    /// (Protocol version 8.) A folder of the client, for the server to mount: the server
    /// asks for what it needs of it ([`crate::folder::wire`]).
    Folder {
        name: String,
        read_only: bool,
        case_sensitive: bool,
    },
    /// (Protocol version 8.) A folder of the server, for the client to mount.
    OpenFolder { path: String, read_only: bool },
}

/// A USB device as USB/IP describes it when it is attached.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsbDevice {
    /// What the user sees: the product name.
    pub name: String,
    pub bus: u32,
    pub address: u32,
    /// USB/IP's `usb_device_speed`: 1 low, 2 full, 3 high, 5 super, 6 super plus.
    pub speed: u32,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub configuration: u8,
    pub configurations: u8,
    /// Class, subclass and protocol of each interface.
    pub interfaces: Vec<(u8, u8, u8)>,
}

impl Target {
    /// Both sides know it from what the stream is for.
    fn window(&self) -> usize {
        match self {
            Self::Folder { .. } | Self::OpenFolder { .. } => FOLDER_WINDOW,
            _ => WINDOW,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Client,
    Server,
}

struct Frame {
    kind: u8,
    stream: u32,
    payload: Vec<u8>,
}

/// What the reader hands to a stream.
enum Piece {
    Data(Vec<u8>),
    End,
}

struct Slot {
    /// Unbounded, but never more than `window` bytes: the credit sees to it.
    pieces: mpsc::UnboundedSender<Piece>,
    /// Bytes the other side may still send.
    allowance: Arc<AtomicU32>,
    /// Bytes this side may still send.
    credit: Arc<Semaphore>,
    window: usize,
    /// Waiting for the answer to our OPEN.
    answer: Option<oneshot::Sender<Result<(), String>>>,
}

struct Inner {
    side: Side,
    frames: mpsc::Sender<Frame>,
    slots: Mutex<Slots>,
    /// Held from numbering a stream to queueing its OPEN: they must go out in order.
    opening: Mutex<()>,
}

struct Slots {
    open: HashMap<u32, Slot>,
    next: u32,
    closed: bool,
}

/// One side of the connection. The connection ends when every handle and stream is gone, or
/// with [`Mux::close`].
#[derive(Clone)]
pub struct Mux {
    inner: Arc<Inner>,
    done: tokio::sync::watch::Receiver<bool>,
    stop: Arc<StopOnDrop>,
}

struct StopOnDrop(Vec<tokio::task::AbortHandle>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        for t in &self.0 {
            t.abort();
        }
    }
}

/// A stream the other side wants to open.
pub struct Incoming {
    pub target: Target,
    id: u32,
    mux: Arc<Inner>,
    pieces: mpsc::UnboundedReceiver<Piece>,
    allowance: Arc<AtomicU32>,
    credit: Arc<Semaphore>,
    answered: bool,
}

impl Mux {
    /// Runs the protocol over `conn`; streams the other side opens come out of the receiver.
    pub fn start<S>(conn: S, side: Side) -> (Self, mpsc::Receiver<Incoming>)
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let (rd, wr) = tokio::io::split(conn);
        let (frames, frames_rx) = mpsc::channel(64);
        // At most MAX_STREAMS unanswered ones, so the reader never waits on it.
        let (incoming, incoming_rx) = mpsc::channel(MAX_STREAMS);
        let (done_tx, done) = tokio::sync::watch::channel(false);
        let inner = Arc::new(Inner {
            side,
            frames,
            slots: Mutex::new(Slots {
                open: HashMap::new(),
                next: if side == Side::Client { 1 } else { 2 },
                closed: false,
            }),
            opening: Mutex::new(()),
        });
        let writer = tokio::spawn(write_frames(wr, frames_rx));
        let writer_abort = writer.abort_handle();
        let reader = {
            let inner = Arc::clone(&inner);
            tokio::spawn(async move {
                let mut writer = writer;
                let r = tokio::select! {
                    r = read_frames(rd, &inner, incoming) => r,
                    _ = &mut writer => Ok(()),
                };
                if let Err(e) = r {
                    tracing::debug!(%e, "Tunnel ended");
                }
                writer.abort();
                inner.close();
                let _ = done_tx.send(true);
            })
        };
        let stop = Arc::new(StopOnDrop(vec![reader.abort_handle(), writer_abort]));
        (Self { inner, done, stop }, incoming_rx)
    }

    /// Opens a stream and waits until the other side takes it.
    pub async fn open(&self, target: &Target) -> io::Result<Stream> {
        let payload = postcard::to_stdvec(target).map_err(io::Error::other)?;
        let (answer, answered) = oneshot::channel();
        let place = self.inner.frames.reserve().await;
        let place = place.map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        let (id, pieces, allowance, credit) = {
            let _in_order = self.inner.opening.lock().unwrap();
            let new = self.inner.register(None, target.window(), Some(answer))?;
            place.send(Frame {
                kind: OPEN,
                stream: new.0,
                payload,
            });
            new
        };
        // Until the stream exists, giving up must free its slot.
        let mut guard = Forget(Some((Arc::clone(&self.inner), id)));
        match tokio::time::timeout(OPEN_TIMEOUT, answered).await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(reason))) => {
                return Err(io::Error::new(io::ErrorKind::ConnectionRefused, reason));
            }
            Ok(Err(_)) => return Err(io::ErrorKind::BrokenPipe.into()),
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "no answer from the other side",
                ));
            }
        }
        guard.0 = None;
        Ok(Stream::new(
            Arc::clone(&self.inner),
            id,
            pieces,
            allowance,
            credit,
        ))
    }

    /// Waits for the connection to end.
    pub async fn closed(&self) {
        let mut done = self.done.clone();
        let _ = done.wait_for(|d| *d).await;
    }

    pub fn is_closed(&self) -> bool {
        *self.done.borrow()
    }

    /// Ends the connection and every stream.
    pub fn close(&self) {
        self.inner.close();
        for t in &self.stop.0 {
            t.abort();
        }
    }
}

/// Frees a stream's slot, telling the other side, unless disarmed.
struct Forget(Option<(Arc<Inner>, u32)>);

impl Drop for Forget {
    fn drop(&mut self) {
        if let Some((inner, id)) = self.0.take() {
            inner.reset(id);
        }
    }
}

type Registered = (
    u32,
    mpsc::UnboundedReceiver<Piece>,
    Arc<AtomicU32>,
    Arc<Semaphore>,
);

impl Inner {
    /// A slot for a new stream: ours (`id` none), or one the other side numbered.
    fn register(
        &self,
        id: Option<u32>,
        window: usize,
        answer: Option<oneshot::Sender<Result<(), String>>>,
    ) -> io::Result<Registered> {
        let mut slots = self.slots.lock().unwrap();
        if slots.closed {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if slots.open.len() >= MAX_STREAMS {
            return Err(io::Error::other("too many streams"));
        }
        let id = match id {
            Some(id) => id,
            None => {
                let id = slots.next;
                slots.next = id
                    .checked_add(2)
                    .ok_or_else(|| io::Error::other("out of stream numbers"))?;
                id
            }
        };
        let (pieces, pieces_rx) = mpsc::unbounded_channel();
        let allowance = Arc::new(AtomicU32::new(window as u32));
        let credit = Arc::new(Semaphore::new(window));
        slots.open.insert(
            id,
            Slot {
                pieces,
                allowance: Arc::clone(&allowance),
                credit: Arc::clone(&credit),
                window,
                answer,
            },
        );
        Ok((id, pieces_rx, allowance, credit))
    }

    async fn send(&self, kind: u8, stream: u32, payload: Vec<u8>) -> io::Result<()> {
        self.frames
            .send(Frame {
                kind,
                stream,
                payload,
            })
            .await
            .map_err(|_| io::ErrorKind::BrokenPipe.into())
    }

    /// Sends from where waiting is not possible.
    fn send_later(&self, kind: u8, stream: u32, payload: Vec<u8>) {
        let frame = Frame {
            kind,
            stream,
            payload,
        };
        if let Err(mpsc::error::TrySendError::Full(frame)) = self.frames.try_send(frame)
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let frames = self.frames.clone();
            rt.spawn(async move {
                let _ = frames.send(frame).await;
            });
        }
    }

    /// Drops the stream; the other side is told if it still had it.
    fn reset(&self, id: u32) {
        if self.forget(id) {
            self.send_later(RESET, id, Vec::new());
        }
    }

    fn forget(&self, id: u32) -> bool {
        let slot = self.slots.lock().unwrap().open.remove(&id);
        if let Some(s) = &slot {
            s.credit.close();
        }
        slot.is_some()
    }

    fn close(&self) {
        let open = {
            let mut slots = self.slots.lock().unwrap();
            slots.closed = true;
            std::mem::take(&mut slots.open)
        };
        for s in open.values() {
            s.credit.close();
        }
    }
}

impl Incoming {
    pub fn id(&self) -> u32 {
        self.id
    }

    pub async fn accept(mut self) -> io::Result<Stream> {
        self.mux.send(ACCEPT, self.id, Vec::new()).await?;
        self.answered = true;
        let pieces = std::mem::replace(&mut self.pieces, mpsc::unbounded_channel().1);
        Ok(Stream::new(
            Arc::clone(&self.mux),
            self.id,
            pieces,
            Arc::clone(&self.allowance),
            Arc::clone(&self.credit),
        ))
    }

    pub fn refuse(mut self, reason: &str) {
        self.answer_refusal(reason);
    }

    fn answer_refusal(&mut self, reason: &str) {
        self.answered = true;
        if self.mux.forget(self.id) {
            let mut end = reason.len().min(1024);
            while !reason.is_char_boundary(end) {
                end -= 1;
            }
            self.mux
                .send_later(REFUSE, self.id, reason.as_bytes()[..end].to_vec());
        }
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        if !self.answered {
            self.answer_refusal("not taken");
        }
    }
}

/// An open stream. Shutting it down ends this direction only; dropping it ends both once
/// what was written has gone.
///
/// It reads from and writes to the connection's queues itself: every task in between would
/// be a wake-up more for each piece.
pub struct Stream {
    id: u32,
    mux: Arc<Inner>,
    /// What the other side sent, giving credit as it is taken.
    pieces: mpsc::UnboundedReceiver<Piece>,
    piece: Vec<u8>,
    /// Bytes of `piece` that were read.
    read: usize,
    /// Read since credit was last given.
    taken: u32,
    allowance: Arc<AtomicU32>,
    credit: PollSemaphore,
    /// Bytes that may go already, of the credit.
    granted: usize,
    frames: PollSender<Frame>,
    ended: bool,
}

impl Stream {
    fn new(
        mux: Arc<Inner>,
        id: u32,
        pieces: mpsc::UnboundedReceiver<Piece>,
        allowance: Arc<AtomicU32>,
        credit: Arc<Semaphore>,
    ) -> Self {
        Self {
            id,
            pieces,
            piece: Vec::new(),
            read: 0,
            taken: 0,
            allowance,
            credit: PollSemaphore::new(credit),
            granted: 0,
            frames: PollSender::new(mux.frames.clone()),
            ended: false,
            mux,
        }
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    fn poll_send(&mut self, cx: &mut Context<'_>, kind: u8, payload: &[u8]) -> Poll<io::Result<()>> {
        let gone = |_| io::Error::from(io::ErrorKind::BrokenPipe);
        ready!(self.frames.poll_reserve(cx)).map_err(gone)?;
        let frame = Frame {
            kind,
            stream: self.id,
            payload: payload.to_vec(),
        };
        Poll::Ready(self.frames.send_item(frame).map_err(gone))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // A place in the queue that is not going to be used.
        self.frames.abort_send();
        self.mux.reset(self.id);
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        while this.read == this.piece.len() {
            match ready!(this.pieces.poll_recv(cx)) {
                Some(Piece::Data(d)) => (this.piece, this.read) = (d, 0),
                Some(Piece::End) => {
                    this.pieces.close();
                    return Poll::Ready(Ok(()));
                }
                None => return Poll::Ready(Ok(())),
            }
        }
        let n = buf.remaining().min(this.piece.len() - this.read);
        buf.put_slice(&this.piece[this.read..this.read + n]);
        this.read += n;
        this.taken += n as u32;
        if this.taken as usize >= WINDOW / 4 {
            // Allowed here before the other side is told.
            this.allowance.fetch_add(this.taken, Ordering::SeqCst);
            this.mux.send_later(CREDIT, this.id, this.taken.to_le_bytes().to_vec());
            this.taken = 0;
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = &mut *self;
        if this.ended {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        // The credit first: a place in the queue is not to be held while waiting for it.
        if this.granted == 0 {
            let n = buf.len().min(CHUNK);
            match ready!(this.credit.poll_acquire_many(cx, n as u32)) {
                Some(p) => p.forget(),
                None => return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
            }
            this.granted = n;
        }
        let n = buf.len().min(this.granted);
        ready!(this.poll_send(cx, DATA, &buf[..n]))?;
        this.granted -= n;
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.ended {
            ready!(self.poll_send(cx, END, &[]))?;
            self.ended = true;
        }
        Poll::Ready(Ok(()))
    }
}

/// Copies between a stream and a local connection until both directions have ended.
pub(crate) async fn carry<A, B>(a: &mut A, b: &mut B) -> io::Result<(u64, u64)>
where
    A: AsyncRead + AsyncWrite + Unpin + ?Sized,
    B: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    // The default is 8 KiB: twice the system calls and wake-ups.
    tokio::io::copy_bidirectional_with_sizes(a, b, CARRY, CARRY).await
}

async fn write_frames<W: AsyncWrite + Unpin>(wr: W, mut frames: mpsc::Receiver<Frame>) {
    let mut wr = tokio::io::BufWriter::with_capacity(64 << 10, wr);
    while let Some(first) = frames.recv().await {
        let mut next = Some(first);
        // Whatever is queued goes out together.
        while let Some(f) = next {
            let mut head = [0u8; 9];
            head[0] = f.kind;
            head[1..5].copy_from_slice(&f.stream.to_le_bytes());
            head[5..9].copy_from_slice(&(f.payload.len() as u32).to_le_bytes());
            if wr.write_all(&head).await.is_err() || wr.write_all(&f.payload).await.is_err() {
                return;
            }
            next = frames.try_recv().ok();
        }
        if wr.flush().await.is_err() {
            return;
        }
    }
}

fn broken(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_owned())
}

async fn read_frames<R: AsyncRead + Unpin>(
    rd: R,
    mux: &Arc<Inner>,
    incoming: mpsc::Sender<Incoming>,
) -> io::Result<()> {
    let mut rd = tokio::io::BufReader::with_capacity(64 << 10, rd);
    // Numbers of the other side's streams only go up.
    let mut newest = 0u32;
    loop {
        let kind = match rd.read_u8().await {
            Ok(k) => k,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        };
        let stream = rd.read_u32_le().await?;
        let len = rd.read_u32_le().await? as usize;
        if len > MAX_PAYLOAD {
            return Err(broken("frame too large"));
        }
        let mut payload = vec![0u8; len];
        rd.read_exact(&mut payload).await?;
        match kind {
            OPEN => {
                let theirs = (stream % 2 == 1) == (mux.side == Side::Server);
                if !theirs || stream <= newest {
                    return Err(broken("bad stream number"));
                }
                newest = stream;
                // An unknown target (a newer peer) is refused, not fatal.
                let Ok(target) = postcard::from_bytes::<Target>(&payload) else {
                    mux.send_later(REFUSE, stream, b"not supported here".to_vec());
                    continue;
                };
                match mux.register(Some(stream), target.window(), None) {
                    Ok((id, pieces, allowance, credit)) => {
                        let new = Incoming {
                            target,
                            id,
                            mux: Arc::clone(mux),
                            pieces,
                            allowance,
                            credit,
                            answered: false,
                        };
                        // Dropping it refuses it.
                        let _ = incoming.try_send(new);
                    }
                    Err(e) => mux.send_later(REFUSE, stream, e.to_string().into_bytes()),
                }
            }
            ACCEPT | REFUSE => {
                let mut slots = mux.slots.lock().unwrap();
                // Not there: we gave up on it, and said so.
                let Some(slot) = slots.open.get_mut(&stream) else {
                    continue;
                };
                let Some(answer) = slot.answer.take() else {
                    return Err(broken("an answer to nothing"));
                };
                if kind == ACCEPT {
                    let _ = answer.send(Ok(()));
                } else {
                    slots.open.remove(&stream);
                    let _ = answer.send(Err(String::from_utf8_lossy(&payload).into_owned()));
                }
            }
            DATA => {
                let slots = mux.slots.lock().unwrap();
                let Some(slot) = slots.open.get(&stream) else {
                    continue; // just closed here
                };
                let n = len as u32;
                if slot
                    .allowance
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |a| a.checked_sub(n))
                    .is_err()
                {
                    return Err(broken("more data than allowed"));
                }
                let _ = slot.pieces.send(Piece::Data(payload));
            }
            CREDIT => {
                let n = payload
                    .try_into()
                    .map(u32::from_le_bytes)
                    .map_err(|_| broken("bad credit"))? as usize;
                let slots = mux.slots.lock().unwrap();
                if let Some(slot) = slots.open.get(&stream) {
                    if n + slot.credit.available_permits() > slot.window {
                        return Err(broken("more credit than the window"));
                    }
                    slot.credit.add_permits(n);
                }
            }
            END => {
                if let Some(slot) = mux.slots.lock().unwrap().open.get(&stream) {
                    let _ = slot.pieces.send(Piece::End);
                }
            }
            RESET => {
                mux.forget(stream);
            }
            _ => return Err(broken("unknown frame")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (
        (Mux, mpsc::Receiver<Incoming>),
        (Mux, mpsc::Receiver<Incoming>),
    ) {
        let (a, b) = tokio::io::duplex(8 << 10);
        (Mux::start(a, Side::Client), Mux::start(b, Side::Server))
    }

    fn target() -> Target {
        Target::Tcp {
            host: "example".into(),
            port: 80,
        }
    }

    /// Their numbers have to reach the other side in order, whatever thread they come from.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn streams_opened_at_the_same_time() {
        let ((client, _ci), (_server, mut si)) = pair();
        tokio::spawn(async move {
            while let Some(inc) = si.recv().await {
                tokio::spawn(inc.accept());
            }
        });
        for _ in 0..50 {
            let opens: Vec<_> = (0..64)
                .map(|_| {
                    let client = client.clone();
                    tokio::spawn(async move { client.open(&target()).await.map(drop) })
                })
                .collect();
            for o in opens {
                o.await.unwrap().unwrap();
            }
        }
    }

    #[tokio::test]
    async fn data_both_ways_and_half_close() {
        let ((client, _ci), (_server, mut si)) = pair();
        let echo = tokio::spawn(async move {
            let inc = si.recv().await.unwrap();
            assert_eq!(inc.target, target());
            let mut s = inc.accept().await.unwrap();
            let mut all = Vec::new();
            s.read_to_end(&mut all).await.unwrap();
            // The other direction still works after their end.
            s.write_all(&all).await.unwrap();
            s.shutdown().await.unwrap();
            all.len()
        });
        let s = client.open(&target()).await.unwrap();
        // Several windows, so the credit has to come back.
        let data: Vec<u8> = (0..WINDOW * 3 + 77).map(|i| (i * 7) as u8).collect();
        let (mut rd, mut wr) = tokio::io::split(s);
        let sent = data.clone();
        let w = tokio::spawn(async move {
            wr.write_all(&sent).await.unwrap();
            wr.shutdown().await.unwrap();
        });
        let mut back = Vec::new();
        rd.read_to_end(&mut back).await.unwrap();
        w.await.unwrap();
        assert_eq!(echo.await.unwrap(), data.len());
        assert!(back == data);
    }

    #[tokio::test]
    async fn a_stream_nobody_reads_does_not_stop_another() {
        let ((client, _ci), (_server, mut si)) = pair();
        let server = tokio::spawn(async move {
            let stuck = si.recv().await.unwrap().accept().await.unwrap();
            let mut live = si.recv().await.unwrap().accept().await.unwrap();
            let mut b = [0u8; 4];
            live.read_exact(&mut b).await.unwrap();
            live.write_all(&b).await.unwrap();
            drop(stuck);
            live
        });
        let mut stuck = client.open(&target()).await.unwrap();
        let flood = tokio::spawn(async move {
            let junk = vec![1u8; WINDOW * 4];
            stuck.write_all(&junk).await
        });
        let mut live = client.open(&target()).await.unwrap();
        live.write_all(b"ping").await.unwrap();
        let mut b = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(5), live.read_exact(&mut b))
            .await
            .expect("held up by the other stream")
            .unwrap();
        assert_eq!(&b, b"ping");
        // The reader left: the writer finds out.
        assert!(
            tokio::time::timeout(Duration::from_secs(5), flood)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn refusals_say_why_and_free_the_stream() {
        let ((client, _ci), (_server, mut si)) = pair();
        tokio::spawn(async move {
            si.recv().await.unwrap().refuse("no such place");
            drop(si.recv().await.unwrap());
            std::future::pending::<()>().await;
        });
        let e = client.open(&target()).await.err().unwrap();
        assert_eq!(e.to_string(), "no such place");
        assert!(client.open(&target()).await.is_err());
        assert!(client.inner.slots.lock().unwrap().open.is_empty());
    }

    #[tokio::test]
    async fn the_end_of_the_connection_ends_everything() {
        let ((client, _ci), (server, mut si)) = pair();
        let opened = tokio::spawn(async move { client.open(&target()).await.map(|s| (s, client)) });
        let held = si.recv().await.unwrap().accept().await.unwrap();
        let (mut s, client) = opened.await.unwrap().unwrap();
        server.close();
        drop(held);
        let mut b = Vec::new();
        let r = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut b)).await;
        assert!(r.is_ok());
        client.closed().await;
        assert!(client.open(&target()).await.is_err());
    }

    /// Hand-made frames that break the rules: the connection ends, nothing panics.
    #[tokio::test]
    async fn rule_breakers_are_cut_off() {
        let frame = |kind: u8, stream: u32, payload: &[u8]| {
            let mut f = vec![kind];
            f.extend_from_slice(&stream.to_le_bytes());
            f.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            f.extend_from_slice(payload);
            f
        };
        let open = postcard::to_stdvec(&target()).unwrap();
        let mut flood = frame(OPEN, 1, &open);
        for _ in 0..=WINDOW / MAX_PAYLOAD {
            flood.extend(frame(DATA, 1, &vec![0; MAX_PAYLOAD]));
        }
        let mut credit = frame(OPEN, 1, &open);
        credit.extend(frame(CREDIT, 1, &1u32.to_le_bytes()));
        let mut twice = frame(OPEN, 3, &open);
        twice.extend(frame(OPEN, 1, &open));
        let mut huge = vec![DATA];
        huge.extend_from_slice(&1u32.to_le_bytes());
        huge.extend_from_slice(&u32::MAX.to_le_bytes());
        for bad in [
            flood,
            credit,
            twice,
            huge,
            frame(OPEN, 2, &open),
            frame(99, 1, &[]),
        ] {
            let (a, b) = tokio::io::duplex(8 << 10);
            let (mux, _incoming) = Mux::start(b, Side::Server);
            let (_rd, mut wr) = tokio::io::split(a);
            let _ = wr.write_all(&bad).await;
            tokio::time::timeout(Duration::from_secs(5), mux.closed())
                .await
                .expect("still connected");
        }
    }
}
