//! The session loop.
//!
//! One step is: compact when the next request would not fit, repair the
//! transcript against the target model, lower it into a request, stream the
//! response, assemble one assistant message, record it.
//!
//! Standalone sessions keep the route's narrow pre-stream retry. The harness
//! supplies one request allowance across transport and partial-stream failures.
//! Context overflow can compact once and consume another primary request;
//! the summary itself is a separate operation.

use std::sync::Arc;

use futures_util::StreamExt;
use tokio_util::sync::CancellationToken;

use keel_llm_route::{Client, RetryPolicy, Route, client::HttpPhase};
use keel_llm_types::{
    CachePolicy, Content, ErrorKind, LlmError, LlmEvent, Message, ReasoningEffort, RepairNote,
    ReplayTarget, Request, StopReason, ToolChoice, ToolSpec, Usage, repair_transcript,
};

use crate::assemble::Assembler;
use crate::code_mode::ScriptToolRecord;
use crate::compact::{
    COMPACTION_PROMPT, CompactionReason, CompactionStats, SUMMARY_MAX_OUTPUT_TOKENS,
    SUMMARY_MIN_OUTPUT_TOKENS, compacted_view_with_budget, is_verbatim_user_message, session_input,
    summary_message, summary_output_budget, user_message_budget, view_tokens,
};
use crate::instructions::ProjectInstructions;
use crate::prompt::{DEFAULT_SYSTEM_PROMPT, default_working_rules, effective_system_prompt};
use crate::store::{CompactionRecord, SubagentLogRecord};
use crate::test_loop::{TestRun, TestStatus};
use crate::timing::{TimingPhase, TimingProbe};
use crate::tokens::{
    estimate_message_tokens, estimate_messages_tokens, estimate_request_input_tokens,
};
use crate::working_memory::{ObservedFacts, WORKING_MEMORY_HEADER, WorkingMemory, parse_summary};

/// Somewhere messages go as they enter history, in order.
///
/// A sink sees the canonical message, not the wire form, so a log stores what
/// the session actually holds. Recording must not fail a turn, so the method
/// returns nothing; a sink that hits an error keeps it for the caller to read.
pub trait SessionSink: Send + Sync + std::fmt::Debug {
    fn message(&self, message: &Message);

    fn pending_effects(&self) -> std::collections::BTreeMap<String, String> {
        Default::default()
    }
    fn effect(&self, _id: &str, _tool: &str, _pending: bool) {}
    fn result(&self, _outcome: &crate::RunOutcome, _mode: crate::ToolMode) {}

    /// Exclude the active transcript from change and verification checks.
    fn transcript_path(&self) -> Option<&std::path::Path> {
        None
    }

    /// One compaction replaced the history with `messages`. The record holds
    /// both the summary and the replacement view; the sink appends it without
    /// touching earlier bytes. The default is a no-op for sinks that only care
    /// about messages.
    fn compaction(&self, _record: &CompactionRecord) {}

    /// The latest visible-test status changed. The default is a no-op for
    /// sinks that only care about messages.
    fn test_status(&self, _status: &TestStatus) {}

    /// A child subagent finished execution. The default is a no-op for sinks
    /// that only care about messages.
    fn subagent(&self, _record: &SubagentLogRecord) {}

    fn workspace_paths(&self, _paths: &[String]) {}

    /// A script child completed or was refused, outside model history.
    fn script_tool(&self, _record: &ScriptToolRecord) {}
}

#[derive(Debug)]
pub struct Session {
    pub route: Route,
    pub client: Client,
    pub target: ReplayTarget,
    /// Raw turns as produced. Repair is a view for the wire, not a mutation, so
    /// failed turns stay here for inspection and are skipped on replay.
    pub history: Vec<Message>,
    pub system: Option<String>,
    pub tools: Vec<ToolSpec>,
    pub max_output_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub reasoning: Option<ReasoningEffort>,
    pub cache: CachePolicy,
    /// Optional explicit prompt-cache routing key (for example a stable
    /// per-conversation id). Passed through to every main request.
    pub prompt_cache_key: Option<String>,
    /// Optional soft compaction threshold in tokens. When set and lower than
    /// `route.context_window`, threshold compaction triggers at this cap
    /// instead of waiting for the full context window (for example to stay
    /// below xAI's 200K long-context 2x pricing cliff).
    pub compaction_threshold: Option<u32>,
    pub retry: RetryPolicy,
    sink: Option<Arc<dyn SessionSink>>,
    timing: Option<TimingProbe>,
    tool_output_previews: bool,
    /// Compactions since the caller last drained them, oldest first. A single
    /// step can produce two: a threshold compaction followed by an overflow
    /// compaction during the replay.
    compactions: Vec<CompactionStats>,
    /// Usage reported by every summary request since the caller last drained
    /// it, including requests that did not produce a compaction (truncated or
    /// empty summary, or a replacement view that did not fit). A side request
    /// is paid for when it completes, so its usage cannot depend on the
    /// compaction succeeding.
    compaction_usage: Usage,
    /// Latest visible-test result tracked by the harness. It lives outside
    /// history so compaction can carry it across cuts.
    test_status: TestStatus,
    /// State carried across compactions and restored with a session log. Its
    /// rendered block is part of the summary message in `history`; the
    /// structured copy exists so a later compaction can merge rather than
    /// summarize a summary.
    working_memory: Option<WorkingMemory>,
    /// Deterministic file/command facts observed from child calls inside
    /// `script` since the latest compaction.
    pending_script_facts: ObservedFacts,
}

/// State shared by every primary request for one logical model step. A tool
/// result starts a new step and gets a fresh allowance. Summary requests are
/// independent, and standalone Session callers keep their narrow route retry.
#[derive(Default)]
pub(crate) struct StepAttempts {
    limit: Option<u32>,
    pub attempts: u32,
    compacted: bool,
    recovered_overflow: bool,
    input_committed: bool,
}

impl StepAttempts {
    pub fn managed(policy: &RetryPolicy) -> Self {
        Self {
            limit: Some(policy.max_attempts.max(1)),
            ..Self::default()
        }
    }

    fn can_replay(&self) -> bool {
        self.limit.is_none_or(|limit| self.attempts < limit)
    }
}

pub(crate) enum StepEvent<'a> {
    Model(&'a LlmEvent),
    /// Observed after compaction succeeds and before the next primary request.
    OverflowRetry {
        attempt: u32,
        error: &'a LlmError,
    },
}

pub(crate) enum StepError {
    /// The main request failed before opening a stream; ordinary retry applies.
    Provider(LlmError),
    /// Cancellation or a side operation failed. Do not retry the model step.
    Other(LlmError),
}

impl StepError {
    pub fn into_inner(self) -> LlmError {
        match self {
            Self::Provider(error) | Self::Other(error) => error,
        }
    }
}

impl From<LlmError> for StepError {
    fn from(error: LlmError) -> Self {
        Self::Other(error)
    }
}

#[derive(Debug)]
pub struct StepOutcome {
    pub message: Message,
    pub notes: Vec<RepairNote>,
    pub warnings: Vec<String>,
    /// The typed failure when the turn failed. `message.error` carries the same
    /// thing as text for the log; this keeps the kind and `retry-after` so a
    /// caller can decide whether replaying the turn is safe.
    pub error: Option<LlmError>,
}

impl StepOutcome {
    pub fn text(&self) -> String {
        self.message.text()
    }

    pub fn failed(&self) -> bool {
        self.error.is_some()
    }
}

impl Session {
    pub fn new(route: Route, client: Client) -> Self {
        let target = ReplayTarget::new(
            route.protocol_id(),
            route.provider.clone(),
            route.model.clone(),
        )
        .with_images(route.protocol.compat().supports_images);

        Self {
            route,
            client,
            target,
            history: Vec::new(),
            system: Some(DEFAULT_SYSTEM_PROMPT.to_owned()),
            tools: Vec::new(),
            max_output_tokens: None,
            temperature: None,
            reasoning: None,
            cache: CachePolicy::Auto,
            prompt_cache_key: None,
            compaction_threshold: None,
            retry: RetryPolicy::default(),
            sink: None,
            timing: None,
            tool_output_previews: false,
            compactions: Vec::new(),
            compaction_usage: Usage::default(),
            test_status: TestStatus::default(),
            working_memory: None,
            pending_script_facts: ObservedFacts::default(),
        }
    }

    pub(crate) fn event_sink(&self) -> Option<&dyn SessionSink> {
        self.sink.as_deref()
    }

    /// Records every message as it enters history. The sink is not used to
    /// rebuild state; resume passes stored messages back through
    /// [`push_message`](Self::push_message) or sets `history` before running.
    pub fn with_sink(mut self, sink: Arc<dyn SessionSink>) -> Self {
        self.sink = Some(sink);
        self
    }

    /// Observe local execution boundaries without changing transcript or policy.
    pub fn with_timing_probe(mut self, probe: TimingProbe) -> Self {
        self.timing = Some(probe);
        self
    }

    pub(crate) fn note_timing(&self, phase: TimingPhase) {
        if let Some(probe) = &self.timing {
            probe.record(phase);
        }
    }

    /// Attaches or replaces the session sink in place.
    pub fn set_sink(&mut self, sink: Arc<dyn SessionSink>) {
        self.sink = Some(sink);
    }

    /// Shorten oversized successful tool results on the wire. The caller must
    /// expose `read_tool_output` backed by the original session log.
    pub fn with_tool_output_previews(mut self) -> Self {
        self.tool_output_previews = true;
        self
    }

    /// Appends to history and tells the sink. Every history append goes through
    /// here, so a log sees the same order the wire will.
    pub fn push_message(&mut self, message: Message) {
        if let Some(sink) = &self.sink {
            sink.message(&message);
        }
        self.history.push(message);
    }

    /// Appends host instructions after the prompt already in effect.
    ///
    /// A new session starts with [`DEFAULT_SYSTEM_PROMPT`]; a resumed session
    /// starts with the prompt stored in its header. Appending never adds the
    /// default a second time. To replace the prompt entirely, assign
    /// [`Session::system`] directly.
    pub fn with_system(mut self, system: impl Into<String>) -> Self {
        let system = system.into();
        self.append_system(&system);
        self
    }

    /// Appends discovered project instructions after the prompt already in
    /// effect. Empty instructions leave [`Session::system`] unchanged.
    pub fn with_project_instructions(mut self, instructions: &ProjectInstructions) -> Self {
        if let Some(rendered) = instructions.render() {
            self.append_system(&rendered);
        }
        self
    }

    /// Sets `host_prompt` as the opening system prompt and appends
    /// [`default_working_rules`] after it, replacing only the default
    /// coding-agent identity paragraph.
    ///
    /// Empty or whitespace-only text leaves [`Session::system`] unchanged.
    pub fn with_host_system(mut self, host_prompt: impl Into<String>) -> Self {
        let host = host_prompt.into();
        let host = host.trim();
        if !host.is_empty() {
            self.system = effective_system_prompt(Some(host), Some(default_working_rules()));
        }
        self
    }

    /// Appends host text after the prompt already in effect.
    ///
    /// Empty text is ignored. Skill listings and `SessionStart` hook context
    /// use this so they join the prompt the model sees without replacing it.
    pub fn append_system(&mut self, text: &str) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        self.system = effective_system_prompt(self.system.as_deref(), Some(text));
    }

    /// Sets the tool list the model sees.
    ///
    /// [`Harness::new`](crate::Harness::new) fills this from its registry when
    /// the list is empty, so an empty list always advertises the whole
    /// registry; there is no way to advertise no tools while holding one. A
    /// non-empty list is kept as the explicit selection.
    pub fn with_tools(mut self, tools: Vec<ToolSpec>) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_max_output_tokens(mut self, tokens: u32) -> Self {
        self.max_output_tokens = Some(tokens);
        self
    }

    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }

    pub fn with_reasoning(mut self, reasoning: ReasoningEffort) -> Self {
        self.reasoning = Some(reasoning);
        self
    }

    /// Sets the cache policy for every model turn this session sends.
    /// Compaction summaries are one-shot requests and always use
    /// [`CachePolicy::None`]. Defaults to [`CachePolicy::Auto`].
    pub fn with_cache(mut self, cache: CachePolicy) -> Self {
        self.cache = cache;
        self
    }

    /// Sets an explicit prompt-cache routing key (e.g., per-conversation id)
    /// for protocols that send `prompt_cache_key`.
    pub fn with_prompt_cache_key(mut self, key: impl Into<String>) -> Self {
        let key = key.into();
        if !key.trim().is_empty() {
            self.prompt_cache_key = Some(key);
        }
        self
    }

    /// Sets a soft token threshold for pre-request compaction, clamped to the
    /// route's context window. Useful for staying below provider long-context
    /// pricing cliffs (e.g., xAI's 200K 2x tier).
    pub fn with_compaction_threshold(mut self, tokens: u32) -> Self {
        self.compaction_threshold = (tokens > 0).then_some(tokens);
        self
    }

    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// All compactions this session ran since the caller last took them,
    /// oldest first. The harness drains this to emit one event per compaction.
    pub fn take_compactions(&mut self) -> Vec<CompactionStats> {
        std::mem::take(&mut self.compactions)
    }

    /// The last compaction, draining any earlier ones with it. Kept for
    /// callers that only need the most recent one; the harness uses
    /// [`Session::take_compactions`] so two compactions in one step are both
    /// reported.
    pub fn take_compaction(&mut self) -> Option<CompactionStats> {
        self.compactions.drain(..).next_back()
    }

    /// Usage reported by compaction summary requests since the caller last
    /// took it. This includes summaries that were truncated, empty, or followed
    /// by a replacement view that did not fit, so a failed compaction is never
    /// silently free. The harness drains it into
    /// [`RunOutcome::compaction_usage`](crate::RunOutcome::compaction_usage) on
    /// success; a run that returns `Err` leaves it here for the caller.
    pub fn take_compaction_usage(&mut self) -> Usage {
        std::mem::take(&mut self.compaction_usage)
    }

    /// Puts usage back after a step failed before it could build a
    /// `RunOutcome`, keeping it available to the next
    /// [`take_compaction_usage`](Self::take_compaction_usage).
    pub(crate) fn restore_compaction_usage(&mut self, usage: Usage) {
        self.compaction_usage += usage;
    }

    pub(crate) fn transcript_path(&self) -> Option<&std::path::Path> {
        self.sink.as_ref()?.transcript_path()
    }

    /// The latest visible-test result the harness tracked, if any.
    pub fn test_status(&self) -> &TestStatus {
        &self.test_status
    }

    /// Working memory carried across the latest compaction, if the session has
    /// compacted. A never-compacted session returns `None`.
    pub fn working_memory(&self) -> Option<&WorkingMemory> {
        self.working_memory.as_ref()
    }

    /// Restores working memory read from a session log. It also restores the
    /// tracked test status carried in it; the first request after the resume
    /// carries the memory block even if the summary message predates the block
    /// format.
    pub fn restore_working_memory(&mut self, memory: WorkingMemory) {
        if self.test_status.runs == 0 {
            if let Some(status) = &memory.test_status {
                self.test_status = status.clone();
            }
        }
        self.working_memory = Some(memory);
    }

    /// Restores uncompacted child `script` facts recovered from a session log.
    pub fn restore_script_facts(&mut self, facts: ObservedFacts) {
        self.pending_script_facts.merge(&facts);
    }

    pub(crate) fn pending_script_facts(&self) -> &ObservedFacts {
        &self.pending_script_facts
    }

    /// History plus an injected memory block when a resumed or legacy summary
    /// did not already carry one. The block is request-scoped, not logged, so
    /// the persisted transcript keeps its original shape.
    fn history_with_working_memory(&self) -> Vec<Message> {
        let mut history = self.history.clone();
        if self.tool_output_previews {
            for part in history.iter_mut().flat_map(|message| &mut message.parts) {
                if let Content::ToolResult {
                    call_id,
                    output,
                    is_error: false,
                } = &mut part.content
                {
                    const PREVIEW_BYTES: usize = 8 * 1024;
                    if output.len() > PREVIEW_BYTES {
                        let note = format!(
                            "[Output preview. Read the recorded result with read_tool_output, call_id: {}.]",
                            call_id.as_str()
                        );
                        let preview = keel_tools::truncate_output(output, PREVIEW_BYTES / 2);
                        if preview.len() + note.len() + 2 <= PREVIEW_BYTES {
                            *output = format!("{note}\n\n{preview}");
                        }
                    }
                }
            }
        }
        if let Some(memory) = &self.working_memory {
            if memory.has_content()
                && !history
                    .iter()
                    .any(|message| message.text().contains(WORKING_MEMORY_HEADER))
            {
                history.push(Message::user(memory.render()));
            }
        }
        history
    }

    pub(crate) fn invalidate_tests(&mut self) {
        if self.test_status.runs == 0
            || self.test_status.last_outcome == Some(crate::TestOutcome::Stale)
        {
            return;
        }
        self.test_status.last_outcome = Some(crate::TestOutcome::Stale);
        if let Some(memory) = &mut self.working_memory {
            memory.merge_test_status(&self.test_status);
        }
        if let Some(sink) = &self.sink {
            sink.test_status(&self.test_status);
        }
    }

    /// Records one visible test run and tells the sink. Compaction reads this
    /// status directly, so the latest failure survives a history cut even when
    /// the summarizer leaves it out.
    pub fn note_test_run(&mut self, run: TestRun) {
        self.note_test_evidence(run, None, None, None);
    }

    pub(crate) fn note_test_evidence(
        &mut self,
        run: TestRun,
        shell_exit: Option<i32>,
        duration_ms: Option<u64>,
        revision: Option<u64>,
    ) {
        self.test_status.record(run);
        self.test_status.shell_exit = shell_exit;
        self.test_status.duration_ms = duration_ms;
        self.test_status.checked_revision = revision;
        if let Some(memory) = &mut self.working_memory {
            memory.merge_test_status(&self.test_status);
        }
        if let Some(sink) = &self.sink {
            sink.test_status(&self.test_status);
        }
    }

    /// Records one completed child subagent summary on the session sink.
    pub fn note_subagent(&self, record: &SubagentLogRecord) {
        if let Some(sink) = &self.sink {
            sink.subagent(record);
        }
    }

    pub(crate) fn note_workspace_paths(&mut self, files: Vec<String>) {
        if let Some(sink) = &self.sink {
            sink.workspace_paths(&files);
        }
        self.pending_script_facts.merge(&ObservedFacts {
            files,
            commands: Vec::new(),
        });
    }

    pub(crate) fn note_script_tool(&mut self, record: &ScriptToolRecord) {
        if !record.files.is_empty() || record.command.is_some() {
            let delta = ObservedFacts {
                files: record.files.clone(),
                commands: record.command.clone().into_iter().collect(),
            };
            self.pending_script_facts.merge(&delta);
        }
        if let Some(sink) = &self.sink {
            sink.script_tool(record);
        }
    }

    pub async fn step(&mut self, input: Option<&str>) -> Result<StepOutcome, LlmError> {
        self.step_streaming(input, |_| {}).await
    }

    /// Stream one turn, invoking `on_event` for each canonical event.
    ///
    /// A pre-stream failure returns `Err` and leaves history untouched, so the
    /// caller can retry without duplicating user input. A mid-stream failure
    /// returns `Ok` with `message.error` set, `StepOutcome::error` holding the
    /// typed failure, and the partial parts preserved; repair drops that turn
    /// on the next request, which is what makes a replay safe.
    ///
    /// Compaction runs before the request when the trigger rule says the next
    /// request would not fit, and once more per turn on a `ContextOverflow`
    /// error. A second overflow is returned as a normal failure.
    pub async fn step_streaming<F>(
        &mut self,
        input: Option<&str>,
        mut on_event: F,
    ) -> Result<StepOutcome, LlmError>
    where
        F: FnMut(&LlmEvent),
    {
        let cancel = CancellationToken::new();
        self.step_streaming_cancellable(input, &cancel, &mut StepAttempts::default(), |event| {
            if let StepEvent::Model(event) = event {
                on_event(event);
            }
        })
        .await
        .map_err(StepError::into_inner)
    }

    pub(crate) async fn step_streaming_cancellable<F>(
        &mut self,
        input: Option<&str>,
        cancel: &CancellationToken,
        attempts: &mut StepAttempts,
        mut on_event: F,
    ) -> Result<StepOutcome, StepError>
    where
        F: FnMut(StepEvent<'_>),
    {
        let mut pending = input
            .filter(|text| !attempts.input_committed && !text.trim().is_empty())
            .map(session_input);

        loop {
            if cancel.is_cancelled() {
                return Err(LlmError::new(ErrorKind::Aborted, "cancelled").into());
            }
            if !attempts.compacted
                && !attempts.recovered_overflow
                && self.should_compact(pending.as_ref())
            {
                self.compact(CompactionReason::Threshold, pending.as_ref(), cancel)
                    .await?;
                attempts.compacted = true;
            }

            let mut timing = self.timing.as_ref().map(TimingProbe::request);
            let mut preview = self.history_with_working_memory();
            if let Some(message) = &pending {
                preview.push(message.clone());
            }
            let repaired = repair_transcript(preview, &self.target);
            let request = self.request_for(repaired.messages);
            let transport = timing.as_ref().map(|timing| {
                timing.record(TimingPhase::RequestPrepared);
                move |phase| timing.transport(phase)
            });
            let observer = transport
                .as_ref()
                .map(|record| record as &(dyn Fn(HttpPhase) + Send + Sync));

            debug_assert!(attempts.can_replay());
            let stream_result = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Err(LlmError::new(ErrorKind::Aborted, "cancelled").into());
                }
                result = async {
                    if attempts.limit.is_some() {
                        attempts.attempts += 1;
                        self.client.stream_observed(&self.route, &request, observer).await
                    } else {
                        self.client.stream_with_retry_observed(&self.route, &request, &self.retry, observer).await
                    }
                } => result,
            };
            let mut stream = match stream_result {
                Ok(stream) => stream,
                Err(error)
                    if error.kind == ErrorKind::ContextOverflow
                        && !attempts.recovered_overflow
                        && attempts.can_replay() =>
                {
                    // Nothing new was committed by this request. A pending
                    // user message stays pending during overflow recovery.
                    drop(timing);
                    self.compact(CompactionReason::Overflow, pending.as_ref(), cancel)
                        .await?;
                    attempts.recovered_overflow = true;
                    if attempts.limit.is_some() && !cancel.is_cancelled() {
                        on_event(StepEvent::OverflowRetry {
                            attempt: attempts.attempts,
                            error: &error,
                        });
                    }
                    continue;
                }
                Err(error) => return Err(StepError::Provider(error)),
            };

            // Commit user input only after the stream opens.
            if let Some(message) = pending.take() {
                self.push_message(message);
                attempts.input_committed = true;
            }

            let mut assembler = Assembler::new();
            loop {
                let next = tokio::select! {
                    biased;
                    () = cancel.cancelled() => None,
                    event = stream.next() => Some(event),
                };
                let Some(event) = next else {
                    assembler.fail(LlmError::new(ErrorKind::Aborted, "cancelled"));
                    break;
                };
                let Some(event) = event else {
                    break;
                };
                match event {
                    Ok(event) => {
                        if let Some(timing) = &mut timing {
                            timing.event(&event);
                        }
                        on_event(StepEvent::Model(&event));
                        assembler.apply(event);
                        if cancel.is_cancelled() {
                            assembler.fail(LlmError::new(ErrorKind::Aborted, "cancelled"));
                            break;
                        }
                    }
                    Err(error) => {
                        assembler.fail(error);
                        break;
                    }
                }
            }

            let turn = assembler.finish();
            let warnings = turn.warnings.clone();
            let error = turn.error.clone();
            let message = turn.into_message(&self.target.source());

            if !cancel.is_cancelled()
                && !attempts.recovered_overflow
                && attempts.can_replay()
                && let Some(error) = error
                    .as_ref()
                    .filter(|error| error.kind == ErrorKind::ContextOverflow)
            {
                // The user input is already committed. Keep the failed turn in
                // history, as the normal retry path does, but let compaction
                // replace the view before the replay. The failed assistant
                // turn is not copied into the view, so it is not duplicated.
                self.push_message(message);
                drop(timing);
                self.compact(CompactionReason::Overflow, None, cancel)
                    .await?;
                attempts.recovered_overflow = true;
                if attempts.limit.is_some() && !cancel.is_cancelled() {
                    on_event(StepEvent::OverflowRetry {
                        attempt: attempts.attempts,
                        error,
                    });
                }
                continue;
            }

            let notes = repaired.notes;
            self.push_message(message.clone());

            return Ok(StepOutcome {
                message,
                notes,
                warnings,
                error,
            });
        }
    }

    fn request_for(&self, messages: Vec<Message>) -> Request {
        let mut request = Request::new(self.route.model.clone())
            .messages(messages)
            .tool_choice(ToolChoice::Auto)
            .cache(self.cache.clone());
        if let Some(system) = &self.system {
            request = request.system(system.clone());
        }
        if !self.tools.is_empty() {
            request = request.tools(self.tools.clone());
        }
        if let Some(max) = self.max_output_tokens {
            request = request.max_output_tokens(max);
        }
        if let Some(temperature) = self.temperature {
            request = request.temperature(temperature);
        }
        if let Some(effort) = self.reasoning {
            request = request.reasoning(effort);
        }
        if let Some(key) = &self.prompt_cache_key {
            request = request.prompt_cache_key(key.clone());
        }
        request
    }

    /// The output budget the next request will claim.
    fn requested_output_tokens(&self) -> u64 {
        u64::from(
            self.max_output_tokens
                .unwrap_or(self.route.max_output_tokens),
        )
    }

    /// The last usage the provider reported, from the newest message that has
    /// one. A compacted view carries no usage, so this returns `None` until the
    /// next real turn reports some.
    fn last_reported_usage(&self) -> Option<(u64, u64)> {
        self.history.iter().rev().find_map(|message| {
            (message.usage.input_tokens > 0)
                .then_some((message.usage.input_tokens, message.usage.output_tokens))
        })
    }

    /// Effective token ceiling for threshold compaction: the soft threshold
    /// when configured and smaller than the catalog context window, else the
    /// catalog context window.
    fn effective_compaction_window(&self) -> u64 {
        let window = u64::from(self.route.context_window);
        match self.compaction_threshold {
            Some(threshold) if threshold > 0 => window.min(u64::from(threshold)),
            _ => window,
        }
    }

    /// The M4 trigger rule: compact before the next request when the last
    /// reported input plus output plus this request's output budget reach the
    /// effective compaction window. With no reported usage yet (a fresh resume
    /// or the first request), estimate the request instead.
    fn should_compact(&self, pending: Option<&Message>) -> bool {
        let window = self.effective_compaction_window();
        if window == 0 || self.history.is_empty() {
            return false;
        }
        let output = self.requested_output_tokens();
        if let Some((input, reported_output)) = self.last_reported_usage() {
            return input.saturating_add(reported_output).saturating_add(output) >= window;
        }

        let mut preview = self.history_with_working_memory();
        if let Some(message) = pending {
            preview.push(message.clone());
        }
        let repaired = repair_transcript(preview, &self.target);
        let estimate =
            estimate_request_input_tokens(self.system.as_deref(), &repaired.messages, &self.tools);
        estimate.saturating_add(output) >= window
    }

    /// Summarizes the committed history with the session's own route and model,
    /// then replaces history with the compacted view.
    ///
    /// The summary request offers no tools. It is checked against the context
    /// window with the conservative estimator before it is sent; if even a
    /// minimal summary cannot fit, this fails with a clear error instead of
    /// sending a request that the provider would reject. `pending` is the new
    /// user input for this step when it has not been committed yet; it is
    /// counted when checking that the next request fits.
    async fn compact(
        &mut self,
        reason: CompactionReason,
        pending: Option<&Message>,
        cancel: &CancellationToken,
    ) -> Result<CompactionStats, LlmError> {
        let _timing = self.timing.as_ref().map(TimingProbe::compaction);
        let mut window = self.route.context_window;
        if window == 0 && reason != CompactionReason::Overflow {
            return Err(LlmError::new(
                ErrorKind::InvalidRequest,
                "cannot compact: the route has no catalog context window",
            ));
        }
        if self.history.is_empty() {
            return Err(LlmError::new(
                ErrorKind::ContextOverflow,
                "cannot compact: there is no earlier message to summarize",
            ));
        }

        let before_messages = self.history.len();
        let estimated_tokens_before = estimate_messages_tokens(&self.history);

        // Scan before anything is dropped. Deterministic facts come from the
        // harness, not the model, and a later compaction merges this scan with
        // the structured memory from the previous cut.
        let mut observed = WorkingMemory::observe(&self.history);
        observed.merge(&self.pending_script_facts);
        let previous_memory = self.working_memory.clone();
        let mut prompt_memory = previous_memory.clone().unwrap_or_default();
        prompt_memory.merge_observed(&observed);
        prompt_memory.merge_test_status(&self.test_status);

        let repaired = repair_transcript(self.history.clone(), &self.target);
        let mut summary_messages = repaired.messages;
        // The summarizer sees the raw tool output for the first compaction, but
        // not after a cut. Pass the harness-tracked memory explicitly so a
        // repeated compaction merges known state instead of re-summarizing the
        // previous summary.
        if prompt_memory.has_content() {
            summary_messages.push(Message::user(format!(
                "The harness tracked the working memory below. Preserve its goal, \
                 plan, decisions, blockers, file paths, commands and failing test \
                 names. Merge new observations into it rather than dropping old \
                 facts.\n\n{}",
                prompt_memory.render()
            )));
        }
        summary_messages.push(Message::user(COMPACTION_PROMPT));

        let input_estimate =
            estimate_request_input_tokens(self.system.as_deref(), &summary_messages, &[]);
        // For custom endpoints with unknown `context_window == 0`, an overflow
        // still tells us we need to shrink history: synthesize a working window
        // large enough for the summary request so recovery can succeed.
        if window == 0 {
            let synthetic = input_estimate
                .saturating_add(u64::from(SUMMARY_MAX_OUTPUT_TOKENS))
                .max(16_384)
                .min(u64::from(u32::MAX));
            window = synthetic as u32;
        }
        let Some(summary_output_tokens) = summary_output_budget(window, input_estimate) else {
            return Err(LlmError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "cannot compact: the summary request needs about {input_estimate} tokens, \
                     leaving less than {SUMMARY_MIN_OUTPUT_TOKENS} of the {window}-token context \
                     window for the summary"
                ),
            ));
        };

        let mut request = Request::new(self.route.model.clone())
            .messages(summary_messages)
            .tool_choice(ToolChoice::None)
            // The summary is a one-shot request over a different message list,
            // so the session's breakpoints cannot be reused and its policy
            // could produce warnings this path does not surface. Send no cache
            // fields unless the caller explicitly pinned a conversation cache
            // routing key (e.g. xAI sticky routing).
            .cache(
                if !self.cache.is_none() && self.prompt_cache_key.is_some() {
                    CachePolicy::Auto
                } else {
                    CachePolicy::None
                },
            )
            .max_output_tokens(summary_output_tokens);
        if !self.cache.is_none() {
            if let Some(key) = &self.prompt_cache_key {
                request = request.prompt_cache_key(key.clone());
            }
        }
        if self.route.protocol.compat().supports_reasoning {
            request = request.reasoning(ReasoningEffort::Low);
        }
        if let Some(system) = &self.system {
            request = request.system(system.clone());
        }

        // This is a separate provider request, but it belongs to the same
        // turn. Dropping the whole open future also interrupts retry backoff.
        let mut stream = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(LlmError::new(ErrorKind::Aborted, "cancelled")),
            result = self.client.stream_with_retry(&self.route, &request, &self.retry) => result?,
        };
        let mut assembler = Assembler::new();
        loop {
            let event = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    assembler.fail(LlmError::new(ErrorKind::Aborted, "cancelled"));
                    break;
                }
                event = stream.next() => event,
            };
            let Some(event) = event else { break };
            match event {
                Ok(event) => assembler.apply(event),
                Err(error) => {
                    assembler.fail(error);
                    break;
                }
            }
        }
        let turn = assembler.finish();
        // Keep usage the provider has already reported, even when Stop, a
        // truncated summary, or an unfit replacement prevents compaction.
        self.compaction_usage += turn.usage;
        if let Some(error) = turn.error.clone() {
            return Err(error);
        }
        // A side request may return plausible prose and still report that it
        // did not complete. Never checkpoint that text or a tool-use turn.
        let incomplete = match turn.stop {
            StopReason::EndTurn | StopReason::StopSequence => None,
            StopReason::MaxTokens => Some("the summary was truncated at the output budget"),
            StopReason::Refusal => Some("the provider refused to summarize the conversation"),
            StopReason::ContentFilter => Some("the provider filtered the summary"),
            StopReason::Aborted => Some("the provider stopped before the summary completed"),
            StopReason::ToolUse => Some("the summary response requested tools"),
            StopReason::Error => Some("the provider reported a summary failure"),
        };
        if let Some(reason) = incomplete {
            return Err(LlmError::new(
                ErrorKind::InvalidRequest,
                format!("cannot compact: {reason}"),
            ));
        }
        let summary_usage = turn.usage;
        let summary_text = turn
            .into_message(&self.target.source())
            .text()
            .trim()
            .to_owned();
        if summary_text.is_empty() {
            return Err(LlmError::decode(
                "cannot compact: the summary response was empty",
            ));
        }
        let parsed = parse_summary(&summary_text);
        let mut memory = previous_memory.unwrap_or_default();
        memory.merge_observed(&observed);
        memory.merge_test_status(&self.test_status);
        memory.narrative = memory.narrative.merged(parsed.narrative);
        memory.compactions = memory.compactions.saturating_add(1);
        let (memory_block, memory_stats) = memory.render_with_stats();
        // A malformed or missing structured block keeps the old path: the
        // whole response is the prose summary. Deterministic facts and test
        // status are still appended below.
        let prose = if parsed.prose.trim().is_empty() {
            summary_text.as_str()
        } else {
            parsed.prose.as_str()
        };
        let summary_text = if memory_block.is_empty() {
            prose.to_owned()
        } else {
            format!("{prose}\n\n{memory_block}")
        };

        // The replacement view has to fit the *next* request, not just the
        // summary request. Subtract the system prompt, tools, the summary
        // message, the pending input and the next output budget from the
        // window; the remaining room is the budget for older user messages.
        let summary_for_estimate = summary_message(&summary_text);
        let output = self.requested_output_tokens();
        let summary_only_input = pending.map(|_| {
            estimate_request_input_tokens(
                self.system.as_deref(),
                std::slice::from_ref(&summary_for_estimate),
                &self.tools,
            )
        });
        let mut base = vec![summary_for_estimate];
        if let Some(message) = pending {
            base.push(message.clone());
        }
        let base_input = estimate_request_input_tokens(self.system.as_deref(), &base, &self.tools);
        let target_window = match reason {
            CompactionReason::Threshold => self.effective_compaction_window(),
            CompactionReason::Overflow => u64::from(window),
        };
        let available = target_window.saturating_sub(base_input.saturating_add(output));
        let user_budget = user_message_budget(window).min(available);
        let (view, kept_user_messages) =
            compacted_view_with_budget(&self.history, &summary_text, user_budget);

        let mut next_messages = view.clone();
        if let Some(message) = pending {
            next_messages.push(message.clone());
        }
        let next_input =
            estimate_request_input_tokens(self.system.as_deref(), &next_messages, &self.tools);
        // The threshold trigger is inclusive, so an exactly full next request
        // must fail here too. Storing a view that only fits at equality would
        // make the next step compact again, every step.
        if next_input.saturating_add(output) >= u64::from(window) {
            let reason = if output >= u64::from(window) {
                format!(
                    "the next request's {output}-token output budget alone does not fit the \
                     {window}-token context window"
                )
            } else if base_input.saturating_add(output) >= u64::from(window) {
                match summary_only_input {
                    Some(summary_only)
                        if summary_only.saturating_add(output) < u64::from(window) =>
                    {
                        let pending_tokens = base_input.saturating_sub(summary_only);
                        format!(
                            "the replacement view plus the pending input does not fit: the \
                             pending input needs about {pending_tokens} tokens and cannot be \
                             shortened; with the summary, system prompt and tools that is about \
                             {base_input} input tokens plus {output} output, which does not fit \
                             the {window}-token context window"
                        )
                    }
                    Some(_) => format!(
                        "the summary, system prompt, tools and pending input need about \
                         {base_input} input tokens plus {output} output, which does not fit the \
                         {window}-token context window"
                    ),
                    None => format!(
                        "the summary, system prompt and tools need about {base_input} input \
                         tokens plus {output} output, which does not fit the {window}-token \
                         context window"
                    ),
                }
            } else {
                let newest_tokens = view
                    .iter()
                    .rev()
                    .find(|message| is_verbatim_user_message(message))
                    .map(estimate_message_tokens)
                    .unwrap_or(0);
                let kept_tokens = next_input.saturating_sub(base_input);
                format!(
                    "the replacement view needs about {next_input} input tokens plus {output} \
                     output; the {window}-token context window leaves no room. The newest kept \
                     user message is about {newest_tokens} tokens and the kept user messages \
                     total about {kept_tokens} tokens; they are kept verbatim"
                )
            };
            return Err(LlmError::new(
                ErrorKind::InvalidRequest,
                format!("cannot compact: {reason}"),
            ));
        }

        let estimated_tokens_after = view_tokens(&view);
        let summary = view
            .last()
            .cloned()
            .expect("the compacted view always ends with the summary");
        let record = CompactionRecord {
            reason,
            summary,
            messages: view.clone(),
            working_memory: Some(memory.clone()),
            memory: Some(memory_stats),
        };
        // This is the commit boundary. No awaits between this check and
        // publishing the checkpoint and replacing the in-memory view.
        if cancel.is_cancelled() {
            return Err(LlmError::new(ErrorKind::Aborted, "cancelled"));
        }
        if let Some(sink) = &self.sink {
            sink.compaction(&record);
        }
        self.history = view;
        self.working_memory = Some(memory);
        self.pending_script_facts.clear();

        let stats = CompactionStats {
            reason,
            before_messages,
            after_messages: self.history.len(),
            kept_user_messages,
            estimated_tokens_before,
            estimated_tokens_after,
            memory: memory_stats,
            summary_output_tokens,
            usage: summary_usage,
        };
        self.compactions.push(stats.clone());
        Ok(stats)
    }

    pub fn history(&self) -> &[Message] {
        &self.history
    }
}
