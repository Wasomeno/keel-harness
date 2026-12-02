use std::sync::Arc;
use std::time::Duration;

use keel_tools::builtin::web_fetch::{WebFetchConfig, WebFetchTool};
use keel_tools::builtin::web_search::{WebSearchConfig, WebSearchTool};
use keel_tools::{Tool, ToolContext, ToolLimits, Workspace};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

fn context_for(workspace: &Workspace) -> ToolContext {
    ToolContext {
        workspace: workspace.clone(),
        cancel: CancellationToken::new(),
        limits: ToolLimits {
            timeout: Duration::from_secs(5),
            max_output_bytes: 64 * 1024,
            deadline: None,
        },
        session_state: None,
        sandbox: false,
        plan_mode: false,
    }
}

async fn spawn_http_once(
    status_line: &'static str,
    content_type: &'static str,
    body: String,
) -> (String, tokio::task::JoinHandle<String>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = vec![0u8; 8192];
        let mut raw = Vec::new();
        loop {
            let n = socket.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&raw);
            if let Some(header_end) = text.find("\r\n\r\n") {
                let headers = &text[..header_end];
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                let have_body = raw.len() - (header_end + 4);
                if have_body >= content_len {
                    break;
                }
            }
        }
        let response = format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await.unwrap();
        String::from_utf8_lossy(&raw).into_owned()
    });
    (format!("http://{addr}"), handle)
}

#[tokio::test]
async fn web_search_posts_tavily_payload_and_formats_results() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(dir.path()).unwrap();
    let ctx = context_for(&workspace);

    let response_json = json!({
        "query": "rust reqwest bearer",
        "answer": "Use RequestBuilder::bearer_auth.",
        "results": [
            {
                "title": "reqwest::RequestBuilder",
                "url": "https://docs.rs/reqwest/latest/reqwest/struct.RequestBuilder.html",
                "content": "bearer_auth adds an Authorization: Bearer header.",
                "score": 0.98
            },
            {
                "title": "Reqwest examples",
                "url": "https://example.com/reqwest",
                "content": "Example code here.",
                "score": 0.85
            }
        ]
    })
    .to_string();

    let (base_url, req_handle) = spawn_http_once("200 OK", "application/json", response_json).await;

    let tool = WebSearchTool::with_config(WebSearchConfig {
        base_url,
        api_key: Some("tvly-test-key-123".to_owned()),
        key_resolver: None,
    });
    assert!(tool.read_only());
    assert!(tool.parallel_safe());
    assert!(tool.allowed_in_plan_mode());

    let outcome = tool
        .execute(
            json!({
                "query": "rust reqwest bearer",
                "max_results": 2,
                "search_depth": "basic",
                "include_answer": true,
                "include_domains": ["docs.rs"]
            }),
            &ctx,
        )
        .await;

    assert!(!outcome.is_error, "unexpected error: {}", outcome.text);
    assert!(
        outcome
            .text
            .contains("Answer:\nUse RequestBuilder::bearer_auth.")
    );
    assert!(
        outcome
            .text
            .contains("[1] reqwest::RequestBuilder (score: 0.98)")
    );
    assert!(
        outcome
            .text
            .contains("https://docs.rs/reqwest/latest/reqwest/struct.RequestBuilder.html")
    );
    assert!(
        outcome
            .text
            .contains("bearer_auth adds an Authorization: Bearer header.")
    );

    let raw_req = req_handle.await.unwrap();
    assert!(raw_req.starts_with("POST /search "), "{raw_req}");
    assert!(
        raw_req
            .to_ascii_lowercase()
            .contains("authorization: bearer tvly-test-key-123"),
        "{raw_req}"
    );
    let body_str = raw_req.split("\r\n\r\n").nth(1).unwrap();
    let body: Value = serde_json::from_str(body_str).unwrap();
    assert_eq!(body["query"], "rust reqwest bearer");
    assert_eq!(body["max_results"], 2);
    assert_eq!(body["include_answer"], true);
    assert_eq!(body["include_domains"], json!(["docs.rs"]));
}

#[tokio::test]
async fn web_search_reports_http_errors_without_leaking_key() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(dir.path()).unwrap();
    let ctx = context_for(&workspace);

    let (base_url, _req_handle) = spawn_http_once(
        "401 Unauthorized",
        "application/json",
        r#"{"detail":{"error":"Invalid API key"}}"#.to_owned(),
    )
    .await;

    let tool = WebSearchTool::with_config(WebSearchConfig {
        base_url,
        api_key: Some("tvly-super-secret-value".to_owned()),
        key_resolver: None,
    });
    let outcome = tool.execute(json!({"query": "test"}), &ctx).await;
    assert!(outcome.is_error);
    assert!(
        outcome.text.contains("401 Unauthorized"),
        "{}",
        outcome.text
    );
    assert!(outcome.text.contains("Invalid API key"), "{}", outcome.text);
    assert!(
        !outcome.text.contains("tvly-super-secret-value"),
        "secret leaked: {}",
        outcome.text
    );
}

#[tokio::test]
async fn web_search_uses_key_resolver_when_api_key_unset() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(dir.path()).unwrap();
    let ctx = context_for(&workspace);

    let (base_url, req_handle) = spawn_http_once(
        "200 OK",
        "application/json",
        r#"{"query":"hi","results":[]}"#.to_owned(),
    )
    .await;

    let tool = WebSearchTool::with_config(WebSearchConfig {
        base_url,
        api_key: None,
        key_resolver: Some(Arc::new(|| Some("tvly-from-store".to_owned()))),
    });

    // Only assert resolver path when TAVILY_API_KEY isn't overriding in the outer env.
    if std::env::var_os("TAVILY_API_KEY").is_none() {
        let outcome = tool.execute(json!({"query": "hi"}), &ctx).await;
        assert!(!outcome.is_error, "{}", outcome.text);
        let raw_req = req_handle.await.unwrap();
        assert!(
            raw_req
                .to_ascii_lowercase()
                .contains("authorization: bearer tvly-from-store"),
            "{raw_req}"
        );
    }
}

#[tokio::test]
async fn web_fetch_renders_html_and_supports_paging() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(dir.path()).unwrap();
    let ctx = context_for(&workspace);

    let html = "<html><head><title>Page Title</title></head><body><h1>Hello</h1><p>Alpha Beta Gamma Delta</p></body></html>".to_owned();
    let (base_url, _req_handle) = spawn_http_once("200 OK", "text/html; charset=utf-8", html).await;

    let tool = WebFetchTool::with_config(WebFetchConfig {
        allow_private_ips: true,
    });
    assert!(tool.read_only());
    assert!(tool.parallel_safe());
    assert!(tool.allowed_in_plan_mode());

    let first = tool
        .execute(
            json!({"url": format!("{base_url}/doc"), "max_chars": 12}),
            &ctx,
        )
        .await;
    assert!(!first.is_error, "{}", first.text);
    assert!(first.text.contains("Title: Page Title"), "{}", first.text);
    assert!(first.text.contains("offset: 12"), "{}", first.text);
}

#[tokio::test]
async fn web_fetch_blocks_local_and_private_urls_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(dir.path()).unwrap();
    let ctx = context_for(&workspace);

    let tool = WebFetchTool::new();
    for bad in [
        "http://127.0.0.1:8080/secret",
        "http://localhost:3000/",
        "http://169.254.169.254/latest/meta-data/",
        "file:///etc/passwd",
        "http://user:pass@example.com/",
    ] {
        let outcome = tool.execute(json!({"url": bad}), &ctx).await;
        assert!(
            outcome.is_error,
            "expected `{bad}` to be refused: {}",
            outcome.text
        );
    }
}

#[tokio::test]
async fn web_fetch_rejects_binary_content_types() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(dir.path()).unwrap();
    let ctx = context_for(&workspace);

    let (base_url, _req_handle) =
        spawn_http_once("200 OK", "application/pdf", "%PDF-1.4".to_owned()).await;
    let tool = WebFetchTool::with_config(WebFetchConfig {
        allow_private_ips: true,
    });
    let outcome = tool
        .execute(json!({"url": format!("{base_url}/file.pdf")}), &ctx)
        .await;
    assert!(outcome.is_error);
    assert!(outcome.text.contains("application/pdf"), "{}", outcome.text);
}

#[tokio::test]
async fn web_search_allows_keyless_custom_proxy_base_url() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(dir.path()).unwrap();
    let ctx = context_for(&workspace);

    let (base_url, req_handle) = spawn_http_once(
        "200 OK",
        "application/json",
        r#"{"query":"proxy test","results":[{"title":"Proxy OK","url":"https://example.com","content":"Served via proxy.","score":0.9}]}"#.to_owned(),
    )
    .await;

    let tool = WebSearchTool::with_config(WebSearchConfig {
        base_url,
        api_key: None,
        key_resolver: None,
    });
    let outcome = tool.execute(json!({"query": "proxy test"}), &ctx).await;
    assert!(!outcome.is_error, "{}", outcome.text);
    assert!(outcome.text.contains("Proxy OK"), "{}", outcome.text);
    assert!(
        outcome.text.contains("Served via proxy."),
        "{}",
        outcome.text
    );

    let raw_req = req_handle.await.unwrap();
    assert!(raw_req.starts_with("POST /search "), "{raw_req}");
    if std::env::var_os("TAVILY_API_KEY").is_none() {
        assert!(
            !raw_req.to_ascii_lowercase().contains("authorization:"),
            "{raw_req}"
        );
    }
}

#[tokio::test]
#[ignore = "hits live proxy and public URL; run with KEEL_TAVILY_BASE_URL=... cargo test -p keel-tools --test web -- --ignored"]
async fn live_proxy_search_and_fetch_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(dir.path()).unwrap();
    let ctx = context_for(&workspace);

    let search = WebSearchTool::new();
    let search_out = search
        .execute(
            json!({
                "query": "rust reqwest documentation docs.rs",
                "max_results": 3,
                "include_domains": ["docs.rs"]
            }),
            &ctx,
        )
        .await;
    assert!(
        !search_out.is_error,
        "web_search failed: {}",
        search_out.text
    );
    assert!(
        search_out.text.contains("https://docs.rs"),
        "expected docs.rs URL in results:\n{}",
        search_out.text
    );

    let first_url = search_out
        .text
        .lines()
        .find_map(|line| line.strip_prefix("URL: "))
        .expect("at least one URL line in search output")
        .trim()
        .to_owned();

    let fetch = WebFetchTool::new();
    let fetch_out = fetch
        .execute(json!({"url": first_url, "max_chars": 2000}), &ctx)
        .await;
    assert!(!fetch_out.is_error, "web_fetch failed: {}", fetch_out.text);
    assert!(
        fetch_out.text.to_ascii_lowercase().contains("reqwest"),
        "expected fetched page to mention reqwest:\n{}",
        fetch_out.text
    );
}
