//! Compares two explicit read-only workflows, not automatic routing.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{OnceLock, Weak};

use keel_core::{SubagentCatalog, SubagentConfig, SubagentEvent};
use keel_llm_types::ToolSpec;
use keel_tools::{Tool, ToolContext, ToolFuture, ToolOutcome, tool_spec};
use serde_json::{Value, json};

use super::*;

pub struct DelegationTask {
    pub id: &'static str,
    question: &'static str,
    files: &'static [(&'static str, &'static str)],
    required: &'static [&'static str],
    expected: &'static [&'static str],
    agents: usize,
}

pub const TASKS: &[DelegationTask] = &[
    DelegationTask {
        id: "invoice-walkthrough",
        question: "How does the active invoice creation flow work? Give the exact HTTP entry point (METHOD /path), initial persisted state, and event published after successful creation.",
        files: &[
            (
                "routes.ts",
                r#"import { createInvoice } from "./invoice"; router.post("/api/v3/invoices", createInvoice);"#,
            ),
            (
                "invoice.ts",
                r#"import { insertInvoice } from "./invoice_store"; import { onCreated } from "./notifications"; export async function createInvoice(req) { const row = await insertInvoice(req.body); await onCreated(row.id); return row; }"#,
            ),
            (
                "invoice_store.ts",
                r#"export const insertInvoice = data => db.invoices.insert({ ...data, state: "UNSUBMITTED" });"#,
            ),
            (
                "notifications.ts",
                r#"export const onCreated = id => queue.publish("billing.invoice.draft_opened", { id });"#,
            ),
            (
                "legacy_invoice.ts",
                r#"legacy.put("/invoices", req => db.invoices.insert({ ...req.body, state: "PENDING" }));"#,
            ),
            (
                "submit.ts",
                r#"export const submit = id => db.invoices.update(id, { state: "IN_REVIEW" });"#,
            ),
        ],
        required: &[
            "routes.ts",
            "invoice.ts",
            "invoice_store.ts",
            "notifications.ts",
        ],
        expected: &[
            "POST /api/v3/invoices",
            "UNSUBMITTED",
            "billing.invoice.draft_opened",
        ],
        agents: 1,
    },
    DelegationTask {
        id: "independent-deliveries",
        question: "Independently trace the email and webhook delivery workers. For each, report its active dead-letter destination prefixed by 'email:' or 'webhook:' (no space). Ignore legacy and preview transport.",
        files: &[
            (
                "email_worker.ts",
                r#"import { createEmail } from "./email_transport"; export const emailWorker = liveWorker(createEmail("production"));"#,
            ),
            (
                "email_transport.ts",
                r#"export const createEmail = env => ({ deadLetter: env === "production" ? "notify.redrive.mail.v2" : "notify.preview.mail" });"#,
            ),
            (
                "webhook_worker.ts",
                r#"import { delivery } from "./webhook_transport"; export const webhookWorker = liveWorker(delivery("signed"));"#,
            ),
            (
                "webhook_transport.ts",
                r#"export const delivery = kind => ({ deadLetter: kind === "signed" ? "edge.redrive.signed.v4" : "edge.redrive.legacy" });"#,
            ),
            (
                "legacy_delivery.ts",
                r#"export const deadLetter = "delivery.redrive";"#,
            ),
        ],
        required: &[
            "email_worker.ts",
            "email_transport.ts",
            "webhook_worker.ts",
            "webhook_transport.ts",
        ],
        expected: &[
            "email:notify.redrive.mail.v2",
            "webhook:edge.redrive.signed.v4",
        ],
        agents: 2,
    },
];

#[derive(Debug, Default, Serialize)]
pub struct DelegationReport {
    pub task: &'static str,
    pub passed: bool,
    pub answer: Option<Vec<String>>,
    pub expected: &'static [&'static str],
    pub workflow_met: bool,
    pub missing_sources: Vec<&'static str>,
    pub stop: String,
    pub wall_ms: u64,
    pub first_answer_ms: Option<u64>,
    pub parent_rounds: usize,
    pub child_rounds: usize,
    pub child_invocations: usize,
    pub child_completions: usize,
    pub peak_children: usize,
    pub child_wall_ms: u64,
    pub read_counts: BTreeMap<&'static str, usize>,
    pub rereads: usize,
    pub parent_rereads_after_child: usize,
    pub parent_input_tokens: u64,
    pub parent_output_tokens: u64,
    pub child_input_tokens: u64,
    pub child_output_tokens: u64,
}

#[derive(Default)]
struct Reads {
    pending: HashMap<(Option<String>, String), &'static str>,
    child_sources: HashSet<&'static str>,
}

impl Reads {
    fn start(
        &mut self,
        task: &DelegationTask,
        actor: Option<&str>,
        id: &str,
        tool: &str,
        args: &str,
    ) {
        if tool == "read"
            && let Ok(read) = serde_json::from_str::<SourceRead<'_>>(args)
            && read.includes_first_line()
            && let Some(file) = Path::new(read.path).file_name()
            && let Some((path, _)) = task.files.iter().find(|(path, _)| file == *path)
        {
            self.pending
                .insert((actor.map(str::to_owned), id.into()), path);
        }
    }

    fn finish(
        &mut self,
        report: &mut DelegationReport,
        actor: Option<&str>,
        id: &str,
        error: bool,
    ) {
        if let Some(path) = self.pending.remove(&(actor.map(str::to_owned), id.into()))
            && !error
        {
            *report.read_counts.entry(path).or_default() += 1;
            if actor.is_some() {
                self.child_sources.insert(path);
            } else if self.child_sources.contains(path) {
                report.parent_rereads_after_child += 1;
            }
        }
    }
}

const DISPATCH: &str = "dispatch_delivery_explorers";

/// A fixture-only dispatcher. Both children use the real agent runtime.
#[derive(Default)]
struct Dispatch {
    agent: OnceLock<Weak<dyn Tool>>,
    used: AtomicBool,
}

impl Tool for Dispatch {
    fn name(&self) -> &str {
        DISPATCH
    }

    fn spec(&self) -> ToolSpec {
        tool_spec(
            DISPATCH,
            "Read both delivery branches in parallel with one Explore agent per branch.",
            json!({"type":"object","properties":{},"additionalProperties":false}),
        )
    }

    fn read_only(&self) -> bool {
        true
    }

    fn timeout(&self, _: &keel_tools::ToolLimits) -> Option<Duration> {
        None // Each Explore call has the same deadline as the original benchmark.
    }

    fn execute<'a>(&'a self, _: Value, context: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            if self.used.swap(true, Ordering::Relaxed) {
                return ToolOutcome::error("The Explore batch has already run.");
            }
            let Some(agent) = self.agent.get().and_then(Weak::upgrade) else {
                return ToolOutcome::error("Explore runtime is not attached.");
            };
            let args = |branch| {
                json!({
                    "agent": "explore",
                    "description": format!("Trace {branch} delivery worker"),
                    "prompt": format!("Trace only the active {branch} delivery worker, not legacy or preview. Read the worker and the source it uses for its dead-letter routing. Return the exact active destination prefixed by '{branch}:' (no space), the source locations supporting that finding, and any unresolved uncertainty.")
                })
            };
            let (email, webhook) = tokio::join!(
                agent.execute(args("email"), context),
                agent.execute(args("webhook"), context)
            );
            ToolOutcome::ok(format!(
                "Email Explore:\n{}\n\nWebhook Explore:\n{}",
                email.text, webhook.text
            ))
        })
    }
}

pub async fn run_delegation(
    task: &DelegationTask,
    route: Route,
    client: Client,
    effort: Option<ReasoningEffort>,
    delegated: bool,
) -> Result<DelegationReport> {
    run(task, route, client, effort, delegated, false).await
}

pub async fn run_parallel_delegation(
    route: Route,
    client: Client,
    effort: Option<ReasoningEffort>,
    delegated: bool,
) -> Result<DelegationReport> {
    run(&TASKS[1], route, client, effort, delegated, delegated).await
}

async fn run(
    task: &DelegationTask,
    route: Route,
    client: Client,
    effort: Option<ReasoningEffort>,
    delegated: bool,
    parallel_dispatch: bool,
) -> Result<DelegationReport> {
    let dir = tempfile::tempdir()?;
    for (path, body) in task.files {
        std::fs::write(dir.path().join(path), body)?;
    }
    let builtins = builtin::registry();
    let mut tools = ToolRegistry::new();
    for name in ["read", "glob", "search"] {
        tools.register_arc(builtins.get(name).expect("lookup built-in exists"));
    }
    let dispatch = parallel_dispatch.then(|| Arc::new(Dispatch::default()));
    if let Some(dispatch) = &dispatch {
        tools.register_arc(dispatch.clone());
    }
    let workflow = if parallel_dispatch {
        format!(
            "Call {DISPATCH} once as your first action, not the individual agent tool. It starts both investigations together. Use the handoffs before reading sources again. Do not call or resume an individual agent."
        )
    } else if delegated {
        format!(
            "Use exactly {} Explore subagent(s). If there are two, call both in the same model round, one per independent worker. Ask for compact findings with supporting source paths and unresolved gaps. Use the handoff before reading sources again. Do not resume or spawn additional agents.",
            task.agents
        )
    } else {
        "Investigate directly. Batch independent reads and sequence dependent reads.".into()
    };
    let system = format!(
        "{LOOKUP_SYSTEM}\n{VERIFY_FILTER}\nRead the source files supporting the answer; do not rely on filenames or search excerpts alone.\n{workflow}"
    );
    let retry = RetryPolicy {
        max_attempts: 1,
        ..RetryPolicy::default()
    };
    let mut session = Session::new(route, client)
        .with_system(system)
        .with_max_output_tokens(8192);
    session.reasoning = effort;
    session.retry = retry.clone();
    let mut harness = Harness::new(session, Arc::new(tools), Workspace::open(dir.path())?)
        .with_permissions(PermissionGate::AllowAll)
        .with_retry(retry)
        .with_tool_mode(ToolMode::CodeV1)
        .with_max_turns(MAX_LOOKUP_REQUESTS);
    if delegated {
        let catalog = SubagentCatalog::builtins();
        let mut explore = catalog.get("explore").expect("built-in Explore").clone();
        explore.max_turns = Some(4);
        harness = harness.with_subagents(
            SubagentConfig::new(catalog.with_definition(explore))
                .with_max_concurrent(2)
                .with_timeout(Duration::from_secs(75))
                .with_allow_worktree(false)
                .with_excluded_tools([DISPATCH]),
        );
    }
    if let Some(dispatch) = &dispatch {
        let agent = harness
            .tools()
            .get("agent")
            .expect("agent runtime installed");
        assert!(dispatch.agent.set(Arc::downgrade(&agent)).is_ok());
        harness = harness.with_native_tools([DISPATCH]);
    }
    let mut report = DelegationReport {
        task: task.id,
        expected: task.expected,
        ..Default::default()
    };
    let start = Instant::now();
    let mut reads = Reads::default();
    let mut children = ToolClock::default();
    let mut round_text = None;
    let mut wrong_agent = false;
    let outcome = tokio::time::timeout(
        Duration::from_secs(180),
        harness.run(task.question, |event| match event {
            RunEvent::Model(LlmEvent::TextDelta { delta, .. }) if !delta.trim().is_empty() => {
                round_text.get_or_insert_with(|| start.elapsed());
            }
            RunEvent::TurnFinished { stop, .. } => {
                report.parent_rounds += 1;
                if stop == keel_llm_types::StopReason::EndTurn {
                    report.first_answer_ms = round_text.map(ms);
                }
                round_text = None;
            }
            RunEvent::ToolStarted {
                call_id,
                name,
                arguments,
                ..
            } => {
                reads.start(task, None, call_id, name, arguments);
            }
            RunEvent::ToolFinished {
                call_id, is_error, ..
            } => {
                reads.finish(&mut report, None, call_id, is_error);
            }
            RunEvent::Subagent(event) => match event {
                SubagentEvent::Started {
                    id, agent, resumed, ..
                } => {
                    report.child_invocations += 1;
                    wrong_agent |= *resumed || agent != "explore";
                    children.start(id, start.elapsed());
                    report.peak_children = report.peak_children.max(children.active.len());
                }
                SubagentEvent::Finished {
                    id, stop, usage, ..
                } => {
                    children.finish(id, start.elapsed());
                    report.child_completions += usize::from(*stop == RunStop::EndTurn);
                    report.child_input_tokens += usage.input_tokens;
                    report.child_output_tokens += usage.output_tokens;
                }
                SubagentEvent::TurnFinished { .. } => report.child_rounds += 1,
                SubagentEvent::ToolStarted {
                    id,
                    call_id,
                    tool,
                    arguments,
                    ..
                } => {
                    reads.start(task, Some(id), call_id, tool, arguments);
                }
                SubagentEvent::ToolFinished {
                    id,
                    call_id,
                    is_error,
                    ..
                } => {
                    reads.finish(&mut report, Some(id), call_id, *is_error);
                }
                _ => {}
            },
            _ => {}
        }),
    )
    .await;
    let elapsed = start.elapsed();
    children.close(elapsed);
    report.wall_ms = ms(elapsed);
    report.child_wall_ms = ms(children.elapsed);
    report.rereads = report.read_counts.values().map(|count| count - 1).sum();
    report.missing_sources = task
        .required
        .iter()
        .copied()
        .filter(|path| !report.read_counts.contains_key(path))
        .collect();
    let expected_children = if delegated { task.agents } else { 0 };
    report.workflow_met = !wrong_agent
        && report.child_invocations == expected_children
        && report.peak_children == expected_children
        && dispatch
            .as_ref()
            .is_none_or(|tool| tool.used.load(Ordering::Relaxed));
    report.stop = match outcome {
        Ok(Ok(outcome)) => {
            let usage = outcome.usage + outcome.compaction_usage;
            report.parent_input_tokens = usage.input_tokens;
            report.parent_output_tokens = usage.output_tokens;
            if outcome.stop == RunStop::EndTurn
                && let Some(answer) = outcome.last
            {
                let (answer, correct) = grade(&answer.text(), task.expected);
                report.answer = answer;
                report.passed = correct && report.missing_sources.is_empty();
            }
            format!("{:?}", outcome.stop)
        }
        Ok(Err(_)) => "request_error".into(),
        Err(_) => "timeout".into(),
    };
    Ok(report)
}
