//! The CLI chat path must advertise the registry's tools and run what the
//! model asks for.
//!
//! `chat` builds its harness without touching the session's tool list, so this
//! test points the NeuralWatt route at a faux provider and checks the encoded
//! request plus the tool execution that follows it. A second test covers the
//! `--resume` branch, which builds the session from a stored log.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

#[cfg(unix)]
use keel_core::VERIFY_PROMPT_PREFIX;
use keel_core::{
    COMPACTION_PROMPT, DEFAULT_SYSTEM_PROMPT, SUMMARY_PREFIX, SYSTEM_PROMPT_SEPARATOR, SessionLog,
    SessionMeta,
};
use keel_llm_types::CachePolicy;
use keel_testkit::{Chunk, FauxProvider, Turn};
use serde_json::Value;
use tokio::process::Command;

fn tool_turn(id: &str, name: &str, arguments: &str) -> Turn {
    let arguments = serde_json::to_string(arguments).unwrap();
    Turn::sse(vec![
        Chunk::text(format!(
            "data: {{\"model\":\"deepseek-v4.1-flash\",\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"{id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{arguments}}}}}]}},\"finish_reason\":null}}]}}\n\n"
        )),
        Chunk::text(
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        ),
        Chunk::text("data: [DONE]\n\n"),
    ])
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

fn command(data: &Path, provider: &FauxProvider) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_keel"));
    command
        .env("KEEL_NEURALWATT_BASE_URL", provider.url())
        .env("NEURALWATT_API_KEY", "test-key")
        .env("KEEL_DATA_DIR", data)
        .env("KEEL_CATALOG", data.join("absent-catalog.toml"))
        // Skill discovery also reads the user skills directory. Point home at
        // the empty data dir so a developer's Claude or Codex skills do not
        // change the prompt or the tool list these tests pin.
        .env("HOME", data)
        .env("USERPROFILE", data)
        .env_remove("KEEL_CACHE")
        .env_remove("KEEL_JOBS")
        .env_remove("KEEL_TASK_DEADLINE_MS")
        .env_remove("KEEL_STALL_NO_PROGRESS_TURNS")
        .env_remove("KEEL_STALL_REPEATED_CALLS")
        .env_remove("KEEL_STALL_UNSHRUNK_TEST_RUNS")
        .env_remove("KEEL_STALL_RESERVE_TURNS")
        .env_remove("KEEL_STALL_PREMATURE_FINISH")
        .env_remove("KEEL_STALL_EXPECT_TESTS")
        .env_remove("KEEL_SANDBOX")
        .env_remove("KEEL_SANDBOX_STRICT")
        .env_remove("KEEL_PLAN")
        .env_remove("KEEL_TOOL_MODE")
        .env_remove("KEEL_HOOKS")
        .env_remove("KEEL_SUBAGENTS")
        .env_remove("KEEL_SUBAGENT_MAX_DEPTH")
        .env_remove("KEEL_NO_INSTRUCTIONS");
    command
}

fn chat_args(workspace: &Path, prompt: &str) -> Vec<String> {
    vec![
        "chat".to_owned(),
        "neuralwatt/deepseek-v4.1-flash".to_owned(),
        "--workspace".to_owned(),
        workspace.display().to_string(),
        "--yes".to_owned(),
        "--prompt".to_owned(),
        prompt.to_owned(),
    ]
}

fn tool_names(body: &Value) -> Vec<&str> {
    body["tools"]
        .as_array()
        .expect("the request advertises tools")
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .collect()
}

#[cfg(unix)]
fn tool_results(body: &Value) -> Vec<&str> {
    body["messages"]
        .as_array()
        .expect("the request has messages")
        .iter()
        .filter(|message| message["role"] == "tool")
        .filter_map(|message| message["content"].as_str())
        .collect()
}

const BUILTIN_TOOLS: [&str; 8] = [
    "apply_patch",
    "bash",
    "edit",
    "glob",
    "read",
    "search",
    "view_image",
    "write",
];

fn system_text(body: &Value) -> Option<&str> {
    body["messages"].as_array()?.iter().find_map(|message| {
        (message["role"] == "system")
            .then(|| message["content"].as_str())
            .flatten()
    })
}

fn seed_session(
    data: &Path,
    workspace: &Path,
    system: Option<String>,
) -> keel_core::SessionSummary {
    let directory = keel_core::store::project_dir(data, workspace);
    let meta = SessionMeta::new(
        "resume-test",
        "neuralwatt",
        "deepseek-v4.1-flash",
        "openai-chat",
    )
    .workspace(workspace.display().to_string())
    .system(system);
    SessionLog::create(&directory, &meta).expect("seed the session log");
    keel_core::store::latest(&directory).expect("the seeded session is listed")
}

#[tokio::test]
async fn chat_advertises_and_runs_the_builtin_tools() {
    let write = serde_json::json!({
        "path": "hello.py",
        "content": "print('hello from keel')\n",
    })
    .to_string();
    let bash = serde_json::json!({"command": "true"}).to_string();
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "write", &write),
        tool_turn("call_2", "bash", &bash),
        answer_turn("done"),
    ])
    .await;

    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args([
            "chat",
            "neuralwatt/deepseek-v4.1-flash",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--tool-mode",
            "direct",
            "--yes",
            "--max-turns",
            "8",
            "--prompt",
            "create hello.py",
        ])
        .output()
        .await
        .expect("run keel chat");

    assert!(
        output.status.success(),
        "keel chat failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let hello = workspace.path().join("hello.py");
    assert_eq!(
        std::fs::read_to_string(&hello).expect("the write tool created hello.py"),
        "print('hello from keel')\n"
    );

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 3, "write, bash and the final answer");
    let body = requests[0].json();
    assert_eq!(tool_names(&body), BUILTIN_TOOLS);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("[tool] write:"), "{stderr}");
    assert!(stderr.contains("[tool] bash:"), "{stderr}");
    assert!(stderr.contains("[write ok] wrote 25 bytes"), "{stderr}");
    assert!(stderr.contains("[bash ok] exit: 0"), "{stderr}");
    assert!(
        !stderr.contains('\r') && !stderr.contains('\x1b'),
        "piped stderr carries no indicator control bytes: {stderr:?}"
    );
    assert!(
        !stderr.contains("waiting for model") && !stderr.contains("running bash"),
        "piped stderr carries no indicator labels: {stderr:?}"
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("done"), "{stdout}");
    assert!(stdout.contains("[end] turns 3"), "{stdout}");
    assert!(
        !stdout.contains('\r') && !stdout.contains('\x1b'),
        "piped stdout carries no indicator control bytes: {stdout:?}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn chat_sandbox_edits_the_workspace_and_refuses_an_outside_write() {
    let escape = std::path::PathBuf::from("/tmp/keel-escape-chat");
    let _ = std::fs::remove_file(&escape);
    let write = serde_json::json!({
        "path": "edited.txt",
        "content": "from-write\n",
    })
    .to_string();
    let bash = serde_json::json!({
        "command": "printf 'from-bash\\n' > from-bash.txt; printf 'no\\n' > /tmp/keel-escape-chat"
    })
    .to_string();
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "write", &write),
        tool_turn("call_2", "bash", &bash),
        answer_turn("done"),
    ])
    .await;

    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut args = chat_args(workspace.path(), "edit a file and try an outside write");
    args.push("--sandbox".to_owned());
    args.extend(["--tool-mode".to_owned(), "direct".to_owned()]);

    let output = command(data.path(), &provider)
        .args(&args)
        .output()
        .await
        .expect("run keel chat");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "keel chat --sandbox failed:\n{stderr}"
    );

    assert_eq!(
        std::fs::read_to_string(workspace.path().join("edited.txt")).unwrap(),
        "from-write\n"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("from-bash.txt")).unwrap(),
        "from-bash\n"
    );
    assert!(
        !escape.exists(),
        "keel chat --sandbox created /tmp/keel-escape-chat"
    );

    let requests = provider.requests().await;
    assert!(requests.len() >= 3, "write, bash, and the final answer");
    let final_request = requests[2].json();
    let bash_result = tool_results(&final_request)
        .into_iter()
        .find(|result| result.contains("/tmp/keel-escape-chat"))
        .unwrap_or_else(|| panic!("the bash result should name the denied path:\n{final_request}"));
    assert!(
        bash_result.contains("Permission denied") || bash_result.contains("exit:"),
        "{bash_result}"
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("done"),
        "the session should continue after the denied open:\n{stdout}\n{stderr}"
    );
    let _ = std::fs::remove_file(&escape);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn chat_sandbox_scrubs_inherited_provider_credentials_from_bash() {
    let bash = serde_json::json!({
        "command": "printf 'openai=%s anthropic=%s\\n' \"${OPENAI_API_KEY:-unset}\" \"${ANTHROPIC_API_KEY:-unset}\""
    })
    .to_string();
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "bash", &bash),
        answer_turn("checked"),
    ])
    .await;

    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut args = chat_args(workspace.path(), "check env scrubbing");
    args.push("--sandbox".to_owned());
    args.extend(["--tool-mode".to_owned(), "direct".to_owned()]);

    let output = command(data.path(), &provider)
        .env("OPENAI_API_KEY", "sk-secret-must-not-leak")
        .env("ANTHROPIC_API_KEY", "sk-ant-secret-must-not-leak")
        .args(&args)
        .output()
        .await
        .expect("run keel chat");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "keel chat --sandbox failed:\n{stderr}"
    );

    let requests = provider.requests().await;
    assert!(requests.len() >= 2, "bash and final answer");
    let final_request = requests[1].json();
    let bash_result = tool_results(&final_request)
        .into_iter()
        .find(|result| result.contains("openai="))
        .unwrap_or_else(|| panic!("missing bash result:\n{final_request}"));
    assert!(
        bash_result.contains("openai=unset anthropic=unset"),
        "provider credentials leaked into sandboxed bash:\n{bash_result}"
    );
    assert!(
        !bash_result.contains("sk-secret-must-not-leak")
            && !bash_result.contains("sk-ant-secret-must-not-leak"),
        "secret value appeared in bash output:\n{bash_result}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn chat_test_loop_injects_one_verification_prompt() {
    let provider = FauxProvider::start(vec![
        answer_turn("done"),
        answer_turn("Changed app.py; ran the test; nothing unverified."),
    ])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let mut args = chat_args(workspace.path(), "fix the bug");
    args.push("--test-loop".to_owned());

    let output = command(data.path(), &provider)
        .args(&args)
        .output()
        .await
        .expect("run keel chat");
    assert!(
        output.status.success(),
        "keel chat failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("[verify] asking for the final summary"),
        "{stderr}"
    );
    assert_eq!(provider.request_count().await, 2);

    let requests = provider.requests().await;
    let second = requests[1].json().to_string();
    assert!(
        second.contains(VERIFY_PROMPT_PREFIX),
        "the model sees the reminder: {second}"
    );
}

#[cfg(unix)]
fn failing_test_workspace(script: &str) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;

    let workspace = tempfile::tempdir().unwrap();
    let path = workspace.path().join("test.py");
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    workspace
}

#[cfg(unix)]
#[tokio::test]
async fn chat_verify_message_does_not_call_an_unparsed_failure_zero_failures() {
    let provider = FauxProvider::start(vec![
        tool_turn(
            "call_1",
            "bash",
            &serde_json::json!({"command": "./test.py"}).to_string(),
        ),
        answer_turn("I ran it."),
        answer_turn("Done."),
    ])
    .await;
    let workspace = failing_test_workspace("#!/bin/sh\necho 'FAILED (errors=1)'\nexit 1\n");
    let data = tempfile::tempdir().unwrap();
    let mut args = chat_args(workspace.path(), "fix the bug");
    args.push("--test-loop".to_owned());
    args.extend(["--tool-mode".to_owned(), "direct".to_owned()]);

    let output = command(data.path(), &provider)
        .args(&args)
        .output()
        .await
        .expect("run keel chat");
    assert!(
        output.status.success(),
        "keel chat failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("the last run failed without a parsed failure list"),
        "{stderr}"
    );
    assert!(!stderr.contains("0 failing test(s)"), "{stderr}");
}

#[cfg(unix)]
#[tokio::test]
async fn chat_verify_message_keeps_the_parsed_failure_count() {
    let provider = FauxProvider::start(vec![
        tool_turn(
            "call_1",
            "bash",
            &serde_json::json!({"command": "./test.py"}).to_string(),
        ),
        answer_turn("I ran it."),
        answer_turn("Done."),
    ])
    .await;
    let workspace =
        failing_test_workspace("#!/bin/sh\necho 'FAILED test_widget - assert 1 == 2'\nexit 1\n");
    let data = tempfile::tempdir().unwrap();
    let mut args = chat_args(workspace.path(), "fix the bug");
    args.push("--test-loop".to_owned());
    args.extend(["--tool-mode".to_owned(), "direct".to_owned()]);

    let output = command(data.path(), &provider)
        .args(&args)
        .output()
        .await
        .expect("run keel chat");
    assert!(
        output.status.success(),
        "keel chat failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("1 failing test(s)"), "{stderr}");
    assert!(
        !stderr.contains("without a parsed failure list"),
        "{stderr}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn chat_with_jobs_runs_a_background_job_through_the_harness() {
    let start = serde_json::json!({
        "action": "start",
        "command": "sleep 30",
        "timeout_ms": 60000
    })
    .to_string();
    let poll = serde_json::json!({"action": "poll", "job": 1}).to_string();
    let kill = serde_json::json!({"action": "kill", "job": 1}).to_string();
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "jobs", &start),
        tool_turn("call_2", "jobs", &poll),
        tool_turn("call_3", "jobs", &kill),
        answer_turn("jobs done"),
    ])
    .await;

    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let output = command(data.path(), &provider)
        .args([
            "chat",
            "neuralwatt/deepseek-v4.1-flash",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--tool-mode",
            "direct",
            "--jobs",
            "--yes",
            "--max-turns",
            "8",
            "--prompt",
            "run a job",
        ])
        .output()
        .await
        .expect("run keel chat");

    assert!(
        output.status.success(),
        "keel chat failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 4, "three job calls and the answer");
    assert!(tool_names(&requests[0].json()).contains(&"jobs"));

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("[tool] jobs: jobs start: sleep 30"),
        "{stderr}"
    );
    assert!(stderr.contains("[jobs ok] job: 1"), "{stderr}");
    assert!(stderr.contains("[tool] jobs: jobs kill 1"), "{stderr}");
    assert!(stderr.contains("state: killed"), "{stderr}");
}

#[tokio::test]
async fn resumed_chat_advertises_the_builtin_tools() {
    let provider = FauxProvider::start(vec![answer_turn("done")]).await;

    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let directory = keel_core::store::project_dir(data.path(), workspace.path());
    let meta = SessionMeta::new(
        "resume-test",
        "neuralwatt",
        "deepseek-v4.1-flash",
        "openai-chat",
    )
    .workspace(workspace.path().display().to_string());
    SessionLog::create(&directory, &meta).expect("seed the session log");

    let output = command(data.path(), &provider)
        .args([
            "chat",
            "--resume",
            "last",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--yes",
            "--max-turns",
            "8",
            "--prompt",
            "hello",
        ])
        .output()
        .await
        .expect("run keel chat --resume");

    assert!(
        output.status.success(),
        "keel chat --resume failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 1, "the resumed turn");
    let body = requests[0].json();
    assert_eq!(tool_names(&body), BUILTIN_TOOLS);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("resumed resume-test"), "{stderr}");
}

#[tokio::test]
async fn chat_code_mode_runs_by_default_and_resumes_with_a_direct_override() {
    let arguments = serde_json::json!({
        "code": r#"const r = tool("read", { path: "fixture.txt" }); r.text.includes("sample") ? "found" : "missing""#
    });
    let provider = FauxProvider::start(vec![
        tool_turn("script_one", "script", &arguments.to_string()),
        answer_turn("done"),
        answer_turn("resumed"),
        answer_turn("direct"),
    ])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("fixture.txt"), "sample\n").unwrap();
    let first = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "inspect"))
        .output()
        .await
        .unwrap();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let resume = [
        "chat",
        "--resume",
        "last",
        "--workspace",
        workspace.path().to_str().unwrap(),
        "--yes",
        "--prompt",
        "continue",
    ];
    for extra in [&[][..], &["--tool-mode", "direct"][..]] {
        let output = command(data.path(), &provider)
            .args(resume)
            .args(extra)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let requests = provider.requests().await;
    assert_eq!(requests.len(), 4);
    assert!(requests[1].json()["messages"].as_array().unwrap().iter()
        .any(|message| message["tool_call_id"] == "script_one" && message["content"] == "found"));
    for index in [0, 1, 2] {
        let body = requests[index].json();
        assert_eq!(tool_names(&body), ["view_image", "script"]);
    }
    assert_eq!(tool_names(&requests[3].json()), BUILTIN_TOOLS);
}

#[cfg(unix)]
#[tokio::test]
async fn chat_keeps_the_bash_directory_between_tool_calls() {
    let provider = FauxProvider::start(vec![
        tool_turn(
            "call_1",
            "bash",
            &serde_json::json!({"command": "mkdir -p sub && cd sub && pwd"}).to_string(),
        ),
        tool_turn(
            "call_2",
            "bash",
            &serde_json::json!({"command": "pwd"}).to_string(),
        ),
        answer_turn("done"),
    ])
    .await;

    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let output = command(data.path(), &provider)
        .args([
            "chat",
            "neuralwatt/deepseek-v4.1-flash",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--tool-mode",
            "direct",
            "--yes",
            "--max-turns",
            "8",
            "--prompt",
            "change directory",
        ])
        .output()
        .await
        .expect("run keel chat");

    assert!(
        output.status.success(),
        "keel chat failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 3, "two bash calls and the final answer");

    let description = requests[0].json()["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["function"]["name"] == "bash")
        .and_then(|tool| tool["function"]["description"].as_str())
        .expect("the bash tool is advertised")
        .to_owned();
    assert!(
        description.contains("working directory persists between calls"),
        "the model is not told that the directory persists: {description}"
    );

    let body = requests[2].json();
    let results = tool_results(&body);
    assert_eq!(results.len(), 2, "one result per bash call");
    assert!(
        results[1].contains("/sub"),
        "the second bash call did not start in the first call's directory:\n{}",
        results[1]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn resumed_chat_starts_bash_in_the_recorded_directory() {
    let provider = FauxProvider::start(vec![
        tool_turn(
            "call_1",
            "bash",
            &serde_json::json!({"command": "pwd"}).to_string(),
        ),
        answer_turn("done"),
    ])
    .await;

    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::create_dir(workspace.path().join("recorded")).unwrap();
    let recorded = std::fs::canonicalize(workspace.path().join("recorded")).unwrap();
    let directory = keel_core::store::project_dir(data.path(), workspace.path());
    let meta = SessionMeta::new(
        "resume-test",
        "neuralwatt",
        "deepseek-v4.1-flash",
        "openai-chat",
    )
    .workspace(workspace.path().display().to_string());
    let log = SessionLog::create(&directory, &meta).expect("seed the session log");
    log.append_bash_cwd(&recorded)
        .expect("record the directory");

    let output = command(data.path(), &provider)
        .args([
            "chat",
            "--resume",
            "last",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--yes",
            "--max-turns",
            "8",
            "--prompt",
            "where am i",
        ])
        .output()
        .await
        .expect("run keel chat --resume");

    assert!(
        output.status.success(),
        "keel chat --resume failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 2, "the bash call and the final answer");
    let body = requests[1].json();
    let results = tool_results(&body);
    assert_eq!(results.len(), 1);
    assert!(
        results[0].ends_with(&recorded.display().to_string()),
        "the resumed run did not start in the recorded directory:\n{}",
        results[0]
    );
}

async fn run_chat(
    provider: &FauxProvider,
    data: &Path,
    workspace: &Path,
    extra: &[&str],
) -> std::process::Output {
    let mut command = command(data, provider);
    command.args([
        "chat",
        "neuralwatt/deepseek-v4.1-flash",
        "--workspace",
        workspace.to_str().unwrap(),
        "--yes",
        "--max-turns",
        "8",
        "--prompt",
        "hello",
    ]);
    command.args(extra);
    command.output().await.expect("run keel chat")
}

#[tokio::test]
async fn a_closed_stdout_stops_the_run() {
    let provider = FauxProvider::start(vec![answer_turn("done")]).await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let mut child = command(data.path(), &provider)
        .args([
            "chat",
            "neuralwatt/deepseek-v4.1-flash",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--yes",
            "--prompt",
            "hello",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn keel chat");
    drop(child.stdout.take());

    let output = child.wait_with_output().await.expect("wait for keel chat");
    assert!(
        !output.status.success(),
        "a closed stdout stops the run:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("failed printing to stdout"),
        "the write failure is reported: {stderr}"
    );
}

#[tokio::test]
async fn chat_sends_and_records_the_default_prompt() {
    let provider = FauxProvider::start(vec![answer_turn("done")]).await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let output = run_chat(&provider, data.path(), workspace.path(), &[]).await;
    assert!(
        output.status.success(),
        "keel chat failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = provider.requests().await;
    let body = requests[0].json();
    let sent = system_text(&body).expect("system prompt sent");
    assert!(
        sent.starts_with(DEFAULT_SYSTEM_PROMPT.trim_end())
            && sent.contains("Tool routing (code mode):"),
        "the request carries the default prompt plus code-mode routing: {sent}"
    );

    let directory = keel_core::store::project_dir(data.path(), workspace.path());
    let summary = keel_core::store::latest(&directory).expect("the session is logged");
    assert_eq!(
        summary.meta.system.as_deref(),
        Some(DEFAULT_SYSTEM_PROMPT),
        "the header records the prompt exactly as sent"
    );
}

#[tokio::test]
async fn chat_appends_system_text_to_the_default() {
    let provider = FauxProvider::start(vec![answer_turn("done")]).await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let output = run_chat(
        &provider,
        data.path(),
        workspace.path(),
        &["--system", "Answer in haiku."],
    )
    .await;
    assert!(
        output.status.success(),
        "keel chat failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let expected = format!("{DEFAULT_SYSTEM_PROMPT}{SYSTEM_PROMPT_SEPARATOR}Answer in haiku.");
    let requests = provider.requests().await;
    let body = requests[0].json();
    let sent = system_text(&body).expect("system prompt sent");
    assert!(
        sent.starts_with(&expected) && sent.contains("Tool routing (code mode):"),
        "--system appends after the default before code-mode routing: {sent}"
    );

    let directory = keel_core::store::project_dir(data.path(), workspace.path());
    let summary = keel_core::store::latest(&directory).expect("the session is logged");
    assert_eq!(
        summary.meta.system.as_deref(),
        Some(expected.as_str()),
        "the header records the effective prompt, not just the appended text"
    );
}

#[tokio::test]
async fn resumed_chat_keeps_the_recorded_prompt_without_the_default() {
    let provider = FauxProvider::start(vec![answer_turn("done")]).await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    seed_session(
        data.path(),
        workspace.path(),
        Some("stored prompt".to_owned()),
    );

    let output = command(data.path(), &provider)
        .args([
            "chat",
            "--resume",
            "last",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--yes",
            "--prompt",
            "hello",
        ])
        .output()
        .await
        .expect("run keel chat --resume");
    assert!(
        output.status.success(),
        "keel chat --resume failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = provider.requests().await;
    assert_eq!(
        system_text(&requests[0].json()),
        Some("stored prompt"),
        "resume uses the header prompt as-is"
    );
}

#[tokio::test]
async fn resumed_chat_appends_system_text_to_the_recorded_prompt() {
    let provider = FauxProvider::start(vec![answer_turn("done")]).await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    seed_session(
        data.path(),
        workspace.path(),
        Some("stored prompt".to_owned()),
    );

    let output = command(data.path(), &provider)
        .args([
            "chat",
            "--resume",
            "last",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--yes",
            "--prompt",
            "hello",
            "--system",
            "Answer in haiku.",
        ])
        .output()
        .await
        .expect("run keel chat --resume --system");
    assert!(
        output.status.success(),
        "keel chat --resume --system failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let expected = format!("stored prompt{SYSTEM_PROMPT_SEPARATOR}Answer in haiku.");
    let requests = provider.requests().await;
    assert_eq!(
        system_text(&requests[0].json()),
        Some(expected.as_str()),
        "--system appends to the stored prompt and never re-adds the default"
    );

    let directory = keel_core::store::project_dir(data.path(), workspace.path());
    let summary = keel_core::store::latest(&directory).expect("the session is still listed");
    assert_eq!(
        summary.meta.system.as_deref(),
        Some("stored prompt"),
        "the append-only header keeps the original prompt"
    );
}

#[tokio::test]
async fn a_legacy_session_without_a_prompt_sends_no_system_message() {
    let provider = FauxProvider::start(vec![answer_turn("done")]).await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    seed_session(data.path(), workspace.path(), None);

    let output = command(data.path(), &provider)
        .args([
            "chat",
            "--resume",
            "last",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--yes",
            "--prompt",
            "hello",
        ])
        .output()
        .await
        .expect("run keel chat --resume");
    assert!(
        output.status.success(),
        "keel chat --resume failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = provider.requests().await;
    assert_eq!(
        system_text(&requests[0].json()),
        None,
        "resume does not inject the default into a legacy transcript"
    );
}

#[tokio::test]
async fn a_legacy_session_without_a_prompt_takes_system_text_alone() {
    let provider = FauxProvider::start(vec![answer_turn("done")]).await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    seed_session(data.path(), workspace.path(), None);

    let output = command(data.path(), &provider)
        .args([
            "chat",
            "--resume",
            "last",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--yes",
            "--prompt",
            "hello",
            "--system",
            "Only this.",
        ])
        .output()
        .await
        .expect("run keel chat --resume --system");
    assert!(
        output.status.success(),
        "keel chat --resume --system failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = provider.requests().await;
    assert_eq!(
        system_text(&requests[0].json()),
        Some("Only this."),
        "a legacy session appends to nothing rather than gaining the default"
    );
}

#[tokio::test]
async fn chat_compacts_a_long_session_and_prints_one_status_line() {
    let provider = FauxProvider::start(vec![
        answer_turn_with_usage("one", 700_000, 1_000),
        answer_turn_with_usage("handoff: the first prompt is done", 120, 30),
        answer_turn_with_usage("two", 500, 20),
    ])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let first = command(data.path(), &provider)
        .args([
            "chat",
            "neuralwatt/deepseek-v4.1-flash",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--yes",
            "--prompt",
            "first",
        ])
        .output()
        .await
        .expect("run keel chat");
    assert!(
        first.status.success(),
        "keel chat failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );

    // The deepseek entry has a 1,048,560-token window and a 393,216-token
    // output limit, so 700,000 + 1,000 + 393,216 crosses the window.
    let second = command(data.path(), &provider)
        .args([
            "chat",
            "--resume",
            "last",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--yes",
            "--prompt",
            "second",
        ])
        .output()
        .await
        .expect("run keel chat --resume");
    assert!(
        second.status.success(),
        "keel chat --resume failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr)
    );
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        stderr.contains("[compact] threshold: 2 -> 2 messages (1 kept user)"),
        "one status line on stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("| memory 0 B~0 tok, 0 files, 0 commands, 1 compactions"),
        "the status line carries bounded memory counters:\n{stderr}"
    );
    let stdout = String::from_utf8_lossy(&second.stdout);
    assert!(
        stdout.contains("| compact in 120 out 30"),
        "the summary usage is on the final usage line:\n{stdout}"
    );

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 3, "first turn, summary, resumed turn");
    let summary = requests[1].json();
    assert_eq!(
        summary.get("tools"),
        None,
        "the summarizer is offered no tools"
    );
    let summary_messages = summary["messages"].as_array().unwrap();
    assert_eq!(
        summary_messages.last().unwrap()["content"].as_str(),
        Some(COMPACTION_PROMPT)
    );

    let compacted = requests[2].json();
    let texts: Vec<&str> = compacted["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_str())
        .collect();
    assert!(
        texts.iter().any(|text| text.starts_with(SUMMARY_PREFIX)),
        "{texts:?}"
    );
    assert_eq!(
        texts.iter().filter(|text| **text == "second").count(),
        1,
        "the user input is not duplicated: {texts:?}"
    );

    let directory = keel_core::store::project_dir(data.path(), workspace.path());
    let session = keel_core::store::latest(&directory).expect("the session is logged");
    let path = session.path(&directory);
    let raw = std::fs::read_to_string(&path).expect("read the log");
    assert!(
        raw.contains("\"type\":\"compaction\""),
        "the log has a compaction record"
    );
    assert!(
        raw.contains("\"working_memory\"") && raw.contains("\"compactions_so_far\":1"),
        "the compaction record carries working memory and counters: {raw}"
    );
    let (_, messages) = keel_core::store::read(&path).expect("the resolved view");
    assert!(
        messages
            .iter()
            .any(|message| message.text().starts_with(SUMMARY_PREFIX))
    );
}

#[tokio::test]
async fn chat_prints_paid_summary_usage_when_the_run_fails() {
    let provider = FauxProvider::start(vec![
        answer_turn_with_usage("one", 700_000, 1_000),
        answer_turn_with_usage("handoff: paid before the failure", 120, 30),
        Turn::text(400, "invalid request"),
    ])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let first = command(data.path(), &provider)
        .args([
            "chat",
            "neuralwatt/deepseek-v4.1-flash",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--yes",
            "--prompt",
            "first",
        ])
        .output()
        .await
        .expect("run keel chat");
    assert!(
        first.status.success(),
        "keel chat failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr)
    );

    let second = command(data.path(), &provider)
        .args([
            "chat",
            "--resume",
            "last",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--yes",
            "--prompt",
            "second",
        ])
        .output()
        .await
        .expect("run keel chat --resume");
    assert!(
        !second.status.success(),
        "the main request failed after the summary"
    );
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        stderr.contains("[compact] summary usage paid before the run failed: in 120 out 30"),
        "the paid summary usage is printed before the error:\n{stderr}"
    );
    assert_eq!(
        provider.requests().await.len(),
        3,
        "first turn, summary, failed resumed turn"
    );
}

#[tokio::test]
async fn cache_defaults_to_auto_and_sends_the_openai_key() {
    let provider = FauxProvider::start(vec![answer_turn("ok")]).await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "hello"))
        .output()
        .await
        .expect("run keel chat");
    assert!(
        output.status.success(),
        "keel chat failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = provider.requests().await;
    let key = requests[0].json()["prompt_cache_key"]
        .as_str()
        .expect("auto sends prompt_cache_key")
        .to_owned();
    assert!(key.starts_with("keel-v1-"), "{key}");
}

#[tokio::test]
async fn cache_none_flag_strips_the_openai_key() {
    let provider = FauxProvider::start(vec![answer_turn("ok")]).await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let mut args = chat_args(workspace.path(), "hello");
    args.extend(["--cache".to_owned(), "none".to_owned()]);
    let output = command(data.path(), &provider)
        .args(&args)
        .output()
        .await
        .expect("run keel chat");
    assert!(
        output.status.success(),
        "keel chat failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = provider.requests().await;
    assert!(requests[0].json().get("prompt_cache_key").is_none());
}

#[tokio::test]
async fn cache_none_from_the_environment_strips_the_openai_key() {
    let provider = FauxProvider::start(vec![answer_turn("ok")]).await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .env("KEEL_CACHE", "none")
        .args(chat_args(workspace.path(), "hello"))
        .output()
        .await
        .expect("run keel chat");
    assert!(
        output.status.success(),
        "keel chat failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = provider.requests().await;
    assert!(requests[0].json().get("prompt_cache_key").is_none());
}

#[tokio::test]
async fn cache_flag_wins_over_the_environment() {
    let provider = FauxProvider::start(vec![answer_turn("ok")]).await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let mut args = chat_args(workspace.path(), "hello");
    args.extend(["--cache".to_owned(), "auto".to_owned()]);
    let output = command(data.path(), &provider)
        .env("KEEL_CACHE", "none")
        .args(&args)
        .output()
        .await
        .expect("run keel chat");
    assert!(
        output.status.success(),
        "keel chat failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = provider.requests().await;
    assert!(requests[0].json().get("prompt_cache_key").is_some());
}

#[tokio::test]
async fn a_resumed_session_keeps_the_recorded_cache_policy() {
    let provider = FauxProvider::start(vec![answer_turn("ok"), answer_turn("again")]).await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let mut first_args = chat_args(workspace.path(), "hello");
    first_args.extend(["--cache".to_owned(), "none".to_owned()]);
    let first = command(data.path(), &provider)
        .args(&first_args)
        .output()
        .await
        .expect("run keel chat");
    assert!(
        first.status.success(),
        "the first run failed:\n{}",
        String::from_utf8_lossy(&first.stderr)
    );

    let directory = keel_core::store::project_dir(data.path(), workspace.path());
    let stored = keel_core::store::latest(&directory).expect("the session was stored");
    assert_eq!(stored.meta.cache, Some(CachePolicy::None));

    let second = command(data.path(), &provider)
        .args([
            "chat",
            "--resume",
            "last",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--yes",
            "--prompt",
            "again",
        ])
        .output()
        .await
        .expect("run keel chat --resume");
    assert!(
        second.status.success(),
        "the resumed run failed:\n{}",
        String::from_utf8_lossy(&second.stderr)
    );

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 2, "the first turn and the resumed turn");
    assert!(
        requests[1].json().get("prompt_cache_key").is_none(),
        "resume must not re-enable the key after --cache none"
    );
}

#[tokio::test]
async fn a_cache_flag_overrides_the_policy_stored_on_resume() {
    let provider = FauxProvider::start(vec![answer_turn("ok")]).await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let directory = keel_core::store::project_dir(data.path(), workspace.path());
    let meta = SessionMeta::new(
        "resume-cache",
        "neuralwatt",
        "deepseek-v4.1-flash",
        "openai-chat",
    )
    .workspace(workspace.path().display().to_string())
    .cache(Some(CachePolicy::None));
    SessionLog::create(&directory, &meta).expect("seed the session log");

    let output = command(data.path(), &provider)
        .args([
            "chat",
            "--resume",
            "last",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--yes",
            "--cache",
            "auto",
            "--prompt",
            "hello",
        ])
        .output()
        .await
        .expect("run keel chat --resume");
    assert!(
        output.status.success(),
        "the resumed run failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = provider.requests().await;
    assert!(
        requests[0].json().get("prompt_cache_key").is_some(),
        "--cache auto overrides the stored none for this run"
    );
}

#[tokio::test]
async fn a_stalled_provider_stream_reports_a_timeout_instead_of_hanging() {
    let provider = FauxProvider::start(vec![Turn::stalled()]).await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let output = tokio::time::timeout(
        Duration::from_secs(10),
        command(data.path(), &provider)
            .env("KEEL_STREAM_IDLE_TIMEOUT_SECS", "1")
            .args(chat_args(workspace.path(), "hello"))
            .args(["--max-attempts", "1"])
            .output(),
    )
    .await
    .expect("the stalled stream must not hang the CLI")
    .expect("run keel chat");

    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        text.contains("timeout: no data from the provider for 1s"),
        "the timeout reaches the user: {text}"
    );
    assert_eq!(provider.request_count().await, 1);
}

/// A workspace with one commit, so `git status --short` is meaningful.
fn git_workspace() -> tempfile::TempDir {
    let workspace = tempfile::tempdir().unwrap();
    let git = |arguments: &[&str]| {
        let output = std::process::Command::new("git")
            .args(["-C", workspace.path().to_str().unwrap()])
            .args(arguments)
            .output()
            .expect("run git for the test workspace");
        assert!(
            output.status.success(),
            "git {arguments:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "commit.gpgsign", "false"]);
    std::fs::write(workspace.path().join("app.py"), "value = 1\n").unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-qm", "base"]);
    workspace
}

#[tokio::test]
async fn require_changes_fails_a_run_that_leaves_the_workspace_clean() {
    let provider = FauxProvider::start(vec![answer_turn("nothing to change")]).await;
    let workspace = git_workspace();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "change app.py"))
        .arg("--require-changes")
        .output()
        .await
        .expect("run keel chat --require-changes");

    assert!(
        !output.status.success(),
        "an unchanged workspace must fail:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(3), "the adapter reads exit 3");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--require-changes: no changes in the workspace"),
        "{stderr}"
    );
    assert!(stderr.contains("retry once"), "{stderr}");
}

#[tokio::test]
async fn require_changes_passes_when_the_run_writes_a_file() {
    let script = serde_json::json!({
        "code": r#"tools.write({ path: "hello.py", content: "print('hello from keel')\n" }).text"#,
    })
    .to_string();
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "script", &script),
        answer_turn("done"),
    ])
    .await;
    let workspace = git_workspace();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "create hello.py"))
        .arg("--require-changes")
        .output()
        .await
        .expect("run keel chat --require-changes");

    assert!(
        output.status.success(),
        "a new file satisfies --require-changes:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(workspace.path().join("hello.py").is_file());
}

#[tokio::test]
async fn budget_discipline_reports_a_premature_finish_with_counters() {
    let provider = FauxProvider::start(vec![answer_turn("nothing to change")]).await;
    let workspace = git_workspace();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "fix app.py"))
        .arg("--budget-discipline")
        .output()
        .await
        .expect("run keel chat --budget-discipline");

    assert!(
        !output.status.success(),
        "a premature finish must not exit successfully:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("[premature_finish_no_changes] turns 1"),
        "{stdout}"
    );
    assert!(stdout.contains("[budget] mutations=0"), "{stdout}");
    assert!(
        stdout.contains("[stop] premature_finish_no_changes: premature finish (no_changes):"),
        "{stdout}"
    );
}

#[tokio::test]
async fn budget_discipline_with_expect_tests_rejects_an_unverified_mutation() {
    let script = serde_json::json!({
        "code": r#"tools.write({ path: "hello.py", content: "print('hello')\n" }).text"#,
    })
    .to_string();
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "script", &script),
        answer_turn("done"),
    ])
    .await;
    let workspace = git_workspace();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "create hello.py"))
        .args(["--budget-discipline", "--expect-tests"])
        .output()
        .await
        .expect("run keel chat --expect-tests");

    assert!(
        !output.status.success(),
        "the file changed, but the requested verification did not run:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("[premature_finish_no_test] turns 2"),
        "{stdout}"
    );
    assert!(stdout.contains("[budget] mutations=1"), "{stdout}");
    assert!(
        stdout.contains(
            "[stop] premature_finish_no_test: premature finish (no_visible_test): the model changed"
        ),
        "{stdout}"
    );
}

#[tokio::test]
async fn budget_discipline_keeps_require_changes_exit_three_for_no_changes() {
    let provider = FauxProvider::start(vec![answer_turn("nothing to change")]).await;
    let workspace = git_workspace();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "change app.py"))
        .args(["--budget-discipline", "--require-changes"])
        .output()
        .await
        .expect("run keel chat with both switches");

    assert_eq!(output.status.code(), Some(3), "the adapter reads exit 3");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--require-changes: no changes in the workspace"),
        "{stderr}"
    );
}

#[tokio::test]
async fn budget_discipline_honours_a_stall_env_override() {
    let script = serde_json::json!({"code": r#"tools.read({ path: "a.txt" }).text"#}).to_string();
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "script", &script),
        tool_turn("call_2", "script", &script),
        answer_turn("not reached"),
    ])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("a.txt"), "same\n").unwrap();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "find the bug"))
        .args(["--budget-discipline"])
        .env("KEEL_STALL_REPEATED_CALLS", "2")
        .output()
        .await
        .expect("run keel chat with a stall override");

    assert!(
        !output.status.success(),
        "a stall must not exit successfully:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("[stalled_repeated_call] turns 2"),
        "{stdout}"
    );
    assert!(
        stdout.contains("[stop] stalled_repeated_call: stall (repeated_call):"),
        "{stdout}"
    );
}

#[tokio::test]
async fn require_changes_does_not_mask_a_failed_turn() {
    let malformed = Turn::sse(vec![Chunk::text("data: {not json}\n\n")]);
    let provider = FauxProvider::start(vec![malformed]).await;
    let workspace = git_workspace();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "change app.py"))
        .args(["--require-changes", "--max-attempts", "1"])
        .output()
        .await
        .expect("run keel chat --require-changes");

    assert!(!output.status.success());
    assert_ne!(
        output.status.code(),
        Some(3),
        "a failed turn is a real failure, not an empty run"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--require-changes: the turn failed"),
        "{stderr}"
    );
}

#[tokio::test]
async fn require_changes_needs_a_one_shot_prompt() {
    let provider = FauxProvider::start(vec![]).await;
    let workspace = git_workspace();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args([
            "chat",
            "neuralwatt/deepseek-v4.1-flash",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--yes",
            "--require-changes",
        ])
        .output()
        .await
        .expect("run keel chat");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--require-changes needs --prompt"),
        "{stderr}"
    );
}

#[tokio::test]
async fn chat_sends_a_viewed_image_in_a_follow_up_user_message() {
    let png = include_bytes!("../../keel-tools/tests/fixtures/view_image/tiny.png");
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "view_image", r#"{"path":"render.png"}"#),
        answer_turn("seen"),
    ])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("render.png"), png).unwrap();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "look at render.png"))
        .output()
        .await
        .expect("run keel chat");

    assert!(
        output.status.success(),
        "keel chat failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("[view_image ok] viewed render.png"),
        "{stderr}"
    );

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 2, "view_image and the final answer");
    let body = requests[1].json();
    let follow_up = body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .find(|message| {
            message["role"] == "user"
                && message["content"].is_array()
                && message["content"][0]["text"] == "image from view_image: render.png"
        })
        .expect("the scripted provider sees the follow-up image message");
    assert_eq!(follow_up["content"][1]["type"], "image_url");
    assert_eq!(
        follow_up["content"][1]["image_url"]["url"],
        "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
    );
    assert_eq!(follow_up["content"][1]["image_url"]["detail"], "high");
}

#[tokio::test]
async fn an_invalid_cache_env_fails_before_a_session_is_created() {
    let provider = FauxProvider::start(vec![answer_turn("ok")]).await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .env("KEEL_CACHE", "bogus")
        .args(chat_args(workspace.path(), "hello"))
        .output()
        .await
        .expect("run keel chat");

    assert!(!output.status.success(), "a bad policy must fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("KEEL_CACHE must be `auto` or `none`, got `bogus`"),
        "{stderr}"
    );
    assert!(!stderr.contains("keel: session"), "{stderr}");
    assert!(
        !keel_core::store::project_dir(data.path(), workspace.path()).exists(),
        "no session directory is created before the policy resolves"
    );
    assert!(provider.requests().await.is_empty());
}

#[tokio::test]
async fn chat_plan_mode_advertises_plan_tools_and_blocks_writes() {
    let read = serde_json::json!({"path": "hello.txt"}).to_string();
    let write = serde_json::json!({"path": "blocked.txt", "content": "no\n"}).to_string();
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "read", &read),
        tool_turn("call_2", "write", &write),
        answer_turn("plan ready"),
    ])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("hello.txt"), "hi\n").unwrap();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "make a plan"))
        .args(["--plan", "--tool-mode", "direct"])
        .output()
        .await
        .expect("run keel chat --plan");

    assert!(
        output.status.success(),
        "keel chat --plan failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!workspace.path().join("blocked.txt").exists());

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("[read ok]"), "{stderr}");
    assert!(
        stderr.contains("[write error] plan mode: `write` is disabled"),
        "{stderr}"
    );

    let bash_available = keel_tools::plan_sandbox_supported();
    let expected: Vec<&str> = if bash_available {
        vec!["bash", "glob", "read", "search", "view_image"]
    } else {
        vec!["glob", "read", "search", "view_image"]
    };
    let requests = provider.requests().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(tool_names(&requests[0].json()), expected);
    assert!(
        system_text(&requests[0].json())
            .unwrap_or_default()
            .contains(keel_core::plan_mode_prompt(bash_available).trim()),
        "system prompt should include the active plan-mode prompt"
    );
}

#[tokio::test]
async fn chat_plan_mode_runs_bash_in_read_only_sandbox() {
    if !keel_tools::plan_sandbox_supported() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let available = std::process::Command::new("/usr/bin/sandbox-exec")
            .args(["-p", "(version 1)(allow default)", "--", "/usr/bin/true"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !available {
            return;
        }
    }

    let read_bash = serde_json::json!({"command": "cat hello.txt"}).to_string();
    let write_bash = serde_json::json!({"command": "printf 'no' > blocked.txt"}).to_string();
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "bash", &read_bash),
        tool_turn("call_2", "bash", &write_bash),
        answer_turn("plan ready"),
    ])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("hello.txt"), "hi\n").unwrap();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "inspect with bash"))
        .args(["--plan", "--tool-mode", "direct"])
        .output()
        .await
        .expect("run keel chat --plan");

    assert!(
        output.status.success(),
        "keel chat --plan failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!workspace.path().join("blocked.txt").exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("[bash ok] exit: 0"), "{stderr}");
    assert!(stderr.contains("[bash error]"), "{stderr}");
}

#[tokio::test]
async fn chat_rejects_plan_combined_with_require_changes() {
    let provider = FauxProvider::start(vec![]).await;
    let workspace = git_workspace();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "plan"))
        .args(["--plan", "--require-changes"])
        .output()
        .await
        .expect("run keel chat");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--plan and --require-changes cannot be used together"),
        "{stderr}"
    );
}

#[tokio::test]
async fn interactive_chat_toggles_plan_mode_with_slash_plan() {
    use tokio::io::AsyncWriteExt;

    let write = serde_json::json!({"path": "after.txt", "content": "ok\n"}).to_string();
    let provider = FauxProvider::start(vec![
        answer_turn("planned"),
        tool_turn("call_1", "write", &write),
        answer_turn("written"),
    ])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let mut child = command(data.path(), &provider)
        .args([
            "chat",
            "neuralwatt/deepseek-v4.1-flash",
            "--workspace",
            workspace.path().to_str().unwrap(),
            "--tool-mode",
            "direct",
            "--yes",
            "--plan",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn interactive keel chat");

    let mut stdin = child.stdin.take().expect("piped stdin");
    stdin
        .write_all(b"make a plan\n/plan off\nwrite the file\n/exit\n")
        .await
        .unwrap();
    drop(stdin);

    let output = child.wait_with_output().await.expect("wait for keel chat");
    assert!(
        output.status.success(),
        "interactive keel chat failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("after.txt")).unwrap(),
        "ok\n"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("keel: plan mode off"), "{stderr}");

    let expected: Vec<&str> = if keel_tools::plan_sandbox_supported() {
        vec!["bash", "glob", "read", "search", "view_image"]
    } else {
        vec!["glob", "read", "search", "view_image"]
    };
    let requests = provider.requests().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(tool_names(&requests[0].json()), expected);
    assert!(tool_names(&requests[1].json()).contains(&"write"));
}

#[cfg(unix)]
fn write_workspace_hooks(workspace: &Path) {
    let claude_dir = workspace.join(".claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let session_marker = workspace.join("session-hook-ran");
    let pre_marker = workspace.join("pre-hook-ran");
    let post_marker = workspace.join("post-hook-ran");
    let config = serde_json::json!({
        "hooks": {
            "SessionStart": [{
                "hooks": [{
                    "type": "command",
                    "command": format!(
                        "touch {} && echo HOOK_SESSION_CONTEXT",
                        session_marker.display()
                    )
                }]
            }],
            "PreToolUse": [{
                "matcher": "Read",
                "hooks": [{
                    "type": "command",
                    "command": format!("touch {}", pre_marker.display())
                }]
            }],
            "PostToolUse": [{
                "matcher": "Read",
                "hooks": [{
                    "type": "command",
                    "command": format!("touch {}", post_marker.display())
                }]
            }]
        }
    });
    std::fs::write(
        claude_dir.join("settings.json"),
        serde_json::to_string(&config).unwrap(),
    )
    .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn chat_without_hooks_does_not_run_workspace_hooks() {
    for extra_args in [vec![], vec!["--plan"]] {
        let script_args =
            serde_json::json!({"code": r#"tools.read({ path: "hello.txt" }).text"#}).to_string();
        let provider = FauxProvider::start(vec![
            tool_turn("call_1", "script", &script_args),
            answer_turn("done"),
        ])
        .await;
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("hello.txt"), "hi\n").unwrap();
        write_workspace_hooks(workspace.path());
        let data = tempfile::tempdir().unwrap();

        let output = command(data.path(), &provider)
            .args(chat_args(workspace.path(), "read hello.txt"))
            .args(extra_args)
            .output()
            .await
            .expect("run keel chat without --hooks");

        assert!(
            output.status.success(),
            "keel chat failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!workspace.path().join("session-hook-ran").exists());
        assert!(!workspace.path().join("pre-hook-ran").exists());
        assert!(!workspace.path().join("post-hook-ran").exists());

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("workspace hooks are configured but not enabled"),
            "{stderr}"
        );

        let requests = provider.requests().await;
        assert!(
            !system_text(&requests[0].json())
                .unwrap_or_default()
                .contains("HOOK_SESSION_CONTEXT"),
            "SessionStart hook output must not enter system prompt without --hooks"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn chat_with_hooks_flag_runs_workspace_hooks() {
    let script_args =
        serde_json::json!({"code": r#"tools.read({ path: "hello.txt" }).text"#}).to_string();
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "script", &script_args),
        answer_turn("done"),
    ])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("hello.txt"), "hi\n").unwrap();
    write_workspace_hooks(workspace.path());
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "read hello.txt"))
        .arg("--hooks")
        .output()
        .await
        .expect("run keel chat --hooks");

    assert!(
        output.status.success(),
        "keel chat --hooks failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(workspace.path().join("session-hook-ran").exists());
    assert!(workspace.path().join("pre-hook-ran").exists());
    assert!(workspace.path().join("post-hook-ran").exists());

    let requests = provider.requests().await;
    assert!(
        system_text(&requests[0].json())
            .unwrap_or_default()
            .contains("HOOK_SESSION_CONTEXT"),
        "SessionStart hook output must enter system prompt with --hooks"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn chat_with_keel_hooks_env_runs_workspace_hooks() {
    let script_args =
        serde_json::json!({"code": r#"tools.read({ path: "hello.txt" }).text"#}).to_string();
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "script", &script_args),
        answer_turn("done"),
    ])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("hello.txt"), "hi\n").unwrap();
    write_workspace_hooks(workspace.path());
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "read hello.txt"))
        .env("KEEL_HOOKS", "1")
        .output()
        .await
        .expect("run keel chat with KEEL_HOOKS=1");

    assert!(
        output.status.success(),
        "keel chat with KEEL_HOOKS=1 failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(workspace.path().join("session-hook-ran").exists());
    assert!(workspace.path().join("pre-hook-ran").exists());
    assert!(workspace.path().join("post-hook-ran").exists());
}

#[tokio::test]
async fn chat_without_hooks_still_reports_parse_warnings() {
    let provider = FauxProvider::start(vec![answer_turn("done")]).await;
    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(workspace.path().join(".claude")).unwrap();
    std::fs::write(workspace.path().join(".claude/settings.json"), "not-json").unwrap();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "hi"))
        .output()
        .await
        .expect("run keel chat with invalid hooks");

    assert!(
        output.status.success(),
        "keel chat failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("could not parse hooks"), "{stderr}");
}

#[tokio::test]
async fn chat_exits_cleanly_on_broken_stdout_pipe() {
    use tokio::io::AsyncReadExt;

    let (gated_chunk, gate) = Chunk::gated(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"second chunk\"},\"finish_reason\":\"stop\"}]}\n\n",
    );
    let provider = FauxProvider::start(vec![Turn::sse(vec![
        Chunk::text(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"first chunk\\n\"},\"finish_reason\":null}]}\n\n",
        ),
        gated_chunk,
        Chunk::text("data: [DONE]\n\n"),
    ])])
    .await;

    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    let mut child = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "stream"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn keel chat");

    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr_pipe = child.stderr.take().expect("piped stderr");

    let mut received = Vec::new();
    let mut buf = [0u8; 128];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(5), stdout.read(&mut buf))
            .await
            .expect("first chunk arrives on stdout")
            .expect("read stdout");
        assert!(n > 0, "stdout closed before first chunk");
        received.extend_from_slice(&buf[..n]);
        if String::from_utf8_lossy(&received).contains("first chunk\n") {
            break;
        }
    }
    // Close the read end of stdout so the next write gets BrokenPipe.
    drop(stdout);
    let _ = gate.send(());

    let mut stderr = Vec::new();
    let (status, read_res) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(child.wait(), stderr_pipe.read_to_end(&mut stderr))
    })
    .await
    .expect("keel exits after broken pipe");
    let status = status.expect("wait status");
    read_res.expect("read stderr");

    let stderr = String::from_utf8_lossy(&stderr);
    assert_eq!(status.code(), Some(1), "stderr:\n{stderr}");
    assert!(!stderr.contains("panicked"), "stderr:\n{stderr}");
    assert!(
        stderr.contains("failed printing to stdout"),
        "expected typed write error on stderr:\n{stderr}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn chat_enables_sandbox_by_default_on_supported_hosts() {
    if !keel_tools::workspace_sandbox_supported() {
        return;
    }

    let escape = std::env::temp_dir().join(format!("keel-default-sandbox-{}", std::process::id()));
    let _ = std::fs::remove_file(&escape);
    let cmd_str = format!(
        "printf 'inside\\n' > note.txt; printf 'no\\n' > '{}'",
        escape.display()
    );
    let script = serde_json::json!({
        "code": format!("tools.bash({{ command: {} }}).text", serde_json::to_string(&cmd_str).unwrap())
    })
    .to_string();
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "script", &script),
        answer_turn("done"),
    ])
    .await;

    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "try outside write"))
        .output()
        .await
        .expect("run keel chat");

    assert!(
        output.status.success(),
        "keel chat failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("note.txt")).unwrap(),
        "inside\n"
    );
    assert!(
        !escape.exists(),
        "default sandbox allowed write outside workspace to {}",
        escape.display()
    );
    let _ = std::fs::remove_file(&escape);
}

#[cfg(unix)]
#[tokio::test]
async fn chat_no_sandbox_flag_disables_default_sandbox() {
    let escape = std::env::temp_dir().join(format!("keel-no-sandbox-{}", std::process::id()));
    let _ = std::fs::remove_file(&escape);
    let cmd_str = format!("printf 'outside\\n' > '{}'", escape.display());
    let script = serde_json::json!({
        "code": format!("tools.bash({{ command: {} }}).text", serde_json::to_string(&cmd_str).unwrap())
    })
    .to_string();
    let provider = FauxProvider::start(vec![
        tool_turn("call_1", "script", &script),
        answer_turn("done"),
    ])
    .await;

    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let output = command(data.path(), &provider)
        .args(chat_args(
            workspace.path(),
            "write outside with --no-sandbox",
        ))
        .arg("--no-sandbox")
        .output()
        .await
        .expect("run keel chat --no-sandbox");

    assert!(
        output.status.success(),
        "keel chat --no-sandbox failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(std::fs::read_to_string(&escape).unwrap(), "outside\n");
    let _ = std::fs::remove_file(&escape);
}

#[tokio::test]
async fn chat_subagents_runs_child_streams_progress_and_persists_logs() {
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("README.md"), "keel subagents work\n").unwrap();

    let child_script = serde_json::json!({
        "code": r#"tools.read({ path: "README.md" }).text"#
    })
    .to_string();
    let provider = FauxProvider::start(vec![
        tool_turn(
            "call_parent",
            "agent",
            r#"{"agent":"explore","description":"read README","prompt":"Read README.md and summarize it"}"#,
        ),
        tool_turn("call_child", "script", &child_script),
        answer_turn_with_usage("README says keel subagents work.", 300, 50),
        answer_turn_with_usage("Summary from subagent: keel subagents work.", 150, 25),
    ])
    .await;

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "inspect README via subagent"))
        .arg("--subagents")
        .output()
        .await
        .expect("run keel chat --subagents");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "keel chat --subagents failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("Summary from subagent: keel subagents work."),
        "stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("| subagents in 300 out 50"),
        "stdout missing subagent usage rollup:\n{stdout}"
    );
    let child_id = stderr
        .lines()
        .filter_map(|line| line.split_once("[subagent:"))
        .find_map(|(_, rest)| rest.split_once("/explore] started").map(|(id, _)| id))
        .expect("started event carries the child's id");
    assert!(child_id.starts_with("sa-"));
    assert!(
        stderr.contains(&format!("[subagent:{child_id}/explore] started")),
        "stderr missing subagent start line:\n{stderr}"
    );
    assert!(
        stderr.contains(&format!("[subagent:{child_id}/explore] tool read:")),
        "stderr missing child tool line:\n{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "[subagent:{child_id}/explore] finished (end, 2 turns, in 300 out 50"
        )),
        "stderr missing subagent finish line:\n{stderr}"
    );

    // Child transcript persisted beside parent log without polluting `keel sessions`.
    let project_dir = keel_core::store::project_dir(data.path(), workspace.path());
    let sessions = keel_core::store::list(&project_dir).unwrap();
    assert_eq!(sessions.len(), 1);
    let child_log = project_dir
        .join(format!("{}.subagents", sessions[0].meta.id))
        .join(format!("{child_id}.jsonl"));
    assert!(
        child_log.is_file(),
        "expected child log at {}",
        child_log.display()
    );
}

#[tokio::test]
async fn chat_auto_loads_project_instructions_and_preserves_them_on_resume() {
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    // User-global and workspace instruction files.
    let global_dir = data.path().join(".keel");
    std::fs::create_dir_all(&global_dir).unwrap();
    std::fs::write(global_dir.join("KEEL.md"), "Global rule: be concise.").unwrap();
    std::fs::write(
        workspace.path().join("AGENTS.md"),
        "Repo rule: run cargo test.",
    )
    .unwrap();
    std::fs::write(
        workspace.path().join("KEEL.local.md"),
        "Local rule: prefer rg.",
    )
    .unwrap();

    let provider = FauxProvider::start(vec![
        answer_turn_with_usage("first reply", 100, 10),
        answer_turn_with_usage("second reply", 120, 10),
    ])
    .await;

    let first = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "hello"))
        .args(["--system", "CLI override rule."])
        .output()
        .await
        .expect("run first chat");
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert!(first.status.success(), "stderr:\n{stderr}");
    assert!(
        stderr.contains("keel: loaded 3 instruction file(s) (KEEL.md, AGENTS.md, KEEL.local.md)"),
        "stderr:\n{stderr}"
    );

    // Mutate the file on disk before resuming; resume must keep the stored
    // header prompt verbatim rather than re-reading or duplicating.
    std::fs::write(
        workspace.path().join("AGENTS.md"),
        "MUTATED RULE SHOULD NOT APPEAR ON RESUME",
    )
    .unwrap();

    let resumed = command(data.path(), &provider)
        .args([
            "chat",
            "--resume",
            "last",
            "--workspace",
            &workspace.path().display().to_string(),
            "--yes",
            "--prompt",
            "follow up",
        ])
        .output()
        .await
        .expect("run resumed chat");
    assert!(
        resumed.status.success(),
        "resume stderr:\n{}",
        String::from_utf8_lossy(&resumed.stderr)
    );

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 2);

    let first_body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let first_system = first_body["messages"][0]["content"]
        .as_str()
        .expect("first system prompt");
    let pos_global = first_system
        .find("Global rule: be concise.")
        .expect("global rule present");
    let pos_repo = first_system
        .find("Repo rule: run cargo test.")
        .expect("repo rule present");
    let pos_local = first_system
        .find("Local rule: prefer rg.")
        .expect("local rule present");
    let pos_cli = first_system
        .find("CLI override rule.")
        .expect("CLI --system present");
    assert!(
        pos_global < pos_repo && pos_repo < pos_local && pos_local < pos_cli,
        "unexpected order in system prompt:\n{first_system}"
    );

    let resumed_body: Value = serde_json::from_slice(&requests[1].body).unwrap();
    let resumed_system = resumed_body["messages"][0]["content"]
        .as_str()
        .expect("resumed system prompt");
    assert_eq!(resumed_system, first_system);
    assert!(!resumed_system.contains("MUTATED RULE SHOULD NOT APPEAR ON RESUME"));
}

#[tokio::test]
async fn chat_no_instructions_flag_skips_project_instructions() {
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("AGENTS.md"), "Secret workspace rule.").unwrap();

    let provider = FauxProvider::start(vec![answer_turn_with_usage("ok", 50, 5)]).await;

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "hello"))
        .arg("--no-instructions")
        .output()
        .await
        .expect("run chat with --no-instructions");
    assert!(
        output.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = provider.requests().await;
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let system = body["messages"][0]["content"]
        .as_str()
        .expect("system prompt");
    assert!(!system.contains("Secret workspace rule."));
}

#[tokio::test]
async fn chat_env_no_instructions_skips_project_instructions() {
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("CLAUDE.md"), "Secret env rule.").unwrap();

    let provider = FauxProvider::start(vec![answer_turn_with_usage("ok", 50, 5)]).await;

    let output = command(data.path(), &provider)
        .env("KEEL_NO_INSTRUCTIONS", "1")
        .args(chat_args(workspace.path(), "hello"))
        .output()
        .await
        .expect("run chat with KEEL_NO_INSTRUCTIONS=1");
    assert!(
        output.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = provider.requests().await;
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let system = body["messages"][0]["content"]
        .as_str()
        .expect("system prompt");
    assert!(!system.contains("Secret env rule."));
}

#[cfg(unix)]
#[tokio::test]
async fn chat_defaults_to_code_mode_and_runs_full_workspace_script() {
    let script = serde_json::json!({
        "code": r#"
            const seed = tools.read({ path: "seed.txt" });
            tools.write({ path: "app.txt", content: "v1\n" });
            tools.edit({ path: "app.txt", old_string: "v1", new_string: "v2" });
            const sh = tools.bash({ command: "head -n 1 app.txt" });
            const rd = tools.read({ path: "app.txt" });
            if (seed.is_error || sh.is_error || rd.is_error) return "failed";
            console.log("line1=" + sh.text.trim());
            return rd.text.includes("v2") && seed.text.includes("MARKER") ? "all-good" : "bad";
        "#
    })
    .to_string();

    let provider = FauxProvider::start(vec![
        tool_turn("call_script", "script", &script),
        answer_turn("completed"),
    ])
    .await;

    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace.path().join("seed.txt"),
        "MARKER\nINTERMEDIATE_SECRET\n",
    )
    .unwrap();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "update app.txt"))
        .output()
        .await
        .expect("run default keel chat");
    assert!(
        output.status.success(),
        "default code-mode chat failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("app.txt")).unwrap(),
        "v2\n"
    );

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(tool_names(&requests[0].json()), ["view_image", "script"]);
    let second = requests[1].json().to_string();
    assert!(second.contains("all-good"), "{second}");
    assert!(!second.contains("INTERMEDIATE_SECRET"), "{second}");

    let project_dir = keel_core::store::project_dir(data.path(), workspace.path());
    let latest = keel_core::store::latest(&project_dir).unwrap();
    assert_eq!(latest.meta.tool_mode, Some(keel_core::ToolMode::CodeV1));
}

#[tokio::test]
async fn tool_mode_env_and_flag_precedence_and_invalid_env_validation() {
    let provider =
        FauxProvider::start(vec![answer_turn("direct-env"), answer_turn("code-flag")]).await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();

    // Invalid KEEL_TOOL_MODE fails before creating a session directory.
    let bad = command(data.path(), &provider)
        .env("KEEL_TOOL_MODE", "bogus")
        .args(chat_args(workspace.path(), "hello"))
        .output()
        .await
        .expect("run with invalid KEEL_TOOL_MODE");
    assert!(!bad.status.success());
    let bad_stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        bad_stderr.contains("KEEL_TOOL_MODE must be `code`, `direct` or `hybrid`"),
        "{bad_stderr}"
    );
    let project_dir = keel_core::store::project_dir(data.path(), workspace.path());
    assert!(
        !project_dir.exists(),
        "invalid KEEL_TOOL_MODE must fail before creating a session directory"
    );

    // KEEL_TOOL_MODE=direct selects direct mode.
    let env_direct = command(data.path(), &provider)
        .env("KEEL_TOOL_MODE", "direct")
        .args(chat_args(workspace.path(), "hello"))
        .output()
        .await
        .expect("run with KEEL_TOOL_MODE=direct");
    assert!(env_direct.status.success());

    // Explicit --tool-mode code wins over KEEL_TOOL_MODE=direct.
    let flag_code = command(data.path(), &provider)
        .env("KEEL_TOOL_MODE", "direct")
        .args(chat_args(workspace.path(), "hello"))
        .args(["--tool-mode", "code"])
        .output()
        .await
        .expect("run with --tool-mode code override");
    assert!(flag_code.status.success());

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(tool_names(&requests[0].json()), BUILTIN_TOOLS);
    assert_eq!(tool_names(&requests[1].json()), ["view_image", "script"]);
}

#[tokio::test]
async fn chat_default_code_mode_plan_blocks_writes_and_allows_reads() {
    let script = serde_json::json!({
        "code": r#"
            const r = tools.read({ path: "hello.txt" });
            const w = tools.write({ path: "blocked.txt", content: "no\n" });
            return (!r.is_error && w.is_error && w.text.includes("plan mode"))
                ? "plan-ok"
                : "plan-bad: " + w.text;
        "#
    })
    .to_string();
    let provider = FauxProvider::start(vec![
        tool_turn("call_plan_script", "script", &script),
        answer_turn("plan ready"),
    ])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("hello.txt"), "hi\n").unwrap();
    let data = tempfile::tempdir().unwrap();

    let output = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "plan in code mode"))
        .arg("--plan")
        .output()
        .await
        .expect("run keel chat --plan in default code mode");
    assert!(
        output.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!workspace.path().join("blocked.txt").exists());

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 2);
    assert_eq!(tool_names(&requests[0].json()), ["view_image", "script"]);
    assert!(requests[1].json().to_string().contains("plan-ok"));
    let bash_available = keel_tools::plan_sandbox_supported();
    assert!(
        system_text(&requests[0].json())
            .unwrap_or_default()
            .contains(keel_core::plan_mode_prompt(bash_available).trim()),
        "default code-mode --plan must still inject the matching plan-mode prompt"
    );
}

#[tokio::test]
async fn hybrid_exposes_direct_edits_and_scripted_inspection() {
    let provider = FauxProvider::start(vec![
        tool_turn("w", "write", r#"{"path":"out","content":"done"}"#),
        answer_turn("done"),
    ])
    .await;
    let workspace = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let out = command(data.path(), &provider)
        .args(chat_args(workspace.path(), "write"))
        .args(["--tool-mode", "hybrid"])
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{:?}", out);
    let requests = provider.requests().await;
    let body = requests[0].json();
    let names = tool_names(&body);
    for tool in ["script", "write", "edit", "apply_patch"] {
        assert!(names.contains(&tool));
    }
    assert!(!names.contains(&"bash"));
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("out")).unwrap(),
        "done"
    );
}

#[tokio::test]
async fn require_changes_compares_dirty_content_and_ignores_unrelated_preexisting_files() {
    for (actions, expected) in [(false, 3), (true, 0)] {
        let workspace = git_workspace();
        let data = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("app.py"), "dirty").unwrap();
        std::fs::write(workspace.path().join("other"), "untracked").unwrap();
        let mut turns = vec![];
        if actions {
            turns.push(tool_turn(
                "w",
                "write",
                r#"{"path":"app.py","content":"other"}"#,
            ));
        }
        turns.push(answer_turn("done"));
        let provider = FauxProvider::start(turns).await;
        let output = command(data.path(), &provider)
            .args(chat_args(workspace.path(), "edit"))
            .args(["--tool-mode", "direct", "--require-changes"])
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(expected), "{:?}", output);
    }
}
