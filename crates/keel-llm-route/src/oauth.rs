//! OAuth 2.0 authentication flows (Authorization Code + PKCE, Device Code, and token refresh).
//!
//! Designed primarily for interactive CLI sign-in (such as Grok / xAI via
//! `https://auth.x.ai`) and automatic single-flight token refresh inside
//! [`crate::StoreResolver`]. Secrets (`access_token`, `refresh_token`,
//! authorization codes, and PKCE verifiers) are never written to `Debug`
//! output or error strings.

use std::fmt;
use std::io::ErrorKind as IoErrorKind;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::header::CONTENT_TYPE;
use ring::digest::{SHA256, digest};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use url::Url;

/// Default OAuth public client ID for Grok CLI flows on `auth.x.ai`.
pub const GROK_DEFAULT_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";

/// Default loopback callback port used by Grok CLI OAuth flows.
pub const GROK_DEFAULT_CALLBACK_PORT: u16 = 56121;

/// Default authorize endpoint for Grok / xAI OAuth.
pub const GROK_AUTHORIZE_URL: &str = "https://auth.x.ai/oauth2/authorize";

/// Default token endpoint for Grok / xAI OAuth.
pub const GROK_TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";

/// Default device authorization endpoint for Grok / xAI OAuth.
pub const GROK_DEVICE_AUTHORIZE_URL: &str = "https://auth.x.ai/oauth2/device/code";

/// Default OAuth public client ID for OpenAI ChatGPT / Codex subscription flows.
pub const OPENAI_DEFAULT_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

/// Default loopback callback port registered for OpenAI ChatGPT / Codex OAuth.
pub const OPENAI_DEFAULT_CALLBACK_PORT: u16 = 1455;

/// Default loopback callback host registered for OpenAI ChatGPT / Codex OAuth.
pub const OPENAI_DEFAULT_CALLBACK_HOST: &str = "localhost";

/// Default loopback callback path registered for OpenAI ChatGPT / Codex OAuth.
pub const OPENAI_DEFAULT_CALLBACK_PATH: &str = "/auth/callback";

/// Default authorize endpoint for OpenAI ChatGPT / Codex OAuth.
pub const OPENAI_AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";

/// Default token endpoint for OpenAI ChatGPT / Codex OAuth.
pub const OPENAI_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";

/// ChatGPT Codex subscription Responses API endpoint.
pub const OPENAI_CODEX_RESPONSES_URL: &str = "https://chatgpt.com/backend-api/codex/responses";

const MAX_CALLBACK_REQUEST_BYTES: usize = 16 * 1024;
const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_OAUTH_ERROR_CHARS: usize = 300;

/// Configuration for an OAuth 2.0 provider.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthProviderConfig {
    pub authorize_url: String,
    pub token_url: String,
    pub device_authorize_url: Option<String>,
    pub client_id: String,
    pub scopes: Vec<String>,
    /// Fixed loopback callback port, or `None` (or `Some(0)`) for an ephemeral port.
    pub callback_port: Option<u16>,
    /// Hostname used in `redirect_uri` (defaults to `"127.0.0.1"`).
    pub callback_host: Option<String>,
    /// Path used in `redirect_uri` and accepted by the loopback server (defaults to `"/callback"`).
    pub callback_path: Option<String>,
    /// When `true`, fail instead of falling back to an ephemeral port if `callback_port` is busy.
    pub strict_callback_port: bool,
    /// Additional query parameters appended to the authorize URL.
    pub extra_authorize_params: Vec<(String, String)>,
}

impl OAuthProviderConfig {
    /// Default OAuth 2.0 / OIDC configuration for Grok (`xAI`).
    pub fn grok() -> Self {
        Self {
            authorize_url: GROK_AUTHORIZE_URL.to_owned(),
            token_url: GROK_TOKEN_URL.to_owned(),
            device_authorize_url: Some(GROK_DEVICE_AUTHORIZE_URL.to_owned()),
            client_id: GROK_DEFAULT_CLIENT_ID.to_owned(),
            scopes: vec![
                "openid".to_owned(),
                "profile".to_owned(),
                "email".to_owned(),
                "offline_access".to_owned(),
                "grok-cli:access".to_owned(),
                "api:access".to_owned(),
                "conversations:read".to_owned(),
                "conversations:write".to_owned(),
                "workspaces:read".to_owned(),
            ],
            callback_port: Some(GROK_DEFAULT_CALLBACK_PORT),
            callback_host: None,
            callback_path: None,
            strict_callback_port: false,
            extra_authorize_params: Vec::new(),
        }
    }

    /// Default OAuth 2.0 / OIDC configuration for OpenAI ChatGPT Plus/Pro / Codex subscriptions.
    pub fn openai() -> Self {
        Self {
            authorize_url: OPENAI_AUTHORIZE_URL.to_owned(),
            token_url: OPENAI_TOKEN_URL.to_owned(),
            device_authorize_url: None,
            client_id: OPENAI_DEFAULT_CLIENT_ID.to_owned(),
            scopes: vec![
                "openid".to_owned(),
                "profile".to_owned(),
                "email".to_owned(),
                "offline_access".to_owned(),
            ],
            callback_port: Some(OPENAI_DEFAULT_CALLBACK_PORT),
            callback_host: Some(OPENAI_DEFAULT_CALLBACK_HOST.to_owned()),
            callback_path: Some(OPENAI_DEFAULT_CALLBACK_PATH.to_owned()),
            strict_callback_port: true,
            extra_authorize_params: vec![
                ("id_token_add_organizations".to_owned(), "true".to_owned()),
                ("codex_cli_simplified_flow".to_owned(), "true".to_owned()),
                ("originator".to_owned(), "codex_cli_rs".to_owned()),
            ],
        }
    }
}

/// Persisted OAuth 2.0 tokens and metadata needed for automatic refresh.
///
/// `Debug` redacts `access_token` and `refresh_token`.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OAuthTokenSet {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default = "default_token_type")]
    pub token_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_url: Option<String>,
}

impl OAuthTokenSet {
    /// Returns `true` when `expires_at` is set and within `skew_secs` of `now_epoch_secs`.
    pub fn is_expired(&self, now_epoch_secs: u64, skew_secs: u64) -> bool {
        self.expires_at
            .is_some_and(|exp| now_epoch_secs.saturating_add(skew_secs) >= exp)
    }
}

impl fmt::Debug for OAuthTokenSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthTokenSet")
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_at", &self.expires_at)
            .field("token_type", &self.token_type)
            .field("client_id", &self.client_id)
            .field("token_url", &self.token_url)
            .finish()
    }
}

fn default_token_type() -> String {
    "Bearer".to_owned()
}

/// Information displayed to the user during the OAuth 2.0 Device Authorization flow.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceCodePrompt {
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub user_code: String,
    pub expires_in: u64,
    pub interval: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    #[error("failed to generate cryptographic randomness")]
    Random,
    #[error("invalid OAuth URL `{url}`: {reason}")]
    InvalidUrl { url: String, reason: String },
    #[error("failed to bind local OAuth callback listener on 127.0.0.1:{port}: {source}")]
    Bind {
        port: u16,
        #[source]
        source: std::io::Error,
    },
    #[error("OAuth callback listener I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("OAuth login timed out waiting for authorization")]
    Timeout,
    #[error("OAuth authorization was denied ({error}): {description}")]
    AuthorizationDenied { error: String, description: String },
    #[error("OAuth callback state mismatch; aborting login")]
    StateMismatch,
    #[error("OAuth callback did not contain an authorization code")]
    MissingCode,
    #[error("OAuth HTTP request failed: {0}")]
    Http(String),
    #[error("OAuth token endpoint returned HTTP {status}: {message}")]
    TokenRejected { status: u16, message: String },
    #[error("invalid OAuth JSON response: {0}")]
    InvalidResponse(String),
    #[error("{0}")]
    Unsupported(String),
}

/// Builds a default `reqwest::Client` configured for OAuth requests.
pub fn default_http_client() -> Result<reqwest::Client, OAuthError> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| OAuthError::Http(error.to_string()))
}

/// Generates a `(code_verifier, code_challenge)` PKCE pair using S256 (RFC 7636).
pub fn generate_pkce_pair() -> Result<(String, String), OAuthError> {
    let verifier = random_base64url(32)?;
    let challenge = pkce_challenge_s256(&verifier);
    Ok((verifier, challenge))
}

/// Computes the RFC 7636 `S256` challenge for a `code_verifier`.
pub fn pkce_challenge_s256(code_verifier: &str) -> String {
    let hash = digest(&SHA256, code_verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(hash.as_ref())
}

/// Generates a cryptographically random `state` token.
pub fn generate_state() -> Result<String, OAuthError> {
    random_base64url(16)
}

fn random_base64url(byte_len: usize) -> Result<String, OAuthError> {
    let rng = SystemRandom::new();
    let mut bytes = vec![0u8; byte_len];
    rng.fill(&mut bytes).map_err(|_| OAuthError::Random)?;
    Ok(URL_SAFE_NO_PAD.encode(&bytes))
}

/// Runs an interactive OAuth 2.0 Authorization Code + PKCE login with a local loopback server.
///
/// Calls `on_authorize_url` with the full authorization URL as soon as the callback listener
/// is bound, then waits up to `timeout` for the browser redirect.
pub async fn login_pkce<F>(
    http: &reqwest::Client,
    config: &OAuthProviderConfig,
    timeout: Duration,
    on_authorize_url: F,
) -> Result<OAuthTokenSet, OAuthError>
where
    F: FnOnce(&str),
{
    login_pkce_or_paste(
        http,
        config,
        timeout,
        on_authorize_url,
        std::future::pending(),
    )
    .await
}

/// Runs an OAuth 2.0 Authorization Code + PKCE login, racing a local loopback
/// HTTP callback listener against `paste_future` (such as stdin input when the
/// IdP displays a copy-paste code or redirect URL instead of hitting localhost).
pub async fn login_pkce_or_paste<F, P>(
    http: &reqwest::Client,
    config: &OAuthProviderConfig,
    timeout: Duration,
    on_authorize_url: F,
    paste_future: P,
) -> Result<OAuthTokenSet, OAuthError>
where
    F: FnOnce(&str),
    P: std::future::Future<Output = Option<String>>,
{
    let requested_port = config.callback_port.unwrap_or(0);
    let listener = match TcpListener::bind(("127.0.0.1", requested_port)).await {
        Ok(listener) => listener,
        Err(source)
            if requested_port != 0
                && !config.strict_callback_port
                && source.kind() == IoErrorKind::AddrInUse =>
        {
            TcpListener::bind(("127.0.0.1", 0))
                .await
                .map_err(|fallback_err| OAuthError::Bind {
                    port: 0,
                    source: fallback_err,
                })?
        }
        Err(source) => {
            return Err(OAuthError::Bind {
                port: requested_port,
                source,
            });
        }
    };
    let local_port = listener.local_addr()?.port();
    let callback_host = config
        .callback_host
        .as_deref()
        .filter(|h| !h.trim().is_empty())
        .unwrap_or("127.0.0.1");
    let callback_path = config
        .callback_path
        .as_deref()
        .filter(|p| !p.trim().is_empty())
        .unwrap_or("/callback");
    // When `redirect_uri` uses `localhost`, browsers on macOS/Linux may connect
    // to `[::1]` before falling back to `127.0.0.1`. Bind an optional IPv6
    // loopback sibling on the same port when available.
    let ipv6_listener = if callback_host.eq_ignore_ascii_case("localhost") {
        TcpListener::bind(("::1", local_port)).await.ok()
    } else {
        None
    };
    let redirect_uri = format!("http://{callback_host}:{local_port}{callback_path}");

    let (code_verifier, code_challenge) = generate_pkce_pair()?;
    let state = generate_state()?;
    let authorize_url = build_authorize_url(config, &redirect_uri, &state, &code_challenge)?;

    on_authorize_url(authorize_url.as_str());

    let (code, callback) = tokio::time::timeout(timeout, async {
        let mut callback_fut = std::pin::pin!(accept_callback_either(
            &listener,
            ipv6_listener.as_ref(),
            callback_path,
            &state,
        ));
        let mut paste_fut = std::pin::pin!(paste_future);
        let mut paste_done = false;
        loop {
            tokio::select! {
                res = &mut callback_fut => return res,
                pasted = &mut paste_fut, if !paste_done => {
                    paste_done = true;
                    if let Some(raw) = pasted {
                        return parse_pasted_authorization_input(&raw, &state).map(|code| (code, None));
                    }
                }
            }
        }
    })
    .await
    .map_err(|_| OAuthError::Timeout)??;

    let result =
        exchange_authorization_code(http, config, &code, &redirect_uri, &code_verifier).await;
    if let Some(mut stream) = callback {
        let (status, page) = if result.is_ok() {
            ("200 OK", oauth_success_page(&authorize_url))
        } else {
            (
                "502 Bad Gateway",
                html_page(
                    "Sign-in could not finish",
                    "Keel could not complete the sign-in. Close this tab and try again in Keel.",
                ),
            )
        };
        let _ = write_http_response(&mut stream, status, "text/html; charset=utf-8", &page).await;
    }
    result
}

/// Extracts `chatgpt_account_id` from an OpenAI ChatGPT / Codex OAuth JWT access token.
///
/// Decodes the unverified JWT payload segment (never logging the token) and reads
/// `claims["https://api.openai.com/auth"]["chatgpt_account_id"]`.
fn decode_jwt_claims(access_token: &str) -> Option<serde_json::Value> {
    let payload_b64 = access_token.split('.').nth(1)?;
    let trimmed = payload_b64.trim_end_matches('=');
    let payload_bytes = URL_SAFE_NO_PAD.decode(trimmed).ok()?;
    serde_json::from_slice(&payload_bytes).ok()
}

/// Extracts `chatgpt_account_id` from the `https://api.openai.com/auth` JWT claim.
pub fn extract_chatgpt_account_id(access_token: &str) -> Option<String> {
    let claims = decode_jwt_claims(access_token)?;
    claims
        .get("https://api.openai.com/auth")
        .and_then(|auth| auth.get("chatgpt_account_id"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

fn extract_jwt_exp(access_token: &str) -> Option<u64> {
    let claims = decode_jwt_claims(access_token)?;
    claims.get("exp").and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_f64().filter(|f| *f > 0.0).map(|f| f as u64))
    })
}

/// Parses either a pasted redirect callback URL (extracting `code` and checking `state`)
/// or a bare authorization code copied from the provider's sign-in page.
pub fn parse_pasted_authorization_input(
    input: &str,
    expected_state: &str,
) -> Result<String, OAuthError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(OAuthError::MissingCode);
    }

    let url = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Url::parse(trimmed).ok()
    } else if (trimmed.starts_with('/') && trimmed.contains('?')) || trimmed.starts_with('?') {
        Url::parse(&format!("http://127.0.0.1{trimmed}")).ok()
    } else {
        None
    };

    if let Some(parsed) = url {
        let mut code = None;
        let mut state = None;
        let mut error = None;
        let mut error_description = None;
        for (key, value) in parsed.query_pairs() {
            match key.as_ref() {
                "code" => code = Some(value.into_owned()),
                "state" => state = Some(value.into_owned()),
                "error" => error = Some(value.into_owned()),
                "error_description" => error_description = Some(value.into_owned()),
                _ => {}
            }
        }
        if let Some(err_code) = error {
            return Err(OAuthError::AuthorizationDenied {
                error: sanitize_message(&err_code),
                description: sanitize_message(
                    error_description
                        .as_deref()
                        .unwrap_or("authorization failed"),
                ),
            });
        }
        if let Some(returned_state) = state
            && returned_state != expected_state
        {
            return Err(OAuthError::StateMismatch);
        }
        return code
            .filter(|value| !value.trim().is_empty())
            .ok_or(OAuthError::MissingCode);
    }

    Ok(trimmed.to_owned())
}

/// Runs the OAuth 2.0 Device Authorization Grant flow (RFC 8628).
pub async fn login_device<F>(
    http: &reqwest::Client,
    config: &OAuthProviderConfig,
    on_prompt: F,
) -> Result<OAuthTokenSet, OAuthError>
where
    F: FnOnce(&DeviceCodePrompt),
{
    let device_url = config.device_authorize_url.as_deref().ok_or_else(|| {
        OAuthError::Unsupported("this provider does not define a device authorization URL".into())
    })?;

    let mut pairs = vec![("client_id", config.client_id.as_str())];
    let scope_joined = config.scopes.join(" ");
    if !scope_joined.is_empty() {
        pairs.push(("scope", scope_joined.as_str()));
    }
    let body = encode_form(&pairs);

    let response = http
        .post(device_url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|error| OAuthError::Http(error.to_string()))?;

    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| OAuthError::Http(error.to_string()))?;
    if !status.is_success() {
        return Err(parse_oauth_error_response(status.as_u16(), &text));
    }

    let device: DeviceAuthorizationResponse = serde_json::from_str(&text)
        .map_err(|error| OAuthError::InvalidResponse(error.to_string()))?;

    let prompt = DeviceCodePrompt {
        verification_uri: device.verification_uri,
        verification_uri_complete: device.verification_uri_complete,
        user_code: device.user_code,
        expires_in: device.expires_in,
        interval: device.interval,
    };
    on_prompt(&prompt);

    let deadline = Instant::now() + Duration::from_secs(device.expires_in.max(1));
    let mut interval_secs = device.interval;

    loop {
        let wait = if interval_secs == 0 {
            Duration::from_millis(10)
        } else {
            Duration::from_secs(interval_secs)
        };
        if Instant::now() + wait > deadline {
            return Err(OAuthError::Timeout);
        }
        tokio::time::sleep(wait).await;

        let poll_body = encode_form(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("device_code", device.device_code.as_str()),
            ("client_id", config.client_id.as_str()),
        ]);

        let response = http
            .post(&config.token_url)
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(poll_body)
            .send()
            .await
            .map_err(|error| OAuthError::Http(error.to_string()))?;

        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| OAuthError::Http(error.to_string()))?;

        if status.is_success() {
            return parse_token_response(
                &text,
                Some(config.client_id.clone()),
                Some(config.token_url.clone()),
                None,
            );
        }

        if let Ok(err_body) = serde_json::from_str::<OAuthErrorBody>(&text) {
            match err_body.error.as_deref() {
                Some("authorization_pending") => continue,
                Some("slow_down") => {
                    interval_secs = interval_secs.saturating_add(5);
                    continue;
                }
                Some("expired_token") => return Err(OAuthError::Timeout),
                Some("access_denied") => {
                    return Err(OAuthError::AuthorizationDenied {
                        error: "access_denied".to_owned(),
                        description: sanitize_message(
                            err_body.error_description.as_deref().unwrap_or("denied"),
                        ),
                    });
                }
                _ => {}
            }
        }

        return Err(parse_oauth_error_response(status.as_u16(), &text));
    }
}

/// Refreshes an expired OAuth access token using a refresh token.
pub async fn refresh_oauth_token(
    http: &reqwest::Client,
    token_url: &str,
    client_id: &str,
    refresh_token: &str,
) -> Result<OAuthTokenSet, OAuthError> {
    let body = encode_form(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", client_id),
    ]);

    let response = http
        .post(token_url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|error| OAuthError::Http(error.to_string()))?;

    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| OAuthError::Http(error.to_string()))?;
    if !status.is_success() {
        return Err(parse_oauth_error_response(status.as_u16(), &text));
    }

    parse_token_response(
        &text,
        Some(client_id.to_owned()),
        Some(token_url.to_owned()),
        Some(refresh_token.to_owned()),
    )
}

/// Returns current Unix timestamp in whole seconds.
pub fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn build_authorize_url(
    config: &OAuthProviderConfig,
    redirect_uri: &str,
    state: &str,
    code_challenge: &str,
) -> Result<Url, OAuthError> {
    let mut url = Url::parse(&config.authorize_url).map_err(|error| OAuthError::InvalidUrl {
        url: config.authorize_url.clone(),
        reason: error.to_string(),
    })?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("response_type", "code");
        query.append_pair("client_id", &config.client_id);
        query.append_pair("redirect_uri", redirect_uri);
        if !config.scopes.is_empty() {
            query.append_pair("scope", &config.scopes.join(" "));
        }
        query.append_pair("state", state);
        query.append_pair("code_challenge", code_challenge);
        query.append_pair("code_challenge_method", "S256");
        for (key, value) in &config.extra_authorize_params {
            query.append_pair(key, value);
        }
    }
    Ok(url)
}

async fn accept_callback_either(
    v4: &TcpListener,
    v6: Option<&TcpListener>,
    expected_path: &str,
    expected_state: &str,
) -> Result<(String, Option<tokio::net::TcpStream>), OAuthError> {
    if let Some(v6) = v6 {
        tokio::select! {
            res = accept_callback(v4, expected_path, expected_state) => res,
            res = accept_callback(v6, expected_path, expected_state) => res,
        }
    } else {
        accept_callback(v4, expected_path, expected_state).await
    }
}

async fn accept_callback(
    listener: &TcpListener,
    expected_path: &str,
    expected_state: &str,
) -> Result<(String, Option<tokio::net::TcpStream>), OAuthError> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let request =
            match tokio::time::timeout(CALLBACK_READ_TIMEOUT, read_http_head(&mut stream)).await {
                Ok(Ok(head)) => head,
                Ok(Err(error)) if error.kind() == IoErrorKind::UnexpectedEof => continue,
                Ok(Err(error)) => return Err(OAuthError::Io(error)),
                Err(_) => continue,
            };

        let Some(target) = parse_get_target(&request) else {
            let _ = write_http_response(
                &mut stream,
                "405 Method Not Allowed",
                "text/plain; charset=utf-8",
                "Method not allowed.",
            )
            .await;
            continue;
        };

        let Ok(parsed) = Url::parse(&format!("http://127.0.0.1{target}")) else {
            let _ = write_http_response(
                &mut stream,
                "400 Bad Request",
                "text/plain; charset=utf-8",
                "Invalid callback request.",
            )
            .await;
            continue;
        };

        if parsed.path() != expected_path {
            let _ = write_http_response(
                &mut stream,
                "404 Not Found",
                "text/plain; charset=utf-8",
                "Not found.",
            )
            .await;
            continue;
        }

        let mut code = None;
        let mut state = None;
        let mut error = None;
        let mut error_description = None;

        for (key, value) in parsed.query_pairs() {
            match key.as_ref() {
                "code" => code = Some(value.into_owned()),
                "state" => state = Some(value.into_owned()),
                "error" => error = Some(value.into_owned()),
                "error_description" => error_description = Some(value.into_owned()),
                _ => {}
            }
        }

        if let Some(err_code) = error {
            let desc = error_description.unwrap_or_else(|| "authorization failed".to_owned());
            let _ = write_http_response(
                &mut stream,
                "400 Bad Request",
                "text/html; charset=utf-8",
                &html_page(
                    "Authorization failed",
                    "Authentication was denied or cancelled. You may close this tab.",
                ),
            )
            .await;
            return Err(OAuthError::AuthorizationDenied {
                error: sanitize_message(&err_code),
                description: sanitize_message(&desc),
            });
        }

        if state.as_deref() != Some(expected_state) {
            let _ = write_http_response(
                &mut stream,
                "400 Bad Request",
                "text/html; charset=utf-8",
                &html_page(
                    "Invalid OAuth state",
                    "The OAuth state token did not match. Please restart login in keel.",
                ),
            )
            .await;
            return Err(OAuthError::StateMismatch);
        }

        let Some(auth_code) = code.filter(|value| !value.trim().is_empty()) else {
            let _ = write_http_response(
                &mut stream,
                "400 Bad Request",
                "text/html; charset=utf-8",
                &html_page(
                    "Missing authorization code",
                    "No authorization code was returned. Please restart login in keel.",
                ),
            )
            .await;
            return Err(OAuthError::MissingCode);
        };

        return Ok((auth_code, Some(stream)));
    }
}

async fn read_http_head(stream: &mut tokio::net::TcpStream) -> std::io::Result<String> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            if buffer.is_empty() {
                return Err(std::io::Error::new(
                    IoErrorKind::UnexpectedEof,
                    "empty callback request",
                ));
            }
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|window| window == b"\r\n\r\n")
            || buffer.len() >= MAX_CALLBACK_REQUEST_BYTES
        {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buffer).into_owned())
}

fn parse_get_target(request: &str) -> Option<&str> {
    let first_line = request.lines().next()?;
    let mut parts = first_line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next()?;
    if method == "GET" { Some(target) } else { None }
}

async fn write_http_response(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    content_type: &str,
    body: &str,
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.flush().await?;
    let _ = stream.shutdown().await;
    Ok(())
}

fn html_page(title: &str, message: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>{title} — keel</title><style>body{{font-family:system-ui,-apple-system,sans-serif;max-width:34rem;margin:5rem auto;padding:0 1.5rem;line-height:1.5;color:#111}}h1{{font-size:1.3rem}}</style></head><body><h1>{title}</h1><p>{message}</p></body></html>"
    )
}

fn oauth_success_page(authorize_url: &Url) -> String {
    // Only use known provider labels; never reflect callback query data or a custom host.
    let (id, name, heading, mark) = match authorize_url.host_str() {
        Some("auth.x.ai") => (
            "grok",
            "Grok",
            "Grok is connected",
            include_str!("oauth_assets/logo-grok.svg"),
        ),
        Some("auth.openai.com") => (
            "openai",
            "OpenAI",
            "OpenAI is connected",
            include_str!("oauth_assets/logo-openai.svg"),
        ),
        _ => ("generic", "Account", "You’re connected", "A"),
    };
    include_str!("oauth_success.html")
        .replace("{{provider_id}}", id)
        .replace("{{provider_name}}", name)
        .replace("{{heading}}", heading)
        .replace("{{provider_mark}}", mark.trim())
}

async fn exchange_authorization_code(
    http: &reqwest::Client,
    config: &OAuthProviderConfig,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<OAuthTokenSet, OAuthError> {
    let body = encode_form(&[
        ("grant_type", "authorization_code"),
        ("client_id", config.client_id.as_str()),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", code_verifier),
    ]);

    let response = http
        .post(&config.token_url)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|error| OAuthError::Http(error.to_string()))?;

    let status = response.status();
    let text = response
        .text()
        .await
        .map_err(|error| OAuthError::Http(error.to_string()))?;
    if !status.is_success() {
        return Err(parse_oauth_error_response(status.as_u16(), &text));
    }

    parse_token_response(
        &text,
        Some(config.client_id.clone()),
        Some(config.token_url.clone()),
        None,
    )
}

fn encode_form(pairs: &[(&str, &str)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (key, value) in pairs {
        serializer.append_pair(key, value);
    }
    serializer.finish()
}

#[derive(Deserialize)]
struct TokenEndpointResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    token_type: Option<String>,
}

#[derive(Deserialize)]
struct DeviceAuthorizationResponse {
    device_code: String,
    user_code: String,
    #[serde(alias = "verification_url")]
    verification_uri: String,
    #[serde(default)]
    verification_uri_complete: Option<String>,
    #[serde(default = "default_device_expires_in")]
    expires_in: u64,
    #[serde(default = "default_device_interval")]
    interval: u64,
}

fn default_device_expires_in() -> u64 {
    600
}

fn default_device_interval() -> u64 {
    5
}

#[derive(Deserialize)]
struct OAuthErrorBody {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

fn parse_token_response(
    text: &str,
    client_id: Option<String>,
    token_url: Option<String>,
    fallback_refresh_token: Option<String>,
) -> Result<OAuthTokenSet, OAuthError> {
    let parsed: TokenEndpointResponse = serde_json::from_str(text)
        .map_err(|error| OAuthError::InvalidResponse(error.to_string()))?;
    if parsed.access_token.trim().is_empty() {
        return Err(OAuthError::InvalidResponse(
            "token response contained an empty access_token".to_owned(),
        ));
    }
    let expires_at = parsed
        .expires_in
        .map(|secs| now_epoch_secs().saturating_add(secs))
        .or_else(|| extract_jwt_exp(&parsed.access_token));
    let refresh_token = parsed
        .refresh_token
        .filter(|value| !value.trim().is_empty())
        .or(fallback_refresh_token);

    Ok(OAuthTokenSet {
        access_token: parsed.access_token,
        refresh_token,
        expires_at,
        token_type: parsed
            .token_type
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(default_token_type),
        client_id,
        token_url,
    })
}

fn parse_oauth_error_response(status: u16, body: &str) -> OAuthError {
    let message = match serde_json::from_str::<OAuthErrorBody>(body) {
        Ok(parsed) => match (parsed.error, parsed.error_description) {
            (Some(err), Some(desc)) => format!("{err}: {}", sanitize_message(&desc)),
            (Some(err), None) => sanitize_message(&err),
            (None, Some(desc)) => sanitize_message(&desc),
            (None, None) => format!("unexpected error response (HTTP {status})"),
        },
        Err(_) => format!("unexpected error response (HTTP {status})"),
    };
    OAuthError::TokenRejected { status, message }
}

fn sanitize_message(text: &str) -> String {
    text.chars().take(MAX_OAUTH_ERROR_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn pkce_s256_matches_rfc_7636_test_vector() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            pkce_challenge_s256(verifier),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn generated_pkce_pairs_verify_and_state_is_unique() {
        let (v1, c1) = generate_pkce_pair().expect("pkce");
        assert_eq!(c1, pkce_challenge_s256(&v1));
        assert!(v1.len() >= 43);
        let s1 = generate_state().expect("state 1");
        let s2 = generate_state().expect("state 2");
        assert_ne!(s1, s2);
    }

    #[test]
    fn debug_redacts_oauth_tokens() {
        let tokens = OAuthTokenSet {
            access_token: "secret-access-token-value".to_owned(),
            refresh_token: Some("secret-refresh-token-value".to_owned()),
            expires_at: Some(1_900_000_000),
            token_type: "Bearer".to_owned(),
            client_id: Some("client-123".to_owned()),
            token_url: Some("https://auth.x.ai/oauth2/token".to_owned()),
        };
        let debug = format!("{tokens:?}");
        assert!(!debug.contains("secret-access-token-value"), "{debug}");
        assert!(!debug.contains("secret-refresh-token-value"), "{debug}");
        assert!(debug.contains("[REDACTED]"), "{debug}");
    }

    #[test]
    fn expiration_respects_skew() {
        let tokens = OAuthTokenSet {
            access_token: "tok".to_owned(),
            refresh_token: None,
            expires_at: Some(1000),
            token_type: "Bearer".to_owned(),
            client_id: None,
            token_url: None,
        };
        assert!(!tokens.is_expired(900, 60));
        assert!(tokens.is_expired(940, 60));
        assert!(tokens.is_expired(1001, 60));
    }

    async fn spawn_mock_oauth_server(
        responses: Vec<(&'static str, String)>,
    ) -> (String, tokio::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = tokio::sync::mpsc::channel(16);

        tokio::spawn(async move {
            for (status, body) in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 2048];
                let mut content_len = 0usize;
                let mut header_end = None;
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
    async fn pkce_login_completes_callback_and_exchanges_code() {
        let (server_url, mut requests) = spawn_mock_oauth_server(vec![(
            "200 OK",
            r#"{"access_token":"oauth-acc-1","refresh_token":"oauth-ref-1","expires_in":3600,"token_type":"Bearer"}"#.to_owned(),
        )])
        .await;

        let config = OAuthProviderConfig {
            authorize_url: OPENAI_AUTHORIZE_URL.to_owned(),
            token_url: format!("{server_url}/oauth2/token"),
            device_authorize_url: None,
            client_id: "test-client".to_owned(),
            scopes: vec!["openid".to_owned(), "offline_access".to_owned()],
            callback_port: None,
            callback_host: None,
            callback_path: None,
            strict_callback_port: false,
            extra_authorize_params: Vec::new(),
        };

        let (url_tx, url_rx) = tokio::sync::oneshot::channel::<String>();
        let http = default_http_client().expect("http client");

        let login_task = tokio::spawn({
            let config = config.clone();
            async move {
                login_pkce(&http, &config, Duration::from_secs(5), |url| {
                    let _ = url_tx.send(url.to_owned());
                })
                .await
            }
        });

        let auth_url = url_rx.await.expect("authorize url");
        let parsed = Url::parse(&auth_url).expect("parse auth url");
        let params: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(
            params.get("response_type").map(String::as_str),
            Some("code")
        );
        assert_eq!(
            params.get("client_id").map(String::as_str),
            Some("test-client")
        );
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        let redirect_uri = params.get("redirect_uri").expect("redirect_uri");
        let state = params.get("state").expect("state");
        let challenge = params.get("code_challenge").expect("code_challenge");

        // Hit /favicon.ico first to confirm non-callback browser requests are ignored.
        let base_redirect = Url::parse(redirect_uri).expect("redirect url");
        let favicon_url = format!(
            "http://127.0.0.1:{}/favicon.ico",
            base_redirect.port().expect("port")
        );
        let client = default_http_client().expect("http");
        let favicon_resp = client.get(favicon_url).send().await.expect("favicon");
        assert_eq!(favicon_resp.status(), 404);

        // Now deliver the real callback.
        let mut callback = base_redirect;
        callback
            .query_pairs_mut()
            .append_pair("code", "auth-code-xyz")
            .append_pair("state", state);
        let cb_resp = client.get(callback).send().await.expect("callback");
        assert_eq!(cb_resp.status(), 200);
        let body = cb_resp.text().await.expect("body");
        assert!(body.contains("<h1>OpenAI is connected</h1>"));
        assert!(body.contains("Authentication complete"));
        assert!(!body.contains("auth-code-xyz"));
        assert!(!body.contains("oauth-acc-1"));

        let tokens = login_task.await.expect("join").expect("tokens");
        assert_eq!(tokens.access_token, "oauth-acc-1");
        assert_eq!(tokens.refresh_token.as_deref(), Some("oauth-ref-1"));
        assert!(tokens.expires_at.is_some());
        assert_eq!(tokens.client_id.as_deref(), Some("test-client"));

        let token_req = requests.recv().await.expect("token request");
        assert!(token_req.contains("grant_type=authorization_code"));
        assert!(token_req.contains("code=auth-code-xyz"));
        // Verify the sent code_verifier hashes to the advertised code_challenge.
        let body = token_req.split("\r\n\r\n").nth(1).expect("body");
        let form: std::collections::HashMap<_, _> = url::form_urlencoded::parse(body.as_bytes())
            .into_owned()
            .collect();
        let verifier = form.get("code_verifier").expect("code_verifier");
        assert_eq!(pkce_challenge_s256(verifier), *challenge);
    }

    #[test]
    fn success_page_uses_known_provider_labels_only() {
        for (url, provider, heading) in [
            (GROK_AUTHORIZE_URL, "grok", "Grok is connected"),
            (OPENAI_AUTHORIZE_URL, "openai", "OpenAI is connected"),
            (
                "https://auth.x.ai.example.test/authorize",
                "generic",
                "You’re connected",
            ),
        ] {
            let body = oauth_success_page(&Url::parse(url).unwrap());
            assert!(body.contains(&format!("data-provider=\"{provider}\"")));
            assert!(body.contains(&format!("<h1>{heading}</h1>")));
        }
    }

    #[tokio::test]
    async fn pkce_callback_does_not_show_success_when_token_exchange_fails() {
        let (server_url, _requests) = spawn_mock_oauth_server(vec![(
            "400 Bad Request",
            r#"{"error":"invalid_grant","error_description":"upstream detail"}"#.to_owned(),
        )])
        .await;
        let config = OAuthProviderConfig {
            token_url: format!("{server_url}/oauth2/token"),
            callback_port: None,
            ..OAuthProviderConfig::grok()
        };
        let (url_tx, url_rx) = tokio::sync::oneshot::channel();
        let login_task = tokio::spawn(async move {
            let http = default_http_client().expect("http");
            login_pkce(&http, &config, Duration::from_secs(5), |url| {
                let _ = url_tx.send(Url::parse(url).unwrap());
            })
            .await
        });
        let authorize = url_rx.await.expect("authorize URL");
        let params: std::collections::HashMap<_, _> =
            authorize.query_pairs().into_owned().collect();
        let mut callback = Url::parse(&params["redirect_uri"]).unwrap();
        callback
            .query_pairs_mut()
            .append_pair("code", "test-code")
            .append_pair("state", &params["state"]);
        let response = default_http_client()
            .unwrap()
            .get(callback)
            .send()
            .await
            .expect("callback response");
        assert_eq!(response.status(), 502);
        let body = response.text().await.expect("body");
        assert!(body.contains("Sign-in could not finish"));
        assert!(!body.contains("Authentication complete"));
        assert!(!body.contains("upstream detail"));
        login_task.await.expect("join").expect_err("token error");
    }

    #[tokio::test]
    async fn pkce_login_rejects_state_mismatch() {
        let config = OAuthProviderConfig {
            authorize_url: "https://auth.example.test/authorize".to_owned(),
            token_url: "https://auth.example.test/token".to_owned(),
            device_authorize_url: None,
            client_id: "test-client".to_owned(),
            scopes: vec!["openid".to_owned()],
            callback_port: None,
            callback_host: None,
            callback_path: None,
            strict_callback_port: false,
            extra_authorize_params: Vec::new(),
        };
        let (url_tx, url_rx) = tokio::sync::oneshot::channel::<String>();
        let http = default_http_client().expect("http");

        let login_task = tokio::spawn(async move {
            login_pkce(&http, &config, Duration::from_secs(5), |url| {
                let _ = url_tx.send(url.to_owned());
            })
            .await
        });

        let auth_url = url_rx.await.expect("url");
        let parsed = Url::parse(&auth_url).expect("parse");
        let redirect_uri = parsed
            .query_pairs()
            .find(|(k, _)| k == "redirect_uri")
            .expect("redirect")
            .1
            .into_owned();
        let mut callback = Url::parse(&redirect_uri).expect("cb");
        callback
            .query_pairs_mut()
            .append_pair("code", "abc")
            .append_pair("state", "wrong-state");
        let client = default_http_client().expect("http");
        let resp = client.get(callback).send().await.expect("send");
        assert_eq!(resp.status(), 400);

        let err = login_task.await.expect("join").expect_err("must fail");
        assert!(matches!(err, OAuthError::StateMismatch), "{err:?}");
    }

    #[tokio::test]
    async fn device_login_polls_until_authorized() {
        let (server_url, mut requests) = spawn_mock_oauth_server(vec![
            (
                "200 OK",
                r#"{"device_code":"dev-123","user_code":"ABCD-EFGH","verification_uri":"https://accounts.x.ai/device","expires_in":30,"interval":0}"#.to_owned(),
            ),
            (
                "400 Bad Request",
                r#"{"error":"authorization_pending"}"#.to_owned(),
            ),
            (
                "200 OK",
                r#"{"access_token":"dev-acc-1","refresh_token":"dev-ref-1","expires_in":7200}"#.to_owned(),
            ),
        ])
        .await;

        let config = OAuthProviderConfig {
            authorize_url: format!("{server_url}/oauth2/authorize"),
            token_url: format!("{server_url}/oauth2/token"),
            device_authorize_url: Some(format!("{server_url}/oauth2/device/code")),
            client_id: "test-client".to_owned(),
            scopes: vec!["openid".to_owned()],
            callback_port: None,
            callback_host: None,
            callback_path: None,
            strict_callback_port: false,
            extra_authorize_params: Vec::new(),
        };
        let http = default_http_client().expect("http");
        let mut seen_code = String::new();
        let tokens = login_device(&http, &config, |prompt| {
            seen_code = prompt.user_code.clone();
        })
        .await
        .expect("device login");

        assert_eq!(seen_code, "ABCD-EFGH");
        assert_eq!(tokens.access_token, "dev-acc-1");
        assert_eq!(tokens.refresh_token.as_deref(), Some("dev-ref-1"));

        let first = requests.recv().await.expect("device code req");
        assert!(first.contains("/oauth2/device/code"));
        let second = requests.recv().await.expect("poll 1");
        assert!(second.contains("device_code=dev-123"));
        let third = requests.recv().await.expect("poll 2");
        assert!(third.contains("device_code=dev-123"));
    }

    #[tokio::test]
    async fn refresh_oauth_token_preserves_metadata_and_rotates_tokens() {
        let (server_url, _) = spawn_mock_oauth_server(vec![(
            "200 OK",
            r#"{"access_token":"new-acc","refresh_token":"new-ref","expires_in":1800}"#.to_owned(),
        )])
        .await;
        let http = default_http_client().expect("http");
        let tokens = refresh_oauth_token(
            &http,
            &format!("{server_url}/oauth2/token"),
            "test-client",
            "old-ref",
        )
        .await
        .expect("refresh");

        assert_eq!(tokens.access_token, "new-acc");
        assert_eq!(tokens.refresh_token.as_deref(), Some("new-ref"));
        assert_eq!(tokens.client_id.as_deref(), Some("test-client"));
        assert_eq!(
            tokens.token_url.as_deref(),
            Some(format!("{server_url}/oauth2/token").as_str())
        );
    }

    #[test]
    fn pasted_authorization_input_parses_bare_code_and_callback_url() {
        assert_eq!(
            parse_pasted_authorization_input(
                " 1D-X31Oabo32G73nMVu77yX5uHg14dKLwJqNEc9GIF33SD7MoRB \n",
                "expected-state"
            )
            .expect("bare code"),
            "1D-X31Oabo32G73nMVu77yX5uHg14dKLwJqNEc9GIF33SD7MoRB"
        );

        assert_eq!(
            parse_pasted_authorization_input(
                "http://127.0.0.1:56121/callback?code=abc123&state=expected-state",
                "expected-state"
            )
            .expect("callback url"),
            "abc123"
        );

        let err = parse_pasted_authorization_input(
            "http://127.0.0.1:56121/callback?code=abc123&state=wrong",
            "expected-state",
        )
        .expect_err("mismatched state");
        assert!(matches!(err, OAuthError::StateMismatch), "{err:?}");
    }

    #[tokio::test]
    async fn pkce_login_or_paste_completes_when_code_is_pasted() {
        let (server_url, mut requests) = spawn_mock_oauth_server(vec![(
            "200 OK",
            r#"{"access_token":"pasted-acc","refresh_token":"pasted-ref","expires_in":3600,"token_type":"Bearer"}"#.to_owned(),
        )])
        .await;

        let config = OAuthProviderConfig {
            authorize_url: format!("{server_url}/oauth2/authorize"),
            token_url: format!("{server_url}/oauth2/token"),
            device_authorize_url: None,
            client_id: "grok-build".to_owned(),
            scopes: vec!["openid".to_owned()],
            callback_port: None,
            callback_host: None,
            callback_path: None,
            strict_callback_port: false,
            extra_authorize_params: Vec::new(),
        };
        let (paste_tx, paste_rx) = tokio::sync::oneshot::channel::<Option<String>>();
        let http = default_http_client().expect("http");

        let login_task = tokio::spawn(async move {
            login_pkce_or_paste(&http, &config, Duration::from_secs(5), |_| {}, async move {
                paste_rx.await.ok().flatten()
            })
            .await
        });

        paste_tx
            .send(Some("1D-pasted-auth-code".to_owned()))
            .expect("send paste");

        let tokens = login_task.await.expect("join").expect("tokens");
        assert_eq!(tokens.access_token, "pasted-acc");
        assert_eq!(tokens.refresh_token.as_deref(), Some("pasted-ref"));
        assert_eq!(tokens.client_id.as_deref(), Some("grok-build"));

        let token_req = requests.recv().await.expect("token req");
        assert!(token_req.contains("code=1D-pasted-auth-code"));
        assert!(token_req.contains("client_id=grok-build"));
    }

    #[test]
    fn openai_oauth_config_builds_expected_authorize_url_and_extracts_account_id() {
        let config = OAuthProviderConfig::openai();
        assert_eq!(config.authorize_url, OPENAI_AUTHORIZE_URL);
        assert_eq!(config.token_url, OPENAI_TOKEN_URL);
        assert_eq!(config.client_id, OPENAI_DEFAULT_CLIENT_ID);
        assert_eq!(config.callback_port, Some(OPENAI_DEFAULT_CALLBACK_PORT));
        assert_eq!(
            config.callback_host.as_deref(),
            Some(OPENAI_DEFAULT_CALLBACK_HOST)
        );
        assert_eq!(
            config.callback_path.as_deref(),
            Some(OPENAI_DEFAULT_CALLBACK_PATH)
        );
        assert!(config.strict_callback_port);

        let url = build_authorize_url(
            &config,
            "http://localhost:1455/auth/callback",
            "state-1",
            "chal-1",
        )
        .expect("authorize url");
        let params: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(
            params.get("redirect_uri").map(String::as_str),
            Some("http://localhost:1455/auth/callback")
        );
        assert_eq!(
            params.get("id_token_add_organizations").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            params.get("codex_cli_simplified_flow").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            params.get("originator").map(String::as_str),
            Some("codex_cli_rs")
        );

        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256"}"#);
        let payload = URL_SAFE_NO_PAD
            .encode(r#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acct_12345"}}"#);
        let jwt = format!("{header}.{payload}.sig");
        assert_eq!(
            extract_chatgpt_account_id(&jwt).as_deref(),
            Some("acct_12345")
        );
        assert_eq!(extract_chatgpt_account_id("not-a-jwt"), None);
    }

    #[tokio::test]
    async fn pkce_login_supports_custom_localhost_callback_path() {
        let (server_url, _requests) = spawn_mock_oauth_server(vec![(
            "200 OK",
            r#"{"access_token":"openai-acc-1","refresh_token":"openai-ref-1","expires_in":3600,"token_type":"Bearer"}"#.to_owned(),
        )])
        .await;

        let mut config = OAuthProviderConfig::openai();
        config.authorize_url = format!("{server_url}/oauth/authorize");
        config.token_url = format!("{server_url}/oauth/token");
        config.callback_port = None;
        config.strict_callback_port = false;

        let (url_tx, url_rx) = tokio::sync::oneshot::channel::<String>();
        let http = default_http_client().expect("http");

        let login_task = tokio::spawn({
            let config = config.clone();
            async move {
                login_pkce(&http, &config, Duration::from_secs(5), |url| {
                    let _ = url_tx.send(url.to_owned());
                })
                .await
            }
        });

        let auth_url = url_rx.await.expect("authorize url");
        let parsed = Url::parse(&auth_url).expect("parse");
        let params: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        let redirect_uri = params.get("redirect_uri").expect("redirect_uri");
        let state = params.get("state").expect("state");
        assert!(
            redirect_uri.starts_with("http://localhost:")
                && redirect_uri.ends_with("/auth/callback"),
            "unexpected redirect_uri: {redirect_uri}"
        );

        let mut callback = Url::parse(redirect_uri).expect("cb");
        callback
            .query_pairs_mut()
            .append_pair("code", "openai-code")
            .append_pair("state", state);
        let client = default_http_client().expect("http");
        let resp = client.get(callback).send().await.expect("send");
        assert_eq!(resp.status(), 200);

        let tokens = login_task.await.expect("join").expect("tokens");
        assert_eq!(tokens.access_token, "openai-acc-1");
        assert_eq!(tokens.refresh_token.as_deref(), Some("openai-ref-1"));
    }
}
