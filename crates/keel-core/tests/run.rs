use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use keel_core::{
    CompactionReason, Harness, RunEvent, RunStop, SUMMARY_PREFIX, Session, SessionLog, SessionMeta,
    TestOutcome, TimingPhase, TimingProbe, TimingSample, ToolMode, VERIFY_PROMPT_PREFIX,
};
use keel_llm_protocol::anthropic_messages::AnthropicMessages;
use keel_llm_protocol::openai_chat::OpenAiChat;
use keel_llm_protocol::openai_responses::OpenAiResponses;
use keel_llm_route::{Auth, Client, EnvResolver, Framing, RetryPolicy, Route};
use keel_llm_types::{
    CacheBreakpoint, CacheObject, CachePolicy, Compat, Content, ProtocolId, ToolCallId, ToolSpec,
};
use keel_testkit::{Chunk, FauxProvider, Turn};
use keel_tools::{
    ImageAttachment, PermissionGate, Tool, ToolContext, ToolFuture, ToolOutcome, ToolRegistry,
    Workspace, tool_spec,
};
use serde_json::{Value, json};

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
        context_window: 0,
        max_output_tokens: 0,
    }
}

fn anthropic_route(endpoint: String) -> Route {
    Route {
        provider: "test".into(),
        model: "claude-test".into(),
        endpoint,
        protocol: Arc::new(AnthropicMessages::new(Compat::for_protocol(
            ProtocolId::AnthropicMessages,
        ))),
        auth: Auth::None,
        framing: Framing::Sse,
        headers: Vec::new(),
        context_window: 0,
        max_output_tokens: 0,
    }
}

fn anthropic_answer_turn(text: &str) -> Turn {
    let text = serde_json::to_string(text).unwrap();
    Turn::sse(vec![Chunk::text(format!(
        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-test\",\"stop_reason\":null,\"usage\":{{\"input_tokens\":10,\"output_tokens\":0}}}}}}\n\n\
         event: content_block_start\ndata: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"text\",\"text\":\"\"}}}}\n\n\
         event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":{text}}}}}\n\n\
         event: content_block_stop\ndata: {{\"type\":\"content_block_stop\",\"index\":0}}\n\n\
         event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"input_tokens\":10,\"output_tokens\":5}}}}\n\n\
         event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
    ))])
}

fn tool_turn(id: &str, name: &str, arguments: &str) -> Turn {
    let arguments = serde_json::to_string(arguments).unwrap();
    Turn::sse(vec![
        Chunk::text(format!(
            "data: {{\"model\":\"gpt-4.1\",\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"{id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{arguments}}}}}]}},\"finish_reason\":null}}]}}\n\n"
        )),
        Chunk::text(
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        ),
        Chunk::text("data: [DONE]\n\n"),
    ])
}

fn tool_turn_many(calls: &[(&str, &str, &str)]) -> Turn {
    let calls = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, arguments))| {
            let arguments = serde_json::to_string(arguments).unwrap();
            format!(
                "{{\"index\":{index},\"id\":\"{id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{arguments}}}}}"
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    Turn::sse(vec![
        Chunk::text(format!(
            "data: {{\"model\":\"gpt-4.1\",\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{calls}]}},\"finish_reason\":null}}]}}\n\n"
        )),
        Chunk::text(
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        ),
        Chunk::text("data: [DONE]\n\n"),
    ])
}

#[tokio::test]
async fn provider_cut_preserves_partial_text_without_dispatching_tools() {
    use keel_llm_types::StopReason;

    for (reason, want, detail) in [
        ("length", StopReason::MaxTokens, "length limit"),
        ("content_filter", StopReason::ContentFilter, "filtered"),
    ] {
        let delta = json!({
            "model": "gpt-4.1",
            "choices": [{"index": 0, "delta": {
                "content": "Partial fixture evidence.",
                "tool_calls": [{
                    "index": 0, "id": "fixture_read", "type": "function",
                    "function": {"name": "echo", "arguments": "{}"}
                }]
            }, "finish_reason": null}]
        });
        let end = json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}]});
        let provider = FauxProvider::start(vec![Turn::sse([Chunk::text(format!(
            "data: {delta}\n\ndata: {end}\n\ndata: [DONE]\n\n"
        ))])])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let mut registry = ToolRegistry::new();
        registry.register(EchoTool);
        let mut harness = build(
            provider.url().to_owned(),
            registry,
            PermissionGate::AllowAll,
            dir.path(),
        );
        let mut dispatched = false;
        let outcome = harness
            .run("Provide fixture evidence.", |event| {
                dispatched |= matches!(event, RunEvent::ToolStarted { .. });
            })
            .await
            .unwrap();
        assert!(!dispatched);
        assert_eq!(provider.requests().await.len(), 1);
        assert_eq!(outcome.stop, RunStop::Failed);
        assert_eq!(outcome.text(), "Partial fixture evidence.");
        assert!(outcome.stop_detail.as_deref().unwrap().contains(detail));
        assert_eq!(outcome.last.unwrap().stop, Some(want));
    }
}

fn answer_turn(text: &str) -> Turn {
    let text = serde_json::to_string(text).unwrap();
    Turn::sse(vec![
        Chunk::text(format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{text}}},\"finish_reason\":\"stop\"}}]}}\n\n"
        )),
        Chunk::text("data: [DONE]\n\n"),
    ])
}

fn tool_turn_with_usage(
    id: &str,
    name: &str,
    arguments: &str,
    input_tokens: u64,
    output_tokens: u64,
) -> Turn {
    let arguments = serde_json::to_string(arguments).unwrap();
    Turn::sse(vec![
        Chunk::text(format!(
            "data: {{\"model\":\"gpt-4.1\",\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"{id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{arguments}}}}}]}},\"finish_reason\":null}}]}}\n\n"
        )),
        Chunk::text(
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        ),
        Chunk::text(format!(
            "data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":{input_tokens},\"completion_tokens\":{output_tokens},\"total_tokens\":{}}}}}\n\n",
            input_tokens + output_tokens
        )),
        Chunk::text("data: [DONE]\n\n"),
    ])
}

fn answer_turn_with_usage(text: &str, input: u64, output: u64) -> Turn {
    let text = serde_json::to_string(text).unwrap();
    Turn::sse(vec![
        Chunk::text(format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{text}}},\"finish_reason\":null}}]}}\n\n"
        )),
        Chunk::text(format!(
            "data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":{input},\"completion_tokens\":{output},\"total_tokens\":{}}}}}\n\n",
            input + output
        )),
        Chunk::text(
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        ),
        Chunk::text("data: [DONE]\n\n"),
    ])
}

fn build(
    endpoint: String,
    registry: ToolRegistry,
    permissions: PermissionGate,
    workspace: &Path,
) -> Harness {
    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session = Session::new(route(endpoint), client);
    Harness::new(
        session,
        Arc::new(registry),
        Workspace::open(workspace).unwrap(),
    )
    .with_permissions(permissions)
}

fn result_rows(harness: &Harness) -> Vec<(String, String, bool)> {
    harness
        .session()
        .history()
        .iter()
        .find(|message| message.tool_results().next().is_some())
        .expect("the run recorded a tool result message")
        .tool_results()
        .map(|(id, output, is_error)| (id.as_str().to_owned(), output.to_owned(), is_error))
        .collect()
}

struct EchoTool;

impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn spec(&self) -> ToolSpec {
        tool_spec(
            "echo",
            "echo the value",
            serde_json::json!({"type": "object"}),
        )
    }

    fn execute<'a>(&'a self, arguments: Value, _context: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            ToolOutcome::ok(format!(
                "echo:{}",
                arguments.get("value").and_then(Value::as_str).unwrap_or("")
            ))
        })
    }
}

async fn next_timing(rx: &mut tokio::sync::mpsc::UnboundedReceiver<TimingSample>) -> TimingSample {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timing marker arrived")
        .expect("timing probe is still open")
}

#[tokio::test]
async fn timing_probe_separates_tool_commit_headers_and_delayed_text() {
    use TimingPhase::*;

    let (body, send_body) = Chunk::gated(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"body-canary\"},\"finish_reason\":\"stop\"}]}\n\n",
    );
    let (second, send_headers) =
        Turn::sse(vec![body, Chunk::text("data: [DONE]\n\n")]).with_gated_headers();
    let provider = FauxProvider::start(vec![
        tool_turn("read-fixture", "echo", r#"{"value":"tool-canary"}"#),
        second,
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(EchoTool);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let probe = TimingProbe::new(move |sample| {
        let _ = tx.send(sample);
    });
    let session = Session::new(
        route(provider.url().to_owned()),
        Client::with_resolver(Arc::new(EnvResolver)).unwrap(),
    )
    .with_timing_probe(probe);
    let mut harness = Harness::new(
        session,
        Arc::new(registry),
        Workspace::open(dir.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll);
    let task = tokio::spawn(async move { harness.run("prompt-canary", |_| {}).await });

    let mut observed = Vec::new();
    for (request, phase) in [
        (Some(1), RequestPreparing),
        (Some(1), RequestPrepared),
        (Some(1), HttpSend),
        (Some(1), HttpHeaders),
        (Some(1), FirstMeaningfulEvent),
        (Some(1), ProviderTerminal),
        (Some(1), RequestFinished),
        (None, ToolBatchReady),
        (None, ToolResultsCommitted),
        (Some(2), RequestPreparing),
        (Some(2), RequestPrepared),
        (Some(2), HttpSend),
    ] {
        let sample = next_timing(&mut rx).await;
        assert_eq!((sample.request, sample.phase), (request, phase));
        observed.push(sample);
    }
    tokio::time::timeout(Duration::from_secs(5), provider.wait_for_requests(2))
        .await
        .expect("server recorded the second request");
    assert!(rx.try_recv().is_err(), "headers are still held");
    send_headers.send(()).unwrap();
    let headers = next_timing(&mut rx).await;
    assert_eq!((headers.request, headers.phase), (Some(2), HttpHeaders));
    observed.push(headers);
    assert!(rx.try_recv().is_err(), "body is still held");
    send_body.send(()).unwrap();
    for phase in [
        FirstMeaningfulEvent,
        FirstText,
        ProviderTerminal,
        RequestFinished,
    ] {
        let sample = next_timing(&mut rx).await;
        assert_eq!((sample.request, sample.phase), (Some(2), phase));
        observed.push(sample);
    }
    let outcome = task.await.unwrap().unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(outcome.text(), "body-canary");
    assert!(observed.windows(2).all(|w| w[0].elapsed <= w[1].elapsed));
    let diagnostics = format!("{observed:?}");
    for canary in [
        "prompt-canary",
        "tool-canary",
        "body-canary",
        dir.path().to_str().unwrap(),
    ] {
        assert!(!diagnostics.contains(canary));
    }
}

#[tokio::test]
async fn timing_probe_does_not_claim_response_or_provider_terminal_on_stop() {
    use TimingPhase::*;

    let (held, _send_headers) = answer_turn("not delivered").with_gated_headers();
    let provider = FauxProvider::start(vec![held]).await;
    let dir = tempfile::tempdir().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let session = Session::new(
        route(provider.url().to_owned()),
        Client::with_resolver(Arc::new(EnvResolver)).unwrap(),
    )
    .with_timing_probe(TimingProbe::new(move |sample| {
        let _ = tx.send(sample);
    }));
    let mut harness = Harness::new(
        session,
        Arc::new(ToolRegistry::new()),
        Workspace::open(dir.path()).unwrap(),
    );
    let cancel = harness.cancellation_token();
    let task = tokio::spawn(async move { harness.run("Hold for cancellation", |_| {}).await });
    for phase in [RequestPreparing, RequestPrepared, HttpSend] {
        let sample = next_timing(&mut rx).await;
        assert_eq!((sample.request, sample.phase), (Some(1), phase));
    }
    tokio::time::timeout(Duration::from_secs(5), provider.wait_for_requests(1))
        .await
        .expect("server received the request before Stop");
    cancel.cancel();
    let ended = next_timing(&mut rx).await;
    assert_eq!((ended.request, ended.phase), (Some(1), RequestFinished));
    assert_eq!(task.await.unwrap().unwrap().stop, RunStop::Cancelled);
    assert!(rx.try_recv().is_err());
}

struct ScriptedBash {
    outputs: Mutex<VecDeque<(String, bool)>>,
}

impl ScriptedBash {
    fn new(outputs: impl IntoIterator<Item = (&'static str, bool)>) -> Self {
        Self {
            outputs: Mutex::new(
                outputs
                    .into_iter()
                    .map(|(text, error)| (text.to_owned(), error))
                    .collect(),
            ),
        }
    }
}

impl Tool for ScriptedBash {
    fn name(&self) -> &str {
        "bash"
    }

    fn spec(&self) -> ToolSpec {
        tool_spec(
            "bash",
            "a scripted test runner",
            serde_json::json!({"type": "object"}),
        )
    }

    fn execute<'a>(&'a self, _arguments: Value, _context: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            let (text, is_error) = self
                .outputs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front()
                .expect("a scripted test output");
            ToolOutcome {
                text,
                is_error,
                ..ToolOutcome::default()
            }
        })
    }
}

struct SlowTool;

impl Tool for SlowTool {
    fn name(&self) -> &str {
        "slow"
    }

    fn spec(&self) -> ToolSpec {
        tool_spec("slow", "sleep", serde_json::json!({"type": "object"}))
    }

    fn read_only(&self) -> bool {
        true
    }

    fn execute<'a>(&'a self, _arguments: Value, _context: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            ToolOutcome::ok("late")
        })
    }
}

struct TimedTool {
    name: &'static str,
    delay: Duration,
    parallel: bool,
}

impl Tool for TimedTool {
    fn name(&self) -> &str {
        self.name
    }

    fn spec(&self) -> ToolSpec {
        tool_spec(
            self.name,
            "echo after a delay",
            serde_json::json!({"type": "object"}),
        )
    }

    fn parallel_safe(&self) -> bool {
        self.parallel
    }

    fn read_only(&self) -> bool {
        true
    }

    fn execute<'a>(&'a self, arguments: Value, _context: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            tokio::time::sleep(self.delay).await;
            ToolOutcome::ok(format!(
                "{}:{}",
                self.name,
                arguments.get("value").and_then(Value::as_str).unwrap_or("")
            ))
        })
    }
}

struct CountingTool {
    name: &'static str,
    delay: Duration,
    parallel: bool,
    active: Arc<AtomicUsize>,
    max_active: Arc<AtomicUsize>,
}

impl Tool for CountingTool {
    fn name(&self) -> &str {
        self.name
    }

    fn spec(&self) -> ToolSpec {
        tool_spec(
            self.name,
            "echo after counting its overlap",
            serde_json::json!({"type": "object"}),
        )
    }

    fn parallel_safe(&self) -> bool {
        self.parallel
    }

    fn execute<'a>(&'a self, arguments: Value, _context: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            ToolOutcome::ok(format!(
                "{}:{}",
                self.name,
                arguments.get("value").and_then(Value::as_str).unwrap_or("")
            ))
        })
    }
}

struct BarrierTool {
    name: &'static str,
    barrier: Arc<tokio::sync::Barrier>,
}

impl Tool for BarrierTool {
    fn name(&self) -> &str {
        self.name
    }

    fn spec(&self) -> ToolSpec {
        tool_spec(
            self.name,
            "wait for its sibling",
            serde_json::json!({"type": "object"}),
        )
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn execute<'a>(&'a self, arguments: Value, _context: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            self.barrier.wait().await;
            ToolOutcome::ok(format!(
                "{}:{}",
                self.name,
                arguments.get("value").and_then(Value::as_str).unwrap_or("")
            ))
        })
    }
}

struct PanicTool;

impl Tool for PanicTool {
    fn name(&self) -> &str {
        "panic"
    }

    fn spec(&self) -> ToolSpec {
        tool_spec(
            "panic",
            "must not run",
            serde_json::json!({"type": "object"}),
        )
    }

    fn execute<'a>(&'a self, _arguments: Value, _context: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move { panic!("a denied tool was executed") })
    }
}

#[tokio::test]
async fn executes_a_tool_and_replays_its_output() {
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "echo", r#"{"value":"hi"}"#),
        answer_turn("done"),
    ])
    .await;

    let directory = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(EchoTool);
    let mut harness = build(
        provider.url().to_owned(),
        registry,
        PermissionGate::AllowAll,
        directory.path(),
    );

    let mut started = Vec::new();
    let outcome = harness
        .run("go", |event| {
            if let RunEvent::ToolStarted { name, .. } = event {
                started.push(name.to_owned());
            }
        })
        .await
        .unwrap();

    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(outcome.turns, 2);
    assert_eq!(outcome.text(), "done");
    assert_eq!(started, vec!["echo"]);

    let requests = provider.requests().await;
    assert!(
        requests[0].json()["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["function"]["name"] == "echo")),
        "the first request advertises the registry's tools"
    );
    let body = requests[1].json();
    let tool_message = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("a tool result was replayed");
    assert_eq!(tool_message["tool_call_id"], "call_1");
    assert_eq!(tool_message["content"], "echo:hi");
}

fn script_turn(code: &str) -> Turn {
    tool_turn("call_script", "script", &json!({"code": code}).to_string())
}

#[tokio::test]
async fn code_mode_uses_native_results_on_responses_and_anthropic() {
    fn sse(events: Vec<Value>) -> Turn {
        Turn::sse(
            events
                .into_iter()
                .map(|event| {
                    Chunk::text(format!(
                        "event: {}\ndata: {event}\n\n",
                        event["type"].as_str().unwrap()
                    ))
                })
                .collect::<Vec<_>>(),
        )
    }
    let args = json!({"code": r#"const r = tool("read", { path: "fixture.txt" }); r.is_error ? "bad" : "read it""#});
    let responses = vec![
        sse(vec![
            json!({"type":"response.output_item.done","item":{"id":"fc_1","call_id":"call_script",
                "type":"function_call","name":"script","arguments":args.to_string()}}),
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ]),
        sse(vec![
            json!({"type":"response.completed","response":{"status":"completed"}}),
        ]),
    ];
    let anthropic = vec![
        sse(vec![
            json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant",
                "content":[],"model":"claude-test","stop_reason":null}}),
            json!({"type":"content_block_start","index":0,
                "content_block":{"type":"tool_use","id":"toolu_script","name":"script","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta",
                "partial_json":args.to_string()}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            json!({"type":"message_stop"}),
        ]),
        anthropic_answer_turn("done"),
    ];
    for (is_anthropic, turns) in [(false, responses), (true, anthropic)] {
        let provider = FauxProvider::start(turns).await;
        let route = if is_anthropic {
            anthropic_route(provider.url().to_owned())
        } else {
            let mut route = route(provider.url().to_owned());
            route.protocol = Arc::new(OpenAiResponses::new(Compat::for_protocol(
                ProtocolId::OpenAiResponses,
            )));
            route
        };
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("fixture.txt"), "INTERMEDIATE_ONLY").unwrap();
        let mut harness = Harness::new(
            Session::new(route, Client::new().unwrap()),
            Arc::new(keel_tools::builtin::registry()),
            Workspace::open(directory.path()).unwrap(),
        )
        .with_permissions(PermissionGate::AllowAll)
        .with_tool_mode(ToolMode::CodeV1);
        let mut saw_read = false;
        let result = harness
            .run("inspect", |event| {
                if let RunEvent::ToolFinished {
                    name: "read",
                    output,
                    ..
                } = event
                {
                    saw_read = true;
                    assert!(output.is_empty());
                }
            })
            .await
            .unwrap();
        assert!(saw_read);
        assert_eq!(result.stop, RunStop::EndTurn);
        let requests = provider.requests().await;
        let body = requests[1].json().to_string();
        assert!(
            body.contains(if is_anthropic {
                "\"type\":\"tool_result\""
            } else {
                "\"type\":\"function_call_output\""
            }),
            "{body}"
        );
        assert!(body.contains("read it"), "{body}");
        assert!(!body.contains("INTERMEDIATE_ONLY") && !body.contains("/script/"));
    }
}

#[tokio::test]
async fn code_mode_composes_real_tools_and_only_replays_the_script_result() {
    let provider = FauxProvider::start(vec![
        script_turn(
            r#"
            const names = tool("glob", { pattern: "*.txt" });
            const rows = batch([
                { name: "read", args: { path: names.text.trim() } },
                { name: "read", args: { path: "absent" } },
            ]);
            const wrote = tools.write({ path: "out.txt", content: "updated\n" });
            if (names.is_error) return names.text;
            if (rows[0].is_error) return rows[0].text;
            if (wrote.is_error) return wrote.text;
            console.log("summary-line");
            return rows[0].text.includes("PRIVATE_FIXTURE") && rows[1].is_error
                ? "found the marker"
                : "wrong";
        "#,
        ),
        answer_turn("done"),
    ])
    .await;
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join("a.txt"),
        "PRIVATE_FIXTURE\nINTERMEDIATE_ONLY\n",
    )
    .unwrap();
    let meta = SessionMeta::new("script-test", "test", "gpt-4.1", "openai-chat")
        .tool_mode(ToolMode::CodeV1);
    let log = Arc::new(SessionLog::create(directory.path(), &meta).unwrap());
    let session = Session::new(route(provider.url().to_owned()), Client::new().unwrap())
        .with_sink(log.clone());
    let mut harness = Harness::new(
        session,
        Arc::new(keel_tools::builtin::registry()),
        Workspace::open(directory.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_tool_mode(ToolMode::CodeV1)
    .with_script_output_events();
    let mut children = Vec::new();
    let result = harness
        .run("inspect", |event| {
            if let RunEvent::ToolFinished {
                call_id,
                name,
                output,
                is_error,
                ..
            } = event
                && call_id.starts_with("call_script/script/")
            {
                if name == "read" {
                    assert!(!output.is_empty());
                    if !is_error {
                        assert!(output.contains("INTERMEDIATE_ONLY"));
                    }
                }
                children.push(name.to_owned());
            }
        })
        .await
        .unwrap();
    assert_eq!(result.stop, RunStop::EndTurn);
    assert_eq!(children, ["glob", "read", "read", "write"]);
    assert_eq!(
        std::fs::read_to_string(directory.path().join("out.txt")).unwrap(),
        "updated\n"
    );
    let requests = provider.requests().await;
    let initial = requests[0].json();
    let names: Vec<_> = initial["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["view_image", "script"]);
    let final_request = requests[1].json();
    let result = final_request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|msg| msg["tool_call_id"] == "call_script")
        .unwrap();
    assert_eq!(result["content"], "summary-line\nfound the marker");
    assert!(!final_request.to_string().contains("call_script/script/"));
    assert!(!final_request.to_string().contains("INTERMEDIATE_ONLY"));
    let log_text = std::fs::read_to_string(log.path()).unwrap();
    assert!(!log_text.contains("INTERMEDIATE_ONLY"));
    let records: Vec<Value> = log_text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|row: &Value| row["type"] == "script_tool")
        .collect();
    assert_eq!(records.len(), 4);
    assert_eq!(records[2]["record"]["parent_call_id"], "call_script");
    assert_eq!(records[2]["record"]["is_error"], true);
    assert_eq!(records[3]["record"]["files"], json!(["out.txt"]));
    assert!(
        records
            .iter()
            .all(|r| !r.to_string().contains("PRIVATE_FIXTURE"))
    );
    let (loaded, history) = keel_core::store::read(log.path()).unwrap();
    assert_eq!(loaded.tool_mode, Some(ToolMode::CodeV1));
    assert!(
        !serde_json::to_string(&history)
            .unwrap()
            .contains("call_script/script/")
    );
}

#[tokio::test]
async fn code_mode_enforces_scope_and_checks_permissions_per_child() {
    let provider = FauxProvider::start(vec![
        tool_turn_many(&[
            ("forged_read", "read", r#"{"path":"file.txt"}"#),
            (
                "forged_write",
                "write",
                r#"{"path":"unexpected","content":"no"}"#,
            ),
        ]),
        script_turn(
            r#"
            const hidden = tool("glob", { pattern: "*" });
            const write = tool("write", { path: "unexpected", content: "no" });
            const denied = tool("read", { path: "file.txt" });
            const allowed = tool("read", { path: "file.txt" });
            hidden.is_error
                && write.is_error
                && write.text.includes("plan mode")
                && denied.text.includes("permission denied")
                && !allowed.is_error
                ? "policy worked"
                : "wrong"
        "#,
        ),
        answer_turn("done"),
    ])
    .await;
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("file.txt"), "readable").unwrap();
    let (permission, mut rx) = PermissionGate::ask();
    let host = tokio::spawn(async move {
        let request = rx.recv().await.unwrap();
        assert_eq!(request.tool, "read");
        assert_eq!(request.arguments["path"], "file.txt");
        request.respond(keel_tools::PermissionDecision::deny("fixture denial"));
        let request = rx.recv().await.unwrap();
        assert_eq!(request.tool, "read");
        request.respond(keel_tools::PermissionDecision::Allow);
        assert!(rx.try_recv().is_err());
    });
    let registry = keel_tools::builtin::registry();
    let specs = registry
        .specs()
        .into_iter()
        .filter(|spec| spec.name == "read" || spec.name == "write")
        .collect();
    let session =
        Session::new(route(provider.url().to_owned()), Client::new().unwrap()).with_tools(specs);
    let mut harness = Harness::new(
        session,
        Arc::new(registry),
        Workspace::open(directory.path()).unwrap(),
    )
    .with_permissions(permission)
    .with_plan_mode(true)
    .with_tool_mode(ToolMode::CodeV1);
    assert_eq!(
        harness.run("inspect", |_| {}).await.unwrap().stop,
        RunStop::EndTurn
    );
    host.await.unwrap();
    assert!(!directory.path().join("unexpected").exists());
    let requests = provider.requests().await;
    let rejected = requests[1].json().to_string();
    assert!(rejected.contains("only available inside script"));
    assert!(rejected.contains("not available in the current tool scope"));
    assert!(requests[2].json().to_string().contains("policy worked"));
}

#[tokio::test]
async fn code_mode_bounds_loops_and_child_calls_and_returns_errors() {
    let provider = FauxProvider::start(vec![
        script_turn(r#"try { while (true) {} } catch (e) {} "unreachable""#),
        script_turn(
            r#"for (let i = 0; i < 25; i++) { tool("read", { path: "missing" }); } "unreachable""#,
        ),
        script_turn(r#"eval("1 + 1"); "unreachable""#),
        answer_turn("done"),
    ])
    .await;
    let directory = tempfile::tempdir().unwrap();
    let mut harness = build(
        provider.url().to_owned(),
        keel_tools::builtin::registry(),
        PermissionGate::AllowAll,
        directory.path(),
    )
    .with_tool_mode(ToolMode::CodeV1);
    let mut outcomes = Vec::new();
    let mut reads = 0;
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        harness.run("inspect", |event| match event {
            RunEvent::ToolFinished {
                name: "script",
                is_error,
                output,
                ..
            } => {
                assert!(is_error);
                outcomes.push(output.to_owned());
            }
            RunEvent::ToolStarted { name: "read", .. } => reads += 1,
            _ => {}
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.stop, RunStop::EndTurn);
    assert!(
        outcomes[0].to_ascii_lowercase().contains("loop"),
        "{outcomes:?}"
    );
    assert!(outcomes[1].contains("24-child-call limit"), "{outcomes:?}");
    assert!(
        outcomes[2].contains("after 0 child call(s)"),
        "{outcomes:?}"
    );
    assert_eq!(reads, 24);
}

#[tokio::test]
async fn code_mode_cancellation_closes_the_script_turn() {
    let provider = FauxProvider::start(vec![script_turn(
        r#"const first = tool("read", { path: "a" }); tool("read", { path: "b" }).text"#,
    )])
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (permission, mut rx) = PermissionGate::ask();
    let cancel = tokio_util::sync::CancellationToken::new();
    let host_cancel = cancel.clone();
    let main = tokio::spawn(async move {
        let first = rx.recv().await.unwrap();
        assert_eq!(first.arguments["path"], "a");
        host_cancel.cancel();
        assert!(rx.try_recv().is_err());
    });
    let mut harness = build(
        provider.url().to_owned(),
        keel_tools::builtin::registry(),
        permission,
        directory.path(),
    )
    .with_cancellation(cancel)
    .with_tool_mode(ToolMode::CodeV1);
    let result = tokio::time::timeout(Duration::from_secs(5), harness.run("inspect", |_| {}))
        .await
        .unwrap()
        .unwrap();
    main.await.unwrap();
    assert_eq!(result.stop, RunStop::Cancelled);
    assert_eq!(provider.requests().await.len(), 1);
    let result = harness
        .session()
        .history
        .iter()
        .flat_map(|m| m.tool_results())
        .next()
        .unwrap();
    assert_eq!(result.0.as_str(), "call_script");
    assert!(result.2 && result.1.contains("cancelled"));
}

#[cfg(unix)]
#[tokio::test]
async fn code_mode_tracks_mutations_tests_and_compaction_facts_across_resume() {
    use std::os::unix::fs::PermissionsExt;

    let provider = FauxProvider::start(vec![
        script_turn(
            r#"
            tools.write({ path: "src.txt", content: "v1\n" });
            tools.apply_patch({
                patch: "--- /dev/null\n+++ b/patched.txt\n@@ -0,0 +1 @@\n+hello\n"
            });
            const t = tools.bash({ command: "./test.py" });
            return t.ok ? "verified" : t.text;
        "#,
        ),
        answer_turn_with_usage(
            "Changed src.txt and patched.txt; ran ./test.py; nothing unverified.",
            9_000,
            100,
        ),
        answer_turn_with_usage("handoff: updated src.txt and patched.txt", 120, 30),
        answer_turn_with_usage("resumed turn done", 500, 20),
    ])
    .await;

    let directory = tempfile::tempdir().unwrap();
    let test_script = directory.path().join("test.py");
    std::fs::write(&test_script, "#!/bin/sh\necho '1 passed'\nexit 0\n").unwrap();
    std::fs::set_permissions(&test_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let meta = SessionMeta::new("script-facts", "test", "gpt-4.1", "openai-chat")
        .tool_mode(ToolMode::CodeV1);
    let log = Arc::new(SessionLog::create(directory.path(), &meta).unwrap());
    let mut r = route(provider.url().to_owned());
    r.context_window = 10_000;
    r.max_output_tokens = 1_000;
    let session = Session::new(r, Client::new().unwrap()).with_sink(log.clone());
    let mut harness = Harness::new(
        session,
        Arc::new(keel_tools::builtin::registry()),
        Workspace::open(directory.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_tool_mode(ToolMode::CodeV1)
    .with_test_loop()
    .with_budget(keel_core::BudgetConfig {
        expect_tests: true,
        ..keel_core::BudgetConfig::benchmark()
    });

    let outcome = harness.run("implement and test", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(outcome.progress.run.mutations, 2);
    assert_eq!(outcome.progress.run.test_runs, 1);

    // Reopen the session from disk before compaction and verify script facts
    // survive restore + threshold compaction into WorkingMemory!
    let (reopened_log, _, messages, working_memory) =
        SessionLog::open_with_state(directory.path(), "script-facts").unwrap();
    let reopened_log = Arc::new(reopened_log);
    let mut r2 = route(provider.url().to_owned());
    r2.context_window = 10_000;
    r2.max_output_tokens = 1_000;
    let mut resumed_session =
        Session::new(r2, Client::new().unwrap()).with_sink(reopened_log.clone());
    resumed_session.history = messages;
    if let Some(memory) = working_memory {
        resumed_session.restore_working_memory(memory);
    }
    resumed_session.restore_script_facts(reopened_log.pending_script_facts().clone());

    let mut resumed_harness = Harness::new(
        resumed_session,
        Arc::new(keel_tools::builtin::registry()),
        Workspace::open(directory.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_tool_mode(ToolMode::CodeV1);

    let mut saw_memory = None;
    let outcome = resumed_harness
        .run("follow up", |event| {
            if let RunEvent::Compacted { memory, .. } = event {
                saw_memory = Some(memory);
            }
        })
        .await
        .unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);
    let memory = saw_memory.expect("threshold compaction ran on resume");
    assert!(memory.files_remembered >= 2, "{memory:?}");
    assert!(memory.commands_remembered >= 1, "{memory:?}");
    let compacted_request = provider.requests().await[3].json().to_string();
    assert!(compacted_request.contains("src.txt"), "{compacted_request}");
    assert!(
        compacted_request.contains("patched.txt"),
        "{compacted_request}"
    );
    assert!(
        compacted_request.contains("./test.py"),
        "{compacted_request}"
    );
}

#[tokio::test]
async fn code_mode_accepts_optional_labels_and_keeps_native_ui_tools() {
    struct NativeUiStub(&'static str);
    impl Tool for NativeUiStub {
        fn name(&self) -> &str {
            self.0
        }
        fn spec(&self) -> keel_llm_types::ToolSpec {
            keel_tools::tool_spec(self.0, "ui stub", json!({"type": "object"}))
        }
        fn summarize(&self, _: &Value) -> String {
            self.0.to_owned()
        }
        fn allowed_in_plan_mode(&self) -> bool {
            true
        }
        fn execute<'a>(
            &'a self,
            _: Value,
            _: &'a keel_tools::ToolContext,
        ) -> keel_tools::ToolFuture<'a> {
            Box::pin(async { keel_tools::ToolOutcome::ok(r#"{"component":"plan"}"#) })
        }
    }

    let provider = FauxProvider::start(vec![
        tool_turn_many(&[
            (
                "call_cat",
                "script_tools",
                r#"{"name":"read","label":"Checking read parameters"}"#,
            ),
            (
                "call_script",
                "script",
                r#"{"code":"tools.read({ path: 'a.txt' }).text","label":"Reading fixture file"}"#,
            ),
            ("call_ui", "keel-ui__show_plan", r#"{"title":"T"}"#),
        ]),
        answer_turn("done"),
    ])
    .await;

    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("a.txt"), "hello").unwrap();
    let mut registry = keel_tools::builtin::registry();
    registry.register(NativeUiStub("keel-ui__show_plan"));
    registry.register(NativeUiStub("mcp__demo__ping"));

    let mut harness = build(
        provider.url().to_owned(),
        registry,
        PermissionGate::AllowAll,
        directory.path(),
    )
    .with_tool_mode(ToolMode::CodeV1);

    let mut started_args = Vec::new();
    let outcome = harness
        .run("inspect", |event| {
            if let RunEvent::ToolStarted {
                name, arguments, ..
            } = event
                && matches!(name, "script" | "script_tools")
            {
                started_args.push((name.to_owned(), arguments.to_owned()));
            }
        })
        .await
        .unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(started_args.len(), 2);
    assert!(started_args[0].1.contains("Checking read parameters"));
    assert!(started_args[1].1.contains("Reading fixture file"));

    let requests = provider.requests().await;
    let first_req = requests[0].json();
    let tools: Vec<&str> = first_req["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap())
        .collect();
    assert!(tools.contains(&"keel-ui__show_plan"), "{tools:?}");
    assert!(tools.contains(&"script"), "{tools:?}");
    assert!(tools.contains(&"script_tools"), "{tools:?}");
    assert!(!tools.contains(&"read"), "{tools:?}");

    let second = requests[1].json().to_string();
    assert!(second.contains("hello"), "{second}");
    assert!(second.contains(r#"{\"component\":\"plan\"}"#), "{second}");
}

#[tokio::test]
async fn code_mode_explains_when_a_top_level_native_tool_is_called_inside_script() {
    struct NativeStub;
    impl Tool for NativeStub {
        fn name(&self) -> &str {
            "keel-ui__task_steps"
        }
        fn spec(&self) -> keel_llm_types::ToolSpec {
            keel_tools::tool_spec(
                "keel-ui__task_steps",
                "task steps",
                json!({"type": "object"}),
            )
        }
        fn summarize(&self, _: &Value) -> String {
            "task steps".to_owned()
        }
        fn execute<'a>(
            &'a self,
            _: Value,
            _: &'a keel_tools::ToolContext,
        ) -> keel_tools::ToolFuture<'a> {
            Box::pin(async { keel_tools::ToolOutcome::ok("ok") })
        }
    }

    let provider = FauxProvider::start(vec![
        script_turn(r#"tool("keel-ui__task_steps", {}).text"#),
        answer_turn("done"),
    ])
    .await;

    let directory = tempfile::tempdir().unwrap();
    let mut registry = keel_tools::builtin::registry();
    registry.register(NativeStub);

    let mut harness = build(
        provider.url().to_owned(),
        registry,
        PermissionGate::AllowAll,
        directory.path(),
    )
    .with_tool_mode(ToolMode::CodeV1)
    .with_native_tools(["keel-ui__task_steps".to_owned()]);

    let outcome = harness.run("test", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);

    let requests = provider.requests().await;
    let second_req = requests[1].json().to_string();
    assert!(
        second_req.contains(
            "`keel-ui__task_steps` is a top-level tool and cannot be called inside `script`"
        ),
        "{second_req}"
    );
}

#[tokio::test]
async fn parallel_safe_tools_run_concurrently_and_keep_call_order() {
    let provider = FauxProvider::start(vec![
        tool_turn_many(&[
            ("call_1", "first", r#"{"value":"one"}"#),
            ("call_2", "second", r#"{"value":"two"}"#),
        ]),
        answer_turn("done"),
    ])
    .await;

    let directory = tempfile::tempdir().unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut registry = ToolRegistry::new();
    registry.register(BarrierTool {
        name: "first",
        barrier: barrier.clone(),
    });
    registry.register(BarrierTool {
        name: "second",
        barrier,
    });
    let mut harness = build(
        provider.url().to_owned(),
        registry,
        PermissionGate::AllowAll,
        directory.path(),
    )
    .with_limits(keel_core::short_limits(Duration::from_secs(2)));

    let mut started = Vec::new();
    let mut finished = Vec::new();
    let outcome = harness
        .run("go", |event| match event {
            RunEvent::ToolStarted { name, .. } => started.push(name.to_owned()),
            RunEvent::ToolFinished { call_id, .. } => finished.push(call_id.to_owned()),
            _ => {}
        })
        .await
        .unwrap();

    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(started, vec!["first", "second"]);
    assert_eq!(finished, vec!["call_1", "call_2"]);

    let results = result_rows(&harness);
    assert_eq!(
        results,
        vec![
            ("call_1".to_owned(), "first:one".to_owned(), false),
            ("call_2".to_owned(), "second:two".to_owned(), false),
        ]
    );
}

#[tokio::test]
async fn parallel_results_match_a_sequential_run() {
    async fn run(parallel: bool) -> Vec<(String, String, bool)> {
        let provider = FauxProvider::start(vec![
            tool_turn_many(&[
                ("call_1", "first", r#"{"value":"one"}"#),
                ("call_2", "second", r#"{"value":"two"}"#),
            ]),
            answer_turn("done"),
        ])
        .await;
        let directory = tempfile::tempdir().unwrap();
        let mut registry = ToolRegistry::new();
        registry.register(TimedTool {
            name: "first",
            delay: Duration::from_millis(60),
            parallel,
        });
        registry.register(TimedTool {
            name: "second",
            delay: Duration::from_millis(5),
            parallel,
        });
        let mut harness = build(
            provider.url().to_owned(),
            registry,
            PermissionGate::AllowAll,
            directory.path(),
        );
        let outcome = harness.run("go", |_| {}).await.unwrap();
        assert_eq!(outcome.stop, RunStop::EndTurn);
        result_rows(&harness)
    }

    let parallel = run(true).await;
    let sequential = run(false).await;
    assert_eq!(parallel, sequential);
    assert_eq!(parallel[0].1, "first:one");
    assert_eq!(parallel[1].1, "second:two");
}

#[tokio::test]
async fn an_unsafe_call_is_a_barrier_between_safe_calls() {
    let provider = FauxProvider::start(vec![
        tool_turn_many(&[
            ("call_1", "first", r#"{"value":"one"}"#),
            ("call_2", "gate", r#"{"value":"gate"}"#),
            ("call_3", "second", r#"{"value":"two"}"#),
        ]),
        answer_turn("done"),
    ])
    .await;
    let directory = tempfile::tempdir().unwrap();
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    for (name, parallel) in [("first", true), ("gate", false), ("second", true)] {
        registry.register(CountingTool {
            name,
            delay: Duration::from_millis(100),
            parallel,
            active: active.clone(),
            max_active: max_active.clone(),
        });
    }
    let mut harness = build(
        provider.url().to_owned(),
        registry,
        PermissionGate::AllowAll,
        directory.path(),
    );

    let outcome = harness.run("go", |_| {}).await.unwrap();

    assert_eq!(outcome.stop, RunStop::EndTurn);
    let results = result_rows(&harness);
    assert_eq!(
        results,
        vec![
            ("call_1".to_owned(), "first:one".to_owned(), false),
            ("call_2".to_owned(), "gate:gate".to_owned(), false),
            ("call_3".to_owned(), "second:two".to_owned(), false),
        ]
    );
    assert_eq!(
        max_active.load(Ordering::SeqCst),
        1,
        "an unsafe call overlapped a safe call"
    );
}

#[tokio::test]
async fn parallel_batches_larger_than_eight_keep_order_across_chunks() {
    const NAMES: [&str; 10] = ["t0", "t1", "t2", "t3", "t4", "t5", "t6", "t7", "t8", "t9"];
    let provider = FauxProvider::start(vec![
        tool_turn_many(&[
            ("call_0", "t0", r#"{"value":"0"}"#),
            ("call_1", "t1", r#"{"value":"1"}"#),
            ("call_2", "t2", r#"{"value":"2"}"#),
            ("call_3", "t3", r#"{"value":"3"}"#),
            ("call_4", "t4", r#"{"value":"4"}"#),
            ("call_5", "t5", r#"{"value":"5"}"#),
            ("call_6", "t6", r#"{"value":"6"}"#),
            ("call_7", "t7", r#"{"value":"7"}"#),
            ("call_8", "t8", r#"{"value":"8"}"#),
            ("call_9", "t9", r#"{"value":"9"}"#),
        ]),
        answer_turn("done"),
    ])
    .await;
    let directory = tempfile::tempdir().unwrap();
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    for name in NAMES {
        registry.register(CountingTool {
            name,
            delay: Duration::from_millis(30),
            parallel: true,
            active: active.clone(),
            max_active: max_active.clone(),
        });
    }
    let mut harness = build(
        provider.url().to_owned(),
        registry,
        PermissionGate::AllowAll,
        directory.path(),
    );

    let outcome = harness.run("go", |_| {}).await.unwrap();

    assert_eq!(outcome.stop, RunStop::EndTurn);
    let results = result_rows(&harness);
    let expected: Vec<_> = (0..10)
        .map(|index| (format!("call_{index}"), format!("t{index}:{index}"), false))
        .collect();
    assert_eq!(results, expected);
    let max = max_active.load(Ordering::SeqCst);
    assert!(max <= 8, "{max} calls ran at once");
    assert!(max > 1, "the ten-call batch never ran concurrently");
}

#[tokio::test]
async fn cancellation_before_a_parallel_batch_matches_the_sequential_loop() {
    async fn run(parallel: bool) -> (RunStop, Vec<(String, String, bool)>) {
        let provider = FauxProvider::start(vec![
            tool_turn_many(&[
                ("call_1", "gate", "{}"),
                ("call_2", "first", r#"{"value":"one"}"#),
                ("call_3", "second", r#"{"value":"two"}"#),
            ]),
            answer_turn("done"),
        ])
        .await;
        let directory = tempfile::tempdir().unwrap();
        let mut registry = ToolRegistry::new();
        registry.register(TimedTool {
            name: "gate",
            delay: Duration::from_secs(5),
            parallel: false,
        });
        registry.register(TimedTool {
            name: "first",
            delay: Duration::from_millis(5),
            parallel,
        });
        registry.register(TimedTool {
            name: "second",
            delay: Duration::from_millis(5),
            parallel,
        });
        let mut harness = build(
            provider.url().to_owned(),
            registry,
            PermissionGate::AllowAll,
            directory.path(),
        );
        let cancel = harness.cancellation_token();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel.cancel();
        });

        let outcome = harness.run("go", |_| {}).await.unwrap();
        (outcome.stop, result_rows(&harness))
    }

    let parallel = run(true).await;
    let sequential = run(false).await;
    assert_eq!(parallel.0, RunStop::Cancelled);
    assert_eq!(parallel, sequential);
    assert_eq!(parallel.1.len(), 3);
    assert_eq!(parallel.1[0].1, "cancelled");
    assert!(
        parallel.1[1..]
            .iter()
            .all(|(_, output, error)| { output == "cancelled before execution" && *error })
    );
}

#[tokio::test]
async fn cancellation_inside_a_parallel_batch_leaves_one_result_per_call() {
    let provider = FauxProvider::start(vec![
        tool_turn_many(&[
            ("call_1", "first", r#"{"value":"one"}"#),
            ("call_2", "second", r#"{"value":"two"}"#),
        ]),
        answer_turn("done"),
    ])
    .await;
    let directory = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(TimedTool {
        name: "first",
        delay: Duration::from_secs(5),
        parallel: true,
    });
    registry.register(TimedTool {
        name: "second",
        delay: Duration::from_secs(5),
        parallel: true,
    });
    let mut harness = build(
        provider.url().to_owned(),
        registry,
        PermissionGate::AllowAll,
        directory.path(),
    );
    let cancel = harness.cancellation_token();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
    });

    let outcome = harness.run("go", |_| {}).await.unwrap();

    assert_eq!(outcome.stop, RunStop::Cancelled);
    let results = result_rows(&harness);
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].0, "call_1");
    assert_eq!(results[1].0, "call_2");
    assert!(
        results
            .iter()
            .all(|(_, output, is_error)| { *output == "cancelled" && *is_error })
    );
}

#[tokio::test]
async fn a_harness_advertises_its_registry_tools() {
    let provider = FauxProvider::start(vec![answer_turn("done")]).await;

    let directory = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(EchoTool);
    let mut harness = build(
        provider.url().to_owned(),
        registry,
        PermissionGate::AllowAll,
        directory.path(),
    );

    harness.run("go", |_| {}).await.unwrap();

    let requests = provider.requests().await;
    let body = requests[0].json();
    let tools = body["tools"]
        .as_array()
        .expect("the encoded request advertises tools");
    let echo = tools
        .iter()
        .find(|tool| tool["function"]["name"] == "echo")
        .expect("the echo spec is advertised");
    assert_eq!(echo["function"]["description"], "echo the value");
    assert_eq!(echo["function"]["parameters"]["type"], "object");
}

#[tokio::test]
async fn a_session_cache_policy_reaches_the_wire_request() {
    let provider = FauxProvider::start(vec![answer_turn("done")]).await;
    let directory = tempfile::tempdir().unwrap();
    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session =
        Session::new(route(provider.url().to_owned()), client).with_cache(CachePolicy::None);
    let mut harness = Harness::new(
        session,
        Arc::new(ToolRegistry::new()),
        Workspace::open(directory.path()).unwrap(),
    );

    harness.run("go", |_| {}).await.unwrap();

    provider.wait_for_requests(1).await;
    let requests = provider.requests().await;
    let body = requests[0].json();
    assert!(body.get("prompt_cache_key").is_none());
    assert!(!body.to_string().contains("cache_control"));
}

#[tokio::test]
async fn a_session_object_policy_places_exact_anthropic_pointers() {
    let provider = FauxProvider::start(vec![anthropic_answer_turn("done")]).await;
    let directory = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(EchoTool);
    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session = Session::new(
        anthropic_route(format!("{}/v1/messages", provider.url())),
        client,
    )
    .with_cache(CachePolicy::Object(
        CacheObject::new()
            .breakpoint(CacheBreakpoint::System)
            .breakpoint(CacheBreakpoint::Tool(0))
            .breakpoint(CacheBreakpoint::Part {
                message: 0,
                part: 0,
            }),
    ));
    let mut harness = Harness::new(
        session,
        Arc::new(registry),
        Workspace::open(directory.path()).unwrap(),
    );

    let outcome = harness.run("go", |_| {}).await.unwrap();

    assert_eq!(outcome.text(), "done");
    let requests = provider.requests().await;
    let body = requests[0].json();
    assert_eq!(
        body.pointer("/system/0/cache_control"),
        Some(&json!({"type": "ephemeral"}))
    );
    assert_eq!(
        body.pointer("/tools/0/cache_control"),
        Some(&json!({"type": "ephemeral"})),
        "Tool(0) places the breakpoint on the first advertised tool"
    );
    assert_eq!(
        body.pointer("/messages/0/content/0/cache_control"),
        Some(&json!({"type": "ephemeral"})),
        "Part(0, 0) places the breakpoint on the user text block"
    );
    assert_eq!(requests[0].header("anthropic-beta"), None);
}

#[tokio::test]
async fn a_non_empty_session_tool_list_is_kept() {
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "echo", r#"{"value":"hi"}"#),
        answer_turn("done"),
    ])
    .await;

    let directory = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(EchoTool);
    registry.register(SlowTool);
    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session =
        Session::new(route(provider.url().to_owned()), client).with_tools(vec![EchoTool.spec()]);
    let mut harness = Harness::new(
        session,
        Arc::new(registry),
        Workspace::open(directory.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll);

    let outcome = harness.run("go", |_| {}).await.unwrap();
    assert_eq!(outcome.text(), "done");

    let requests = provider.requests().await;
    let body = requests[0].json();
    let names: Vec<&str> = body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["echo"]);

    let body = requests[1].json();
    let tool_message = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("the curated tool executed");
    assert_eq!(tool_message["content"], "echo:hi");
}

#[tokio::test]
async fn a_denied_tool_returns_an_error_result_without_running() {
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "panic", "{}"),
        answer_turn("done"),
    ])
    .await;

    let directory = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(PanicTool);
    let mut harness = build(
        provider.url().to_owned(),
        registry,
        PermissionGate::DenyAll,
        directory.path(),
    );

    let outcome = harness.run("go", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);

    let requests = provider.requests().await;
    let body = requests[1].json();
    let tool_message = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("a tool result was replayed");
    assert!(
        tool_message["content"]
            .as_str()
            .unwrap()
            .contains("permission denied")
    );
}

#[tokio::test]
async fn an_unknown_tool_returns_an_error_result() {
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "missing", "{}"),
        answer_turn("done"),
    ])
    .await;

    let directory = tempfile::tempdir().unwrap();
    let mut harness = build(
        provider.url().to_owned(),
        ToolRegistry::new(),
        PermissionGate::AllowAll,
        directory.path(),
    );

    let outcome = harness.run("go", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);

    let requests = provider.requests().await;
    let body = requests[1].json();
    let tool_message = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .unwrap();
    assert!(
        tool_message["content"]
            .as_str()
            .unwrap()
            .contains("unknown tool")
    );
}

#[tokio::test]
async fn the_turn_budget_stops_a_model_that_keeps_calling_tools() {
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "echo", r#"{"value":"a"}"#),
        tool_turn("call_2", "echo", r#"{"value":"b"}"#),
        tool_turn("call_3", "echo", r#"{"value":"c"}"#),
    ])
    .await;

    let directory = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(EchoTool);
    let mut harness = build(
        provider.url().to_owned(),
        registry,
        PermissionGate::AllowAll,
        directory.path(),
    )
    .with_max_turns(2);

    let outcome = harness.run("go", |_| {}).await.unwrap();

    assert_eq!(outcome.stop, RunStop::MaxTurns);
    assert_eq!(outcome.turns, 2);
    assert_eq!(provider.request_count().await, 2);
}

#[tokio::test]
async fn a_cancelled_harness_never_calls_the_model() {
    let directory = tempfile::tempdir().unwrap();
    let harness = build(
        "http://127.0.0.1:1/v1/chat/completions".to_owned(),
        ToolRegistry::new(),
        PermissionGate::AllowAll,
        directory.path(),
    );
    let cancel = harness.cancellation_token();
    cancel.cancel();
    let mut harness = harness.with_cancellation(cancel);

    let outcome = harness.run("go", |_| {}).await.unwrap();

    assert_eq!(outcome.stop, RunStop::Cancelled);
    assert_eq!(outcome.turns, 0);
}

#[tokio::test]
async fn cancellation_during_a_tool_leaves_a_complete_transcript() {
    let provider =
        FauxProvider::start(vec![tool_turn("call_1", "slow", "{}"), answer_turn("done")]).await;

    let directory = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(SlowTool);
    let mut harness = build(
        provider.url().to_owned(),
        registry,
        PermissionGate::AllowAll,
        directory.path(),
    );
    let cancel = harness.cancellation_token();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
    });

    let outcome = harness.run("go", |_| {}).await.unwrap();

    assert_eq!(outcome.stop, RunStop::Cancelled);
    assert_eq!(outcome.turns, 1);
    assert_eq!(harness.session().history().len(), 3);

    let last = harness.session().history().last().unwrap();
    match &last.parts[0].content {
        Content::ToolResult {
            call_id,
            output,
            is_error,
        } => {
            assert_eq!(*call_id, ToolCallId::new("call_1"));
            assert_eq!(output, "cancelled");
            assert!(is_error);
        }
        other => panic!("expected a tool result, got {other:?}"),
    }
}

#[tokio::test]
async fn cancelling_a_dispatched_mutation_keeps_its_effect_unknown() {
    struct FixtureMutation(Arc<tokio::sync::Notify>);
    impl Tool for FixtureMutation {
        fn name(&self) -> &str {
            "fixture_write"
        }

        fn spec(&self) -> ToolSpec {
            tool_spec(
                "fixture_write",
                "Write one disposable marker",
                json!({"type":"object"}),
            )
        }

        fn execute<'a>(&'a self, arguments: Value, context: &'a ToolContext) -> ToolFuture<'a> {
            Box::pin(async move {
                let name = arguments["fixture"].as_str().unwrap();
                assert!(matches!(name, "first.txt" | "pending.txt"));
                let file = context.workspace.root().join(name);
                use std::io::Write;
                let mut file = std::fs::File::create(&file).unwrap();
                file.write_all(b"one synthetic write").unwrap();
                file.sync_all().unwrap();
                drop(file);
                self.0.notify_one();
                std::future::pending().await
            })
        }
    }

    let provider = FauxProvider::start(vec![tool_turn_many(&[
        ("started", "fixture_write", r#"{"fixture":"first.txt"}"#),
        ("pending", "fixture_write", r#"{"fixture":"pending.txt"}"#),
    ])])
    .await;
    let directory = tempfile::tempdir().unwrap();
    let committed = Arc::new(tokio::sync::Notify::new());
    let mut registry = ToolRegistry::new();
    registry.register(FixtureMutation(committed.clone()));
    let mut harness = build(
        provider.url().to_owned(),
        registry,
        PermissionGate::AllowAll,
        directory.path(),
    );
    let meta = SessionMeta::new("cancel-unknown", "test", "gpt-4.1", "openai-chat");
    let log = Arc::new(SessionLog::create(directory.path(), &meta).unwrap());
    harness.session_mut().set_sink(log.clone());

    let cancel = harness.cancellation_token();
    let mut finished = Vec::new();
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            harness.run("write the fixture markers", |event| {
                if let RunEvent::ToolFinished {
                    call_id,
                    effect_unknown,
                    ..
                } = event
                {
                    finished.push((call_id.to_owned(), effect_unknown));
                }
            }),
            async {
                committed.notified().await;
                assert_eq!(
                    std::fs::read_to_string(directory.path().join("first.txt")).unwrap(),
                    "one synthetic write"
                );
                cancel.cancel();
            }
        )
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap().stop, RunStop::Cancelled);
    assert_eq!(finished, [("started".into(), true)]);
    assert_eq!(provider.request_count().await, 1);
    assert!(!directory.path().join("pending.txt").exists());

    let live = result_rows(&harness);
    assert_eq!(live.len(), 2);
    assert!(live[0].1.starts_with("Effect unknown.") && live[0].2);
    assert_eq!(
        live[1],
        ("pending".into(), "cancelled before execution".into(), true)
    );
    drop(harness);
    drop(log);
    let (saved, _, history) = SessionLog::open(directory.path(), "cancel-unknown").unwrap();
    let mut resumed = Harness::new(
        Session::new(route(provider.url().to_owned()), Client::new().unwrap())
            .with_sink(Arc::new(saved)),
        Arc::new(ToolRegistry::new()),
        Workspace::open(directory.path()).unwrap(),
    );
    let ids: Vec<_> = resumed.pending_effects().keys().cloned().collect();
    assert_eq!(ids.len(), 1);
    assert!(resumed.resolve_effect(&ids[0]));
    let (saved, _, _) = SessionLog::open(directory.path(), "cancel-unknown").unwrap();
    assert!(keel_core::SessionSink::pending_effects(&saved).is_empty());
    let persisted: Vec<_> = history.iter().flat_map(|m| m.tool_results()).collect();
    assert_eq!(persisted.len(), 2);
    assert_eq!(persisted[0].1, live[0].1);
    assert_eq!(persisted[1].1, live[1].1);
}

#[tokio::test]
async fn a_timed_out_tool_returns_an_error_result_and_the_loop_continues() {
    let provider =
        FauxProvider::start(vec![tool_turn("call_1", "slow", "{}"), answer_turn("done")]).await;

    let directory = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(SlowTool);
    let mut harness = build(
        provider.url().to_owned(),
        registry,
        PermissionGate::AllowAll,
        directory.path(),
    )
    .with_limits(keel_core::short_limits(Duration::from_millis(100)));

    let outcome = harness.run("go", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);

    let requests = provider.requests().await;
    let body = requests[1].json();
    let tool_message = body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .unwrap();
    assert!(
        tool_message["content"]
            .as_str()
            .unwrap()
            .contains("timed out")
    );
}

#[tokio::test]
async fn a_session_log_holds_tool_results_in_order() {
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "echo", r#"{"value":"hi"}"#),
        answer_turn("done"),
    ])
    .await;

    let directory = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(EchoTool);
    let meta = SessionMeta::new(keel_core::store::new_id(), "test", "gpt-4.1", "openai-chat");
    let log = Arc::new(SessionLog::create(directory.path(), &meta).expect("create the log"));
    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session = Session::new(route(provider.url().to_owned()), client).with_sink(log.clone());
    let mut harness = Harness::new(
        session,
        Arc::new(registry),
        Workspace::open(directory.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll);

    let outcome = harness.run("go", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(log.failure(), None);

    let (_, messages) = keel_core::store::read(log.path()).expect("read the log");
    assert_eq!(messages.len(), 4, "{messages:?}");
    assert_eq!(messages[0].text(), "go");
    assert!(messages[1].has_tool_calls());
    assert_eq!(messages[2].tool_results().count(), 1);
    assert_eq!(messages[3].text(), "done");
}

fn failing_turn() -> Turn {
    Turn::sse(vec![
        Chunk::text(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n",
        ),
        Chunk::text("data: {\"error\":{\"message\":\"upstream exploded\"}}\n\n"),
    ])
}

fn quick_retries(max_attempts: u32) -> RetryPolicy {
    RetryPolicy {
        max_attempts,
        base_delay: Duration::from_millis(1),
        max_delay: Duration::from_millis(5),
    }
}

#[tokio::test]
async fn a_retryable_failure_replays_the_turn_without_duplicating_input() {
    let provider = FauxProvider::start(vec![failing_turn(), answer_turn("done")]).await;
    let directory = tempfile::tempdir().unwrap();
    let mut harness = build(
        provider.url().to_owned(),
        ToolRegistry::new(),
        PermissionGate::AllowAll,
        directory.path(),
    )
    .with_retry(quick_retries(3));

    let mut retries = 0;
    let outcome = harness
        .run("go", |event| {
            if matches!(event, RunEvent::Retrying { .. }) {
                retries += 1;
            }
        })
        .await
        .unwrap();

    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(outcome.text(), "done");
    assert_eq!(retries, 1);

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 2);
    let body = requests[1].json();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[1]["role"], "user");
    assert_eq!(messages[1]["content"], "go");

    let history = harness.session().history();
    assert_eq!(history.len(), 3, "user, the failed turn, the answer");
    assert!(history[1].error.is_some(), "{:?}", history[1]);
    assert_eq!(history[2].text(), "done");
}

#[tokio::test]
async fn an_idle_timeout_after_partial_output_replays_at_the_turn_boundary() {
    let (held, _release) = Chunk::gated(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"never\"},\"finish_reason\":null}]}\n\n",
    );
    let provider = FauxProvider::start(vec![
        Turn::sse(vec![
            Chunk::text(
                "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n",
            ),
            held,
        ]),
        answer_turn("done"),
    ])
    .await;
    let client = Client::with_resolver(Arc::new(EnvResolver))
        .unwrap()
        .with_stream_idle_timeout(Some(Duration::from_millis(100)));
    let session = Session::new(route(provider.url().to_owned()), client);
    let directory = tempfile::tempdir().unwrap();
    let mut harness = Harness::new(
        session,
        Arc::new(ToolRegistry::new()),
        Workspace::open(directory.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll)
    .with_retry(quick_retries(2));

    let mut retries = 0;
    let outcome = harness
        .run("go", |event| {
            if matches!(event, RunEvent::Retrying { .. }) {
                retries += 1;
            }
        })
        .await
        .unwrap();

    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(outcome.text(), "done");
    assert_eq!(retries, 1, "the idle timeout is replayed once");
    assert_eq!(provider.request_count().await, 2);

    let history = harness.session().history();
    assert_eq!(history.len(), 3, "user, the failed turn, the answer");
    assert!(history[1].error.is_some(), "{:?}", history[1]);
    assert_eq!(history[2].text(), "done");
}

#[tokio::test]
async fn a_decode_failure_is_not_retried() {
    let malformed = Turn::sse(vec![Chunk::text("data: {not json}\n\n")]);
    let provider = FauxProvider::start(vec![malformed]).await;
    let directory = tempfile::tempdir().unwrap();
    let mut harness = build(
        provider.url().to_owned(),
        ToolRegistry::new(),
        PermissionGate::AllowAll,
        directory.path(),
    )
    .with_retry(quick_retries(3));

    let outcome = harness.run("go", |_| {}).await.unwrap();

    assert_eq!(outcome.stop, RunStop::Failed);
    assert_eq!(
        provider.requests().await.len(),
        1,
        "a decode failure is not replayable"
    );
}

#[tokio::test]
async fn retries_stop_at_max_attempts() {
    let provider = FauxProvider::start(vec![failing_turn(), failing_turn()]).await;
    let directory = tempfile::tempdir().unwrap();
    let mut harness = build(
        provider.url().to_owned(),
        ToolRegistry::new(),
        PermissionGate::AllowAll,
        directory.path(),
    )
    .with_retry(quick_retries(2));

    let outcome = harness.run("go", |_| {}).await.unwrap();

    assert_eq!(outcome.stop, RunStop::Failed);
    assert_eq!(provider.requests().await.len(), 2);
}

#[tokio::test]
async fn cancellation_during_backoff_stops_the_run() {
    let provider = FauxProvider::start(vec![failing_turn(), answer_turn("never")]).await;
    let directory = tempfile::tempdir().unwrap();
    let mut harness = build(
        provider.url().to_owned(),
        ToolRegistry::new(),
        PermissionGate::AllowAll,
        directory.path(),
    )
    .with_retry(RetryPolicy {
        max_attempts: 3,
        base_delay: Duration::from_secs(30),
        max_delay: Duration::from_secs(30),
    });

    let cancel = harness.cancellation_token();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
    });

    let outcome = tokio::time::timeout(Duration::from_secs(5), harness.run("go", |_| {}))
        .await
        .expect("cancellation ends the backoff instead of sleeping it out")
        .unwrap();

    assert_eq!(outcome.stop, RunStop::Cancelled);
    assert_eq!(provider.requests().await.len(), 1);
}

#[tokio::test]
async fn a_compaction_emits_one_status_event() {
    let provider = FauxProvider::start(vec![
        answer_turn_with_usage("one", 9_000, 100),
        answer_turn_with_usage("handoff", 120, 30),
        answer_turn_with_usage("two", 500, 20),
    ])
    .await;
    let mut route = route(format!("{}/v1/chat/completions", provider.url()));
    route.context_window = 10_000;
    route.max_output_tokens = 1_000;

    let directory = tempfile::tempdir().unwrap();
    let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
    let session = Session::new(route, client);
    let mut harness = Harness::new(
        session,
        Arc::new(ToolRegistry::new()),
        Workspace::open(directory.path()).unwrap(),
    )
    .with_permissions(PermissionGate::AllowAll);

    harness.run("first", |_| {}).await.unwrap();

    let mut compacted = 0;
    let outcome = harness
        .run("second", |event| {
            if let RunEvent::Compacted {
                reason,
                before_messages,
                after_messages,
                kept_user_messages,
                summary_usage,
                ..
            } = event
            {
                compacted += 1;
                assert_eq!(reason, CompactionReason::Threshold);
                assert_eq!(before_messages, 2);
                assert_eq!(after_messages, 2);
                assert_eq!(kept_user_messages, 1);
                assert_eq!(summary_usage.input_tokens, 120);
                assert_eq!(summary_usage.output_tokens, 30);
            }
        })
        .await
        .unwrap();

    assert_eq!(compacted, 1, "the host sees the compaction once");
    assert_eq!(
        outcome.usage.input_tokens, 500,
        "the assistant message carries only the main request"
    );
    assert_eq!(outcome.usage.output_tokens, 20);
    assert_eq!(
        outcome.compaction_usage.input_tokens, 120,
        "the summary usage is reported separately"
    );
    assert_eq!(outcome.compaction_usage.output_tokens, 30);
}

#[tokio::test]
async fn a_compacted_tool_turn_leaves_no_orphan_result() {
    let provider = FauxProvider::start(vec![
        tool_turn_with_usage("call_1", "echo", r#"{"value":"hi"}"#, 9_500, 100),
        answer_turn_with_usage("handoff", 120, 30),
        answer_turn_with_usage("done", 500, 20),
    ])
    .await;

    let directory = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(EchoTool);
    let mut harness = build(
        provider.url().to_owned(),
        registry,
        PermissionGate::AllowAll,
        directory.path(),
    );
    harness.session_mut().route.context_window = 10_000;
    harness.session_mut().route.max_output_tokens = 1_000;

    let outcome = harness.run("go", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(outcome.text(), "done");
    assert_eq!(outcome.compaction_usage.input_tokens, 120);

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 3, "main, summary, main");
    let summary = requests[1].json();
    assert!(
        summary["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "tool"),
        "the summary request saw the executed tool result: {summary}"
    );

    let body = requests[2].json();
    let messages = body["messages"].as_array().expect("messages are an array");
    assert!(
        messages.iter().all(|message| message["role"] != "tool"),
        "no tool result crossed the cut: {body}"
    );
    assert!(
        messages
            .iter()
            .all(|message| message.get("tool_calls").is_none()),
        "no tool call crossed the cut: {body}"
    );
    let texts: Vec<&str> = messages
        .iter()
        .filter_map(|message| message["content"].as_str())
        .collect();
    assert!(texts.contains(&"go"));
    assert!(texts.iter().any(|text| text.starts_with(SUMMARY_PREFIX)));
}

const PYTEST_FAILURE: &str = "\
=========================== short test summary info ============================
FAILED tests/test_app.py::test_value - assert 1 == 2
E       assert 1 == 2
========================= 1 failed, 1 passed in 0.04s ==========================
";

#[tokio::test]
async fn the_pre_final_reminder_fires_once_and_does_not_loop() {
    let provider = FauxProvider::start(vec![
        answer_turn("done"),
        answer_turn("Changed app.py; ran the test; nothing unverified."),
    ])
    .await;
    let directory = tempfile::tempdir().unwrap();
    let mut harness = build(
        provider.url().to_owned(),
        ToolRegistry::new(),
        PermissionGate::AllowAll,
        directory.path(),
    )
    .with_test_loop();

    let mut requested = 0;
    let mut seen = None;
    let outcome = harness
        .run("go", |event| {
            if let RunEvent::VerifyRequested {
                tests_run,
                last_failed,
                failing_tests,
            } = event
            {
                requested += 1;
                seen = Some((tests_run, last_failed, failing_tests));
            }
        })
        .await
        .unwrap();

    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(requested, 1, "the reminder is injected once");
    assert_eq!(seen, Some((false, false, 0)));
    assert_eq!(
        provider.request_count().await,
        2,
        "one reminder, one answer"
    );
    let history = harness.session().history();
    assert_eq!(history.len(), 4, "user, answer, reminder, final answer");
    assert!(
        history[2].text().starts_with(VERIFY_PROMPT_PREFIX),
        "the injected message is the verification prompt: {:?}",
        history[2].text()
    );
    assert_eq!(
        history[3].text(),
        "Changed app.py; ran the test; nothing unverified."
    );
    let body = provider.requests().await[1].json();
    assert!(
        body["messages"].to_string().contains(VERIFY_PROMPT_PREFIX),
        "the model sees the reminder: {body}"
    );
}

#[tokio::test]
async fn the_pre_final_reminder_is_opt_in() {
    let provider = FauxProvider::start(vec![answer_turn("done")]).await;
    let directory = tempfile::tempdir().unwrap();
    let mut harness = build(
        provider.url().to_owned(),
        ToolRegistry::new(),
        PermissionGate::AllowAll,
        directory.path(),
    );

    let mut requested = 0;
    let outcome = harness
        .run("go", |event| {
            if matches!(event, RunEvent::VerifyRequested { .. }) {
                requested += 1;
            }
        })
        .await
        .unwrap();

    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(requested, 0);
    assert_eq!(provider.request_count().await, 1);
    assert_eq!(harness.session().history().len(), 2);
}

#[tokio::test]
async fn a_tracked_test_failure_survives_compaction() {
    let provider = FauxProvider::start(vec![
        tool_turn_with_usage(
            "call_1",
            "bash",
            r#"{"command":"python -m pytest tests/test_app.py -q"}"#,
            9_500,
            100,
        ),
        answer_turn_with_usage("handoff", 120, 30),
        answer_turn_with_usage("done", 500, 20),
        answer_turn_with_usage("verified", 500, 20),
    ])
    .await;
    let directory = tempfile::tempdir().unwrap();
    let mut registry = ToolRegistry::new();
    registry.register(ScriptedBash::new([(PYTEST_FAILURE, true)]));
    let mut harness = build(
        provider.url().to_owned(),
        registry,
        PermissionGate::AllowAll,
        directory.path(),
    )
    .with_test_loop();
    harness.session_mut().route.context_window = 10_000;
    harness.session_mut().route.max_output_tokens = 1_000;

    let mut prompts = 0;
    let outcome = harness
        .run("go", |event| {
            if matches!(event, RunEvent::VerifyRequested { .. }) {
                prompts += 1;
            }
        })
        .await
        .unwrap();

    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(outcome.text(), "verified");
    assert_eq!(prompts, 1);
    let status = harness.test_status();
    assert_eq!(status.runs, 1);
    assert_eq!(status.last_outcome, Some(TestOutcome::Failed));
    assert_eq!(status.failing_tests, vec!["tests/test_app.py::test_value"]);

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 4, "main, summary, main, verification");
    let summary_request = requests[1].json().to_string();
    assert!(
        summary_request.contains("Visible test status"),
        "the summary request pins the tracked test state: {summary_request}"
    );
    let compacted_request = requests[2].json();
    let compacted = compacted_request.to_string();
    assert!(
        compacted.contains("tests/test_app.py::test_value"),
        "the post-compaction view keeps the failing test name: {compacted}"
    );
    assert!(
        compacted.contains("[keel handoff summary]"),
        "the view still ends with one handoff summary: {compacted}"
    );
}

/// A minimal `view_image` for transport tests: two paths, two payloads, and a
/// caption derived from the path.
struct ImageTool;

impl Tool for ImageTool {
    fn name(&self) -> &str {
        "view_image"
    }

    fn spec(&self) -> ToolSpec {
        tool_spec(
            "view_image",
            "return an image for the model",
            serde_json::json!({"type": "object"}),
        )
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn execute<'a>(&'a self, arguments: Value, _context: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            let path = arguments
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("render.png");
            let (mime, data) = if path == "second.png" {
                ("image/jpeg", "QkJCQg==")
            } else {
                ("image/png", "iVBORw0KGgo=")
            };
            ToolOutcome::ok(format!("viewed {path}")).with_image(ImageAttachment {
                mime: mime.to_owned(),
                data: data.to_owned(),
                caption: format!("image from view_image: {path}"),
                detail: Some("high".to_owned()),
            })
        })
    }
}

fn image_harness(endpoint: String, directory: &tempfile::TempDir) -> Harness {
    let mut registry = ToolRegistry::new();
    registry.register(ImageTool);
    build(
        endpoint,
        registry,
        PermissionGate::AllowAll,
        directory.path(),
    )
}

fn message_index(messages: &[Value], role: &str, call_id: Option<&str>) -> usize {
    messages
        .iter()
        .position(|message| {
            message["role"] == role && call_id.is_none_or(|id| message["tool_call_id"] == id)
        })
        .unwrap_or_else(|| panic!("no {role} message for {call_id:?}: {messages:?}"))
}

#[tokio::test]
async fn an_image_outcome_is_sent_in_a_follow_up_user_message() {
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "view_image", r#"{"path":"render.png"}"#),
        answer_turn("done"),
    ])
    .await;
    let directory = tempfile::tempdir().unwrap();
    let mut harness = image_harness(provider.url().to_owned(), &directory);

    let outcome = harness.run("go", |_| {}).await.unwrap();

    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(outcome.turns, 2);

    let body = provider.requests().await[1].json();
    let messages = body["messages"].as_array().expect("messages");
    let tool_index = message_index(messages, "tool", Some("call_1"));
    let follow_up = &messages[tool_index + 1];
    assert_eq!(follow_up["role"], "user");
    let content = follow_up["content"].as_array().expect("mixed content");
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "image from view_image: render.png");
    assert_eq!(content[1]["type"], "image_url");
    assert_eq!(
        content[1]["image_url"]["url"],
        "data:image/png;base64,iVBORw0KGgo="
    );
    assert_eq!(content[1]["image_url"]["detail"], "high");

    let history = harness.session().history();
    let result_index = history
        .iter()
        .position(|message| message.tool_results().next().is_some())
        .expect("a tool result message");
    let image_message = &history[result_index + 1];
    assert!(
        image_message
            .parts
            .iter()
            .any(|part| matches!(part.content, Content::Image { .. })),
        "the image lives in history right after the result"
    );
}

#[tokio::test]
async fn a_text_only_target_gets_the_placeholder_instead_of_the_image() {
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "view_image", r#"{"path":"render.png"}"#),
        answer_turn("done"),
    ])
    .await;
    let directory = tempfile::tempdir().unwrap();
    let mut harness = image_harness(provider.url().to_owned(), &directory);
    harness.session_mut().target.supports_images = false;

    let outcome = harness.run("go", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);

    let body = provider.requests().await[1].json();
    let serialized = body.to_string();
    assert!(
        !serialized.contains("iVBORw0KGgo=") && !serialized.contains("image_url"),
        "the image part never reaches a text-only target: {serialized}"
    );
    let messages = body["messages"].as_array().expect("messages");
    let tool_index = message_index(messages, "tool", Some("call_1"));
    let follow_up = &messages[tool_index + 1];
    let content = follow_up["content"].as_array().expect("mixed content");
    assert_eq!(content[0]["text"], "image from view_image: render.png");
    assert_eq!(content[1]["text"], "[image omitted: image/png]");
}

#[tokio::test]
async fn two_view_image_calls_in_one_batch_produce_two_messages_in_call_order() {
    let provider = FauxProvider::start(vec![
        tool_turn_many(&[
            ("call_1", "view_image", r#"{"path":"first.png"}"#),
            ("call_2", "view_image", r#"{"path":"second.png"}"#),
        ]),
        answer_turn("done"),
    ])
    .await;
    let directory = tempfile::tempdir().unwrap();
    let mut harness = image_harness(provider.url().to_owned(), &directory);

    let outcome = harness.run("go", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);

    let body = provider.requests().await[1].json();
    let messages = body["messages"].as_array().expect("messages");
    let first_tool = message_index(messages, "tool", Some("call_1"));
    let second_tool = message_index(messages, "tool", Some("call_2"));
    assert_eq!(second_tool, first_tool + 1, "results keep call order");

    let first = &messages[second_tool + 1];
    let second = &messages[second_tool + 2];
    assert_eq!(
        first["content"][0]["text"],
        "image from view_image: first.png"
    );
    assert_eq!(
        first["content"][1]["image_url"]["url"],
        "data:image/png;base64,iVBORw0KGgo="
    );
    assert_eq!(
        second["content"][0]["text"],
        "image from view_image: second.png"
    );
    assert_eq!(
        second["content"][1]["image_url"]["url"],
        "data:image/jpeg;base64,QkJCQg=="
    );

    let history = harness.session().history();
    let result_index = history
        .iter()
        .position(|message| message.tool_results().next().is_some())
        .expect("a tool result message");
    assert_eq!(
        history[result_index + 1].text(),
        "image from view_image: first.png"
    );
    assert_eq!(
        history[result_index + 2].text(),
        "image from view_image: second.png"
    );
}

#[tokio::test]
async fn cancellation_mid_stream_stops_reading_the_stream() {
    let provider = FauxProvider::start(vec![Turn::sse(vec![
        Chunk::text(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"first \"},\"finish_reason\":null}]}\n\n",
        ),
        Chunk::text(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"second\"},\"finish_reason\":\"stop\"}]}\n\n",
        )
        .with_delay(Duration::from_secs(30)),
        Chunk::text("data: [DONE]\n\n"),
    ])])
    .await;

    let directory = tempfile::tempdir().unwrap();
    let mut harness = build(
        provider.url().to_owned(),
        ToolRegistry::new(),
        PermissionGate::AllowAll,
        directory.path(),
    );
    let cancel = harness.cancellation_token();

    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        harness.run("go", |event| {
            if matches!(
                event,
                RunEvent::Model(keel_llm_types::LlmEvent::TextDelta { .. })
            ) {
                cancel.cancel();
            }
        }),
    )
    .await
    .expect("cancelling in on_event stops reading the delayed stream immediately")
    .unwrap();

    assert_eq!(outcome.stop, RunStop::Cancelled);
    assert_eq!(outcome.turns, 1);
    assert_eq!(outcome.text(), "first ");
    let last = outcome.last.expect("partial assistant message recorded");
    assert!(last.error.is_some());
}

#[cfg(unix)]
mod bounded_list_read_contract {
    use super::*;
    const ARGS: &str = r#"{"directory":".","suffixes":[".txt"]}"#;

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in [
            ("a.txt", "ALLOWED_A\n"),
            ("b.txt", "WITHHELD_B\n"),
            ("control.md", "OUT_OF_SCOPE\n"),
            (".hidden.txt", "HIDDEN_CONTROL\n"),
        ] {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        std::fs::create_dir(dir.path().join("deep")).unwrap();
        std::fs::write(dir.path().join("deep/nested.txt"), "NESTED_CONTROL\n").unwrap();
        dir
    }

    #[tokio::test]
    async fn explicit_scope_and_each_leaf_use_existing_permissions() {
        for mode in [ToolMode::CodeV1, ToolMode::Direct] {
            let provider = FauxProvider::start(vec![
                tool_turn("bundle", "list_read", ARGS),
                answer_turn("done"),
            ])
            .await;
            let dir = fixture();
            let (permission, mut rx) = PermissionGate::ask();
            let host = tokio::spawn(async move {
                for (tool, path) in [
                    ("list_read", "."),
                    ("glob", "."),
                    ("read", "a.txt"),
                    ("read", "b.txt"),
                ] {
                    let req = rx.recv().await.unwrap();
                    assert_eq!(req.tool, tool);
                    if tool == "list_read" {
                        assert_eq!(req.arguments, json!({"directory":".","suffixes":[".txt"]}));
                        assert!(req.summary.contains("all .txt"));
                    } else {
                        assert_eq!(req.arguments["path"], path);
                    }
                    req.respond(if path == "b.txt" {
                        keel_tools::PermissionDecision::deny("fixture")
                    } else {
                        keel_tools::PermissionDecision::Allow
                    });
                }
                assert!(rx.try_recv().is_err());
            });
            let mut harness = build(
                provider.url().to_owned(),
                keel_tools::builtin::registry(),
                permission,
                dir.path(),
            )
            .with_tool_mode(mode)
            .with_bounded_list_read();
            let mut finished = Vec::new();
            assert_eq!(
                harness
                    .run("Read the scoped .txt files only", |event| {
                        if let RunEvent::ToolFinished { name, is_error, .. } = event {
                            finished.push((name.to_owned(), is_error));
                        }
                    })
                    .await
                    .unwrap()
                    .stop,
                RunStop::EndTurn
            );
            host.await.unwrap();
            assert_eq!(
                finished,
                [
                    ("glob".into(), false),
                    ("read".into(), false),
                    ("read".into(), true),
                    ("list_read".into(), true)
                ]
            );
            let rows = result_rows(&harness);
            assert_eq!(rows.len(), 1);
            assert!(rows[0].2);
            assert_eq!(
                serde_json::from_str::<Value>(&rows[0].1).unwrap(),
                json!({"status":"partial","reason":"leaf_denied","files":[{"path":"a.txt","text":"ALLOWED_A\n"}]})
            );
            let requests = provider.requests().await;
            assert_eq!(requests.len(), 2);
            assert_eq!(
                requests[0].json()["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|t| t["function"]["name"] == "list_read")
                    .count(),
                1
            );
            let next = requests[1].json().to_string();
            assert!(next.contains("ALLOWED_A"));
            assert!(
                [
                    "WITHHELD_B",
                    "OUT_OF_SCOPE",
                    "HIDDEN_CONTROL",
                    "NESTED_CONTROL"
                ]
                .iter()
                .all(|marker| !next.contains(marker))
            );
        }
    }

    #[tokio::test]
    async fn denied_or_stopped_scope_dispatches_no_leaf() {
        for stop in [false, true] {
            let provider = FauxProvider::start(vec![
                tool_turn("bundle", "list_read", ARGS),
                answer_turn("done"),
            ])
            .await;
            let dir = fixture();
            let (gate, mut rx) = PermissionGate::ask();
            let cancel = tokio_util::sync::CancellationToken::new();
            let signal = cancel.clone();
            let host = tokio::spawn(async move {
                let q = rx.recv().await.unwrap();
                assert_eq!(q.tool, "list_read");
                if stop {
                    signal.cancel();
                } else {
                    q.respond(keel_tools::PermissionDecision::deny("no"));
                }
                assert!(rx.try_recv().is_err());
            });
            let mut h = build(
                provider.url().to_owned(),
                keel_tools::builtin::registry(),
                gate,
                dir.path(),
            )
            .with_tool_mode(ToolMode::CodeV1)
            .with_bounded_list_read()
            .with_cancellation(cancel);
            let mut started = Vec::new();
            assert_eq!(
                h.run("Inspect", |event| {
                    if let RunEvent::ToolStarted { name, .. } = event {
                        started.push(name.to_owned());
                    }
                })
                .await
                .unwrap()
                .stop,
                if stop {
                    RunStop::Cancelled
                } else {
                    RunStop::EndTurn
                }
            );
            host.await.unwrap();
            assert_eq!(started, ["list_read"]);
            let rows = result_rows(&h);
            let value: Value = serde_json::from_str(&rows[0].1).unwrap();
            assert!(rows[0].2);
            assert_eq!(value["status"], if stop { "cancelled" } else { "denied" });
            assert_eq!(value["files"], json!([]));
            let requests = provider.requests().await;
            assert_eq!(requests.len(), if stop { 1 } else { 2 });
            if !stop {
                assert!(!requests[1].json().to_string().contains("ALLOWED_A"));
            }
        }
    }

    #[tokio::test]
    async fn complete_reports_exact_records_but_plan_has_no_operation() {
        for plan in [false, true] {
            let provider = FauxProvider::start(vec![
                tool_turn("bundle", "list_read", ARGS),
                answer_turn("done"),
            ])
            .await;
            let dir = fixture();
            let mut h = build(
                provider.url().to_owned(),
                keel_tools::builtin::registry(),
                PermissionGate::AllowAll,
                dir.path(),
            )
            .with_tool_mode(ToolMode::CodeV1)
            .with_bounded_list_read()
            .with_plan_mode(plan);
            assert_eq!(
                h.run("Inspect", |_| {}).await.unwrap().stop,
                RunStop::EndTurn
            );
            let rows = result_rows(&h);
            let value: Value = serde_json::from_str(&rows[0].1).unwrap();
            assert_eq!(
                value["status"],
                if plan { "unavailable" } else { "complete" }
            );
            assert_eq!(rows[0].2, plan);
            assert_eq!(
                value["files"],
                if plan {
                    json!([])
                } else {
                    json!([
              {"path":"a.txt","text":"ALLOWED_A\n"},{"path":"b.txt","text":"WITHHELD_B\n"}])
                }
            );
            assert_eq!(
                provider.requests().await[0].json()["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["function"]["name"] == "list_read"),
                !plan
            );
        }
    }

    struct OwnTool;
    impl Tool for OwnTool {
        fn name(&self) -> &str {
            "list_read"
        }
        fn spec(&self) -> ToolSpec {
            tool_spec(
                self.name(),
                "Independent fixture tool",
                json!({"type":"object"}),
            )
        }
        fn execute<'a>(&'a self, _: Value, _: &'a ToolContext) -> ToolFuture<'a> {
            Box::pin(async { ToolOutcome::ok("EMBEDDER_TOOL") })
        }
    }
    #[tokio::test]
    async fn custom_tool_name_keeps_ownership() {
        let provider = FauxProvider::start(vec![
            tool_turn("bundle", "list_read", "{}"),
            answer_turn("done"),
        ])
        .await;
        let dir = fixture();
        let mut registry = keel_tools::builtin::registry();
        registry.register(OwnTool);
        let mut h = build(
            provider.url().to_owned(),
            registry,
            PermissionGate::AllowAll,
            dir.path(),
        )
        .with_bounded_list_read();
        assert_eq!(
            h.run("run fixture", |_| {}).await.unwrap().stop,
            RunStop::EndTurn
        );
        assert_eq!(
            result_rows(&h),
            vec![("bundle".into(), "EMBEDDER_TOOL".into(), false)]
        );
    }
}

#[tokio::test]
async fn code_and_hybrid_modes_inject_routing_prompts_and_accurate_errors() {
    for (mode, expected_header, expected_err) in [
        (
            ToolMode::CodeV1,
            "Tool routing (code mode):",
            "only available inside script in code mode",
        ),
        (
            ToolMode::Hybrid,
            "Tool routing (hybrid mode):",
            "only available inside script in hybrid mode",
        ),
    ] {
        let provider = FauxProvider::start(vec![
            tool_turn("bad", "read", r#"{"path":"a.txt"}"#),
            answer_turn("done"),
        ])
        .await;
        let dir = tempfile::tempdir().unwrap();
        let mut h = build(
            provider.url().to_owned(),
            keel_tools::builtin::registry(),
            PermissionGate::AllowAll,
            dir.path(),
        )
        .with_tool_mode(mode);
        let outcome = h.run("inspect", |_| {}).await.unwrap();
        assert_eq!(outcome.stop, RunStop::EndTurn);

        let requests = provider.requests().await;
        let sys = requests[0].json()["messages"][0]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(sys.contains(expected_header), "{mode:?}: {sys}");
        assert!(sys.contains("read"), "{mode:?}: {sys}");
        if mode == ToolMode::Hybrid {
            assert!(
                sys.contains("Call edit, write, apply_patch directly")
                    || sys.contains("Call apply_patch, edit, write directly")
                    || (sys.contains("apply_patch")
                        && sys.contains("edit")
                        && sys.contains("write")
                        && sys.contains("directly as top-level tools")),
                "{sys}"
            );
        }

        let rejected = requests[1].json().to_string();
        assert!(rejected.contains(expected_err), "{mode:?}: {rejected}");
        assert!(
            rejected.contains("tools.read(args)"),
            "{mode:?}: {rejected}"
        );
    }

    let provider = FauxProvider::start(vec![answer_turn("ok")]).await;
    let dir = tempfile::tempdir().unwrap();
    let mut direct = build(
        provider.url().to_owned(),
        keel_tools::builtin::registry(),
        PermissionGate::AllowAll,
        dir.path(),
    )
    .with_tool_mode(ToolMode::Direct);
    assert_eq!(
        direct.run("hello", |_| {}).await.unwrap().stop,
        RunStop::EndTurn
    );
    let sys = provider.requests().await[0].json()["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!sys.contains("Tool routing ("), "{sys}");
}

#[tokio::test]
async fn verification_reserve_scales_with_max_turns_uses_mode_wording_and_separates_counters() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "before\n").unwrap();
    let mut turns = vec![tool_turn(
        "w1",
        "write",
        r#"{"path":"a.txt","content":"after\n"}"#,
    )];
    // Turns 2..=6 inspect; with max_turns=8 and reserve_turns=5, proportional
    // reserve is min(5, 8/4) = 2, so the reserve prompt waits until after turn 6
    // (2 turns left) instead of firing at turn 4 (4 turns left).
    for i in 2..=6 {
        turns.push(tool_turn(
            &format!("r{i}"),
            "read",
            r#"{"path":"a.txt"}"#,
        ));
    }
    // Turn 7 returns no tool calls (1 turn left): skip_late_verify avoids
    // double-prompting [verify] right after Verification reserve fired.
    turns.push(answer_turn("finished"));
    let provider = FauxProvider::start(turns).await;
    let budget = keel_core::BudgetConfig {
        reserve_turns: 5,
        expect_tests: true,
        premature_finish: false,
        ..keel_core::BudgetConfig::default()
    };
    let mut h = build(
        provider.url().to_owned(),
        keel_tools::builtin::registry(),
        PermissionGate::AllowAll,
        dir.path(),
    )
    .with_budget(budget)
    .with_test_loop()
    .with_max_turns(8)
    .with_tool_mode(ToolMode::Hybrid);

    let outcome = h.run("update a.txt", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(outcome.turns, 7);
    assert_eq!(outcome.progress.verify_prompts, 0);
    assert_eq!(outcome.progress.soft_budget_prompts, 1);

    let requests = provider.requests().await;
    assert!(
        !requests[4].json().to_string().contains("Verification reserve:"),
        "must not fire at 4 turns left on an 8-turn budget"
    );
    assert!(
        !requests[5].json().to_string().contains("Verification reserve:"),
        "must not fire at 3 turns left on an 8-turn budget"
    );
    let turn7 = requests[6].json().to_string();
    assert!(
        turn7.contains("Verification reserve: 2 turns left."),
        "{turn7}"
    );
    assert!(
        turn7.contains("with bash inside script now"),
        "{turn7}"
    );
    assert!(!turn7.contains("directly now"), "{turn7}");
}

#[tokio::test]
async fn reasoning_only_max_tokens_retries_once_and_non_reasoning_fails_immediately() {
    let reasoning_length = || {
        Turn::sse(vec![
            Chunk::text("data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n"),
            Chunk::text("data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"overthinking...\"}}]}\n\n"),
            Chunk::text("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\n"),
        ])
    };
    let dir = tempfile::tempdir().unwrap();
    let provider = FauxProvider::start(vec![reasoning_length(), answer_turn("recovered")]).await;
    let mut h = build(
        provider.url().to_owned(),
        keel_tools::builtin::registry(),
        PermissionGate::AllowAll,
        dir.path(),
    )
    .with_max_turns(4);
    let outcome = h.run("solve it", |_| {}).await.unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);
    assert_eq!(outcome.turns, 2);
    assert_eq!(outcome.text(), "recovered");
    let reqs = provider.requests().await;
    assert!(
        reqs[1]
            .json()
            .to_string()
            .contains("hit the output length limit while reasoning")
    );

    // A second reasoning-only length truncation stops as Failed.
    let provider2 = FauxProvider::start(vec![reasoning_length(), reasoning_length()]).await;
    let mut h2 = build(
        provider2.url().to_owned(),
        keel_tools::builtin::registry(),
        PermissionGate::AllowAll,
        dir.path(),
    )
    .with_max_turns(4);
    let outcome2 = h2.run("solve it", |_| {}).await.unwrap();
    assert_eq!(outcome2.stop, RunStop::Failed);
    assert_eq!(outcome2.turns, 2);

    // Non-reasoning text truncated at length still fails immediately.
    let text_length = Turn::sse(vec![
        Chunk::text("data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"partial\"}}]}\n\n"),
        Chunk::text("data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\n"),
    ]);
    let provider3 = FauxProvider::start(vec![text_length]).await;
    let mut h3 = build(
        provider3.url().to_owned(),
        keel_tools::builtin::registry(),
        PermissionGate::AllowAll,
        dir.path(),
    )
    .with_max_turns(4);
    let outcome3 = h3.run("solve it", |_| {}).await.unwrap();
    assert_eq!(outcome3.stop, RunStop::Failed);
    assert_eq!(outcome3.turns, 1);
}

#[tokio::test]
async fn script_child_errors_expose_preview_and_cancelled_runs_write_result_record() {
    let dir = tempfile::tempdir().unwrap();
    let provider = FauxProvider::start(vec![
        tool_turn(
            "s1",
            "script",
            r#"{"label":"Reading missing file","code":"tools.read({ path: 'missing.txt' }); return 'done';"}"#,
        ),
        answer_turn("ok"),
    ])
    .await;
    let mut h = build(
        provider.url().to_owned(),
        keel_tools::builtin::registry(),
        PermissionGate::AllowAll,
        dir.path(),
    )
    .with_tool_mode(ToolMode::CodeV1);
    let mut child_err_preview = None;
    let outcome = h
        .run("check", |ev| {
            if let RunEvent::ToolFinished {
                name: "read",
                is_error: true,
                preview,
                ..
            } = ev
            {
                child_err_preview = Some(preview.to_owned());
            }
        })
        .await
        .unwrap();
    assert_eq!(outcome.stop, RunStop::EndTurn);
    let preview = child_err_preview.expect("read error emitted");
    assert_ne!(preview, "result retained inside script");
    assert!(preview.contains("missing.txt"), "{preview}");

    // Cancelled runs must persist a structured `result` record.
    let data = tempfile::tempdir().unwrap();
    let meta = SessionMeta::new("cancel-test", "test", "gpt-4.1", "openai_chat");
    let log = SessionLog::create(data.path(), &meta).unwrap();
    let log_path = log.path().to_path_buf();
    let provider_c = FauxProvider::start(vec![answer_turn("never")]).await;
    let session =
        Session::new(route(provider_c.url().to_owned()), Client::new().unwrap())
            .with_sink(Arc::new(log));
    let mut hc = Harness::new(
        session,
        Arc::new(keel_tools::builtin::registry()),
        Workspace::open(dir.path()).unwrap(),
    );
    hc.cancellation_token().cancel();
    assert_eq!(hc.run("stop", |_| {}).await.unwrap().stop, RunStop::Cancelled);
    let text = std::fs::read_to_string(&log_path).unwrap();
    assert!(
        text.contains(r#""type":"result""#) && text.contains(r#""stop":"cancelled""#),
        "{text}"
    );
}
