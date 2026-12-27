//! What the two sides of a shared folder say to each other.
//!
//! A message is `length u32 LE | id u32 LE | postcard | data`. The side that uses the folder
//! asks ([`Op`]) and the one that has it answers with the same id ([`Answer`]), in the order
//! of the questions: what is asked after a write sees what was written.
//!
//! Paths are relative to the folder, with `/` between names and nothing for the folder
//! itself. Names are bytes, as on Linux; Windows writes its own as UTF-8 ([`super::names`]).

use std::io;

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt};

/// Most data in a read or a write.
pub const MOST: usize = 1 << 20;
/// Longest path.
pub const PATH: usize = 4096;
const LONGEST: usize = MOST + (64 << 10);

pub type Name = Vec<u8>;

/// The first message of the side that uses the folder.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// It has no symbolic links: show what they lead to instead.
    pub follow: bool,
}

/// The first message of the side that has it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    pub name: String,
    pub read_only: bool,
    /// Whether  and A are two files.
    pub case_sensitive: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum When {
    Now,
    /// Seconds since 1970, and nanoseconds.
    At(i64, u32),
}

/// What to change of a file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub size: Option<u64>,
    /// Unix permissions.
    pub mode: Option<u32>,
    /// From Windows, which has no more than this.
    pub writable: Option<bool>,
    pub accessed: Option<When>,
    pub modified: Option<When>,
}

/// New variants go last: the encoding numbers them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Op {
    Space,
    Attr { path: Name },
    AttrOf { file: u32 },
    /// Of the open file, if there is one, and else of the path.
    Set { path: Name, file: Option<u32>, change: Change },
    ReadLink { path: Name },
    List { path: Name },
    /// The next names of a `List`; none at the end.
    More { list: u32 },
    Open { path: Name, read: bool, write: bool },
    Create { path: Name, mode: u32, read: bool, write: bool, exclusive: bool },
    Read { file: u32, at: u64, length: u32 },
    /// With the data after it.
    Write { file: u32, at: u64 },
    /// To the disk: what was written, and unless `data`, all about the file.
    Sync { file: u32, data: bool },
    Close { file: u32 },
    MakeDir { path: Name, mode: u32 },
    SymLink { path: Name, target: Name },
    HardLink { from: Name, to: Name },
    Remove { path: Name, dir: bool },
    Rename { from: Name, to: Name, replace: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    File,
    Dir,
    Link,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attr {
    pub kind: Kind,
    pub size: u64,
    /// Unix permissions.
    pub mode: u32,
    pub links: u32,
    /// Seconds since 1970, and nanoseconds.
    pub modified: (i64, u32),
    pub accessed: (i64, u32),
    pub changed: (i64, u32),
    pub created: (i64, u32),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Space {
    pub total: u64,
    pub free: u64,
    /// Of the free, what this user may take.
    pub available: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Answer {
    Done,
    Space(Space),
    Attr(Attr),
    Link(Name),
    /// `id` is the same for the same file.
    Opened { file: u32, id: u64, attr: Attr },
    Listing { list: u32 },
    Names(Vec<(Name, Attr)>),
    /// The data comes after it; less than asked for only at the end of the file.
    Data,
}

/// Why it could not be done, in terms both systems have.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Fault {
    /// Anything else, a connection that ended among it.
    Io,
    NotFound,
    Exists,
    Denied,
    NotEmpty,
    IsDir,
    NotDir,
    Full,
    ReadOnly,
    Invalid,
    BadName,
    TooBig,
    Busy,
    OtherDisk,
    Unsupported,
    TooManyOpen,
}

pub type Result<T> = std::result::Result<T, Fault>;

impl From<io::Error> for Fault {
    fn from(e: io::Error) -> Self {
        use io::ErrorKind as K;
        #[cfg(unix)]
        match e.raw_os_error() {
            Some(libc::EMFILE | libc::ENFILE) => return Self::TooManyOpen,
            // A link where there should be a file.
            Some(libc::ELOOP) => return Self::Invalid,
            _ => {}
        }
        match e.kind() {
            K::NotFound => Self::NotFound,
            K::AlreadyExists => Self::Exists,
            K::PermissionDenied => Self::Denied,
            K::DirectoryNotEmpty => Self::NotEmpty,
            K::IsADirectory => Self::IsDir,
            K::NotADirectory => Self::NotDir,
            K::StorageFull | K::QuotaExceeded => Self::Full,
            K::ReadOnlyFilesystem => Self::ReadOnly,
            K::InvalidInput => Self::Invalid,
            K::InvalidFilename => Self::BadName,
            K::FileTooLarge => Self::TooBig,
            K::ResourceBusy | K::ExecutableFileBusy => Self::Busy,
            K::CrossesDevices => Self::OtherDisk,
            K::Unsupported => Self::Unsupported,
            _ => Self::Io,
        }
    }
}

pub fn bad(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("shared folder: {why}"))
}

/// A message ready to be sent.
pub fn message<T: Serialize>(id: u32, what: &T, data: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(64 + data.len());
    m.extend([0; 4]);
    m.extend(id.to_le_bytes());
    let mut m = postcard::to_extend(what, m).expect("plain data");
    m.extend(data);
    let length = m.len() as u32 - 4;
    m[..4].copy_from_slice(&length.to_le_bytes());
    m
}

/// The next message without its length; `None` when the other side is done.
pub async fn read<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut b = [0; 4];
    if r.read(&mut b[..1]).await? == 0 {
        return Ok(None);
    }
    r.read_exact(&mut b[1..]).await?;
    let length = u32::from_le_bytes(b) as usize;
    if !(5..=LONGEST).contains(&length) {
        return Err(bad("a message of a wrong size"));
    }
    let mut m = vec![0; length];
    r.read_exact(&mut m).await?;
    Ok(Some(m))
}

/// The id of a message, what it says, and the data after it.
pub fn parse<T: DeserializeOwned>(m: &[u8]) -> io::Result<(u32, T, &[u8])> {
    let (id, rest) = m.split_first_chunk().ok_or_else(|| bad("a message too short"))?;
    let (what, data) = postcard::take_from_bytes(rest).map_err(|_| bad("not a message"))?;
    Ok((u32::from_le_bytes(*id), what, data))
}

/// The first message of the other side.
pub async fn first<T: DeserializeOwned, R: AsyncRead + Unpin>(r: &mut R) -> io::Result<T> {
    let m = read(r).await?.ok_or(io::ErrorKind::UnexpectedEof)?;
    Ok(parse(&m)?.1)
}
