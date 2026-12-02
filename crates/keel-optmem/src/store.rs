use std::collections::VecDeque;
use std::fs;
use std::future::Future;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use regex_automata::meta::Regex;
use regex_automata::util::syntax::Config as SyntaxConfig;
use serde::{Deserialize, Serialize};

use crate::block::{BlockRange, cover};
use crate::config::{LOG_REC, OptMemConfig, RAW_MAX, TREE_REC};
use crate::date::{today_utc, validate_date};
use crate::error::{NapError, OptMemError};
use crate::lock::{FileLock, ensure_dir, open_no_follow, repair_fixed_width};

pub type NapFuture<'a> = Pin<Box<dyn Future<Output = Result<String, NapError>> + Send + 'a>>;

/// Summarizes one [`NapTask`] into a single-line summary within
/// [`NapTask::entry_chars`] UTF-8 bytes.
pub trait NapSummarizer: Send + Sync {
    fn summarize<'a>(&'a self, task: &'a NapTask) -> NapFuture<'a>;
}

/// One raw entry stored in `LOG.txt`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    pub id: u64,
    pub date: String,
    pub text: String,
}

impl LogEntry {
    pub fn format_line(&self) -> String {
        format!("#{} {} {}", self.id, self.date, self.text)
    }
}

/// How [`OptMemStore::wake`] handles a cover node whose `TREE/` summary is not
/// built yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WakeMissing {
    /// Fail with [`OptMemError::MissingSummary`] (strict OptMem CLI behavior).
    Fail,
    /// Render a `[#lo-hi pending compression]` placeholder line.
    AnnotatePending,
    /// Recursively expand missing nodes into built children or raw leaves,
    /// capping expanded lines so context stays bounded.
    #[default]
    ExpandToChildren,
}

/// One rendered line in [`WakeView`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeLine {
    pub range: BlockRange,
    pub date: Option<String>,
    pub text: String,
    pub is_summary: bool,
    pub is_pending: bool,
}

impl WakeLine {
    pub fn format_line(&self) -> String {
        if self.range.is_leaf() {
            match &self.date {
                Some(date) => format!("#{} {} {}", self.range.lo, date, self.text),
                None => format!("#{} {}", self.range.lo, self.text),
            }
        } else {
            format!("{} {}", self.range, self.text)
        }
    }
}

/// O(log N) wake snapshot rendered from `LOG.txt` + `TREE/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeView {
    pub total_entries: u64,
    pub generation: u64,
    pub lines: Vec<WakeLine>,
    pub missing_blocks: Vec<BlockRange>,
    pub pending_naps: usize,
    pub truncated_uncompressed: usize,
    pub rendered: String,
}

/// Receipt returned after appending a memory to `LOG.txt`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteReceipt {
    pub id: u64,
    pub date: String,
    pub total_entries: u64,
    pub pending_naps: usize,
    pub generation: u64,
}

/// Result of a lossless regex search across `LOG.txt`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallOutcome {
    pub matches: Vec<LogEntry>,
    pub total_hits: usize,
    pub truncated: bool,
    pub rendered: String,
}

/// One half returned when opening a tree node via [`OptMemStore::zoom`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZoomHalf {
    pub range: BlockRange,
    pub date: Option<String>,
    pub text: Option<String>,
}

impl ZoomHalf {
    pub fn format_line(&self) -> String {
        if self.range.is_leaf() {
            match (&self.date, &self.text) {
                (Some(date), Some(text)) => format!("#{} {} {}", self.range.lo, date, text),
                (None, Some(text)) => format!("#{} {}", self.range.lo, text),
                (_, None) => format!("#{} (missing)", self.range.lo),
            }
        } else {
            let body = self.text.as_deref().unwrap_or("not compressed yet");
            format!("{} {}", self.range, body)
        }
    }
}

/// Result of zooming into a [`BlockRange`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZoomView {
    pub range: BlockRange,
    pub total_entries: u64,
    pub halves: Vec<ZoomHalf>,
    pub rendered: String,
}

/// Result of forgetting a block and its ancestor summaries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForgetOutcome {
    pub forgotten: Vec<BlockRange>,
    pub generation: u64,
}

/// One input line for a compression [`NapTask`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NapInput {
    pub id: String,
    pub date: Option<String>,
    pub text: String,
}

impl NapInput {
    pub fn format_line(&self) -> String {
        match &self.date {
            Some(date) => format!("{} {} {}", self.id, date, self.text),
            None => format!("{} {}", self.id, self.text),
        }
    }
}

/// One pending binary-tree compression merge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NapTask {
    pub range: BlockRange,
    pub generation: u64,
    pub remaining_after: usize,
    pub entry_chars: usize,
    pub inputs: Vec<NapInput>,
}

impl NapTask {
    /// Renders the one-shot compression prompt for this block.
    pub fn render_prompt(&self) -> String {
        let mut body = String::new();
        for (idx, item) in self.inputs.iter().enumerate() {
            if idx > 0 {
                body.push('\n');
            }
            body.push_str("  ");
            body.push_str(&item.format_line());
        }
        format!(
            "Compress memories {} into one single line of at most {} UTF-8 bytes.\n\
             Keep durable facts, user preferences, decisions, constraints, and outcomes with lasting effect; drop transient chatter.\n\
             Invent nothing. Return ONLY the single compressed line with no quotes, prefix, or explanation.\n\n\
             {body}",
            self.range, self.entry_chars
        )
    }
}

/// Receipt returned after committing one compressed summary block.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NapCommit {
    pub range: BlockRange,
    pub generation: u64,
    pub remaining_naps: usize,
}

/// Summary statistics for an OptMem store.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptMemStats {
    pub total_entries: u64,
    pub pending_naps: usize,
    pub generation: u64,
    pub log_bytes: u64,
    pub tree_bytes: u64,
}

#[derive(Debug)]
struct StoreInner {
    dir: PathBuf,
    config: OptMemConfig,
    write_mu: Mutex<()>,
    generation: AtomicU64,
}

/// Thread-safe, process-safe OptMem persistent memory store isolated to one directory.
#[derive(Clone, Debug)]
pub struct OptMemStore {
    inner: Arc<StoreInner>,
}

impl OptMemStore {
    /// Opens an existing store or creates `dir`, `TREE/`, `LOG.txt`, and `config`
    /// if missing. Any `config` overrides on disk win over `base_config`.
    pub fn open_or_init(
        dir: impl AsRef<Path>,
        base_config: OptMemConfig,
    ) -> Result<Self, OptMemError> {
        base_config.validate()?;
        let dir = dir.as_ref();
        ensure_dir(dir)?;
        ensure_dir(&dir.join("TREE"))?;
        let log_path = dir.join("LOG.txt");
        if matches!(fs::symlink_metadata(&log_path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            drop(open_no_follow(&log_path, true, true, false, true)?);
        } else {
            drop(open_no_follow(&log_path, true, false, false, false)?);
        }
        let cfg_path = dir.join("config");
        if matches!(fs::symlink_metadata(&cfg_path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            let mut file = open_no_follow(&cfg_path, true, true, false, true)?;
            file.write_all(base_config.render_default_file().as_bytes())
                .and_then(|()| file.flush())
                .map_err(|source| OptMemError::Io {
                    path: cfg_path.clone(),
                    source,
                })?;
        }
        let config = OptMemConfig::load_with_base(dir, &base_config)?;
        Ok(Self {
            inner: Arc::new(StoreInner {
                dir: dir.to_path_buf(),
                config,
                write_mu: Mutex::new(()),
                generation: AtomicU64::new(1),
            }),
        })
    }

    /// Opens an already initialized store without creating missing directories.
    pub fn open_existing(
        dir: impl AsRef<Path>,
        base_config: OptMemConfig,
    ) -> Result<Self, OptMemError> {
        base_config.validate()?;
        let dir = dir.as_ref();
        if !dir.exists() {
            return Err(OptMemError::MissingStore(dir.to_path_buf()));
        }
        ensure_dir(dir)?;
        ensure_dir(&dir.join("TREE"))?;
        let config = OptMemConfig::load_with_base(dir, &base_config)?;
        Ok(Self {
            inner: Arc::new(StoreInner {
                dir: dir.to_path_buf(),
                config,
                write_mu: Mutex::new(()),
                generation: AtomicU64::new(1),
            }),
        })
    }

    pub fn memory_dir(&self) -> &Path {
        &self.inner.dir
    }

    pub fn config(&self) -> &OptMemConfig {
        &self.inner.config
    }

    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::SeqCst)
    }

    pub fn log_len(&self) -> Result<u64, OptMemError> {
        record_count(&self.log_path(), LOG_REC)
    }

    /// Appends a single-line memory using today's UTC date.
    pub fn note(&self, text: &str) -> Result<NoteReceipt, OptMemError> {
        let date = today_utc();
        self.note_with_date(&date, text)
    }

    /// Appends a single-line memory with an explicit `YYYY-MM-DD` date.
    pub fn note_with_date(&self, date: &str, text: &str) -> Result<NoteReceipt, OptMemError> {
        validate_date(date)?;
        let clean = validate_entry_text(text, self.inner.config.entry_chars)?;

        let _mu = self
            .inner
            .write_mu
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _flock = FileLock::acquire(&self.inner.dir)?;

        let log_path = self.log_path();
        let id = repair_fixed_width(&log_path, LOG_REC)?;
        let formatted = format!("#{} {} {}", id, date, clean);
        let record = pad_record(&formatted, LOG_REC)?;
        append_and_sync(&log_path, &record)?;

        let total_entries = id + 1;
        let generation = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let pending_naps = self.pending_count_for(total_entries)?;

        Ok(NoteReceipt {
            id,
            date: date.to_owned(),
            total_entries,
            pending_naps,
            generation,
        })
    }

    /// Bulk-imports `(YYYY-MM-DD, text)` entries atomically under the store lock.
    pub fn import_entries(&self, entries: &[(&str, &str)]) -> Result<(u64, u64), OptMemError> {
        if entries.is_empty() {
            return Err(OptMemError::InvalidInput(
                "cannot import an empty slice of memories".to_owned(),
            ));
        }
        let mut normalized = Vec::with_capacity(entries.len());
        for (date, text) in entries {
            validate_date(date)?;
            let clean = validate_entry_text(text, self.inner.config.entry_chars)?;
            normalized.push((*date, clean));
        }

        let _mu = self
            .inner
            .write_mu
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _flock = FileLock::acquire(&self.inner.dir)?;

        let log_path = self.log_path();
        let base = repair_fixed_width(&log_path, LOG_REC)?;
        let mut batch = Vec::with_capacity(normalized.len() * LOG_REC);
        for (idx, (date, clean)) in normalized.iter().enumerate() {
            let id = base + (idx as u64);
            let line = format!("#{} {} {}", id, date, clean);
            batch.extend_from_slice(&pad_record(&line, LOG_REC)?);
        }
        append_and_sync(&log_path, &batch)?;
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
        Ok((base, base + (normalized.len() as u64) - 1))
    }

    /// Reads one raw entry by 0-based index in O(1) via fixed-width seek.
    pub fn log_get(&self, id: u64) -> Result<LogEntry, OptMemError> {
        let mut entries = self.log_slice(id, id + 1)?;
        entries.pop().ok_or(OptMemError::OutOfBounds {
            lo: id,
            hi: id,
            total: self.log_len()?,
        })
    }

    /// Reads raw entries `[lo, hi)` in one sequential seek + read.
    pub fn log_slice(&self, lo: u64, hi: u64) -> Result<Vec<LogEntry>, OptMemError> {
        if hi <= lo {
            return Ok(Vec::new());
        }
        let log_path = self.log_path();
        let total = record_count(&log_path, LOG_REC)?;
        if hi > total {
            return Err(OptMemError::OutOfBounds {
                lo,
                hi: hi.saturating_sub(1),
                total,
            });
        }
        let count = (hi - lo) as usize;
        let mut file = open_no_follow(&log_path, true, false, false, false)?;
        file.seek(SeekFrom::Start(lo * (LOG_REC as u64)))
            .map_err(|source| OptMemError::Io {
                path: log_path.clone(),
                source,
            })?;
        let mut buf = vec![0u8; count * LOG_REC];
        file.read_exact(&mut buf)
            .map_err(|source| OptMemError::Io {
                path: log_path.clone(),
                source,
            })?;
        parse_log_records(&log_path, &buf)
    }

    /// Computes OptMem's bounded O(log N) wake view.
    pub fn wake(&self, missing_policy: WakeMissing) -> Result<WakeView, OptMemError> {
        let total_entries = self.log_len()?;
        let generation = self.generation();
        let pending_naps = self.pending_count_for(total_entries)?;

        if total_entries == 0 {
            return Ok(WakeView {
                total_entries: 0,
                generation,
                lines: Vec::new(),
                missing_blocks: Vec::new(),
                pending_naps: 0,
                truncated_uncompressed: 0,
                rendered: String::new(),
            });
        }

        let blocks = cover(total_entries, self.inner.config.wake_lines);
        let mut lines = Vec::new();
        let mut missing_blocks = Vec::new();

        for block in blocks {
            if block.is_leaf() {
                let entry = self.log_get(block.lo)?;
                lines.push(WakeLine {
                    range: block,
                    date: Some(entry.date),
                    text: entry.text,
                    is_summary: false,
                    is_pending: false,
                });
                continue;
            }
            match self.tree_get(block)? {
                Some(summary) => {
                    lines.push(WakeLine {
                        range: block,
                        date: None,
                        text: summary,
                        is_summary: true,
                        is_pending: false,
                    });
                }
                None => {
                    missing_blocks.push(block);
                    match missing_policy {
                        WakeMissing::Fail => {
                            return Err(OptMemError::MissingSummary {
                                lo: block.lo,
                                hi: block.hi_inclusive(),
                            });
                        }
                        WakeMissing::AnnotatePending => {
                            lines.push(WakeLine {
                                range: block,
                                date: None,
                                text: "(pending compression)".to_owned(),
                                is_summary: false,
                                is_pending: true,
                            });
                        }
                        WakeMissing::ExpandToChildren => {
                            self.expand_missing(block, total_entries, &mut lines)?;
                        }
                    }
                }
            }
        }

        // Bound expanded raw fallback so an un-napped backlog never overflows context.
        let max_lines = self.inner.config.wake_lines.saturating_mul(2).max(1);
        let mut truncated_uncompressed = 0usize;
        if lines.len() > max_lines {
            truncated_uncompressed = lines.len() - max_lines;
            lines.drain(0..truncated_uncompressed);
        }

        let mut rendered = String::new();
        if truncated_uncompressed > 0 {
            rendered.push_str(&format!(
                "[... {truncated_uncompressed} older uncompressed lines omitted; use bot_recall to search ...]\n"
            ));
        }
        for (idx, line) in lines.iter().enumerate() {
            if idx > 0 {
                rendered.push('\n');
            }
            rendered.push_str(&line.format_line());
        }

        Ok(WakeView {
            total_entries,
            generation,
            lines,
            missing_blocks,
            pending_naps,
            truncated_uncompressed,
            rendered,
        })
    }

    fn expand_missing(
        &self,
        block: BlockRange,
        total_entries: u64,
        out: &mut Vec<WakeLine>,
    ) -> Result<(), OptMemError> {
        let mut stack = vec![block];
        while let Some(cur) = stack.pop() {
            if cur.lo >= total_entries {
                continue;
            }
            if cur.is_leaf() {
                let entry = self.log_get(cur.lo)?;
                out.push(WakeLine {
                    range: cur,
                    date: Some(entry.date),
                    text: entry.text,
                    is_summary: false,
                    is_pending: false,
                });
                continue;
            }
            if cur.hi <= total_entries
                && let Some(summary) = self.tree_get(cur)?
            {
                out.push(WakeLine {
                    range: cur,
                    date: None,
                    text: summary,
                    is_summary: true,
                    is_pending: false,
                });
                continue;
            }
            stack.push(cur.right());
            stack.push(cur.left());
        }
        Ok(())
    }

    /// Streams `LOG.txt` and matches `pattern` case-insensitively, keeping only the
    /// newest matches fitting within `max_bytes` (defaulting to `config.part_chars`).
    pub fn recall(
        &self,
        pattern: &str,
        max_bytes: Option<usize>,
    ) -> Result<RecallOutcome, OptMemError> {
        if pattern.trim().is_empty() {
            return Err(OptMemError::InvalidRegex {
                pattern: pattern.to_owned(),
                reason: "pattern must not be empty".to_owned(),
            });
        }
        let regex = Regex::builder()
            .syntax(SyntaxConfig::new().case_insensitive(true))
            .build(pattern)
            .map_err(|err| OptMemError::InvalidRegex {
                pattern: pattern.to_owned(),
                reason: err.to_string(),
            })?;

        let budget = max_bytes.unwrap_or(self.inner.config.part_chars).max(1);
        let log_path = self.log_path();
        let total = record_count(&log_path, LOG_REC)?;
        if total == 0 {
            return Ok(RecallOutcome {
                matches: Vec::new(),
                total_hits: 0,
                truncated: false,
                rendered: "No memories recorded yet.".to_owned(),
            });
        }

        let mut file = open_no_follow(&log_path, true, false, false, false)?;
        let chunk_bytes = LOG_REC * 4096;
        let mut buf = vec![0u8; chunk_bytes];
        let mut remaining_bytes = (total as usize) * LOG_REC;
        let mut total_hits = 0usize;
        let mut kept: VecDeque<(LogEntry, usize)> = VecDeque::new();
        let mut kept_bytes = 0usize;

        while remaining_bytes > 0 {
            let to_read = remaining_bytes.min(chunk_bytes);
            file.read_exact(&mut buf[..to_read])
                .map_err(|source| OptMemError::Io {
                    path: log_path.clone(),
                    source,
                })?;
            remaining_bytes -= to_read;
            for entry in parse_log_records(&log_path, &buf[..to_read])? {
                let line = entry.format_line();
                if !regex.is_match(&line) {
                    continue;
                }
                total_hits += 1;
                let line_bytes = line.len() + 1;
                kept.push_back((entry, line_bytes));
                kept_bytes += line_bytes;
                while kept_bytes > budget && kept.len() > 1 {
                    if let Some((_, dropped_bytes)) = kept.pop_front() {
                        kept_bytes -= dropped_bytes;
                    }
                }
            }
        }

        if total_hits == 0 {
            return Ok(RecallOutcome {
                matches: Vec::new(),
                total_hits: 0,
                truncated: false,
                rendered: "No match.".to_owned(),
            });
        }

        let truncated = kept.len() < total_hits;
        let matches: Vec<LogEntry> = kept.into_iter().map(|(e, _)| e).collect();
        let mut rendered = matches
            .iter()
            .map(LogEntry::format_line)
            .collect::<Vec<_>>()
            .join("\n");
        if truncated {
            rendered.push_str(&format!(
                "\nNewest {} of {} matches. Narrow the regex.",
                matches.len(),
                total_hits
            ));
        } else {
            rendered.push_str(&format!(
                "\n{} match{}.",
                total_hits,
                if total_hits == 1 { "" } else { "es" }
            ));
        }

        Ok(RecallOutcome {
            matches,
            total_hits,
            truncated,
            rendered,
        })
    }

    /// Opens one tree node into its two constituent halves (summaries or raw leaves).
    pub fn zoom(&self, range: BlockRange) -> Result<ZoomView, OptMemError> {
        let total = self.log_len()?;
        if range.lo >= total {
            return Err(OptMemError::OutOfBounds {
                lo: range.lo,
                hi: range.hi_inclusive(),
                total,
            });
        }
        if range.is_leaf() {
            return Err(OptMemError::InvalidRange(range.id_str()));
        }

        let mut halves = Vec::with_capacity(2);
        for child in [range.left(), range.right()] {
            if child.lo >= total {
                continue;
            }
            if child.is_leaf() {
                let entry = self.log_get(child.lo)?;
                halves.push(ZoomHalf {
                    range: child,
                    date: Some(entry.date),
                    text: Some(entry.text),
                });
            } else {
                let summary = if child.hi <= total {
                    self.tree_get(child)?
                } else {
                    None
                };
                halves.push(ZoomHalf {
                    range: child,
                    date: None,
                    text: summary,
                });
            }
        }

        let rendered = halves
            .iter()
            .map(ZoomHalf::format_line)
            .collect::<Vec<_>>()
            .join("\n");

        Ok(ZoomView {
            range,
            total_entries: total,
            halves,
            rendered,
        })
    }

    /// Drops `range` and every summary block built from or after it at its level
    /// and ancestor levels so subsequent naps rebuild them. Never modifies `LOG.txt`.
    pub fn forget(&self, range: BlockRange) -> Result<ForgetOutcome, OptMemError> {
        if range.is_leaf() {
            return Err(OptMemError::InvalidRange(range.id_str()));
        }
        let _mu = self
            .inner
            .write_mu
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _flock = FileLock::acquire(&self.inner.dir)?;

        let total = repair_fixed_width(&self.log_path(), LOG_REC)?;
        let mut forgotten = Vec::new();
        let mut size = range.size();
        while size <= total {
            let path = self.tree_path(size);
            let existing = repair_fixed_width(&path, TREE_REC)?;
            let keep_slots = range.lo / size;
            if existing > keep_slots {
                for idx in keep_slots..existing {
                    forgotten.push(BlockRange {
                        lo: idx * size,
                        hi: (idx + 1) * size,
                    });
                }
                let file = open_no_follow(&path, true, true, false, false)?;
                file.set_len(keep_slots * (TREE_REC as u64))
                    .map_err(|source| OptMemError::Io {
                        path: path.clone(),
                        source,
                    })?;
                file.sync_all().map_err(|source| OptMemError::Io {
                    path: path.clone(),
                    source,
                })?;
            }
            let Some(next) = size.checked_mul(2) else {
                break;
            };
            size = next;
        }
        let generation = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(ForgetOutcome {
            forgotten,
            generation,
        })
    }

    /// Returns pending blocks that can be built now, smallest level first.
    pub fn pending_naps(&self, limit: Option<usize>) -> Result<Vec<BlockRange>, OptMemError> {
        let total = self.log_len()?;
        self.pending_for(total, limit)
    }

    pub fn pending_count(&self) -> Result<usize, OptMemError> {
        let total = self.log_len()?;
        self.pending_count_for(total)
    }

    /// True when `cover(T, wake_lines)` references at least one multi-entry block
    /// that does not yet have a summary in `TREE/`.
    pub fn cover_has_missing(&self) -> Result<bool, OptMemError> {
        let total = self.log_len()?;
        if total == 0 {
            return Ok(false);
        }
        for block in cover(total, self.inner.config.wake_lines) {
            if !block.is_leaf() && self.tree_get(block)?.is_none() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Builds the next [`NapTask`] in deterministic bottom-up order, if any.
    pub fn next_nap(&self) -> Result<Option<NapTask>, OptMemError> {
        let generation = self.generation();
        let total = self.log_len()?;
        let todo = self.pending_for(total, Some(1))?;
        let Some(range) = todo.into_iter().next() else {
            return Ok(None);
        };
        let remaining_after = self.pending_count_for(total)?.saturating_sub(1);
        let inputs = if range.size() <= RAW_MAX {
            self.log_slice(range.lo, range.hi)?
                .into_iter()
                .map(|entry| NapInput {
                    id: format!("#{}", entry.id),
                    date: Some(entry.date),
                    text: entry.text,
                })
                .collect()
        } else {
            let mut halves = Vec::with_capacity(2);
            for child in [range.left(), range.right()] {
                let Some(summary) = self.tree_get(child)? else {
                    return Err(OptMemError::CorruptRecord {
                        path: self.tree_path(child.size()),
                        detail: format!("missing child summary {} needed for {}", child, range),
                    });
                };
                halves.push(NapInput {
                    id: child.to_string(),
                    date: None,
                    text: summary,
                });
            }
            halves
        };

        Ok(Some(NapTask {
            range,
            generation,
            remaining_after,
            entry_chars: self.inner.config.entry_chars,
            inputs,
        }))
    }

    /// Commits a generated summary for `range` only if `generation` matches and
    /// all earlier slots at `range.size()` are already present.
    pub fn commit_nap(
        &self,
        expected_generation: u64,
        range: BlockRange,
        summary: &str,
    ) -> Result<NapCommit, OptMemError> {
        if range.is_leaf() {
            return Err(OptMemError::InvalidRange(range.id_str()));
        }
        let clean = validate_entry_text(summary, self.inner.config.entry_chars)?;

        let _mu = self
            .inner
            .write_mu
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _flock = FileLock::acquire(&self.inner.dir)?;

        let actual_gen = self.generation();
        if actual_gen != expected_generation {
            return Err(OptMemError::StaleGeneration {
                lo: range.lo,
                hi: range.hi_inclusive(),
                expected: expected_generation,
                actual: actual_gen,
            });
        }

        let total = repair_fixed_width(&self.log_path(), LOG_REC)?;
        if range.hi > total {
            return Err(OptMemError::OutOfBounds {
                lo: range.lo,
                hi: range.hi_inclusive(),
                total,
            });
        }

        let path = self.tree_path(range.size());
        let have = repair_fixed_width(&path, TREE_REC)?;
        let expected_slot = range.slot();
        if have != expected_slot {
            return Err(OptMemError::OutOfOrderCommit {
                lo: range.lo,
                hi: range.hi_inclusive(),
                expected_slot: have,
            });
        }

        let record = pad_record(&clean, TREE_REC)?;
        append_and_sync(&path, &record)?;
        let generation = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let remaining_naps = self.pending_count_for(total)?;

        Ok(NapCommit {
            range,
            generation,
            remaining_naps,
        })
    }

    pub fn stats(&self) -> Result<OptMemStats, OptMemError> {
        let log_path = self.log_path();
        let total_entries = record_count(&log_path, LOG_REC)?;
        let log_bytes = fs::metadata(&log_path).map(|m| m.len()).unwrap_or(0);
        let mut tree_bytes = 0u64;
        if let Ok(entries) = fs::read_dir(self.inner.dir.join("TREE")) {
            for entry in entries.flatten() {
                if let Ok(meta) = entry.metadata()
                    && meta.is_file()
                {
                    tree_bytes = tree_bytes.saturating_add(meta.len());
                }
            }
        }
        Ok(OptMemStats {
            total_entries,
            pending_naps: self.pending_count_for(total_entries)?,
            generation: self.generation(),
            log_bytes,
            tree_bytes,
        })
    }

    fn log_path(&self) -> PathBuf {
        self.inner.dir.join("LOG.txt")
    }

    fn tree_path(&self, size: u64) -> PathBuf {
        self.inner.dir.join("TREE").join(size.to_string())
    }

    fn tree_get(&self, range: BlockRange) -> Result<Option<String>, OptMemError> {
        if range.is_leaf() {
            return Ok(None);
        }
        let path = self.tree_path(range.size());
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => return Err(OptMemError::Symlink(path)),
            Ok(meta) if !meta.is_file() => return Err(OptMemError::NotAFile(path)),
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(OptMemError::Io { path, source }),
        }

        let offset = range.slot() * (TREE_REC as u64);
        let mut file = open_no_follow(&path, true, false, false, false)?;
        let len = file
            .metadata()
            .map_err(|source| OptMemError::Io {
                path: path.clone(),
                source,
            })?
            .len();
        if offset + (TREE_REC as u64) > len {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(offset))
            .map_err(|source| OptMemError::Io {
                path: path.clone(),
                source,
            })?;
        let mut buf = [0u8; TREE_REC];
        file.read_exact(&mut buf)
            .map_err(|source| OptMemError::Io {
                path: path.clone(),
                source,
            })?;
        let decoded = std::str::from_utf8(&buf).map_err(|err| OptMemError::CorruptRecord {
            path: path.clone(),
            detail: format!("invalid UTF-8 at {}: {err}", range),
        })?;
        let trimmed = decoded.trim_end();
        if trimmed.is_empty() {
            Ok(None)
        } else {
            Ok(Some(trimmed.to_owned()))
        }
    }

    fn pending_for(
        &self,
        total: u64,
        limit: Option<usize>,
    ) -> Result<Vec<BlockRange>, OptMemError> {
        let mut todo = Vec::new();
        let mut size = 2u64;
        while size <= total {
            let have = record_count(&self.tree_path(size), TREE_REC)?;
            let target = total / size;
            for slot in have..target {
                todo.push(BlockRange {
                    lo: slot * size,
                    hi: (slot + 1) * size,
                });
                if let Some(cap) = limit
                    && todo.len() >= cap
                {
                    return Ok(todo);
                }
            }
            let Some(next) = size.checked_mul(2) else {
                break;
            };
            size = next;
        }
        Ok(todo)
    }

    fn pending_count_for(&self, total: u64) -> Result<usize, OptMemError> {
        let mut count = 0usize;
        let mut size = 2u64;
        while size <= total {
            let have = record_count(&self.tree_path(size), TREE_REC)?;
            let target = total / size;
            if target > have {
                count = count.saturating_add((target - have) as usize);
            }
            let Some(next) = size.checked_mul(2) else {
                break;
            };
            size = next;
        }
        Ok(count)
    }
}

/// Validates that `text` is a single non-empty line within `max_bytes` UTF-8 bytes.
pub fn validate_entry_text(text: &str, max_bytes: usize) -> Result<String, OptMemError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(OptMemError::InvalidInput(
            "memory cannot be empty".to_owned(),
        ));
    }
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return Err(OptMemError::InvalidInput(
            "a memory must be a single line with no line breaks".to_owned(),
        ));
    }
    if trimmed.len() > max_bytes {
        return Err(OptMemError::EntryTooLong {
            bytes: trimmed.len(),
            limit: max_bytes,
        });
    }
    Ok(trimmed.to_owned())
}

fn pad_record(text: &str, rec_size: usize) -> Result<Vec<u8>, OptMemError> {
    let bytes = text.as_bytes();
    if bytes.len() > rec_size - 1 {
        return Err(OptMemError::EntryTooLong {
            bytes: bytes.len(),
            limit: rec_size - 1,
        });
    }
    let mut out = Vec::with_capacity(rec_size);
    out.extend_from_slice(bytes);
    out.resize(rec_size - 1, b' ');
    out.push(b'\n');
    Ok(out)
}

fn append_and_sync(path: &Path, bytes: &[u8]) -> Result<(), OptMemError> {
    let mut file = open_no_follow(path, false, true, true, true)?;
    file.write_all(bytes)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all())
        .map_err(|source| OptMemError::Io {
            path: path.to_path_buf(),
            source,
        })
}

fn record_count(path: &Path, rec_size: usize) -> Result<u64, OptMemError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(OptMemError::Symlink(path.to_path_buf())),
        Ok(meta) if !meta.is_file() => Err(OptMemError::NotAFile(path.to_path_buf())),
        Ok(meta) => Ok(meta.len() / (rec_size as u64)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(source) => Err(OptMemError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn parse_log_records(path: &Path, buf: &[u8]) -> Result<Vec<LogEntry>, OptMemError> {
    let mut out = Vec::with_capacity(buf.len() / LOG_REC);
    for chunk in buf.chunks_exact(LOG_REC) {
        let raw = std::str::from_utf8(chunk)
            .map_err(|err| OptMemError::CorruptRecord {
                path: path.to_path_buf(),
                detail: format!("invalid UTF-8 in LOG.txt: {err}"),
            })?
            .trim_end();
        let Some((head, rest)) = raw.split_once(' ') else {
            return Err(OptMemError::CorruptRecord {
                path: path.to_path_buf(),
                detail: format!("missing id separator in `{raw}`"),
            });
        };
        let Some(id_str) = head.strip_prefix('#') else {
            return Err(OptMemError::CorruptRecord {
                path: path.to_path_buf(),
                detail: format!("expected `#id`, got `{head}`"),
            });
        };
        let id: u64 = id_str.parse().map_err(|_| OptMemError::CorruptRecord {
            path: path.to_path_buf(),
            detail: format!("invalid id `{id_str}`"),
        })?;
        let Some((date, text)) = rest.split_once(' ') else {
            return Err(OptMemError::CorruptRecord {
                path: path.to_path_buf(),
                detail: format!("missing date separator in `{raw}`"),
            });
        };
        out.push(LogEntry {
            id,
            date: date.to_owned(),
            text: text.to_owned(),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn temp_store() -> (tempfile::TempDir, OptMemStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = OptMemStore::open_or_init(dir.path(), OptMemConfig::default()).unwrap();
        (dir, store)
    }

    #[test]
    fn note_enforces_single_line_and_utf8_byte_budget() {
        let (_dir, store) = temp_store();
        assert!(store.note("   ").is_err());
        assert!(store.note("line1\nline2").is_err());
        assert!(store.note(&"a".repeat(281)).is_err());
        // Multi-byte UTF-8: 94 * 3 = 282 > 280 bytes.
        assert!(store.note(&"界".repeat(94)).is_err());
        // 93 * 3 = 279 <= 280 bytes succeeds and preserves fixed-width alignment.
        let receipt = store.note(&"界".repeat(93)).unwrap();
        assert_eq!(receipt.id, 0);
        let entry = store.log_get(0).unwrap();
        assert_eq!(entry.text, "界".repeat(93));
    }

    #[test]
    fn nap_commit_wake_zoom_recall_and_forget_round_trip() {
        let (_dir, store) = temp_store();
        for i in 0..8 {
            store
                .note_with_date(
                    "2026-11-27",
                    &format!("fact #{i}: user prefers concise Rust"),
                )
                .unwrap();
        }
        assert_eq!(store.log_len().unwrap(), 8);
        assert_eq!(store.pending_count().unwrap(), 4 + 2 + 1);

        // Drain all 7 tree merges bottom-up.
        while let Some(task) = store.next_nap().unwrap() {
            let summary = format!("summary {}", task.range);
            store
                .commit_nap(task.generation, task.range, &summary)
                .unwrap();
        }
        assert_eq!(store.pending_count().unwrap(), 0);

        // Zoom root 0-7 opens into 0-3 and 4-7.
        let zoom = store
            .zoom(BlockRange::parse_tree_id("0-7").unwrap())
            .unwrap();
        assert_eq!(zoom.halves.len(), 2);
        assert_eq!(zoom.halves[0].range, BlockRange { lo: 0, hi: 4 });
        assert_eq!(zoom.halves[1].range, BlockRange { lo: 4, hi: 8 });

        // Case-insensitive regex recall finds raw entries.
        let recall = store.recall("PREFERS CONCISE", None).unwrap();
        assert_eq!(recall.total_hits, 8);
        assert!(!recall.truncated);

        // Stale generation commit is rejected after forget.
        let forgot = store
            .forget(BlockRange::parse_tree_id("0-1").unwrap())
            .unwrap();
        assert!(!forgot.forgotten.is_empty());
        let stale_err = store
            .commit_nap(
                forgot.generation - 1,
                BlockRange { lo: 0, hi: 2 },
                "stale summary",
            )
            .unwrap_err();
        assert!(matches!(stale_err, OptMemError::StaleGeneration { .. }));
        assert!(store.pending_count().unwrap() > 0);
        // Raw LOG.txt remains untouched.
        assert_eq!(store.log_len().unwrap(), 8);
    }

    #[test]
    fn wake_handles_large_logs_and_missing_summaries_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = OptMemConfig {
            wake_lines: 12,
            ..OptMemConfig::default()
        };
        let store = OptMemStore::open_or_init(dir.path(), cfg).unwrap();
        let items: Vec<(String, String)> = (0..100)
            .map(|i| ("2026-11-27".to_owned(), format!("memory {i}")))
            .collect();
        let refs: Vec<(&str, &str)> = items
            .iter()
            .map(|(d, t)| (d.as_str(), t.as_str()))
            .collect();
        store.import_entries(&refs).unwrap();

        assert!(matches!(
            store.wake(WakeMissing::Fail),
            Err(OptMemError::MissingSummary { .. })
        ));
        let expanded = store.wake(WakeMissing::ExpandToChildren).unwrap();
        assert!(expanded.lines.len() <= 24);
        assert!(expanded.truncated_uncompressed > 0);

        while let Some(task) = store.next_nap().unwrap() {
            store
                .commit_nap(task.generation, task.range, &format!("sum {}", task.range))
                .unwrap();
        }
        let wake = store.wake(WakeMissing::Fail).unwrap();
        assert!(wake.lines.len() <= 12);
        assert!(wake.missing_blocks.is_empty());
        assert_eq!(
            wake.lines.last().unwrap().range,
            BlockRange { lo: 99, hi: 100 }
        );
    }

    #[test]
    fn crash_tail_is_repaired_and_concurrent_notes_get_unique_ids() {
        let (dir, store) = temp_store();
        store.note("first").unwrap();
        // Simulate a partial record crash in LOG.txt.
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join("LOG.txt"))
            .unwrap();
        f.write_all(b"partial-unterminated").unwrap();
        drop(f);

        let handles: Vec<_> = (0..8)
            .map(|t| {
                let s = store.clone();
                thread::spawn(move || s.note(&format!("worker {t}")).unwrap().id)
            })
            .collect();
        let mut ids: Vec<u64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        ids.sort_unstable();
        assert_eq!(ids, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(store.log_len().unwrap(), 9);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_log_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere.txt");
        fs::write(&target, b"").unwrap();
        let mem_dir = dir.path().join("mem");
        fs::create_dir_all(&mem_dir).unwrap();
        std::os::unix::fs::symlink(&target, mem_dir.join("LOG.txt")).unwrap();
        assert!(matches!(
            OptMemStore::open_or_init(&mem_dir, OptMemConfig::default()),
            Err(OptMemError::Symlink(_))
        ));
    }
}
