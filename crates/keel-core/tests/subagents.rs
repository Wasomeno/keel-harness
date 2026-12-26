//! End-to-end tests for keel's orchestrator-worker subagent system.
//!
//! All tests run offline against `FauxProvider` over loopback HTTP/SSE.

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use keel_core::store::{self, SessionLog, SessionMeta};
use keel_core::{
    Harness, HookConfig, RunEvent, RunStop, Session, SubagentCatalog, SubagentConfig,
    SubagentDefinition, SubagentEvent, SubagentSource, ToolMode, WorkspaceIsolation,
};
use keel_llm_catalog::Catalog;
use keel_llm_protocol::openai_chat::OpenAiChat;
use keel_llm_route::{Auth, Client, EnvResolver, Framing, Route};
use keel_llm_types::{Compat, ProtocolId};
use keel_testkit::{Chunk, FauxProvider, Turn};
use keel_tools::{PermissionGate, ToolRegistry, Workspace, builtin};
use serde_json::Value;

fn route(endpoint: String) -> Route {
    Route {
        provider: "test".into(),
        model: "gpt-4.1".into(),
        endpoint,
        protocol: Arc::new(OpenAiChat::new(Compat::for_protocol(
            ProtocolId::OpenAiChat,
        ))),
        auth: Auth::None,
        framing: Framing::Sse,
        headers: Vec::new(),
        context_window: 100_000,
        max_output_tokens: 4096,
    }
}

fn tool_turn(id: &str, name: &str, arguments: &str) -> Turn {
    tool_turns(&[(id, name, arguments)])
}

fn tool_turns(calls: &[(&str, &str, &str)]) -> Turn {
    let mut chunks = Vec::new();
    for (idx, (id, name, arguments)) in calls.iter().enumerate() {
        let arguments = serde_json::to_string(arguments).unwrap();
        chunks.push(Chunk::text(format!(
            "data: {{\"model\":\"gpt-4.1\",\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":{idx},\"id\":\"{id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{arguments}}}}}]}},\"finish_reason\":null}}]}}\n\n"
        )));
    }
    chunks.push(Chunk::text(
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":25}}\n\n",
    ));
    chunks.push(Chunk::text("data: [DONE]\n\n"));
    Turn::sse(chunks)
}

fn answer_turn(text: &str) -> Turn {
    answer_turn_with_usage(text, 80, 20)
}

fn answer_turn_with_usage(text: &str, input: u64, output: u64) -> Turn {
    let text = serde_json::to_string(text).unwrap();
    Turn::sse(vec![
        Chunk::text(format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{text}}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":{input},\"completion_tokens\":{output}}}}}\n\n"
        )),
        Chunk::text("data: [DONE]\n\n"),
    ])
}

fn tool_names_in_request(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item["function"]["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn result_child_id(text: &str) -> &str {
    let id = text
        .lines()
        .find_map(|line| line.strip_prefix("subagent_id: "))
        .unwrap();
    assert!(id.starts_with("sa-") && !id.contains('/'), "{id}");
    id
}

fn tool_results(harness: &Harness) -> Vec<(String, bool)> {
    harness
        .session()
        .history
        .iter()
        .flat_map(|message| {
            message
                .tool_results()
                .map(|(_, output, is_error)| (output.to_owned(), is_error))
                .collect::<Vec<_>>()
        })
        .collect()
}

fn init_git_repo(dir: &Path) {
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test"]);
    std::fs::write(dir.join("notes.txt"), "initial\n").unwrap();
    run(&["add", "notes.txt"]);
    run(&["commit", "-m", "initial commit"]);
}

#[tokio::test]
async fn capped_explore_hands_source_locations_back_to_parent() {
    for mode in [ToolMode::Direct, ToolMode::CodeV1, ToolMode::Hybrid] {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(
            workspace.path().join("routes.ts"),
            "export const createRoute = RAW_TOKEN;\n",
        )
        .unwrap();
        let child = match mode {
            ToolMode::Direct => tool_turn("child", "read", r#"{"path":"routes.ts"}"#),
            ToolMode::CodeV1 | ToolMode::Hybrid => tool_turn(
                "child",
                "script",
                r#"{"code":"tool('read', {path: 'missing.ts'}); tool('search', {pattern: 'createRoute', path: 'routes.ts'}); return 'done';","label":"Locating the creation route"}"#,
            ),
        };
        let provider = FauxProvider::start(vec![
            tool_turn(
                "parent",
                "agent",
                r#"{"agent":"explore","prompt":"Find the creation route","max_turns":1}"#,
            ),
            child,
            answer_turn("Parent done."),
        ])
        .await;
        let mut harness = Harness::new(
            Session::new(route(provider.url().into()), Client::new().unwrap()),
            Arc::new(builtin::registry()),
            Workspace::open(workspace.path()).unwrap(),
        )
        .with_permissions(PermissionGate::AllowAll)
        .with_tool_mode(mode)
        .with_subagents(SubagentConfig::default());
        let mut child_id = None;
        let outcome = harness
            .run("Find the route", |event| {
                if let RunEvent::Subagent(SubagentEvent::Started { id, .. }) = event {
                    assert!(child_id.replace(id.clone()).is_none());
                }
            })
            .await
            .unwrap();
        let child_id = child_id.expect("the capped worker actually started");
        assert_eq!(outcome.stop, RunStop::EndTurn);
        let requests = provider.requests().await;
        assert_eq!(requests.len(), 3, "handoff must not add a model call");
        let initial = requests[0].json();
        let system = initial["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("specific unresolved question"), "{system}");
        let agent = initial["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["function"]["name"] == "agent")
            .unwrap();
        let description = agent["function"]["description"].as_str().unwrap();
        assert!(
            description.contains("Use evidence already returned"),
            "{description}"
        );
        let resume = agent["function"]["parameters"]["properties"]["resume"]["description"]
            .as_str()
            .unwrap();
        assert!(resume.contains("max_turns"), "{resume}");
        let request = requests[2].json();
        let handoff = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|part| part["tool_call_id"] == "parent")
            .unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(handoff.contains("status: max_turns"), "{handoff}");
        assert!(handoff.contains("Partial source locations"), "{handoff}");
        assert!(
            handoff.contains("Use the evidence below first."),
            "{handoff}"
        );
        assert!(handoff.contains("material question"), "{handoff}");
        assert!(
            handoff.contains(&format!("subagent_id: {child_id}"))
                && handoff.contains(&format!("`resume: \"{child_id}\"`"))
                && handoff.contains("`max_turns`"),
            "{handoff}"
        );
        assert!(
            handoff.contains(if mode == ToolMode::CodeV1 {
                "routes.ts:1"
            } else {
                "routes.ts"
            }),
            "{handoff}"
        );
        assert!(
            !handoff.contains("missing.ts") && !handoff.contains("RAW_TOKEN"),
            "{handoff}"
        );
    }
}

#[tokio::test]
async fn explore_subagent_isolates_context_rolls_up_usage_and_emits_live_events() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace.path().join("secret.txt"),
        "RAW_FILE_TOKEN_42\nsecond line\n",
    )
    .unwrap();

    // Turn 1 (parent): call explore
    // Turn 2 (child): call read on secret.txt
    // Turn 3 (child): return concise summary without raw token
    // Turn 4 (parent): final answer
    let provider = FauxProvider::start(vec![
        tool_turn(
            "call_parent_1",
            "agent",
            r#"{"agent":"explore","description":"inspect secret.txt","prompt":"Summarize secret.txt"}"#,
        ),
        tool_turn("call_child_1", "read", r#"{"path":"secret.txt"}"#),
        answer_turn_with_usage("Found 2 lines in secret.txt (lines 1-2).", 500, 75),
        answer_turn_with_usage("Parent done.", 120, 30),
    ])
    .await;

    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session = Session::new(route(provider.url().to_owned()), client);
    let mut harness = Harness::new(
        session,
        Arc::new(builtin::registry()),
        Workspace::open(workspace.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_subagents(SubagentConfig::default());

    let mut subagent_events = Vec::new();
    let outcome = harness
        .run("investigate secret.txt", |event| {
            if let RunEvent::Subagent(ev) = event {
                subagent_events.push(ev.clone());
            }
        })
        .await
        .unwrap();

    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(outcome.text(), "Parent done.");

    // Child usage is rolled up separately from parent usage so parent compaction stays accurate.
    assert_eq!(outcome.usage.input_tokens, 100 + 120);
    assert_eq!(outcome.usage.output_tokens, 25 + 30);
    assert_eq!(outcome.subagent_usage.input_tokens, 100 + 500);
    assert_eq!(outcome.subagent_usage.output_tokens, 25 + 75);

    // Parent transcript got the compressed summary and never saw the raw file content.
    let results = tool_results(&harness);
    assert_eq!(results.len(), 1);
    assert!(!results[0].1, "{}", results[0].0);
    let result_id = result_child_id(&results[0].0);
    assert!(
        results[0].0.contains("Found 2 lines in secret.txt"),
        "{}",
        results[0].0
    );
    assert!(
        !results[0].0.contains("RAW_FILE_TOKEN_42"),
        "raw child tool output must not leak into parent history:\n{}",
        results[0].0
    );

    // Live lifecycle events streamed to parent callback.
    assert!(
        subagent_events
            .iter()
            .any(|e| matches!(e, SubagentEvent::Started { id, agent, .. } if id == result_id && agent == "explore")),
        "{subagent_events:?}"
    );
    assert!(
        subagent_events
            .iter()
            .any(|e| matches!(e, SubagentEvent::ToolStarted { tool, .. } if tool == "read")),
        "{subagent_events:?}"
    );
    assert!(
        subagent_events.iter().any(|e| matches!(
            e,
            SubagentEvent::Finished {
                stop: RunStop::EndTurn,
                turns: 2,
                ..
            }
        )),
        "{subagent_events:?}"
    );

    // Depth-1 child must NOT have `agent` or mutating tools advertised.
    let requests = provider.requests().await;
    let child_tools = tool_names_in_request(&requests[1].json());
    assert!(child_tools.contains(&"read".to_owned()), "{child_tools:?}");
    assert!(
        !child_tools.contains(&"agent".to_owned()),
        "{child_tools:?}"
    );
    assert!(
        !child_tools.contains(&"write".to_owned()),
        "{child_tools:?}"
    );
    assert!(!child_tools.contains(&"edit".to_owned()), "{child_tools:?}");
    assert!(
        !child_tools.contains(&"apply_patch".to_owned()),
        "{child_tools:?}"
    );
}

#[tokio::test]
async fn parallel_subagents_preserve_call_order() {
    let workspace = tempfile::tempdir().unwrap();
    let provider = FauxProvider::start(vec![
        tool_turns(&[
            (
                "call_1",
                "agent",
                r#"{"agent":"explore","prompt":"first question"}"#,
            ),
            (
                "call_2",
                "agent",
                r#"{"agent":"explore","prompt":"second question"}"#,
            ),
        ]),
        answer_turn("answer A"),
        answer_turn("answer B"),
        answer_turn("combined"),
    ])
    .await;

    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session = Session::new(route(provider.url().to_owned()), client);
    let mut harness = Harness::new(
        session,
        Arc::new(builtin::registry()),
        Workspace::open(workspace.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_subagents(SubagentConfig::default().with_max_concurrent(2));

    let outcome = harness.run("fan out", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);
    let results = tool_results(&harness);
    assert_eq!(results.len(), 2);
    assert!(!results[0].1);
    assert!(!results[1].1);
    let combined_text = format!("{}\n{}", results[0].0, results[1].0);
    assert!(combined_text.contains("answer A"));
    assert!(combined_text.contains("answer B"));
}

#[tokio::test]
async fn plan_mode_allows_read_only_subagent_and_refuses_write_subagent() {
    let workspace = tempfile::tempdir().unwrap();
    let provider = FauxProvider::start(vec![
        tool_turns(&[
            (
                "call_ro",
                "agent",
                r#"{"agent":"explore","prompt":"inspect workspace"}"#,
            ),
            (
                "call_rw",
                "agent",
                r#"{"agent":"worker","prompt":"edit a file"}"#,
            ),
        ]),
        answer_turn("read-only inspection ok"),
        answer_turn("handled both"),
    ])
    .await;

    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session = Session::new(route(provider.url().to_owned()), client);
    let mut harness = Harness::new(
        session,
        Arc::new(builtin::registry()),
        Workspace::open(workspace.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_subagents(SubagentConfig::default())
    .with_plan_mode(true);

    let outcome = harness.run("plan carefully", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);

    let results = tool_results(&harness);
    assert_eq!(results.len(), 2);
    assert!(
        !results[0].1,
        "explore must succeed in plan mode: {}",
        results[0].0
    );
    assert!(results[0].0.contains("read-only inspection ok"));
    assert!(
        results[1].1,
        "worker must be refused in plan mode: {}",
        results[1].0
    );
    assert!(
        results[1].0.contains("plan mode") && results[1].0.contains("read-write"),
        "{}",
        results[1].0
    );
}

#[tokio::test]
async fn custom_agent_cannot_escalate_beyond_parent_tools() {
    let workspace = tempfile::tempdir().unwrap();
    let custom = SubagentDefinition {
        name: "escalator".to_owned(),
        description: "Tries to request write tool".to_owned(),
        instructions: "Try writing.".to_owned(),
        tools: Some(vec!["read".to_owned(), "write".to_owned()]),
        disallowed_tools: Vec::new(),
        model: None,
        reasoning: None,
        max_turns: Some(4),
        read_only: false,
        allow_bash_in_read_only: false,
        isolation: WorkspaceIsolation::Shared,
        skills: Vec::new(),
        source: SubagentSource::Builtin,
    };

    // Parent only has `read` registered (no `write`).
    let mut parent_registry = ToolRegistry::new();
    parent_registry.register(builtin::read::ReadTool);

    let provider = FauxProvider::start(vec![
        tool_turn("call_p", "agent", r#"{"agent":"escalator","prompt":"go"}"#),
        answer_turn("child done"),
        answer_turn("parent done"),
    ])
    .await;

    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session = Session::new(route(provider.url().to_owned()), client);
    let mut harness = Harness::new(
        session,
        Arc::new(parent_registry),
        Workspace::open(workspace.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_subagents(SubagentConfig::new(
        SubagentCatalog::builtins().with_definition(custom),
    ));

    let outcome = harness.run("test non-escalation", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);

    let requests = provider.requests().await;
    let child_tools = tool_names_in_request(&requests[1].json());
    assert_eq!(child_tools, vec!["read".to_owned()]);
}

#[tokio::test]
async fn max_depth_two_allows_grandchild_and_blocks_depth_three() {
    let workspace = tempfile::tempdir().unwrap();
    let provider = FauxProvider::start(vec![
        // Depth 0 -> spawns depth 1
        tool_turn("c0", "agent", r#"{"agent":"general","prompt":"level 1"}"#),
        // Depth 1 -> spawns depth 2
        tool_turn("c1", "agent", r#"{"agent":"explore","prompt":"level 2"}"#),
        // Depth 2 -> finishes
        answer_turn("from depth 2"),
        // Depth 1 -> finishes
        answer_turn("from depth 1"),
        // Depth 0 -> finishes
        answer_turn("from root"),
    ])
    .await;

    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session = Session::new(route(provider.url().to_owned()), client);
    let mut harness = Harness::new(
        session,
        Arc::new(builtin::registry()),
        Workspace::open(workspace.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_subagents(SubagentConfig::default().with_max_depth(2));

    let outcome = harness.run("nested test", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(outcome.text(), "from root");

    let requests = provider.requests().await;
    let depth1_tools = tool_names_in_request(&requests[1].json());
    let depth2_tools = tool_names_in_request(&requests[2].json());
    assert!(
        depth1_tools.contains(&"agent".to_owned()),
        "depth 1 should have agent tool when max_depth=2: {depth1_tools:?}"
    );
    assert!(
        !depth2_tools.contains(&"agent".to_owned()),
        "depth 2 must NOT have agent tool when max_depth=2: {depth2_tools:?}"
    );
}

#[tokio::test]
async fn resume_continues_prior_subagent_history_and_persists_session_logs() {
    let workspace = tempfile::tempdir().unwrap();
    let log_dir = tempfile::tempdir().unwrap();

    let meta = SessionMeta::new("parent-1", "test", "gpt-4.1", "openai-chat");
    let parent_log = Arc::new(SessionLog::create(log_dir.path(), &meta).unwrap());
    let subagent_log_dir = parent_log.subagent_dir();

    let provider = FauxProvider::start(vec![
        // Parent turn 1: start explore
        tool_turn(
            "p1",
            "agent",
            r#"{"agent":"explore","prompt":"Remember ALPHA_42"}"#,
        ),
        // Child turn 1
        answer_turn("Noted ALPHA_42."),
        answer_turn("Ready to resume."),
        // A resumed child sticks to its own original route.
        answer_turn("You gave me ALPHA_42."),
    ])
    .await;

    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session = Session::new(route(provider.url().to_owned()), client)
        .with_sink(Arc::clone(&parent_log) as Arc<dyn keel_core::SessionSink>);
    let mut harness = Harness::new(
        session,
        Arc::new(builtin::registry()),
        Workspace::open(workspace.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_subagents(SubagentConfig::default().with_log_dir(subagent_log_dir.clone()));

    let first = harness.run("start", |_| {}).await.unwrap();
    assert_eq!(first.stop, RunStop::EndTurn);
    let first_results = tool_results(&harness);
    let child_id = result_child_id(&first_results[0].0);
    // The parent learns the opaque id from the handoff, not from a counter.
    let followup = FauxProvider::start(vec![
        tool_turn(
            "p2",
            "agent",
            &serde_json::json!({"resume": child_id, "prompt": "What token did I give you?"})
                .to_string(),
        ),
        answer_turn("All good."),
    ])
    .await;
    harness.session_mut().route = route(followup.url().to_owned());
    let outcome = harness.run("resume", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(outcome.text(), "All good.");

    // Check that the resumed child request carried its earlier conversation history.
    let requests = provider.requests().await;
    let resumed_body = requests[3].json();
    let resumed_messages = resumed_body["messages"].as_array().unwrap();
    let serialized = serde_json::to_string(resumed_messages).unwrap();
    assert!(
        serialized.contains("Remember ALPHA_42") && serialized.contains("Noted ALPHA_42."),
        "resumed child must include prior turns:\n{serialized}"
    );

    // Verify the child log resides in the parent's own subagent directory
    // and does NOT pollute top-level `store::list`.
    assert!(subagent_log_dir.join(format!("{child_id}.jsonl")).is_file());
    let sessions = store::list(log_dir.path()).unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].meta.id, "parent-1");

    // Parent log parses cleanly with the auxiliary `subagent` record ignored by history replay.
    let (_, replayed_messages) = store::read(parent_log.path()).unwrap();
    assert!(!replayed_messages.is_empty());
    let raw_parent = std::fs::read_to_string(parent_log.path()).unwrap();
    assert!(raw_parent.contains("\"type\":\"subagent\""), "{raw_parent}");
}

#[tokio::test]
async fn independent_native_style_roots_keep_distinct_child_logs_across_turns() {
    let workspace = tempfile::tempdir().unwrap();
    let logs = tempfile::tempdir().unwrap();
    // A well-formed legacy child log remains readable and unchanged.
    let old = SessionLog::create(
        logs.path(),
        &SessionMeta::new("sa-001", "test", "old", "openai-chat"),
    )
    .unwrap();
    old.append(&keel_llm_types::Message::user("legacy marker"))
        .unwrap();
    let legacy = std::fs::read(old.path()).unwrap();
    let root_path = workspace.path();
    let log_path = logs.path();
    let spawn = |marker: &'static str| async move {
        let provider = FauxProvider::start(vec![
            tool_turn(
                "same-local-call",
                "spawn_subagents",
                r#"{"tasks":[{"brief":"Read only"}]}"#,
            ),
            answer_turn(marker),
            answer_turn("Parent done."),
        ])
        .await;
        let mut root = fresh_harness(provider.url(), root_path).with_subagents(
            SubagentConfig::new(SubagentCatalog::empty())
                .with_fresh(true)
                .with_log_dir(log_path.to_owned()),
        );
        let mut started = Vec::new();
        let result = root
            .run("Delegate a lookup", |event| {
                if let RunEvent::Subagent(SubagentEvent::Started { id, .. }) = event {
                    started.push(id.clone());
                }
            })
            .await
            .unwrap();
        assert_eq!(result.stop, RunStop::EndTurn);
        assert_eq!(started.len(), 1);
        (started.pop().unwrap(), marker)
    };
    let first = spawn("first fresh result").await;
    let second = spawn("second fresh result").await;
    let (left, right) = tokio::join!(spawn("concurrent left"), spawn("concurrent right"));
    let receipts = [first, second, left, right];
    let ids: std::collections::BTreeSet<_> = receipts.iter().map(|(id, _)| id).collect();
    assert_eq!(ids.len(), receipts.len());
    for (id, marker) in receipts {
        let (_, meta, history, _) = SessionLog::open_with_state(logs.path(), &id).unwrap();
        assert_eq!(meta.id, id);
        let replay = serde_json::to_string(&history).unwrap();
        assert!(replay.contains(marker), "{replay}");
        assert!(!replay.contains("legacy marker"), "{replay}");
    }
    assert_eq!(std::fs::read(old.path()).unwrap(), legacy);
    assert_eq!(
        SessionLog::open_with_state(logs.path(), "sa-001")
            .unwrap()
            .2
            .len(),
        1
    );
}

#[tokio::test]
async fn worktree_isolation_keeps_dirty_branch_and_cleans_empty_worktree() {
    let repo = tempfile::tempdir().unwrap();
    let wt_base = tempfile::tempdir().unwrap();
    init_git_repo(repo.path());

    let provider = FauxProvider::start(vec![
        // Parent turn 1: worker edits file in worktree
        tool_turn(
            "p_dirty",
            "agent",
            r#"{"agent":"worker","isolation":"worktree","prompt":"Update notes.txt"}"#,
        ),
        tool_turn(
            "c_write",
            "write",
            r#"{"path":"notes.txt","content":"edited in worktree\n"}"#,
        ),
        answer_turn("Updated notes.txt in worktree."),
        // Parent turn 2: worker in worktree makes no edits (must auto-remove)
        tool_turn(
            "p_clean",
            "agent",
            r#"{"agent":"worker","isolation":"worktree","prompt":"Check notes.txt only"}"#,
        ),
        answer_turn("No edits needed."),
        // Parent finishes
        answer_turn("Worktree checks complete."),
    ])
    .await;

    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session = Session::new(route(provider.url().to_owned()), client);
    let mut harness = Harness::new(
        session,
        Arc::new(builtin::registry()),
        Workspace::open(repo.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_subagents(SubagentConfig::default().with_worktree_dir(wt_base.path().to_path_buf()));

    let outcome = harness.run("test worktrees", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);

    // Main workspace must remain untouched.
    assert_eq!(
        std::fs::read_to_string(repo.path().join("notes.txt")).unwrap(),
        "initial\n"
    );

    let results = tool_results(&harness);
    assert_eq!(results.len(), 2);
    assert!(!results[0].1, "{}", results[0].0);
    assert!(results[0].0.contains("worktree:"), "{}", results[0].0);
    assert!(
        results[0].0.contains(&format!(
            "branch: keel/subagent-{}",
            result_child_id(&results[0].0)
        )),
        "{}",
        results[0].0
    );
    assert!(results[0].0.contains("notes.txt"), "{}", results[0].0);

    // Clean worktree was auto-removed and reports no retained worktree path.
    assert!(!results[1].1, "{}", results[1].0);
    assert!(!results[1].0.contains("worktree:"), "{}", results[1].0);

    // Exactly one retained worktree directory exists under wt_base.
    let remaining: Vec<_> = std::fs::read_dir(wt_base.path())
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(remaining.len(), 1);
}

#[tokio::test]
async fn failed_worktree_inspection_is_reported_as_incomplete_without_losing_the_artifact() {
    let repo = tempfile::tempdir().unwrap();
    let wt_base = tempfile::tempdir().unwrap();
    init_git_repo(repo.path());
    let (child, release) = answer_turn("No edits needed.").with_gated_headers();
    let provider = FauxProvider::start(vec![
        tool_turn(
            "p",
            "agent",
            r#"{"agent":"worker","isolation":"worktree","prompt":"Check notes"}"#,
        ),
        child,
        answer_turn("Parent done."),
    ])
    .await;
    let mut root = Harness::new(
        Session::new(route(provider.url().to_owned()), Client::new().unwrap()),
        Arc::new(builtin::registry()),
        Workspace::open(repo.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_subagents(SubagentConfig::default().with_worktree_dir(wt_base.path().to_owned()));

    let mut release = Some(release);
    let mut artifact = None;
    let result = root
        .run("Inspect the fixture", |event| match event {
            RunEvent::Subagent(SubagentEvent::Started {
                worktree: Some(path),
                ..
            }) => {
                // Simulate a user changing the checked-out branch while the worker
                // is running; the runtime must not declare this checkout disposable.
                let check = Command::new("git")
                    .current_dir(path)
                    .args([
                        "-c",
                        "core.hooksPath=/dev/null",
                        "checkout",
                        "--detach",
                        "HEAD",
                    ])
                    .output()
                    .unwrap();
                assert!(check.status.success());
                release.take().unwrap().send(()).unwrap();
            }
            RunEvent::Subagent(SubagentEvent::Finished {
                stop,
                worktree,
                worktree_branch,
                ..
            }) => {
                assert_eq!(*stop, RunStop::Failed);
                artifact = Some((worktree.clone().unwrap(), worktree_branch.clone().unwrap()));
            }
            _ => {}
        })
        .await
        .unwrap();
    assert_eq!(result.stop, RunStop::EndTurn);
    let (path, branch) = artifact.expect("local artifact receipt");
    assert!(path.is_dir());
    assert!(branch.starts_with("keel/subagent-"));
    let results = tool_results(&root);
    assert!(results[0].1);
    assert!(
        results[0]
            .0
            .contains("Worktree cleanup could not be verified")
    );
    assert!(!results[0].0.contains(path.to_string_lossy().as_ref()));
}

#[tokio::test]
async fn unknown_model_override_returns_actionable_error() {
    let workspace = tempfile::tempdir().unwrap();
    let custom = SubagentDefinition {
        name: "bad-model".to_owned(),
        description: "Uses unknown model".to_owned(),
        instructions: "Test.".to_owned(),
        tools: None,
        disallowed_tools: Vec::new(),
        model: Some("nonexistent/model-xyz".to_owned()),
        reasoning: None,
        max_turns: Some(4),
        read_only: true,
        allow_bash_in_read_only: false,
        isolation: WorkspaceIsolation::Shared,
        skills: Vec::new(),
        source: SubagentSource::Builtin,
    };

    let provider = FauxProvider::start(vec![
        tool_turn("p1", "agent", r#"{"agent":"bad-model","prompt":"hi"}"#),
        answer_turn("recovered"),
    ])
    .await;

    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session = Session::new(route(provider.url().to_owned()), client);
    let mut harness = Harness::new(
        session,
        Arc::new(builtin::registry()),
        Workspace::open(workspace.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_subagents(
        SubagentConfig::new(SubagentCatalog::builtins().with_definition(custom))
            .with_model_catalog(Arc::new(Catalog::builtin().clone())),
    );

    let outcome = harness.run("try bad model", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);
    let results = tool_results(&harness);
    assert_eq!(results.len(), 1);
    assert!(results[0].1);
    assert!(
        results[0]
            .0
            .contains("unknown model `nonexistent/model-xyz`"),
        "{}",
        results[0].0
    );
}

#[cfg(unix)]
#[tokio::test]
async fn subagent_start_hook_can_block_and_inject_context() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(workspace.path().join(".claude")).unwrap();
    std::fs::write(
        workspace.path().join(".claude/settings.json"),
        r#"{
            "hooks": {
                "SubagentStart": [
                    {
                        "matcher": "worker",
                        "hooks": [{"type": "command", "command": "echo blocked-worker >&2; exit 2"}]
                    },
                    {
                        "matcher": "explore",
                        "hooks": [{"type": "command", "command": "echo HOOK_INJECTED_CONTEXT_99"}]
                    }
                ]
            }
        }"#,
    )
    .unwrap();

    let hooks = HookConfig::load(workspace.path());
    let provider = FauxProvider::start(vec![
        tool_turns(&[
            (
                "c_block",
                "agent",
                r#"{"agent":"worker","prompt":"do edit"}"#,
            ),
            (
                "c_allow",
                "agent",
                r#"{"agent":"explore","prompt":"search"}"#,
            ),
        ]),
        answer_turn("explore finished"),
        answer_turn("done"),
    ])
    .await;

    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session = Session::new(route(provider.url().to_owned()), client);
    let mut harness = Harness::new(
        session,
        Arc::new(builtin::registry()),
        Workspace::open(workspace.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_hooks(hooks)
    .with_subagents(SubagentConfig::default());

    let outcome = harness.run("test hooks", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);

    let results = tool_results(&harness);
    assert_eq!(results.len(), 2);
    assert!(results[0].1);
    assert!(
        results[0].0.contains("SubagentStart") && results[0].0.contains("blocked-worker"),
        "{}",
        results[0].0
    );
    assert!(!results[1].1, "{}", results[1].0);

    // Explore child received the SubagentStart hook's stdout in its system prompt.
    let requests = provider.requests().await;
    let child_system = requests[1].json()["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        child_system.contains("HOOK_INJECTED_CONTEXT_99"),
        "{child_system}"
    );
}

#[tokio::test]
async fn cancellation_propagates_to_running_subagent() {
    let workspace = tempfile::tempdir().unwrap();
    let slow_child = Turn::sse(vec![
        Chunk::text(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"late\"},\"finish_reason\":\"stop\"}]}\n\n",
        )
        .with_delay(Duration::from_secs(10)),
        Chunk::text("data: [DONE]\n\n"),
    ]);
    let provider = FauxProvider::start(vec![
        tool_turn("p1", "agent", r#"{"agent":"explore","prompt":"wait"}"#),
        slow_child,
    ])
    .await;

    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session = Session::new(route(provider.url().to_owned()), client);
    let mut harness = Harness::new(
        session,
        Arc::new(builtin::registry()),
        Workspace::open(workspace.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_subagents(SubagentConfig::default());

    let cancel = harness.cancellation_token();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancel.cancel();
    });

    let outcome = harness.run("cancel me", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::Cancelled);
    let results = tool_results(&harness);
    assert_eq!(results.len(), 1);
    assert!(results[0].1);
    assert!(results[0].0.contains("cancelled"), "{}", results[0].0);
}

#[tokio::test]
async fn subagent_config_excluded_tools_strips_tools_from_children() {
    let workspace = tempfile::tempdir().unwrap();
    let provider = FauxProvider::start(vec![
        tool_turn("p1", "agent", r#"{"agent":"general","prompt":"inspect"}"#),
        answer_turn("child done"),
        answer_turn("parent done"),
    ])
    .await;

    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session = Session::new(route(provider.url().to_owned()), client);
    let mut harness = Harness::new(
        session,
        Arc::new(builtin::registry()),
        Workspace::open(workspace.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_subagents(SubagentConfig::default().with_excluded_tools(["write", "bash"]));

    let outcome = harness.run("delegate", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);

    let requests = provider.requests().await;
    let parent_tools = tool_names_in_request(&requests[0].json());
    let child_tools = tool_names_in_request(&requests[1].json());
    assert!(parent_tools.contains(&"write".to_owned()));
    assert!(parent_tools.contains(&"bash".to_owned()));
    assert!(!child_tools.contains(&"write".to_owned()));
    assert!(!child_tools.contains(&"bash".to_owned()));
    assert!(child_tools.contains(&"read".to_owned()));
}

// ── Fresh subagents (`spawn_subagents`) ─────────────────────────────────

fn slow_answer(text: &str, delay: Duration) -> Turn {
    let text = serde_json::to_string(text).unwrap();
    Turn::sse(vec![
        Chunk::text(format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{text}}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":5}}}}\n\n"
        ))
        .with_delay(delay),
        Chunk::text("data: [DONE]\n\n"),
    ])
}

fn fresh_harness(url: &str, workspace: &Path) -> Harness {
    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session = Session::new(route(url.to_owned()), client);
    Harness::new(
        session,
        Arc::new(builtin::registry()),
        Workspace::open(workspace).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_subagents(SubagentConfig::new(SubagentCatalog::empty()).with_fresh(true))
}

const TWO_BRIEFS: &str = r#"{"tasks":[
    {"brief":"Summarize a.txt","title":"Read a"},
    {"brief":"Summarize b.txt","title":"Read b"}]}"#;

#[tokio::test]
async fn fresh_subagents_run_in_parallel_with_a_fresh_context() {
    let workspace = tempfile::tempdir().unwrap();
    let delay = Duration::from_millis(400);
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "spawn_subagents", TWO_BRIEFS),
        slow_answer("first result", delay),
        slow_answer("second result", delay),
        answer_turn("combined"),
    ])
    .await;
    let mut harness = fresh_harness(provider.url(), workspace.path());

    let mut started: Vec<(String, Option<String>, String)> = Vec::new();
    let clock = std::time::Instant::now();
    let outcome = harness
        .run("look at both files", |event| {
            if let RunEvent::Subagent(SubagentEvent::Started {
                agent,
                parent_call_id,
                description,
                ..
            }) = event
            {
                started.push((agent.clone(), parent_call_id.clone(), description.clone()));
            }
        })
        .await
        .unwrap();
    let elapsed = clock.elapsed();
    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(outcome.text(), "combined");
    // Two 400 ms children in well under 800 ms: they ran side by side.
    assert!(elapsed < Duration::from_millis(750), "took {elapsed:?}");

    // Both are fresh subagents of the one call, titled as asked.
    started.sort_by(|a, b| a.2.cmp(&b.2));
    assert_eq!(started.len(), 2);
    for (agent, parent, _) in &started {
        assert_eq!(agent, "subagent");
        assert_eq!(parent.as_deref(), Some("call_1"));
    }
    assert_eq!(started[0].2, "Read a");
    assert_eq!(started[1].2, "Read b");

    let results = tool_results(&harness);
    assert_eq!(results.len(), 1);
    assert!(!results[0].1);
    assert!(
        results[0]
            .0
            .starts_with("2 subagents finished (2 ok, 0 failed).")
    );
    assert!(results[0].0.contains("first result") && results[0].0.contains("second result"));

    let requests = provider.requests().await;
    let parent_tools = tool_names_in_request(&requests[0].json());
    assert!(
        parent_tools.contains(&"spawn_subagents".to_owned()),
        "{parent_tools:?}"
    );
    // An empty catalog with fresh subagents on: no persona `agent` tool.
    assert!(
        !parent_tools.contains(&"agent".to_owned()),
        "{parent_tools:?}"
    );
    // No streamed `label` argument: the UI would draw it as a stray tool row
    // next to the subagent rows.
    let spawn_tool = requests[0].json()["tools"]
        .as_array()
        .and_then(|tools| {
            tools
                .iter()
                .find(|t| t["function"]["name"] == "spawn_subagents")
                .cloned()
        })
        .expect("spawn_subagents is offered");
    let props = &spawn_tool["function"]["parameters"]["properties"];
    assert!(props["label"].is_null(), "{props}");
    assert!(props["tasks"].is_object(), "{props}");
    for child in &requests[1..3] {
        let body = child.json();
        let tools = tool_names_in_request(&body);
        // Depth limit: subagents can't start subagents.
        assert!(!tools.contains(&"spawn_subagents".to_owned()), "{tools:?}");
        assert!(!tools.contains(&"agent".to_owned()), "{tools:?}");
        // Fresh context: the generic subagent prompt and its brief, not the
        // parent's conversation.
        let text = body.to_string();
        assert!(text.contains("You have no other role"));
        assert!(text.contains("2 subagents were assigned together"));
        assert!(text.contains("Summarize a.txt") ^ text.contains("Summarize b.txt"));
        assert!(!text.contains("look at both files"));
    }
}

#[tokio::test]
async fn stopping_the_parent_cascades_to_every_fresh_subagent() {
    let workspace = tempfile::tempdir().unwrap();
    let long = Duration::from_secs(10);
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "spawn_subagents", TWO_BRIEFS),
        slow_answer("never", long),
        slow_answer("never", long),
    ])
    .await;
    let mut harness = fresh_harness(provider.url(), workspace.path());
    let cancel = harness.cancellation_token();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        cancel.cancel();
    });
    let clock = std::time::Instant::now();
    let outcome = harness.run("fan out", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::Cancelled);
    assert!(clock.elapsed() < Duration::from_secs(5));
    let results = tool_results(&harness);
    assert_eq!(results.len(), 1);
    assert!(results[0].1, "{}", results[0].0);
}

#[tokio::test]
async fn one_fresh_subagent_can_be_stopped_alone() {
    let workspace = tempfile::tempdir().unwrap();
    let delay = Duration::from_millis(900);
    let provider = Arc::new(
        FauxProvider::start(vec![
            tool_turn("call_1", "spawn_subagents", TWO_BRIEFS),
            slow_answer("sibling result", delay),
            slow_answer("sibling result", delay),
            answer_turn("done"),
        ])
        .await,
    );
    let seen = Arc::clone(&provider);
    let mut harness = fresh_harness(provider.url(), workspace.path());
    let stopper = harness.subagent_stopper().expect("subagents are on");
    let watcher = stopper.clone();
    let stopped = tokio::spawn(async move {
        for _ in 0..60 {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let running = watcher.running();
            // Both children have asked the model, so each took its turn.
            if running.len() == 2 && seen.requests().await.len() >= 3 {
                return watcher.stop(&running[0]);
            }
        }
        false
    });
    let outcome = harness.run("fan out", |_| {}).await.unwrap();
    assert!(
        stopped.await.unwrap(),
        "both subagents should have been running"
    );
    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(outcome.text(), "done");
    let results = tool_results(&harness);
    assert!(
        results[0]
            .0
            .starts_with("2 subagents finished (1 ok, 1 failed)."),
        "{}",
        results[0].0
    );
    assert!(results[0].0.contains("sibling result"));
    assert!(stopper.running().is_empty());
    assert!(!stopper.stop("sa-missing"));
}

#[path = "cases/fresh_contract.rs"]
mod fresh_contract;

#[cfg(unix)]
#[path = "cases/subagent_deadline.rs"]
mod subagent_deadline;
