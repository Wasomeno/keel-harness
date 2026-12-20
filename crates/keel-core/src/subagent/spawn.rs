//! The `spawn_subagents` tool: the parent model hands one or more
//! self-contained briefs to fresh subagents that run in parallel and report
//! back.
//!
//! A fresh subagent has no persona and no catalog entry. It gets its brief,
//! a short note about the shared workspace, and the parent's tools (or a
//! subset the parent names, never more), permission gate, MCP connections
//! and model unless the call names another. One call blocks until every
//! subagent in it has finished, so the parent gets all results in one tool
//! result; the tasks inside a call run concurrently, bounded by the
//! tree-wide semaphore ([`SubagentConfig::max_concurrent`]).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use keel_llm_catalog::Catalog;
use keel_llm_types::{ReasoningEffort, ToolSpec};
use keel_tools::{Tool, ToolContext, ToolFuture, ToolLimits, ToolOutcome, tool_spec};
use serde_json::{Value, json};

use crate::subagent::catalog::{SubagentDefinition, SubagentSource, WorkspaceIsolation};
use crate::subagent::delivery::{EvidenceContract, FrozenEvidenceContract};
use crate::subagent::tool::AgentCallArgs;
use crate::subagent::{
    AGENT_TOOL_NAME, DEFAULT_MAX_CONCURRENT, PARENT_CALL_ID, SubagentEvent, SubagentRuntime,
};

/// Tool name exposed to models.
pub const SPAWN_TOOL_NAME: &str = "spawn_subagents";
/// Agent name fresh subagents report in events and logs.
pub const FRESH_AGENT_NAME: &str = "subagent";
/// Most briefs one call accepts (more would only queue on the semaphore).
pub const MAX_SPAWN_TASKS: usize = DEFAULT_MAX_CONCURRENT;
/// Characters of one subagent's result handed back to the parent.
pub const MAX_RESULT_CHARS: usize = 6_000;
/// Characters of one brief.
pub const MAX_BRIEF_CHARS: usize = 16_000;
/// Turn budget of a fresh subagent.
pub const FRESH_MAX_TURNS: usize = 24;

const FRESH_INSTRUCTIONS: &str = "You are a subagent: another agent started you for one task and \
is waiting for your result. You have no other role. The brief below is everything you know about \
the task; do exactly that and nothing more.\n\
\n\
- Work in the shared workspace with the tools you have. Other subagents may be working in the \
same workspace at the same time: only edit the files your brief gives you, never revert or \
reformat changes you did not make, and if you need to touch a file outside your brief, say so in \
your result instead.\n\
- Do not ask questions; there is no user to answer them. When something is ambiguous, pick the \
most reasonable reading and state it.\n\
- Finish with a concise result for the agent that started you (under 300 words unless the brief \
asks for more): what you did or found, the files and evidence that matter, and anything left \
unresolved. No greetings, no restating the brief.";

/// One brief in a `spawn_subagents` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnTask {
    pub brief: String,
    pub title: Option<String>,
    /// Tool names this subagent may use; `None` inherits all of the parent's.
    pub tools: Option<Vec<String>>,
    /// `<provider>/<model>` or `<model>`; `None` uses the parent's.
    pub model: Option<String>,
    /// Explicit native reasoning level; omission inherits the parent's setting.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Restrict this task to the harness's read-only tool policy.
    pub read_only: bool,
    /// Opt-in, exact-source evidence pilot; never certifies the free-form brief.
    pub delivery_contract: Option<EvidenceContract>,
}

/// Parses and validates a call's arguments: 1..=`max` tasks, each with a
/// non-empty brief under [`MAX_BRIEF_CHARS`].
pub fn parse_tasks(arguments: &Value, max: usize) -> Result<Vec<SpawnTask>, String> {
    task_items(arguments, max)?
        .iter()
        .enumerate()
        .map(|(ix, item)| parse_task(item, ix + 1))
        .collect()
}

// Only the envelope is atomic. Invalid/oversize batches are never truncated
// or partly executed; constraints on one member do not discard its siblings.
fn task_items(arguments: &Value, max: usize) -> Result<&[Value], String> {
    if arguments.get("reasoning_effort").is_some() || arguments.get("read_only").is_some() {
        return Err(
            "invalid arguments: put reasoning_effort and read_only on each task, not on the batch"
                .into(),
        );
    }
    let Some(list) = arguments.get("tasks").and_then(Value::as_array) else {
        return Err(
            "invalid arguments: pass `{\"tasks\": [{\"brief\": \"...\", \"title\": \"...\"}]}`"
                .to_owned(),
        );
    };
    if list.is_empty() {
        return Err("invalid arguments: `tasks` needs at least one brief".to_owned());
    }
    if list.len() > max {
        return Err(format!(
            "invalid arguments: at most {max} subagents run at once; got {}. Merge related \
             briefs or call again after these finish",
            list.len()
        ));
    }
    if list.len() != 1
        && list
            .iter()
            .any(|task| task.get("delivery_contract").is_some())
    {
        return Err("exact-source evidence must be requested as the only task in the batch".into());
    }
    if let Some(field) = arguments
        .as_object()
        .and_then(|fields| fields.keys().find(|k| *k != "tasks"))
    {
        return Err(format!(
            "invalid arguments: unknown batch field `{field}`; put task options on each task"
        ));
    }
    Ok(list)
}

fn parse_task(item: &Value, n: usize) -> Result<SpawnTask, String> {
    let text = |item: &Value, key: &str| {
        item.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let Some(fields) = item.as_object() else {
        return Err(format!("invalid arguments: task {n} must be an object"));
    };
    for field in fields.keys() {
        if !matches!(
            field.as_str(),
            "brief"
                | "title"
                | "model"
                | "tools"
                | "reasoning_effort"
                | "read_only"
                | "delivery_contract"
        ) {
            return Err(format!(
                "invalid arguments: task {n} has an unknown field `{field}`"
            ));
        }
    }
    let Some(brief) = text(item, "brief") else {
        return Err(format!(
            "invalid arguments: task {n} needs a non-empty `brief`"
        ));
    };
    if brief.chars().count() > MAX_BRIEF_CHARS {
        return Err(format!(
            "invalid arguments: task {n}'s brief is over {MAX_BRIEF_CHARS} characters; \
                 point to files instead of pasting them"
        ));
    }
    let tools = match item.get("tools") {
        None => None,
        Some(Value::Array(names)) => {
            let mut out = Vec::with_capacity(names.len());
            for name in names {
                let Some(name) = name.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    return Err(format!(
                        "invalid arguments: task {n}'s `tools` must be tool names"
                    ));
                };
                out.push(name.to_owned());
            }
            Some(out)
        }
        Some(_) => {
            return Err(format!(
                "invalid arguments: task {n}'s `tools` must be a list of tool names"
            ));
        }
    };
    let model = match item.get("model") {
        None => None,
        Some(value) => {
            let model = value
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    format!("invalid arguments: task {n}'s model must be a non-empty string")
                })?;
            (model != "inherit").then(|| model.to_owned())
        }
    };
    let reasoning_effort = match item.get("reasoning_effort") {
        None => None,
        Some(value) => {
            let effort = value.as_str()
                    .and_then(|s| ReasoningEffort::parse(s).filter(|e| e.as_str() == s))
                    .ok_or_else(|| format!("invalid arguments: task {n} needs a supported reasoning_effort (off, none, minimal, low, medium, high, xhigh, max); omit to inherit"))?;
            Some(effort)
        }
    };
    let read_only = match item.get("read_only") {
        None => false,
        Some(value) => value.as_bool().ok_or_else(|| {
            format!("invalid arguments: task {n}'s read_only must be true or false")
        })?,
    };
    if item.get("title").is_some_and(|v| !v.is_string()) {
        return Err(format!(
            "invalid arguments: task {n}'s title must be a string"
        ));
    }
    let delivery_contract = match item.get("delivery_contract") {
        None => None,
        Some(value) => {
            if !read_only
                || tools
                    .as_ref()
                    .is_some_and(|names| names.as_slice() != ["read"])
            {
                return Err(format!(
                    "task {n}: exact-source evidence requires read_only:true and only the native read tool"
                ));
            }
            let contract: EvidenceContract = serde_json::from_value(value.clone())
                .map_err(|_| format!("task {n}: invalid exact-source evidence contract"))?;
            contract.validate()?;
            Some(contract)
        }
    };
    Ok(SpawnTask {
        brief,
        title: text(item, "title").map(|t| compact(&t, 60)),
        tools,
        model,
        reasoning_effort,
        read_only,
        delivery_contract,
    })
}

/// A fresh subagent for `task`: no persona, the parent's tools or the named
/// subset of them. Names the parent doesn't have are an error, so a scope
/// can never be broader than the parent's.
pub fn fresh_definition(
    task: &SpawnTask,
    parent_tools: &[String],
    plan_mode: bool,
    siblings: usize,
) -> Result<SubagentDefinition, String> {
    let spawnable: BTreeSet<&str> = parent_tools
        .iter()
        .map(String::as_str)
        .filter(|name| *name != SPAWN_TOOL_NAME && *name != AGENT_TOOL_NAME)
        .collect();
    if let Some(wanted) = &task.tools {
        let unknown: Vec<&str> = wanted
            .iter()
            .map(String::as_str)
            .filter(|name| !spawnable.contains(name))
            .collect();
        if !unknown.is_empty() {
            return Err(format!(
                "a subagent can only use tools you have; not available: {}. Available: {}",
                unknown.join(", "),
                spawnable.iter().copied().collect::<Vec<_>>().join(", ")
            ));
        }
    }
    let mut instructions = FRESH_INSTRUCTIONS.to_owned();
    append_team_note(&mut instructions, siblings);
    Ok(SubagentDefinition {
        name: FRESH_AGENT_NAME.to_owned(),
        description: "Fresh subagent for one parallel task".to_owned(),
        instructions,
        tools: if task.delivery_contract.is_some() {
            Some(vec!["read".into()])
        } else {
            task.tools.clone()
        },
        disallowed_tools: vec![SPAWN_TOOL_NAME.to_owned(), AGENT_TOOL_NAME.to_owned()],
        model: task.model.clone(),
        reasoning: task.reasoning_effort,
        max_turns: Some(FRESH_MAX_TURNS),
        read_only: plan_mode || task.read_only,
        allow_bash_in_read_only: plan_mode && task.delivery_contract.is_none(),
        isolation: WorkspaceIsolation::Shared,
        skills: Vec::new(),
        source: SubagentSource::Builtin,
    })
}

fn append_team_note(instructions: &mut String, admitted: usize) {
    if admitted > 1 {
        instructions.push_str(&format!(
            "\n\n{admitted} subagents were assigned together, including you; split work by file and stay inside yours."
        ));
    }
}

/// Check the exact resolved catalog entry before starting a child. An unchanged
/// parent route/effort needs no new validation, so legacy catalog-less harnesses
/// can still delegate without overrides. A new effort/model must not be silently
/// reinterpreted by an adapter.
pub(super) fn validate_effort(
    catalog: Option<&Catalog>,
    provider: &str,
    model: &str,
    explicit: Option<ReasoningEffort>,
    inherited_for_override: Option<ReasoningEffort>,
) -> Result<(), String> {
    let Some(effort) = explicit.or(inherited_for_override) else {
        return Ok(());
    };
    let (_, spec) = catalog.and_then(|c| c.find(provider, model)).ok_or_else(|| {
        format!("cannot verify reasoning effort for `{provider}/{model}`: no matching model in the attached catalog")
    })?;
    let levels = spec.effective_reasoning_levels();
    if !levels.contains(&effort) {
        let options = levels
            .iter()
            .map(|level| level.as_str())
            .collect::<Vec<_>>();
        let supported = if options.is_empty() {
            "no explicit levels".to_owned()
        } else {
            options.join(", ")
        };
        return Err(format!(
            "unsupported reasoning effort `{}` for `{provider}/{model}` (supported: {supported}); the child was not started",
            effort.as_str()
        ));
    }
    Ok(())
}

/// `text` cut to `max` characters, with a note saying how much was left out.
pub fn cap_result(text: &str, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max).collect();
    format!(
        "{kept}\n\n[result cut to {max} of {total} characters; ask for a shorter result or read \
         the files it names]"
    )
}

/// The one tool result a call returns: each subagent's status and result.
pub fn combine(results: &[(Option<String>, Result<String, String>)]) -> (String, bool) {
    combine_rows(results.iter().map(|(title, result)| {
        let (status, body) = match result {
            Ok(body) => (ReceiptStatus::Ok, body),
            Err(body) => (ReceiptStatus::Failed, body),
        };
        (title.as_deref(), status, body.as_str())
    }))
}

#[derive(Clone, Copy)]
enum ReceiptStatus {
    Ok,
    Failed,
    Rejected,
}

fn combine_rows<'a>(
    rows: impl Iterator<Item = (Option<&'a str>, ReceiptStatus, &'a str)>,
) -> (String, bool) {
    let (mut ok, mut failed, mut rejected) = (0, 0, 0);
    let mut detail = String::new();
    for (ix, (title, status, body)) in rows.enumerate() {
        let status = match status {
            ReceiptStatus::Ok => {
                ok += 1;
                "ok"
            }
            ReceiptStatus::Failed => {
                failed += 1;
                "failed"
            }
            ReceiptStatus::Rejected => {
                rejected += 1;
                "rejected"
            }
        };
        detail.push_str(&format!(
            "\n\n## {} · {} · {status}\n{}",
            ix + 1,
            title.unwrap_or("untitled"),
            cap_result(body.trim(), MAX_RESULT_CHARS)
        ));
    }
    let total = ok + failed + rejected;
    let summary = if rejected == 0 {
        format!(
            "{total} subagent{} finished ({ok} ok, {failed} failed).",
            if total == 1 { "" } else { "s" }
        )
    } else {
        format!(
            "{total} task{} processed ({ok} ok, {failed} failed, {rejected} rejected before start).",
            if total == 1 { "" } else { "s" }
        )
    };
    (format!("{summary}{detail}"), ok == 0)
}

/// One identity spans admission, setup and start. A dropped setup future
/// (parent cancelled while waiting) must not disappear from the lifecycle.
pub(super) struct FreshAttempt<'a> {
    runtime: &'a SubagentRuntime,
    pub(super) id: String,
    parent_call_id: Option<String>,
    description: String,
    settled: bool,
}

impl<'a> FreshAttempt<'a> {
    fn new(runtime: &'a SubagentRuntime, description: String) -> Result<Self, &'static str> {
        Ok(Self {
            runtime,
            id: SubagentRuntime::new_child_id()?,
            parent_call_id: PARENT_CALL_ID.try_with(Clone::clone).ok(),
            description,
            settled: false,
        })
    }

    pub(super) fn mark_started(&mut self) {
        self.settled = true;
    }

    fn reject(&mut self, reason: &str) {
        if !self.settled {
            self.settled = true;
            self.runtime.emit(SubagentEvent::Rejected {
                id: self.id.clone(),
                parent_call_id: self.parent_call_id.clone(),
                description: self.description.clone(),
                reason: cap_result(reason, MAX_RESULT_CHARS),
            });
        }
    }
}

impl Drop for FreshAttempt<'_> {
    fn drop(&mut self) {
        self.reject("The delegation ended before this task could start.");
    }
}

fn compact(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut out: String = flat.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Deliberately narrower substitute for an explicitly compatible host read tool.
/// No live path lookup or unbounded I/O: all reads use the original, admitted snapshot.
pub(super) struct EvidenceRead {
    pub source: Arc<FrozenEvidenceContract>,
    pub native: Arc<dyn Tool>,
}
impl Tool for EvidenceRead {
    fn name(&self) -> &str {
        "read"
    }
    fn spec(&self) -> ToolSpec {
        self.native.spec()
    }
    fn summarize(&self, args: &Value) -> String {
        self.native.summarize(args)
    }
    fn parallel_safe(&self) -> bool {
        true
    }
    fn read_only(&self) -> bool {
        true
    }
    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            #[derive(serde::Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Range {
                path: String,
                offset: Option<usize>,
                limit: Option<usize>,
            }
            if ctx.cancel.is_cancelled() {
                return ToolOutcome::error("Evidence read cancelled");
            }
            let Ok(range) = serde_json::from_value::<Range>(args) else {
                return ToolOutcome::error(
                    "Evidence read requires path and optional integer offset/limit",
                );
            };
            let Some(start) = range.offset.unwrap_or_default().checked_add(1) else {
                return ToolOutcome::error("Evidence read offset out of range");
            };
            match self
                .source
                .read_lines(&range.path, start, range.limit.unwrap_or(200))
            {
                Ok(text) if text.len() <= ctx.limits.max_output_bytes => ToolOutcome::ok(text),
                Ok(_) => ToolOutcome::error(
                    "Evidence read exceeds the current output limit; request fewer lines",
                ),
                Err(message) => ToolOutcome::error(message),
            }
        })
    }
}

/// The `spawn_subagents` tool, wired to a harness's subagent runtime.
#[derive(Clone, Debug)]
pub struct SpawnTool {
    runtime: Arc<SubagentRuntime>,
}

impl SpawnTool {
    pub(crate) fn new(runtime: Arc<SubagentRuntime>) -> Self {
        Self { runtime }
    }
}

impl Tool for SpawnTool {
    fn name(&self) -> &str {
        SPAWN_TOOL_NAME
    }

    fn spec(&self) -> ToolSpec {
        tool_spec(
            SPAWN_TOOL_NAME,
            format!(
                "Start fresh subagents for independent work that can run in parallel: \
                 separate files to change, separate questions to research, separate checks to run. \
                 Each gets only its brief (no memory of this chat), your workspace, your tools and \
                 permissions, and your model unless you name another. Put all the parallel briefs \
                 in one call (up to {MAX_SPAWN_TASKS}); the call returns when all of them finish, \
                 with each one's result. A rejected task does not stop valid siblings. Give every subagent its own files so they don't edit the \
                 same file. Work directly when the task is small or the steps depend on each other. \
                 Subagents cannot start subagents."
            ),
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "tasks": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_SPAWN_TASKS,
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "properties": {
                                "brief": {
                                    "type": "string",
                                    "description": "Self-contained task: the goal, the files or sources to use (and which files it may edit), constraints, and exactly what to report back."
                                },
                                "title": {
                                    "type": "string",
                                    "description": "3-6 word title shown to the user."
                                },
                                "tools": {
                                    "type": "array",
                                    "items": { "type": "string" },
                                    "description": "Rarely needed: limit this subagent to some of your tools, by plain tool name (e.g. [\"read\", \"search\", \"glob\"] for read-only research). Omit to give it all your tools."
                                },
                                "model": {
                                    "type": "string",
                                    "description": "Optional `<provider>/<model>`; omit to use your model."
                                },
                                "reasoning_effort": {
                                    "type": "string",
                                    "enum": ["off", "none", "minimal", "low", "medium", "high", "xhigh", "max"],
                                    "description": "Reasoning level for this task. Omit to inherit. Unsupported levels for the selected model are rejected, not downgraded."
                                },
                                "delivery_contract": {
                                    "type": "object", "additionalProperties": false,
                                    "description": "Optional literal source lookup, not verification of the whole brief. One explicitly read-only task per batch, read tool only. Specify a unique known substring per named file. Return verified source evidence or failure.",
                                    "properties": {"criteria":{"type":"array","minItems":1,"maxItems":4,"items":{
                                        "type":"object","additionalProperties":false,
                                        "properties":{"id":{"type":"string"},"path":{"type":"string"},"contains":{"type":"string"}},
                                        "required":["id","path","contains"]
                                    }}}, "required":["criteria"]
                                },
                                "read_only": {
                                    "type": "boolean",
                                    "description": "Set true for research or review: restrict the task to read-only/Plan-approved tools. A task cannot turn off the parent's Plan restrictions."
                                }
                            },
                            "required": ["brief"]
                        }
                    }
                },
                "required": ["tasks"]
            }),
        )
    }

    fn summarize(&self, arguments: &Value) -> String {
        let titles: Vec<String> = arguments
            .get("tasks")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .map(|item| {
                        item.get("title")
                            .or_else(|| item.get("brief"))
                            .and_then(Value::as_str)
                            .map(|t| compact(t, 40))
                            .unwrap_or_default()
                    })
                    .collect()
            })
            .unwrap_or_default();
        format!("{} subagents: {}", titles.len(), titles.join("; "))
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn read_only(&self) -> bool {
        false
    }

    fn allowed_in_plan_mode(&self) -> bool {
        true
    }

    fn timeout(&self, _limits: &ToolLimits) -> Option<Duration> {
        // Each subagent enforces its own deadline (see `execute_call`).
        None
    }

    fn execute<'a>(&'a self, arguments: Value, context: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            if !self.runtime.can_spawn() {
                return ToolOutcome::error(
                    "subagents cannot start subagents; do this work directly",
                );
            }
            let items = match task_items(&arguments, MAX_SPAWN_TASKS) {
                Ok(items) => items,
                Err(reason) => return ToolOutcome::error(reason),
            };
            // Resolve against one parent snapshot. Do not take permits, open a
            // worktree, or send any provider request during admission.
            let mut admissions = {
                let snapshot = self
                    .runtime
                    .snapshot
                    .read()
                    .unwrap_or_else(|p| p.into_inner());
                let Some(parent) = snapshot.as_ref() else {
                    return ToolOutcome::error("subagent runtime has no parent snapshot");
                };
                items
                    .iter()
                    .enumerate()
                    .map(|(ix, item)| {
                        let title = item
                            .get("title")
                            .and_then(Value::as_str)
                            .map(|t| compact(t, 60))
                            .filter(|t| !t.is_empty());
                        let admission = parse_task(item, ix + 1).and_then(|task| {
                            let definition = fresh_definition(
                                &task,
                                &parent.configured_tool_names,
                                parent.plan_mode,
                                1,
                            )?;
                            let route = self.runtime.resolve_route(&definition, parent)?;
                            validate_effort(
                                self.runtime.config.model_catalog.as_deref(),
                                route.provider.as_str(),
                                route.model.as_str(),
                                definition.reasoning,
                                definition
                                    .model
                                    .is_some()
                                    .then_some(parent.reasoning)
                                    .flatten(),
                            )?;
                            Ok((
                                AgentCallArgs {
                                    agent: Some(FRESH_AGENT_NAME.to_owned()),
                                    description: task.title,
                                    prompt: task.brief,
                                    resume: None,
                                    isolation: None,
                                    max_turns: None,
                                    fresh: Some(definition),
                                },
                                task.delivery_contract,
                            ))
                        });
                        (title, admission)
                    })
                    .collect::<Vec<_>>()
            };
            let admitted = admissions
                .iter()
                .filter(|(_, admission)| admission.is_ok())
                .count();
            for (_, args) in &mut admissions {
                if let Ok((args, _)) = args
                    && let Some(definition) = &mut args.fresh
                {
                    append_team_note(&mut definition.instructions, admitted);
                }
            }
            let runs = admissions
                .into_iter()
                .enumerate()
                .map(|(ix, (title, admission))| {
                    let receipt = FreshAttempt::new(
                        &self.runtime,
                        title.clone().unwrap_or_else(|| format!("Task {}", ix + 1)),
                    );
                    async move {
                        let mut attempt = match receipt {
                            Ok(attempt) => attempt,
                            Err(reason) => {
                                return (title, ReceiptStatus::Rejected, reason.to_owned());
                            }
                        };
                        let (status, body) = match admission {
                            Ok((args, contract)) => {
                                let outcome = self
                                    .runtime
                                    .execute_call_with_attempt(
                                        args,
                                        context,
                                        Some(&mut attempt),
                                        contract,
                                    )
                                    .await;
                                (
                                    if !attempt.settled {
                                        attempt.reject(&outcome.text);
                                        ReceiptStatus::Rejected
                                    } else if outcome.is_error {
                                        ReceiptStatus::Failed
                                    } else {
                                        ReceiptStatus::Ok
                                    },
                                    outcome.text,
                                )
                            }
                            Err(reason) => {
                                attempt.reject(&reason);
                                (ReceiptStatus::Rejected, reason)
                            }
                        };
                        (title, status, body)
                    }
                });
            // join_all returns input order even when completion order differs.
            let results = futures_util::future::join_all(runs).await;
            let (text, all_failed) = combine_rows(
                results
                    .iter()
                    .map(|(title, status, body)| (title.as_deref(), *status, body.as_str())),
            );
            if all_failed {
                ToolOutcome::error(text)
            } else {
                ToolOutcome::ok(text)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parent() -> Vec<String> {
        ["read", "grep", "bash", "edit", SPAWN_TOOL_NAME]
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn spawn_args_are_validated() {
        assert!(parse_tasks(&json!({}), 4).is_err());
        assert!(parse_tasks(&json!({"tasks": []}), 4).is_err());
        assert!(parse_tasks(&json!({"tasks": [{"title": "no brief"}]}), 4).is_err());
        assert!(parse_tasks(&json!({"tasks": [{"brief": "   "}]}), 4).is_err());
        assert!(parse_tasks(&json!({"tasks": [{"brief": "x", "tools": "read"}]}), 4).is_err());
        let long = "x".repeat(MAX_BRIEF_CHARS + 1);
        assert!(parse_tasks(&json!({"tasks": [{"brief": long}]}), 4).is_err());
        let ok = parse_tasks(
            &json!({"tasks": [
                {"brief": " Read a.rs ", "title": "Read  a", "tools": ["read"], "model": "inherit"},
                {"brief": "Read b.rs", "model": "openai/gpt-5"}
            ]}),
            4,
        )
        .unwrap();
        assert_eq!(ok[0].brief, "Read a.rs");
        assert_eq!(ok[0].title.as_deref(), Some("Read a"));
        assert_eq!(ok[0].tools.as_deref(), Some(&["read".to_owned()][..]));
        assert_eq!(ok[0].model, None);
        assert_eq!(ok[1].model.as_deref(), Some("openai/gpt-5"));
    }

    #[test]
    fn strict_evidence_contract_is_opt_in_and_singleton() {
        let base = json!({"brief":"find the declaration", "read_only":true,
            "delivery_contract":{"criteria":[{"id":"key","path":"src/lib.rs","contains":"DECLARATION"}]}});
        let admit = |t: Value| parse_tasks(&json!({"tasks":[t]}), MAX_SPAWN_TASKS);
        let task = admit(base.clone()).unwrap().remove(0);
        let definition = fresh_definition(&task, &parent(), true, 1).unwrap();
        assert_eq!(definition.tools, Some(vec!["read".into()]));
        assert!(!definition.allow_bash_in_read_only);
        for overlay in [
            json!({"read_only":false}),
            json!({"tools":[]}),
            json!({"tools":["read","bash"]}),
            json!({"delivery_contract":{"criteria":[]}}),
            json!({"delivery_contract":null}),
        ] {
            let mut task = base.clone();
            task.as_object_mut()
                .unwrap()
                .extend(overlay.as_object().unwrap().clone());
            assert!(admit(task).is_err());
        }
        assert!(parse_tasks(&json!({"tasks":[base, {"brief":"write a file"}]}), 4).is_err());
    }

    #[test]
    fn fresh_options_are_explicit_and_fail_closed() {
        let args = |extra: Value| {
            let mut task = json!({"brief": "review"});
            task.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            json!({"tasks": [task]})
        };
        for invalid in [
            json!({"reasoning_effort": "ultra"}),
            json!({"reasoning_effort": null}),
            json!({"reasoning_effort": 3}),
            json!({"effort": "high"}),
            json!({"tools": null}),
            json!({"title": false}),
            json!({"model": ""}),
            json!({"read_only": "true"}),
        ] {
            assert!(parse_tasks(&args(invalid), 4).is_err());
        }
        let tasks = parse_tasks(
            &args(json!({"reasoning_effort":"high","read_only":true})),
            4,
        )
        .unwrap();
        let definition = fresh_definition(&tasks[0], &parent(), false, 1).unwrap();
        assert_eq!(definition.reasoning, Some(ReasoningEffort::High));
        assert!(definition.read_only);
        assert!(!definition.allow_bash_in_read_only);
    }

    #[test]
    fn exact_model_must_support_requested_effort() {
        let catalog = Catalog::builtin()
            .with_overlay(
                r#"
version = 1
[[providers]]
id = "fixture"
name = "Fixture"
base_url = "http://localhost:1"
[[providers.models]]
id = "reader"
name = "Reader"
protocol = "openai-chat"
reasoning_levels = ["low", "high"]
[providers.models.capabilities]
reasoning = true
"#,
            )
            .unwrap();
        let check = |explicit, inherited| {
            validate_effort(Some(&catalog), "fixture", "reader", explicit, inherited)
        };
        assert!(check(Some(ReasoningEffort::High), Some(ReasoningEffort::Max)).is_ok());
        assert!(
            check(None, Some(ReasoningEffort::Max))
                .unwrap_err()
                .contains("child was not started")
        );
        assert!(validate_effort(None, "p", "m", Some(ReasoningEffort::High), None).is_err());
        assert!(validate_effort(None, "p", "m", None, None).is_ok());
    }

    #[test]
    fn a_call_is_capped_at_the_concurrency_limit() {
        let five: Vec<Value> = (0..5)
            .map(|i| json!({"brief": format!("task {i}")}))
            .collect();
        let err = parse_tasks(&json!({ "tasks": five }), MAX_SPAWN_TASKS).unwrap_err();
        assert!(err.contains("at most 4"), "{err}");
        let four: Vec<Value> = (0..4)
            .map(|i| json!({"brief": format!("task {i}")}))
            .collect();
        assert_eq!(
            parse_tasks(&json!({ "tasks": four }), MAX_SPAWN_TASKS)
                .unwrap()
                .len(),
            4
        );
    }

    #[test]
    fn a_scope_is_never_broader_than_the_parent() {
        let task = |tools: Option<Vec<&str>>| SpawnTask {
            brief: "b".into(),
            title: None,
            tools: tools.map(|t| t.into_iter().map(str::to_owned).collect()),
            model: None,
            reasoning_effort: None,
            read_only: false,
            delivery_contract: None,
        };
        let def = fresh_definition(&task(None), &parent(), false, 1).unwrap();
        assert_eq!(def.tools, None);
        assert!(def.disallowed_tools.contains(&SPAWN_TOOL_NAME.to_owned()));
        assert!(def.disallowed_tools.contains(&AGENT_TOOL_NAME.to_owned()));
        assert!(!def.read_only);
        let narrow =
            fresh_definition(&task(Some(vec!["read", "grep"])), &parent(), false, 1).unwrap();
        assert_eq!(narrow.tools.unwrap(), ["read", "grep"]);
        let err = fresh_definition(&task(Some(vec!["read", "web_fetch"])), &parent(), false, 1)
            .unwrap_err();
        assert!(err.contains("web_fetch"), "{err}");
        // Nobody can hand a subagent the spawn tool.
        assert!(fresh_definition(&task(Some(vec![SPAWN_TOOL_NAME])), &parent(), false, 1).is_err());
        // Plan mode makes it read-only.
        assert!(
            fresh_definition(&task(None), &parent(), true, 1)
                .unwrap()
                .read_only
        );
    }

    #[test]
    fn fresh_prompt_has_no_persona_and_warns_about_shared_files() {
        let task = SpawnTask {
            brief: "b".into(),
            title: None,
            tools: None,
            model: None,
            reasoning_effort: None,
            read_only: false,
            delivery_contract: None,
        };
        let solo = fresh_definition(&task, &parent(), false, 1).unwrap();
        assert_eq!(solo.name, FRESH_AGENT_NAME);
        assert!(solo.instructions.contains("You have no other role"));
        assert!(
            solo.instructions
                .contains("only edit the files your brief gives you")
        );
        assert!(!solo.instructions.contains("assigned together"));
        let team = fresh_definition(&task, &parent(), false, 3).unwrap();
        assert!(
            team.instructions
                .contains("3 subagents were assigned together")
        );
    }

    #[test]
    fn results_are_size_capped_and_errors_come_back_as_results() {
        let big = "y".repeat(MAX_RESULT_CHARS + 500);
        let capped = cap_result(&big, MAX_RESULT_CHARS);
        assert!(capped.starts_with(&"y".repeat(MAX_RESULT_CHARS)));
        assert!(capped.contains(&format!(
            "cut to {MAX_RESULT_CHARS} of {}",
            MAX_RESULT_CHARS + 500
        )));
        assert_eq!(cap_result("short", MAX_RESULT_CHARS), "short");

        let (text, all_failed) = combine(&[
            (Some("A".into()), Ok(big.clone())),
            (None, Err("subagent model request failed: boom".into())),
        ]);
        assert!(!all_failed);
        assert!(text.starts_with("2 subagents finished (1 ok, 1 failed)."));
        assert!(text.contains("## 1 · A · ok"));
        assert!(text.contains("## 2 · untitled · failed\nsubagent model request failed: boom"));
        assert!(text.chars().count() < MAX_RESULT_CHARS + 600);
        let (_, all_failed) = combine(&[(None, Err("x".into()))]);
        assert!(all_failed);
    }
}
