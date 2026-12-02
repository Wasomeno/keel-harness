//! The credential store, its resolver and the existing auth path.

use std::collections::BTreeMap;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

use futures_util::StreamExt;
use keel_llm_protocol::openai_chat::OpenAiChat;
use keel_llm_route::{
    Auth, CREDENTIALS_VERSION, Client, CredentialError, CredentialRef, CredentialSource,
    CredentialStore, Framing, OAuthTokenSet, Route, SecretResolver, StoreResolver,
};
use keel_llm_types::{Compat, ErrorKind, LlmEvent, Message, ProtocolId, Request};
use keel_testkit::{Chunk, FauxProvider, Turn};

fn store_in(directory: &tempfile::TempDir) -> CredentialStore {
    CredentialStore::at(directory.path().join("credentials.json"))
}

fn read_store(store: &CredentialStore) -> serde_json::Value {
    let text = fs::read_to_string(store.path()).expect("read the credential file");
    serde_json::from_str(&text).expect("the credential file is JSON")
}

#[test]
fn a_store_round_trips_keys_and_values() {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);

    store.set("openai", "sk-test-openai").expect("set");
    store
        .set("anthropic.work", "sk-test-anthropic")
        .expect("set");
    assert_eq!(
        store.list().expect("list"),
        vec!["anthropic.work".to_owned(), "openai".to_owned()]
    );
    assert_eq!(
        store.get("openai").expect("get").as_deref(),
        Some("sk-test-openai")
    );
    assert!(store.remove("openai").expect("remove"));
    assert!(!store.remove("openai").expect("remove again"));
    assert_eq!(
        store.list().expect("list"),
        vec!["anthropic.work".to_owned()]
    );

    let reloaded = store_in(&directory);
    assert_eq!(
        reloaded.get("anthropic.work").expect("get").as_deref(),
        Some("sk-test-anthropic")
    );
}

#[test]
fn the_file_is_versioned_and_a_newer_version_is_refused() {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    store.set("openai", "sk-test-versioned").expect("set");

    let file = read_store(&store);
    assert_eq!(file["version"], CREDENTIALS_VERSION);
    assert_eq!(file["credentials"]["openai"], "sk-test-versioned");

    fs::write(
        store.path(),
        r#"{"version":99,"credentials":{"openai":"sk-test-versioned"}}"#,
    )
    .expect("write a future version");
    let error = store.list().expect_err("a newer version is refused");
    assert!(error.to_string().contains("version 99"), "{error}");
    assert!(!error.to_string().contains("sk-test-versioned"), "{error}");
}

#[test]
fn an_absent_file_is_an_empty_store_not_an_error() {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    assert!(store.list().expect("list").is_empty());
    assert_eq!(store.get("openai").expect("get"), None);

    let resolver = StoreResolver::new(store);
    assert_eq!(resolver.resolve(&CredentialRef::from_store("openai")), None);
    assert_eq!(
        resolver
            .resolve_result(&CredentialRef::from_store("openai"))
            .expect("an absent file is not a failure"),
        None
    );
}

#[test]
fn invalid_keys_and_empty_secrets_are_refused_before_writing() {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);

    let error = store.set("bad key", "sk-test").expect_err("invalid key");
    assert!(error.to_string().contains("bad key"), "{error}");
    let error = store.set("openai", "   ").expect_err("empty secret");
    assert!(error.to_string().contains("openai"), "{error}");
    assert!(!store.path().exists(), "a rejected write creates no file");
}

#[cfg(unix)]
#[test]
fn the_file_is_0600_and_the_created_directory_is_0700() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().expect("temp dir");
    let path = root.path().join("private/credentials.json");
    let store = CredentialStore::at(&path);
    store.set("openai", "sk-test-permissions").expect("set");

    let file = fs::metadata(&path).expect("file metadata");
    assert_eq!(file.permissions().mode() & 0o777, 0o600);
    let parent = fs::metadata(path.parent().unwrap()).expect("directory metadata");
    assert_eq!(parent.permissions().mode() & 0o777, 0o700);
}

#[cfg(unix)]
#[test]
fn a_symlinked_credential_file_is_refused() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().expect("temp dir");
    let target = directory.path().join("target.json");
    fs::write(
        &target,
        r#"{"version":1,"credentials":{"openai":"sk-test-symlink-target"}}"#,
    )
    .expect("seed the target");
    let store = store_in(&directory);
    symlink(&target, store.path()).expect("symlink the credential path");

    let error = store.get("openai").expect_err("a symlink is refused");
    assert!(error.to_string().contains("symbolic link"), "{error}");
    assert!(
        !error.to_string().contains("sk-test-symlink-target"),
        "{error}"
    );

    let resolver = StoreResolver::new(store);
    assert!(
        resolver
            .resolve_result(&CredentialRef::from_store("openai"))
            .is_err(),
        "the resolver refuses the symlink too"
    );
}

#[cfg(unix)]
#[test]
fn a_fifo_at_the_credential_path_is_refused_without_blocking() {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    let status = std::process::Command::new("mkfifo")
        .arg(store.path())
        .status()
        .expect("run mkfifo");
    assert!(status.success(), "mkfifo failed: {status}");

    let error = store.get("openai").expect_err("a FIFO is refused");
    assert!(error.to_string().contains("not a regular file"), "{error}");
    assert!(error.to_string().contains("special file"), "{error}");
}

#[cfg(unix)]
#[test]
fn a_directory_at_the_credential_path_is_refused() {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    fs::create_dir(store.path()).expect("create a directory at the path");

    let error = store.get("openai").expect_err("a directory is refused");
    assert!(error.to_string().contains("not a regular file"), "{error}");
    assert!(error.to_string().contains("directory"), "{error}");
}

#[test]
fn empty_or_whitespace_stored_values_are_missing() {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    fs::write(
        store.path(),
        r#"{"version":1,"credentials":{"openai":"   ","anthropic":""}}"#,
    )
    .expect("seed unusable values");
    let resolver = StoreResolver::new(store);

    assert_eq!(resolver.resolve(&CredentialRef::from_store("openai")), None);
    assert_eq!(
        resolver
            .resolve_result(&CredentialRef::from_store("anthropic"))
            .expect("an unusable value is not a store failure"),
        None
    );

    let auth = Auth::bearer(CredentialRef::from_store("openai"));
    let error = auth.apply(&resolver).expect_err("no usable value");
    assert!(
        error.message.contains("store key `openai` is not set"),
        "{error}"
    );
    assert!(!error.message.contains("Bearer"), "{error}");
}

#[test]
fn a_wrong_json_shape_is_reported_separately_from_bad_syntax() {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    fs::write(
        store.path(),
        r#"{"version":"one","credentials":{"openai":"sk-test-shape"}}"#,
    )
    .expect("seed a typed field");
    let error = store.list().expect_err("a wrong shape is refused");
    assert!(error.to_string().contains("unreadable shape"), "{error}");
    assert!(!error.to_string().contains("sk-test-shape"), "{error}");
}

#[test]
fn a_missing_field_is_reported_as_a_shape_error() {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    fs::write(store.path(), "{}").expect("seed an empty object");

    let error = store.list().expect_err("a missing version is refused");
    assert!(
        matches!(error, CredentialError::Shape { .. }),
        "a missing field is a shape error, got {error:?}"
    );
    assert!(error.to_string().contains("unreadable shape"), "{error}");
}

#[test]
fn replacing_the_file_is_atomic_for_readers() {
    use std::sync::atomic::AtomicBool;

    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    store.set("openai", "0").expect("set");

    let stop = Arc::new(AtomicBool::new(false));
    let failures = Arc::new(std::sync::Mutex::new(Vec::new()));
    let reader_store = store.clone();
    let reader_stop = stop.clone();
    let reader_failures = failures.clone();
    let reader = std::thread::spawn(move || {
        while !reader_stop.load(Ordering::Relaxed) {
            match reader_store.get("openai") {
                Ok(Some(value)) if value.parse::<u32>().is_ok() => {}
                Ok(other) => reader_failures
                    .lock()
                    .expect("failures")
                    .push(format!("unexpected value: {other:?}")),
                Err(error) => reader_failures
                    .lock()
                    .expect("failures")
                    .push(error.to_string()),
            }
        }
    });

    for value in 1..=200u32 {
        store
            .set("openai", &value.to_string())
            .expect("replace the file");
    }
    stop.store(true, Ordering::Relaxed);
    reader.join().expect("reader");
    let failures = failures.lock().expect("failures");
    assert!(failures.is_empty(), "{failures:?}");

    let leftovers: Vec<_> = fs::read_dir(directory.path())
        .expect("read the directory")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(leftovers, vec!["credentials.json"]);
}

#[test]
fn a_corrupt_file_is_an_error_without_its_contents() {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    fs::write(
        store.path(),
        r#"{"version":1,"credentials":{"openai":"sk-test-corrupt"#,
    )
    .expect("write a truncated file");
    let resolver = StoreResolver::new(store);

    let error = resolver
        .resolve_result(&CredentialRef::from_store("openai"))
        .expect_err("a corrupt file is not a missing credential");
    assert_eq!(error.kind, ErrorKind::Auth);
    assert!(error.message.contains("not valid JSON"), "{error}");
    assert!(!error.message.contains("sk-test-corrupt"), "{error}");
}

#[test]
fn required_auth_reports_a_broken_store() {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    fs::write(
        store.path(),
        r#"{"version":1,"credentials":{"openai":"sk-test-strict"#,
    )
    .expect("write a truncated file");
    let resolver = StoreResolver::new(store);

    let cases = [
        Auth::bearer(CredentialRef::from_store("openai")),
        Auth::Header {
            name: "x-api-key".to_owned(),
            credential: CredentialRef::from_store("openai"),
        },
        Auth::Query {
            param: "key".to_owned(),
            credential: CredentialRef::from_store("openai"),
        },
    ];
    for auth in cases {
        let error = auth
            .apply(&resolver)
            .expect_err("required auth must not swallow a broken store");
        assert_eq!(error.kind, ErrorKind::Auth);
        assert!(error.message.contains("not valid JSON"), "{error}");
        assert!(!error.message.contains("sk-test-strict"), "{error}");
    }
}

struct CountingSource {
    key: String,
    value: String,
    loads: AtomicUsize,
}

impl CredentialSource for CountingSource {
    fn load(&self) -> Result<BTreeMap<String, String>, CredentialError> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        // Give a concurrent caller time to reach the refresh gate. The
        // assertions do not depend on the timing; this only makes the overlap
        // real for a multi-threaded client test.
        std::thread::sleep(std::time::Duration::from_millis(50));
        Ok(BTreeMap::from([(self.key.clone(), self.value.clone())]))
    }
}

#[test]
fn concurrent_resolves_share_one_store_read() {
    const THREADS: usize = 16;

    let source = Arc::new(CountingSource {
        key: "openai".to_owned(),
        value: "sk-test-shared".to_owned(),
        loads: AtomicUsize::new(0),
    });
    let resolver = Arc::new(StoreResolver::with_source(source.clone()));
    let start = Arc::new(Barrier::new(THREADS + 1));

    let mut handles = Vec::new();
    for _ in 0..THREADS {
        let resolver = resolver.clone();
        let start = start.clone();
        handles.push(std::thread::spawn(move || {
            start.wait();
            resolver.resolve(&CredentialRef::from_store("openai"))
        }));
    }
    start.wait();
    let values: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().expect("thread"))
        .collect();

    assert_eq!(
        source.loads.load(Ordering::SeqCst),
        1,
        "concurrent misses must coalesce into one read"
    );
    assert!(
        values
            .iter()
            .all(|value| value.as_deref() == Some("sk-test-shared")),
        "{values:?}"
    );
}

#[test]
fn a_cached_key_stays_cached_until_a_reload() {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    store.set("openai", "sk-test-first").expect("set");
    let resolver = StoreResolver::new(store.clone());

    assert_eq!(
        resolver.resolve(&CredentialRef::from_store("openai")),
        Some("sk-test-first".to_owned())
    );
    store.set("openai", "sk-test-second").expect("set");
    assert_eq!(
        resolver.resolve(&CredentialRef::from_store("openai")),
        Some("sk-test-first".to_owned()),
        "a hit is served from the snapshot"
    );
    resolver.reload().expect("reload");
    assert_eq!(
        resolver.resolve(&CredentialRef::from_store("openai")),
        Some("sk-test-second".to_owned())
    );

    store.set("anthropic", "sk-test-new-key").expect("set");
    assert_eq!(
        resolver.resolve(&CredentialRef::from_store("anthropic")),
        Some("sk-test-new-key".to_owned()),
        "a miss reloads and sees a newly added key"
    );
}

#[test]
fn environment_wins_and_the_store_is_the_fallback() {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    store.set("openai", "sk-test-store").expect("set");
    let resolver = StoreResolver::new(store);

    let from_path = CredentialRef::from_env("PATH").with_store_key("openai");
    assert_eq!(
        resolver.resolve(&from_path),
        std::env::var("PATH").ok(),
        "an environment value wins over the store"
    );

    let missing_env = "KEEL_TEST_CREDENTIAL_NOT_SET_7A3F";
    assert!(std::env::var_os(missing_env).is_none());
    let fallback = CredentialRef::from_env(missing_env).with_store_key("openai");
    assert_eq!(
        resolver.resolve(&fallback),
        Some("sk-test-store".to_owned()),
        "a missing environment variable falls back to the store"
    );
}

#[test]
fn a_missing_credential_names_both_sources_and_no_value() {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    store.set("other", "sk-test-unrelated").expect("set");
    let resolver = StoreResolver::new(store);

    let credential =
        CredentialRef::from_env("KEEL_TEST_MISSING_OPENAI_KEY").with_store_key("openai");
    let auth = Auth::bearer(credential);
    let error = auth.apply(&resolver).expect_err("no credential is set");

    assert_eq!(error.kind, ErrorKind::Auth);
    assert!(
        error.message.contains("KEEL_TEST_MISSING_OPENAI_KEY"),
        "{error}"
    );
    assert!(error.message.contains("store key `openai`"), "{error}");
    assert!(!error.message.contains("sk-test-unrelated"), "{error}");
}

#[test]
fn debug_output_never_contains_a_secret() {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    store.set("openai", "sk-test-debug-secret").expect("set");
    let resolver = StoreResolver::new(store.clone());
    assert_eq!(
        resolver.resolve(&CredentialRef::from_store("openai")),
        Some("sk-test-debug-secret".to_owned())
    );

    let text = format!("{store:?} {resolver:?}");
    assert!(!text.contains("sk-test-debug-secret"), "{text}");
}

fn answer_turn(text: &str) -> Turn {
    Turn::sse(vec![
        Chunk::text(format!(
            "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{}}},\"finish_reason\":null}}]}}\n\n",
            serde_json::json!(text)
        )),
        Chunk::text(
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        ),
        Chunk::text("data: [DONE]\n\n"),
    ])
}

fn route_with(endpoint: impl Into<String>, auth: Auth) -> Route {
    Route {
        provider: "test".into(),
        model: "gpt-4.1".into(),
        endpoint: endpoint.into(),
        protocol: Arc::new(OpenAiChat::new(Compat::for_protocol(
            ProtocolId::OpenAiChat,
        ))),
        auth,
        framing: Framing::Sse,
        headers: Vec::new(),
        context_window: 0,
        max_output_tokens: 0,
    }
}

fn route(endpoint: impl Into<String>) -> Route {
    route_with(endpoint, Auth::bearer(CredentialRef::from_store("test")))
}

fn request() -> Request {
    Request::new("gpt-4.1").messages(vec![Message::user("hi")])
}

#[tokio::test]
async fn a_client_request_resolves_the_stored_secret() {
    let provider = FauxProvider::start(vec![answer_turn("ok")]).await;

    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    store
        .set("test", "sk-test-through-the-client")
        .expect("store the secret");
    let client = Client::with_resolver(Arc::new(StoreResolver::new(store))).expect("client");

    let mut stream = client
        .stream(&route(provider.url()), &request())
        .await
        .expect("the request starts");
    while let Some(event) = stream.next().await {
        if matches!(event.expect("event"), LlmEvent::Done { .. }) {
            break;
        }
    }

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer sk-test-through-the-client")
    );
    assert_eq!(
        requests[0].json()["messages"][0]["content"],
        "hi",
        "the normal request path is unchanged"
    );
    assert!(!format!("{client:?}").contains("sk-test-through-the-client"));
}

#[tokio::test]
async fn optional_bearer_sends_an_anonymous_request_when_the_store_is_broken() {
    let provider = FauxProvider::start(vec![answer_turn("anonymous")]).await;
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    fs::write(
        store.path(),
        r#"{"version":1,"credentials":{"custom":"sk-test-broken-store"#,
    )
    .expect("write a truncated store");
    let client = Client::with_resolver(Arc::new(StoreResolver::new(store))).expect("client");
    let route = route_with(
        provider.url(),
        Auth::OptionalBearer {
            credential: CredentialRef::from_store("custom"),
        },
    );

    let mut stream = client
        .stream(&route, &request())
        .await
        .expect("optional auth does not fail on a broken store");
    while let Some(event) = stream.next().await {
        if matches!(event.expect("event"), LlmEvent::Done { .. }) {
            break;
        }
    }

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].header("authorization"),
        None,
        "the request is anonymous"
    );
}

#[tokio::test]
async fn optional_bearer_stays_anonymous_for_a_newer_store_version() {
    let provider = FauxProvider::start(vec![answer_turn("anonymous-v2")]).await;
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    fs::write(
        store.path(),
        r#"{"version":2,"credentials":{"custom":"sk-test-newer-store"}}"#,
    )
    .expect("write a newer version");
    let client = Client::with_resolver(Arc::new(StoreResolver::new(store))).expect("client");
    let route = route_with(
        provider.url(),
        Auth::OptionalBearer {
            credential: CredentialRef::from_store("custom"),
        },
    );

    let mut stream = client
        .stream(&route, &request())
        .await
        .expect("optional auth does not fail on a newer version");
    while let Some(event) = stream.next().await {
        if matches!(event.expect("event"), LlmEvent::Done { .. }) {
            break;
        }
    }

    let requests = provider.requests().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].header("authorization"),
        None,
        "the request is anonymous"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_client_requests_share_one_store_read() {
    let provider = FauxProvider::start(vec![answer_turn("one"), answer_turn("two")]).await;
    let source = Arc::new(CountingSource {
        key: "test".to_owned(),
        value: "sk-test-concurrent-client".to_owned(),
        loads: AtomicUsize::new(0),
    });
    let client = Arc::new(
        Client::with_resolver(Arc::new(StoreResolver::with_source(source.clone())))
            .expect("client"),
    );
    let route = Arc::new(route(provider.url()));
    let start = Arc::new(tokio::sync::Barrier::new(2));

    let mut handles = Vec::new();
    for _ in 0..2 {
        let client = client.clone();
        let route = route.clone();
        let start = start.clone();
        handles.push(tokio::spawn(async move {
            start.wait().await;
            let mut stream = client
                .stream(&route, &request())
                .await
                .expect("the request starts");
            while let Some(event) = stream.next().await {
                if matches!(event.expect("event"), LlmEvent::Done { .. }) {
                    break;
                }
            }
        }));
    }
    for handle in handles {
        handle.await.expect("request task");
    }

    assert_eq!(
        source.loads.load(Ordering::SeqCst),
        1,
        "two concurrent client requests read the store once"
    );
    let requests = provider.requests().await;
    assert_eq!(requests.len(), 2);
    assert!(
        requests
            .iter()
            .all(|request| request.header("authorization")
                == Some("Bearer sk-test-concurrent-client")),
        "both requests share the resolved value"
    );
}

async fn spawn_token_server(
    responses: Vec<(&'static str, String)>,
) -> (
    String,
    Arc<AtomicUsize>,
    tokio::sync::mpsc::Receiver<String>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind token server");
    let addr = listener.local_addr().expect("addr");
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = hits.clone();
    let (tx, rx) = tokio::sync::mpsc::channel(8);

    tokio::spawn(async move {
        for (status, body) in responses {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            hits_bg.fetch_add(1, Ordering::SeqCst);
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
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    (format!("http://{addr}/oauth2/token"), hits, rx)
}

#[test]
fn oauth_token_set_round_trips_alongside_plain_secrets() {
    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    store.set("openai", "sk-test-plain").expect("set plain");

    let tokens = OAuthTokenSet {
        access_token: "oauth-acc-live".to_owned(),
        refresh_token: Some("oauth-ref-live".to_owned()),
        expires_at: Some(4_000_000_000),
        token_type: "Bearer".to_owned(),
        client_id: Some("grok-client".to_owned()),
        token_url: Some("https://auth.x.ai/oauth2/token".to_owned()),
    };
    store.set_oauth("grok", &tokens).expect("set oauth");

    assert_eq!(
        store.list().expect("list"),
        vec!["grok".to_owned(), "openai".to_owned()]
    );
    assert_eq!(
        store.get("openai").expect("get plain").as_deref(),
        Some("sk-test-plain")
    );
    assert_eq!(
        store.get("grok").expect("get oauth as secret").as_deref(),
        Some("oauth-acc-live")
    );
    assert_eq!(store.get_oauth("openai").expect("plain is not oauth"), None);
    assert_eq!(
        store.get_oauth("grok").expect("get oauth"),
        Some(tokens.clone())
    );

    let raw = read_store(&store);
    assert_eq!(raw["credentials"]["openai"], "sk-test-plain");
    assert_eq!(raw["credentials"]["grok"]["access_token"], "oauth-acc-live");
}

#[tokio::test]
async fn store_resolver_uses_valid_oauth_token_without_refreshing() {
    let (token_url, hits, _rx) = spawn_token_server(vec![]).await;
    let provider = FauxProvider::start(vec![answer_turn("oauth ok")]).await;

    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    store
        .set_oauth(
            "test",
            &OAuthTokenSet {
                access_token: "oauth-valid-token".to_owned(),
                refresh_token: Some("oauth-unused-refresh".to_owned()),
                expires_at: Some(4_000_000_000),
                token_type: "Bearer".to_owned(),
                client_id: Some("test-client".to_owned()),
                token_url: Some(token_url),
            },
        )
        .expect("store oauth");

    let client = Client::with_resolver(Arc::new(StoreResolver::new(store))).expect("client");
    let mut stream = client
        .stream(&route(provider.url()), &request())
        .await
        .expect("stream starts");
    while let Some(event) = stream.next().await {
        if matches!(event.expect("event"), LlmEvent::Done { .. }) {
            break;
        }
    }

    assert_eq!(hits.load(Ordering::SeqCst), 0);
    let requests = provider.requests().await;
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer oauth-valid-token")
    );
}

#[tokio::test]
async fn store_resolver_refreshes_expired_oauth_token_and_persists_rotation() {
    let (token_url, hits, mut token_reqs) = spawn_token_server(vec![(
        "200 OK",
        r#"{"access_token":"oauth-refreshed-acc","refresh_token":"oauth-rotated-ref","expires_in":3600,"token_type":"Bearer"}"#.to_owned(),
    )])
    .await;
    let provider = FauxProvider::start(vec![answer_turn("refreshed ok")]).await;

    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    store
        .set_oauth(
            "test",
            &OAuthTokenSet {
                access_token: "oauth-expired-acc".to_owned(),
                refresh_token: Some("oauth-initial-ref".to_owned()),
                expires_at: Some(1),
                token_type: "Bearer".to_owned(),
                client_id: Some("grok-client".to_owned()),
                token_url: Some(token_url),
            },
        )
        .expect("store expired oauth");

    let client =
        Client::with_resolver(Arc::new(StoreResolver::new(store.clone()))).expect("client");
    let mut stream = client
        .stream(&route(provider.url()), &request())
        .await
        .expect("refreshed stream starts");
    while let Some(event) = stream.next().await {
        if matches!(event.expect("event"), LlmEvent::Done { .. }) {
            break;
        }
    }

    assert_eq!(hits.load(Ordering::SeqCst), 1);
    let refresh_req = token_reqs.recv().await.expect("refresh req");
    assert!(refresh_req.contains("grant_type=refresh_token"));
    assert!(refresh_req.contains("refresh_token=oauth-initial-ref"));
    assert!(refresh_req.contains("client_id=grok-client"));

    let requests = provider.requests().await;
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer oauth-refreshed-acc")
    );

    let persisted = store
        .get_oauth("test")
        .expect("read persisted")
        .expect("oauth entry");
    assert_eq!(persisted.access_token, "oauth-refreshed-acc");
    assert_eq!(
        persisted.refresh_token.as_deref(),
        Some("oauth-rotated-ref")
    );
}

#[tokio::test]
async fn oauth_debug_and_refresh_errors_never_leak_tokens() {
    let (token_url, _hits, _rx) = spawn_token_server(vec![(
        "401 Unauthorized",
        r#"{"error":"invalid_grant","error_description":"refresh token expired"}"#.to_owned(),
    )])
    .await;

    let directory = tempfile::tempdir().expect("temp dir");
    let store = store_in(&directory);
    store
        .set_oauth(
            "grok",
            &OAuthTokenSet {
                access_token: "secret-acc-never-leak".to_owned(),
                refresh_token: Some("secret-ref-never-leak".to_owned()),
                expires_at: Some(1),
                token_type: "Bearer".to_owned(),
                client_id: Some("grok-client".to_owned()),
                token_url: Some(token_url),
            },
        )
        .expect("store");
    let resolver = StoreResolver::new(store.clone());

    let debug_text = format!("{store:?} {resolver:?}");
    assert!(
        !debug_text.contains("secret-acc-never-leak"),
        "{debug_text}"
    );
    assert!(
        !debug_text.contains("secret-ref-never-leak"),
        "{debug_text}"
    );

    let error = tokio::task::spawn_blocking(move || {
        resolver.resolve_result(&CredentialRef::from_store("grok"))
    })
    .await
    .expect("join")
    .expect_err("expired refresh failure");
    assert_eq!(error.kind, ErrorKind::Auth);
    assert!(error.message.contains("grok"), "{error}");
    assert!(error.message.contains("invalid_grant"), "{error}");
    assert!(!error.message.contains("secret-acc-never-leak"), "{error}");
    assert!(!error.message.contains("secret-ref-never-leak"), "{error}");
}
