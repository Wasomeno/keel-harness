//! Orchestrator-worker subagent runtime for `keel-core`.
//!
//! Each subagent runs as an isolated child [`Harness`](crate::Harness) behind
//! the `agent` tool, with strict non-escalation of tools, plan mode, OS sandbox,
//! permissions, deadlines, and cancellation.

pub mod catalog;
pub mod delivery;
pub(crate) mod sources;
pub mod spawn;
pub mod tool;
pub mod worktree;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use keel_llm_catalog::Catalog;
use keel_llm_route::{Client, RetryPolicy, Route};
use keel_llm_types::{CachePolicy, LlmEvent, Message, ReasoningEffort, StopReason, Usage};
use keel_tools::{PermissionGate, ToolContext, ToolLimits, ToolOutcome, ToolRegistry, Workspace};
use tokio::sync::{Semaphore, mpsc};

use crate::builder::{build_openai_codex_route, build_route};
use crate::code_mode::ToolMode;
use crate::hooks::HookConfig;
use crate::prompt::effective_system_prompt;
use crate::run::{Harness, RunEvent, RunStop};
use crate::session::Session;
use crate::skills::SkillCatalog;
use crate::store::{SessionLog, SessionMeta, SubagentLogRecord};
use crate::subagent::delivery::{EvidenceContract, FrozenEvidenceContract};
use crate::subagent::tool::AgentCallArgs;
use crate::subagent::worktree::{
    WorktreeHandle, WorktreeOutcome, create_worktree, finalize_worktree, remove_worktree,
};
use crate::working_memory::WorkingMemory;

pub use catalog::{SubagentCatalog, SubagentDefinition, SubagentSource, WorkspaceIsolation};
pub use spawn::{
    FRESH_AGENT_NAME, MAX_RESULT_CHARS, MAX_SPAWN_TASKS, SPAWN_TOOL_NAME, SpawnTask, SpawnTool,
};
pub use tool::{AGENT_TOOL_NAME, AgentTool};

tokio::task_local! {
    /// Carries the parent tool call id across `AgentTool::execute` without
    /// changing `keel_tools::ToolContext`.
    pub(crate) static PARENT_CALL_ID: String;
}

/// Hard ceiling on nesting depth so misconfiguration cannot cause runaway trees.
pub const MAX_SUBAGENT_DEPTH: usize = 3;
/// Default nesting depth: root (0) may spawn children (1); children cannot spawn grandchildren.
pub const DEFAULT_MAX_DEPTH: usize = 1;
/// Default concurrent subagents allowed across a session tree.
pub const DEFAULT_MAX_CONCURRENT: usize = 4;
/// Default retained subagent sessions per parent for `resume`.
pub const DEFAULT_MAX_SESSIONS: usize = 64;
/// Default per-subagent wall-clock timeout (always capped by parent `deadline`).
pub const DEFAULT_SUBAGENT_TIMEOUT: Duration = Duration::from_secs(600);
/// Default turn cap when a definition does not set `max_turns`.
const DEFAULT_CHILD_MAX_TURNS: usize = 24;
/// Hard ceiling for a single subagent invocation's `max_turns` parameter.
const MAX_CHILD_TURNS: usize = 64;

/// Configuration for enabling subagents on a [`Harness`].
#[derive(Clone, Debug)]
pub struct SubagentConfig {
    pub catalog: SubagentCatalog,
    /// Maximum nesting depth (`0` disables spawning; default `1`; clamped to `3`).
    pub max_depth: usize,
    /// Maximum subagents executing concurrently across the entire tree (default `4`).
    pub max_concurrent: usize,
    /// Maximum retained subagent sessions available for `resume` (default `64`).
    pub max_sessions: usize,
    /// Per-subagent timeout, always bounded by the parent's `ToolLimits::deadline`.
    pub default_timeout: Duration,
    /// Optional model catalog for resolving per-agent `model` overrides.
    pub model_catalog: Option<Arc<Catalog>>,
    /// Optional directory where child JSONL transcripts are persisted.
    pub log_dir: Option<PathBuf>,
    /// Optional base directory for `isolation: "worktree"` checkouts.
    pub worktree_dir: Option<PathBuf>,
    /// Whether `isolation: "worktree"` is permitted. Default `true`.
    pub allow_worktree: bool,
    /// Tool names stripped from every child subagent regardless of profile allowlist
    /// (for example `bot_note` and `bot_forget` on bot harnesses).
    pub excluded_tools: Vec<String>,
    /// Expose `spawn_subagents` (fresh, persona-less subagents for parallel
    /// work). Default `false`.
    pub fresh: bool,
    /// Allow the host to use deadlines and stall detection instead of profile
    /// round caps, including budgets supplied by the model on individual calls.
    pub unbounded_rounds: bool,
}

impl Default for SubagentConfig {
    fn default() -> Self {
        Self {
            catalog: SubagentCatalog::builtins(),
            max_depth: DEFAULT_MAX_DEPTH,
            max_concurrent: DEFAULT_MAX_CONCURRENT,
            max_sessions: DEFAULT_MAX_SESSIONS,
            default_timeout: DEFAULT_SUBAGENT_TIMEOUT,
            model_catalog: None,
            log_dir: None,
            worktree_dir: None,
            allow_worktree: true,
            excluded_tools: Vec::new(),
            fresh: false,
            unbounded_rounds: false,
        }
    }
}

impl SubagentConfig {
    pub fn new(catalog: SubagentCatalog) -> Self {
        Self {
            catalog,
            ..Self::default()
        }
    }

    pub fn without_round_limit(mut self) -> Self {
        self.unbounded_rounds = true;
        self
    }

    fn round_budget(&self, profile: Option<usize>, requested: Option<usize>) -> usize {
        if self.unbounded_rounds {
            return usize::MAX;
        }
        let ceiling = profile.unwrap_or(DEFAULT_CHILD_MAX_TURNS).clamp(1, MAX_CHILD_TURNS);
        requested.unwrap_or(ceiling).clamp(1, ceiling)
    }

    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth.min(MAX_SUBAGENT_DEPTH);
        self
    }

    pub fn with_max_concurrent(mut self, max_concurrent: usize) -> Self {
        self.max_concurrent = max_concurrent.max(1);
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.default_timeout = timeout;
        self
    }

    pub fn with_model_catalog(mut self, catalog: Arc<Catalog>) -> Self {
        self.model_catalog = Some(catalog);
        self
    }

    pub fn with_log_dir(mut self, dir: PathBuf) -> Self {
        self.log_dir = Some(dir);
        self
    }

    pub fn with_worktree_dir(mut self, dir: PathBuf) -> Self {
        self.worktree_dir = Some(dir);
        self
    }

    pub fn with_allow_worktree(mut self, allow: bool) -> Self {
        self.allow_worktree = allow;
        self
    }

    /// Expose `spawn_subagents` alongside (or, with an empty catalog,
    /// instead of) the catalog's `agent` tool.
    pub fn with_fresh(mut self, fresh: bool) -> Self {
        self.fresh = fresh;
        self
    }

    pub fn with_excluded_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.excluded_tools
            .extend(tools.into_iter().map(Into::into));
        self
    }
}

/// Admission and lifecycle events surfaced through
/// [`RunEvent::Subagent`].
#[derive(Clone, Debug)]
pub enum SubagentEvent {
    /// A fresh task was refused before launch; this is terminal and cannot be stopped or resumed.
    Rejected {
        id: String,
        parent_call_id: Option<String>,
        description: String,
        reason: String,
    },
    Started {
        id: String,
        parent_call_id: Option<String>,
        agent: String,
        description: String,
        depth: usize,
        model: String,
        read_only: bool,
        resumed: bool,
        worktree: Option<PathBuf>,
        worktree_branch: Option<String>,
    },
    TextDelta {
        id: String,
        agent: String,
        index: usize,
        delta: String,
    },
    ReasoningDelta {
        id: String,
        agent: String,
        index: usize,
        delta: String,
    },
    ToolStarted {
        id: String,
        agent: String,
        call_id: String,
        tool: String,
        summary: String,
        arguments: String,
    },
    ToolFinished {
        id: String,
        agent: String,
        call_id: String,
        tool: String,
        is_error: bool,
        /// Interrupting a mutating tool does not prove its effect was undone.
        effect_unknown: bool,
        output: String,
        duration_ms: Option<u64>,
    },
    TurnFinished {
        id: String,
        agent: String,
        turn: usize,
        stop: StopReason,
    },
    Finished {
        id: String,
        agent: String,
        model: String,
        stop: RunStop,
        turns: usize,
        usage: Usage,
        duration_ms: u64,
        worktree: Option<PathBuf>,
        worktree_branch: Option<String>,
    },
}

/// Snapshot of parent `Harness` settings synchronized before each run and on
/// plan-mode transitions so builder call order never affects child behavior.
#[derive(Clone, Debug)]
pub(crate) struct ParentSnapshot {
    pub route: Route,
    pub client: Client,
    pub retry: RetryPolicy,
    pub cache: CachePolicy,
    pub max_output_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub reasoning: Option<ReasoningEffort>,
    pub base_tools: Arc<ToolRegistry>,
    pub configured_tool_names: Vec<String>,
    pub permissions: PermissionGate,
    pub workspace: Workspace,
    pub limits: ToolLimits,
    pub skills: SkillCatalog,
    pub hooks: HookConfig,
    pub hook_session_id: String,
    pub sandbox: bool,
    pub plan_mode: bool,
    pub tool_mode: ToolMode,
}

#[derive(Clone, Debug)]
struct StoredSubagent {
    agent_name: String,
    route: Route,
    system: Option<String>,
    history: Vec<Message>,
    working_memory: Option<WorkingMemory>,
    pending_script_facts: crate::working_memory::ObservedFacts,
    worktree: Option<WorktreeHandle>,
    in_use: bool,
    order: u64,
}

/// Shared tree-wide state across root and any nested subagent depths.
#[derive(Debug)]
struct TreeShared {
    semaphore: Arc<Semaphore>,
    shared_write_lock: Arc<tokio::sync::Mutex<()>>,
    event_tx: mpsc::UnboundedSender<SubagentEvent>,
    accumulated_usage: Mutex<Usage>,
    completed_records: Mutex<Vec<SubagentLogRecord>>,
    sessions: Mutex<BTreeMap<String, StoredSubagent>>,
    next_seq: AtomicU64,
    active_worktrees: Mutex<BTreeMap<String, WorktreeHandle>>,
    /// Running subagents' cancellation tokens, so one can be stopped alone.
    cancels: Mutex<BTreeMap<String, tokio_util::sync::CancellationToken>>,
}

/// Stops one running subagent by id, leaving its siblings and the parent
/// running. Stopping the parent run still stops every subagent (their tokens
/// are children of the run's).
#[derive(Clone, Debug)]
pub struct SubagentStopper {
    shared: Arc<TreeShared>,
}

impl SubagentStopper {
    /// `true` when `id` was running and is now cancelled.
    pub fn stop(&self, id: &str) -> bool {
        let token = self
            .shared
            .cancels
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(id)
            .cloned();
        token.map(|t| t.cancel()).is_some()
    }

    /// Ids of the subagents running now.
    pub fn running(&self) -> Vec<String> {
        self.shared
            .cancels
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .keys()
            .cloned()
            .collect()
    }
}

/// Keeps a subagent's token in [`TreeShared::cancels`] while it runs.
struct CancelEntry {
    shared: Arc<TreeShared>,
    id: String,
}

impl Drop for CancelEntry {
    fn drop(&mut self) {
        self.shared
            .cancels
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.id);
    }
}

impl Drop for TreeShared {
    fn drop(&mut self) {
        // Any worktree still marked active (e.g., abandoned on drop/panic) is
        // cleaned up if it has no changes; dirty retained worktrees are left
        // alone for the user/parent to inspect.
        let handles: Vec<WorktreeHandle> = self
            .active_worktrees
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect();
        for handle in handles {
            let _ = finalize_worktree(&handle);
        }
    }
}

/// Runtime attached to a [`Harness`] that owns subagent execution, concurrency,
/// usage accounting, event forwarding, and resumable child sessions.
#[derive(Debug)]
pub(crate) struct SubagentRuntime {
    config: SubagentConfig,
    depth: usize,
    snapshot: RwLock<Option<ParentSnapshot>>,
    shared: Arc<TreeShared>,
}

impl SubagentRuntime {
    pub(crate) fn new_root(
        mut config: SubagentConfig,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<SubagentEvent>) {
        config.max_depth = config.max_depth.min(MAX_SUBAGENT_DEPTH);
        config.max_concurrent = config.max_concurrent.max(1);
        config.max_sessions = config.max_sessions.max(1);

        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let shared = Arc::new(TreeShared {
            semaphore: Arc::new(Semaphore::new(config.max_concurrent)),
            shared_write_lock: Arc::new(tokio::sync::Mutex::new(())),
            event_tx,
            accumulated_usage: Mutex::new(Usage::default()),
            completed_records: Mutex::new(Vec::new()),
            sessions: Mutex::new(BTreeMap::new()),
            next_seq: AtomicU64::new(1),
            active_worktrees: Mutex::new(BTreeMap::new()),
            cancels: Mutex::new(BTreeMap::new()),
        });
        let runtime = Arc::new(Self {
            config,
            depth: 0,
            snapshot: RwLock::new(None),
            shared,
        });
        (runtime, event_rx)
    }

    fn child_runtime(&self) -> Arc<Self> {
        Arc::new(Self {
            config: self.config.clone(),
            depth: self.depth + 1,
            snapshot: RwLock::new(None),
            shared: Arc::clone(&self.shared),
        })
    }

    pub(crate) fn depth(&self) -> usize {
        self.depth
    }

    pub(crate) fn can_spawn(&self) -> bool {
        self.depth < self.config.max_depth
    }

    /// Whether `spawn_subagents` is exposed.
    pub(crate) fn fresh_enabled(&self) -> bool {
        self.config.fresh
    }

    pub(crate) fn stopper(&self) -> SubagentStopper {
        SubagentStopper {
            shared: Arc::clone(&self.shared),
        }
    }

    pub(crate) fn catalog(&self) -> &SubagentCatalog {
        &self.config.catalog
    }

    pub(crate) fn sync_parent(&self, snapshot: ParentSnapshot) {
        *self
            .snapshot
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(snapshot);
    }

    pub(crate) fn take_usage(&self) -> Usage {
        let mut guard = self
            .shared
            .accumulated_usage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *guard)
    }

    pub(crate) fn restore_usage(&self, usage: Usage) {
        let mut guard = self
            .shared
            .accumulated_usage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard += usage;
    }

    pub(crate) fn take_records(&self) -> Vec<SubagentLogRecord> {
        let mut guard = self
            .shared
            .completed_records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *guard)
    }

    fn emit(&self, event: SubagentEvent) {
        let _ = self.shared.event_tx.send(event);
    }

    fn add_usage(&self, usage: Usage) {
        let mut guard = self
            .shared
            .accumulated_usage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard += usage;
    }

    fn push_record(&self, record: SubagentLogRecord) {
        let mut guard = self
            .shared
            .completed_records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.push(record);
    }

    /// An opaque identity that stays distinct across parent turns, processes
    /// and restarts. Retained children keep their original (including legacy)
    /// ids. An entropy failure must reject a launch, never reuse a counter.
    fn new_child_id() -> Result<String, &'static str> {
        use ring::rand::{SecureRandom, SystemRandom};
        let mut bytes = [0_u8; 16];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| "could not allocate a unique subagent id")?;
        Ok(format!("sa-{:032x}", u128::from_be_bytes(bytes)))
    }

    pub(crate) async fn execute_call(
        self: &Arc<Self>,
        args: AgentCallArgs,
        context: &ToolContext,
    ) -> ToolOutcome {
        self.execute_call_with_attempt(args, context, None, None)
            .await
    }

    async fn execute_call_with_attempt(
        self: &Arc<Self>,
        args: AgentCallArgs,
        context: &ToolContext,
        attempt: Option<&mut spawn::FreshAttempt<'_>>,
        contract: Option<EvidenceContract>,
    ) -> ToolOutcome {
        if !self.can_spawn() {
            return ToolOutcome::error(format!(
                "subagent nesting limit reached (depth {}, max_depth {}); \
                 complete the work directly instead of delegating further",
                self.depth, self.config.max_depth
            ));
        }

        let Some(parent) = self
            .snapshot
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        else {
            return ToolOutcome::error("subagent runtime has no parent snapshot");
        };

        let resumed_state = if let Some(resume_id) = args
            .resume
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match self.checkout_session(resume_id, &parent) {
                Ok(state) => Some((resume_id.to_owned(), state)),
                Err(message) => return ToolOutcome::error(message),
            }
        } else {
            None
        };

        let agent_name = args
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| resumed_state.as_ref().map(|(_, s)| s.agent_name.clone()))
            .unwrap_or_else(|| "general".to_owned());

        let fresh = args.fresh.is_some();
        let Some(definition) = args
            .fresh
            .clone()
            .or_else(|| self.config.catalog.get(&agent_name).cloned())
        else {
            if let Some((id, state)) = resumed_state {
                self.return_session(id, state);
            }
            return ToolOutcome::error(format!(
                "unknown subagent `{agent_name}`; available subagents: {}",
                self.config.catalog.available_list(parent.plan_mode)
            ));
        };

        // Strict non-escalation: plan mode parent may only run read-only subagents.
        if parent.plan_mode && !definition.read_only {
            if let Some((id, state)) = resumed_state {
                self.return_session(id, state);
            }
            return ToolOutcome::error(format!(
                "plan mode: subagent `{}` is read-write and cannot run while plan mode is active; \
                 use a read-only subagent ({}) or turn plan mode off first",
                definition.name,
                self.config.catalog.available_list(true)
            ));
        }

        let requested_isolation = match args.isolation.as_deref() {
            Some(raw) => WorkspaceIsolation::parse(raw).unwrap_or(WorkspaceIsolation::Shared),
            None => definition.isolation,
        };
        if requested_isolation == WorkspaceIsolation::Worktree && !self.config.allow_worktree {
            if let Some((id, state)) = resumed_state {
                self.return_session(id, state);
            }
            return ToolOutcome::error(
                "isolation `worktree` is disabled by this host configuration; use `shared` instead",
            );
        }
        if requested_isolation == WorkspaceIsolation::Worktree && definition.read_only {
            // Read-only subagents never mutate files, so worktree isolation is unnecessary.
        }
        let use_worktree =
            requested_isolation == WorkspaceIsolation::Worktree && !definition.read_only;

        let subagent_id = match (&resumed_state, attempt.as_ref()) {
            (Some((id, _)), _) => id.clone(),
            (None, Some(attempt)) => attempt.id.clone(),
            (None, None) => match Self::new_child_id() {
                Ok(id) => id,
                Err(reason) => return ToolOutcome::error(reason),
            },
        };
        let is_resumed = resumed_state.is_some();

        // Resolve route (either retained from resumed session, or resolved from definition/parent).
        let child_route = match &resumed_state {
            Some((_, state)) => state.route.clone(),
            None => match self.resolve_route(&definition, &parent) {
                Ok(route) => route,
                Err(message) => return ToolOutcome::error(message),
            },
        };

        // A changed model must be able to honor this child's effort before
        // taking a slot, creating a worktree, or sending a provider request.
        if fresh {
            if let Err(reason) = spawn::validate_effort(
                self.config.model_catalog.as_deref(),
                child_route.provider.as_str(),
                child_route.model.as_str(),
                definition.reasoning,
                definition
                    .model
                    .is_some()
                    .then_some(parent.reasoning)
                    .flatten(),
            ) {
                return ToolOutcome::error(reason);
            }
        }

        // Compute effective deadline: never exceeds parent's deadline.
        let now = Instant::now();
        let local_deadline = now.checked_add(self.config.default_timeout);
        let child_deadline = match (parent.limits.deadline, local_deadline) {
            (Some(p), Some(l)) => Some(p.min(l)),
            (Some(p), None) => Some(p),
            (None, Some(l)) => Some(l),
            (None, None) => None,
        };
        let child_deadline = if contract.is_some() {
            child_deadline
                .into_iter()
                .chain(context.limits.deadline)
                .min()
        } else {
            child_deadline
        };
        if child_deadline.is_some_and(|d| Instant::now() >= d) {
            if let Some((id, state)) = resumed_state {
                self.return_session(id, state);
            }
            return ToolOutcome::error(
                "subagent could not start: the task wall-clock deadline has already passed",
            );
        }

        if contract.is_some() && !parent.hooks.is_empty() {
            return ToolOutcome::error(
                "exact-source evidence is unavailable with host hooks configured",
            );
        }
        // Run SubagentStart hook before acquiring resources or spawning.
        let child_cancel = context.cancel.child_token();
        self.shared
            .cancels
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(subagent_id.clone(), child_cancel.clone());
        let _cancel_entry = CancelEntry {
            shared: Arc::clone(&self.shared),
            id: subagent_id.clone(),
        };
        // Charge hooks and resource queues to the original child deadline. Nothing
        // below this admission gate may create a worktree or launch a child for
        // a request that already expired while waiting.
        let admission = async {
            let hook_extra = parent
                .hooks
                .subagent_start(
                    &parent.hook_session_id,
                    parent.workspace.root(),
                    &subagent_id,
                    &definition.name,
                    &child_cancel,
                )
                .await?;
            let permit = Arc::clone(&self.shared.semaphore)
                .acquire_owned()
                .await
                .map_err(|_| "subagent concurrency pool is closed".to_owned())?;
            // Named workers sharing a workspace keep the existing write lock.
            let write_guard = if !definition.read_only && !use_worktree && !fresh {
                Some(
                    Arc::clone(&self.shared.shared_write_lock)
                        .lock_owned()
                        .await,
                )
            } else {
                None
            };
            Ok((hook_extra, permit, write_guard))
        };
        let deadline_elapsed = async {
            if let Some(deadline) = child_deadline {
                tokio::time::sleep_until(deadline.into()).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let expired =
            || "subagent could not start: wall-clock deadline expired during admission".to_owned();
        let admitted = tokio::select! {
            biased;
            () = child_cancel.cancelled() => Err("cancelled before subagent started".to_owned()),
            () = deadline_elapsed => Err(expired()),
            result = admission => result.and_then(|resources| {
                // Monotonic check also covers an immediately ready permit on
                // the timer boundary (before Tokio services the timer).
                if child_deadline.is_some_and(|d| Instant::now() >= d) {
                    Err(expired())
                } else {
                    Ok(resources)
                }
            }),
        };
        let (hook_extra, _permit, _write_guard) = match admitted {
            Ok(resources) => resources,
            Err(message) => {
                if let Some((id, state)) = resumed_state {
                    self.return_session(id, state);
                }
                return ToolOutcome::error(message);
            }
        };

        // Set up workspace (shared or isolated git worktree).
        let (child_workspace, mut active_worktree) = if let Some(existing_wt) =
            resumed_state.as_ref().and_then(|(_, s)| s.worktree.clone())
        {
            match Workspace::open(&existing_wt.path) {
                Ok(ws) => (ws, Some(existing_wt)),
                Err(error) => {
                    if let Some((id, state)) = resumed_state {
                        self.return_session(id, state);
                    }
                    return ToolOutcome::error(format!(
                        "could not reopen retained worktree `{}`: {error}",
                        existing_wt.path.display()
                    ));
                }
            }
        } else if use_worktree {
            let root = parent.workspace.root().to_path_buf();
            let base = self.config.worktree_dir.clone();
            let id_clone = subagent_id.clone();
            let created = tokio::task::spawn_blocking(move || {
                create_worktree(&root, base.as_deref(), &id_clone)
            })
            .await;
            let handle = match created {
                Ok(Ok(handle)) => handle,
                Ok(Err(message)) => {
                    if let Some((id, state)) = resumed_state {
                        self.return_session(id, state);
                    }
                    return ToolOutcome::error(message);
                }
                Err(error) => {
                    if let Some((id, state)) = resumed_state {
                        self.return_session(id, state);
                    }
                    return ToolOutcome::error(format!("worktree setup task failed: {error}"));
                }
            };
            let ws = match Workspace::open(&handle.path) {
                Ok(ws) => ws,
                Err(error) => {
                    remove_worktree(&handle);
                    if let Some((id, state)) = resumed_state {
                        self.return_session(id, state);
                    }
                    return ToolOutcome::error(format!(
                        "could not open created worktree `{}`: {error}",
                        handle.path.display()
                    ));
                }
            };
            self.shared
                .active_worktrees
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(subagent_id.clone(), handle.clone());
            (ws, Some(handle))
        } else {
            (parent.workspace.clone(), None)
        };

        let child_plan_mode = parent.plan_mode || definition.read_only;
        let mut child_tools = self.build_child_tools(&definition, &parent, child_plan_mode);
        // Host-originated verification reads only exist on this opt-in path. Respect the
        // actual child registry and the parent's gate. Hooks may rewrite/veto reads;
        // until the verifier supports those semantics, do not read a byte when present.
        let delivery = if let Some(contract) = contract {
            let Some(native) = child_tools
                .get("read")
                .filter(|r| r.read_only() && r.bounded_read_compatible())
            else {
                return ToolOutcome::error(
                    "exact-source evidence requires an allowed native read implementation",
                );
            };
            if parent
                .limits
                .max_output_bytes
                .min(context.limits.max_output_bytes)
                < spawn::MAX_RESULT_CHARS + 512
            {
                return ToolOutcome::error(
                    "output limit is too small to deliver a complete exact-source receipt",
                );
            }
            let root = child_workspace.clone();
            let plan = contract.clone();
            let io_cancel = child_cancel.child_token();
            let _stop_io_on_exit = io_cancel.clone().drop_guard();
            let freeze = async {
                authorize_evidence_reads(&contract, &parent.permissions, &child_cancel).await?;
                tokio::task::spawn_blocking(move || {
                    FrozenEvidenceContract::freeze_with_cancel(&root, &plan, &io_cancel)
                })
                .await
                .map_err(|_| "could not capture source evidence".to_owned())?
            };
            let frozen = match within_delivery_budget(&child_cancel, child_deadline, freeze).await {
                Ok(Ok(frozen)) => Arc::new(frozen),
                Ok(Err(reason)) => return ToolOutcome::error(reason),
                Err(stop) => {
                    return ToolOutcome::error(format!(
                        "exact-source capture stopped: {}",
                        stop.as_str()
                    ));
                }
            };
            child_tools = ToolRegistry::new();
            child_tools.register(spawn::EvidenceRead {
                source: Arc::clone(&frozen),
                native,
            });
            Some((contract, frozen))
        } else {
            None
        };
        let child_tools = Arc::new(child_tools);
        let child_tool_mode = if delivery.is_some() {
            ToolMode::Direct
        } else {
            parent.tool_mode
        };

        // Build or restore child Session + optional JSONL SessionLog.
        let mut child_session = Session::new(child_route.clone(), parent.client.clone())
            .with_cache(parent.cache.clone())
            .with_retry(parent.retry.clone());
        if let Some(max_out) = parent.max_output_tokens {
            child_session = child_session.with_max_output_tokens(max_out);
        }
        if let Some(temp) = parent.temperature {
            child_session = child_session.with_temperature(temp);
        }
        if let Some(effort) = definition.reasoning.or(parent.reasoning) {
            child_session = child_session.with_reasoning(effort);
        }

        let mut child_log_path: Option<PathBuf> = None;
        let child_log: Option<Arc<SessionLog>> = if let Some((_, ref prev)) = resumed_state {
            child_session.system = prev.system.clone();
            child_session.history = prev.history.clone();
            if let Some(mem) = &prev.working_memory {
                child_session.restore_working_memory(mem.clone());
            }
            child_session.restore_script_facts(prev.pending_script_facts.clone());
            if let Some(log_dir) = &self.config.log_dir {
                match SessionLog::open_with_state(log_dir, &subagent_id) {
                    Ok((log, _, _, _)) => {
                        child_log_path = Some(log.path().to_path_buf());
                        Some(Arc::new(log))
                    }
                    Err(_) => None,
                }
            } else {
                None
            }
        } else {
            let mut system = build_child_system_prompt(&definition, &parent.skills);
            if let Some((_, frozen)) = &delivery {
                system.push_str("\n\n");
                system.push_str(&frozen.worker_instructions());
            }
            if let Some(extra) = hook_extra.as_deref() {
                system = effective_system_prompt(Some(&system), Some(extra)).unwrap_or(system);
            }
            child_session.system = Some(system.clone());
            if let Some(log_dir) = &self.config.log_dir {
                let meta = SessionMeta::new(
                    subagent_id.clone(),
                    child_route.provider.as_str(),
                    child_route.model.as_str(),
                    &child_route.protocol_id().to_string(),
                )
                .workspace(child_workspace.root().display().to_string())
                .system(Some(system))
                .max_output_tokens(child_session.max_output_tokens)
                .temperature(child_session.temperature)
                .cache(Some(child_session.cache.clone()))
                .tool_mode(child_tool_mode);
                // Keep this transcript inspectable through its recorded audit path,
                // but never load it via checkout_session's general-agent fallback.
                let evidence_logs;
                let log_dir = if delivery.is_some() {
                    evidence_logs = log_dir.join("exact-source-audit");
                    evidence_logs.as_path()
                } else {
                    log_dir.as_path()
                };
                match SessionLog::create(log_dir, &meta) {
                    Ok(log) => {
                        child_log_path = Some(log.path().to_path_buf());
                        Some(Arc::new(log))
                    }
                    Err(error) => {
                        return ToolOutcome::error(format!(
                            "subagent was not started: could not create its session log: {error}"
                        ));
                    }
                }
            } else {
                None
            }
        };

        if let Some(log) = &child_log {
            child_session = child_session.with_sink(Arc::clone(log) as Arc<dyn crate::SessionSink>);
        }

        // Tag Ask permission prompts with `[agent:<name>#<id>]` so the user knows
        // which subagent triggered an interactive confirmation.
        let (child_permissions, _perm_forwarder) =
            scoped_permissions(&parent.permissions, &definition.name, &subagent_id);

        let child_max_turns = self.config.round_budget(definition.max_turns, args.max_turns);

        let mut child_limits = parent.limits.clone();
        child_limits.deadline = child_deadline;
        if delivery.is_some() {
            child_limits.max_output_bytes = child_limits
                .max_output_bytes
                .min(context.limits.max_output_bytes);
        }

        let mut child_harness = Harness::new(child_session, child_tools, child_workspace)
            .with_permissions(child_permissions)
            .with_limits(child_limits)
            .with_retry(parent.retry.clone())
            .with_max_turns(child_max_turns)
            .with_deadline(child_deadline)
            .with_cancellation(child_cancel.clone())
            .with_hooks(parent.hooks.clone())
            .with_hook_context(
                format!("{}:{}", parent.hook_session_id, subagent_id),
                if is_resumed { "resume" } else { "startup" },
            )
            .with_sandbox(parent.sandbox)
            .with_tool_mode(child_tool_mode);

        if definition.read_only {
            child_harness.enable_source_locations();
        }

        if let Some(log) = &child_log {
            child_harness = child_harness
                .with_session_state(Arc::clone(log) as Arc<dyn keel_tools::SessionState>);
        }

        if child_plan_mode {
            let plan_note = if definition.read_only {
                "Read-only subagent: mutating tools are disabled."
            } else {
                "Parent plan mode is active: mutating tools are disabled."
            };
            child_harness = child_harness
                .with_plan_mode_prompt(plan_note)
                .with_plan_mode(true);
        }

        // Allow deeper nesting only when explicitly configured (`depth + 1 < max_depth`)
        // and the profile did not disallow `agent`.
        let child_depth = self.depth + 1;
        let disallows_agent = definition
            .disallowed_tools
            .iter()
            .any(|name| name == AGENT_TOOL_NAME);
        if child_depth < self.config.max_depth && !disallows_agent {
            let nested = self.child_runtime();
            child_harness = child_harness.with_nested_subagent_runtime(nested);
        }

        let description = args
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| compact_desc(&args.prompt, 72));
        let parent_call_id = PARENT_CALL_ID.try_with(Clone::clone).ok();
        let model_label = format!("{}/{}", child_route.provider, child_route.model);
        let started_at = Instant::now();

        if let Some(attempt) = attempt {
            attempt.mark_started();
        }
        self.emit(SubagentEvent::Started {
            id: subagent_id.clone(),
            parent_call_id,
            agent: definition.name.clone(),
            description: description.clone(),
            depth: child_depth,
            model: model_label.clone(),
            read_only: definition.read_only,
            resumed: is_resumed,
            worktree: active_worktree.as_ref().map(|wt| wt.path.clone()),
            worktree_branch: active_worktree.as_ref().map(|wt| wt.branch.clone()),
        });

        let event_id = subagent_id.clone();
        let event_agent = definition.name.clone();
        let mut prompt = args.prompt.clone();
        let mut repairs = 0_u8;
        let mut turns_so_far = 0_usize;
        let mut total_usage = Usage::default();
        // One operation, one child identity, one original wall clock and turn budget.
        // Only an authoritative EndTurn with a repairable evidence defect can re-enter.
        let (stop, body_text, is_error) = loop {
            let run = child_harness.run(&prompt, |event| match event {
                RunEvent::Model(LlmEvent::TextDelta { index, delta })
                    if delivery.is_none() && !delta.is_empty() =>
                {
                    self.emit(SubagentEvent::TextDelta {
                        id: event_id.clone(),
                        agent: event_agent.clone(),
                        index: *index,
                        delta: delta.clone(),
                    });
                }
                RunEvent::Model(LlmEvent::ReasoningDelta { index, delta })
                    if delivery.is_none() && !delta.is_empty() =>
                {
                    self.emit(SubagentEvent::ReasoningDelta {
                        id: event_id.clone(),
                        agent: event_agent.clone(),
                        index: *index,
                        delta: delta.clone(),
                    });
                }
                RunEvent::ToolStarted {
                    call_id,
                    name,
                    summary,
                    arguments,
                } => {
                    self.emit(SubagentEvent::ToolStarted {
                        id: event_id.clone(),
                        agent: event_agent.clone(),
                        call_id: call_id.to_owned(),
                        tool: name.to_owned(),
                        summary: summary.to_owned(),
                        arguments: arguments.to_owned(),
                    });
                }
                RunEvent::ToolFinished {
                    call_id,
                    name,
                    is_error,
                    effect_unknown,
                    preview,
                    output,
                    duration_ms,
                    ..
                } => {
                    self.emit(SubagentEvent::ToolFinished {
                        id: event_id.clone(),
                        agent: event_agent.clone(),
                        call_id: call_id.to_owned(),
                        tool: name.to_owned(),
                        is_error,
                        effect_unknown,
                        output: if output.is_empty() && !preview.is_empty() {
                            preview.to_owned()
                        } else {
                            output.to_owned()
                        },
                        duration_ms,
                    });
                }
                RunEvent::TurnFinished { turn, stop } => {
                    self.emit(SubagentEvent::TurnFinished {
                        id: event_id.clone(),
                        agent: event_agent.clone(),
                        turn: turn + turns_so_far,
                        stop,
                    });
                }
                RunEvent::Subagent(nested) => {
                    self.emit(nested.clone());
                }
                _ => {}
            });
            // Normal runs retain their original cancellation semantics. For a verified
            // lookup the shared deadline must also interrupt an in-flight provider wait.
            let (timed_out, run_result) =
                if let Some(d) = child_deadline.filter(|_| delivery.is_some()) {
                    tokio::pin!(run);
                    tokio::select! {
                        biased;
                        _ = tokio::time::sleep_until(d.into()) => {
                            child_cancel.cancel();
                            (true, run.await)
                        }
                        result = &mut run => (Instant::now() >= d, result),
                    }
                } else {
                    (false, run.await)
                };
            let outcome = match run_result {
                Ok(outcome) => outcome,
                Err(error) => {
                    let side = child_harness.session_mut().take_compaction_usage();
                    self.add_usage(side);
                    total_usage += side;
                    let text = if delivery.is_some() {
                        unverified("child model request failed", repairs)
                    } else {
                        format!("subagent model request failed: {error}")
                    };
                    if delivery.is_some() && (timed_out || child_cancel.is_cancelled()) {
                        let stop = if timed_out {
                            RunStop::TaskTimeout
                        } else {
                            RunStop::Cancelled
                        };
                        break (stop, unverified(stop.as_str(), repairs), true);
                    }
                    break (RunStop::Failed, text, true);
                }
            };
            let usage = outcome.usage + outcome.compaction_usage;
            total_usage += usage;
            self.add_usage(usage);
            turns_so_far += outcome.turns;
            let text = outcome.text();
            let Some((contract, frozen)) = &delivery else {
                let body = match outcome.stop_detail {
                    Some(detail) if !text.is_empty() => format!("{detail}\n\n{text}"),
                    Some(detail) => detail,
                    None => text,
                };
                break (outcome.stop, body, outcome.stop.is_harness_cut());
            };
            if timed_out || child_cancel.is_cancelled() {
                let stop = if timed_out {
                    RunStop::TaskTimeout
                } else {
                    RunStop::Cancelled
                };
                break (stop, unverified(stop.as_str(), repairs), true);
            }
            if outcome.stop != RunStop::EndTurn {
                break (
                    outcome.stop,
                    unverified(outcome.stop.as_str(), repairs),
                    true,
                );
            }
            let frozen = Arc::clone(frozen);
            let io_cancel = child_cancel.child_token();
            let _stop_io_on_exit = io_cancel.clone().drop_guard();
            let verify = async {
                authorize_evidence_reads(contract, &parent.permissions, &child_cancel)
                    .await
                    .map_err(|msg| (msg, false))?;
                tokio::task::spawn_blocking(move || frozen.verify_with_cancel(&text, &io_cancel))
                    .await
                    .map_err(|_| ("could not check source evidence".to_owned(), false))?
                    .map_err(|err| (err.to_string(), err.repairable()))
            };
            match within_delivery_budget(&child_cancel, child_deadline, verify).await {
                Err(stop) => break (stop, unverified(stop.as_str(), repairs), true),
                Ok(Ok(mut receipt)) => {
                    receipt["repair_attempts"] = serde_json::json!(repairs);
                    break (RunStop::EndTurn, receipt.to_string(), false);
                }
                Ok(Err((reason, true))) if repairs == 0 && turns_so_far < child_max_turns => {
                    repairs = 1;
                    child_harness = child_harness.with_max_turns(child_max_turns - turns_so_far);
                    self.emit(SubagentEvent::TextDelta {
                        id: event_id.clone(),
                        agent: event_agent.clone(),
                        index: 0,
                        delta: "Checking a corrected source citation.\n".to_owned(),
                    });
                    // Only host diagnostics, never the missing quote or new source bytes.
                    prompt = format!(
                        "Exact-source evidence repair, one attempt. Verifier: {reason}\nReturn a complete corrected evidence object under the original criteria. No other changes."
                    );
                }
                Ok(Err((reason, _))) => {
                    break (RunStop::Failed, unverified(&reason, repairs), true);
                }
            }
        };
        let turns = turns_so_far;

        let elapsed_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);

        // Finalization is part of the operation: an unverified cleanup must not
        // turn into an apparently successful child with no retained artifacts.
        let mut cleanup_unknown = false;
        let worktree_outcome = if let Some(handle) = active_worktree.take() {
            self.shared
                .active_worktrees
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&subagent_id);
            let h_clone = handle.clone();
            match tokio::task::spawn_blocking(move || finalize_worktree(&h_clone)).await {
                Ok(Ok(outcome)) => {
                    if matches!(outcome, WorktreeOutcome::Retained { .. }) {
                        active_worktree = Some(handle);
                    }
                    Some(outcome)
                }
                Ok(Err(_)) | Err(_) => {
                    cleanup_unknown = true;
                    active_worktree = Some(handle);
                    None
                }
            }
        } else {
            None
        };

        let (stop, body_text, is_error) = if cleanup_unknown {
            // Keep paths and branch metadata in the local result record; do
            // not send raw Git diagnostics or private paths to the provider.
            let warning = "Worktree cleanup could not be verified. Inspect the local worktree and branch before retrying.";
            let text = if body_text.is_empty() {
                warning.to_owned()
            } else {
                format!("{warning}\n\n{body_text}")
            };
            let stop = if stop == RunStop::EndTurn {
                RunStop::Failed
            } else {
                stop
            };
            (stop, text, true)
        } else {
            (stop, body_text, is_error)
        };

        // Persist updated child state in memory so the parent can `resume` it.
        if delivery.is_none() {
            let stored = StoredSubagent {
                agent_name: definition.name.clone(),
                route: child_route.clone(),
                system: child_harness.session().system.clone(),
                history: child_harness.session().history.clone(),
                working_memory: child_harness.session().working_memory().cloned(),
                pending_script_facts: child_harness.session().pending_script_facts().clone(),
                worktree: active_worktree.clone(),
                in_use: false,
                order: self.shared.next_seq.fetch_add(1, Ordering::Relaxed),
            };
            self.return_session(subagent_id.clone(), stored);
        }

        let (wt_path_opt, wt_branch_opt) = match &worktree_outcome {
            Some(WorktreeOutcome::Retained { path, branch, .. }) => {
                (Some(path.clone()), Some(branch.clone()))
            }
            _ if cleanup_unknown => match active_worktree.as_ref() {
                Some(wt) => (
                    wt.path.is_dir().then(|| wt.path.clone()),
                    Some(wt.branch.clone()),
                ),
                None => (None, None),
            },
            _ => (None, None),
        };

        // The app sees only host-normalized evidence or a host-declared failure,
        // never the worker's candidate JSON masquerading as a verified answer.
        if delivery.is_some() {
            self.emit(SubagentEvent::TextDelta {
                id: subagent_id.clone(),
                agent: definition.name.clone(),
                index: 0,
                delta: body_text.clone(),
            });
        }
        // Emit Finished event & record auxiliary log entry for parent SessionLog.
        self.emit(SubagentEvent::Finished {
            id: subagent_id.clone(),
            agent: definition.name.clone(),
            model: model_label,
            stop,
            turns,
            usage: total_usage,
            duration_ms: elapsed_ms,
            worktree: wt_path_opt.clone(),
            worktree_branch: wt_branch_opt.clone(),
        });

        self.push_record(SubagentLogRecord {
            id: subagent_id.clone(),
            agent: definition.name.clone(),
            description: Some(description),
            provider: child_route.provider.as_str().to_owned(),
            model: child_route.model.as_str().to_owned(),
            stop: stop.as_str().to_owned(),
            turns,
            usage: total_usage,
            log_path: child_log_path.map(|p| p.display().to_string()),
            worktree: wt_path_opt.map(|p| p.display().to_string()),
            branch: wt_branch_opt,
        });

        // Fire SubagentStop hook.
        let stop_hook_err = parent
            .hooks
            .subagent_stop(
                &parent.hook_session_id,
                parent.workspace.root(),
                &subagent_id,
                &definition.name,
                stop.as_str(),
                &body_text,
                &child_cancel,
            )
            .await
            .err();

        let partial_sources =
            if delivery.is_none() && stop == RunStop::MaxTurns && body_text.trim().is_empty() {
                child_harness.partial_source_locations()
            } else {
                None
            };
        let rendered = if delivery.is_some() {
            format!(
                "subagent_id: {subagent_id}\nagent: {}\nstatus: {} ({turns} turns, {} in / {} out tokens)\n\n{body_text}",
                definition.name,
                stop.as_str(),
                total_usage.input_tokens,
                total_usage.output_tokens
            )
        } else {
            format_outcome(
                &subagent_id,
                &definition.name,
                stop,
                turns,
                total_usage,
                worktree_outcome.as_ref(),
                &body_text,
                partial_sources.as_deref(),
                stop_hook_err.as_deref(),
            )
        };

        if is_error || stop_hook_err.is_some() {
            ToolOutcome::error(rendered)
        } else {
            ToolOutcome::ok(rendered)
        }
    }

    fn resolve_route(
        &self,
        definition: &SubagentDefinition,
        parent: &ParentSnapshot,
    ) -> Result<Route, String> {
        let Some(requested) = definition.model.as_deref() else {
            return Ok(parent.route.clone());
        };
        let Some(catalog) = &self.config.model_catalog else {
            return Err(format!(
                "subagent `{}` requests model `{requested}`, but no model catalog is attached to \
                 this harness; omit `model` (or set `model: inherit`) or attach a catalog",
                definition.name
            ));
        };
        let (provider, model) = if let Some((provider_id, model_id)) = requested.split_once('/') {
            catalog.find(provider_id, model_id).ok_or_else(|| {
                format!(
                    "subagent `{}` requests unknown model `{requested}`",
                    definition.name
                )
            })?
        } else if let Some(entry) = catalog.find(parent.route.provider.as_str(), requested) {
            entry
        } else {
            let matches = catalog.find_model(requested);
            match matches.len() {
                1 => matches[0],
                0 => {
                    return Err(format!(
                        "subagent `{}` requests unknown model `{requested}`",
                        definition.name
                    ));
                }
                _ => {
                    let list = matches
                        .iter()
                        .map(|(p, m)| format!("{}/{}", p.id, m.id))
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(format!(
                        "subagent `{}` model `{requested}` is ambiguous ({list}); use `<provider>/<model>`",
                        definition.name
                    ));
                }
            }
        };

        let route_res = if provider.id == "openai"
            && matches!(
                parent.route.auth,
                keel_llm_route::Auth::OpenAiCodexBearer { .. }
            ) {
            build_openai_codex_route(provider, model)
        } else {
            build_route(provider, model)
        };
        route_res.map_err(|error| {
            format!(
                "subagent `{}` could not build route for `{requested}`: {error}",
                definition.name
            )
        })
    }

    fn build_child_tools(
        &self,
        definition: &SubagentDefinition,
        parent: &ParentSnapshot,
        child_plan_mode: bool,
    ) -> ToolRegistry {
        let configured: BTreeSet<&str> = parent
            .configured_tool_names
            .iter()
            .map(String::as_str)
            .collect();
        let allow: Option<BTreeSet<&str>> = definition
            .tools
            .as_ref()
            .map(|list| list.iter().map(String::as_str).collect());
        let deny: BTreeSet<&str> = definition
            .disallowed_tools
            .iter()
            .map(String::as_str)
            .collect();
        let host_excluded: BTreeSet<&str> = self
            .config
            .excluded_tools
            .iter()
            .map(String::as_str)
            .collect();

        parent.base_tools.filter(|name, tool| {
            // Never inherit `agent` directly; nested `Harness` registers its own
            // depth-incremented `AgentTool` only when `depth + 1 < max_depth`.
            if name == AGENT_TOOL_NAME || name == SPAWN_TOOL_NAME {
                return false;
            }
            if host_excluded.contains(name) {
                return false;
            }
            // Non-escalation: only tools actually configured on the parent may pass.
            if !configured.contains(name) {
                return false;
            }
            // Background `jobs` is excluded unless explicitly requested by the profile.
            if name == "jobs" && !allow.as_ref().is_some_and(|set| set.contains("jobs")) {
                return false;
            }
            if deny.contains(name) {
                return false;
            }
            if let Some(allow_set) = &allow {
                if !allow_set.contains(name) {
                    return false;
                }
            }
            if child_plan_mode {
                if name == "bash" {
                    return definition.allow_bash_in_read_only
                        && keel_tools::plan_sandbox_supported()
                        && tool.allowed_in_plan_mode();
                }
                return tool.read_only() || tool.allowed_in_plan_mode();
            }
            true
        })
    }

    fn checkout_session(
        &self,
        id: &str,
        parent: &ParentSnapshot,
    ) -> Result<StoredSubagent, String> {
        // Log locations are never caller-supplied. Old numeric opaque IDs and
        // modern random IDs are accepted, but not arbitrary filesystem paths.
        if !valid_resume_id(id) {
            return Err("invalid subagent identity".into());
        }
        let mut map = self
            .shared
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = map.get_mut(id) {
            if entry.in_use {
                return Err(format!(
                    "subagent `{id}` is already running; wait for it to finish before resuming"
                ));
            }
            entry.in_use = true;
            return Ok(entry.clone());
        }
        drop(map);

        // Fallback: reload persisted child session log after a parent `--resume`.
        if let Some(log_dir) = &self.config.log_dir {
            if let Ok((log, meta, messages, working_memory)) =
                SessionLog::open_with_state(log_dir, id)
            {
                let route = if meta.provider == parent.route.provider.as_str()
                    && meta.model == parent.route.model.as_str()
                {
                    parent.route.clone()
                } else if let Some(catalog) = &self.config.model_catalog {
                    catalog
                        .find(&meta.provider, &meta.model)
                        .and_then(|(p, m)| {
                            if p.id == "openai"
                                && matches!(
                                    parent.route.auth,
                                    keel_llm_route::Auth::OpenAiCodexBearer { .. }
                                )
                            {
                                build_openai_codex_route(p, m).ok()
                            } else {
                                build_route(p, m).ok()
                            }
                        })
                        .unwrap_or_else(|| parent.route.clone())
                } else {
                    parent.route.clone()
                };
                let state = StoredSubagent {
                    agent_name: "general".to_owned(),
                    route,
                    system: meta.system,
                    history: messages,
                    working_memory,
                    pending_script_facts: log.pending_script_facts().clone(),
                    worktree: None,
                    in_use: true,
                    order: self.shared.next_seq.fetch_add(1, Ordering::Relaxed),
                };
                self.shared
                    .sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(id.to_owned(), state.clone());
                return Ok(state);
            }
        }

        Err(format!(
            "unknown subagent id `{id}`; pass a `subagent_id` returned by an earlier `agent` call, \
             or omit `resume` to start a new subagent"
        ))
    }

    fn return_session(&self, id: String, mut state: StoredSubagent) {
        state.in_use = false;
        let mut map = self
            .shared
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.insert(id, state);
        while map.len() > self.config.max_sessions {
            let oldest_key = map
                .iter()
                .filter(|(_, entry)| !entry.in_use)
                .min_by_key(|(_, entry)| entry.order)
                .map(|(k, _)| k.clone());
            match oldest_key {
                Some(key) => {
                    map.remove(&key);
                }
                None => break,
            }
        }
    }
}

fn valid_resume_id(id: &str) -> bool {
    id.strip_prefix("sa-").is_some_and(|suffix| {
        !suffix.is_empty()
            && suffix.len() <= 64
            && suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    })
}

fn build_child_system_prompt(definition: &SubagentDefinition, skills: &SkillCatalog) -> String {
    let mut system = definition.instructions.clone();
    for skill_name in &definition.skills {
        if let Ok(loaded) = skills.load(skill_name) {
            let block = format!(
                "Preloaded skill `{}`:\n\n{}",
                loaded.name,
                loaded.instructions()
            );
            system = effective_system_prompt(Some(&system), Some(&block)).unwrap_or(system);
        }
    }
    system
}

async fn authorize_evidence_reads(
    contract: &EvidenceContract,
    permissions: &PermissionGate,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), String> {
    for path in contract
        .criteria
        .iter()
        .map(|c| c.path.as_str())
        .collect::<BTreeSet<_>>()
    {
        if cancel.is_cancelled() {
            return Err("source evidence read cancelled".into());
        }
        let decision = permissions
            .check(
                "read",
                &format!("Read {path} for exact-source evidence"),
                &serde_json::json!({"path":path}),
                cancel,
            )
            .await;
        if !decision.is_allowed() {
            return Err("source evidence read not authorized".into());
        }
    }
    Ok(())
}

async fn within_delivery_budget<T>(
    cancel: &tokio_util::sync::CancellationToken,
    deadline: Option<Instant>,
    work: impl std::future::Future<Output = T>,
) -> Result<T, RunStop> {
    let elapsed = async {
        match deadline {
            Some(d) => tokio::time::sleep_until(d.into()).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(RunStop::Cancelled),
        _ = elapsed => Err(RunStop::TaskTimeout),
        result = work => {
            if cancel.is_cancelled() { Err(RunStop::Cancelled) }
            else if deadline.is_some_and(|d| Instant::now() >= d) { Err(RunStop::TaskTimeout) }
            else { Ok(result) }
        }
    }
}

fn unverified(reason: &str, repairs: u8) -> String {
    serde_json::json!({"status":"unverified", "scope":"exact_source_evidence", "repair_attempts":repairs,
        "reason":spawn::cap_result(reason, 500)}).to_string()
}

#[cfg(test)]
mod exact_source_policy_tests {
    use super::*;
    use crate::subagent::delivery::EvidenceCriterion;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn retained_child_ids_are_opaque_single_component_names() {
        assert!(valid_resume_id("sa-001"));
        assert!(valid_resume_id("sa-30b6e12dc2614ea7bfe597f5013a74af"));
        assert!(!valid_resume_id("source-audit"));
        assert!(!valid_resume_id("sa-component/child"));
    }

    #[tokio::test]
    async fn reading_source_evidence_needs_permission_and_time() {
        let plan = EvidenceContract {
            criteria: vec![EvidenceCriterion {
                id: "default".into(),
                path: "src/lib.rs".into(),
                contains: "DEFAULT".into(),
            }],
        };
        let cancel = CancellationToken::new();
        assert!(
            authorize_evidence_reads(&plan, &PermissionGate::DenyAll, &cancel)
                .await
                .is_err()
        );
        let (gate, mut requests) = PermissionGate::ask();
        let authorize = authorize_evidence_reads(&plan, &gate, &cancel);
        let allow = async {
            let request = requests.recv().await.unwrap();
            assert_eq!(request.tool, "read");
            assert_eq!(request.arguments, serde_json::json!({"path":"src/lib.rs"}));
            request.respond(keel_tools::PermissionDecision::Allow);
        };
        assert!(tokio::join!(authorize, allow).0.is_ok());
        let wait = std::future::pending::<()>();
        assert_eq!(
            within_delivery_budget(&cancel, Some(Instant::now()), wait).await,
            Err(RunStop::TaskTimeout)
        );
        cancel.cancel();
        assert_eq!(
            within_delivery_budget(&cancel, None, async { 4 }).await,
            Err(RunStop::Cancelled)
        );
    }
}

fn scoped_permissions(
    parent: &PermissionGate,
    agent_name: &str,
    subagent_id: &str,
) -> (PermissionGate, Option<tokio::task::JoinHandle<()>>) {
    match parent {
        PermissionGate::AllowAll => (PermissionGate::AllowAll, None),
        PermissionGate::DenyAll => (PermissionGate::DenyAll, None),
        PermissionGate::Ask(parent_tx) => {
            let (child_gate, mut child_rx) = PermissionGate::ask();
            let parent_tx = parent_tx.clone();
            let prefix = format!("[agent:{agent_name}#{subagent_id}] ");
            let handle = tokio::spawn(async move {
                while let Some(mut request) = child_rx.recv().await {
                    request.summary = format!("{prefix}{}", request.summary);
                    if parent_tx.send(request).await.is_err() {
                        break;
                    }
                }
            });
            (child_gate, Some(handle))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn format_outcome(
    subagent_id: &str,
    agent_name: &str,
    stop: RunStop,
    turns: usize,
    usage: Usage,
    worktree: Option<&WorktreeOutcome>,
    body: &str,
    partial_sources: Option<&str>,
    stop_hook_err: Option<&str>,
) -> String {
    let mut out = format!(
        "subagent_id: {subagent_id}\nagent: {agent_name}\nstatus: {} ({turns} turns, {} in / {} out tokens)",
        stop.as_str(),
        usage.input_tokens,
        usage.output_tokens
    );

    if let Some(WorktreeOutcome::Retained {
        path,
        branch,
        status_short,
        diff_stat,
        commits_ahead,
    }) = worktree
    {
        out.push_str(&format!("\nworktree: {}\nbranch: {branch}", path.display()));
        if *commits_ahead > 0 {
            out.push_str(&format!(" ({commits_ahead} commit(s) ahead)"));
        }
        if !status_short.is_empty() {
            out.push_str("\nworktree_status:\n");
            out.push_str(status_short);
        }
        if !diff_stat.is_empty() {
            out.push_str("\ndiff_stat:\n");
            out.push_str(diff_stat);
        }
    }

    if stop == RunStop::MaxTurns {
        out.push_str("\nnote: subagent reached its turn limit. ");
        if !body.trim().is_empty() || partial_sources.is_some() {
            out.push_str("Use the evidence below first. ");
        }
        out.push_str("Resume only if a material question remains and is not cheaper to resolve directly. If needed, name that gap in `prompt`, pass `resume: \"");
        out.push_str(subagent_id);
        out.push_str("\"`, and set `max_turns` to fit the gap.");
    }

    let trimmed = body.trim();
    if !trimmed.is_empty() {
        out.push_str("\n\n");
        out.push_str(trimmed);
    } else {
        out.push_str("\n\n(subagent produced no final text output)");
        if let Some(sources) = partial_sources {
            out.push_str("\n\n");
            out.push_str(sources);
        }
    }

    if let Some(hook_err) = stop_hook_err {
        out.push_str("\n\n");
        out.push_str(hook_err);
    }

    out
}

fn compact_desc(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        return flat;
    }
    let mut out: String = flat.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod round_budget_tests {
    use super::*;

    #[test]
    fn subagent_round_override_is_host_specific() {
        let config = SubagentConfig::default();
        assert_eq!(config.round_budget(Some(24), None), 24);
        assert_eq!(config.round_budget(Some(100), None), MAX_CHILD_TURNS);
        assert_eq!(config.round_budget(Some(24), Some(7)), 7);
        let config = config.without_round_limit();
        assert_eq!(config.round_budget(Some(24), None), usize::MAX);
        assert_eq!(config.round_budget(Some(24), Some(7)), usize::MAX);
    }
}
