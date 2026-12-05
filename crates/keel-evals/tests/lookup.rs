use std::sync::Arc;
use std::time::Duration;

use keel_evals::live::live_allowed;
use keel_evals::lookup::delegation::{
    TASKS as DELEGATION_TASKS, run_delegation, run_parallel_delegation,
};
use keel_evals::lookup::{
    DEPTH_TASKS, FILTER_HOLDOUT_TASKS, LOOKUP_TASKS, MAX_LOOKUP_REQUESTS, run_depth_lookup,
    run_lookup, run_lookup_with_filter_verification,
};
use keel_llm_catalog::Catalog;
use keel_llm_protocol::openai_chat::OpenAiChat;
use keel_llm_route::{
    Auth, CREDENTIALS_ENV, Client, CredentialStore, Framing, OPENAI_CODEX_RESPONSES_URL, Route,
    StoreResolver,
};
use keel_llm_types::{Compat, ProtocolId, ReasoningEffort};
use keel_testkit::{Chunk, FauxProvider, Turn};
use serde_json::{Value, json};

fn local_route(endpoint: &str) -> Route {
    Route {
        provider: "test".into(),
        model: "gpt-4.1".into(),
        endpoint: endpoint.into(),
        protocol: Arc::new(OpenAiChat::new(Compat::for_protocol(
            ProtocolId::OpenAiChat,
        ))),
        auth: Auth::None,
        framing: Framing::Sse,
        headers: vec![],
        context_window: 0,
        max_output_tokens: 0,
    }
}

fn sse(delta: Value, finish: Option<&str>) -> Chunk {
    let event = json!({
        "model": "gpt-4.1",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
    });
    Chunk::text(format!("data: {event}\n\n"))
}

fn script_turn(code: &str) -> Turn {
    Turn::sse(vec![
        sse(json!({"content": "Looking up the records."}), None),
        sse(
            json!({"tool_calls": [{
                "index": 0, "id": "lookup-script", "type": "function",
                "function": {
                    "name": "script",
                    "arguments": json!({"code": code, "label": "Reading lookup fixture"}).to_string()
                }
            }]}),
            None,
        ),
        sse(json!({}), Some("tool_calls")),
        Chunk::text("data: [DONE]\n\n"),
    ])
}

fn answer_turn(answer: &str) -> Turn {
    Turn::sse(vec![
        sse(json!({"content": answer}), None).with_delay(Duration::from_millis(25)),
        sse(json!({}), Some("stop")),
        Chunk::text("data: [DONE]\n\n"),
    ])
}

#[tokio::test]
async fn delegation_grades_child_reads_and_counts_parent_rereads() {
    let handoff = Turn::sse(vec![
        sse(
            json!({"tool_calls":[{"index":0,"id":"handoff","type":"function","function":{
                "name":"agent","arguments":json!({"agent":"explore","prompt":"Trace the creation flow with sources."}).to_string()
            }}]}),
            None,
        ),
        sse(json!({}), Some("tool_calls")),
        Chunk::text("data: [DONE]\n\n"),
    ]);
    let provider = FauxProvider::start(vec![
        handoff,
        script_turn("return batch(['routes.ts','invoice.ts','invoice_store.ts','notifications.ts'].map(path => ({name:'read',args:{path}})));"),
        answer_turn("POST /api/v3/invoices; UNSUBMITTED; billing.invoice.draft_opened."),
        script_turn("return tool('read',{path:'routes.ts'});"),
        answer_turn(r#"["POST /api/v3/invoices","UNSUBMITTED","billing.invoice.draft_opened"]"#),
    ]).await;
    let report = run_delegation(
        &DELEGATION_TASKS[0],
        local_route(&provider.url()),
        Client::new().unwrap(),
        None,
        true,
    )
    .await
    .unwrap();
    assert!(report.passed && report.workflow_met, "{report:?}");
    assert_eq!((report.parent_rounds, report.child_rounds), (3, 2));
    assert_eq!(
        (
            report.child_invocations,
            report.child_completions,
            report.peak_children
        ),
        (1, 1, 1)
    );
    assert_eq!((report.rereads, report.parent_rereads_after_child), (1, 1));
    assert!(report.first_answer_ms.unwrap() >= report.child_wall_ms);
    assert_eq!(provider.requests().await.len(), 5);
}

#[tokio::test]
async fn delegation_benchmark_rejects_incomplete_evidence_in_direct_arm() {
    let provider = FauxProvider::start(vec![
        script_turn("return tool('read',{path:'routes.ts'});"),
        answer_turn(r#"["POST /api/v3/invoices","UNSUBMITTED","billing.invoice.draft_opened"]"#),
    ])
    .await;
    let report = run_delegation(
        &DELEGATION_TASKS[0],
        local_route(&provider.url()),
        Client::new().unwrap(),
        None,
        false,
    )
    .await
    .unwrap();
    assert!(!report.passed && report.workflow_met, "{report:?}");
    assert_eq!(
        report.missing_sources,
        ["invoice.ts", "invoice_store.ts", "notifications.ts"]
    );
    assert_eq!((report.parent_rounds, report.child_rounds), (2, 0));
    let request = provider.requests().await.remove(0).json();
    assert!(
        request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool["function"]["name"] != "agent")
    );
}

const UNNUMBER: &str = r#"
function body(r) {
  if (r.is_error) throw new Error(r.text);
  return r.text.replace(/^\s*\d+→/gm, "");
}
"#;

#[tokio::test]
async fn explicit_dispatch_overlaps_real_children_and_delivers_both_handoffs() {
    let dispatch = Turn::sse(vec![
        sse(
            json!({"tool_calls":[{"index":0,"id":"dispatch","type":"function","function":{
                "name":"dispatch_delivery_explorers","arguments":"{}"
            }}]}),
            None,
        ),
        sse(json!({}), Some("tool_calls")),
        Chunk::text("data: [DONE]\n\n"),
    ]);
    let provider = FauxProvider::start(vec![
        dispatch,
        script_turn("return batch(['email_worker.ts','email_transport.ts'].map(path=>({name:'read',args:{path}})));"),
        script_turn("return batch(['webhook_worker.ts','webhook_transport.ts'].map(path=>({name:'read',args:{path}})));"),
        answer_turn("First child finding"),
        answer_turn("Second child finding"),
        answer_turn(r#"["email:notify.redrive.mail.v2","webhook:edge.redrive.signed.v4"]"#),
    ]).await;
    let report = run_parallel_delegation(
        local_route(&provider.url()),
        Client::new().unwrap(),
        None,
        true,
    )
    .await
    .unwrap();
    assert!(report.passed && report.workflow_met, "{report:?}");
    assert_eq!((report.parent_rounds, report.child_rounds), (2, 4));
    assert_eq!(
        (
            report.child_invocations,
            report.child_completions,
            report.peak_children
        ),
        (2, 2, 2)
    );
    assert_eq!(report.rereads, 0);
    let requests = provider.requests().await;
    assert_eq!(requests.len(), 6);
    let parent = requests[5].json();
    let handoff = parent["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["tool_call_id"] == "dispatch")
        .unwrap();
    let handoff = handoff["content"].as_str().unwrap();
    assert!(handoff.contains("First child finding") && handoff.contains("Second child finding"));
    for child in &requests[1..3] {
        assert!(
            child.json()["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|t| t["function"]["name"] != "dispatch_delivery_explorers")
        );
    }
}

const FILTER_QUEUE: &str = r#"
const results = batch([
  {name: "read", args: {path: "workspace.json"}},
  {name: "read", args: {path: "inbox.json"}}
]);
const [workspace, inbox] = results.map(r => JSON.parse(body(r)));
return [...new Set(inbox.filter(r =>
  r.project === workspace.project && r.account === workspace.account &&
  r.state === "pending" && r.kind === "issue" && r.action === "assigned"
).map(r => r.id))];
"#;

const FILTER_BUILDS: &str = r#"
const branch = body(tool("read", {path: "current.txt"})).trim();
const rows = batch([
  {name: "read", args: {path: "reports-linux.csv"}},
  {name: "read", args: {path: "reports-macos.csv"}}
]).flatMap(r => body(r).trim().split("\n").slice(1));
return [...new Set(rows.map(row => row.split(","))
  .filter(([b, job, status]) => b === branch && status === "failed")
  .map(([, job]) => job))].sort();
"#;

#[tokio::test]
async fn benchmark_drives_code_mode_and_grades_final_answers() {
    for (task, script, answer, expected_result, children, passed) in [
        (
            &LOOKUP_TASKS[0],
            FILTER_QUEUE,
            r##"["#42"]"##,
            r##"["#42"]"##,
            2,
            true,
        ),
        (
            &LOOKUP_TASKS[0],
            FILTER_QUEUE,
            r#"["!17"]"#,
            r##"["#42"]"##,
            2,
            false,
        ),
        (&LOOKUP_TASKS[1], FILTER_QUEUE, "[]", "[]", 2, true),
        (
            &LOOKUP_TASKS[2],
            FILTER_BUILDS,
            r#"["unit","bundle"]"#,
            r#"["bundle","unit"]"#,
            3,
            true,
        ),
    ] {
        let provider = FauxProvider::start(vec![
            script_turn(&format!("{UNNUMBER}{script}")),
            answer_turn(answer),
        ])
        .await;
        let report = run_lookup(
            task,
            local_route(provider.url()),
            Client::new().unwrap(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(report.passed, passed, "{report:?}");
        assert_eq!(report.model_requests, 2, "{report:?}");
        assert_eq!(report.model_tool_calls, 1);
        assert_eq!(report.script_calls, 1);
        assert_eq!(report.catalog_calls, 0);
        assert_eq!(report.script_child_calls, children);
        assert_eq!(report.script_child_errors, 0);
        assert!(
            report
                .first_answer_ms
                .is_some_and(|ms| (20..=report.wall_ms).contains(&ms))
        );
        assert!(report.non_tool_wall_ms >= 20);
        assert!(report.tool_wall_ms + report.non_tool_wall_ms <= report.wall_ms);

        let requests = provider.requests().await;
        let advertised = requests[0].json();
        let names: Vec<_> = advertised["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["script"]);
        let next = requests[1].json();
        assert!(
            next["messages"].as_array().unwrap().iter().any(|msg| {
                msg["tool_call_id"] == "lookup-script" && msg["content"] == expected_result
            }),
            "script did not return {expected_result}"
        );
    }
}

#[tokio::test]
async fn lookup_does_not_pass_on_an_unverified_guess() {
    let provider = FauxProvider::start(vec![answer_turn("[]")]).await;
    let report = run_lookup(
        &LOOKUP_TASKS[1],
        local_route(provider.url()),
        Client::new().unwrap(),
        None,
    )
    .await
    .unwrap();
    assert!(!report.passed);
    assert_eq!(report.answer, Some(vec![]));
    assert_eq!(report.model_requests, 1);
}

const RESOLVE_LABELS: &str = r#"
const labels = JSON.parse(tool("list_labels", {}).text)
  .filter(label => label.toLowerCase().replace(/\s/g, "") === "todo");
const matches = batch(labels.map(label => ({name: "list_issues_by_label", args: {label}})))
  .map(r => JSON.parse(r.text));
const nonempty = labels.filter((_, i) => matches[i].length);
if (nonempty.length > 1) return {clarify: nonempty};
return matches.flat().sort();
"#;

#[tokio::test]
async fn label_lookups_require_the_right_answer_and_tool_evidence() {
    let shorthand = r##"["#805","#941"]"##;
    let clarify = r#"{"clarify":["To Do","ToDo"]}"#;
    for (id, script, answer, tool_result, passed, queries) in [
        (
            "label-shorthand",
            RESOLVE_LABELS,
            shorthand,
            shorthand,
            true,
            &["To Do", "ToDo"][..],
        ),
        (
            "label-empty",
            RESOLVE_LABELS,
            "[]",
            "[]",
            true,
            &["To Do"][..],
        ),
        (
            "label-ambiguous",
            RESOLVE_LABELS,
            clarify,
            clarify,
            true,
            &["To Do", "ToDo"][..],
        ),
        (
            "label-ambiguous",
            RESOLVE_LABELS,
            r##"["#941"]"##,
            clarify,
            false,
            &["To Do", "ToDo"][..],
        ),
        (
            "label-ambiguous",
            RESOLVE_LABELS,
            r#"{"clarify":["To Do","ToDo"],"extra":true}"#,
            clarify,
            false,
            &["To Do", "ToDo"][..],
        ),
        (
            "label-shorthand",
            r#"return JSON.parse(tool("list_issues_by_label", {label:"todo"}).text);"#,
            "[]",
            "[]",
            false,
            &[][..],
        ),
        (
            "label-empty",
            r#"return JSON.parse(tool("list_issues_by_label", {label:"todo"}).text);"#,
            "[]",
            "[]",
            false,
            &[][..],
        ),
        (
            "label-shorthand",
            r#"tool("list_issues_by_label", {label:"To Do"}); tool("list_issues_by_label", {label:"ToDo"}); return JSON.parse(tool("list_labels", {}).text);"#,
            shorthand,
            r#"["To Do","ToDo","Done"]"#,
            false,
            &[][..],
        ),
        (
            "label-empty",
            r#"batch([{name:"list_labels",args:{}},{name:"list_issues_by_label",args:{label:"To Do"}}]); return [];"#,
            "[]",
            "[]",
            false,
            &[][..],
        ),
    ] {
        let task = LOOKUP_TASKS.iter().find(|task| task.id == id).unwrap();
        let provider = FauxProvider::start(vec![script_turn(script), answer_turn(answer)]).await;
        let report = run_lookup(
            task,
            local_route(provider.url()),
            Client::new().unwrap(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(report.stop, "end_turn", "{report:?}");
        assert_eq!(report.passed, passed, "{report:?}");
        let evidence = report.label_evidence.unwrap();
        assert_eq!(
            evidence
                .queried_after_discovery
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            queries
        );
        let requests = provider.requests().await;
        let next = requests[1].json();
        assert!(
            next["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|msg| msg["tool_call_id"] == "lookup-script" && msg["content"] == tool_result),
            "script did not return {tool_result}"
        );
    }
}

#[tokio::test]
async fn filter_ab_changes_only_the_system_instruction() {
    let task = &FILTER_HOLDOUT_TASKS[0];
    let mut requests = Vec::new();
    for verify in [false, true] {
        let provider = FauxProvider::start(vec![answer_turn("[]")]).await;
        run_lookup_with_filter_verification(
            task,
            local_route(provider.url()),
            Client::new().unwrap(),
            None,
            verify,
        )
        .await
        .unwrap();
        requests.push(provider.requests().await[0].json());
    }
    let system = |request: &mut Value| {
        let message = request["messages"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|m| m["role"] == "system")
            .unwrap();
        message["content"].take().as_str().unwrap().to_owned()
    };
    let baseline = system(&mut requests[0]);
    let variant = system(&mut requests[1]);
    assert!(
        variant
            .strip_prefix(&baseline)
            .unwrap()
            .contains("Verify uncertain names and assumptions against the source")
    );
    // Keel derives this key from the system prompt.
    let baseline_key = requests[0]["prompt_cache_key"].take();
    let variant_key = requests[1]["prompt_cache_key"].take();
    assert_ne!(baseline_key, variant_key);
    assert_eq!(requests[0], requests[1]);
}

#[tokio::test]
async fn depth_ab_keeps_verification_and_requires_all_core_sources() {
    let task = DEPTH_TASKS[0];
    let mut systems = Vec::new();
    for (depth, reads, passed) in [
        (false, &["routes.ts", "exports.ts", "store.ts"][..], true),
        (true, &["routes.ts", "exports.ts", "store.ts"][..], true),
        (true, &["routes.ts", "exports.ts", "retry.ts"][..], false),
    ] {
        let files = json!(reads);
        let script = format!(
            "return batch({files}.map(path => ({{name: 'read', args: {{path}}}}))).map(r => r.text);"
        );
        let provider = FauxProvider::start(vec![
            script_turn(&script),
            answer_turn(r#"["POST /v2/exports","WAITING_FOR_WORKER","ledger.export.queued"]"#),
        ])
        .await;
        let report = run_depth_lookup(
            task,
            local_route(provider.url()),
            Client::new().unwrap(),
            None,
            depth,
        )
        .await
        .unwrap();
        assert_eq!(report.passed, passed, "{report:?}");
        let request = provider.requests().await[0].json();
        let system = request["messages"][0]["content"].as_str().unwrap();
        assert!(system.contains("Verify uncertain names"));
        systems.push(system.to_owned());
    }
    assert!(
        systems[1]
            .strip_prefix(&systems[0])
            .unwrap()
            .starts_with("\nMatch the depth")
    );
}

#[tokio::test]
async fn filter_holdouts_grade_the_answer_and_both_source_reads() {
    for (task, files, answer, passed) in [
        (
            &FILTER_HOLDOUT_TASKS[0],
            &["branches.json", "builds.json"][..],
            r#"["migration-smoke"]"#,
            true,
        ),
        (
            &FILTER_HOLDOUT_TASKS[0],
            &["builds.json"][..],
            r#"["migration-smoke"]"#,
            false,
        ),
        (
            &FILTER_HOLDOUT_TASKS[1],
            &["people.json", "tickets.json"][..],
            r#"{"clarify":["alex-ops","alex-finance"]}"#,
            true,
        ),
        (
            &FILTER_HOLDOUT_TASKS[1],
            &["people.json", "tickets.json"][..],
            r#"["WK-37","WK-65"]"#,
            false,
        ),
        (
            &FILTER_HOLDOUT_TASKS[2],
            &["environments.json", "health.json"][..],
            r#"["queue","dns","auth"]"#,
            true,
        ),
        (
            &FILTER_HOLDOUT_TASKS[2],
            &["environments.json", "health.json"][..],
            r#"{"clarify":["edge-main","edge-preview"]}"#,
            false,
        ),
    ] {
        let files_json = json!(files);
        let script = format!(
            "return batch({files_json}.map(path => ({{name: 'read', args: {{path}}}}))).map(r => r.text);"
        );
        let provider = FauxProvider::start(vec![script_turn(&script), answer_turn(answer)]).await;
        let report = run_lookup(
            task,
            local_route(provider.url()),
            Client::new().unwrap(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(report.passed, passed, "{report:?}");
        assert_eq!(
            report.source_evidence.unwrap(),
            files.iter().copied().collect()
        );
    }
}

#[tokio::test]
async fn lookup_benchmark_stops_at_request_limit() {
    let provider = FauxProvider::start(
        (0..MAX_LOOKUP_REQUESTS)
            .map(|_| script_turn(r#"return tool("read", {path: "workspace.json"}).text;"#))
            .collect::<Vec<_>>(),
    )
    .await;
    let report = run_lookup(
        &LOOKUP_TASKS[0],
        local_route(provider.url()),
        Client::new().unwrap(),
        None,
    )
    .await
    .unwrap();
    assert!(!report.passed);
    assert_eq!(report.stop, "request_limit");
    assert_eq!(report.model_requests, MAX_LOOKUP_REQUESTS);
    assert_eq!(provider.request_count().await, MAX_LOOKUP_REQUESTS);
    assert_eq!(report.first_answer_ms, None);
}

fn lookup_oauth_store(store: CredentialStore) -> Result<Arc<StoreResolver>, String> {
    if store
        .get_oauth("openai")
        .map_err(|err| err.to_string())?
        .is_none()
    {
        return Err(
            "no OpenAI OAuth sign-in in the selected store; sign in through Keel first".into(),
        );
    }
    Ok(Arc::new(StoreResolver::new(store)))
}

fn lookup_catalog(openai_oauth: bool) -> Catalog {
    let catalog = Catalog::builtin();
    if openai_oauth {
        catalog
            .with_overlay(include_str!("fixtures/lookup-luna.toml"))
            .expect("Luna model catalog")
    } else {
        catalog.clone()
    }
}

fn lookup_route(
    provider: &keel_llm_catalog::Provider,
    model: &keel_llm_catalog::ModelSpec,
    openai_oauth: bool,
) -> Result<Route, String> {
    if !openai_oauth {
        return keel_core::build_route(provider, model).map_err(|err| err.to_string());
    }
    if provider.id != "openai" {
        return Err("OAuth lookup requires an OpenAI model".into());
    }
    let route =
        keel_core::build_openai_codex_route(provider, model).map_err(|err| err.to_string())?;
    if route.endpoint != OPENAI_CODEX_RESPONSES_URL {
        return Err(
            "OAuth lookup requires the official Codex endpoint; unset KEEL_OPENAI_CODEX_BASE_URL"
                .into(),
        );
    }
    Ok(route)
}

#[test]
fn luna_lookup_uses_the_codex_route() {
    let catalog = lookup_catalog(true);
    for id in ["gpt-6-luna", "gpt-5.6-luna"] {
        let (provider, model) = catalog.find("openai", id).unwrap();
        assert!(
            model
                .effective_reasoning_levels()
                .contains(&ReasoningEffort::Medium)
        );
        let route = lookup_route(provider, model, true).unwrap();
        assert_eq!(route.model.as_str(), id);
        assert_eq!(route.endpoint, OPENAI_CODEX_RESPONSES_URL);
        assert!(matches!(route.auth, Auth::OpenAiCodexBearer { credential }
            if credential.env.is_empty() && credential.store_key.as_deref() == Some("openai")));
    }
    let (provider, model) = catalog.find("openai", "gpt-4.1").unwrap();
    assert!(lookup_route(provider, model, false).is_ok());
}

#[test]
fn oauth_lookup_requires_a_stored_sign_in_not_an_api_key() {
    let dir = tempfile::tempdir().unwrap();
    let store = CredentialStore::at(dir.path().join("credentials.json"));
    assert!(lookup_oauth_store(store.clone()).is_err());
    store.set("openai", "fixture-api-key").unwrap();
    assert!(lookup_oauth_store(store).is_err());
}

#[tokio::test]
#[ignore = "opt-in live matrix; sends synthetic fixtures to configured model providers"]
async fn live_lookup_matrix() {
    live_allowed(
        std::env::var("KEEL_EVALS_LIVE").as_deref() == Ok("1"),
        std::env::var_os("CI").is_some(),
    )
    .expect("live lookup requires explicit opt-in outside CI");
    let matrix = std::env::var("KEEL_LOOKUP_MATRIX")
        .expect("set KEEL_LOOKUP_MATRIX=provider/model@effort,...");
    let entries: Vec<_> = matrix.split(',').map(str::trim).collect();
    assert!(
        (1..=6).contains(&entries.len()),
        "supply at most six matrix entries"
    );
    let repeats = std::env::var("KEEL_LOOKUP_REPEATS").map_or(1, |value| {
        value.parse::<usize>().expect("repeats must be an integer")
    });
    assert!(
        (1..=3).contains(&repeats),
        "repeat count must be 1 through 3"
    );
    let openai_oauth = std::env::var("KEEL_LOOKUP_OPENAI_OAUTH").as_deref() == Ok("1");
    let filter_ab = std::env::var("KEEL_LOOKUP_FILTER_AB").as_deref() == Ok("1");
    let holdout_ab = std::env::var("KEEL_LOOKUP_HOLDOUT_AB").as_deref() == Ok("1");
    let depth_ab = std::env::var("KEEL_LOOKUP_DEPTH_AB").as_deref() == Ok("1");
    let delegation_ab = std::env::var("KEEL_LOOKUP_DELEGATION_AB").as_deref() == Ok("1");
    let parallel_ab = std::env::var("KEEL_LOOKUP_PARALLEL_AB").as_deref() == Ok("1");
    assert!(
        [filter_ab, holdout_ab, depth_ab, delegation_ab, parallel_ab]
            .into_iter()
            .filter(|&active| active)
            .count()
            <= 1,
        "select only one A/B track"
    );
    let tasks: Vec<_> = if depth_ab {
        DEPTH_TASKS.to_vec()
    } else if holdout_ab {
        FILTER_HOLDOUT_TASKS.iter().collect()
    } else {
        LOOKUP_TASKS
            .iter()
            .filter(|task| !filter_ab || task.is_filter_resolution())
            .collect()
    };
    let catalog = lookup_catalog(openai_oauth);
    // Validate the entire matrix before making any provider requests.
    let configs: Vec<_> = entries
        .iter()
        .map(|entry| {
            let (name, effort) = entry
                .rsplit_once('@')
                .expect("expected provider/model@effort");
            let (provider, model) = name.split_once('/').expect("expected provider/model");
            let (provider, model) = catalog
                .find(provider, model)
                .expect("unknown provider/model");
            let fixed = if effort == "default" {
                None
            } else {
                let parsed = ReasoningEffort::parse(effort).expect("unknown effort");
                assert!(
                    model.effective_reasoning_levels().contains(&parsed),
                    "unsupported effort for {name}"
                );
                Some(parsed)
            };
            let route = lookup_route(provider, model, openai_oauth).expect("catalog route");
            (name, effort, fixed, route)
        })
        .collect();
    let oauth = openai_oauth.then(|| {
        let path = std::env::var_os(CREDENTIALS_ENV)
            .filter(|path| !path.is_empty())
            .expect("set KEEL_CREDENTIALS to Keel's existing credentials.json");
        lookup_oauth_store(CredentialStore::at(path)).expect("OpenAI OAuth sign-in")
    });
    let mut failed = 0;
    for (name, effort, fixed, route) in configs {
        for repeat in 1..=repeats {
            if delegation_ab || parallel_ab {
                let tasks = if parallel_ab {
                    &DELEGATION_TASKS[1..]
                } else {
                    DELEGATION_TASKS
                };
                for (index, task) in tasks.iter().enumerate() {
                    let arms = if (repeat + index) % 2 == 1 {
                        [false, true]
                    } else {
                        [true, false]
                    };
                    for delegated in arms {
                        let client = match &oauth {
                            Some(resolver) => Client::with_resolver(resolver.clone()),
                            None => Client::new(),
                        }
                        .expect("lookup HTTP client");
                        let result = if parallel_ab {
                            run_parallel_delegation(route.clone(), client, fixed, delegated).await
                        } else {
                            run_delegation(task, route.clone(), client, fixed, delegated).await
                        }
                        .expect("delegation fixture starts");
                        failed += usize::from(!(result.passed && result.workflow_met));
                        let variant = match (delegated, parallel_ab) {
                            (true, true) => "parallel_dispatch",
                            (true, false) => "delegated",
                            _ => "direct",
                        };
                        println!(
                            "{}",
                            json!({"model": name, "effort": effort, "repeat": repeat, "variant": variant, "delegation": result})
                        );
                    }
                }
                continue;
            }
            for (index, &task) in tasks.iter().enumerate() {
                let variants: &[bool] = if !filter_ab && !holdout_ab && !depth_ab {
                    &[false]
                } else if (repeat + index) % 2 == 1 {
                    &[false, true]
                } else {
                    &[true, false]
                };
                for &verify in variants {
                    let client = match &oauth {
                        Some(resolver) => Client::with_resolver(resolver.clone()),
                        None => Client::new(),
                    }
                    .expect("lookup HTTP client");
                    let result = if depth_ab {
                        run_depth_lookup(task, route.clone(), client, fixed, verify).await
                    } else {
                        run_lookup_with_filter_verification(
                            task,
                            route.clone(),
                            client,
                            fixed,
                            verify,
                        )
                        .await
                    }
                    .expect("lookup fixture starts");
                    failed += usize::from(!result.passed);
                    let variant = match (depth_ab, verify) {
                        (_, false) => "baseline",
                        (true, true) => "match_depth",
                        (false, true) => "verify_filter",
                    };
                    println!(
                        "{}",
                        json!({"model": name, "effort": effort, "repeat": repeat, "variant": variant, "lookup": result})
                    );
                }
            }
        }
    }
    assert_eq!(failed, 0, "see per-trial JSON for failed cases");
}
