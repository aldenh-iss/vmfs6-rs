use std::io;

/// Errors returned by the VMFS6 reader.
/// Perhaps you may look here for a clue as to why your VMFS6 disk image is not being read correctly.
/// Every structure read from disk is bounds-checked: malformed or
/// unexpected on-disk data produces [`Error::Corrupt`] rather than a crash.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    #[error("corrupt or unexpected on-disk data: {0}")]
    Corrupt(String),

    #[error("unsupported: {0}")]
    Unsupported(String),

    #[error("no such file or directory: {0}")]
    NotFound(String),

    #[error("not a directory: {0}")]
    NotADirectory(String),

    #[error("{0}")]
    Invalid(String),
}

pub type Result<T> = std::result::Result<T, Error>;

macro_rules! corrupt {
    ($($arg:tt)*) => { $crate::error::Error::Corrupt(format!($($arg)*)) };
}
pub(crate) use corrupt;
//what you want more? Stop looking at my comment
