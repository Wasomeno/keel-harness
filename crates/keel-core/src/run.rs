//! The agent loop.
//!
//! `Session` is one model turn. `Harness` is the thing that keeps going: model
//! turn, tool calls, tool results, next turn, until the model stops asking, the
//! turn budget runs out, or the caller cancels.
//!
//! Two invariants matter more than the rest:
//!
//! 1. Every tool call gets exactly one result, even when the tool is unknown,
//!    denied, cancelled or timed out. A missing result makes the next request
//!    invalid on both supported protocols.
//! 2. A cancellation stops the loop; it does not leave a half-written
//!    transcript. The remaining calls get explicit cancelled results.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use keel_llm_route::{RetryDecision, RetryPolicy};
use keel_llm_types::{
    Content, LlmError, LlmEvent, Message, Part, Role, StopReason, ToolCall, ToolCallId, ToolSpec,
    Usage,
};
use keel_tools::bounded_read;
use keel_tools::{
    ImageAttachment, ObservedFileChange, PermissionDecision, PermissionGate, SessionState, Tool,
    ToolContext, ToolLimits, ToolOutcome, ToolRegistry, Workspace, truncate_output,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::budget::{BudgetConfig, BudgetState, PrematureReason, ProgressCounters, StallSignal};
use crate::code_mode::{self, ScriptToolRecord, ToolMode};
use crate::compact::CompactionReason;
use crate::hooks::{HookConfig, ToolHook};
use crate::prompt::{PLAN_MODE_OFF_NOTICE, SYSTEM_PROMPT_SEPARATOR, plan_mode_prompt};
use crate::session::{Session, StepAttempts, StepError, StepEvent};
use crate::skills::SkillCatalog;
use crate::subagent::sources::SourceLocations;
use crate::subagent::{
    AGENT_TOOL_NAME, AgentTool, ParentSnapshot, SubagentConfig, SubagentEvent, SubagentRuntime,
};
use crate::test_loop::{
    TestOutcome, TestStatus, parse_test_output, test_command, verification_prompt,
};
use crate::timing::TimingPhase;
use crate::working_memory::MemoryStats;

#[derive(Debug)]
pub struct Harness {
    session: Session,
    tools: Arc<ToolRegistry>,
    /// Original registry passed at construction (before registering `agent`),
    /// kept so child subagents inherit only the parent's real tools.
    base_tools: Arc<ToolRegistry>,
    permissions: PermissionGate,
    workspace: Workspace,
    limits: ToolLimits,
    max_turns: usize,
    retry: RetryPolicy,
    cancel: CancellationToken,
    /// Progress accounting, stall rules, the soft turn budget and the
    /// premature-finish guard. Disabled by default; a benchmark runner opts in.
    budget: BudgetState,
    /// Opt-in benchmark loop: track visible tests and ask once before the run
    /// ends. Default chat leaves this off.
    test_loop: bool,
    verify_prompted: bool,
    last_check_duration: Duration,
    /// Durable state attached to every tool call. `None` keeps a stateful
    /// tool's value inside the tool for this run.
    session_state: Option<Arc<dyn SessionState>>,
    /// Name and description listings injected once, on the first run.
    skills: SkillCatalog,
    skills_injected: bool,
    /// Optional subagent runtime attached via [`Harness::with_subagents`].
    subagents: Option<Arc<SubagentRuntime>>,
    /// Receiver for live subagent lifecycle events (root harness only).
    subagent_rx: Option<mpsc::UnboundedReceiver<SubagentEvent>>,
    subagents_injected: bool,
    /// Workspace command hooks. Empty means the loop never spawns a hook.
    hooks: HookConfig,
    hook_session_id: String,
    hook_source: String,
    session_hooks_started: bool,
    /// Landlock confinement for `bash` and `jobs` children. Off by default.
    sandbox: bool,
    /// Full tool list configured at construction, kept so toggling plan mode
    /// off restores the original selection.
    configured_tools: Vec<ToolSpec>,
    tool_mode: ToolMode,
    script_output_events: bool,
    bounded_list_read: bool,
    /// Additional tool names the host keeps as native top-level tools in
    /// `ToolMode::CodeV1` (for example chat-card UI tools).
    native_tools: BTreeSet<String>,
    /// Plan mode. When enabled, only `Tool::allowed_in_plan_mode` tools are
    /// advertised and disallowed calls are refused before permissions or hooks.
    plan_mode: bool,
    /// Last plan-mode state announced to the model, so toggling mid-session
    /// emits a single transition notice without duplicating instructions.
    plan_mode_announced: Option<bool>,
    /// Optional host override for the prompt injected while plan mode is on.
    plan_mode_prompt_override: Option<String>,
    /// The plan-mode prompt appended to `session.system` at startup, if any.
    plan_prompt_in_system: Option<String>,
    /// The tool-mode routing prompt appended to `session.system`, if any.
    tool_mode_prompt_in_system: Option<String>,
    source_locations: Option<SourceLocations>,
    /// Only uncertain effects, keyed by tool and actual arguments, not model
    /// call IDs. Kept across resume until explicitly reconciled.
    uncertain_effects: BTreeMap<String, String>,
}

#[derive(Debug)]
pub enum RunEvent<'a> {
    Model(&'a LlmEvent),
    /// Another primary request was scheduled for this model step. The
    /// one-based attempt counts failed requests for this step. Mid-stream
    /// failures remain in history but are omitted on replay.
    Retrying {
        attempt: u32,
        after: Duration,
        error: &'a str,
    },
    ToolStarted {
        call_id: &'a str,
        name: &'a str,
        summary: &'a str,
        arguments: &'a str,
    },
    ToolFinished {
        call_id: &'a str,
        name: &'a str,
        is_error: bool,
        /// A transport/runner outcome, never inferred from result text.
        effect_unknown: bool,
        /// This Code Mode wrapper also emitted child tool results.
        summarizes_children: bool,
        observed_file_change: Option<&'a ObservedFileChange>,
        preview: &'a str,
        output: &'a str,
        images: &'a [ImageAttachment],
        duration_ms: Option<u64>,
    },
    TurnFinished {
        turn: usize,
        stop: StopReason,
    },
    /// Bounded progress counters after one completed turn. Emitted once per
    /// turn only when budget discipline is enabled; the same snapshot is in
    /// [`RunOutcome::progress`] at the end. The event is the one progress
    /// signal an embedder needs; the individual observations are counters, not
    /// separate events.
    Progress {
        counters: ProgressCounters,
    },
    /// The session replaced its history with a compacted view. Emitted once
    /// per compaction; a step that threshold-compacts and then overflow-
    /// compacts emits two. The summary usage is reported separately from the
    /// assistant message so the trigger keeps reading the main request.
    Compacted {
        reason: CompactionReason,
        before_messages: usize,
        after_messages: usize,
        kept_user_messages: usize,
        estimated_tokens_before: u64,
        estimated_tokens_after: u64,
        /// Bounded working-memory counters for this cut: bytes and tokens in
        /// the injected block, file and command counts actually rendered, and
        /// compactions so far. A benchmark can compare them across cuts.
        memory: MemoryStats,
        summary_usage: Usage,
    },
    /// One pre-final verification message entered history. Emitted at most once
    /// per run and only when the harness was built with
    /// [`Harness::with_test_loop`].
    VerifyRequested {
        tests_run: bool,
        last_failed: bool,
        failing_tests: usize,
    },
    /// Live progress event emitted by an active child subagent.
    Subagent(&'a SubagentEvent),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunStop {
    /// The model produced a turn with no tool calls.
    EndTurn,
    MaxTurns,
    /// The run's wall-clock deadline passed at a turn boundary.
    TaskTimeout,
    /// A stall rule fired. The signal is part of the stop reason.
    Stalled(StallSignal),
    /// The model ended the run, but the guard rejected the finish.
    PrematureFinish(PrematureReason),
    Cancelled,
    /// The model turn failed mid-stream; the partial message is in `last`.
    Failed,
}

impl RunStop {
    /// The stable label used by the CLI status line, the adapters and their
    /// traces. A harness cut never reports the model's `end_turn` label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EndTurn => "end",
            Self::MaxTurns => "max_turns",
            Self::TaskTimeout => "task_timeout",
            Self::Stalled(signal) => signal.stop_label(),
            Self::PrematureFinish(reason) => reason.stop_label(),
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    /// Whether the harness, rather than the model, ended the run.
    pub const fn is_harness_cut(self) -> bool {
        !matches!(self, Self::EndTurn)
    }
}

#[derive(Debug)]
pub struct RunOutcome {
    pub turns: usize,
    /// Usage reported by normal model turns. It deliberately excludes
    /// compaction summary requests so the next trigger reads only main-request
    /// numbers.
    pub usage: Usage,
    /// Usage reported by compaction summary requests during this run. Callers
    /// that account for spend (the CLI line, the eval budget) add it to
    /// `usage`. A compaction that fails returns `Err` and has no outcome; the
    /// session keeps its summary usage for
    /// [`Session::take_compaction_usage`](crate::Session::take_compaction_usage).
    pub compaction_usage: Usage,
    /// Aggregated usage reported by child subagents spawned during this run
    /// (including any child compactions). Kept separate from `usage` so child
    /// turns never skew the parent's context-window compaction trigger.
    pub subagent_usage: Usage,
    pub stop: RunStop,
    /// The one-sentence diagnosis for a stall or premature finish: the signal,
    /// what was last observed, and the cheapest next step. `None` for an
    /// ordinary stop.
    pub stop_detail: Option<String>,
    /// Bounded progress counters for the run and each phase.
    pub progress: ProgressCounters,
    pub last: Option<Message>,
}

impl RunOutcome {
    pub fn text(&self) -> String {
        self.last.as_ref().map(Message::text).unwrap_or_default()
    }
}

// Do not persist potentially sensitive script arguments alongside recovery state.
fn effect_id(tool: &str, arguments: &serde_json::Value) -> String {
    let bytes = serde_json::to_vec(&(tool, arguments)).expect("JSON values serialize");
    let hash = ring::digest::digest(&ring::digest::SHA256, &bytes);
    hash.as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

impl Harness {
    /// Creates a harness around `session` and the tools it can run.
    ///
    /// The registry is both what the loop executes and what the model is told
    /// exists, so `new` copies its specs into a session whose tool list is
    /// empty. That makes the default path work without an extra `with_tools`
    /// call; otherwise the loop would execute calls the model was never
    /// offered. An empty list always means "advertise the whole registry";
    /// there is no way to hold a registry and advertise no tools.
    ///
    /// A non-empty list is left untouched as the embedder's explicit curation.
    /// Execution still resolves names through the registry, so a curated name
    /// without a registered tool becomes an error result when the model calls
    /// it.
    pub fn new(mut session: Session, tools: Arc<ToolRegistry>, workspace: Workspace) -> Self {
        if session.tools.is_empty() {
            session.tools = tools.specs();
        }
        let configured_tools = session.tools.clone();
        let base_tools = Arc::clone(&tools);
        let retry = session.retry.clone();
        let uncertain_effects = session
            .event_sink()
            .map(|sink| sink.pending_effects())
            .unwrap_or_default();
        Self {
            session,
            tools,
            base_tools,
            // Safe default: a library embedder must opt into tool execution.
            permissions: PermissionGate::DenyAll,
            workspace,
            limits: ToolLimits::default(),
            max_turns: 24,
            retry,
            cancel: CancellationToken::new(),
            budget: BudgetState::new(BudgetConfig::default()),
            test_loop: false,
            verify_prompted: false,
            last_check_duration: Duration::ZERO,
            session_state: None,
            skills: SkillCatalog::empty(),
            skills_injected: false,
            subagents: None,
            subagent_rx: None,
            subagents_injected: false,
            hooks: HookConfig::empty(),
            hook_session_id: "keel".to_owned(),
            hook_source: "startup".to_owned(),
            session_hooks_started: false,
            sandbox: false,
            configured_tools,
            tool_mode: ToolMode::Direct,
            script_output_events: false,
            bounded_list_read: false,
            native_tools: BTreeSet::new(),
            plan_mode: false,
            plan_mode_announced: None,
            plan_mode_prompt_override: None,
            plan_prompt_in_system: None,
            tool_mode_prompt_in_system: None,
            source_locations: None,
            uncertain_effects,
        }
    }

    /// Lists discovered skills in the system prompt on the first run, and is
    /// the catalog the `skill` tool should have been registered with.
    pub fn with_skills(mut self, skills: SkillCatalog) -> Self {
        self.skills = skills;
        self
    }

    /// Enables orchestrator-worker subagent delegation via the `agent` tool.
    ///
    /// Builder call order does not matter: the harness synchronizes its
    /// permissions, sandbox, plan mode, hooks, skills, deadline, and route into
    /// the subagent runtime before each run and on plan-mode toggles.
    pub fn with_subagents(mut self, config: SubagentConfig) -> Self {
        let (runtime, rx) = SubagentRuntime::new_root(config);
        self.subagent_rx = Some(rx);
        self.attach_subagent_runtime(runtime);
        self
    }

    pub(crate) fn with_nested_subagent_runtime(mut self, runtime: Arc<SubagentRuntime>) -> Self {
        self.attach_subagent_runtime(runtime);
        self
    }

    /// Stops single subagents of this harness's runs by id (`None` without
    /// subagents). Take it before `run`; it stays valid across runs.
    pub fn subagent_stopper(&self) -> Option<crate::subagent::SubagentStopper> {
        self.subagents.as_ref().map(|rt| rt.stopper())
    }

    /// Current subagent nesting depth (`0` for a root harness).
    pub fn subagent_depth(&self) -> usize {
        self.subagents.as_ref().map_or(0, |rt| rt.depth())
    }

    /// Drains any accumulated child subagent usage not yet returned in a
    /// [`RunOutcome`] (for example, after a run failed with `Err`).
    pub fn take_subagent_usage(&self) -> Usage {
        self.subagents
            .as_ref()
            .map_or_else(Usage::default, |rt| rt.take_usage())
    }

    fn attach_subagent_runtime(&mut self, runtime: Arc<SubagentRuntime>) {
        if runtime.can_spawn() {
            let mut merged = self.base_tools.filter(|_, _| true);
            let mut specs = Vec::new();
            // With fresh subagents on, an empty catalog means no `agent` tool.
            if !runtime.fresh_enabled() || !runtime.catalog().is_empty() {
                let agent_tool = AgentTool::new(Arc::clone(&runtime), runtime.catalog().clone());
                specs.push(agent_tool.spec());
                merged.register(agent_tool);
            }
            if runtime.fresh_enabled() {
                let spawn_tool = crate::subagent::SpawnTool::new(Arc::clone(&runtime));
                specs.push(spawn_tool.spec());
                merged.register(spawn_tool);
            }
            self.tools = Arc::new(merged);
            for spec in specs {
                if !self
                    .configured_tools
                    .iter()
                    .any(|existing| existing.name == spec.name)
                {
                    self.configured_tools.push(spec);
                }
            }
            self.configured_tools.sort_by(|a, b| a.name.cmp(&b.name));
            self.sync_advertised_tools();
        }
        self.subagents = Some(runtime);
    }

    /// Command hooks loaded from the workspace. An empty config changes nothing.
    pub fn with_hooks(mut self, hooks: HookConfig) -> Self {
        self.hooks = hooks;
        self
    }

    /// Session id and `SessionStart` source (`startup` or `resume`) sent to
    /// hook commands on stdin.
    pub fn with_hook_context(
        mut self,
        session_id: impl Into<String>,
        source: impl Into<String>,
    ) -> Self {
        self.hook_session_id = session_id.into();
        self.hook_source = source.into();
        self
    }

    /// Confines `bash` and `jobs` children with Landlock when `enabled`.
    ///
    /// The keel process is not confined. File tools keep their descriptor
    /// opens. When Landlock is missing and `enabled` is set, those tools
    /// refuse the call instead of running unsandboxed. Hook commands are not
    /// routed through this path.
    pub fn with_sandbox(mut self, enabled: bool) -> Self {
        self.sandbox = enabled;
        self
    }

    /// Enables or disables plan mode.
    ///
    /// In plan mode only tools declaring [`keel_tools::Tool::allowed_in_plan_mode`]
    /// are advertised to the model, and any disallowed tool call is refused
    /// before permission checks, hooks, or execution.
    pub fn with_plan_mode(mut self, enabled: bool) -> Self {
        self.set_plan_mode(enabled);
        self
    }

    /// Include bounded child tool text in local completion events. This can
    /// include intermediate file contents. Model history still only receives
    /// the script result, and images stay attached to the parent.
    pub fn with_script_output_events(mut self) -> Self {
        self.script_output_events = true;
        self
    }

    /// Selects the model-facing tool interface without widening tool permissions.
    pub fn with_tool_mode(mut self, mode: ToolMode) -> Self {
        self.tool_mode = mode;
        self.sync_advertised_tools();
        self.sync_subagent_snapshot();
        self
    }

    /// Keeps the named tools as native top-level tools in `ToolMode::CodeV1`
    /// instead of folding them into `script`.
    pub fn with_native_tools<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.native_tools = names.into_iter().map(Into::into).collect();
        self.sync_advertised_tools();
        self
    }

    /// Overrides the prompt injected while plan mode is active.
    ///
    /// Hosts with custom plan-mode UX (such as structured plan cards) can pass
    /// their own instructions here so the model receives one unified plan-mode
    /// prompt while the harness still owns tool filtering and call gating.
    pub fn with_plan_mode_prompt(mut self, prompt: impl Into<String>) -> Self {
        let prompt = prompt.into();
        let trimmed = prompt.trim();
        self.plan_mode_prompt_override = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        self
    }

    /// Toggles read-only plan mode between turns.
    pub fn set_plan_mode(&mut self, enabled: bool) {
        self.plan_mode = enabled;
        self.sync_advertised_tools();
        self.sync_subagent_snapshot();
    }

    pub fn plan_mode(&self) -> bool {
        self.plan_mode
    }

    /// Attaches durable state that outlives the process, such as the
    /// working directory the one-shot `bash` tool keeps. A resume passes the
    /// reopened session log here.
    pub fn with_session_state(mut self, state: Arc<dyn SessionState>) -> Self {
        self.session_state = Some(state);
        self
    }

    /// Attaches durable tool state in place after construction.
    pub fn set_session_state(&mut self, state: Arc<dyn SessionState>) {
        self.session_state = Some(state);
    }

    /// Policy for replaying a turn that failed after output arrived. Pre-stream
    /// retries use the session's own policy.
    /// Override the per-model-step policy inherited from the Session. This
    /// covers both failures before a stream opens and failed partial replies.
    /// Compaction summary requests retain the Session policy.
    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Enables desktop's native scoped listing/read coordinator. The ordinary
    /// permission gate, tool identities, and registered leaf hooks still apply.
    pub fn with_bounded_list_read(mut self) -> Self {
        self.bounded_list_read = bounded_read::supported();
        self.sync_advertised_tools();
        self
    }

    pub fn with_permissions(mut self, permissions: PermissionGate) -> Self {
        self.permissions = permissions;
        self
    }

    pub fn with_limits(mut self, limits: ToolLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Sets the run's wall-clock deadline. Background jobs cap their
    /// per-command timeout by the time remaining, and the loop checks the same
    /// deadline at every turn boundary before starting another model request.
    /// A command is never killed mid-write by this check; the session log stays
    /// complete either way.
    pub fn with_deadline(mut self, deadline: Option<Instant>) -> Self {
        self.limits.deadline = deadline;
        self
    }

    /// Enables progress accounting, the selected stall rules, the soft turn
    /// budget and the premature-finish guard. A config with every field zero
    /// (the default) leaves normal chat unchanged.
    pub fn with_budget(mut self, config: BudgetConfig) -> Self {
        self.budget = BudgetState::new(config);
        self
    }

    /// Shorthand for [`Harness::with_budget`] with the benchmark preset:
    /// no-progress 8 turns, identical calls 3, unshrunk test failures 3,
    /// reserve 5 turns, premature-finish guard on.
    pub fn with_budget_guard(self) -> Self {
        self.with_budget(BudgetConfig::benchmark())
    }

    pub fn budget_config(&self) -> &BudgetConfig {
        self.budget.config()
    }

    pub fn progress(&self) -> &ProgressCounters {
        self.budget.counters()
    }

    pub fn with_max_turns(mut self, max_turns: usize) -> Self {
        self.max_turns = max_turns;
        self
    }

    pub(crate) fn enable_source_locations(&mut self) {
        self.source_locations = Some(SourceLocations::default());
    }

    pub(crate) fn partial_source_locations(&self) -> Option<String> {
        self.source_locations
            .as_ref()
            .and_then(SourceLocations::render)
    }

    pub fn with_cancellation(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// Track visible test runs and inject one pre-final verification message at
    /// the first `EndTurn`. Benchmark adapters opt in; default chat does not.
    pub fn with_test_loop(mut self) -> Self {
        self.test_loop = true;
        self
    }

    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn session_mut(&mut self) -> &mut Session {
        &mut self.session
    }

    pub fn tools(&self) -> &Arc<ToolRegistry> {
        &self.tools
    }

    /// Latest visible-test status, or an empty status when no test command was
    /// recognised.
    pub fn test_status(&self) -> &TestStatus {
        self.session.test_status()
    }

    pub async fn run<F>(&mut self, input: &str, mut on_event: F) -> Result<RunOutcome, LlmError>
    where
        F: for<'a> FnMut(RunEvent<'a>),
    {
        let mut usage = Usage::default();
        let mut compaction_usage = Usage::default();
        let mut subagent_usage = Usage::default();
        let mut last: Option<Message> = None;

        if self.cancel.is_cancelled() {
            return Ok(self.outcome(
                0,
                usage,
                compaction_usage,
                subagent_usage,
                RunStop::Cancelled,
                None,
                last,
            ));
        }

        self.budget
            .start_task(self.workspace.root(), self.session.transcript_path());
        self.verify_prompted = false;
        self.last_check_duration = Duration::ZERO;
        self.session.invalidate_tests();
        self.inject_skills();
        self.inject_subagents();
        self.session_start_hooks().await;
        self.sync_plan_mode();
        self.sync_subagent_snapshot();

        let mut next_input = Some(input.to_owned());
        let mut recovery_sent = false;
        let mut reserve_sent = false;
        let mut length_recovery_sent = false;

        for turn in 1..=self.max_turns {
            if self.cancel.is_cancelled() {
                return Ok(self.outcome(
                    turn - 1,
                    usage,
                    compaction_usage,
                    subagent_usage,
                    RunStop::Cancelled,
                    None,
                    last,
                ));
            }
            if self.deadline_passed() {
                return Ok(self.outcome(
                    turn - 1,
                    usage,
                    compaction_usage,
                    subagent_usage,
                    RunStop::TaskTimeout,
                    Some(
                        "the task wall-clock deadline passed before the next model turn; \
                         the harness stopped at the turn boundary"
                            .to_owned(),
                    ),
                    last,
                ));
            }

            self.budget.begin_turn(self.workspace.root());

            let mut attempts = StepAttempts::managed(&self.retry);
            let outcome = loop {
                let result = self
                    .session
                    .step_streaming_cancellable(
                        next_input.as_deref(),
                        &self.cancel,
                        &mut attempts,
                        |event| match event {
                            StepEvent::Model(event) => on_event(RunEvent::Model(event)),
                            StepEvent::OverflowRetry { attempt, error } => {
                                report_retry(&mut on_event, attempt, Duration::ZERO, error)
                            }
                        },
                    )
                    .await;
                // Summary usage is accumulated by the session before it knows
                // whether the compaction will succeed. Drain it here so a
                // truncated, empty or unfit summary is still charged.
                compaction_usage += self.session.take_compaction_usage();
                for stats in self.session.take_compactions() {
                    on_event(RunEvent::Compacted {
                        reason: stats.reason,
                        before_messages: stats.before_messages,
                        after_messages: stats.after_messages,
                        kept_user_messages: stats.kept_user_messages,
                        estimated_tokens_before: stats.estimated_tokens_before,
                        estimated_tokens_after: stats.estimated_tokens_after,
                        memory: stats.memory,
                        summary_usage: stats.usage,
                    });
                }
                let retryable_error = match &result {
                    Ok(outcome) => outcome.error.as_ref(),
                    Err(StepError::Provider(error)) => Some(error),
                    Err(StepError::Other(_)) => None,
                };
                if !self.cancel.is_cancelled()
                    && let Some(error) = retryable_error
                    && let RetryDecision::Retry { after } =
                        self.retry.decide(error, attempts.attempts)
                {
                    report_retry(&mut on_event, attempts.attempts, after, error);
                    if !self.sleep_unless_cancelled(after).await {
                        let (turns, last) = match result {
                            Ok(outcome) => (turn, Some(outcome.message)),
                            Err(_) => (turn - 1, last),
                        };
                        return Ok(self.outcome(
                            turns,
                            usage,
                            compaction_usage,
                            subagent_usage,
                            RunStop::Cancelled,
                            None,
                            last,
                        ));
                    }
                    continue;
                }

                match result {
                    Ok(outcome) => break outcome,
                    Err(error) => {
                        if self.cancel.is_cancelled() {
                            return Ok(self.outcome(
                                turn - 1,
                                usage,
                                compaction_usage,
                                subagent_usage,
                                RunStop::Cancelled,
                                None,
                                last,
                            ));
                        }
                        // No RunOutcome exists to carry the spent side usage.
                        // Put it back so a budgeting caller can still drain and
                        // charge it after the error.
                        self.session.restore_compaction_usage(compaction_usage);
                        if let Some(rt) = &self.subagents {
                            rt.restore_usage(subagent_usage);
                        }
                        return Err(error.into_inner());
                    }
                }
            };

            usage += outcome.message.usage;
            let stop = outcome.message.stop.unwrap_or(StopReason::Error);
            let failed = outcome.message.error.is_some();
            let message = outcome.message.clone();
            last = Some(message);
            on_event(RunEvent::TurnFinished { turn, stop });

            if self.cancel.is_cancelled() {
                self.finish_turn_and_report(&mut on_event, None);
                return Ok(self.outcome(
                    turn,
                    usage,
                    compaction_usage,
                    subagent_usage,
                    RunStop::Cancelled,
                    None,
                    last,
                ));
            }

            if stop == StopReason::Aborted {
                self.finish_turn_and_report(&mut on_event, None);
                return Ok(self.outcome(
                    turn,
                    usage,
                    compaction_usage,
                    subagent_usage,
                    RunStop::Cancelled,
                    Some("The provider interrupted its response.".into()),
                    last,
                ));
            }

            if failed {
                self.finish_turn_and_report(&mut on_event, None);
                return Ok(self.outcome(
                    turn,
                    usage,
                    compaction_usage,
                    subagent_usage,
                    RunStop::Failed,
                    None,
                    last,
                ));
            }

            let msg = last.as_ref().expect("message was just stored");
            let calls = tool_calls(msg);
            let reasoning_only_limit = stop == StopReason::MaxTokens
                && calls.is_empty()
                && msg.text().trim().is_empty()
                && msg.parts.iter().any(|part| {
                    matches!(&part.content, Content::Reasoning { text, .. } if !text.trim().is_empty())
                });
            if reasoning_only_limit && !length_recovery_sent && turn < self.max_turns {
                length_recovery_sent = true;
                self.finish_turn_and_report(&mut on_event, None);
                self.session.push_message(Message::user(
                    "Your previous response hit the output length limit while reasoning before emitting a tool call or final answer. Keep reasoning brief and emit your concrete edit, test call, or final summary now."
                        .to_owned(),
                ));
                next_input = None;
                continue;
            }
            if let Some(detail) = incompatible_model_stop(stop, !calls.is_empty()) {
                self.finish_turn_and_report(&mut on_event, None);
                return Ok(self.outcome(
                    turn,
                    usage,
                    compaction_usage,
                    subagent_usage,
                    RunStop::Failed,
                    Some(detail.to_owned()),
                    last,
                ));
            }
            if calls.is_empty() {
                self.finish_turn_and_report(&mut on_event, None);
                self.budget.reconcile(self.workspace.root());
                self.refresh_verification();
                let status = self.session.test_status();
                let verified = status.last_outcome == Some(TestOutcome::Passed)
                    && status.unresolved.is_empty();
                let skip_late_verify = reserve_sent && turn + 1 >= self.max_turns;
                if self.test_loop
                    && !verified
                    && !self.verify_prompted
                    && !skip_late_verify
                    && turn < self.max_turns
                {
                    self.verify_prompted = true;
                    let status = self.session.test_status();
                    let tests_run = matches!(
                        status.last_outcome,
                        Some(TestOutcome::Passed | TestOutcome::Failed)
                    );
                    let last_failed = status.last_outcome == Some(TestOutcome::Failed);
                    let failing_tests = status.failing_tests.len();
                    let prompt = verification_prompt(status);
                    on_event(RunEvent::VerifyRequested {
                        tests_run,
                        last_failed,
                        failing_tests,
                    });
                    self.budget.note_verify_prompt();
                    self.session.push_message(Message::user(prompt));
                    next_input = None;
                    continue;
                }
                if let Some((stop, detail)) = self.premature_stop() {
                    return Ok(self.outcome(
                        turn,
                        usage,
                        compaction_usage,
                        subagent_usage,
                        stop,
                        Some(detail),
                        last,
                    ));
                }
                return Ok(self.outcome(
                    turn,
                    usage,
                    compaction_usage,
                    subagent_usage,
                    RunStop::EndTurn,
                    None,
                    last,
                ));
            }

            let mut results = Vec::with_capacity(calls.len());
            // One follow-up message per image-producing call, in call order.
            // A batch can run concurrently, so the images are collected from
            // the finished outcome, never from completion order.
            let mut image_messages: Vec<Vec<ImageAttachment>> = Vec::new();
            let mut cancelled = false;
            let mut index = 0;
            while index < calls.len() {
                if self.cancel.is_cancelled() {
                    cancelled = true;
                    for call in &calls[index..] {
                        results.push(cancelled_result(call));
                    }
                    break;
                }

                if calls[index].name == bounded_read::NAME && self.owns_bounded_list_read() {
                    results.push(
                        self.run_bounded_list_read(&calls[index], &mut on_event)
                            .await,
                    );
                    index += 1;
                    cancelled = self.cancel.is_cancelled();
                    continue;
                }

                if self.tool_mode != ToolMode::Direct
                    && matches!(
                        calls[index].name.as_str(),
                        code_mode::SCRIPT | code_mode::CATALOG
                    )
                {
                    results.push(
                        self.run_code_call(&calls[index], &mut image_messages, &mut on_event)
                            .await,
                    );
                    index += 1;
                    // The next iteration supplies cancelled results for pending calls.
                    cancelled = self.cancel.is_cancelled();
                    continue;
                }

                let end = self.parallel_batch_end(&calls, index);

                let mut batch = Vec::with_capacity(end - index);
                let mut stopped = false;
                for call in &calls[index..end] {
                    if self.cancel.is_cancelled() {
                        stopped = true;
                        break;
                    }
                    batch.push(self.prepare(call, &mut on_event).await);
                }

                run_batch_with_events(&mut batch, &mut self.subagent_rx, &mut on_event).await;
                if let Some(rt) = &self.subagents {
                    for record in rt.take_records() {
                        self.session.note_subagent(&record);
                    }
                    subagent_usage += rt.take_usage();
                }

                for prepared in batch {
                    let (part, images) = self.finish(prepared, &mut on_event);
                    results.push(part);
                    if !images.is_empty() {
                        image_messages.push(images);
                    }
                    index += 1;
                }

                if stopped || self.cancel.is_cancelled() {
                    cancelled = true;
                    for call in &calls[index..] {
                        results.push(cancelled_result(call));
                    }
                    break;
                }
            }

            self.session.note_timing(TimingPhase::ToolBatchReady);
            let mut message = Message::new(Role::User);
            message.parts = results;
            self.session.push_message(message);

            // A tool result is text on every protocol, so images travel in a
            // separate user message right after the results. A target that
            // cannot see images keeps the caption and replaces each image with
            // `[image omitted: <mime>]` during repair, the existing downgrade
            // path, which also records `RepairNote::DowngradedImage`.
            for images in image_messages {
                self.session.push_message(image_message(images));
            }
            // Committed to the next request's history, not a durability claim.
            self.session.note_timing(TimingPhase::ToolResultsCommitted);

            if cancelled {
                self.finish_turn_and_report(&mut on_event, None);
                return Ok(self.outcome(
                    turn,
                    usage,
                    compaction_usage,
                    subagent_usage,
                    RunStop::Cancelled,
                    None,
                    last,
                ));
            }

            let (workspace_after, paths) = self.budget.scan(self.workspace.root());
            if !paths.is_empty() {
                self.session.note_workspace_paths(paths);
            }
            self.finish_turn_and_report(&mut on_event, workspace_after);

            // A deadline that expires while tools run is still a graceful stop:
            // every call already has its result, so the transcript is complete.
            if self.deadline_passed() {
                return Ok(self.outcome(
                    turn,
                    usage,
                    compaction_usage,
                    subagent_usage,
                    RunStop::TaskTimeout,
                    Some(
                        "the task wall-clock deadline passed after the turn's tools \
                         finished; the harness stopped before another model request"
                            .to_owned(),
                    ),
                    last,
                ));
            }

            if let Some(detail) = self.budget.stall() {
                let message = detail.message();
                // Carry the diagnosis into history so a --resume retry sees
                // the same observation and next step the trace does.
                self.session
                    .push_message(Message::user(detail.history_message()));
                return Ok(self.outcome(
                    turn,
                    usage,
                    compaction_usage,
                    subagent_usage,
                    RunStop::Stalled(detail.signal),
                    Some(message),
                    last,
                ));
            }

            let turns_left = self.max_turns.saturating_sub(turn);
            if !recovery_sent && turns_left > 1 && self.budget.needs_recovery() {
                self.session.push_message(Message::user("The same check is not converging. Compare the latest failure with the last change, test a different hypothesis or narrow the reproducer. Do not repeat the same action without new evidence.".to_owned()));
                recovery_sent = true;
                self.budget.note_recovery_prompt();
            }
            let nearly_out_of_time = self.limits.deadline.is_some_and(|deadline| {
                deadline.saturating_duration_since(Instant::now())
                    <= self
                        .last_check_duration
                        .saturating_add(Duration::from_secs(15))
            });
            let config = self.budget.config();
            let effective_reserve = config.reserve_turns.min((self.max_turns / 4).max(1));
            if !reserve_sent
                && config.expect_tests
                && config.reserve_turns > 0
                && self.budget.has_changes()
                && turns_left > 0
                && (turns_left <= effective_reserve || nearly_out_of_time)
                && !matches!(
                    self.session.test_status().last_outcome,
                    Some(TestOutcome::Passed | TestOutcome::Failed)
                )
            {
                let how = match self.tool_mode {
                    ToolMode::Direct => "with bash",
                    ToolMode::CodeV1 | ToolMode::Hybrid => "with bash inside script",
                };
                self.session.push_message(Message::user(format!(
                    "Verification reserve: {turns_left} turns left. Review the retained change and run the narrowest relevant check {how} now. Preserve time for the result."
                )));
                reserve_sent = true;
                self.budget.note_recovery_prompt();
            }
            if !self.plan_mode
                && let Some(prompt) = self.budget.reserve_prompt(turns_left)
            {
                self.session.push_message(Message::user(prompt));
            }

            next_input = None;
        }

        Ok(self.outcome(
            self.max_turns,
            usage,
            compaction_usage,
            subagent_usage,
            RunStop::MaxTurns,
            None,
            last,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn outcome(
        &self,
        turns: usize,
        usage: Usage,
        compaction_usage: Usage,
        subagent_usage: Usage,
        stop: RunStop,
        stop_detail: Option<String>,
        last: Option<Message>,
    ) -> RunOutcome {
        let outcome = RunOutcome {
            turns,
            usage,
            compaction_usage,
            subagent_usage,
            stop,
            stop_detail,
            progress: self.budget.counters().clone(),
            last,
        };
        if let Some(sink) = self.session.event_sink() {
            sink.result(&outcome, self.tool_mode);
        }
        outcome
    }

    pub fn pending_effects(&self) -> &BTreeMap<String, String> {
        &self.uncertain_effects
    }

    /// The host has independently checked this action's outcome.
    pub fn resolve_effect(&mut self, id: &str) -> bool {
        let Some(tool) = self.uncertain_effects.remove(id) else {
            return false;
        };
        if let Some(sink) = self.session.event_sink() {
            sink.effect(id, &tool, false);
        }
        true
    }

    fn finish_turn_and_report<F>(&mut self, on_event: &mut F, workspace_after: Option<u64>)
    where
        F: for<'a> FnMut(RunEvent<'a>),
    {
        self.budget.finish_turn(workspace_after);
        if self.budget.is_enabled() {
            on_event(RunEvent::Progress {
                counters: self.budget.counters().clone(),
            });
        }
    }

    fn refresh_verification(&mut self) {
        let status = self.session.test_status();
        if !matches!(
            status.last_outcome,
            Some(TestOutcome::Passed | TestOutcome::Failed)
        ) {
            return;
        }
        if status.checked_revision.is_none()
            || status.checked_revision != self.budget.revision(self.workspace.root())
        {
            self.session.invalidate_tests();
            self.budget.changed();
        }
    }

    pub fn test_loop_enabled(&self) -> bool {
        self.test_loop
    }

    fn deadline_passed(&self) -> bool {
        self.limits
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// Rejects a model `EndTurn` that produced no mutation, or a mutated run
    /// that never ran a visible test while the adapter expected one. This is
    /// only consulted on `EndTurn`, so a failure or cancellation is never
    /// relabelled.
    fn premature_stop(&self) -> Option<(RunStop, String)> {
        let config = self.budget.config();
        if !config.premature_finish || self.plan_mode {
            return None;
        }
        if !self.budget.has_changes() {
            return Some((
                RunStop::PrematureFinish(PrematureReason::NoChanges),
                "premature finish (no_changes): the model ended the run without a \
                 retained workspace change. Cheapest next step: make the \
                 required edit, then run one narrow visible test."
                    .to_owned(),
            ));
        }
        if config.expect_tests
            && !matches!(
                self.session.test_status().last_outcome,
                Some(TestOutcome::Passed | TestOutcome::Failed)
            )
        {
            return Some((
                RunStop::PrematureFinish(PrematureReason::NoVisibleTest),
                "premature finish (no_visible_test): the model changed a file but ran \
                 no current, conclusive visible test, and the adapter discovered a test command for this \
                 repository. Cheapest next step: run the narrowest test that exercises \
                 the change, then finish."
                    .to_owned(),
            ));
        }
        None
    }

    /// Waits out a backoff, or returns `false` if the run was cancelled first.
    async fn sleep_unless_cancelled(&self, after: Duration) -> bool {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => false,
            () = tokio::time::sleep(after) => true,
        }
    }

    /// Appends the skill name/description listing once. The body stays unloaded.
    fn inject_skills(&mut self) {
        if self.skills_injected {
            return;
        }
        self.skills_injected = true;
        if let Some(listing) = self.skills.listing() {
            self.session.append_system(&listing);
        }
    }

    /// Appends the subagent catalog listing once when subagent spawning is active.
    fn inject_subagents(&mut self) {
        if self.subagents_injected {
            return;
        }
        self.subagents_injected = true;
        let Some(runtime) = &self.subagents else {
            return;
        };
        if !runtime.can_spawn() {
            return;
        }
        if let Some(listing) = runtime.catalog().listing(self.plan_mode) {
            self.session.append_system(&listing);
        }
    }

    /// Snapshots current parent settings into the subagent runtime so child
    /// harnesses always inherit up-to-date permissions, sandbox, and plan mode.
    fn sync_subagent_snapshot(&self) {
        let Some(runtime) = &self.subagents else {
            return;
        };
        runtime.sync_parent(ParentSnapshot {
            route: self.session.route.clone(),
            client: self.session.client.clone(),
            retry: self.retry.clone(),
            cache: self.session.cache.clone(),
            max_output_tokens: self.session.max_output_tokens,
            temperature: self.session.temperature,
            reasoning: self.session.reasoning,
            base_tools: Arc::clone(&self.base_tools),
            configured_tool_names: self
                .configured_tools
                .iter()
                .map(|spec| spec.name.clone())
                .collect(),
            permissions: self.permissions.clone(),
            workspace: self.workspace.clone(),
            limits: self.limits.clone(),
            skills: self.skills.clone(),
            hooks: self.hooks.clone(),
            hook_session_id: self.hook_session_id.clone(),
            sandbox: self.sandbox,
            plan_mode: self.plan_mode,
            tool_mode: self.tool_mode,
        });
    }

    /// Runs `SessionStart` hooks once. Their stdout is extra system text. A
    /// failing hook does not stop the session; the error is part of that text.
    async fn session_start_hooks(&mut self) {
        if self.session_hooks_started {
            return;
        }
        self.session_hooks_started = true;
        if let Some(extra) = self
            .hooks
            .session_start(
                &self.hook_session_id,
                self.workspace.root(),
                &self.hook_source,
                &self.cancel,
            )
            .await
        {
            self.session.append_system(&extra);
        }
    }

    /// Keeps `session.tools` aligned with `plan_mode`.
    fn sync_advertised_tools(&mut self) {
        if self.plan_mode {
            self.session.tools = self
                .configured_tools
                .iter()
                .filter(|spec| {
                    self.tools
                        .get(&spec.name)
                        .is_some_and(|tool| tool.allowed_in_plan_mode())
                })
                .cloned()
                .collect();
        } else {
            self.session.tools = self.configured_tools.clone();
        }
        if self.tool_mode != ToolMode::Direct {
            let script_tools = self.script_tools();
            self.session.tools.retain(|spec| {
                !matches!(spec.name.as_str(), code_mode::SCRIPT | code_mode::CATALOG)
                    && !script_tools.iter().any(|tool| tool.name == spec.name)
            });
            if !script_tools.is_empty() {
                self.session.tools.extend(code_mode::specs(&script_tools));
            }
        }
        if self.can_list_read() {
            self.session.tools.push(bounded_read::spec());
        }
    }

    fn owns_bounded_list_read(&self) -> bool {
        self.bounded_list_read
            && self.tools.get(bounded_read::NAME).is_none()
            && !self
                .configured_tools
                .iter()
                .any(|spec| spec.name == bounded_read::NAME)
    }

    fn can_list_read(&self) -> bool {
        self.owns_bounded_list_read()
            && !self.plan_mode
            && ["glob", "read"].iter().all(|name| {
                self.configured_tools.iter().any(|spec| spec.name == *name)
                    && self
                        .tools
                        .get(name)
                        .is_some_and(|tool| tool.read_only() && tool.bounded_read_compatible())
            })
    }

    fn stays_native(&self, name: &str) -> bool {
        (name == bounded_read::NAME && self.owns_bounded_list_read())
            || (self.tool_mode == ToolMode::Hybrid
                && matches!(name, "edit" | "write" | "apply_patch"))
            || code_mode::stays_native(name)
            || self.native_tools.contains(name)
    }

    fn script_tool_in_scope(&self, name: &str) -> bool {
        !self.stays_native(name)
            && self.configured_tools.iter().any(|spec| spec.name == name)
            && self
                .tools
                .get(name)
                .is_some_and(|tool| !self.plan_mode || tool.allowed_in_plan_mode())
    }

    fn script_tool_blocked_by_plan_mode(&self, name: &str) -> bool {
        self.plan_mode
            && !self.stays_native(name)
            && self.configured_tools.iter().any(|spec| spec.name == name)
            && self
                .tools
                .get(name)
                .is_some_and(|tool| !tool.allowed_in_plan_mode())
    }

    fn script_tools(&self) -> Vec<ToolSpec> {
        self.configured_tools
            .iter()
            .filter(|spec| self.script_tool_in_scope(&spec.name))
            .cloned()
            .collect()
    }

    fn tool_mode_prompt(&self) -> Option<String> {
        if self.tool_mode == ToolMode::Direct {
            return None;
        }
        let script_names: Vec<&str> = self
            .configured_tools
            .iter()
            .filter(|spec| self.script_tool_in_scope(&spec.name))
            .map(|spec| spec.name.as_str())
            .collect();
        if script_names.is_empty() {
            return None;
        }
        let native_names: Vec<&str> = self
            .session
            .tools
            .iter()
            .map(|spec| spec.name.as_str())
            .filter(|name| !matches!(*name, code_mode::SCRIPT | code_mode::CATALOG))
            .collect();
        let script_list = script_names.join(", ");
        let native_list = native_names.join(", ");
        let native_noun = if native_names.len() == 1 {
            "a top-level tool"
        } else {
            "top-level tools"
        };
        let note = match self.tool_mode {
            ToolMode::Direct => return None,
            ToolMode::CodeV1 if native_names.is_empty() => format!(
                "Tool routing (code mode): Workspace tools ({script_list}) are only callable inside `script` via `tool(name, args)`, `tools.<name>(args)`, or `batch([...])`. Do not call them as top-level tools; batch independent calls in one script."
            ),
            ToolMode::CodeV1 => format!(
                "Tool routing (code mode): Call {native_list} directly as {native_noun}. Workspace tools ({script_list}) are only callable inside `script` via `tool(name, args)`, `tools.<name>(args)`, or `batch([...])`. Do not call them as top-level tools; batch independent calls in one script."
            ),
            ToolMode::Hybrid if native_names.is_empty() => format!(
                "Tool routing (hybrid mode): Workspace tools ({script_list}) are only callable inside `script` via `tool(name, args)`, `tools.<name>(args)`, or `batch([...])`. Do not call them as top-level tools."
            ),
            ToolMode::Hybrid => format!(
                "Tool routing (hybrid mode): Call {native_list} directly as {native_noun}. Workspace tools ({script_list}) are only callable inside `script` via `tool(name, args)`, `tools.<name>(args)`, or `batch([...])` — never call them as top-level tools."
            ),
        };
        Some(note)
    }

    fn sync_tool_mode_prompt(&mut self) {
        let next = self.tool_mode_prompt();
        if self.tool_mode_prompt_in_system == next {
            return;
        }
        let saved_plan = self.plan_prompt_in_system.take();
        if let Some(plan) = &saved_plan {
            strip_system_suffix(&mut self.session.system, plan);
        }
        if let Some(old) = self.tool_mode_prompt_in_system.take() {
            strip_system_suffix(&mut self.session.system, &old);
        }
        if let Some(prompt) = &next {
            self.session.append_system(prompt);
            self.tool_mode_prompt_in_system = Some(prompt.clone());
        }
        if let Some(plan) = saved_plan {
            self.session.append_system(&plan);
            self.plan_prompt_in_system = Some(plan);
        }
    }

    /// Applies plan-mode tool filtering and injects one transition notice
    /// whenever plan mode enters or exits.
    fn sync_plan_mode(&mut self) {
        self.sync_advertised_tools();
        self.sync_tool_mode_prompt();
        let bash_available = self.session.tools.iter().any(|spec| spec.name == "bash")
            || (self.tool_mode != ToolMode::Direct && self.script_tool_in_scope("bash"));
        let prompt = self
            .plan_mode_prompt_override
            .as_deref()
            .unwrap_or_else(|| plan_mode_prompt(bash_available));
        match (self.plan_mode, self.plan_mode_announced) {
            (true, None) if self.session.history.is_empty() => {
                self.session.append_system(prompt);
                self.plan_prompt_in_system = Some(prompt.to_owned());
                self.plan_mode_announced = Some(true);
            }
            (true, None | Some(false)) => {
                self.session
                    .push_message(Message::user(format!("[plan mode]\n{}", prompt.trim())));
                self.plan_mode_announced = Some(true);
            }
            (false, Some(true)) => {
                if let Some(appended) = self.plan_prompt_in_system.take() {
                    strip_system_suffix(&mut self.session.system, &appended);
                }
                self.session.push_message(Message::user(format!(
                    "[plan mode]\n{PLAN_MODE_OFF_NOTICE}"
                )));
                self.plan_mode_announced = Some(false);
            }
            _ => {}
        }
    }

    /// Whether `call` names a registered tool that may run beside another.
    fn is_parallel_safe(&self, call: &ToolCall) -> bool {
        if (call.name == bounded_read::NAME && self.owns_bounded_list_read())
            || (self.tool_mode != ToolMode::Direct
                && matches!(call.name.as_str(), code_mode::SCRIPT | code_mode::CATALOG))
        {
            return false;
        }
        self.tools
            .get(&call.name)
            .is_some_and(|tool| tool.parallel_safe())
    }

    async fn run_bounded_list_read<F>(&mut self, call: &ToolCall, on_event: &mut F) -> Part
    where
        F: for<'a> FnMut(RunEvent<'a>),
    {
        if !self.can_list_read() || !self.session.tools.iter().any(|spec| spec.name == call.name) {
            return Part::tool_result(
                call.id.clone(),
                r#"{"status":"unavailable","files":[]}"#,
                true,
            );
        }
        let summary = "Listing and reading scoped records";
        let start = Instant::now();
        on_event(RunEvent::ToolStarted {
            call_id: call.id.as_str(),
            name: &call.name,
            summary,
            arguments: if call.arguments.len() <= 2_048 {
                &call.arguments
            } else {
                "{}"
            },
        });
        let limit = self
            .limits
            .max_output_bytes
            .min(bounded_read::MAX_RESULT_BYTES);
        let cancel = self.cancel.child_token();
        let _guard = cancel.clone().drop_guard();
        let mut files = Vec::new();
        let mut children = 0usize;
        let (status, reason) = if limit < 256 {
            ("failed", Some("result_limit"))
        } else {
            match bounded_read::Selection::parse(&call.arguments) {
                Err(reason) => ("failed", Some(reason)),
                Ok(selection) => {
                    let scope = selection.approval_arguments();
                    let prompt = selection.approval_summary();
                    let decision = tokio::select! {
                        biased;
                        () = cancel.cancelled() => PermissionDecision::deny("cancelled"),
                        result = self.permissions.check(bounded_read::NAME, &prompt, &scope, &cancel) => result,
                    };
                    if cancel.is_cancelled() {
                        ("cancelled", Some("scope_approval_stopped"))
                    } else if !decision.is_allowed() {
                        ("denied", Some("scope_not_approved"))
                    } else {
                        let now = Instant::now();
                        let deadline = now + self.limits.timeout.min(Duration::from_secs(15));
                        let deadline = self
                            .limits
                            .deadline
                            .map_or(deadline, |run| deadline.min(run));
                        let disk_timer = cancel.clone();
                        tokio::spawn(async move {
                            tokio::select! {
                                () = disk_timer.cancelled() => {}
                                () = tokio::time::sleep_until(deadline.into()) => disk_timer.cancel(),
                            }
                        });
                        if self.deadline_passed() {
                            cancel.cancel();
                        }
                        self.read_scoped_files(
                            &call.id,
                            selection,
                            &mut files,
                            &mut children,
                            limit,
                            &cancel,
                            on_event,
                        )
                        .await
                    }
                }
            }
        };
        let output =
            serde_json::json!({"status": status, "reason": reason, "files": files}).to_string();
        let error = !matches!(status, "complete" | "no_match");
        on_event(RunEvent::ToolFinished {
            call_id: call.id.as_str(),
            name: &call.name,
            is_error: error,
            effect_unknown: false,
            summarizes_children: children > 0,
            observed_file_change: None,
            preview: summary,
            output: &output,
            images: &[],
            duration_ms: u64::try_from(start.elapsed().as_millis()).ok(),
        });
        Part::tool_result(call.id.clone(), output, error)
    }

    #[allow(clippy::too_many_arguments)]
    async fn read_scoped_files<F>(
        &mut self,
        id: &ToolCallId,
        selection: bounded_read::Selection,
        files: &mut Vec<bounded_read::Evidence>,
        children: &mut usize,
        limit: usize,
        cancel: &CancellationToken,
        on_event: &mut F,
    ) -> (&'static str, Option<&'static str>)
    where
        F: for<'a> FnMut(RunEvent<'a>),
    {
        let scan = Arc::new(std::sync::Mutex::new(None));
        let listing = ToolCall {
            id: ToolCallId::new(format!("{}/list_read/list", id.as_str())),
            name: "glob".to_owned(),
            arguments: selection.listing_arguments().to_string(),
        };
        *children += 1;
        let listing_result = self
            .bounded_leaf(
                &listing,
                bounded_read::Leaf::List(selection, Arc::clone(&scan)),
                cancel,
                on_event,
            )
            .await;
        if let Err(status) = listing_result {
            return status;
        }
        let found = scan.lock().ok().and_then(|mut slot| slot.take());
        let Some(found) = found else {
            return ("failed", Some("listing_receipt_missing"));
        };
        if cancel.is_cancelled() {
            return ("cancelled", Some("listing_stopped"));
        }
        if found.is_empty() {
            return ("no_match", None);
        }

        let mut remaining = bounded_read::MAX_IO_BYTES;
        for index in 0..found.len() {
            if remaining == 0 {
                return ("partial", Some("total_io_limit"));
            }
            if cancel.is_cancelled() {
                return ("cancelled", Some("read_stopped"));
            }
            let path = found.path(index);
            let call = ToolCall {
                id: ToolCallId::new(format!("{}/list_read/{}", id.as_str(), index + 1)),
                name: "read".to_owned(),
                arguments: serde_json::json!({"path": path}).to_string(),
            };
            *children += 1;
            match self
                .bounded_leaf(
                    &call,
                    bounded_read::Leaf::Read(Arc::clone(&found), index, remaining),
                    cancel,
                    on_event,
                )
                .await
            {
                Ok(text) => {
                    remaining -= text.len();
                    files.push(bounded_read::Evidence { path, text });
                    // Include JSON escaping, filename overhead, and space for
                    // a typed failure rather than truncating a complete result.
                    if serde_json::to_vec(files).map_or(true, |data| data.len() > limit - 160) {
                        files.pop();
                        return (
                            if files.is_empty() {
                                "failed"
                            } else {
                                "partial"
                            },
                            Some("result_limit"),
                        );
                    }
                }
                Err((status, reason)) => {
                    return (
                        if files.is_empty() || status == "cancelled" {
                            status
                        } else {
                            "partial"
                        },
                        reason,
                    );
                }
            }
        }
        if cancel.is_cancelled() {
            return ("cancelled", Some("read_stopped"));
        }
        ("complete", None)
    }

    async fn bounded_leaf<F>(
        &mut self,
        call: &ToolCall,
        leaf: bounded_read::Leaf,
        cancel: &CancellationToken,
        on_event: &mut F,
    ) -> Result<String, (&'static str, Option<&'static str>)>
    where
        F: for<'a> FnMut(RunEvent<'a>),
    {
        let prepared = self
            .prepare_dispatch_with(call, cancel, Some(leaf), on_event)
            .await;
        let mut one = [prepared];
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                one[0].future = None;
                one[0].outcome = Some(ToolOutcome::error("cancelled"));
            }
            () = run_batch(&mut one) => {}
        }
        let [prepared] = one;
        let denied = prepared.permission_denied;
        let complete_text = prepared
            .outcome
            .as_ref()
            .filter(|outcome| !outcome.is_error)
            .map(|outcome| outcome.text.clone());
        let recorded = self.observe_tool(prepared, None, on_event);
        if cancel.is_cancelled() {
            return Err(("cancelled", Some("leaf_stopped")));
        }
        if denied {
            return Err(("denied", Some("leaf_denied")));
        }
        if recorded.is_error {
            // Do not echo arbitrary policy, hook, or source strings to the
            // parent result. Retain only fixed coarse leaf reason codes.
            let reason = match recorded.text.as_str() {
                "ignore_policy_requires_ordinary_tools" => "ignore_policy_requires_ordinary_tools",
                "ignore_policy_unavailable" => "ignore_policy_unavailable",
                "protected_or_ambiguous_path" => "protected_or_ambiguous_path",
                "not_regular_file" => "not_regular_file",
                "ambiguous_filename" => "ambiguous_filename",
                "not_utf8_text" => "not_utf8_text",
                "scan_limit" => "scan_limit",
                "match_limit" => "match_limit",
                "file_limit" => "file_limit",
                "total_io_limit" => "total_io_limit",
                "aliased_file" | "aliased_or_changed_file" => "aliased_or_changed_file",
                _ => "leaf_failed",
            };
            return Err(("failed", Some(reason)));
        }
        complete_text.ok_or(("failed", Some("read_receipt_missing")))
    }

    async fn run_code_call<F>(
        &mut self,
        call: &ToolCall,
        image_messages: &mut Vec<Vec<ImageAttachment>>,
        on_event: &mut F,
    ) -> Part
    where
        F: for<'a> FnMut(RunEvent<'a>),
    {
        if !self.session.tools.iter().any(|spec| spec.name == call.name) {
            return Part::tool_result(
                call.id.clone(),
                "code mode tools are unavailable in this scope",
                true,
            );
        }
        let parsed_args = serde_json::from_str::<serde_json::Value>(&call.arguments);
        let summary = code_call_summary(&call.name, parsed_args.as_ref().ok()).to_owned();
        let started = Instant::now();
        on_event(RunEvent::ToolStarted {
            call_id: call.id.as_str(),
            name: &call.name,
            summary: &summary,
            arguments: &call.arguments,
        });
        let mut child_calls = 0usize;
        let outcome = match parsed_args {
            Ok(args) if call.name == code_mode::SCRIPT => match parse_script_code(&args) {
                Ok(code) => {
                    self.run_script(
                        &call.id,
                        code.to_owned(),
                        &mut child_calls,
                        image_messages,
                        on_event,
                    )
                    .await
                }
                Err(msg) => ToolOutcome::error(msg),
            },
            Ok(args) => self.script_catalog(&args),
            Err(_) => ToolOutcome::error("expected a JSON object with the tool's arguments"),
        };
        let limit = if call.name == code_mode::SCRIPT {
            self.limits
                .max_output_bytes
                .min(code_mode::MAX_RESULT_BYTES)
        } else {
            self.limits.max_output_bytes
        };
        let output = code_mode::bounded_output(&outcome.text, limit);
        if child_calls == 0 {
            self.budget.observe_call(
                &call.name,
                &call.arguments,
                &summary,
                &output,
                outcome.is_error,
                None,
            );
        }
        on_event(RunEvent::ToolFinished {
            call_id: call.id.as_str(),
            name: &call.name,
            is_error: outcome.is_error,
            effect_unknown: outcome.effect_unknown,
            summarizes_children: child_calls > 0,
            observed_file_change: None,
            preview: &preview(&output, 160),
            output: &output,
            images: &[],
            duration_ms: u64::try_from(started.elapsed().as_millis()).ok(),
        });
        Part::tool_result(call.id.clone(), output, outcome.is_error)
    }

    fn script_catalog(&self, args: &serde_json::Value) -> ToolOutcome {
        code_mode::catalog_lookup(&self.script_tools(), args)
    }

    async fn run_script<F>(
        &mut self,
        id: &ToolCallId,
        code: String,
        count: &mut usize,
        image_messages: &mut Vec<Vec<ImageAttachment>>,
        on_event: &mut F,
    ) -> ToolOutcome
    where
        F: for<'a> FnMut(RunEvent<'a>),
    {
        let deadline = Instant::now() + code_mode::TIMEOUT.min(self.limits.timeout);
        let deadline = self
            .limits
            .deadline
            .map_or(deadline, |run| run.min(deadline));
        let cancel = self.cancel.child_token();
        let _cleanup = cancel.clone().drop_guard();
        let timer_cancel = cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = timer_cancel.cancelled() => {}
                () = tokio::time::sleep_until(deadline.into()) => timer_cancel.cancel(),
            }
        });
        let tool_names: Vec<String> = self
            .script_tools()
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        let (send, mut receive) = mpsc::channel(1);
        let worker_cancel = cancel.clone();
        let mut worker = tokio::task::spawn_blocking(move || {
            code_mode::execute(&code, &tool_names, send, worker_cancel, deadline)
        });
        let mut unknown_child = false;
        let result = loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    // The worker can be waiting for the host. Dropping the receiver
                    // releases it; the interpreter also checks cancellation itself.
                    break Err(if self.cancel.is_cancelled() { "cancelled" } else { "deadline reached" }.to_owned());
                }
                result = &mut worker => {
                    break result.unwrap_or_else(|_| Err("interpreter stopped unexpectedly".to_owned()));
                }
                Some(request) = receive.recv() => {
                    if *count + request.calls.len() > code_mode::MAX_CALLS {
                        break Err(format!("the {}-child-call limit was reached", code_mode::MAX_CALLS));
                    }
                    let outcomes = self
                        .dispatch_script_batch(id, count, request.calls, &cancel, image_messages, on_event)
                        .await;
                    unknown_child |= outcomes.iter().any(|result| result.effect_unknown);
                    let _ = request.reply.send(outcomes);
                }
            }
        };
        // Only the parent result reaches model history. Don't let a script
        // swallow an uncertain child, or leak its hidden output to the model.
        if unknown_child {
            let detail = match result {
                Ok(text) => format!("A script tool had an uncertain result. Script output: {text}"),
                Err(error) => format!("Script stopped after {count} child call(s): {error}"),
            };
            return ToolOutcome::unknown_effect(detail);
        }
        match result {
            Ok(text) => ToolOutcome::ok(text),
            Err(error) => ToolOutcome::error(format!(
                "script stopped after {count} child call(s): {error}"
            )),
        }
    }

    async fn dispatch_script_batch<F>(
        &mut self,
        parent: &ToolCallId,
        count: &mut usize,
        calls: Vec<code_mode::Invocation>,
        cancel: &CancellationToken,
        image_messages: &mut Vec<Vec<ImageAttachment>>,
        on_event: &mut F,
    ) -> Vec<ToolOutcome>
    where
        F: for<'a> FnMut(RunEvent<'a>),
    {
        let calls: Vec<_> = calls
            .into_iter()
            .map(|call| {
                *count += 1;
                ToolCall {
                    id: ToolCallId::new(format!("{}/script/{count}", parent.as_str())),
                    name: call.name,
                    arguments: call.args.to_string(),
                }
            })
            .collect();
        let mut results = Vec::with_capacity(calls.len());
        let mut index = 0;
        while index < calls.len() {
            let end = self.parallel_batch_end(&calls, index);
            let mut batch = Vec::with_capacity(end - index);
            for call in &calls[index..end] {
                let refused = if cancel.is_cancelled() {
                    Some("cancelled before execution".to_owned())
                } else if self.script_tool_blocked_by_plan_mode(&call.name) {
                    Some(format!(
                        "plan mode: `{}` is disabled while plan mode is active; \
                         use inspection tools or turn plan mode off before making changes",
                        call.name
                    ))
                } else if self.stays_native(&call.name)
                    && self
                        .configured_tools
                        .iter()
                        .any(|spec| spec.name == call.name)
                {
                    Some(format!(
                        "`{}` is a top-level tool and cannot be called inside `script`; call `{}` directly",
                        call.name, call.name
                    ))
                } else if !self.script_tool_in_scope(&call.name) {
                    Some(
                        "tool is not available inside script; call script_tools for the allowed tools"
                            .to_owned(),
                    )
                } else {
                    None
                };
                batch.push(if let Some(message) = refused {
                    PreparedCall::immediate(call, ToolOutcome::error(message), false, String::new())
                } else {
                    self.prepare_dispatch(call, cancel, on_event).await
                });
            }
            run_batch(&mut batch).await;
            for prepared in batch {
                let call_arguments = prepared.arguments.clone();
                let mut record = ScriptToolRecord {
                    parent_call_id: parent.as_str().to_owned(),
                    call_id: prepared.call_id.as_str().to_owned(),
                    name: prepared.name.clone(),
                    is_error: false,
                    duration_ms: prepared.started_at.map_or(0, |start| {
                        u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
                    }),
                    files: Vec::new(),
                    command: None,
                };
                let outcome = self.observe_tool(
                    prepared,
                    Some(self.limits.max_output_bytes.min(code_mode::MAX_TOOL_BYTES)),
                    on_event,
                );
                let mut child_facts = crate::working_memory::ObservedFacts::default();
                child_facts.observe_tool_call(
                    &record.name,
                    &call_arguments,
                    &outcome.text,
                    outcome.is_error,
                );
                record.is_error = outcome.is_error;
                record.files = child_facts.files;
                record.command = child_facts.commands.into_iter().next();
                self.session.note_script_tool(&record);
                if !outcome.images.is_empty() {
                    image_messages.push(outcome.images);
                }
                results.push(ToolOutcome {
                    images: Vec::new(),
                    ..outcome
                });
            }
            index = end;
        }
        results
    }

    fn parallel_batch_end(&self, calls: &[ToolCall], index: usize) -> usize {
        let mut mutations = HashSet::new();
        let mut end = index;
        for call in &calls[index..] {
            if !self.is_parallel_safe(call) {
                break;
            }
            // An identical possible mutation must observe the prior result
            // before it starts. Unrelated calls and reads can still overlap.
            if let Some(tool) = self.tools.get(&call.name)
                && !tool.read_only()
                && let Ok(args) = parse_arguments(&call.arguments)
                && !mutations.insert((&call.name, tool.effect_arguments(args)))
            {
                break;
            }
            end += 1;
        }
        end.max(index + 1)
    }

    /// Resolves, announces, parses and permission-checks one call. The result
    /// is either immediate (unknown, malformed, denied) or an execution future
    /// that `run_batch` polls beside the other prepared futures.
    async fn prepare<F>(&self, call: &ToolCall, on_event: &mut F) -> PreparedCall
    where
        F: for<'a> FnMut(RunEvent<'a>),
    {
        if self.tool_mode != ToolMode::Direct
            && !self.session.tools.iter().any(|spec| spec.name == call.name)
        {
            let message = if self.script_tool_in_scope(&call.name) {
                let mode = match self.tool_mode {
                    ToolMode::Hybrid => "hybrid mode",
                    _ => "code mode",
                };
                format!(
                    "`{}` is only available inside script in {mode}; call it via `script` using `tools.{}(args)` or `tool(\"{}\", args)`.",
                    call.name, call.name, call.name
                )
            } else {
                "this tool is not available in the current tool scope".to_owned()
            };
            return PreparedCall::immediate(
                call,
                ToolOutcome::error(message),
                false,
                String::new(),
            );
        }
        self.prepare_dispatch(call, &self.cancel, on_event).await
    }

    async fn prepare_dispatch<F>(
        &self,
        call: &ToolCall,
        cancel: &CancellationToken,
        on_event: &mut F,
    ) -> PreparedCall
    where
        F: for<'a> FnMut(RunEvent<'a>),
    {
        self.prepare_dispatch_with(call, cancel, None, on_event)
            .await
    }

    async fn prepare_dispatch_with<F>(
        &self,
        call: &ToolCall,
        cancel: &CancellationToken,
        bounded_leaf: Option<bounded_read::Leaf>,
        on_event: &mut F,
    ) -> PreparedCall
    where
        F: for<'a> FnMut(RunEvent<'a>),
    {
        let Some(tool) = self.tools.get(&call.name) else {
            let available = self.tools.names().join(", ");
            return PreparedCall::immediate(
                call,
                ToolOutcome::error(format!(
                    "unknown tool `{}`; available tools: {available}",
                    call.name
                )),
                false,
                preview(&call.arguments, 140),
            );
        };

        let arguments = match parse_arguments(&call.arguments) {
            Ok(arguments) => arguments,
            Err(message) => {
                return PreparedCall::immediate(
                    call,
                    ToolOutcome::error(message),
                    false,
                    preview(&call.arguments, 140),
                );
            }
        };

        let summary = tool.summarize(&arguments);
        let test_command = (call.name == "bash")
            .then(|| test_command(&arguments))
            .flatten()
            .map(|command| {
                let cwd = arguments
                    .get("workdir")
                    .and_then(|v| v.as_str())
                    .map(|dir| self.workspace.root().join(dir))
                    .or_else(|| self.session_state.as_ref()?.bash_cwd())
                    .filter(|dir| dir.is_dir());
                match cwd
                    .as_deref()
                    .and_then(|path| path.strip_prefix(self.workspace.root()).ok())
                {
                    Some(path) if !path.as_os_str().is_empty() => {
                        format!("[cwd: {}] {command}", path.display())
                    }
                    _ => command,
                }
            });
        on_event(RunEvent::ToolStarted {
            call_id: call.id.as_str(),
            name: &call.name,
            summary: &summary,
            arguments: &call.arguments,
        });

        if self.plan_mode && !tool.allowed_in_plan_mode() {
            return PreparedCall::immediate(
                call,
                ToolOutcome::error(format!(
                    "plan mode: `{}` is disabled while plan mode is active; \
                     use inspection tools or turn plan mode off before making changes",
                    call.name
                )),
                true,
                summary,
            );
        }

        // A provider can issue the same operation with a fresh call ID even
        // after the tool explicitly warned it that the outcome was unknown.
        // Refuse before asking for permission or running another tool hook.
        if !self.uncertain_effects.is_empty()
            && self.uncertain_effects.contains_key(&effect_id(
                &call.name,
                &tool.effect_arguments(arguments.clone()),
            ))
        {
            return PreparedCall::immediate(
                call,
                ToolOutcome::unknown_effect(
                    "An identical call was not repeated in this run. Resolve the earlier outcome before retrying.",
                ),
                true,
                summary,
            );
        }

        let permission_summary = if call.name == "bash" || call.name == "jobs" {
            let cwd = arguments
                .get("workdir")
                .and_then(|v| v.as_str())
                .map(|dir| self.workspace.root().join(dir))
                .or_else(|| {
                    (call.name == "bash")
                        .then(|| self.session_state.as_ref()?.bash_cwd())
                        .flatten()
                })
                .unwrap_or_else(|| self.workspace.root().to_path_buf());
            format!(
                "workspace {} | cwd {} | sandbox requested: {} | plan: {}",
                self.workspace.root().display(),
                cwd.display(),
                self.sandbox,
                self.plan_mode
            )
        } else if call.name == "read" {
            format!("{} in {}", summary, self.workspace.root().display())
        } else {
            summary.clone()
        };
        let permission = tokio::select! {
            biased;
            () = cancel.cancelled() => PermissionDecision::deny("cancelled"),
            decision = self.permissions.check(&call.name, &permission_summary, &arguments, cancel) => decision,
        };
        match permission {
            PermissionDecision::Deny { reason } => {
                let mut result = PreparedCall::immediate(
                    call,
                    ToolOutcome::error(format!("permission denied: {reason}")),
                    true,
                    summary,
                );
                result.permission_denied = true;
                result
            }
            PermissionDecision::Allow => {
                let cancel = cancel.clone();
                let run_cancel = self.cancel.clone();
                let limits = self.limits.clone();
                let context = ToolContext {
                    workspace: self.workspace.clone(),
                    cancel: cancel.clone(),
                    limits: limits.clone(),
                    session_state: self.session_state.clone(),
                    sandbox: self.sandbox,
                    plan_mode: self.plan_mode,
                };
                let hooks = self.hooks.clone();
                let hook_cwd = self.workspace.root().to_path_buf();
                let hook_session = self.hook_session_id.clone();
                let tool_name = call.name.clone();
                let call_id = call.id.as_str().to_owned();
                let hook_input = arguments.clone();
                let raw_evidence = bounded_leaf.is_some();
                let future = Box::pin(async move {
                    if cancel.is_cancelled() {
                        return ToolOutcome::error("cancelled before execution");
                    }
                    let hook_call = ToolHook {
                        session_id: &hook_session,
                        cwd: &hook_cwd,
                        tool: &tool_name,
                        tool_use_id: &call_id,
                        tool_input: &hook_input,
                        cancel: &cancel,
                    };
                    if let Err(message) = hooks.pre_tool(&hook_call).await {
                        return ToolOutcome::error(message);
                    }
                    // The biased select can cancel even before it first
                    // polls the tool. Only execution actually entered loses
                    // the assurance that nothing could have committed.
                    let execution_started = AtomicBool::new(false);
                    let execution_failure = |message: String| {
                        if tool.read_only() || !execution_started.load(Ordering::Relaxed) {
                            ToolOutcome::error(message)
                        } else {
                            ToolOutcome::unknown_effect(message)
                        }
                    };
                    let cancelled = || {
                        if !execution_started.load(Ordering::Relaxed) {
                            ToolOutcome::error("cancelled before execution")
                        } else if run_cancel.is_cancelled() {
                            if tool.read_only() {
                                ToolOutcome::error("cancelled")
                            } else {
                                execution_failure("cancelled during tool execution".into())
                            }
                        } else {
                            // A script deadline can expire while a child is
                            // running, without cancelling the enclosing run.
                            execution_failure(
                                "script deadline reached during tool execution".into(),
                            )
                        }
                    };
                    let run_tool = async {
                        execution_started.store(true, Ordering::Relaxed);
                        if let Some(leaf) = bounded_leaf {
                            leaf.execute(&context).await
                        } else if tool_name == AGENT_TOOL_NAME
                            || tool_name == crate::subagent::SPAWN_TOOL_NAME
                        {
                            crate::subagent::PARENT_CALL_ID
                                .scope(call_id.clone(), tool.execute(arguments, &context))
                                .await
                        } else {
                            tool.execute(arguments, &context).await
                        }
                    };
                    let outcome = if let Some(timeout) = tool.timeout(&limits) {
                        let execution = tokio::time::timeout(timeout, run_tool);
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return cancelled(),
                            result = execution => match result {
                                Ok(outcome) => outcome,
                                Err(_) => execution_failure(format!(
                                    "tool timed out after {}ms",
                                    timeout.as_millis()
                                )),
                            },
                        }
                    } else {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return cancelled(),
                            outcome = run_tool => outcome,
                        }
                    };
                    if let Err(message) = hooks.post_tool(&hook_call, &outcome.text).await {
                        if raw_evidence {
                            return ToolOutcome::error("post_hook_failed");
                        }
                        let text = if outcome.text.is_empty() {
                            message
                        } else {
                            format!("{}\n\n{message}", outcome.text)
                        };
                        return ToolOutcome {
                            effect_unknown: outcome.effect_unknown,
                            ..ToolOutcome::error(text)
                        };
                    }
                    outcome
                });
                PreparedCall {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                    summary,
                    announced: true,
                    permission_denied: false,
                    raw_evidence,
                    outcome: None,
                    future: Some(future),
                    test_command,
                    started_at: Some(Instant::now()),
                }
            }
        }
    }

    fn finish<F>(
        &mut self,
        prepared: PreparedCall,
        on_event: &mut F,
    ) -> (Part, Vec<ImageAttachment>)
    where
        F: for<'a> FnMut(RunEvent<'a>),
    {
        let id = prepared.call_id.clone();
        let outcome = self.observe_tool(prepared, None, on_event);
        (
            Part::tool_result(id, outcome.text, outcome.is_error),
            outcome.images,
        )
    }

    fn observe_tool<F>(
        &mut self,
        prepared: PreparedCall,
        script_output_limit: Option<usize>,
        on_event: &mut F,
    ) -> ToolOutcome
    where
        F: for<'a> FnMut(RunEvent<'a>),
    {
        let ToolOutcome {
            text: raw_text,
            is_error,
            images,
            effect_unknown,
            observed_file_change,
        } = prepared
            .outcome
            .expect("every prepared call has an outcome before it is finished");
        if effect_unknown
            && let Some(tool) = self.tools.get(&prepared.name)
            && !tool.read_only()
            && let Ok(args) = parse_arguments(&prepared.arguments)
        {
            let id = effect_id(&prepared.name, &tool.effect_arguments(args));
            if self
                .uncertain_effects
                .insert(id.clone(), prepared.name.clone())
                .is_none()
                && let Some(sink) = self.session.event_sink()
            {
                sink.effect(&id, &prepared.name, true);
            }
        }
        let text = match script_output_limit {
            Some(limit) => code_mode::bounded_output(&raw_text, limit),
            None => truncate_output(&raw_text, self.limits.max_output_bytes),
        };
        if !is_error
            && !prepared.raw_evidence
            && let Some(locations) = &mut self.source_locations
        {
            locations.observe(
                self.workspace.root(),
                &prepared.name,
                &prepared.arguments,
                &text,
            );
        }
        let track = self.test_loop || self.budget.is_enabled();
        if track
            && (effect_unknown
                || observed_file_change.is_some()
                || matches!(prepared.name.as_str(), "write" | "edit" | "apply_patch") && !is_error)
        {
            self.session.invalidate_tests();
            self.budget.changed();
        } else if track
            && (prepared.name == "bash"
                || self
                    .tools
                    .get(&prepared.name)
                    .is_some_and(|tool| !tool.read_only()))
        {
            self.refresh_verification();
        }
        let test_run = if track {
            prepared.test_command.as_deref().map(|command| {
                let mut run = parse_test_output(command, &raw_text, is_error);
                if effect_unknown
                    || (is_error && !raw_text.starts_with("exit: ") && run.failing_tests.is_empty())
                {
                    run.outcome = TestOutcome::Unknown;
                }
                run
            })
        } else {
            None
        };
        if let Some(run) = &test_run {
            self.last_check_duration = prepared
                .started_at
                .map(|start| start.elapsed())
                .unwrap_or_default();
            let exit = raw_text
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("exit: "))
                .and_then(|v| v.parse().ok());
            let duration = prepared
                .started_at
                .map(|_| self.last_check_duration.as_millis() as u64);
            self.session.note_test_evidence(
                run.clone(),
                exit,
                duration,
                self.budget.revision(self.workspace.root()),
            );
        }
        self.budget.observe_call(
            &prepared.name,
            &prepared.arguments,
            &prepared.summary,
            &text,
            is_error,
            test_run.as_ref(),
        );
        let duration_ms = prepared
            .started_at
            .map(|started| u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
        if prepared.announced {
            let nested = script_output_limit.is_some();
            let hidden = nested && !self.script_output_events && !is_error && !effect_unknown;
            let preview = if hidden {
                "result retained inside script".to_owned()
            } else {
                preview(&text, 160)
            };
            on_event(RunEvent::ToolFinished {
                call_id: prepared.call_id.as_str(),
                name: prepared.name.as_str(),
                is_error,
                effect_unknown,
                summarizes_children: false,
                observed_file_change: observed_file_change.as_ref(),
                preview: &preview,
                output: if hidden { "" } else { &text },
                images: if nested { &[] } else { &images },
                duration_ms,
            });
        }
        ToolOutcome {
            text,
            is_error,
            images,
            effect_unknown,
            observed_file_change,
        }
    }
}

/// Builds the user message that carries one call's images. Captions stay in
/// front of their images so a repaired text-only request still names what was
/// omitted.
fn image_message(images: Vec<ImageAttachment>) -> Message {
    let mut message = Message::new(Role::User);
    for image in images {
        if !image.caption.trim().is_empty() {
            message.parts.push(Part::text(image.caption));
        }
        message.parts.push(Part::image_with_detail(
            image.mime,
            image.data,
            image.detail,
        ));
    }
    message
}

type ToolFutureBox = Pin<Box<dyn Future<Output = ToolOutcome> + Send>>;

/// At most this many tools from one safe run execute at once. A batch larger
/// than this is split into consecutive chunks, so results still land in call
/// order.
const MAX_CONCURRENT_TOOLS: usize = 8;

struct PreparedCall {
    call_id: ToolCallId,
    name: String,
    /// Raw arguments exactly as the model sent them. Identical calls are
    /// compared on this text, so the repeat rule needs no JSON normalization.
    arguments: String,
    /// The tool's short summary, kept for the stall diagnosis.
    summary: String,
    /// Whether `ToolStarted` was emitted for this call. Unknown tools and
    /// malformed arguments have no events, matching the sequential loop.
    announced: bool,
    permission_denied: bool,
    raw_evidence: bool,
    outcome: Option<ToolOutcome>,
    future: Option<ToolFutureBox>,
    /// Set when the call is a `bash` command that looks like a test runner.
    /// The finished output is parsed once.
    test_command: Option<String>,
    started_at: Option<Instant>,
}

impl PreparedCall {
    fn immediate(call: &ToolCall, outcome: ToolOutcome, announced: bool, summary: String) -> Self {
        Self {
            call_id: call.id.clone(),
            name: call.name.clone(),
            arguments: call.arguments.clone(),
            summary,
            announced,
            permission_denied: false,
            raw_evidence: false,
            outcome: Some(outcome),
            future: None,
            test_command: None,
            started_at: None,
        }
    }
}

fn report_retry<F>(on_event: &mut F, attempt: u32, after: Duration, error: &LlmError)
where
    F: for<'a> FnMut(RunEvent<'a>),
{
    let summary = format!("{}: {}", error.kind.as_str(), error.message);
    on_event(RunEvent::Retrying {
        attempt,
        after,
        error: &summary,
    });
}

/// Polls execution futures concurrently in bounded chunks while forwarding any
/// live subagent lifecycle events into `on_event` without blocking completion.
async fn run_batch_with_events<F>(
    batch: &mut [PreparedCall],
    subagent_rx: &mut Option<mpsc::UnboundedReceiver<SubagentEvent>>,
    on_event: &mut F,
) where
    F: for<'a> FnMut(RunEvent<'a>),
{
    let Some(rx) = subagent_rx.as_mut() else {
        run_batch(batch).await;
        return;
    };
    let fut = run_batch(batch);
    tokio::pin!(fut);
    loop {
        tokio::select! {
            biased;
            () = &mut fut => break,
            event = rx.recv() => {
                if let Some(event) = event {
                    on_event(RunEvent::Subagent(&event));
                }
            }
        }
    }
    while let Ok(event) = rx.try_recv() {
        on_event(RunEvent::Subagent(&event));
    }
}

/// Polls execution futures concurrently in bounded chunks, then puts each
/// outcome back on its call so `finish` can keep call order.
async fn run_batch(batch: &mut [PreparedCall]) {
    for chunk in batch.chunks_mut(MAX_CONCURRENT_TOOLS) {
        run_chunk(chunk).await;
    }
}

async fn run_chunk(batch: &mut [PreparedCall]) {
    let running: Vec<usize> = batch
        .iter()
        .enumerate()
        .filter(|(_, call)| call.future.is_some())
        .map(|(index, _)| index)
        .collect();
    let futures: Vec<&mut ToolFutureBox> = batch
        .iter_mut()
        .filter_map(|call| call.future.as_mut())
        .collect();
    let outcomes = join_all(futures).await;
    for (index, outcome) in running.into_iter().zip(outcomes) {
        batch[index].future = None;
        batch[index].outcome = Some(outcome);
    }
}

fn cancelled_result(call: &ToolCall) -> Part {
    Part::tool_result(call.id.clone(), "cancelled before execution", true)
}

/// A terminal declaration and a confirmed batch are both required. Keep
/// provider refusals/limits distinct from a successful prose-only ending.
fn incompatible_model_stop(stop: StopReason, has_calls: bool) -> Option<&'static str> {
    match stop {
        StopReason::ToolUse if has_calls => None,
        StopReason::EndTurn | StopReason::StopSequence if !has_calls => None,
        StopReason::MaxTokens => Some("The model reached its response length limit."),
        StopReason::Refusal => Some("The model declined to complete the request."),
        StopReason::ContentFilter => Some("The provider filtered the response."),
        StopReason::Aborted => Some("The provider interrupted its response."),
        StopReason::Error => Some("The provider did not complete the response."),
        StopReason::ToolUse => Some("The provider did not confirm any complete tool calls."),
        StopReason::EndTurn | StopReason::StopSequence => {
            Some("The provider ended the response without authorizing tool dispatch.")
        }
    }
}

fn tool_calls(message: &Message) -> Vec<ToolCall> {
    message
        .parts
        .iter()
        .filter_map(|part| match &part.content {
            Content::ToolCall {
                id,
                name,
                arguments,
            } => Some(ToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
            }),
            _ => None,
        })
        .collect()
}

fn parse_arguments(raw: &str) -> Result<serde_json::Value, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(serde_json::json!({}));
    }
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(value) if value.is_object() => Ok(value),
        Ok(value) => Ok(serde_json::json!({"value": value})),
        Err(error) => Err(format!("invalid tool arguments: {error}")),
    }
}

fn parse_script_code(args: &serde_json::Value) -> Result<&str, &'static str> {
    const ERR: &str = "script expects a JSON object with a required `code` string (at most 32 KiB) and `label`, e.g. {\"code\": \"return tool('read', {path: 'file.txt'}).text\", \"label\": \"Reading file\"}";
    let Some(obj) = args.as_object() else {
        return Err(ERR);
    };
    let mut code = None;
    for (key, value) in obj {
        match key.as_str() {
            "code" => match value.as_str() {
                Some(s) if s.len() <= code_mode::MAX_CODE_BYTES => code = Some(s),
                _ => return Err(ERR),
            },
            "label" if value.is_string() => {}
            _ => return Err(ERR),
        }
    }
    code.ok_or(ERR)
}

fn preview(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    truncate_output(text, max_bytes)
}

/// Removes a suffix previously appended with [`Session::append_system`].
fn strip_system_suffix(system: &mut Option<String>, suffix: &str) {
    let suffix = suffix.trim();
    let Some(current) = system.as_mut() else {
        return;
    };
    let with_sep = format!("{SYSTEM_PROMPT_SEPARATOR}{suffix}");
    if let Some(stripped) = current.strip_suffix(&with_sep) {
        *current = stripped.to_owned();
    } else if current == suffix {
        *system = None;
    }
}

/// A convenience limit for tests and embedders that want a short leash.
pub fn short_limits(timeout: Duration) -> ToolLimits {
    ToolLimits {
        timeout,
        ..ToolLimits::default()
    }
}

fn code_call_summary<'a>(name: &str, parsed: Option<&'a serde_json::Value>) -> &'a str {
    let default_summary = if name == code_mode::SCRIPT {
        "run a bounded JavaScript tool script"
    } else {
        "look up script tool schemas"
    };
    parsed
        .and_then(|args| args.get("label"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .unwrap_or(default_summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_call_summary_prefers_non_empty_label_over_default() {
        let with_label = serde_json::json!({
            "code": "1 + 1",
            "label": "  Reading package metadata  "
        });
        assert_eq!(
            code_call_summary(code_mode::SCRIPT, Some(&with_label)),
            "Reading package metadata"
        );

        let blank_label = serde_json::json!({"label": "   "});
        assert_eq!(
            code_call_summary(code_mode::CATALOG, Some(&blank_label)),
            "look up script tool schemas"
        );
        assert_eq!(
            code_call_summary(code_mode::SCRIPT, None),
            "run a bounded JavaScript tool script"
        );
    }
}
