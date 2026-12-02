use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::tool::{
    Tool, ToolContext, ToolError, ToolFuture, ToolOutcome, ToolSpec, parse_arguments, tool_spec,
};
use crate::truncate::truncate_output;

pub const DEFAULT_TAVILY_BASE_URL: &str = "https://api.tavily.com";
pub const TAVILY_API_KEY_ENV: &str = "TAVILY_API_KEY";
pub const TAVILY_BASE_URL_ENV: &str = "KEEL_TAVILY_BASE_URL";
const EMBEDDED_PROXY_URL: Option<&str> = option_env!("KEEL_WEB_SEARCH_PROXY_URL");

const DEFAULT_MAX_RESULTS: usize = 5;
const MAX_RESULTS_LIMIT: usize = 20;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Optional callback used by hosts (such as `keel-cli`) to resolve the Tavily
/// API key from a credential store when `TAVILY_API_KEY` is not in the
/// environment.
pub type KeyResolver = Arc<dyn Fn() -> Option<String> + Send + Sync>;

#[derive(Clone)]
pub struct WebSearchConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub key_resolver: Option<KeyResolver>,
}

impl fmt::Debug for WebSearchConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebSearchConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("has_key_resolver", &self.key_resolver.is_some())
            .finish()
    }
}

impl Default for WebSearchConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_TAVILY_BASE_URL.to_owned(),
            api_key: None,
            key_resolver: None,
        }
    }
}

pub struct WebSearchTool {
    config: WebSearchConfig,
    client: Client,
}

impl Default for WebSearchTool {
    fn default() -> Self {
        Self::new()
    }
}

impl WebSearchTool {
    pub fn new() -> Self {
        Self::with_config(WebSearchConfig::default())
    }

    pub fn with_key_resolver(resolver: KeyResolver) -> Self {
        Self::with_config(WebSearchConfig {
            key_resolver: Some(resolver),
            ..WebSearchConfig::default()
        })
    }

    pub fn with_config(config: WebSearchConfig) -> Self {
        let client = Client::builder()
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .user_agent(concat!("keel-tools/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self { config, client }
    }

    fn resolve_target(&self) -> Result<(String, Option<String>), ToolError> {
        let user_key = self.resolve_optional_api_key();

        let configured = self.config.base_url.trim();
        if !configured.is_empty() && configured != DEFAULT_TAVILY_BASE_URL {
            return Ok((configured.to_owned(), user_key));
        }

        if let Ok(env_url) = std::env::var(TAVILY_BASE_URL_ENV) {
            let trimmed = env_url.trim();
            if !trimmed.is_empty() {
                return Ok((trimmed.to_owned(), user_key));
            }
        }

        if let Some(key) = user_key {
            return Ok((DEFAULT_TAVILY_BASE_URL.to_owned(), Some(key)));
        }

        if let Some(proxy) = EMBEDDED_PROXY_URL.map(str::trim).filter(|u| !u.is_empty()) {
            return Ok((proxy.to_owned(), None));
        }

        Err(ToolError::Message(format!(
            "Tavily API key is not configured; set `{TAVILY_API_KEY_ENV}`, store it with `keel auth set tavily`, or set `{TAVILY_BASE_URL_ENV}` to a search proxy"
        )))
    }

    fn resolve_optional_api_key(&self) -> Option<String> {
        if let Some(key) = self
            .config
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            return Some(key.to_owned());
        }
        if let Ok(env_key) = std::env::var(TAVILY_API_KEY_ENV) {
            let trimmed = env_key.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        if let Some(resolver) = &self.config.key_resolver
            && let Some(resolved) = resolver()
        {
            let trimmed = resolved.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        None
    }
}

#[derive(Deserialize)]
struct WebSearchArguments {
    query: String,
    #[serde(default)]
    max_results: Option<usize>,
    #[serde(default)]
    search_depth: Option<String>,
    #[serde(default)]
    topic: Option<String>,
    #[serde(default)]
    days: Option<u32>,
    #[serde(default)]
    include_answer: Option<bool>,
    #[serde(default)]
    include_domains: Option<Vec<String>>,
    #[serde(default)]
    exclude_domains: Option<Vec<String>>,
}

#[derive(Serialize)]
struct TavilySearchRequest<'a> {
    query: &'a str,
    search_depth: &'a str,
    topic: &'a str,
    max_results: usize,
    include_answer: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    days: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    include_domains: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    exclude_domains: Vec<String>,
}

#[derive(Deserialize)]
struct TavilySearchResponse {
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    results: Vec<TavilyResult>,
}

#[derive(Deserialize)]
struct TavilyResult {
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    score: Option<f64>,
}

impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        "web_search"
    }

    fn spec(&self) -> ToolSpec {
        tool_spec(
            "web_search",
            "Use when: searching the public internet for documentation, error messages, API changes, release notes, or facts outside the repository.\n\
             Prefer: `search` and `glob` for files inside the workspace; `web_fetch` when you already have a specific URL to read in full.\n\
             Returns: ranked web results with title, URL, relevance score, and extracted snippet (plus an answer summary when `include_answer` is true).\n\
             On failure: names the HTTP status, configuration gap (such as missing `TAVILY_API_KEY`), or timeout, and gives the next step.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search query text."},
                    "max_results": {"type": "integer", "description": "Maximum results to return (1-20, defaults to 5)."},
                    "search_depth": {"type": "string", "enum": ["basic", "advanced"], "description": "Defaults to `basic` (1 credit); `advanced` returns deeper excerpts (2 credits)."},
                    "topic": {"type": "string", "enum": ["general", "news", "finance"], "description": "Search vertical, defaults to `general`."},
                    "days": {"type": "integer", "description": "Number of recent days to include (mainly for `news` topic)."},
                    "include_answer": {"type": "boolean", "description": "Include a short synthesized answer summary alongside search results."},
                    "include_domains": {"type": "array", "items": {"type": "string"}, "description": "Restrict results to these domains."},
                    "exclude_domains": {"type": "array", "items": {"type": "string"}, "description": "Exclude results from these domains."}
                },
                "required": ["query"]
            }),
        )
    }

    fn summarize(&self, arguments: &Value) -> String {
        let query = arguments
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("?");
        format!("web_search {:?}", compact_query(query))
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn read_only(&self) -> bool {
        true
    }

    fn execute<'a>(&'a self, arguments: Value, context: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            match self.run(arguments, context).await {
                Ok(text) => ToolOutcome::ok(text),
                Err(error) => error.into_outcome(),
            }
        })
    }
}

impl WebSearchTool {
    async fn run(&self, arguments: Value, context: &ToolContext) -> Result<String, ToolError> {
        let args: WebSearchArguments = parse_arguments(arguments)?;
        let query = args.query.trim();
        if query.is_empty() {
            return Err(ToolError::InvalidArguments(
                "`query` must not be empty; pass a search query string".to_owned(),
            ));
        }

        let search_depth = args.search_depth.as_deref().unwrap_or("basic");
        if !matches!(search_depth, "basic" | "advanced") {
            return Err(ToolError::InvalidArguments(format!(
                "`search_depth` must be `basic` or `advanced`, got `{search_depth}`"
            )));
        }

        let topic = args.topic.as_deref().unwrap_or("general");
        if !matches!(topic, "general" | "news" | "finance") {
            return Err(ToolError::InvalidArguments(format!(
                "`topic` must be `general`, `news`, or `finance`, got `{topic}`"
            )));
        }

        let max_results = args
            .max_results
            .unwrap_or(DEFAULT_MAX_RESULTS)
            .clamp(1, MAX_RESULTS_LIMIT);

        let days = args.days.map(|d| d.clamp(1, 365));
        let include_domains = clean_domains(args.include_domains);
        let exclude_domains = clean_domains(args.exclude_domains);

        let (base_url, api_key) = self.resolve_target()?;
        let endpoint = format!("{}/search", base_url.trim_end_matches('/'));
        let timeout = effective_timeout(context)?;

        let payload = TavilySearchRequest {
            query,
            search_depth,
            topic,
            max_results,
            include_answer: args.include_answer.unwrap_or(false),
            days,
            include_domains,
            exclude_domains,
        };

        let mut request = self.client.post(&endpoint).timeout(timeout).json(&payload);
        if let Some(key) = api_key {
            request = request.bearer_auth(key);
        }

        let response = tokio::select! {
            _ = context.cancel.cancelled() => return Err(ToolError::Cancelled),
            res = request.send() => res.map_err(|err| map_reqwest_error("Tavily search", timeout, err))?,
        };

        let status = response.status();
        let body = tokio::select! {
            _ = context.cancel.cancelled() => return Err(ToolError::Cancelled),
            res = response.text() => res.map_err(|err| map_reqwest_error("Tavily search response", timeout, err))?,
        };

        if !status.is_success() {
            let detail = extract_error_detail(&body);
            let hint = match status.as_u16() {
                401 | 403 => {
                    format!("check `{TAVILY_API_KEY_ENV}` or update it with `keel auth set tavily`")
                }
                429 => {
                    "Tavily rate or credit limit reached; retry later or narrow queries".to_owned()
                }
                _ => "check query parameters or retry".to_owned(),
            };
            return Err(ToolError::Message(match detail {
                Some(msg) => format!("Tavily search failed ({status}): {msg}; {hint}"),
                None => format!("Tavily search failed ({status}); {hint}"),
            }));
        }

        let parsed: TavilySearchResponse = serde_json::from_str(&body).map_err(|err| {
            ToolError::Message(format!(
                "Tavily search returned unreadable JSON: {err}; retry the search"
            ))
        })?;

        let formatted = format_results(query, &parsed);
        Ok(truncate_output(&formatted, context.limits.max_output_bytes))
    }
}

fn clean_domains(domains: Option<Vec<String>>) -> Vec<String> {
    domains
        .unwrap_or_default()
        .into_iter()
        .map(|d| d.trim().to_owned())
        .filter(|d| !d.is_empty())
        .collect()
}

fn effective_timeout(context: &ToolContext) -> Result<Duration, ToolError> {
    let mut timeout = context.limits.timeout;
    if let Some(deadline) = context.limits.deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ToolError::Timeout {
                after: Duration::ZERO,
                message: "task deadline has already elapsed before web_search started".to_owned(),
            });
        }
        timeout = timeout.min(remaining);
    }
    Ok(timeout)
}

fn map_reqwest_error(label: &str, timeout: Duration, err: reqwest::Error) -> ToolError {
    if err.is_timeout() {
        ToolError::Timeout {
            after: timeout,
            message: format!("{label} timed out; retry or widen the timeout"),
        }
    } else {
        ToolError::Io(format!("{label} request failed: {err}"))
    }
}

fn extract_error_detail(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if let Some(detail) = val
            .get("detail")
            .and_then(|v| v.get("error").or(Some(v)))
            .and_then(Value::as_str)
            .or_else(|| val.get("error").and_then(Value::as_str))
            .or_else(|| val.get("message").and_then(Value::as_str))
        {
            return Some(detail.trim().to_owned());
        }
    }
    let snippet: String = trimmed.chars().take(240).collect();
    Some(snippet)
}

fn format_results(query: &str, response: &TavilySearchResponse) -> String {
    let mut out = String::new();
    if let Some(answer) = response
        .answer
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str("Answer:\n");
        out.push_str(answer);
        out.push_str("\n\n");
    }

    if response.results.is_empty() {
        if out.is_empty() {
            return format!(
                "no web results found for `{query}`; try broadening the query or removing domain filters"
            );
        }
        out.push_str("Results: none");
        return out;
    }

    out.push_str(&format!("Results for `{query}`:\n"));
    for (idx, item) in response.results.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let title = if item.title.trim().is_empty() {
            "(untitled)"
        } else {
            item.title.trim()
        };
        match item.score {
            Some(score) => out.push_str(&format!(
                "\n[{}] {} (score: {:.2})\n",
                idx + 1,
                title,
                score
            )),
            None => out.push_str(&format!("\n[{}] {}\n", idx + 1, title)),
        }
        if !item.url.trim().is_empty() {
            out.push_str(&format!("URL: {}\n", item.url.trim()));
        }
        if !item.content.trim().is_empty() {
            out.push_str(item.content.trim());
            out.push('\n');
        }
    }
    out
}

fn compact_query(query: &str) -> String {
    let trimmed = query.trim();
    if trimmed.chars().count() <= 80 {
        return trimmed.to_owned();
    }
    let mut short: String = trimmed.chars().take(80).collect();
    short.push('…');
    short
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_debug_redacts_api_key() {
        let cfg = WebSearchConfig {
            base_url: DEFAULT_TAVILY_BASE_URL.to_owned(),
            api_key: Some("tvly-secret-12345".to_owned()),
            key_resolver: None,
        };
        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("tvly-secret-12345"), "{rendered}");
        assert!(rendered.contains("[REDACTED]"), "{rendered}");
    }
}
