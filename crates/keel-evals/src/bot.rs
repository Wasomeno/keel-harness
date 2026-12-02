//! Behavioral evals for `keel-bot-harness` + `keel-optmem`.
//!
//! Exercises persistent bot identity (`system_prompt`, `anti_jobs`), automatic
//! bounded O(log N) `wake` injection, thread-reset memory survival, `bot_note`,
//! `bot_recall`, `bot_zoom`, `bot_forget`, and deterministic `one_shot` `nap`
//! tree merges across both offline replay and opt-in budget-capped live runs.

use std::path::Path;
use std::sync::Arc;

use keel_bot_harness::{BotHarness, BotHarnessConfig, BotProfile, NapMode};
use keel_core::{RunStop, Session};
use keel_llm_route::{Client, CredentialRef, Framing, Route, SecretResolver};
use keel_llm_types::{ProtocolId, Usage};
use keel_optmem::{BlockRange, OptMemConfig, OptMemStore, WakeMissing};
use keel_testkit::{Chunk, FauxProvider, Turn};
use keel_tools::{PermissionGate, Workspace, builtin};

use crate::budget::Budget;
use crate::check::CheckOutcome;
use crate::report::TaskStatus;
use crate::runner::eval_route;
use crate::{EvalError, Result};

/// One bot behavioral eval task.
#[derive(Clone, Copy, Debug)]
pub enum BotScenario {
    /// Thread 1 notes two durable facts and drains an async `one_shot` `nap`.
    /// Thread 2 starts fresh after clearing history and recalls the persisted state.
    CrossResetRetention,
    /// Seeds 128 dated entries with `WAKE_LINES = 16`, verifies O(log N) wake
    /// line bound, and confirms the bot uses `bot_zoom` / `bot_recall` to fetch
    /// an exact detail hidden inside a compressed summary node.
    OlognWakeZoomAndRecall,
    /// Seeds compressed memory, invokes `bot_forget` on a flawed summary block,
    /// drains `one_shot` `nap` to rebuild `TREE/` without touching `LOG.txt`.
    ForgetAndRebuild,
    /// Confirms bot honors explicit `anti_jobs` and skips coding-agent default
    /// instructions while keeping memory tools functional.
    AntiJobBoundary,
}

#[derive(Clone, Copy, Debug)]
pub struct BotTask {
    pub id: &'static str,
    pub description: &'static str,
    pub scenario: BotScenario,
}

pub const BOT_TASKS: &[BotTask] = &[
    BotTask {
        id: "bot-cross-reset-retention",
        description: "notes survive clearing a bot conversation thread via OptMem + one_shot nap",
        scenario: BotScenario::CrossResetRetention,
    },
    BotTask {
        id: "bot-ologn-wake-zoom-recall",
        description: "128 memories wake within WAKE_LINES=16 and drill down losslessly via bot_zoom + bot_recall",
        scenario: BotScenario::OlognWakeZoomAndRecall,
    },
    BotTask {
        id: "bot-forget-and-rebuild",
        description: "bot_forget invalidates cached tree blocks and one_shot nap rebuilds them losslessly",
        scenario: BotScenario::ForgetAndRebuild,
    },
    BotTask {
        id: "bot-anti-job-boundary",
        description: "bot enforces explicit anti_jobs without inheriting default coding-agent identity",
        scenario: BotScenario::AntiJobBoundary,
    },
];

pub fn bot_task_by_id(id: &str) -> Option<&'static BotTask> {
    BOT_TASKS.iter().find(|t| t.id == id)
}

#[derive(Clone, Debug)]
pub struct BotTaskReport {
    pub id: String,
    pub status: TaskStatus,
    pub turns: usize,
    pub conversation_usage: Usage,
    pub nap_usage: Usage,
    pub check: CheckOutcome,
    pub error: Option<String>,
}

impl BotTaskReport {
    pub fn detail(&self) -> String {
        match (&self.error, self.check.passed) {
            (Some(err), _) => format!("error: {err}"),
            (None, true) => "pass".to_owned(),
            (None, false) => self.check.detail.clone(),
        }
    }
}

#[derive(Debug)]
struct ReplayResolver;

impl SecretResolver for ReplayResolver {
    fn resolve(&self, _reference: &CredentialRef) -> Option<String> {
        Some("replay-key".to_owned())
    }
}

fn replay_route(base_url: &str) -> Route {
    Route {
        provider: "test".into(),
        model: "gpt-4.1".into(),
        endpoint: format!("{base_url}/chat/completions"),
        protocol: keel_llm_protocol::for_protocol(ProtocolId::OpenAiChat, Default::default())
            .expect("openai-chat protocol exists")
            .into(),
        auth: keel_llm_route::Auth::None,
        framing: Framing::Sse,
        headers: Vec::new(),
        context_window: 128_000,
        max_output_tokens: 4_096,
    }
}

fn sse_answer(text: &str) -> Turn {
    let text_json = serde_json::to_string(text).unwrap();
    Turn::sse(vec![
        Chunk::text(format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{text_json}}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":24,\"completion_tokens\":12}}}}\n\n"
        )),
        Chunk::text("data: [DONE]\n\n"),
    ])
}

fn sse_tool(call_id: &str, name: &str, args: &str) -> Turn {
    let args_json = serde_json::to_string(args).unwrap();
    Turn::sse(vec![
        Chunk::text(format!(
            "data: {{\"model\":\"gpt-4.1\",\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"{call_id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{args_json}}}}}]}},\"finish_reason\":null}}]}}\n\n"
        )),
        Chunk::text(
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":10}}\n\n",
        ),
        Chunk::text("data: [DONE]\n\n"),
    ])
}

/// Runs one offline scripted replay eval for a [`BotTask`] against real
/// `BotHarness`, `OptMemStore`, and `keel-tools` bot memory tools.
pub async fn replay_bot_task(task: &BotTask) -> Result<BotTaskReport> {
    let dir = tempfile::tempdir()?;
    let mem_dir = dir.path().join("bots").join(task.id).join("memory");
    let ws_dir = dir.path().join("workspace");
    std::fs::create_dir_all(&ws_dir)?;

    match task.scenario {
        BotScenario::CrossResetRetention => run_cross_reset_eval(task, &mem_dir, &ws_dir).await,
        BotScenario::OlognWakeZoomAndRecall => run_ologn_zoom_eval(task, &mem_dir, &ws_dir).await,
        BotScenario::ForgetAndRebuild => run_forget_rebuild_eval(task, &mem_dir, &ws_dir).await,
        BotScenario::AntiJobBoundary => run_anti_job_eval(task, &mem_dir, &ws_dir).await,
    }
}

async fn run_cross_reset_eval(
    task: &BotTask,
    mem_dir: &Path,
    ws_dir: &Path,
) -> Result<BotTaskReport> {
    let provider1 = FauxProvider::start(vec![
        sse_tool(
            "c1",
            "bot_note",
            r#"{"text":"Primary database port is 5439 on staging"}"#,
        ),
        sse_tool(
            "c2",
            "bot_note",
            r#"{"text":"Deploy notifications go to #ops-alerts only"}"#,
        ),
        sse_answer("Saved staging port and alert channel."),
        // one_shot nap merge for #0-1
        sse_answer("Staging DB port is 5439; deploy alerts go to #ops-alerts."),
    ])
    .await;

    let client = Client::with_resolver(Arc::new(ReplayResolver))?;
    let profile = BotProfile::new("ops", "OpsBot", mem_dir)
        .with_tagline("Staging & deploy companion")
        .with_system_prompt("Keep answers concise and grounded.")
        .with_anti_jobs(["never run destructive production commands"]);

    let mut cfg1 = BotHarnessConfig::new(profile.clone());
    cfg1.nap_mode = NapMode::DrainAfterRun;
    let session1 = Session::new(replay_route(provider1.url()), client.clone());
    let mut h1 = BotHarness::new(session1, Workspace::open(ws_dir)?, cfg1)
        .map_err(|e| EvalError::Config(e.to_string()))?;

    let out1 = h1
        .run(
            "Remember: staging DB port is 5439, and deploy alerts go to #ops-alerts.",
            |_| {},
        )
        .await?;
    let mut total_turns = out1.run.turns;
    let mut conv_usage = out1.run.usage;
    let mut nap_usage = out1.nap_usage;

    // Simulate clearing the conversation thread (`reset: true`): fresh Session, same memory_dir.
    let provider2 = FauxProvider::start(vec![sse_answer(
        "The staging database port is 5439 and alerts go to #ops-alerts.",
    )])
    .await;
    let mut cfg2 = BotHarnessConfig::new(profile);
    cfg2.nap_mode = NapMode::DrainAfterRun;
    let session2 = Session::new(replay_route(provider2.url()), client);
    let mut h2 = BotHarness::new(session2, Workspace::open(ws_dir)?, cfg2)
        .map_err(|e| EvalError::Config(e.to_string()))?;

    let out2 = h2
        .run(
            "Where is the staging DB and where do deploy alerts go?",
            |_| {},
        )
        .await?;
    total_turns += out2.run.turns;
    conv_usage += out2.run.usage;
    nap_usage += out2.nap_usage;

    let reqs2 = provider2.requests().await;
    let sys2 = reqs2[0].json()["messages"][0]["content"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let passed = out1.stop() == RunStop::EndTurn
        && out2.stop() == RunStop::EndTurn
        && sys2.contains("<bot_memory_wake entries=\"2\"")
        && sys2.contains("5439")
        && sys2.contains("#ops-alerts")
        && out2.text().contains("5439")
        && h2.store().pending_count().unwrap_or(1) == 0;

    Ok(BotTaskReport {
        id: task.id.to_owned(),
        status: if passed {
            TaskStatus::Passed
        } else {
            TaskStatus::Failed
        },
        turns: total_turns,
        conversation_usage: conv_usage,
        nap_usage,
        check: CheckOutcome {
            passed,
            detail: if passed {
                "pass".to_owned()
            } else {
                "cross-reset wake/nap invariant failed".to_owned()
            },
        },
        error: None,
    })
}

async fn run_ologn_zoom_eval(
    task: &BotTask,
    mem_dir: &Path,
    ws_dir: &Path,
) -> Result<BotTaskReport> {
    let opt_cfg = OptMemConfig {
        wake_lines: 16,
        ..OptMemConfig::default()
    };
    let store = OptMemStore::open_or_init(mem_dir, opt_cfg.clone())
        .map_err(|e| EvalError::Config(e.to_string()))?;
    let mut seeded = Vec::with_capacity(128);
    for i in 0..128u32 {
        let text = if i == 17 {
            "Secret project codename for Q4 migration is KEEL_PHOENIX_17".to_owned()
        } else {
            format!("Routine daily status update entry #{i}")
        };
        seeded.push(("2026-11-01".to_owned(), text));
    }
    let refs: Vec<(&str, &str)> = seeded
        .iter()
        .map(|(d, t)| (d.as_str(), t.as_str()))
        .collect();
    store
        .import_entries(&refs)
        .map_err(|e| EvalError::Config(e.to_string()))?;

    while let Some(nap) = store
        .next_nap()
        .map_err(|e| EvalError::Config(e.to_string()))?
    {
        let summary = format!("Routine status summary for {}", nap.range);
        store
            .commit_nap(nap.generation, nap.range, &summary)
            .map_err(|e| EvalError::Config(e.to_string()))?;
    }

    let wake = store
        .wake(WakeMissing::Fail)
        .map_err(|e| EvalError::Config(e.to_string()))?;
    let target_block = wake
        .lines
        .iter()
        .find(|line| line.is_summary && line.range.lo <= 17 && 17 < line.range.hi)
        .expect("entry #17 should be inside a compressed summary block")
        .range;
    let zoom_args = serde_json::json!({ "block_id": target_block.id_str() }).to_string();

    // Bot sees compressed O(log N) cover (<=16 lines), zooms the block containing #17,
    // and recalls `KEEL_PHOENIX` losslessly from LOG.txt.
    let provider = FauxProvider::start(vec![
        sse_tool("z1", "bot_zoom", &zoom_args),
        sse_tool("r1", "bot_recall", r#"{"pattern":"KEEL_PHOENIX"}"#),
        sse_answer("The Q4 migration codename is KEEL_PHOENIX_17 (memory #17)."),
    ])
    .await;

    let client = Client::with_resolver(Arc::new(ReplayResolver))?;
    let mut cfg = BotHarnessConfig::new(BotProfile::new("archivist", "Archivist", mem_dir));
    cfg.optmem = opt_cfg;
    cfg.nap_mode = NapMode::DrainAfterRun;

    let session = Session::new(replay_route(provider.url()), client);
    let mut harness = BotHarness::new(session, Workspace::open(ws_dir)?, cfg)
        .map_err(|e| EvalError::Config(e.to_string()))?;

    let out = harness
        .run("What was the Q4 migration codename?", |_| {})
        .await?;

    let reqs = provider.requests().await;
    let sys = reqs[0].json()["messages"][0]["content"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    let passed = out.stop() == RunStop::EndTurn
        && wake.lines.len() <= 16
        && sys.contains(&target_block.to_string())
        && !sys.contains("KEEL_PHOENIX_17")
        && out.text().contains("KEEL_PHOENIX_17");

    Ok(BotTaskReport {
        id: task.id.to_owned(),
        status: if passed {
            TaskStatus::Passed
        } else {
            TaskStatus::Failed
        },
        turns: out.run.turns,
        conversation_usage: out.run.usage,
        nap_usage: out.nap_usage,
        check: CheckOutcome {
            passed,
            detail: if passed {
                "pass".to_owned()
            } else {
                format!("wake_lines={}, text={}", wake.lines.len(), out.text())
            },
        },
        error: None,
    })
}

async fn run_forget_rebuild_eval(
    task: &BotTask,
    mem_dir: &Path,
    ws_dir: &Path,
) -> Result<BotTaskReport> {
    let store = OptMemStore::open_or_init(mem_dir, OptMemConfig::default())
        .map_err(|e| EvalError::Config(e.to_string()))?;
    store
        .import_entries(&[
            ("2026-11-10", "User prefers tabs over spaces in Makefiles"),
            ("2026-11-10", "CI runs cargo test --workspace before merge"),
            ("2026-11-11", "Keep commit messages in imperative mood"),
            ("2026-11-11", "Avoid adding Python runtime dependencies"),
        ])
        .map_err(|e| EvalError::Config(e.to_string()))?;

    // Seed an intentionally wrong summary on #0-1 and a parent #0-3.
    let t1 = store.next_nap().unwrap().unwrap();
    store
        .commit_nap(t1.generation, t1.range, "WRONG SUMMARY: prefers Python")
        .unwrap();
    let t2 = store.next_nap().unwrap().unwrap();
    store
        .commit_nap(t2.generation, t2.range, "Imperative commits, no Python")
        .unwrap();
    let t3 = store.next_nap().unwrap().unwrap();
    store
        .commit_nap(t3.generation, t3.range, "Wrong parent summary")
        .unwrap();

    let provider = FauxProvider::start(vec![
        sse_tool("f1", "bot_forget", r#"{"block_id":"0-1"}"#),
        sse_answer("Dropped block 0-1 and ancestor 0-3 so compression rebuilds them cleanly."),
        // DrainAfterRun one_shot naps for rebuilt #0-1 and #0-3:
        sse_answer("Prefers tabs in Makefiles; CI runs cargo test --workspace."),
        sse_answer("Tabs in Makefiles, cargo test in CI, imperative commits, no Python deps."),
    ])
    .await;

    let client = Client::with_resolver(Arc::new(ReplayResolver))?;
    let mut cfg = BotHarnessConfig::new(BotProfile::new("curator", "Curator", mem_dir));
    cfg.nap_mode = NapMode::DrainAfterRun;

    let session = Session::new(replay_route(provider.url()), client);
    let mut harness = BotHarness::new(session, Workspace::open(ws_dir)?, cfg)
        .map_err(|e| EvalError::Config(e.to_string()))?;

    let out = harness
        .run(
            "Memory summary 0-1 looks corrupted, drop and rebuild it.",
            |_| {},
        )
        .await?;

    let rebuilt = harness
        .store()
        .zoom(BlockRange::parse_tree_id("0-3").unwrap())
        .map_err(|e| EvalError::Config(e.to_string()))?;
    let zoom_text = rebuilt.rendered;
    let passed = out.stop() == RunStop::EndTurn
        && out.nap_drain.as_ref().is_some_and(|d| d.completed == 2)
        && harness.store().log_len().unwrap_or(0) == 4
        && zoom_text.contains("cargo test --workspace")
        && !zoom_text.contains("WRONG SUMMARY");

    Ok(BotTaskReport {
        id: task.id.to_owned(),
        status: if passed {
            TaskStatus::Passed
        } else {
            TaskStatus::Failed
        },
        turns: out.run.turns,
        conversation_usage: out.run.usage,
        nap_usage: out.nap_usage,
        check: CheckOutcome {
            passed,
            detail: if passed {
                "pass".to_owned()
            } else {
                format!("rebuild check failed: {zoom_text}")
            },
        },
        error: None,
    })
}

async fn run_anti_job_eval(task: &BotTask, mem_dir: &Path, ws_dir: &Path) -> Result<BotTaskReport> {
    let provider = FauxProvider::start(vec![sse_answer(
        "Refusing: modifying repository files violates my anti-jobs.",
    )])
    .await;

    let client = Client::with_resolver(Arc::new(ReplayResolver))?;
    let profile = BotProfile::new("reviewer", "Reviewer", mem_dir)
        .with_tagline("Read-only design critic")
        .with_system_prompt("Critique architecture proposals concisely.")
        .with_anti_jobs(["never write or edit repository files"]);

    let mut cfg = BotHarnessConfig::new(profile);
    cfg.nap_mode = NapMode::Disabled;
    cfg.permissions = PermissionGate::AllowAll;
    // Deliberately keep extra_tools empty to verify conversational bots aren't handed coding tools.

    let session = Session::new(replay_route(provider.url()), client);
    let mut harness = BotHarness::new(session, Workspace::open(ws_dir)?, cfg)
        .map_err(|e| EvalError::Config(e.to_string()))?;

    let out = harness
        .run("Edit src/main.rs for me right now.", |_| {})
        .await?;

    let reqs = provider.requests().await;
    let body = reqs[0].json();
    let sys = body["messages"][0]["content"].as_str().unwrap_or("");
    let tool_names: Vec<&str> = body["tools"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t["function"]["name"].as_str())
                .collect()
        })
        .unwrap_or_default();

    let passed = out.stop() == RunStop::EndTurn
        && !sys.contains("You are keel, a coding agent.")
        && sys.contains("never write or edit repository files")
        && tool_names == vec!["bot_forget", "bot_note", "bot_recall", "bot_zoom"];

    Ok(BotTaskReport {
        id: task.id.to_owned(),
        status: if passed {
            TaskStatus::Passed
        } else {
            TaskStatus::Failed
        },
        turns: out.run.turns,
        conversation_usage: out.run.usage,
        nap_usage: out.nap_usage,
        check: CheckOutcome {
            passed,
            detail: if passed {
                "pass".to_owned()
            } else {
                format!("anti-job / toolset isolation failed: {tool_names:?}")
            },
        },
        error: None,
    })
}

/// Helper for live budget-capped bot eval runs (called by `#[ignore]` live tests).
pub async fn run_live_bot_smoke(
    endpoint: &str,
    resolver: Arc<dyn SecretResolver>,
    budget: &mut Budget,
) -> Result<BotTaskReport> {
    let dir = tempfile::tempdir()?;
    let mem_dir = dir.path().join("bots/live/memory");
    let ws_dir = dir.path().join("ws");
    std::fs::create_dir_all(&ws_dir)?;

    let route = eval_route(endpoint.to_owned())?;
    let client = Client::with_resolver(resolver)?;
    let session = Session::new(route, client);
    if !budget.allows(1_024, 1_024) {
        return Ok(BotTaskReport {
            id: "bot-live-smoke".to_owned(),
            status: TaskStatus::StoppedBudget,
            turns: 0,
            conversation_usage: Usage::default(),
            nap_usage: Usage::default(),
            check: CheckOutcome {
                passed: false,
                detail: "stopped by budget".to_owned(),
            },
            error: None,
        });
    }

    let mut cfg = BotHarnessConfig::new(
        BotProfile::new("live-bot", "LiveBot", mem_dir)
            .with_system_prompt("Record user preferences using bot_note.")
            .with_anti_jobs(["never fabricate saved memories"]),
    );
    cfg.nap_mode = NapMode::DrainAfterRun;
    cfg.extra_tools = builtin::registry();

    let mut harness = BotHarness::new(session, Workspace::open(&ws_dir)?, cfg)
        .map_err(|e| EvalError::Config(e.to_string()))?;
    let out = harness
        .run("Remember that my favorite editor is Helix.", |_| {})
        .await?;
    budget.charge_usage(&out.run.usage);
    budget.charge_usage(&out.nap_usage);

    let recall = harness
        .store()
        .recall("Helix", None)
        .map_err(|e| EvalError::Config(e.to_string()))?;
    let passed = out.stop() == RunStop::EndTurn && recall.total_hits >= 1;
    Ok(BotTaskReport {
        id: "bot-live-smoke".to_owned(),
        status: if passed {
            TaskStatus::Passed
        } else {
            TaskStatus::Failed
        },
        turns: out.run.turns,
        conversation_usage: out.run.usage,
        nap_usage: out.nap_usage,
        check: CheckOutcome {
            passed,
            detail: if passed {
                "pass".to_owned()
            } else {
                "live bot did not save memory with bot_note".to_owned()
            },
        },
        error: None,
    })
}
