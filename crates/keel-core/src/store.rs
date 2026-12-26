//! Session logs.
//!
//! A session is one append-only JSONL file: a header naming the route and the
//! workspace, then one record per canonical message. The log is the transcript;
//! the in-memory [`Session`](crate::Session) is a view rebuilt from it, so a
//! crash loses at most the turn in flight.
//!
//! Files live outside the repository, under the platform data directory, in a
//! directory derived from the project path. Nothing is written unless the caller
//! asks for a log.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind as IoErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use keel_llm_types::{CachePolicy, Content, Message, Usage};
use serde::{Deserialize, Serialize};

use crate::code_mode::{ScriptToolRecord, ToolMode};
use crate::compact::CompactionReason;
use crate::test_loop::TestStatus;
use crate::working_memory::{MemoryStats, ObservedFacts, WorkingMemory};

/// Bumped when a record changes shape. A file from a newer version is refused
/// rather than half-read.
///
/// Version 2 adds the `compaction` record and optional request-shaping fields
/// on the header. Version 3 adds the optional `working_memory` and `memory`
/// counters to that record. Version 4 adds the auxiliary `bash_cwd` record, so
/// a resumed session starts the one-shot `bash` tool in the directory the
/// previous run left. Version 5 adds the auxiliary `subagent` record summarizing
/// each completed child subagent run. Older files still load: missing fields
/// default to `None` and an absent `bash_cwd` starts at the workspace root, so
/// older logs resume as before. Version 6 records the selected tool mode and
/// adds auxiliary script-child audit records.
pub const LOG_VERSION: u32 = 6;

const HEADER_EXTENSION: &str = "jsonl";

/// Who the session talks to and where it runs. Written as the first line.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub version: u32,
    pub id: String,
    pub created_at: u64,
    pub provider: String,
    pub model: String,
    pub protocol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    /// Request-shaping config, recorded so resume sends the same request the
    /// live session did. Absent in version-1 files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    /// Cache policy recorded so a resumed session keeps an opt-out instead of
    /// silently returning to `Auto`. Absent in older files and treated as
    /// `Auto`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<CachePolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_mode: Option<ToolMode>,
}

impl SessionMeta {
    pub fn new(id: impl Into<String>, provider: &str, model: &str, protocol: &str) -> Self {
        Self {
            version: LOG_VERSION,
            id: id.into(),
            created_at: now(),
            provider: provider.to_owned(),
            model: model.to_owned(),
            protocol: protocol.to_owned(),
            workspace: None,
            system: None,
            max_output_tokens: None,
            temperature: None,
            cache: None,
            tool_mode: None,
        }
    }

    pub fn workspace(mut self, workspace: impl Into<String>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }

    pub fn system(mut self, system: Option<String>) -> Self {
        self.system = system;
        self
    }

    pub fn max_output_tokens(mut self, tokens: Option<u32>) -> Self {
        self.max_output_tokens = tokens;
        self
    }

    pub fn temperature(mut self, temperature: Option<f32>) -> Self {
        self.temperature = temperature;
        self
    }

    pub fn cache(mut self, cache: Option<CachePolicy>) -> Self {
        self.cache = cache;
        self
    }

    pub fn tool_mode(mut self, mode: ToolMode) -> Self {
        self.tool_mode = Some(mode);
        self
    }
}

/// The replacement view produced by one compaction.
///
/// The log stores `summary` and the full `messages` view. The summary message
/// is also the last element of `messages`; keeping it separately makes the
/// record readable without assuming that shape.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CompactionRecord {
    pub reason: CompactionReason,
    pub summary: Message,
    pub messages: Vec<Message>,
    /// Structured state for the next compaction and a resume. Absent in
    /// version-1 and version-2 records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_memory: Option<WorkingMemory>,
    /// Bounded counters for the rendered block. Absent in older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemoryStats>,
}

/// Summary of one completed child subagent execution persisted as an auxiliary
/// record in the parent session log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentLogRecord {
    pub id: String,
    pub agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub provider: String,
    pub model: String,
    pub stop: String,
    pub turns: usize,
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Record {
    Meta(SessionMeta),
    Message {
        at: u64,
        message: Message,
    },
    Compaction {
        at: u64,
        reason: CompactionReason,
        summary: Message,
        messages: Vec<Message>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        working_memory: Option<Box<WorkingMemory>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        memory: Option<MemoryStats>,
    },
    /// One visible-test update. It is an auxiliary record: resume ignores it
    /// for history, and readers that only need messages skip it.
    TestStatus {
        at: u64,
        status: TestStatus,
    },
    /// The directory the one-shot `bash` tool finished a call in. Auxiliary
    /// like `test_status`: it is not history, and the newest record wins.
    BashCwd {
        at: u64,
        cwd: String,
    },
    /// Summary of one completed child subagent execution. Auxiliary: ignored
    /// when rebuilding parent message history on resume.
    Subagent {
        at: u64,
        record: SubagentLogRecord,
    },
    WorkspacePaths {
        at: u64,
        files: Vec<String>,
    },
    Effect {
        at: u64,
        id: String,
        tool: String,
        pending: bool,
    },
    Result {
        at: u64,
        data: serde_json::Value,
    },
    ScriptTool {
        at: u64,
        record: ScriptToolRecord,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{path}: line {line}: {source}")]
    Json {
        path: PathBuf,
        line: usize,
        #[source]
        source: serde_json::Error,
    },
    #[error("{path}: the first line is not a session header")]
    MissingHeader { path: PathBuf },
    #[error("{path}: session version {version} is newer than {expected}")]
    Version {
        path: PathBuf,
        version: u32,
        expected: u32,
    },
    #[error("{path}: the session log must not be a symbolic link")]
    Symlink { path: PathBuf },
    #[error("{path}: the session log path is a {kind}, not a regular file")]
    NotAFile { path: PathBuf, kind: &'static str },
    #[error("no sessions in {0}")]
    Empty(PathBuf),
    #[error("the data directory is unknown; set KEEL_DATA_DIR")]
    NoDataDir,
}

fn io(path: &Path, source: std::io::Error) -> StoreError {
    StoreError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn not_a_file(path: &Path, metadata: &fs::Metadata) -> StoreError {
    let kind = if metadata.is_dir() {
        "directory"
    } else {
        "special file"
    };
    StoreError::NotAFile {
        path: path.to_path_buf(),
        kind,
    }
}

fn not_a_directory(path: &Path) -> StoreError {
    io(
        path,
        std::io::Error::new(
            IoErrorKind::InvalidInput,
            "the session log directory path is not a directory",
        ),
    )
}

/// Ensures `directory` exists, creating it with mode 0700 on Unix and
/// tightening pre-existing real directories to 0700. A symlinked directory is
/// followed without chmodding its target.
fn ensure_directory(directory: &Path) -> Result<(), StoreError> {
    if directory.as_os_str().is_empty() {
        return Ok(());
    }
    let metadata = match fs::symlink_metadata(directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == IoErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(directory)
                    .map_err(|error| io(directory, error))?;
                tighten_directory(directory)?;
                return Ok(());
            }
            #[cfg(not(unix))]
            {
                return fs::create_dir_all(directory).map_err(|error| io(directory, error));
            }
        }
        Err(error) => return Err(io(directory, error)),
    };

    if metadata.file_type().is_symlink() {
        let followed = fs::metadata(directory).map_err(|error| io(directory, error))?;
        if !followed.is_dir() {
            return Err(not_a_directory(directory));
        }
        return Ok(());
    }
    if !metadata.is_dir() {
        return Err(not_a_directory(directory));
    }
    #[cfg(unix)]
    tighten_directory(directory)?;
    Ok(())
}

/// Chmods an existing real directory through an `O_DIRECTORY | O_NOFOLLOW`
/// descriptor so a swapped symlink cannot redirect `fchmod`.
#[cfg(unix)]
fn tighten_directory(path: &Path) -> Result<(), StoreError> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut options = OpenOptions::new();
    options.read(true);
    options.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
    let directory = options.open(path).map_err(|error| io(path, error))?;
    let metadata = directory.metadata().map_err(|error| io(path, error))?;
    if metadata.permissions().mode() & 0o777 != 0o700 {
        directory
            .set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(|error| io(path, error))?;
    }
    Ok(())
}

/// Ensures a session log opened for writing has mode 0600 on Unix, failing
/// closed if permissions cannot be tightened.
#[cfg(unix)]
fn ensure_private_file(file: &File) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    if file.metadata()?.permissions().mode() & 0o777 != 0o600 {
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Opens a session log without following a symlink at `path`, refusing
/// non-regular files. Writers enforce mode 0600 before modifying the file.
fn open_no_follow(path: &Path, create: bool, append: bool, read: bool) -> Result<File, StoreError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(StoreError::Symlink {
                path: path.to_path_buf(),
            });
        }
        Ok(_) => {}
        Err(error) if create && error.kind() == IoErrorKind::NotFound => {}
        Err(error) => return Err(io(path, error)),
    }

    let mut options = OpenOptions::new();
    // Creation writes a header and must never append it to an existing log.
    // Opening/resuming is a separate path that validates the existing header.
    options.read(read).create_new(create);
    // Windows append handles are not guaranteed to permit truncation for
    // repair. The writable handle seeks under the cooperating writer lock.
    #[cfg(windows)]
    options.write(append);
    #[cfg(not(windows))]
    options.append(append);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        if create {
            options.mode(0o600);
        }
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        #[cfg(unix)]
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(StoreError::Symlink {
                path: path.to_path_buf(),
            });
        }
        Err(error) => return Err(io(path, error)),
    };
    let metadata = file.metadata().map_err(|error| io(path, error))?;
    if !metadata.is_file() {
        return Err(not_a_file(path, &metadata));
    }
    Ok(file)
}

/// Serialize cooperating appenders with recovery on this exact descriptor.
/// A separate file open after inspection could observe a different log.
fn with_write_lock<T>(
    file: &mut File,
    path: &Path,
    operation: impl FnOnce(&mut File) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    file.try_lock()
        .map_err(|error| io(path, std::io::Error::from(error)))?;
    let result = operation(file);
    let unlock = file.unlock().map_err(|error| io(path, error));
    result.and_then(|value| unlock.map(|()| value))
}

/// The file that holds one session.
pub fn path_for(directory: &Path, id: &str) -> PathBuf {
    directory.join(format!("{id}.{HEADER_EXTENSION}"))
}

/// An open log for appending. Failures are remembered rather than raised: a
/// turn should not fail because the disk is full, but the caller can report it.
#[derive(Debug)]
pub struct SessionLog {
    pending_effects: Mutex<std::collections::BTreeMap<String, String>>,
    path: PathBuf,
    file: Mutex<File>,
    failure: Mutex<Option<String>>,
    /// The newest `bash_cwd` record seen when the log was opened and the
    /// value each new record updates.
    bash_cwd: Mutex<Option<PathBuf>>,
    /// Child `script` facts observed after the latest compaction when the log
    /// was opened.
    pending_script_facts: ObservedFacts,
}

impl SessionLog {
    /// Creates a new log in `directory`, writing the header first.
    pub fn create(directory: &Path, meta: &SessionMeta) -> Result<Self, StoreError> {
        ensure_directory(directory)?;
        let path = directory.join(format!("{}.{HEADER_EXTENSION}", meta.id));
        let file = open_no_follow(&path, true, true, true)?;
        #[cfg(unix)]
        ensure_private_file(&file).map_err(|error| io(&path, error))?;
        let log = Self {
            path: path.clone(),
            file: Mutex::new(file),
            failure: Mutex::new(None),
            bash_cwd: Mutex::new(None),
            pending_effects: Mutex::default(),
            pending_script_facts: ObservedFacts::default(),
        };
        log.write(&Record::Meta(meta.clone()))?;
        Ok(log)
    }

    /// Opens an existing log for appending and returns what it holds.
    pub fn open(
        directory: &Path,
        id: &str,
    ) -> Result<(Self, SessionMeta, Vec<Message>), StoreError> {
        let (log, meta, messages, _) = Self::open_with_state(directory, id)?;
        Ok((log, meta, messages))
    }

    /// Opens an existing log for appending and returns its history plus the
    /// working memory from the latest compaction record, when there is one.
    pub fn open_with_state(
        directory: &Path,
        id: &str,
    ) -> Result<(Self, SessionMeta, Vec<Message>, Option<WorkingMemory>), StoreError> {
        let path = path_for(directory, id);
        let mut file = open_no_follow(&path, false, true, true)?;
        let stored = with_write_lock(&mut file, &path, |file| {
            let stored = read_state_from(&path, &*file)?;
            #[cfg(unix)]
            ensure_private_file(file).map_err(|error| io(&path, error))?;
            match stored.tail {
                LogTail::Complete => return Ok(stored),
                LogTail::MissingNewline => file
                    .seek(SeekFrom::End(0))
                    .and_then(|_| file.write_all(b"\n")),
                LogTail::TornAt(offset) => file.set_len(offset),
            }
            .and_then(|()| file.sync_data())
            .map_err(|error| io(&path, error))?;
            Ok(stored)
        })?;
        let log = Self {
            path,
            file: Mutex::new(file),
            failure: Mutex::new(None),
            bash_cwd: Mutex::new(stored.bash_cwd),
            pending_effects: Mutex::new(stored.pending_effects),
            pending_script_facts: stored.pending_script_facts,
        };
        Ok((log, stored.meta, stored.messages, stored.working_memory))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Directory beside this session log where child subagent logs are stored.
    ///
    /// Uses a `.subagents` suffix rather than `.jsonl`, so [`list`] never
    /// mistakes child transcripts for top-level sessions.
    pub fn subagent_dir(&self) -> PathBuf {
        self.path.with_extension("subagents")
    }

    /// The first write failure, if one happened. Appending keeps the session
    /// usable; the caller decides whether a failed log is fatal.
    pub fn failure(&self) -> Option<String> {
        self.lock_failure().clone()
    }

    pub fn append(&self, message: &Message) -> Result<(), StoreError> {
        self.write(&Record::Message {
            at: now(),
            message: message.clone(),
        })
    }

    /// Appends one compaction record. Earlier bytes are never rewritten.
    pub fn append_compaction(&self, record: &CompactionRecord) -> Result<(), StoreError> {
        self.write(&Record::Compaction {
            at: now(),
            reason: record.reason,
            summary: record.summary.clone(),
            messages: record.messages.clone(),
            working_memory: record.working_memory.clone().map(Box::new),
            memory: record.memory,
        })
    }

    /// Appends the latest visible-test status. Earlier bytes are unchanged.
    pub fn append_test_status(&self, status: &TestStatus) -> Result<(), StoreError> {
        self.write(&Record::TestStatus {
            at: now(),
            status: status.clone(),
        })
    }

    /// Appends one completed child subagent summary. Earlier bytes are unchanged.
    pub fn append_subagent(&self, record: &SubagentLogRecord) -> Result<(), StoreError> {
        self.write(&Record::Subagent {
            at: now(),
            record: record.clone(),
        })
    }

    /// The directory the next one-shot `bash` call should start in, restored
    /// from the newest `bash_cwd` record when the log was opened.
    pub fn bash_cwd(&self) -> Option<PathBuf> {
        self.lock_bash_cwd().clone()
    }

    /// Uncompacted child `script` facts reconstructed when the log was opened.
    pub fn pending_script_facts(&self) -> &ObservedFacts {
        &self.pending_script_facts
    }

    /// Appends one working-directory record and updates the in-memory value.
    /// Like a message, it is flushed before the call returns. Both the record
    /// and the cached value change under one lock, so two callers cannot leave
    /// the cache pointing at an older record.
    pub fn append_bash_cwd(&self, cwd: &Path) -> Result<(), StoreError> {
        let cwd = cwd.to_string_lossy().into_owned();
        let mut current = self.lock_bash_cwd();
        self.write(&Record::BashCwd {
            at: now(),
            cwd: cwd.clone(),
        })?;
        *current = Some(PathBuf::from(cwd));
        Ok(())
    }

    fn write(&self, record: &Record) -> Result<(), StoreError> {
        let mut line = serde_json::to_string(record).map_err(|source| StoreError::Json {
            path: self.path.clone(),
            line: 0,
            source,
        })?;
        line.push('\n');
        let mut file = self
            .file
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        with_write_lock(&mut file, &self.path, |file| {
            let previous_len = file
                .seek(SeekFrom::End(0))
                .map_err(|error| io(&self.path, error))?;
            // Another already-open writer may have died after its last
            // append was interrupted. Refuse to join a new record to those
            // bytes; reopening can inspect and repair the tail safely.
            if previous_len > 0 {
                let mut last = [0];
                file.seek(SeekFrom::End(-1))
                    .and_then(|_| file.read_exact(&mut last))
                    .map_err(|error| io(&self.path, error))?;
                if last[0] != b'\n' {
                    return Err(io(
                        &self.path,
                        std::io::Error::new(
                            IoErrorKind::InvalidData,
                            "the session log has an incomplete tail; reopen it before appending",
                        ),
                    ));
                }
            }
            if let Err(error) = file.write_all(line.as_bytes()) {
                // A failed append can still write a prefix. Keep it from
                // corrupting the next record if this writer remains open.
                file.set_len(previous_len)
                    .map_err(|error| io(&self.path, error))?;
                return Err(io(&self.path, error));
            }
            file.flush().map_err(|error| io(&self.path, error))
        })
    }

    fn lock_failure(&self) -> MutexGuard<'_, Option<String>> {
        self.failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_bash_cwd(&self) -> MutexGuard<'_, Option<PathBuf>> {
        self.bash_cwd
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn note_failure(&self, error: StoreError) {
        let mut failure = self.lock_failure();
        if failure.is_none() {
            *failure = Some(error.to_string());
        }
    }

    fn record(&self, message: &Message) {
        if let Err(error) = self.append(message) {
            self.note_failure(error);
        }
    }
}

impl crate::session::SessionSink for SessionLog {
    fn pending_effects(&self) -> std::collections::BTreeMap<String, String> {
        self.pending_effects
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    fn effect(&self, id: &str, tool: &str, pending: bool) {
        let mut effects = self
            .pending_effects
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if pending {
            effects.insert(id.into(), tool.into());
        } else {
            effects.remove(id);
        }
        if let Err(error) = self.write(&Record::Effect {
            at: now(),
            id: id.into(),
            tool: tool.into(),
            pending,
        }) {
            self.note_failure(error);
        }
    }
    fn result(&self, outcome: &crate::RunOutcome, mode: crate::ToolMode) {
        let data = serde_json::json!({
            "version":1,"tool_mode":mode,"turns":outcome.turns,
            "stop":outcome.stop.as_str(),"usage":outcome.usage,
            "compaction_usage":outcome.compaction_usage,"subagent_usage":outcome.subagent_usage,
            "progress":outcome.progress,
        });
        if let Err(error) = self.write(&Record::Result { at: now(), data }) {
            self.note_failure(error);
        }
    }

    fn transcript_path(&self) -> Option<&Path> {
        Some(self.path())
    }
    fn message(&self, message: &Message) {
        self.record(message);
    }

    fn compaction(&self, record: &CompactionRecord) {
        if let Err(error) = self.append_compaction(record) {
            self.note_failure(error);
        }
    }

    fn test_status(&self, status: &TestStatus) {
        if let Err(error) = self.append_test_status(status) {
            self.note_failure(error);
        }
    }

    fn subagent(&self, record: &SubagentLogRecord) {
        if let Err(error) = self.append_subagent(record) {
            self.note_failure(error);
        }
    }

    fn workspace_paths(&self, files: &[String]) {
        if let Err(error) = self.write(&Record::WorkspacePaths {
            at: now(),
            files: files.to_vec(),
        }) {
            self.note_failure(error);
        }
    }

    fn script_tool(&self, record: &ScriptToolRecord) {
        if let Err(error) = self.write(&Record::ScriptTool {
            at: now(),
            record: record.clone(),
        }) {
            self.note_failure(error);
        }
    }
}

/// The session log is the durable store behind the one-shot `bash` tool's
/// working directory. A failed append is remembered like any other log
/// failure; it never fails the command.
impl keel_tools::SessionState for SessionLog {
    fn bash_cwd(&self) -> Option<PathBuf> {
        SessionLog::bash_cwd(self)
    }

    fn set_bash_cwd(&self, cwd: &Path) {
        if let Err(error) = self.append_bash_cwd(cwd) {
            self.note_failure(error);
        }
    }
}

/// Reads a log without opening it for writing.
pub fn read(path: &Path) -> Result<(SessionMeta, Vec<Message>), StoreError> {
    let stored = read_state(path)?;
    Ok((stored.meta, stored.messages))
}

/// Look up the original tool result by call ID, including results before a
/// compaction. The path is the host-selected log for the current session.
pub fn read_tool_output(path: &Path, id: &str) -> Result<Option<String>, StoreError> {
    let file = open_no_follow(path, false, false, true)?;
    let mut output = None;
    for line in BufReader::new(file).lines() {
        let line = line.map_err(|error| io(path, error))?;
        if let Ok(Record::Message { message, .. }) = serde_json::from_str::<Record>(&line) {
            for part in message.parts {
                if let Content::ToolResult {
                    call_id,
                    output: result,
                    ..
                } = part.content
                {
                    if call_id.as_str() == id {
                        output = Some(result);
                    }
                }
            }
        }
    }
    Ok(output)
}

/// Reads a log and returns the working memory attached to its latest
/// compaction record, if that record has one.
pub fn read_with_state(
    path: &Path,
) -> Result<(SessionMeta, Vec<Message>, Option<WorkingMemory>), StoreError> {
    let stored = read_state(path)?;
    Ok((stored.meta, stored.messages, stored.working_memory))
}

/// Everything a log holds besides its raw lines.
struct StoredLog {
    pending_effects: std::collections::BTreeMap<String, String>,
    meta: SessionMeta,
    messages: Vec<Message>,
    working_memory: Option<WorkingMemory>,
    bash_cwd: Option<PathBuf>,
    pending_script_facts: ObservedFacts,
    tail: LogTail,
}

enum LogTail {
    Complete,
    MissingNewline,
    TornAt(u64),
}

fn read_state(path: &Path) -> Result<StoredLog, StoreError> {
    let file = open_no_follow(path, false, false, true)?;
    read_state_from(path, &file)
}

fn read_state_from(path: &Path, file: &File) -> Result<StoredLog, StoreError> {
    let mut reader = BufReader::new(file);
    let mut meta = None;
    let mut messages = Vec::new();
    let mut working_memory = None;
    let mut bash_cwd = None;
    let mut pending_effects = std::collections::BTreeMap::new();
    let mut pending_script_facts = ObservedFacts::default();
    let mut tail = LogTail::Complete;
    let mut bytes = Vec::new();
    let mut offset = 0u64;
    let mut line = 0usize;
    loop {
        bytes.clear();
        let count = reader
            .read_until(b'\n', &mut bytes)
            .map_err(|error| io(path, error))?;
        if count == 0 {
            break;
        }
        let line_start = offset;
        offset += count as u64;
        line += 1;
        let terminated = bytes.ends_with(b"\n");
        if !terminated {
            // If the record is already complete, add the delimiter on write
            // rather than losing useful data. Readers do not change the file.
            tail = LogTail::MissingNewline;
        }

        let text = match std::str::from_utf8(&bytes) {
            Ok(text) => text,
            Err(error)
                if meta.is_some()
                    && !terminated
                    && error.error_len().is_none()
                    && serde_json::from_slice::<Record>(&bytes[..error.valid_up_to()])
                        .is_err_and(|json| json.is_eof()) =>
            {
                // The process can die partway through a multibyte character.
                tail = LogTail::TornAt(line_start);
                break;
            }
            Err(error) => {
                return Err(io(
                    path,
                    std::io::Error::new(IoErrorKind::InvalidData, error),
                ));
            }
        };
        if text.trim().is_empty() {
            continue;
        }
        let record = match serde_json::from_str::<Record>(text) {
            Ok(record) => record,
            // Only incomplete JSON at un-delimited EOF is recoverable.
            // Invalid complete records and unknown schema stay untouched.
            Err(error) if meta.is_some() && !terminated && error.is_eof() => {
                tail = LogTail::TornAt(line_start);
                break;
            }
            Err(source) => {
                return Err(StoreError::Json {
                    path: path.to_path_buf(),
                    line,
                    source,
                });
            }
        };
        if meta.is_none() {
            let Record::Meta(header) = record else {
                return Err(StoreError::MissingHeader {
                    path: path.to_path_buf(),
                });
            };
            if header.version > LOG_VERSION {
                return Err(StoreError::Version {
                    path: path.to_path_buf(),
                    version: header.version,
                    expected: LOG_VERSION,
                });
            }
            meta = Some(header);
            continue;
        }

        match record {
            Record::Message { message, .. } => messages.push(message),
            // Compaction replaces the view; later records append to it.
            Record::Compaction {
                summary,
                messages: view,
                working_memory: memory,
                ..
            } => {
                messages = if view.is_empty() { vec![summary] } else { view };
                working_memory = memory.map(|memory| *memory);
                pending_script_facts.clear();
            }
            Record::TestStatus { status, .. } => {
                working_memory
                    .get_or_insert_with(WorkingMemory::default)
                    .merge_test_status(&status);
            }
            Record::Subagent { .. } | Record::Result { .. } => {}
            Record::Effect {
                id, tool, pending, ..
            } => {
                if pending {
                    pending_effects.insert(id, tool);
                } else {
                    pending_effects.remove(&id);
                }
            }
            Record::BashCwd { cwd, .. } => bash_cwd = Some(PathBuf::from(cwd)),
            Record::WorkspacePaths { files, .. } => pending_script_facts.merge(&ObservedFacts {
                files,
                commands: Vec::new(),
            }),
            Record::ScriptTool { record, .. } => {
                if !record.files.is_empty() || record.command.is_some() {
                    pending_script_facts.merge(&ObservedFacts {
                        files: record.files,
                        commands: record.command.into_iter().collect(),
                    });
                }
            }
            Record::Meta(_) => {
                return Err(StoreError::Json {
                    path: path.to_path_buf(),
                    line,
                    source: serde_json::Error::io(std::io::Error::other("a second session header")),
                });
            }
        }
    }

    Ok(StoredLog {
        pending_effects,
        meta: meta.ok_or_else(|| StoreError::MissingHeader {
            path: path.to_path_buf(),
        })?,
        messages,
        working_memory,
        bash_cwd,
        pending_script_facts,
        tail,
    })
}

/// One row of `keel sessions`.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionSummary {
    pub meta: SessionMeta,
    pub messages: usize,
}

impl SessionSummary {
    pub fn path(&self, directory: &Path) -> PathBuf {
        directory.join(format!("{}.{HEADER_EXTENSION}", self.meta.id))
    }
}

/// Every session in `directory`, oldest first, skipping files that do not parse
/// so one damaged log does not hide the rest.
pub fn list(directory: &Path) -> Result<Vec<SessionSummary>, StoreError> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io(directory, error)),
    };

    let mut summaries = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| io(directory, error))?;
        let path = entry.path();
        if path.extension().and_then(|extension| extension.to_str()) != Some(HEADER_EXTENSION) {
            continue;
        }
        let Ok((meta, messages)) = read(&path) else {
            continue;
        };
        summaries.push(SessionSummary {
            meta,
            messages: messages.len(),
        });
    }
    summaries.sort_by(|left, right| {
        (left.meta.created_at, &left.meta.id).cmp(&(right.meta.created_at, &right.meta.id))
    });
    Ok(summaries)
}

/// The most recent session in `directory`.
pub fn latest(directory: &Path) -> Result<SessionSummary, StoreError> {
    list(directory)?
        .pop()
        .ok_or_else(|| StoreError::Empty(directory.to_path_buf()))
}

/// A fresh, sortable id: seconds since the epoch plus four hex digits.
pub fn new_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    format!(
        "{:010}-{:04x}",
        now.as_secs(),
        (now.subsec_nanos() >> 8) & 0xffff
    )
}

/// `YYYY-MM-DD HH:MM:SSZ` for an epoch second. Session ids are opaque, so the
/// listing formats the seconds it already stores rather than pulling in a date
/// crate for one line of output.
pub fn timestamp(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let remainder = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}Z",
        remainder / 3600,
        (remainder % 3600) / 60,
        remainder % 60
    )
}

/// Howard Hinnant's `civil_from_days`: days since the epoch to a calendar date.
fn civil_from_days(days: i64) -> (i64, u64, u64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if month <= 2 { year + 1 } else { year },
        month as u64,
        day as u64,
    )
}

/// The platform data directory, overridable with `KEEL_DATA_DIR`.
pub fn data_dir() -> Option<PathBuf> {
    if let Some(directory) = std::env::var_os("KEEL_DATA_DIR") {
        return Some(PathBuf::from(directory));
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join("Library/Application Support/keel"))
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA").map(|appdata| PathBuf::from(appdata).join("keel"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
            })
            .map(|base| base.join("keel"))
    }
}

/// The session directory for one project. The path is canonicalized when it can
/// be, so a relative `-C` and an absolute one land in the same place.
pub fn project_dir(data_dir: &Path, project: &Path) -> PathBuf {
    let canonical = project
        .canonicalize()
        .unwrap_or_else(|_| project.to_path_buf());
    let text = canonical.to_string_lossy();
    let slug: String = text
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = slug.trim_matches('-');
    let tail = &trimmed[trimmed.len().saturating_sub(48)..];
    data_dir
        .join("sessions")
        .join(format!("{tail}-{:05x}", hash(text.as_bytes())))
}

fn hash(bytes: &[u8]) -> u32 {
    // FNV-1a: stable across runs and platforms, which the directory name needs.
    let mut value: u32 = 0x811c_9dc5;
    for byte in bytes {
        value ^= u32::from(*byte);
        value = value.wrapping_mul(0x0100_0193);
    }
    value & 0x000f_ffff
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_llm_types::{CachePolicy, Message, Part};

    fn meta(id: &str) -> SessionMeta {
        SessionMeta::new(id, "neuralwatt", "nw-small", "openai-chat")
    }

    #[test]
    fn a_log_round_trips_its_header_and_messages() {
        let directory = tempfile::tempdir().expect("temp dir");
        let log = SessionLog::create(directory.path(), &meta("0000000001-aa00")).expect("create");
        log.append(&Message::user("hello")).expect("append");
        log.append(&Message::assistant(vec![Part::text("hi")]))
            .expect("append");

        let (loaded, messages) = read(log.path()).expect("read");
        assert_eq!(loaded.id, "0000000001-aa00");
        assert_eq!(loaded.workspace, None);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].text(), "hello");
        assert_eq!(messages[1].text(), "hi");
        assert_eq!(log.failure(), None);
    }

    #[test]
    fn a_second_create_preserves_the_first_log_byte_for_byte() {
        let dir = tempfile::tempdir().unwrap();
        let header = meta("sa-001");
        let log = SessionLog::create(dir.path(), &header).unwrap();
        log.append(&Message::user("legacy history")).unwrap();
        let original = fs::read(log.path()).unwrap();
        let err = SessionLog::create(dir.path(), &header).expect_err("exclusive create");
        assert!(
            matches!(err, StoreError::Io { source, .. } if source.kind() == IoErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read(log.path()).unwrap(), original);
        assert_eq!(
            SessionLog::open_with_state(dir.path(), &header.id)
                .unwrap()
                .2
                .len(),
            1
        );
    }

    #[test]
    fn a_cache_policy_round_trips_in_the_header() {
        let directory = tempfile::tempdir().expect("temp dir");
        let header = meta("0000000009-cc00").cache(Some(CachePolicy::None));
        let log = SessionLog::create(directory.path(), &header).expect("create");
        log.append(&Message::user("hello")).expect("append");

        let (loaded, _) = read(log.path()).expect("read");
        assert_eq!(loaded.cache, Some(CachePolicy::None));
    }

    #[test]
    fn a_test_status_record_is_auxiliary_and_leaves_history_unchanged() {
        let directory = tempfile::tempdir().expect("temp dir");
        let log = SessionLog::create(directory.path(), &meta("0000000008-dd00")).expect("create");
        log.append(&Message::user("go")).expect("append");
        log.append_test_status(&TestStatus {
            runs: 1,
            last_command: Some("python -m pytest".to_owned()),
            last_outcome: Some(crate::test_loop::TestOutcome::Failed),
            unresolved: vec![],
            shell_exit: None,
            duration_ms: None,
            checked_revision: None,
            failing_tests: vec!["tests/test_app.py::test_value".to_owned()],
            excerpt: Some("assert 1 == 2".to_owned()),
        })
        .expect("append test status");
        log.append(&Message::user("after")).expect("append");

        let (_, messages) = read(log.path()).expect("read");
        assert_eq!(
            messages.iter().map(Message::text).collect::<Vec<_>>(),
            vec!["go", "after"]
        );
        let text = std::fs::read_to_string(log.path()).expect("read file");
        assert!(text.contains(r#""type":"test_status""#), "{text}");
        assert!(text.contains("tests/test_app.py::test_value"), "{text}");
    }

    #[test]
    fn a_bash_cwd_record_is_auxiliary_and_the_newest_one_wins() {
        let directory = tempfile::tempdir().expect("temp dir");
        let id = "0000000010-dd00";
        let log = SessionLog::create(directory.path(), &meta(id)).expect("create");
        log.append(&Message::user("go")).expect("append");
        log.append_bash_cwd(Path::new("/tmp/first"))
            .expect("record the first directory");
        log.append(&Message::user("after")).expect("append");
        log.append_bash_cwd(Path::new("/tmp/second"))
            .expect("record the second directory");

        let (_, messages) = read(log.path()).expect("read");
        assert_eq!(
            messages.iter().map(Message::text).collect::<Vec<_>>(),
            vec!["go", "after"]
        );

        let text = std::fs::read_to_string(log.path()).expect("read file");
        assert!(text.contains(r#""type":"bash_cwd""#), "{text}");
        assert!(
            text.contains("/tmp/first") && text.contains("/tmp/second"),
            "{text}"
        );

        let (reopened, _, _, _) =
            SessionLog::open_with_state(directory.path(), id).expect("reopen");
        assert_eq!(reopened.bash_cwd(), Some(PathBuf::from("/tmp/second")));
        assert_eq!(reopened.failure(), None);
    }

    #[test]
    fn a_log_without_a_bash_cwd_record_starts_with_no_directory() {
        let directory = tempfile::tempdir().expect("temp dir");
        let id = "0000000011-ee00";
        SessionLog::create(directory.path(), &meta(id))
            .expect("create")
            .append(&Message::user("go"))
            .expect("append");

        let (reopened, _, _, _) =
            SessionLog::open_with_state(directory.path(), id).expect("reopen");
        assert_eq!(reopened.bash_cwd(), None);
    }

    fn verify_torn_tail_reopens_then_appends(tail: &[u8]) {
        let directory = tempfile::tempdir().expect("temp dir");
        let id = "0000000002-bb00";
        let log = SessionLog::create(directory.path(), &meta(id)).expect("create");
        log.append(&Message::user("kept")).expect("append");
        let path = log.path().to_path_buf();
        drop(log);
        let before = fs::read(&path).unwrap();
        let damaged = [before.as_slice(), tail].concat();
        fs::write(&path, &damaged).unwrap();

        let (_, messages) = read(&path).expect("a torn tail doesn't hide the valid prefix");
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text(), "kept");
        assert_eq!(fs::read(&path).unwrap(), damaged, "read is non-mutating");

        let (writer, _, recovered) = SessionLog::open(directory.path(), id).expect("resume");
        assert_eq!(recovered, messages);
        assert_eq!(
            fs::read(&path).unwrap(),
            before,
            "repair leaves valid bytes intact"
        );
        writer.append(&Message::user("first after")).unwrap();
        writer.append(&Message::user("second after")).unwrap();
        drop(writer);

        let (_, _, recovered) = SessionLog::open(directory.path(), id).expect("resume again");
        let labels: Vec<_> = recovered.iter().map(Message::text).collect();
        assert_eq!(labels, ["kept", "first after", "second after"]);
    }

    #[test]
    fn a_torn_json_tail_is_repaired_before_reopen_appends() {
        verify_torn_tail_reopens_then_appends(br#"{"type":"message","at":1,"message":{"rol"#);
    }

    #[test]
    fn a_torn_utf8_tail_is_repaired_before_reopen_appends() {
        let record = serde_json::to_vec(&Record::Message {
            at: 1,
            message: Message::user("fixture \u{1f4d3}"),
        })
        .unwrap();
        let first_byte = record.iter().position(|byte| *byte >= 0x80).unwrap();
        verify_torn_tail_reopens_then_appends(&record[..first_byte + 2]);
    }

    #[test]
    fn locked_log_recovery_fails_without_waiting_or_changing_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let id = "busy-log";
        let log = SessionLog::create(directory.path(), &meta(id)).unwrap();
        log.append(&Message::user("kept")).unwrap();
        let path = log.path().to_path_buf();
        drop(log);
        let before = fs::read(&path).unwrap();
        let damaged = [before.as_slice(), b"{"].concat();
        fs::write(&path, &damaged).unwrap();

        let lock = open_no_follow(&path, false, true, true).unwrap();
        lock.try_lock().unwrap();
        let error = SessionLog::open(directory.path(), id).expect_err("busy log");
        assert!(
            matches!(error, StoreError::Io { source, .. } if source.kind() == IoErrorKind::WouldBlock)
        );
        // Windows may deny reads by other handles while the file is locked.
        lock.unlock().unwrap();
        assert_eq!(fs::read(&path).unwrap(), damaged);

        SessionLog::open(directory.path(), id).unwrap();
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn an_existing_writer_refuses_to_append_over_a_torn_tail() {
        let directory = tempfile::tempdir().unwrap();
        let id = "already-open-log";
        let log = SessionLog::create(directory.path(), &meta(id)).unwrap();
        log.append(&Message::user("kept")).unwrap();
        let before = fs::read(log.path()).unwrap();
        let damaged = [before.as_slice(), b"{"].concat();
        fs::write(log.path(), &damaged).unwrap();
        assert!(log.append(&Message::user("not yet")).is_err());
        assert_eq!(fs::read(log.path()).unwrap(), damaged);

        let _reopened = SessionLog::open(directory.path(), id).unwrap();
        log.append(&Message::user("after recovery")).unwrap();
        let (_, messages) = read(log.path()).unwrap();
        assert_eq!(
            messages.iter().map(Message::text).collect::<Vec<_>>(),
            ["kept", "after recovery"]
        );
    }

    #[test]
    fn complete_unterminated_record_is_preserved_before_reopen_appends() {
        let directory = tempfile::tempdir().unwrap();
        let id = "unterminated-record";
        let log = SessionLog::create(directory.path(), &meta(id)).unwrap();
        log.append(&Message::user("complete")).unwrap();
        let path = log.path().to_path_buf();
        drop(log);

        let bytes = fs::read(&path).unwrap();
        fs::write(&path, bytes.strip_suffix(b"\n").unwrap()).unwrap();
        let (writer, _, messages) = SessionLog::open(directory.path(), id).unwrap();
        assert_eq!(messages[0].text(), "complete");
        assert_eq!(
            fs::read(&path).unwrap(),
            bytes,
            "only the delimiter was restored"
        );
        writer.append(&Message::user("next")).unwrap();
        let (_, messages) = read(&path).unwrap();
        assert_eq!(
            messages.iter().map(Message::text).collect::<Vec<_>>(),
            ["complete", "next"]
        );
    }

    #[test]
    fn non_torn_corruption_never_truncates_the_log() {
        let directory = tempfile::tempdir().unwrap();
        let id = "non-torn-corruption";
        let log = SessionLog::create(directory.path(), &meta(id)).unwrap();
        log.append(&Message::user("kept")).unwrap();
        let path = log.path().to_path_buf();
        drop(log);
        let before = fs::read(&path).unwrap();
        let after = serde_json::to_vec(&Record::Message {
            at: 1,
            message: Message::user("valid data after corruption"),
        })
        .unwrap();
        let interior = [b"{\n".as_slice(), &after, b"\n"].concat();

        for tail in [
            interior.as_slice(),
            b"{\n",
            b"{ invalid",
            br#"{"type":"future_record"}"#,
            b"\xff",
        ] {
            let bytes = [before.as_slice(), tail].concat();
            fs::write(&path, &bytes).unwrap();
            assert!(SessionLog::open(directory.path(), id).is_err(), "{tail:?}");
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn future_versions_and_torn_headers_are_not_repaired_as_tails() {
        let directory = tempfile::tempdir().unwrap();
        let id = "future-or-header";
        let path = path_for(directory.path(), id);
        let mut future = meta(id);
        future.version = LOG_VERSION + 1;
        let header = serde_json::to_vec(&Record::Meta(future)).unwrap();
        let future_with_tail = [header.as_slice(), b"\n{"].concat();
        fs::write(&path, &future_with_tail).unwrap();
        assert!(matches!(
            SessionLog::open(directory.path(), id),
            Err(StoreError::Version { .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), future_with_tail);
        let torn_header = &header[..10];
        fs::write(&path, torn_header).unwrap();
        assert!(SessionLog::open(directory.path(), id).is_err());
        assert_eq!(fs::read(&path).unwrap(), torn_header);
    }

    #[test]
    fn corruption_before_the_last_line_is_reported() {
        let directory = tempfile::tempdir().expect("temp dir");
        let log = SessionLog::create(directory.path(), &meta("0000000003-cc00")).expect("create");
        log.append(&Message::user("first")).expect("append");
        log.append(&Message::user("second")).expect("append");

        let path = log.path();
        let text = fs::read_to_string(path).expect("read");
        let mut lines: Vec<&str> = text.lines().collect();
        lines[1] = "{ not json";
        fs::write(path, lines.join("\n") + "\n").expect("write");

        let error = read(path).expect_err("corruption is reported");
        assert!(error.to_string().contains("line 2"), "{error}");
    }

    #[test]
    fn list_orders_sessions_and_latest_picks_the_newest() {
        let directory = tempfile::tempdir().expect("temp dir");
        for (id, created_at) in [("0000000005-ee00", 5), ("0000000004-dd00", 4)] {
            let mut header = meta(id);
            header.created_at = created_at;
            let log = SessionLog::create(directory.path(), &header).expect("create");
            log.append(&Message::user("hi")).expect("append");
        }

        let sessions = list(directory.path()).expect("list");
        assert_eq!(
            sessions
                .iter()
                .map(|session| session.meta.id.as_str())
                .collect::<Vec<_>>(),
            ["0000000004-dd00", "0000000005-ee00"]
        );
        assert_eq!(sessions[0].messages, 1);
        assert_eq!(
            latest(directory.path()).expect("latest").meta.id,
            "0000000005-ee00"
        );
    }

    #[test]
    fn an_empty_directory_has_no_latest_session() {
        let directory = tempfile::tempdir().expect("temp dir");
        let error = latest(directory.path()).expect_err("nothing to resume");
        assert!(matches!(error, StoreError::Empty(_)), "{error}");
    }

    #[test]
    fn a_newer_log_version_is_refused() {
        let directory = tempfile::tempdir().expect("temp dir");
        let mut header = meta("0000000006-ff00");
        header.version = LOG_VERSION + 1;
        let log = SessionLog::create(directory.path(), &header).expect("create");
        log.append(&Message::user("hi")).expect("append");

        let error = read(log.path()).expect_err("a newer version is refused");
        assert!(error.to_string().contains("newer"), "{error}");
    }

    #[test]
    fn a_version_2_compaction_record_still_loads_without_working_memory() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("version2.jsonl");
        let header = "{\"type\":\"meta\",\"version\":2,\"id\":\"v2\",\"created_at\":1,\
                      \"provider\":\"test\",\"model\":\"gpt-4.1\",\"protocol\":\"openai-chat\"}\n";
        let summary = crate::compact::summary_message("handoff from version 2");
        let summary_json = serde_json::to_string(&summary).expect("summary");
        let line = format!(
            "{{\"type\":\"compaction\",\"at\":2,\"reason\":\"threshold\",\
             \"summary\":{summary_json},\"messages\":[{summary_json}]}}\n"
        );
        fs::write(&path, format!("{header}{line}")).expect("write");

        let (loaded, messages, memory) = read_with_state(&path).expect("a version-2 log loads");
        assert_eq!(loaded.version, 2);
        assert_eq!(messages.len(), 1);
        assert!(
            messages[0]
                .text()
                .starts_with(crate::compact::SUMMARY_PREFIX)
        );
        assert_eq!(
            memory, None,
            "a record without working memory resumes as it did before M12.8"
        );
    }

    #[test]
    fn a_version_1_log_still_loads() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("version1.jsonl");
        let header = "{\"type\":\"meta\",\"version\":1,\"id\":\"v1\",\"created_at\":1,\
                      \"provider\":\"test\",\"model\":\"gpt-4.1\",\"protocol\":\"openai-chat\"}\n";
        let message = serde_json::to_string(&Message::user("from the old log")).expect("message");
        let line = format!("{{\"type\":\"message\",\"at\":2,\"message\":{message}}}\n");
        fs::write(&path, format!("{header}{line}")).expect("write");

        let (loaded, messages) = read(&path).expect("a version-1 log loads");
        assert_eq!(loaded.version, 1);
        assert_eq!(loaded.max_output_tokens, None);
        assert_eq!(loaded.temperature, None);
        assert_eq!(loaded.cache, None);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].text(), "from the old log");
    }

    #[test]
    fn a_version_3_log_starts_without_a_bash_directory() {
        let directory = tempfile::tempdir().expect("temp dir");
        let id = "0000000012-ff00";
        let mut header = meta(id);
        header.version = 3;
        let log = SessionLog::create(directory.path(), &header).expect("create");
        log.append(&Message::user("before the bump"))
            .expect("append");

        let (reopened, loaded, messages, memory) =
            SessionLog::open_with_state(directory.path(), id).expect("reopen");
        assert_eq!(loaded.version, 3);
        assert_eq!(messages.len(), 1);
        assert_eq!(memory, None);
        assert_eq!(reopened.bash_cwd(), None);
    }

    #[test]
    fn a_compaction_record_replaces_the_view_and_later_messages_append() {
        let directory = tempfile::tempdir().expect("temp dir");
        let log = SessionLog::create(directory.path(), &meta("0000000007-aa00")).expect("create");
        log.append(&Message::user("old one")).expect("append");
        log.append(&Message::user("old two")).expect("append");

        let bytes_before = fs::read(log.path()).expect("read before");
        let summary = crate::compact::summary_message("handoff");
        let record = CompactionRecord {
            reason: CompactionReason::Threshold,
            summary: summary.clone(),
            messages: vec![Message::user("old two"), summary.clone()],
            working_memory: None,
            memory: None,
        };
        log.append_compaction(&record).expect("append compaction");
        log.append(&Message::user("after")).expect("append");

        let bytes_after = fs::read(log.path()).expect("read after");
        assert!(
            bytes_after.starts_with(&bytes_before),
            "the file only grew; earlier bytes are unchanged"
        );

        let (_, messages) = read(log.path()).expect("read");
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].text(), "old two");
        assert!(
            messages[1]
                .text()
                .starts_with(crate::compact::SUMMARY_PREFIX)
        );
        assert_eq!(messages[2].text(), "after");
        assert_eq!(log.failure(), None);
    }

    #[test]
    fn a_compaction_record_round_trips_working_memory_and_its_counters() {
        let directory = tempfile::tempdir().expect("temp dir");
        let log =
            SessionLog::create(directory.path(), &meta("0000000009-ab00")).expect("create log");
        log.append(&Message::user("start")).expect("append");
        let summary = crate::compact::summary_message("handoff");
        let memory = WorkingMemory {
            files: vec!["src/parser.rs".to_owned()],
            commands: Vec::new(),
            narrative: crate::working_memory::NarrativeMemory {
                goal: "fix the parser".to_owned(),
                ..crate::working_memory::NarrativeMemory::default()
            },
            test_status: None,
            compactions: 1,
        };
        let (_, stats) = memory.render_with_stats();
        log.append_compaction(&CompactionRecord {
            reason: CompactionReason::Threshold,
            summary: summary.clone(),
            messages: vec![summary],
            working_memory: Some(memory.clone()),
            memory: Some(stats),
        })
        .expect("append compaction");
        log.append(&Message::user("after")).expect("append");

        let (loaded_meta, messages, restored) = read_with_state(log.path()).expect("read state");
        assert_eq!(loaded_meta.version, LOG_VERSION);
        assert_eq!(messages.len(), 2);
        assert_eq!(restored, Some(memory));
        let raw = fs::read_to_string(log.path()).expect("read raw log");
        assert!(raw.contains(r#""working_memory""#), "{raw}");
        assert!(raw.contains(r#""memory_bytes":"#), "{raw}");
        assert!(raw.contains(r#""compactions_so_far":1"#), "{raw}");
    }

    #[test]
    fn the_latest_compaction_record_wins() {
        let directory = tempfile::tempdir().expect("temp dir");
        let log = SessionLog::create(directory.path(), &meta("0000000008-bb00")).expect("create");
        log.append(&Message::user("first")).expect("append");
        let first_summary = crate::compact::summary_message("first handoff");
        log.append_compaction(&CompactionRecord {
            reason: CompactionReason::Threshold,
            summary: first_summary.clone(),
            messages: vec![first_summary],
            working_memory: None,
            memory: None,
        })
        .expect("append");
        log.append(&Message::user("middle")).expect("append");
        let second_summary = crate::compact::summary_message("second handoff");
        log.append_compaction(&CompactionRecord {
            reason: CompactionReason::Overflow,
            summary: second_summary.clone(),
            messages: vec![Message::user("middle"), second_summary],
            working_memory: None,
            memory: None,
        })
        .expect("append");
        log.append(&Message::user("last")).expect("append");

        let (_, messages) = read(log.path()).expect("read");
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].text(), "middle");
        assert!(messages[1].text().contains("second handoff"));
        assert_eq!(messages[2].text(), "last");
    }

    #[test]
    fn timestamps_render_utc() {
        assert_eq!(timestamp(0), "1970-01-01 00:00:00Z");
        assert_eq!(timestamp(1_700_000_000), "2023-11-14 22:13:20Z");
        // Matches the `date` header NeuralWatt sent with that `created` value.
        assert_eq!(timestamp(1_795_022_254), "2026-11-18 17:17:34Z");
    }

    #[test]
    fn the_project_directory_is_stable_and_separates_projects() {
        let data = Path::new("/tmp/keel-data");
        let first = project_dir(data, Path::new("/tmp/one"));
        assert_eq!(first, project_dir(data, Path::new("/tmp/one")));
        assert_ne!(first, project_dir(data, Path::new("/tmp/two")));
        assert!(first.starts_with(data.join("sessions")));
        assert!(
            first
                .file_name()
                .and_then(|name| name.to_str())
                .expect("a name")
                .len()
                <= 48 + 6
        );
    }

    #[cfg(unix)]
    #[test]
    fn create_sets_0700_dir_and_0600_file_modes() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().expect("temp dir");
        let nested = root.path().join("sessions/project");
        let log = SessionLog::create(&nested, &meta("0000000013-aa00")).expect("create");
        let dir_mode = fs::metadata(&nested)
            .expect("dir metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_mode = fs::metadata(log.path())
            .expect("file metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);

        let existing = root.path().join("existing");
        fs::create_dir(&existing).expect("create existing");
        fs::set_permissions(&existing, fs::Permissions::from_mode(0o755)).expect("loosen dir");
        let log2 = SessionLog::create(&existing, &meta("0000000014-bb00")).expect("create");
        let existing_mode = fs::metadata(&existing)
            .expect("existing metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(existing_mode, 0o700);

        fs::set_permissions(log2.path(), fs::Permissions::from_mode(0o644)).expect("loosen file");
        let _reopened =
            SessionLog::open_with_state(&existing, "0000000014-bb00").expect("reopen tightens");
        let reopened_mode = fs::metadata(log2.path())
            .expect("reopened metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(reopened_mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn create_refuses_a_symlink_at_the_log_path() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("temp dir");
        let target = root.path().join("decoy.txt");
        fs::write(&target, "untouched").expect("write decoy");
        let link = path_for(root.path(), "0000000015-cc00");
        symlink(&target, &link).expect("create symlink");

        let error = SessionLog::create(root.path(), &meta("0000000015-cc00"))
            .expect_err("symlink log path must fail");
        assert!(matches!(error, StoreError::Symlink { .. }), "{error}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "untouched");
    }

    #[cfg(unix)]
    #[test]
    fn open_and_read_refuse_a_symlink_log() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("temp dir");
        let real = SessionLog::create(root.path(), &meta("real-session")).expect("create");
        real.append(&Message::user("hello")).expect("append");

        let link_path = path_for(root.path(), "linked-session");
        symlink(real.path(), &link_path).expect("symlink log");

        let read_err = read(&link_path).expect_err("read refuses symlink");
        assert!(matches!(read_err, StoreError::Symlink { .. }), "{read_err}");

        let open_err = SessionLog::open_with_state(root.path(), "linked-session")
            .expect_err("open refuses symlink");
        assert!(matches!(open_err, StoreError::Symlink { .. }), "{open_err}");

        let listed = list(root.path()).expect("list skips symlink");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].meta.id, "real-session");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_session_directory_is_followed_and_not_chmodded() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = tempfile::tempdir().expect("temp dir");
        let target = root.path().join("real");
        fs::create_dir(&target).expect("create real dir");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).expect("loosen target");
        let link = root.path().join("link");
        symlink(&target, &link).expect("symlink dir");

        let log = SessionLog::create(&link, &meta("0000000016-dd00")).expect("create via symlink");
        log.append(&Message::user("hello")).expect("append");

        let dir_mode = fs::metadata(&target)
            .expect("target dir metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            dir_mode, 0o755,
            "symlinked directory target is not chmodded"
        );
        let file_mode = fs::metadata(target.join("0000000016-dd00.jsonl"))
            .expect("file metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600);
    }
}
