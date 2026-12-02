use std::path::PathBuf;

/// Errors returned by [`crate::OptMemStore`] operations.
#[derive(Debug, thiserror::Error)]
pub enum OptMemError {
    #[error("optmem io error at `{path}`: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("optmem store `{0}` does not exist")]
    MissingStore(PathBuf),
    #[error("optmem path `{0}` must not be a symbolic link")]
    Symlink(PathBuf),
    #[error("optmem path `{0}` is not a directory")]
    NotADirectory(PathBuf),
    #[error("optmem path `{0}` is not a regular file")]
    NotAFile(PathBuf),
    #[error("invalid optmem config: {0}")]
    InvalidConfig(String),
    #[error("invalid memory text: {0}")]
    InvalidInput(String),
    #[error(
        "memory text is {bytes} UTF-8 bytes, exceeding the {limit}-byte limit; compress it further"
    )]
    EntryTooLong { bytes: usize, limit: usize },
    #[error(
        "invalid block range `{0}`; pass an aligned power-of-two `<lo>-<hi>` id (e.g. `0-1` or `16-31`)"
    )]
    InvalidRange(String),
    #[error("block #{lo}-{hi} is beyond memory end ({total} entries)")]
    OutOfBounds { lo: u64, hi: u64, total: u64 },
    #[error("invalid recall regex `{pattern}`: {reason}")]
    InvalidRegex { pattern: String, reason: String },
    #[error("missing summary for block #{lo}-{hi} needed by wake")]
    MissingSummary { lo: u64, hi: u64 },
    #[error("corrupt record in `{path}`: {detail}")]
    CorruptRecord { path: PathBuf, detail: String },
    #[error("stale nap commit for #{lo}-{hi}: expected generation {expected}, current {actual}")]
    StaleGeneration {
        lo: u64,
        hi: u64,
        expected: u64,
        actual: u64,
    },
    #[error("nap block #{lo}-{hi} cannot be written out of order (expected slot #{expected_slot})")]
    OutOfOrderCommit {
        lo: u64,
        hi: u64,
        expected_slot: u64,
    },
}

/// Errors returned by a [`crate::NapSummarizer`] implementation.
#[derive(Debug, thiserror::Error)]
pub enum NapError {
    #[error("nap summarizer failed: {0}")]
    Failed(String),
    #[error("nap summarizer produced an invalid summary: {0}")]
    InvalidSummary(String),
}
