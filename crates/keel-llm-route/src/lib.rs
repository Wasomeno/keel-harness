//! Route composition, credentials, HTTP transport and SSE framing.
//!
//! Dependency rule: this crate may depend on protocols and types, never on the
//! catalog or the session loop.

pub mod auth;
mod cache_probe;
pub mod client;
pub mod credentials;
pub mod oauth;
pub mod retry;
pub mod route;
pub mod sse;

pub use auth::{Auth, CredentialRef, EnvResolver, ResolvedAuth, SecretResolver};
pub use cache_probe::{CacheProbe, CacheReport};
pub use client::{
    Client, DEFAULT_STREAM_IDLE_TIMEOUT, EventStream, MAX_STREAM_IDLE_TIMEOUT,
    STREAM_IDLE_TIMEOUT_ENV,
};
pub use credentials::{
    CREDENTIALS_ENV, CREDENTIALS_VERSION, CredentialError, CredentialSource, CredentialStore,
    StoreResolver, StoredCredential, default_path,
};
pub use oauth::{
    DeviceCodePrompt, GROK_AUTHORIZE_URL, GROK_DEFAULT_CALLBACK_PORT, GROK_DEFAULT_CLIENT_ID,
    GROK_DEVICE_AUTHORIZE_URL, GROK_TOKEN_URL, OAuthError, OAuthProviderConfig, OAuthTokenSet,
    OPENAI_AUTHORIZE_URL, OPENAI_CODEX_RESPONSES_URL, OPENAI_DEFAULT_CALLBACK_HOST,
    OPENAI_DEFAULT_CALLBACK_PATH, OPENAI_DEFAULT_CALLBACK_PORT, OPENAI_DEFAULT_CLIENT_ID,
    OPENAI_TOKEN_URL, default_http_client, extract_chatgpt_account_id, login_device, login_pkce,
    login_pkce_or_paste, parse_pasted_authorization_input, refresh_oauth_token,
};
pub use retry::{RetryDecision, RetryPolicy};
pub use route::{Framing, Route};
pub use sse::{SseDecoder, SseFrame};
