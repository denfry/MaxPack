mod archive;
mod pack;
mod path;
mod scan;

use std::io;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub use archive::{Archive, ArchiveInfo, EntryInfo, TestSummary, UnpackOptions, UnpackSummary};
pub use pack::{PackOptions, PackSummary};
pub use path::validate_archive_path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Format(#[from] maxpack_format::FormatError),
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("unsafe archive path `{path}`: {reason}")]
    UnsafePath { path: String, reason: &'static str },
    #[error("archive integrity failure: {0}")]
    Integrity(String),
    #[error("operation cancelled")]
    Cancelled,
    #[error("output already exists: {0}")]
    OutputExists(PathBuf),
}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) trait IoResultExt<T> {
    fn at(self, path: impl Into<PathBuf>) -> Result<T>;
}

impl<T> IoResultExt<T> for io::Result<T> {
    fn at(self, path: impl Into<PathBuf>) -> Result<T> {
        self.map_err(|source| Error::Io {
            path: path.into(),
            source,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Phase {
    Scan,
    Pack,
    Verify,
    Unpack,
    Test,
}

#[derive(Clone, Copy, Debug)]
pub struct Progress {
    pub phase: Phase,
    pub processed: u64,
    pub total: u64,
    pub stored: u64,
}

pub type ProgressCallback = dyn Fn(Progress) + Send + Sync;

#[derive(Clone, Default)]
pub struct CancellationToken(Arc<AtomicBool>);

impl CancellationToken {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    pub(crate) fn check(&self) -> Result<()> {
        if self.is_cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }
}

pub fn pack(
    inputs: &[PathBuf],
    output: &std::path::Path,
    options: &PackOptions,
    cancellation: &CancellationToken,
    progress: &ProgressCallback,
) -> Result<PackSummary> {
    pack::pack(inputs, output, options, cancellation, progress)
}
