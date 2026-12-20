//! The child timeout includes its wait for admission, not just model turns.
use super::*;

fn hook_harness(
    endpoint: &str,
    dir: &Path,
    event: &str,
    command: &str,
    timeout: Duration,
) -> Harness {
    let path = dir.join(".claude");
    std::fs::create_dir(&path).unwrap();
    let settings = serde_json::json!({
        "hooks": {
            (event): [{"matcher": "explore", "hooks": [{"type": "command", "command": command}]}]
        }
    });
    std::fs::write(path.join("settings.json"), settings.to_string()).unwrap();
    Harness::new(
        Session::new(route(endpoint.to_owned()), Client::new().unwrap()),
        Arc::new(builtin::registry()),
        Workspace::open(dir).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_hooks(HookConfig::load(dir))
    .with_subagents(
        SubagentConfig::default()
            .with_max_concurrent(1)
            .with_timeout(timeout),
    )
}

#[tokio::test]
async fn admission_deadline_during_start_hook_never_starts_a_worker() {
    let workspace = tempfile::tempdir().unwrap();
    let provider = FauxProvider::start(vec![
        tool_turn("call", "agent", r#"{"agent":"explore","prompt":"inspect"}"#),
        answer_turn("parent handled expiry"),
    ])
    .await;
    let mut harness = hook_harness(
        provider.url(),
        workspace.path(),
        "SubagentStart",
        // exec replaces the shell; there is no grandchild to outlive the test.
        "exec sleep 8",
        Duration::from_millis(250),
    );
    let stopper = harness.subagent_stopper().unwrap();
    let mut starts = 0;
    let run = harness.run("inspect", |event| {
        if matches!(event, RunEvent::Subagent(SubagentEvent::Started { .. })) {
            starts += 1;
        }
    });
    let outcome = tokio::time::timeout(Duration::from_secs(4), run)
        .await
        .expect("must not wait for the full eight-second hook")
        .unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(starts, 0);
    assert_eq!(provider.requests().await.len(), 2, "parent turns only");
    let results = tool_results(&harness);
    assert_eq!(results.len(), 1);
    assert!(
        results[0].1 && results[0].0.contains("deadline"),
        "{results:?}"
    );
    assert!(stopper.running().is_empty());
}

#[tokio::test]
async fn admission_deadline_while_waiting_for_a_slot_never_starts_a_second_worker() {
    let workspace = tempfile::tempdir().unwrap();
    let provider = FauxProvider::start(vec![
        tool_turns(&[
            ("a", "agent", r#"{"agent":"explore","prompt":"inspect A"}"#),
            ("b", "agent", r#"{"agent":"explore","prompt":"inspect B"}"#),
        ]),
        answer_turn("first worker finished"),
        answer_turn("parent handled both"),
    ])
    .await;
    // The first admitted worker holds the only slot through its stop hook.
    let mut harness = hook_harness(
        provider.url(),
        workspace.path(),
        "SubagentStop",
        "exec sleep 2",
        Duration::from_secs(1),
    );
    let stopper = harness.subagent_stopper().unwrap();
    let mut starts = 0;
    let outcome = harness
        .run("inspect both", |event| {
            if matches!(event, RunEvent::Subagent(SubagentEvent::Started { .. })) {
                starts += 1;
            }
        })
        .await
        .unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(starts, 1);
    assert_eq!(provider.requests().await.len(), 3, "two parent, one worker");
    let results = tool_results(&harness);
    assert_eq!(results.len(), 2);
    assert_eq!(
        results
            .iter()
            .filter(|(s, error)| *error && s.contains("deadline"))
            .count(),
        1,
        "{results:?}"
    );
    assert_eq!(
        results
            .iter()
            .filter(|(s, error)| !*error && s.contains("first worker finished"))
            .count(),
        1,
        "{results:?}"
    );
    assert!(stopper.running().is_empty());
}
