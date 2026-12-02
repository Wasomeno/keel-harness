//! Resolve a catalog entry into a wire route.
//!
//! This is the one place where data (provider, model, compatibility) becomes
//! code (a protocol module with an endpoint and auth).

use std::sync::Arc;

use keel_llm_catalog::{AuthSpec, ModelSpec, Provider};
use keel_llm_protocol::openai_responses::OpenAiResponses;
use keel_llm_route::{Auth, CredentialRef, Framing, OPENAI_CODEX_RESPONSES_URL, Route};
use keel_llm_types::{ErrorKind, LlmError, ProtocolId};

pub fn build_route(provider: &Provider, model: &ModelSpec) -> Result<Route, LlmError> {
    let protocol =
        keel_llm_protocol::for_protocol(model.protocol, model.compat()).ok_or_else(|| {
            LlmError::unsupported(format!(
                "protocol `{}` is catalogued but not implemented yet (model `{}/{}`)",
                model.protocol, provider.id, model.id
            ))
        })?;

    let base = provider.resolved_base_url().ok_or_else(|| {
        LlmError::new(
            ErrorKind::InvalidRequest,
            format!(
                "provider `{}` has no base URL; set {}",
                provider.id,
                provider.base_url_env.as_deref().unwrap_or("<base_url_env>")
            ),
        )
    })?;

    let endpoint = format!("{}{}", base.trim_end_matches('/'), model.endpoint_path());

    Ok(Route {
        provider: provider.id.clone().into(),
        model: model.id.clone().into(),
        endpoint,
        protocol: Arc::from(protocol),
        auth: auth_for(&provider.id, &provider.auth),
        framing: Framing::Sse,
        headers: Vec::new(),
        context_window: model.context_window,
        max_output_tokens: model.max_output_tokens,
    })
}

/// Builds a wire route targeting the OpenAI ChatGPT / Codex subscription backend
/// (`https://chatgpt.com/backend-api/codex/responses`) using stored OAuth tokens.
pub fn build_openai_codex_route(provider: &Provider, model: &ModelSpec) -> Result<Route, LlmError> {
    if model.protocol != ProtocolId::OpenAiResponses {
        return Err(LlmError::unsupported(format!(
            "model `{}/{}` uses `{}` and is not supported on OpenAI subscription OAuth (choose a GPT-5 / Codex model)",
            provider.id, model.id, model.protocol
        )));
    }
    let protocol = OpenAiResponses::codex(model.compat());
    let endpoint = std::env::var("KEEL_OPENAI_CODEX_BASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|base| format!("{}/responses", base.trim_end_matches('/')))
        .unwrap_or_else(|| OPENAI_CODEX_RESPONSES_URL.to_owned());

    Ok(Route {
        provider: provider.id.clone().into(),
        model: model.id.clone().into(),
        endpoint,
        protocol: Arc::new(protocol),
        auth: Auth::OpenAiCodexBearer {
            credential: CredentialRef::from_store(&provider.id),
        },
        framing: Framing::Sse,
        headers: vec![
            (
                "openai-beta".to_owned(),
                "responses=experimental".to_owned(),
            ),
            ("originator".to_owned(), "codex_cli_rs".to_owned()),
        ],
        context_window: model.context_window,
        max_output_tokens: model.max_output_tokens,
    })
}

fn auth_for(provider: &str, spec: &AuthSpec) -> Auth {
    match spec {
        AuthSpec::None => Auth::None,
        AuthSpec::Bearer { env } => Auth::bearer(credential(provider, env)),
        AuthSpec::OptionalBearer { env } => Auth::OptionalBearer {
            credential: credential(provider, env),
        },
        AuthSpec::Header { name, env } => Auth::Header {
            name: name.clone(),
            credential: credential(provider, env),
        },
        AuthSpec::Query { param, env } => Auth::Query {
            param: param.clone(),
            credential: credential(provider, env),
        },
    }
}

fn credential(provider: &str, env: &[String]) -> CredentialRef {
    CredentialRef::from_env_any(env.iter().cloned()).with_store_key(provider)
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_llm_catalog::Catalog;
    use keel_llm_types::{ErrorKind, ProtocolId};

    fn build(provider: &str, model: &str) -> Result<Route, LlmError> {
        let catalog = Catalog::builtin();
        let (provider, model) = catalog.find(provider, model).expect("catalog entry");
        build_route(provider, model)
    }

    #[test]
    fn builds_an_anthropic_route_end_to_end() {
        let route = build("anthropic", "claude-sonnet-4-5").unwrap();
        assert_eq!(route.protocol_id(), ProtocolId::AnthropicMessages);
        assert!(route.endpoint.ends_with("/messages"));
        assert!(route.endpoint.starts_with("https://api.anthropic.com/v1"));
        assert!(matches!(route.auth, Auth::Bearer { .. }));
    }

    #[test]
    fn builds_a_chat_route_for_a_gateway_model() {
        let route = build("commandcode", "gpt-4.1").unwrap();
        assert_eq!(route.protocol_id(), ProtocolId::OpenAiChat);
        assert!(route.endpoint.ends_with("/provider/v1/chat/completions"));
    }

    #[test]
    fn catalog_credentials_name_a_store_key() {
        let catalog = Catalog::builtin();
        let (provider, model) = catalog.find("openai", "gpt-4.1").expect("catalog entry");
        let route = build_route(provider, model).unwrap();
        let Auth::Bearer { credential } = &route.auth else {
            panic!("openai uses bearer auth");
        };
        assert_eq!(credential.env, vec!["OPENAI_API_KEY"]);
        assert_eq!(credential.store_key.as_deref(), Some("openai"));
        assert!(route.auth.describe().contains("store key `openai`"));
    }

    #[test]
    fn builds_a_responses_route_for_an_openai_reasoning_model() {
        let route = build("openai", "gpt-5.5").unwrap();
        assert_eq!(route.protocol_id(), ProtocolId::OpenAiResponses);
        assert!(route.endpoint.ends_with("/responses"));
        assert!(route.endpoint.starts_with("https://api.openai.com/v1"));
    }

    #[test]
    fn unimplemented_protocols_fail_with_a_typed_error() {
        let error = build("opencode", "gemini-2.5-pro").unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported);
        assert!(error.message.contains("google-generative"));
    }

    #[test]
    fn provider_notes_do_not_leak_into_route_selection() {
        let route = build("opencode", "claude-sonnet-4-5").unwrap();
        assert_eq!(route.protocol_id(), ProtocolId::AnthropicMessages);
    }

    #[test]
    fn builds_openai_codex_route_and_rejects_chat_models() {
        let catalog = Catalog::builtin();
        let (provider, responses_model) = catalog.find("openai", "gpt-5.5").expect("gpt-5.5");
        let route = build_openai_codex_route(provider, responses_model).expect("codex route");
        assert_eq!(route.endpoint, OPENAI_CODEX_RESPONSES_URL);
        assert_eq!(route.protocol_id(), ProtocolId::OpenAiResponses);
        assert!(matches!(route.auth, Auth::OpenAiCodexBearer { .. }));
        assert!(
            route
                .headers
                .iter()
                .any(|(k, v)| k == "openai-beta" && v == "responses=experimental")
        );

        let mut req = keel_llm_types::Request::new(route.model.clone()).max_output_tokens(1024);
        req.messages.push(keel_llm_types::Message::user("hi"));
        let encoded = route.protocol.encode(&req).expect("encode");
        assert!(encoded.body.get("instructions").is_some());
        assert!(encoded.body.get("max_output_tokens").is_none());
        assert_eq!(encoded.body.get("store"), Some(&serde_json::json!(false)));

        let (provider, chat_model) = catalog.find("openai", "gpt-4.1").expect("gpt-4.1");
        let err = build_openai_codex_route(provider, chat_model).expect_err("chat rejected");
        assert_eq!(err.kind, ErrorKind::Unsupported);
    }
}
