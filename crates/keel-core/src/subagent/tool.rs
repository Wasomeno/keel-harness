//! The `agent` tool exposed to the parent model for delegating scoped tasks to
//! isolated child `Harness` instances.

use std::sync::Arc;
use std::time::Duration;

use keel_llm_types::ToolSpec;
use keel_tools::{Tool, ToolContext, ToolFuture, ToolLimits, ToolOutcome, tool_spec};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::subagent::catalog::{SubagentDefinition, WorkspaceIsolation};
use crate::subagent::{SubagentCatalog, SubagentRuntime};

/// Tool name exposed to models and registries.
pub const AGENT_TOOL_NAME: &str = "agent";

#[derive(Debug, Deserialize)]
pub(crate) struct AgentCallArgs {
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    pub prompt: String,
    #[serde(default)]
    pub resume: Option<String>,
    #[serde(default)]
    pub isolation: Option<String>,
    #[serde(default)]
    pub max_turns: Option<usize>,
    /// A fresh subagent from `spawn_subagents`: run this definition instead
    /// of looking `agent` up in the catalog. Never read from model input.
    #[serde(skip)]
    pub fresh: Option<SubagentDefinition>,
}

/// The `agent` tool.
///
/// When created via [`AgentTool::preview`] (no attached runtime), it only
/// serves metadata for `keel tools --subagents`. Inside a `Harness`, it is
/// wired to [`SubagentRuntime`].
#[derive(Clone, Debug)]
pub struct AgentTool {
    runtime: Option<Arc<SubagentRuntime>>,
    catalog: SubagentCatalog,
}

impl AgentTool {
    pub(crate) fn new(runtime: Arc<SubagentRuntime>, catalog: SubagentCatalog) -> Self {
        Self {
            runtime: Some(runtime),
            catalog,
        }
    }

    /// Spec-only instance for `keel tools --subagents`.
    pub fn preview(catalog: SubagentCatalog) -> Self {
        Self {
            runtime: None,
            catalog,
        }
    }
}

impl Tool for AgentTool {
    fn name(&self) -> &str {
        AGENT_TOOL_NAME
    }

    fn spec(&self) -> ToolSpec {
        let catalog_names = self.catalog.names();
        let names = catalog_names.join(", ");
        let mut agent_prop = json!({
            "type": "string",
            "description": "Subagent profile name from the system prompt. Always set this explicitly for new subagents (use `explore` for read-only inspection so parallel calls run concurrently); optional only when `resume` is set."
        });
        if !catalog_names.is_empty() {
            agent_prop["enum"] = json!(catalog_names);
        }
        tool_spec(
            AGENT_TOOL_NAME,
            format!(
                "Use for independent work that can run in parallel or a specific unresolved question \
                 that benefits from an isolated context. Work directly when that takes less work. \
                 Use evidence already returned before calling another subagent or resuming one, and \
                 do not re-read files a subagent already verified unless a concrete gap remains or \
                 you need exact text to edit.\n\
                 Always pass `agent` explicitly for new calls (use `explore` for read-only research, \
                 and emit independent `agent` calls together in the same turn so they run concurrently). \
                 Use `isolation: \"worktree\"` when running multiple write subagents in parallel on a git \
                 repository.\n\
                 Returns: `subagent_id`, status, turn/token counts, optional worktree branch/diff, and \
                 a final summary when available. A capped read-only run may return partial source \
                 locations instead. Configured agents: {names}.\n\
                 On failure: unknown agent names list available agents; disallowed modes (such as write \
                 agents during plan mode) explain why and how to adjust the call."
            ),
            json!({
                "type": "object",
                "properties": {
                    "agent": agent_prop,
                    "description": {
                        "type": "string",
                        "description": "Short 3-8 word label describing the delegated task for progress output."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Self-contained task brief: goal, relevant file paths or constraints, and the exact output you want back."
                    },
                    "resume": {
                        "type": "string",
                        "description": "Continue a returned subagent_id with its existing history. Resume only for a named gap that could change the answer and is not cheaper to resolve directly. Name the gap in prompt and set max_turns to fit it."
                    },
                    "isolation": {
                        "type": "string",
                        "enum": ["shared", "worktree"],
                        "description": "Workspace isolation mode. `shared` uses the current workspace; `worktree` creates an isolated git worktree checkout for safe parallel edits."
                    },
                    "max_turns": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 64,
                        "description": "Optional turn budget cap for this invocation (cannot exceed the profile maximum)."
                    }
                },
                "required": ["prompt"]
            }),
        )
    }

    fn summarize(&self, arguments: &Value) -> String {
        let resume = arguments
            .get("resume")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let agent = arguments
            .get("agent")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let desc = arguments
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let prompt = arguments
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let label = desc.unwrap_or(prompt);
        let short_label = compact_one_line(label, 72);
        match (resume, agent) {
            (Some(id), Some(name)) => format!("resume {id} ({name}): {short_label}"),
            (Some(id), None) => format!("resume {id}: {short_label}"),
            (None, Some(name)) => format!("{name}: {short_label}"),
            (None, None) => format!("general: {short_label}"),
        }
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
        // Multi-turn subagents enforce `min(parent_deadline, config.default_timeout)`
        // internally while each inner tool call still honors `limits.timeout`.
        None
    }

    fn execute<'a>(&'a self, arguments: Value, context: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            let Some(runtime) = &self.runtime else {
                return ToolOutcome::error(
                    "subagent runtime is not attached; enable subagents on the harness first",
                );
            };
            let parsed: AgentCallArgs = match serde_json::from_value(arguments) {
                Ok(parsed) => parsed,
                Err(error) => {
                    return ToolOutcome::error(format!(
                        "invalid arguments: {error}; pass `{{\"agent\": \"explore\", \"prompt\": \"...\"}}`"
                    ));
                }
            };
            if parsed.prompt.trim().is_empty() {
                return ToolOutcome::error(
                    "invalid arguments: `prompt` is required and must be a non-empty task description",
                );
            }
            if let Some(raw_iso) = parsed.isolation.as_deref() {
                if WorkspaceIsolation::parse(raw_iso).is_none() {
                    return ToolOutcome::error(format!(
                        "invalid arguments: `isolation` must be `shared` or `worktree`, got `{raw_iso}`"
                    ));
                }
            }
            runtime.execute_call(parsed, context).await
        })
    }
}

fn compact_one_line(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        return flat;
    }
    let mut out: String = flat.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}
