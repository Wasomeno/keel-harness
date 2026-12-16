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

use keel_llm_types::ToolSpec;
use keel_tools::{Tool, ToolContext, ToolFuture, ToolLimits, ToolOutcome, tool_spec};
use serde_json::{Value, json};

use crate::subagent::catalog::{SubagentDefinition, SubagentSource, WorkspaceIsolation};
use crate::subagent::tool::AgentCallArgs;
use crate::subagent::{AGENT_TOOL_NAME, DEFAULT_MAX_CONCURRENT, SubagentRuntime};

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
}

/// Parses and validates a call's arguments: 1..=`max` tasks, each with a
/// non-empty brief under [`MAX_BRIEF_CHARS`].
pub fn parse_tasks(arguments: &Value, max: usize) -> Result<Vec<SpawnTask>, String> {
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
    let text = |item: &Value, key: &str| {
        item.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let mut tasks = Vec::with_capacity(list.len());
    for (ix, item) in list.iter().enumerate() {
        let n = ix + 1;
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
            None | Some(Value::Null) => None,
            Some(Value::Array(names)) => {
                let mut out = Vec::with_capacity(names.len());
                for name in names {
                    let Some(name) = name.as_str().map(str::trim).filter(|s| !s.is_empty())
                    else {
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
        tasks.push(SpawnTask {
            brief,
            title: text(item, "title").map(|t| compact(&t, 60)),
            tools,
            model: text(item, "model").filter(|m| m != "inherit"),
        });
    }
    Ok(tasks)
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
    if siblings > 1 {
        instructions.push_str(&format!(
            "\n\n{} subagents were started together, including you; split work by file and stay \
             inside yours.",
            siblings
        ));
    }
    Ok(SubagentDefinition {
        name: FRESH_AGENT_NAME.to_owned(),
        description: "Fresh subagent for one parallel task".to_owned(),
        instructions,
        tools: task.tools.clone(),
        disallowed_tools: vec![SPAWN_TOOL_NAME.to_owned(), AGENT_TOOL_NAME.to_owned()],
        model: task.model.clone(),
        reasoning: None,
        max_turns: Some(FRESH_MAX_TURNS),
        read_only: plan_mode,
        allow_bash_in_read_only: plan_mode,
        isolation: WorkspaceIsolation::Shared,
        skills: Vec::new(),
        source: SubagentSource::Builtin,
    })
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
    let failed = results.iter().filter(|(_, r)| r.is_err()).count();
    let mut out = format!(
        "{} subagent{} finished ({} ok, {failed} failed).",
        results.len(),
        if results.len() == 1 { "" } else { "s" },
        results.len() - failed
    );
    for (ix, (title, result)) in results.iter().enumerate() {
        let title = title.as_deref().unwrap_or("untitled");
        let (status, body) = match result {
            Ok(body) => ("ok", body),
            Err(body) => ("failed", body),
        };
        out.push_str(&format!(
            "\n\n## {} · {title} · {status}\n{}",
            ix + 1,
            cap_result(body.trim(), MAX_RESULT_CHARS)
        ));
    }
    (out, failed == results.len())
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
                 with each one's result. Give every subagent its own files so they don't edit the \
                 same file. Work directly when the task is small or the steps depend on each other. \
                 Subagents cannot start subagents."
            ),
            json!({
                "type": "object",
                "properties": {
                    "tasks": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": MAX_SPAWN_TASKS,
                        "items": {
                            "type": "object",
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
            let tasks = match parse_tasks(&arguments, MAX_SPAWN_TASKS) {
                Ok(tasks) => tasks,
                Err(message) => return ToolOutcome::error(message),
            };
            let Some((parent_tools, plan_mode)) = self.runtime.parent_scope() else {
                return ToolOutcome::error("subagent runtime has no parent snapshot");
            };
            let mut calls = Vec::with_capacity(tasks.len());
            for task in &tasks {
                let definition =
                    match fresh_definition(task, &parent_tools, plan_mode, tasks.len()) {
                        Ok(definition) => definition,
                        Err(message) => return ToolOutcome::error(message),
                    };
                calls.push(AgentCallArgs {
                    agent: Some(FRESH_AGENT_NAME.to_owned()),
                    description: task.title.clone(),
                    prompt: task.brief.clone(),
                    resume: None,
                    isolation: None,
                    max_turns: None,
                    fresh: Some(definition),
                });
            }
            let runs = calls
                .into_iter()
                .map(|args| self.runtime.execute_call(args, context));
            let outcomes = futures_util::future::join_all(runs).await;
            let results: Vec<(Option<String>, Result<String, String>)> = tasks
                .iter()
                .zip(outcomes)
                .map(|(task, outcome)| {
                    let text = outcome.text.clone();
                    (
                        task.title.clone(),
                        if outcome.is_error { Err(text) } else { Ok(text) },
                    )
                })
                .collect();
            let (text, all_failed) = combine(&results);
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
    fn a_call_is_capped_at_the_concurrency_limit() {
        let five: Vec<Value> = (0..5).map(|i| json!({"brief": format!("task {i}")})).collect();
        let err = parse_tasks(&json!({ "tasks": five }), MAX_SPAWN_TASKS).unwrap_err();
        assert!(err.contains("at most 4"), "{err}");
        let four: Vec<Value> = (0..4).map(|i| json!({"brief": format!("task {i}")})).collect();
        assert_eq!(parse_tasks(&json!({ "tasks": four }), MAX_SPAWN_TASKS).unwrap().len(), 4);
    }

    #[test]
    fn a_scope_is_never_broader_than_the_parent() {
        let task = |tools: Option<Vec<&str>>| SpawnTask {
            brief: "b".into(),
            title: None,
            tools: tools.map(|t| t.into_iter().map(str::to_owned).collect()),
            model: None,
        };
        let def = fresh_definition(&task(None), &parent(), false, 1).unwrap();
        assert_eq!(def.tools, None);
        assert!(def.disallowed_tools.contains(&SPAWN_TOOL_NAME.to_owned()));
        assert!(def.disallowed_tools.contains(&AGENT_TOOL_NAME.to_owned()));
        assert!(!def.read_only);
        let narrow = fresh_definition(&task(Some(vec!["read", "grep"])), &parent(), false, 1)
            .unwrap();
        assert_eq!(narrow.tools.unwrap(), ["read", "grep"]);
        let err = fresh_definition(&task(Some(vec!["read", "web_fetch"])), &parent(), false, 1)
            .unwrap_err();
        assert!(err.contains("web_fetch"), "{err}");
        // Nobody can hand a subagent the spawn tool.
        assert!(
            fresh_definition(&task(Some(vec![SPAWN_TOOL_NAME])), &parent(), false, 1).is_err()
        );
        // Plan mode makes it read-only.
        assert!(fresh_definition(&task(None), &parent(), true, 1).unwrap().read_only);
    }

    #[test]
    fn fresh_prompt_has_no_persona_and_warns_about_shared_files() {
        let task = SpawnTask {
            brief: "b".into(),
            title: None,
            tools: None,
            model: None,
        };
        let solo = fresh_definition(&task, &parent(), false, 1).unwrap();
        assert_eq!(solo.name, FRESH_AGENT_NAME);
        assert!(solo.instructions.contains("You have no other role"));
        assert!(solo.instructions.contains("only edit the files your brief gives you"));
        assert!(!solo.instructions.contains("started together"));
        let team = fresh_definition(&task, &parent(), false, 3).unwrap();
        assert!(team.instructions.contains("3 subagents were started together"));
    }

    #[test]
    fn results_are_size_capped_and_errors_come_back_as_results() {
        let big = "y".repeat(MAX_RESULT_CHARS + 500);
        let capped = cap_result(&big, MAX_RESULT_CHARS);
        assert!(capped.starts_with(&"y".repeat(MAX_RESULT_CHARS)));
        assert!(capped.contains(&format!("cut to {MAX_RESULT_CHARS} of {}", MAX_RESULT_CHARS + 500)));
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
