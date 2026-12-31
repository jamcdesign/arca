use std::fmt;
use std::io;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// The block does not carry the expected magic number.
    BadMagic,
    /// The Fletcher-64 checksum of this block does not match its contents.
    BadChecksum { block: u64 },
    /// The on-disk data is valid APFS but uses something Arca does not handle yet.
    /// Arca refuses rather than guesses.
    Unsupported(String),
    /// The on-disk data contradicts itself.
    Corrupt(String),
    /// No complete checkpoint was found in the checkpoint descriptor area.
    NoValidCheckpoint,
    /// The requested object, file or attribute does not exist.
    NotFound(String),
    /// The file is a placeholder: its contents are in a cloud service, not on this
    /// disk.
    Offline,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::BadMagic => write!(f, "not an APFS container (bad magic)"),
            Error::BadChecksum { block } => write!(f, "bad checksum in block {block}"),
            Error::Unsupported(what) => write!(f, "unsupported: {what}"),
            Error::Corrupt(what) => write!(f, "corrupt: {what}"),
            Error::NoValidCheckpoint => write!(f, "no valid checkpoint found"),
            Error::NotFound(what) => write!(f, "not found: {what}"),
            Error::Offline => write!(f, "contents are in the cloud, not on this disk"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}
