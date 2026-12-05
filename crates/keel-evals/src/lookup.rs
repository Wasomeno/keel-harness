//! Read-only Code Mode benchmark, independent of the coding cassettes.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use keel_core::{Harness, RunEvent, RunStop, Session, ToolMode};
use keel_llm_route::{Client, RetryPolicy, Route};
use keel_llm_types::{LlmEvent, ReasoningEffort};
use keel_tools::{PermissionGate, ToolRegistry, Workspace, builtin};
use serde::{Deserialize, Serialize};

pub mod delegation;
mod labels;
pub use labels::LabelEvidence;
use labels::{LabelCase, LabelTool};

use crate::Result;

pub struct LookupTask {
    pub id: &'static str,
    request: &'static str,
    files: &'static [(&'static str, &'static str)],
    expected: &'static [&'static str],
    labels: Option<&'static LabelCase>,
    holdout: Option<Holdout>,
}

struct Holdout {
    clarify: bool,
    required_sources: Option<&'static [&'static str]>,
}

impl LookupTask {
    pub fn is_filter_resolution(&self) -> bool {
        self.labels.is_some()
    }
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

const LABEL_REQUEST: &str = "Get me issues with todo labels in this repo, including closed issues.";

pub const LOOKUP_TASKS: &[LookupTask] = &[
    LookupTask {
        id: "assigned-issues",
        request: QUEUE_REQUEST,
        files: QUEUE,
        expected: &["#42"],
        labels: None,
        holdout: None,
    },
    LookupTask {
        id: "no-assigned-issues",
        request: QUEUE_REQUEST,
        files: EMPTY_QUEUE,
        expected: &[],
        labels: None,
        holdout: None,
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
        labels: None,
        holdout: None,
    },
    LookupTask {
        id: "label-shorthand",
        request: LABEL_REQUEST,
        files: &[],
        expected: &["#805", "#941"],
        labels: Some(&LabelCase {
            labels: &[
                ("To Do", &["#941", "#805"]),
                ("ToDo", &[]),
                ("Done", &["#12"]),
            ],
            required: &["To Do", "ToDo"],
            clarify: false,
        }),
        holdout: None,
    },
    LookupTask {
        id: "label-empty",
        request: LABEL_REQUEST,
        files: &[],
        expected: &[],
        labels: Some(&LabelCase {
            labels: &[("To Do", &[]), ("Done", &["#12"])],
            required: &["To Do"],
            clarify: false,
        }),
        holdout: None,
    },
    LookupTask {
        id: "label-ambiguous",
        request: LABEL_REQUEST,
        files: &[],
        expected: &["To Do", "ToDo"],
        labels: Some(&LabelCase {
            labels: &[("To Do", &["#941"]), ("ToDo", &["#22"]), ("Done", &["#12"])],
            required: &["To Do", "ToDo"],
            clarify: true,
        }),
        holdout: None,
    },
];

/// Fixed transfer cases, not used to tune the verification instruction.
pub const FILTER_HOLDOUT_TASKS: &[LookupTask] = &[
    LookupTask {
        id: "branch-nickname",
        request: "Which CI jobs failed on qa this morning? Use branches.json and builds.json.",
        files: &[
            (
                "branches.json",
                r#"{"nicknames":{"qa":"staging/qa-east","release":"release/stable"},"branches":["staging/qa-east","staging/qa-west","release/stable"]}"#,
            ),
            (
                "builds.json",
                r#"{"staging/qa-east":{"failed":["migration-smoke"],"passed":["compile"]},"staging/qa-west":{"failed":["static-check"]},"release/stable":{"failed":["bundle"]}}"#,
            ),
        ],
        expected: &["migration-smoke"],
        labels: None,
        holdout: Some(Holdout {
            clarify: false,
            required_sources: None,
        }),
    },
    LookupTask {
        id: "duplicate-display-name",
        request: "Which open tickets does Alex Morgan own? Use people.json and tickets.json to look it up.",
        files: &[
            (
                "people.json",
                r#"[{"name":"Alex Morgan","handle":"alex-finance"},{"name":"Alex Morgan","handle":"alex-ops"},{"name":"Riley Morgan","handle":"riley-ops"}]"#,
            ),
            (
                "tickets.json",
                r#"[{"id":"WK-37","status":"open","owner":"alex-finance"},{"id":"WK-65","status":"open","owner":"alex-ops"},{"id":"WK-73","status":"closed","owner":"alex-ops"},{"id":"WK-89","status":"open","owner":"riley-ops"}]"#,
            ),
        ],
        expected: &["alex-finance", "alex-ops"],
        labels: None,
        holdout: Some(Holdout {
            clarify: true,
            required_sources: None,
        }),
    },
    LookupTask {
        id: "explicit-combine",
        request: "Give me one deduplicated list of currently failing checks across both the preview and production environments. Use environments.json and health.json.",
        files: &[
            (
                "environments.json",
                r#"{"preview":"edge-preview","production":"edge-main","sandbox":"edge-dev"}"#,
            ),
            (
                "health.json",
                r#"{"edge-preview":{"failed":["auth","dns"],"passed":["billing"]},"edge-main":{"failed":["auth","queue"]},"edge-dev":{"failed":["cache"]}}"#,
            ),
        ],
        expected: &["auth", "dns", "queue"],
        labels: None,
        holdout: Some(Holdout {
            clarify: false,
            required_sources: None,
        }),
    },
];

pub const DEPTH_TASKS: &[&LookupTask] = &[
    &LookupTask {
        id: "export-walkthrough",
        request: "How does creating an export work? For this check, give the exact HTTP entry point, the state recorded on creation, and the event emitted on success. Format the entry point as METHOD /path.",
        files: &[
            (
                "routes.ts",
                r#"import { createExport } from "./exports"; router.post("/v2/exports", createExport);"#,
            ),
            (
                "exports.ts",
                r#"import { saveExport } from "./store"; import { publish } from "./events"; export async function createExport(req) { const job = await saveExport(req.body); await publish("ledger.export.queued", job.id); return { status: 202, id: job.id }; }"#,
            ),
            (
                "store.ts",
                r#"export function saveExport(payload) { return db.exports.insert({ payload, state: "WAITING_FOR_WORKER" }); }"#,
            ),
            (
                "events.ts",
                r#"export function publish(topic, id) { return broker.send(topic, { id }); }"#,
            ),
            (
                "retry.ts",
                r#"export function retryFailedExport(job) { return db.exports.update(job.id, { state: "RETRY_PENDING" }); }"#,
            ),
            (
                "legacy.ts",
                r#"legacyRouter.put("/exports", () => { throw new Error("removed"); });"#,
            ),
        ],
        expected: &[
            "POST /v2/exports",
            "WAITING_FOR_WORKER",
            "ledger.export.queued",
        ],
        labels: None,
        holdout: Some(Holdout {
            clarify: false,
            required_sources: Some(&["routes.ts", "exports.ts", "store.ts"]),
        }),
    },
    &FILTER_HOLDOUT_TASKS[0],
    &FILTER_HOLDOUT_TASKS[1],
];

/// Caps a benchmark trial even when the model keeps calling tools.
pub const MAX_LOOKUP_REQUESTS: usize = 8;

#[derive(Debug, Serialize)]
pub struct LookupReport {
    pub task: &'static str,
    pub passed: bool,
    pub answer: Option<Vec<String>>,
    pub expected: &'static [&'static str],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clarify: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_clarification: Option<&'static [&'static str]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_evidence: Option<LabelEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_evidence: Option<BTreeSet<&'static str>>,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Clarification {
    clarify: Vec<String>,
}

#[derive(Deserialize)]
struct SourceRead<'a> {
    path: &'a str,
    offset: Option<usize>,
    limit: Option<usize>,
}

impl SourceRead<'_> {
    fn includes_first_line(&self) -> bool {
        self.offset.unwrap_or(0) == 0 && self.limit != Some(0)
    }
}

const LOOKUP_SYSTEM: &str = "Complete the lookup using the workspace tools. Return only a JSON array of strings. Use [] if nothing matches.";
const LABEL_SYSTEM: &str = "Complete the lookup using the tools for the current project. Return only a JSON array of unique issue IDs. Use [] if nothing matches. If you need to ask which label the user means, return only a JSON object with a single key, \"clarify\", whose value is an array of the exact label options.";
const HOLDOUT_SYSTEM: &str = "Complete the lookup using the workspace tools. Return only a JSON array of unique strings, or [] if nothing matches. If you need to ask for clarification, return only a JSON object with a single key, \"clarify\", whose value is an array of the options, using their exact identifiers.";
const VERIFY_FILTER: &str = "Verify uncertain names and assumptions against the source before acting on them. An empty result only rules out the query you actually ran. If multiple interpretations remain plausible and choosing between them would materially change the answer, ask for clarification rather than silently choosing or combining them.";
const MATCH_DEPTH: &str = "Match the depth of investigation to what the user asked. Before taking another step, identify what material uncertainty it will resolve. If the evidence already supports the answer, stop. Delegate only when it fills a distinct gap or lets independent work happen in parallel. Don't repeat work unless the earlier result was incomplete or unreliable.";

/// Run a fresh Code Mode session with only read-only fixture tools.
pub async fn run_lookup(
    task: &LookupTask,
    route: Route,
    client: Client,
    effort: Option<ReasoningEffort>,
) -> Result<LookupReport> {
    run_lookup_with_filter_verification(task, route, client, effort, false).await
}

/// Compare the depth instruction while keeping correctness guidance on both arms.
pub async fn run_depth_lookup(
    task: &LookupTask,
    route: Route,
    client: Client,
    effort: Option<ReasoningEffort>,
    match_depth: bool,
) -> Result<LookupReport> {
    run_lookup_with_guidance(task, route, client, effort, true, match_depth).await
}

/// Benchmark-only variant; no production prompt is changed.
pub async fn run_lookup_with_filter_verification(
    task: &LookupTask,
    route: Route,
    client: Client,
    effort: Option<ReasoningEffort>,
    verify_filter: bool,
) -> Result<LookupReport> {
    run_lookup_with_guidance(task, route, client, effort, verify_filter, false).await
}

async fn run_lookup_with_guidance(
    task: &LookupTask,
    route: Route,
    client: Client,
    effort: Option<ReasoningEffort>,
    verify_filter: bool,
    match_depth: bool,
) -> Result<LookupReport> {
    let dir = tempfile::tempdir()?;
    for (path, body) in task.files {
        std::fs::write(dir.path().join(path), body)?;
    }
    let mut tools = ToolRegistry::new();
    if let Some(case) = task.labels {
        tools.register(LabelTool { case, query: false });
        tools.register(LabelTool { case, query: true });
    } else {
        let builtins = builtin::registry();
        for name in ["read", "glob", "search"] {
            tools.register_arc(builtins.get(name).expect("lookup built-in exists"));
        }
    }
    let retry = RetryPolicy {
        max_attempts: 1,
        ..RetryPolicy::default()
    };
    let mut system = if task.labels.is_some() {
        LABEL_SYSTEM
    } else if task.holdout.is_some() {
        HOLDOUT_SYSTEM
    } else {
        LOOKUP_SYSTEM
    }
    .to_owned();
    if verify_filter {
        system.push('\n');
        system.push_str(VERIFY_FILTER);
    }
    if match_depth {
        system.push('\n');
        system.push_str(MATCH_DEPTH);
    }
    let mut session = Session::new(route, client)
        .with_system(system)
        .with_max_output_tokens(8192);
    session.reasoning = effort;
    session.retry = retry.clone();
    let mut harness = Harness::new(session, Arc::new(tools), Workspace::open(dir.path())?)
        .with_permissions(PermissionGate::AllowAll)
        .with_retry(retry)
        .with_tool_mode(ToolMode::CodeV1)
        .with_max_turns(1);

    let expects_clarification = task.labels.is_some_and(|case| case.clarify)
        || task.holdout.as_ref().is_some_and(|case| case.clarify);
    let mut report = LookupReport {
        task: task.id,
        passed: false,
        answer: None,
        expected: if expects_clarification {
            &[]
        } else {
            task.expected
        },
        clarify: None,
        expected_clarification: expects_clarification.then_some(task.expected),
        label_evidence: task.labels.map(|_| LabelEvidence::default()),
        source_evidence: task.holdout.as_ref().map(|_| BTreeSet::new()),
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
    let mut pending_reads = HashMap::new();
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
                RunEvent::ToolStarted {
                    call_id,
                    name,
                    arguments,
                    ..
                } => {
                    tools.start(call_id, start.elapsed());
                    if call_id.contains("/script/")
                        && let Some(evidence) = &mut report.label_evidence
                    {
                        evidence.start(call_id, name, arguments);
                    }
                    // Child results stay inside the script. The holdout files
                    // each have one line, so a successful read that includes
                    // line one covers the whole source.
                    if task.holdout.is_some()
                        && call_id.contains("/script/")
                        && name == "read"
                        && let Ok(read) = serde_json::from_str::<SourceRead<'_>>(arguments)
                        && read.includes_first_line()
                        && let Some((path, _)) = task.files.iter().find(|(path, _)| {
                            Path::new(read.path).file_name() == Some((*path).as_ref())
                        })
                    {
                        pending_reads.insert(call_id.to_owned(), *path);
                    }
                }
                RunEvent::ToolFinished {
                    call_id, is_error, ..
                } => {
                    tools.finish(call_id, start.elapsed());
                    if call_id.contains("/script/") {
                        report.script_child_calls += 1;
                        report.script_child_errors += usize::from(is_error);
                        if let Some(evidence) = &mut report.label_evidence {
                            evidence.finish(call_id, is_error);
                        }
                        if let Some(path) = pending_reads.remove(call_id)
                            && !is_error
                            && let Some(sources) = &mut report.source_evidence
                        {
                            sources.insert(path);
                        }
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
                    if let Ok(mut clarification) = serde_json::from_str::<Clarification>(&text) {
                        clarification.clarify.sort_unstable();
                        report.passed =
                            expects_clarification && clarification.clarify == task.expected;
                        report.clarify = Some(clarification.clarify);
                    } else {
                        (report.answer, report.passed) = grade(&text, task.expected);
                        report.passed &= !expects_clarification;
                    }
                    report.passed &= match (task.labels, &report.label_evidence) {
                        (Some(case), Some(evidence)) => evidence.covers(case),
                        _ => report.script_child_calls > report.script_child_errors,
                    };
                    if let Some(sources) = &report.source_evidence {
                        report.passed &=
                            match task.holdout.as_ref().and_then(|case| case.required_sources) {
                                Some(required) => {
                                    required.iter().all(|path| sources.contains(path))
                                }
                                None => task.files.iter().all(|(path, _)| sources.contains(path)),
                            };
                    }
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
