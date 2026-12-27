//! The side that uses the folder: asks the other and waits for the answers, for the drivers
//! of each system ([`super::fuse`], [`super::winfsp`]).
//!
//! As a network file system does, it asks for what a program that reads in order will want
//! next, and does not wait for each write; what went wrong with one is told to the program
//! when it writes again, saves or closes.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};

use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::sync::mpsc;

use super::wire::{self, Answer, Attr, Fault, Name, Op, Result};

/// Written and not answered yet, at most.
const BEHIND: usize = 16 << 20;
/// What is read ahead goes in pieces of this size.
const PIECE: u64 = 256 << 10;
/// Pieces asked for ahead of a program that reads in order: 6 MB, what fits in the stream.
const AHEAD: u64 = 24;

/// An answer and the data that came with it.
type Came = Result<(Answer, Vec<u8>)>;
type Then = Box<dyn FnOnce(Result<Answer>, &[u8]) + Send>;

struct Inner {
    next: AtomicU32,
    /// `None` when the connection is over.
    waiting: Mutex<Option<HashMap<u32, Then>>>,
    send: mpsc::UnboundedSender<Vec<u8>>,
    behind: Mutex<usize>,
    room: Condvar,
    handles: Mutex<Vec<Weak<Handle>>>,
}

#[derive(Clone)]
pub struct Remote(Arc<Inner>);

/// The other end of a [`Remote`]: takes what it asks to the connection.
pub struct Pump {
    remote: Remote,
    out: mpsc::UnboundedReceiver<Vec<u8>>,
}

/// Somewhere to wait for an answer.
#[derive(Default)]
struct Slot {
    answer: Mutex<Option<Came>>,
    came: Condvar,
}

impl Slot {
    fn wait<T>(&self, f: impl FnOnce(&Came) -> T) -> T {
        let a = self.came.wait_while(self.answer.lock().unwrap(), |a| a.is_none()).unwrap();
        f(a.as_ref().expect("waited for it"))
    }

    fn fill(self: &Arc<Self>) -> Then {
        let slot = Arc::clone(self);
        Box::new(move |a, data| {
            *slot.answer.lock().unwrap() = Some(a.map(|a| (a, data.to_vec())));
            slot.came.notify_all();
        })
    }
}

impl Remote {
    pub fn new() -> (Self, Pump) {
        let (send, out) = mpsc::unbounded_channel();
        let this = Self(Arc::new(Inner {
            next: AtomicU32::new(1),
            waiting: Mutex::new(Some(HashMap::new())),
            send,
            behind: Mutex::new(0),
            room: Condvar::new(),
            handles: Mutex::default(),
        }));
        let remote = this.clone();
        (this, Pump { remote, out })
    }

    /// Asks, without waiting: `then` gets the answer.
    fn post(&self, op: &Op, data: &[u8], then: Then) {
        let id = self.0.next.fetch_add(1, Ordering::Relaxed);
        let message = wire::message(id, op, data);
        // Sent under the lock: the order of the ids is that of the messages, and nobody is
        // left waiting when the connection ends.
        let mut waiting = self.0.waiting.lock().unwrap();
        let refused = match &mut *waiting {
            Some(w) => {
                let _ = self.0.send.send(message);
                w.insert(id, then)
            }
            None => Some(then),
        };
        drop(waiting);
        if let Some(then) = refused {
            then(Err(Fault::Io), &[]);
        }
    }

    pub fn ask(&self, op: &Op) -> Result<Answer> {
        let slot = Arc::new(Slot::default());
        self.post(op, &[], slot.fill());
        slot.wait(|a| a.as_ref().map(|(a, _)| a.clone()).map_err(|e| *e))
    }

    pub fn attr(&self, op: &Op) -> Result<Attr> {
        match self.ask(op)? {
            Answer::Attr(a) => Ok(a),
            _ => Err(Fault::Io),
        }
    }

    pub fn done(&self, op: &Op) -> Result<()> {
        match self.ask(op)? {
            Answer::Done => Ok(()),
            _ => Err(Fault::Io),
        }
    }

    /// `Open` or `Create`.
    pub fn open(&self, op: &Op) -> Result<(Arc<Handle>, Attr)> {
        let Answer::Opened { file, id, attr } = self.ask(op)? else {
            return Err(Fault::Io);
        };
        let h = Arc::new(Handle {
            remote: self.clone(),
            file,
            id,
            state: Mutex::new(State {
                size: attr.size,
                ..State::default()
            }),
            changed: Condvar::new(),
        });
        let mut handles = self.0.handles.lock().unwrap();
        handles.retain(|h| h.strong_count() > 0);
        handles.push(Arc::downgrade(&h));
        Ok((h, attr))
    }

    pub fn list(&self, path: &[u8]) -> Result<List> {
        match self.ask(&Op::List { path: path.to_vec() })? {
            Answer::Listing { list } => Ok(List {
                remote: self.clone(),
                list,
            }),
            _ => Err(Fault::Io),
        }
    }

    /// The connection is over: whoever waits is told.
    fn end(&self) {
        let waiting = self.0.waiting.lock().unwrap().take();
        for then in waiting.into_iter().flat_map(HashMap::into_values) {
            then(Err(Fault::Io), &[]);
        }
    }
}

impl Drop for Pump {
    fn drop(&mut self) {
        self.remote.end();
    }
}

impl Pump {
    /// Carries questions and answers until the connection ends, or the result is no longer
    /// awaited. `stream` has said its [`wire::Welcome`], and has been told [`wire::Hello`].
    pub async fn run<S>(mut self, stream: S) -> io::Result<()>
    where
        S: AsyncRead + AsyncWrite,
    {
        const BUFFER: usize = 128 << 10;
        let (rd, wr) = tokio::io::split(stream);
        let mut rd = BufReader::with_capacity(BUFFER, rd);
        let mut wr = BufWriter::with_capacity(BUFFER, wr);
        let inner = Arc::clone(&self.remote.0);
        let read = async {
            while let Some(m) = wire::read(&mut rd).await? {
                let (id, answer, data) = wire::parse::<Result<Answer>>(&m)?;
                let then = inner.waiting.lock().unwrap().as_mut().and_then(|w| w.remove(&id));
                then.ok_or_else(|| wire::bad("an answer to nothing"))?(answer, data);
            }
            Ok(())
        };
        let out = &mut self.out;
        let write = async {
            while let Some(m) = out.recv().await {
                wr.write_all(&m).await?;
                if out.is_empty() {
                    wr.flush().await?;
                }
            }
            Ok(())
        };
        tokio::select! {
            r = read => r,
            r = write => r,
        }
    }
}

/// A list of names being read.
pub struct List {
    remote: Remote,
    list: u32,
}

impl List {
    /// The next ones; none at the end.
    pub fn more(&self) -> Result<Vec<(Name, Attr)>> {
        match self.remote.ask(&Op::More { list: self.list })? {
            Answer::Names(n) => Ok(n),
            _ => Err(Fault::Io),
        }
    }
}

impl Drop for List {
    fn drop(&mut self) {
        self.remote.post(&Op::Close { file: self.list }, &[], Box::new(|_, _| ()));
    }
}

#[derive(Default)]
struct State {
    /// Writes not answered yet.
    writing: usize,
    fault: Option<Fault>,
    /// The size when it was opened: nothing is read ahead beyond it.
    size: u64,
    /// Where a program that reads in order would go on, and for how many reads it has.
    next: u64,
    in_order: u32,
    pieces: BTreeMap<u64, Arc<Slot>>,
}

/// An open file.
pub struct Handle {
    remote: Remote,
    pub file: u32,
    id: u64,
    state: Mutex<State>,
    changed: Condvar,
}

impl Handle {
    pub fn read(&self, at: u64, length: usize) -> Result<Vec<u8>> {
        let length = length.min(wire::MOST);
        let end = at + length as u64;
        let mut s = self.state.lock().unwrap();
        // The kernel's own reading ahead comes from several threads, a little out of order.
        const NEAR: u64 = 1 << 20;
        if at <= s.next + NEAR && s.next <= at + NEAR {
            s.in_order = s.in_order.saturating_add(1);
        } else {
            s.in_order = 0;
            s.next = at;
        }
        s.next = s.next.max(end);
        if s.in_order < 2 || end > s.size || length == 0 {
            if s.in_order == 0 {
                s.pieces.clear();
            }
            drop(s);
            return self.read_now(at, length);
        }
        let first = at / PIECE;
        let last = (end - 1) / PIECE;
        // Slowly at first: many programs only look at the start of a file.
        let ahead = u64::from(s.in_order).min(AHEAD);
        let until = (last + ahead).min((s.size - 1) / PIECE);
        s.pieces.retain(|n, _| n + NEAR / PIECE >= first && *n <= until);
        for n in first..=until {
            if let std::collections::btree_map::Entry::Vacant(e) = s.pieces.entry(n) {
                let slot = Arc::new(Slot::default());
                let op = Op::Read {
                    file: self.file,
                    at: n * PIECE,
                    length: PIECE as u32,
                };
                self.remote.post(&op, &[], slot.fill());
                e.insert(slot);
            }
        }
        let mine: Vec<_> = s.pieces.range(first..=last).map(|(n, p)| (*n, Arc::clone(p))).collect();
        drop(s);
        let mut out = Vec::with_capacity(length);
        for (n, piece) in mine {
            let from = (at + out.len() as u64 - n * PIECE) as usize;
            let left = length - out.len();
            let whole = piece.wait(|a| match a {
                Ok((_, d)) => {
                    let until = d.len().min(from + left);
                    out.extend(&d[from.min(until)..until]);
                    Ok(until == from + left || d.len() == PIECE as usize)
                }
                Err(e) => Err(*e),
            })?;
            if !whole {
                // Cut meanwhile: what there is now.
                return self.read_now(at, length);
            }
        }
        Ok(out)
    }

    fn read_now(&self, at: u64, length: usize) -> Result<Vec<u8>> {
        let slot = Arc::new(Slot::default());
        let op = Op::Read {
            file: self.file,
            at,
            length: length as u32,
        };
        self.remote.post(&op, &[], slot.fill());
        slot.wait(|a| a.as_ref().map(|(_, d)| d.clone()).map_err(|e| *e))
    }

    /// Everything read ahead of this file is old, whoever opened it.
    fn stale(&self) {
        for h in self.remote.0.handles.lock().unwrap().iter().filter_map(Weak::upgrade) {
            if h.id == self.id {
                h.state.lock().unwrap().pieces.clear();
            }
        }
    }

    /// Writes without waiting: the error may come later.
    pub fn write_behind(self: &Arc<Self>, at: u64, data: &[u8]) -> Result<()> {
        let inner = &self.remote.0;
        let full = |b: &mut usize| *b > 0 && *b + data.len() > BEHIND;
        let mut behind = inner.room.wait_while(inner.behind.lock().unwrap(), full).unwrap();
        *behind += data.len();
        drop(behind);
        {
            let mut s = self.state.lock().unwrap();
            if let Some(f) = s.fault {
                drop(s);
                *inner.behind.lock().unwrap() -= data.len();
                inner.room.notify_all();
                return Err(f);
            }
            s.writing += 1;
        }
        // Not its owner: the last one to let go of a file closes it, and asks for that.
        let (this, length) = (Arc::downgrade(self), data.len());
        let remote = Arc::downgrade(inner);
        let then = move |a: Result<Answer>, _: &[u8]| {
            if let Some(inner) = remote.upgrade() {
                *inner.behind.lock().unwrap() -= length;
                inner.room.notify_all();
            }
            if let Some(h) = this.upgrade() {
                let mut s = h.state.lock().unwrap();
                s.writing -= 1;
                if let Err(f) = a {
                    s.fault.get_or_insert(f);
                }
                h.changed.notify_all();
            }
        };
        let op = Op::Write {
            file: self.file,
            at,
        };
        self.remote.post(&op, data, Box::new(then));
        self.stale();
        Ok(())
    }

    /// Waits for what was written to be, and says if any of it was not.
    pub fn flush(&self) -> Result<()> {
        let s = self.changed.wait_while(self.state.lock().unwrap(), |s| s.writing > 0).unwrap();
        s.fault.map_or(Ok(()), Err)
    }

    /// The same, down to the disk.
    pub fn sync(&self, data: bool) -> Result<()> {
        self.flush()?;
        self.remote.done(&Op::Sync {
            file: self.file,
            data,
        })
    }

    /// For another size.
    pub fn resized(&self) {
        self.stale();
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.remote.post(&Op::Close { file: self.file }, &[], Box::new(|_, _| ()));
    }
}
