#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]

mod bloom;
mod lsm;
mod manifest;
mod memtable;
mod merge;
mod skiplist;
mod sstable;
mod wal;

pub use bloom::Bloom;
pub use bytes::Bytes;
pub use lsm::{Lsm, LsmStats, Options, Snapshot};
pub use merge::LsmIter;
pub use skiplist::{Iter as SkipIter, Record, SkipList, ValueKind};
use std::{fmt, io};
pub use wal::{Wal, WriteBatch};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Corruption(&'static str),
    InvalidArgument(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::Corruption(s) => write!(f, "corrupt data: {s}"),
            Self::InvalidArgument(s) => write!(f, "invalid argument: {s}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<bytes::TryGetError> for Error {
    fn from(_: bytes::TryGetError) -> Self {
        Self::Corruption("short field")
    }
}

impl TryFrom<u8> for ValueKind {
    type Error = Error;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::Delete),
            1 => Ok(Self::Put),
            _ => Err(Error::Corruption("record kind")),
        }
    }
}
