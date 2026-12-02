use std::sync::Arc;
use std::time::Duration;

use keel_evals::live::live_allowed;
use keel_evals::lookup::{LOOKUP_TASKS, MAX_LOOKUP_REQUESTS, run_lookup};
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

const UNNUMBER: &str = r#"
function body(r) {
  if (r.is_error) throw new Error(r.text);
  return r.text.replace(/^\s*\d+→/gm, "");
}
"#;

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
            for task in LOOKUP_TASKS {
                let client = match &oauth {
                    Some(resolver) => Client::with_resolver(resolver.clone()),
                    None => Client::new(),
                }
                .expect("lookup HTTP client");
                let result = run_lookup(task, route.clone(), client, fixed)
                    .await
                    .expect("lookup fixture starts");
                failed += usize::from(!result.passed);
                println!(
                    "{}",
                    json!({"model": name, "effort": effort, "repeat": repeat, "lookup": result})
                );
            }
        }
    }
    assert_eq!(failed, 0, "see per-trial JSON for failed cases");
}
