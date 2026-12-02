//! Pure-Rust OptMem persistent memory store.
//!
//! Stores append-only fixed-width raw memories in `LOG.txt` and an aligned
//! power-of-two binary summary tree in `TREE/<size>`, providing O(log N) wake
//! coverage, lossless regex recall, hierarchical tree zoom, and cascading
//! forget with generation guards against stale async compressions.

pub mod block;
pub mod config;
pub mod date;
pub mod error;
mod lock;
pub mod store;

pub use block::{BlockRange, cover};
pub use config::{
    DEFAULT_ENTRY_CHARS, DEFAULT_PART_CHARS, DEFAULT_PART_LINES, DEFAULT_WAKE_LINES, LOG_REC,
    MAX_ENTRY_CHARS, OptMemConfig, RAW_MAX, TREE_REC,
};
pub use error::{NapError, OptMemError};
pub use store::{
    ForgetOutcome, LogEntry, NapCommit, NapFuture, NapInput, NapSummarizer, NapTask, NoteReceipt,
    OptMemStats, OptMemStore, RecallOutcome, WakeLine, WakeMissing, WakeView, ZoomHalf, ZoomView,
    validate_entry_text,
};
