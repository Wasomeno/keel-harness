//! `keel auth` and the store-backed chat path.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use keel_testkit::{Chunk, FauxProvider, Turn};

fn keel(credentials: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_keel"));
    command.env("KEEL_CREDENTIALS", credentials);
    command
}

fn run(mut command: Command, input: &str) -> Output {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("spawn keel");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait for keel")
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn auth_set_list_and_remove_round_trip_without_exposing_the_secret() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("private/credentials.json");
    let secret = "sk-test-cli-0123456789";

    let output = run(
        {
            let mut command = keel(&path);
            command.args(["auth", "set", "openai"]);
            command
        },
        &format!("{secret}\n"),
    );
    assert!(output.status.success(), "{}", text(&output));
    assert!(text(&output).contains("stored credential `openai`"));
    assert!(!text(&output).contains(secret), "{}", text(&output));

    let output = run(
        {
            let mut command = keel(&path);
            command.args(["auth", "list"]);
            command
        },
        "",
    );
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "openai\n");
    assert!(!text(&output).contains(secret), "{}", text(&output));

    let output = run(
        {
            let mut command = keel(&path);
            command.args(["auth", "set", "anthropic.work"]);
            command
        },
        "sk-test-cli-anthropic\n",
    );
    assert!(output.status.success(), "{}", text(&output));

    let output = run(
        {
            let mut command = keel(&path);
            command.args(["auth", "list"]);
            command
        },
        "",
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "anthropic.work\nopenai\n"
    );

    let output = run(
        {
            let mut command = keel(&path);
            command.args(["auth", "remove", "openai"]);
            command
        },
        "",
    );
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "removed credential `openai`\n"
    );

    let output = run(
        {
            let mut command = keel(&path);
            command.args(["auth", "list"]);
            command
        },
        "",
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "anthropic.work\n");

    let file = fs::read_to_string(&path).expect("the credential file");
    assert!(!file.contains(secret), "the removed secret is gone");
    assert!(file.contains("sk-test-cli-anthropic"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let parent = fs::metadata(path.parent().unwrap())
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(parent, 0o700);
    }
}

#[test]
fn auth_set_refuses_a_secret_in_argv() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("credentials.json");
    let mut command = keel(&path);
    command.args(["auth", "set", "openai", "sk-test-cli-leaked"]);
    let output = run(command, "");
    assert!(!output.status.success());
    assert!(text(&output).contains("do not pass it on the command line"));
    assert!(!path.exists(), "nothing was written");
}

#[test]
fn auth_list_rejects_trailing_arguments() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("credentials.json");
    let mut command = keel(&path);
    command.args(["auth", "list", "extra"]);
    let output = run(command, "");
    assert!(!output.status.success());
    assert!(text(&output).contains("usage: keel auth list"));
    assert!(!path.exists(), "nothing was written");
}

#[test]
fn auth_set_validates_the_key_before_reading_a_secret() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("credentials.json");
    let mut command = keel(&path);
    command.args(["auth", "set", "not a key"]);
    let output = run(command, "");
    assert!(!output.status.success());
    assert!(
        text(&output).contains("invalid credential key"),
        "{}",
        text(&output)
    );
    assert!(!path.exists(), "nothing was written");
}

#[cfg(unix)]
#[test]
fn an_empty_override_falls_back_to_the_platform_default() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().expect("home");
    let mut command = Command::new(env!("CARGO_BIN_EXE_keel"));
    command
        .args(["auth", "set", "openai"])
        .env("HOME", home.path())
        .env("KEEL_CREDENTIALS", "")
        .env_remove("XDG_CONFIG_HOME");
    let output = run(command, "sk-test-default-path\n");
    assert!(output.status.success(), "{}", text(&output));
    assert!(!text(&output).contains("sk-test-default-path"));

    #[cfg(target_os = "macos")]
    let expected = home
        .path()
        .join("Library/Application Support/keel/credentials.json");
    #[cfg(not(target_os = "macos"))]
    let expected = home.path().join(".config/keel/credentials.json");

    assert!(expected.exists(), "{}", expected.display());
    let mode = fs::metadata(&expected)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    let parent_mode = fs::metadata(expected.parent().unwrap())
        .expect("metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(parent_mode, 0o700);
}

#[cfg(windows)]
#[test]
fn windows_empty_override_uses_the_appdata_default() {
    let appdata = tempfile::tempdir().expect("appdata");
    let mut command = Command::new(env!("CARGO_BIN_EXE_keel"));
    command
        .args(["auth", "set", "openai"])
        .env("APPDATA", appdata.path())
        .env("KEEL_CREDENTIALS", "")
        .env_remove("XDG_CONFIG_HOME");
    let output = run(command, "sk-test-windows-default\n");
    assert!(output.status.success(), "{}", text(&output));
    assert!(!text(&output).contains("sk-test-windows-default"));

    let expected = appdata.path().join("keel/credentials.json");
    assert!(expected.exists(), "{}", expected.display());
}

#[test]
fn auth_remove_of_an_unknown_key_is_reported_but_succeeds() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("credentials.json");
    let mut command = keel(&path);
    command.args(["auth", "remove", "openai"]);
    let output = run(command, "");
    assert!(output.status.success(), "{}", text(&output));
    assert!(text(&output).contains("was not set"));
}

#[tokio::test]
async fn chat_uses_a_stored_provider_key() {
    let provider = FauxProvider::start(vec![Turn::sse(vec![
        Chunk::text(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"stored hello\"},\"finish_reason\":\"stop\"}]}\n\n",
        ),
        Chunk::text("data: [DONE]\n\n"),
    ])])
    .await;

    let credentials = tempfile::tempdir().expect("credentials dir");
    let path = credentials.path().join("credentials.json");
    fs::write(
        &path,
        r#"{"version":1,"credentials":{"neuralwatt":"sk-test-cli-stored"}}"#,
    )
    .expect("seed the store");
    let data = tempfile::tempdir().expect("data dir");
    let workspace = tempfile::tempdir().expect("workspace dir");

    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_keel"))
        .args([
            "chat",
            "neuralwatt/deepseek-v4.1-flash",
            "--prompt",
            "say hello",
            "--yes",
            "--workspace",
            workspace.path().to_str().expect("workspace path"),
        ])
        .env("KEEL_NEURALWATT_BASE_URL", provider.url())
        .env("KEEL_CREDENTIALS", &path)
        .env("KEEL_DATA_DIR", data.path())
        .env("KEEL_CATALOG", data.path().join("absent-catalog.toml"))
        .env_remove("NEURALWATT_API_KEY")
        .output()
        .await
        .expect("run keel chat");

    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{text}");
    assert!(text.contains("stored hello"), "{text}");
    assert!(!text.contains("sk-test-cli-stored"), "{text}");

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer sk-test-cli-stored")
    );
}

#[tokio::test]
async fn chat_prefers_an_environment_key_over_a_stored_value() {
    let provider = FauxProvider::start(vec![Turn::sse(vec![
        Chunk::text(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"env hello\"},\"finish_reason\":\"stop\"}]}\n\n",
        ),
        Chunk::text("data: [DONE]\n\n"),
    ])])
    .await;

    let credentials = tempfile::tempdir().expect("credentials dir");
    let path = credentials.path().join("credentials.json");
    fs::write(
        &path,
        r#"{"version":1,"credentials":{"neuralwatt":"sk-test-cli-store-loses"}}"#,
    )
    .expect("seed the store");
    let data = tempfile::tempdir().expect("data dir");
    let workspace = tempfile::tempdir().expect("workspace dir");

    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_keel"))
        .args([
            "chat",
            "neuralwatt/deepseek-v4.1-flash",
            "--prompt",
            "say hello",
            "--yes",
            "--workspace",
            workspace.path().to_str().expect("workspace path"),
        ])
        .env("KEEL_NEURALWATT_BASE_URL", provider.url())
        .env("KEEL_CREDENTIALS", &path)
        .env("KEEL_DATA_DIR", data.path())
        .env("KEEL_CATALOG", data.path().join("absent-catalog.toml"))
        .env("NEURALWATT_API_KEY", "sk-test-cli-env-wins")
        .output()
        .await
        .expect("run keel chat");

    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{text}");
    assert!(!text.contains("sk-test-cli-store-loses"), "{text}");

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer sk-test-cli-env-wins")
    );
}

async fn spawn_mock_oauth_endpoint(
    responses: Vec<(&'static str, String)>,
) -> (String, tokio::sync::mpsc::Receiver<String>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind oauth mock");
    let addr = listener.local_addr().expect("addr");
    let (tx, rx) = tokio::sync::mpsc::channel(8);

    tokio::spawn(async move {
        for (status, body) in responses {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 2048];
            let mut header_end = None;
            let mut content_len = 0usize;
            loop {
                let n = stream.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                if header_end.is_none()
                    && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    header_end = Some(pos + 4);
                    let headers = String::from_utf8_lossy(&buf[..pos]);
                    for line in headers.lines() {
                        if let Some((name, val)) = line.split_once(':')
                            && name.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_len = val.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if let Some(end) = header_end
                    && buf.len() >= end + content_len
                {
                    break;
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&buf).into_owned()).await;
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    (format!("http://{addr}"), rx)
}

#[tokio::test]
async fn auth_login_grok_pkce_stores_oauth_tokens_and_powers_chat() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let (oauth_url, mut oauth_requests) = spawn_mock_oauth_endpoint(vec![(
        "200 OK",
        r#"{"access_token":"cli-oauth-access-token","refresh_token":"cli-oauth-refresh-token","expires_in":3600,"token_type":"Bearer"}"#.to_owned(),
    )])
    .await;

    let credentials = tempfile::tempdir().expect("credentials dir");
    let cred_path = credentials.path().join("credentials.json");

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_keel"))
        .args([
            "auth",
            "login",
            "grok",
            "--no-browser",
            "--client-id",
            "test-cli-client",
        ])
        .env("KEEL_CREDENTIALS", &cred_path)
        .env(
            "KEEL_GROK_OAUTH_AUTHORIZE_URL",
            "https://auth.example.test/oauth2/authorize",
        )
        .env(
            "KEEL_GROK_OAUTH_TOKEN_URL",
            format!("{oauth_url}/oauth2/token"),
        )
        .env("KEEL_GROK_OAUTH_PORT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn keel auth login");

    let stderr = child.stderr.take().expect("stderr");
    let mut lines = BufReader::new(stderr).lines();
    let mut stderr_log = String::new();
    let mut authorize_url = None;

    while let Some(line) = lines.next_line().await.expect("read stderr") {
        stderr_log.push_str(&line);
        stderr_log.push('\n');
        let trimmed = line.trim();
        if trimmed.starts_with("https://auth.example.test/oauth2/authorize?") {
            authorize_url = Some(trimmed.to_owned());
            break;
        }
    }

    let auth_url = authorize_url.unwrap_or_else(|| panic!("no authorize URL in:\n{stderr_log}"));
    let query = auth_url.split_once('?').expect("query").1;
    let mut redirect_uri_encoded = None;
    let mut state = None;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            match k {
                "redirect_uri" => redirect_uri_encoded = Some(v),
                "state" => state = Some(v),
                _ => {}
            }
        }
    }
    let port: u16 = redirect_uri_encoded
        .expect("redirect_uri")
        .strip_prefix("http%3A%2F%2F127.0.0.1%3A")
        .and_then(|s| s.strip_suffix("%2Fcallback"))
        .expect("loopback redirect uri")
        .parse()
        .expect("port");
    let state = state.expect("state");

    // Simulate the browser hitting the local redirect callback after the user hits Allow.
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect loopback callback");
    let http_req = format!(
        "GET /callback?code=cli-auth-code&state={state} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(http_req.as_bytes())
        .await
        .expect("send callback");
    let mut cb_response = String::new();
    stream
        .read_to_string(&mut cb_response)
        .await
        .expect("read callback response");
    assert!(cb_response.contains("200 OK"), "{cb_response}");
    assert!(
        cb_response.contains("Authentication complete"),
        "{cb_response}"
    );

    while let Some(line) = lines.next_line().await.expect("drain stderr") {
        stderr_log.push_str(&line);
        stderr_log.push('\n');
    }
    let status = child.wait().await.expect("wait child");
    assert!(status.success(), "{stderr_log}");
    assert!(
        stderr_log.contains("stored OAuth credential `grok`"),
        "{stderr_log}"
    );
    assert!(
        !stderr_log.contains("cli-oauth-access-token"),
        "{stderr_log}"
    );
    assert!(
        !stderr_log.contains("cli-oauth-refresh-token"),
        "{stderr_log}"
    );

    let token_req = oauth_requests.recv().await.expect("token exchange req");
    assert!(token_req.contains("grant_type=authorization_code"));
    assert!(token_req.contains("client_id=test-cli-client"));
    assert!(token_req.contains("code=cli-auth-code"));

    // Verify `keel auth list` shows `grok`.
    let list_out = tokio::process::Command::new(env!("CARGO_BIN_EXE_keel"))
        .args(["auth", "list"])
        .env("KEEL_CREDENTIALS", &cred_path)
        .output()
        .await
        .expect("keel auth list");
    assert!(list_out.status.success());
    assert_eq!(String::from_utf8_lossy(&list_out.stdout), "grok\n");

    // Verify `keel chat grok/grok-3-mini` sends the stored OAuth access token.
    let provider = FauxProvider::start(vec![Turn::sse(vec![
        Chunk::text(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"grok oauth ok\"},\"finish_reason\":\"stop\"}]}\n\n",
        ),
        Chunk::text("data: [DONE]\n\n"),
    ])])
    .await;
    let data = tempfile::tempdir().expect("data dir");
    let workspace = tempfile::tempdir().expect("workspace dir");

    let chat_out = tokio::process::Command::new(env!("CARGO_BIN_EXE_keel"))
        .args([
            "chat",
            "grok/grok-3-mini",
            "--prompt",
            "say hello",
            "--yes",
            "--workspace",
            workspace.path().to_str().expect("workspace"),
        ])
        .env("KEEL_GROK_BASE_URL", provider.url())
        .env("KEEL_CREDENTIALS", &cred_path)
        .env("KEEL_DATA_DIR", data.path())
        .env("KEEL_CATALOG", data.path().join("absent-catalog.toml"))
        .env_remove("XAI_API_KEY")
        .output()
        .await
        .expect("run keel chat grok");

    let chat_text = format!(
        "{}{}",
        String::from_utf8_lossy(&chat_out.stdout),
        String::from_utf8_lossy(&chat_out.stderr)
    );
    assert!(chat_out.status.success(), "{chat_text}");
    assert!(chat_text.contains("grok oauth ok"), "{chat_text}");
    assert!(!chat_text.contains("cli-oauth-access-token"), "{chat_text}");

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer cli-oauth-access-token")
    );
}

#[tokio::test]
async fn auth_login_grok_device_flow_stores_oauth_tokens() {
    let (oauth_url, mut oauth_requests) = spawn_mock_oauth_endpoint(vec![
        (
            "200 OK",
            r#"{"device_code":"dev-cli-1","user_code":"WXYZ-1234","verification_uri":"https://accounts.x.ai/device","expires_in":30,"interval":0}"#.to_owned(),
        ),
        (
            "200 OK",
            r#"{"access_token":"device-oauth-acc","refresh_token":"device-oauth-ref","expires_in":3600}"#.to_owned(),
        ),
    ])
    .await;

    let credentials = tempfile::tempdir().expect("credentials dir");
    let cred_path = credentials.path().join("credentials.json");

    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_keel"))
        .args(["auth", "login", "grok", "--device", "--no-browser"])
        .env("KEEL_CREDENTIALS", &cred_path)
        .env(
            "KEEL_GROK_OAUTH_DEVICE_URL",
            format!("{oauth_url}/oauth2/device/code"),
        )
        .env(
            "KEEL_GROK_OAUTH_TOKEN_URL",
            format!("{oauth_url}/oauth2/token"),
        )
        .output()
        .await
        .expect("keel auth login --device");

    let combined = text(&output);
    assert!(output.status.success(), "{combined}");
    assert!(
        combined.contains("https://accounts.x.ai/device"),
        "{combined}"
    );
    assert!(combined.contains("WXYZ-1234"), "{combined}");
    assert!(
        combined.contains("stored OAuth credential `grok`"),
        "{combined}"
    );
    assert!(!combined.contains("device-oauth-acc"), "{combined}");
    assert!(!combined.contains("device-oauth-ref"), "{combined}");

    let first_req = oauth_requests.recv().await.expect("device code req");
    assert!(first_req.contains("/oauth2/device/code"));
    let second_req = oauth_requests.recv().await.expect("token req");
    assert!(second_req.contains("device_code=dev-cli-1"));
}

#[test]
fn auth_login_rejects_unsupported_provider() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("credentials.json");
    let mut command = keel(&path);
    command.args(["auth", "login", "openai"]);
    let output = run(command, "");
    assert!(!output.status.success());
    assert!(
        text(&output).contains("OAuth login is currently supported for `grok`"),
        "{}",
        text(&output)
    );
    assert!(!path.exists(), "nothing was written");
}
