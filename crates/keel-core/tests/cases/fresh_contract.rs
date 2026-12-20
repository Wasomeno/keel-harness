//! Exercise the shipping fresh-worker tool through the real harness and a
//! local fake model. No credentials or external provider calls.
use super::*;
use keel_llm_types::ReasoningEffort;

fn configured_harness(endpoint: &str, workspace: &Path) -> Harness {
    let catalog = Catalog::builtin()
        .with_overlay(
            r#"
version = 1
[[providers]]
id = "test"
name = "Fixture"
base_url = "http://localhost:1"
[[providers.models]]
id = "gpt-4.1"
name = "Fixture"
protocol = "openai-chat"
reasoning_levels = ["low", "high"]
[providers.models.capabilities]
reasoning = true
"#,
        )
        .unwrap();
    let mut route = route(endpoint.to_owned());
    route.protocol = Arc::new(OpenAiChat::new(
        Compat::for_protocol(ProtocolId::OpenAiChat).reasoning(true),
    ));
    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    Harness::new(
        Session::new(route, client).with_reasoning(ReasoningEffort::Low),
        Arc::new(builtin::registry()),
        Workspace::open(workspace).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_subagents(
        SubagentConfig::new(SubagentCatalog::empty())
            .with_fresh(true)
            .with_model_catalog(Arc::new(catalog)),
    )
}

#[tokio::test]
async fn fresh_contract_sets_wire_effort_and_restricts_task_tools() {
    let workspace = tempfile::tempdir().unwrap();
    let server = FauxProvider::start(vec![
        tool_turn(
            "spawn",
            "spawn_subagents",
            r#"{"tasks":[{"brief":"inspect","reasoning_effort":"high","read_only":true}]}"#,
        ),
        answer_turn("reviewed"),
        answer_turn("parent done"),
    ])
    .await;
    let mut harness = configured_harness(server.url(), workspace.path());
    harness.run("delegate a review", |_| {}).await.unwrap();
    let requests = server.requests().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].json()["reasoning_effort"], "low");
    let child = requests[1].json();
    assert_eq!(child["reasoning_effort"], "high");
    let names = tool_names_in_request(&child);
    assert!(names.iter().any(|n| n == "read"), "{names:?}");
    for forbidden in ["edit", "write", "bash", "spawn_subagents"] {
        assert!(!names.iter().any(|n| n == forbidden), "{names:?}");
    }
    assert_eq!(requests[2].json()["reasoning_effort"], "low");
}

// The valid brief is deliberately in the middle: neither a rejected prefix
// nor a rejected suffix may suppress its execution or reorder its result.
#[tokio::test]
async fn fresh_contract_mixed_admission_runs_only_valid_siblings() {
    let workspace = tempfile::tempdir().unwrap();
    let server = FauxProvider::start(vec![
        tool_turn(
            "spawn",
            "spawn_subagents",
            r#"{"tasks":[
            {"title":"No model","brief":"SHOULD_NOT_RUN_A","model":"test/does-not-exist"},
            {"title":"Review","brief":"ONLY_THIS_BRIEF","reasoning_effort":"high","read_only":true},
            {"title":"No effort","brief":"SHOULD_NOT_RUN_B","reasoning_effort":"max"},
            {"title":"Bad brief","brief":7}
        ]}"#,
        ),
        answer_turn("genuine sibling answer"),
        answer_turn("parent done"),
    ])
    .await;
    let mut harness = configured_harness(server.url(), workspace.path());
    let mut starts = Vec::new();
    let mut finishes = Vec::new();
    let mut rejections = Vec::new();
    let outcome = harness
        .run("delegate four reviews", |event| match event {
            RunEvent::Subagent(SubagentEvent::Started {
                id,
                parent_call_id,
                description,
                read_only,
                ..
            }) => {
                assert_eq!(parent_call_id.as_deref(), Some("spawn"));
                assert!(*read_only);
                starts.push((id.clone(), description.clone()));
            }
            RunEvent::Subagent(SubagentEvent::Rejected {
                id,
                parent_call_id,
                description,
                reason,
            }) => {
                assert_eq!(parent_call_id.as_deref(), Some("spawn"));
                rejections.push((id.clone(), description.clone(), reason.clone()));
            }
            RunEvent::Subagent(SubagentEvent::Finished { id, .. }) => finishes.push(id.clone()),
            _ => {}
        })
        .await
        .unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].1, "Review");
    assert_eq!(finishes, [starts[0].0.clone()]);
    assert_eq!(rejections.len(), 3);
    let ids = starts
        .iter()
        .map(|x| &x.0)
        .chain(rejections.iter().map(|x| &x.0))
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(ids.len(), 4); // rejected receipts cannot alias a live sibling
    for (title, reason) in [
        ("No model", "unknown model"),
        ("No effort", "unsupported reasoning effort"),
        ("Bad brief", "non-empty `brief`"),
    ] {
        assert!(
            rejections
                .iter()
                .any(|r| r.1 == title && r.2.contains(reason)),
            "{rejections:?}"
        );
    }

    let requests = server.requests().await;
    assert_eq!(requests.len(), 3, "parent, ONE admitted child, parent");
    let child = requests[1].json();
    assert_eq!(child["model"], "gpt-4.1");
    assert_eq!(child["reasoning_effort"], "high");
    let messages = child["messages"].to_string();
    assert!(messages.contains("ONLY_THIS_BRIEF"));
    assert!(!messages.contains("SHOULD_NOT_RUN"));
    assert!(
        !messages.contains("subagents were assigned together"),
        "only one task was admitted"
    );
    assert!(
        !tool_names_in_request(&child)
            .iter()
            .any(|name| name == "write")
    );

    let results = tool_results(&harness);
    assert_eq!(results.len(), 1);
    let (receipt, error) = &results[0];
    assert!(!error, "{receipt}"); // failed flag does not discard valid answer
    assert!(
        receipt.starts_with("4 tasks processed (1 ok, 0 failed, 3 rejected before start)."),
        "{receipt}"
    );
    let headings: Vec<_> = receipt.lines().filter(|l| l.starts_with("## ")).collect();
    assert_eq!(
        headings,
        [
            "## 1 · No model · rejected",
            "## 2 · Review · ok",
            "## 3 · No effort · rejected",
            "## 4 · Bad brief · rejected"
        ]
    );
    assert!(receipt.contains("genuine sibling answer"));
}

#[tokio::test]
async fn fresh_contract_all_rejected_sends_no_child_and_returns_error() {
    let workspace = tempfile::tempdir().unwrap();
    let server = FauxProvider::start(vec![
        tool_turn("spawn", "spawn_subagents", r#"{"tasks":[null,{"title":"Invalid tool","brief":"try","tools":["spawn_subagents"]}]}"#),
        answer_turn("parent done"),
    ]).await;
    let mut harness = configured_harness(server.url(), workspace.path());
    let mut rejections = Vec::new();
    harness
        .run("delegate two reviews", |event| match event {
            RunEvent::Subagent(SubagentEvent::Rejected { description, .. }) => {
                rejections.push(description.clone())
            }
            RunEvent::Subagent(_) => panic!("a rejected task must never enter the live lifecycle"),
            _ => {}
        })
        .await
        .unwrap();
    assert_eq!(rejections, ["Task 1", "Invalid tool"]);
    assert_eq!(server.requests().await.len(), 2);
    let results = tool_results(&harness);
    assert_eq!(results.len(), 1);
    assert!(results[0].1);
    assert!(
        results[0]
            .0
            .contains("0 ok, 0 failed, 2 rejected before start")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn fresh_contract_denied_hook_is_rejected_not_a_failed_run() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir(workspace.path().join(".claude")).unwrap();
    std::fs::write(workspace.path().join(".claude/settings.json"), r#"{
        "hooks":{"SubagentStart":[{"matcher":"subagent","hooks":[{"type":"command","command":"echo DENIED_BY_HOOK >&2; exit 2"}]}]}
    }"#).unwrap();
    let server = FauxProvider::start(vec![
        tool_turn(
            "spawn",
            "spawn_subagents",
            r#"{"tasks":[{"title":"Review","brief":"admissible","reasoning_effort":"high"}]}"#,
        ),
        answer_turn("parent done"),
    ])
    .await;
    let mut harness = configured_harness(server.url(), workspace.path())
        .with_hooks(HookConfig::load(workspace.path()));
    let mut rejected_ids = Vec::new();
    harness
        .run("delegate review", |event| match event {
            RunEvent::Subagent(SubagentEvent::Rejected {
                id,
                parent_call_id,
                description,
                reason,
            }) => {
                assert_eq!(parent_call_id.as_deref(), Some("spawn"));
                assert_eq!(description, "Review");
                assert!(reason.contains("DENIED_BY_HOOK"), "{reason}");
                rejected_ids.push(id.clone());
            }
            RunEvent::Subagent(_) => panic!("a refused hook never starts a worker"),
            _ => {}
        })
        .await
        .unwrap();
    assert_eq!(rejected_ids.len(), 1);
    assert_eq!(server.requests().await.len(), 2);
    let results = tool_results(&harness);
    assert_eq!(results.len(), 1);
    assert!(results[0].1);
    assert!(
        results[0]
            .0
            .contains("0 ok, 0 failed, 1 rejected before start")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn fresh_contract_parent_stop_during_setup_rejects_each_pending_attempt_once() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir(workspace.path().join(".claude")).unwrap();
    std::fs::write(workspace.path().join(".claude/settings.json"), r#"{
        "hooks":{"SubagentStart":[{"matcher":"subagent","hooks":[{"type":"command","command":"exec sleep 60"}]}]}
    }"#).unwrap();
    let server = FauxProvider::start(vec![tool_turn(
        "spawn",
        "spawn_subagents",
        r#"{"tasks":[{"title":"One","brief":"inspect A"},{"title":"Two","brief":"inspect B"}]}"#,
    )])
    .await;
    let mut harness = configured_harness(server.url(), workspace.path())
        .with_hooks(HookConfig::load(workspace.path()));
    let cancel = harness.cancellation_token();
    let stopper = harness.subagent_stopper().unwrap();
    let watcher = stopper.clone();
    let cancel_after_setup = tokio::spawn(async move {
        loop {
            let ids = watcher.running();
            if ids.len() == 2 {
                cancel.cancel();
                return ids;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });
    let mut rejected_ids = Vec::new();
    let run = harness.run("delegate then cancel", |event| match event {
        RunEvent::Subagent(SubagentEvent::Rejected {
            id,
            parent_call_id,
            reason,
            ..
        }) => {
            assert_eq!(parent_call_id.as_deref(), Some("spawn"));
            assert!(reason.contains("before this task could start"), "{reason}");
            rejected_ids.push(id.clone());
        }
        RunEvent::Subagent(_) => panic!("no worker may start while these hooks are pending"),
        _ => {}
    });
    let outcome = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("observed pending children should stop promptly")
        .unwrap();
    assert_eq!(outcome.stop, RunStop::Cancelled);
    let mut pending_ids = cancel_after_setup.await.unwrap();
    pending_ids.sort();
    rejected_ids.sort();
    assert_eq!(
        pending_ids, rejected_ids,
        "one receipt per dropped attempt with the original ID"
    );
    assert!(stopper.running().is_empty());
    assert_eq!(
        server.requests().await.len(),
        1,
        "only the initial parent request"
    );
}
