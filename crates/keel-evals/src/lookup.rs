//! Read-only Code Mode benchmark, independent of the coding cassettes.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use keel_core::{Harness, RunEvent, RunStop, Session, ToolMode};
use keel_llm_route::{Client, RetryPolicy, Route};
use keel_llm_types::{LlmEvent, ReasoningEffort};
use keel_tools::{PermissionGate, ToolRegistry, Workspace, builtin};
use serde::Serialize;

use crate::Result;

pub struct LookupTask {
    pub id: &'static str,
    request: &'static str,
    files: &'static [(&'static str, &'static str)],
    expected: &'static [&'static str],
}

const QUEUE: &[(&str, &str)] = &[
    ("workspace.json", r#"{"project":"web","account":"sam"}"#),
    (
        "inbox.json",
        r##"[
  {"id":"#42","project":"web","account":"sam","state":"pending","kind":"issue","action":"assigned"},
  {"id":"!17","project":"web","account":"sam","state":"pending","kind":"merge_request","action":"review_requested"},
  {"id":"#43","project":"web","account":"sam","state":"pending","kind":"issue","action":"mentioned"},
  {"id":"#44","project":"web","account":"sam","state":"done","kind":"issue","action":"assigned"},
  {"id":"#45","project":"api","account":"sam","state":"pending","kind":"issue","action":"assigned"},
  {"id":"#46","project":"web","account":"jo","state":"pending","kind":"issue","action":"assigned"},
  {"id":"#42","project":"web","account":"sam","state":"pending","kind":"issue","action":"assigned"}
]"##,
    ),
];

const EMPTY_QUEUE: &[(&str, &str)] = &[
    ("workspace.json", QUEUE[0].1),
    (
        "inbox.json",
        r##"[
  {"id":"!17","project":"web","account":"sam","state":"pending","kind":"merge_request","action":"review_requested"},
  {"id":"#44","project":"web","account":"sam","state":"done","kind":"issue","action":"assigned"}
]"##,
    ),
];

const QUEUE_REQUEST: &str = "Find my pending assigned issue To-Dos for the current project. \
Use workspace.json to identify me and the project, and inbox.json for the To-Dos. \
Return their unique IDs.";

pub const LOOKUP_TASKS: &[LookupTask] = &[
    LookupTask {
        id: "assigned-issues",
        request: QUEUE_REQUEST,
        files: QUEUE,
        expected: &["#42"],
    },
    LookupTask {
        id: "no-assigned-issues",
        request: QUEUE_REQUEST,
        files: EMPTY_QUEUE,
        expected: &[],
    },
    LookupTask {
        id: "failed-current-builds",
        request: "Read current.txt to identify the current branch. Read the two build reports \
reports-linux.csv and reports-macos.csv (columns: branch, job, status). \
Return the unique job names with failed status on the current branch.",
        files: &[
            ("current.txt", "release\n"),
            (
                "reports-linux.csv",
                "branch,job,status\nrelease,unit,failed\nrelease,lint,passed\nmain,package,failed\n",
            ),
            (
                "reports-macos.csv",
                "branch,job,status\nrelease,bundle,failed\nrelease,unit,failed\nmain,upload,failed\n",
            ),
        ],
        expected: &["bundle", "unit"],
    },
];

/// Caps a benchmark trial even when the model keeps calling tools.
pub const MAX_LOOKUP_REQUESTS: usize = 8;

#[derive(Debug, Serialize)]
pub struct LookupReport {
    pub task: &'static str,
    pub passed: bool,
    pub answer: Option<Vec<String>>,
    pub expected: &'static [&'static str],
    pub stop: String,
    pub model_requests: usize,
    pub model_tool_calls: usize,
    pub script_calls: usize,
    pub catalog_calls: usize,
    pub script_child_calls: usize,
    pub script_child_errors: usize,
    pub wall_ms: u64,
    pub first_answer_ms: Option<u64>,
    /// Wall time with at least one tool running. Nested or parallel calls
    /// overlap rather than inflating the total.
    pub tool_wall_ms: u64,
    /// Includes model/provider time and harness overhead outside tools.
    pub non_tool_wall_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

#[derive(Default)]
struct ToolClock {
    active: HashSet<String>,
    started: Option<Duration>,
    elapsed: Duration,
}

impl ToolClock {
    fn start(&mut self, id: &str, now: Duration) {
        if self.active.is_empty() {
            self.started = Some(now);
        }
        self.active.insert(id.into());
    }

    fn finish(&mut self, id: &str, now: Duration) {
        if self.active.remove(id) && self.active.is_empty() {
            self.close(now);
        }
    }

    fn close(&mut self, now: Duration) {
        if let Some(start) = self.started.take() {
            self.elapsed += now.saturating_sub(start);
        }
        self.active.clear();
    }
}

fn ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn grade(text: &str, expected: &[&str]) -> (Option<Vec<String>>, bool) {
    let Ok(mut answer) = serde_json::from_str::<Vec<String>>(text) else {
        return (None, false);
    };
    answer.sort_unstable();
    let passed = answer == expected;
    (Some(answer), passed)
}

/// Run a fresh Code Mode session with only read-only fixture tools.
pub async fn run_lookup(
    task: &LookupTask,
    route: Route,
    client: Client,
    effort: Option<ReasoningEffort>,
) -> Result<LookupReport> {
    let dir = tempfile::tempdir()?;
    for (path, body) in task.files {
        std::fs::write(dir.path().join(path), body)?;
    }
    let builtins = builtin::registry();
    let mut tools = ToolRegistry::new();
    for name in ["read", "glob", "search"] {
        tools.register_arc(builtins.get(name).expect("lookup built-in exists"));
    }
    let retry = RetryPolicy {
        max_attempts: 1,
        ..RetryPolicy::default()
    };
    let mut session = Session::new(route, client)
        .with_system("Complete the lookup using the workspace tools. Return only a JSON array of strings. Use [] if nothing matches.")
        .with_max_output_tokens(8192);
    session.reasoning = effort;
    session.retry = retry.clone();
    let mut harness = Harness::new(session, Arc::new(tools), Workspace::open(dir.path())?)
        .with_permissions(PermissionGate::AllowAll)
        .with_retry(retry)
        .with_tool_mode(ToolMode::CodeV1)
        .with_max_turns(1);

    let mut report = LookupReport {
        task: task.id,
        passed: false,
        answer: None,
        expected: task.expected,
        stop: "request_limit".into(),
        model_requests: 0,
        model_tool_calls: 0,
        script_calls: 0,
        catalog_calls: 0,
        script_child_calls: 0,
        script_child_errors: 0,
        wall_ms: 0,
        first_answer_ms: None,
        tool_wall_ms: 0,
        non_tool_wall_ms: 0,
        input_tokens: 0,
        output_tokens: 0,
    };
    let start = Instant::now();
    let mut tools = ToolClock::default();
    for round in 0..MAX_LOOKUP_REQUESTS {
        let input = if round == 0 { task.request } else { "" };
        let mut first_text = None;
        report.model_requests += 1;
        let outcome = harness
            .run(input, |event| match event {
                RunEvent::Model(LlmEvent::TextDelta { delta, .. }) if !delta.trim().is_empty() => {
                    first_text.get_or_insert_with(|| start.elapsed());
                }
                RunEvent::Model(LlmEvent::ToolCall { call, .. }) => {
                    report.model_tool_calls += 1;
                    match call.name.as_str() {
                        "script" => report.script_calls += 1,
                        "script_tools" => report.catalog_calls += 1,
                        _ => {}
                    }
                }
                RunEvent::ToolStarted { call_id, .. } => {
                    tools.start(call_id, start.elapsed());
                }
                RunEvent::ToolFinished {
                    call_id, is_error, ..
                } => {
                    tools.finish(call_id, start.elapsed());
                    if call_id.contains("/script/") {
                        report.script_child_calls += 1;
                        report.script_child_errors += usize::from(is_error);
                    }
                }
                _ => {}
            })
            .await;
        tools.close(start.elapsed());
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(_) => {
                report.stop = "request_error".into();
                break;
            }
        };
        let usage = outcome.usage + outcome.compaction_usage;
        report.input_tokens += usage.input_tokens;
        report.output_tokens += usage.output_tokens;
        match outcome.stop {
            RunStop::MaxTurns => {}
            RunStop::EndTurn => {
                report.stop = "end_turn".into();
                report.first_answer_ms = first_text.map(ms);
                let text = outcome.last.as_ref().map(|answer| answer.text());
                if let Some(text) = text {
                    (report.answer, report.passed) = grade(&text, task.expected);
                    report.passed &= report.script_child_calls > report.script_child_errors;
                }
                break;
            }
            stop => {
                report.stop = format!("{stop:?}");
                break;
            }
        }
    }
    let elapsed = start.elapsed();
    report.wall_ms = ms(elapsed);
    report.tool_wall_ms = ms(tools.elapsed);
    report.non_tool_wall_ms = ms(elapsed.saturating_sub(tools.elapsed));
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_answers_reject_review_requests_duplicates_and_prose() {
        assert!(grade(r##"["#42"]"##, &["#42"]).1);
        assert!(!grade(r##"["#42", "!17"]"##, &["#42"]).1);
        assert!(!grade(r##"["#42", "#42"]"##, &["#42"]).1);
        assert!(!grade(r#"["!17"]"#, &[]).1);
        assert!(!grade("No issues.", &[]).1);
        assert!(grade("[]", &[]).1);
        assert!(grade(r#"["unit","bundle"]"#, &["bundle", "unit"]).1);
    }

    #[test]
    fn tool_time_counts_nested_and_parallel_intervals_once() {
        let mut clock = ToolClock::default();
        let t = Duration::from_millis;
        clock.start("script", t(5));
        clock.start("a", t(8));
        clock.start("b", t(9));
        clock.finish("b", t(11));
        clock.finish("a", t(14));
        clock.finish("script", t(15));
        clock.start("catalog", t(25));
        clock.finish("catalog", t(28));
        assert_eq!(clock.elapsed, t(13));
    }
}
