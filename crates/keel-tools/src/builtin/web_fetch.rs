use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

use reqwest::Client;
use reqwest::header::{CONTENT_TYPE, LOCATION};
use reqwest::redirect::Policy;
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use crate::tool::{
    Tool, ToolContext, ToolError, ToolFuture, ToolOutcome, ToolSpec, parse_arguments, tool_spec,
};
use crate::truncate::truncate_output;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_DOWNLOAD_BYTES: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 5;
const DEFAULT_MAX_CHARS: usize = 20_000;
const MAX_CHARS_CAP: usize = 60_000;

#[derive(Clone, Debug, Default)]
pub struct WebFetchConfig {
    /// Disabled in production to block SSRF against localhost/private IPs;
    /// tests may enable this to hit a local mock `TcpListener`.
    pub allow_private_ips: bool,
}

pub struct WebFetchTool {
    config: WebFetchConfig,
    client: Client,
}

impl Default for WebFetchTool {
    fn default() -> Self {
        Self::new()
    }
}

impl WebFetchTool {
    pub fn new() -> Self {
        Self::with_config(WebFetchConfig::default())
    }

    pub fn with_config(config: WebFetchConfig) -> Self {
        let client = Client::builder()
            .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
            .redirect(Policy::none())
            .user_agent(concat!("keel-tools/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_else(|_| Client::new());
        Self { config, client }
    }
}

#[derive(Deserialize)]
struct WebFetchArguments {
    url: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    max_chars: Option<usize>,
    #[serde(default)]
    raw: Option<bool>,
}

impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        "web_fetch"
    }

    fn spec(&self) -> ToolSpec {
        tool_spec(
            "web_fetch",
            "Use when: reading the contents of a specific `http://` or `https://` URL (documentation page, GitHub raw/HTML page, changelog, JSON/text endpoint).\n\
             Prefer: `web_search` when you do not yet know which URL has the answer; `read` for files inside the workspace.\n\
             Returns: clean extracted text/Markdown (or raw text when `raw` is true) with the final URL, page title, and character slice metadata for paging via `offset`.\n\
             On failure: names the URL validation error, blocked private/local address, unsupported content type, HTTP status, or timeout.",
            json!({
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "Full http:// or https:// URL to fetch."},
                    "offset": {"type": "integer", "description": "0-based character offset for paging long pages (defaults to 0)."},
                    "max_chars": {"type": "integer", "description": "Maximum characters to return (defaults to 20000, max 60000)."},
                    "raw": {"type": "boolean", "description": "Return raw response body without HTML-to-text conversion (defaults to false)."}
                },
                "required": ["url"]
            }),
        )
    }

    fn summarize(&self, arguments: &Value) -> String {
        let url = arguments.get("url").and_then(Value::as_str).unwrap_or("?");
        format!("web_fetch {url}")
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

impl WebFetchTool {
    async fn run(&self, arguments: Value, context: &ToolContext) -> Result<String, ToolError> {
        let args: WebFetchArguments = parse_arguments(arguments)?;
        let raw_url = args.url.trim();
        if raw_url.is_empty() {
            return Err(ToolError::InvalidArguments(
                "`url` must not be empty; pass an `http://` or `https://` URL".to_owned(),
            ));
        }

        let mut current = parse_and_validate_url(raw_url)?;
        let timeout = effective_timeout(context)?;
        let offset = args.offset.unwrap_or(0);
        let max_chars = args
            .max_chars
            .unwrap_or(DEFAULT_MAX_CHARS)
            .clamp(1, MAX_CHARS_CAP);
        let raw_mode = args.raw.unwrap_or(false);

        let mut redirects = 0usize;
        let response = loop {
            self.check_destination(&current, context).await?;

            let req = self.client.get(current.clone()).timeout(timeout);
            let resp = tokio::select! {
                _ = context.cancel.cancelled() => return Err(ToolError::Cancelled),
                res = req.send() => res.map_err(|err| map_reqwest_error(&current, timeout, err))?,
            };

            if resp.status().is_redirection() {
                let Some(location) = resp.headers().get(LOCATION) else {
                    return Err(ToolError::Message(format!(
                        "`{current}` returned redirect {} without a Location header",
                        resp.status()
                    )));
                };
                if redirects >= MAX_REDIRECTS {
                    return Err(ToolError::Message(format!(
                        "`{current}` exceeded {MAX_REDIRECTS} redirects"
                    )));
                }
                let loc_str = location.to_str().map_err(|_| {
                    ToolError::Message(format!(
                        "`{current}` returned a non-UTF-8 redirect Location header"
                    ))
                })?;
                let next = current.join(loc_str).map_err(|err| {
                    ToolError::Message(format!(
                        "`{current}` returned an invalid redirect `{loc_str}`: {err}"
                    ))
                })?;
                current = parse_and_validate_url(next.as_str())?;
                redirects += 1;
                continue;
            }

            break resp;
        };

        let status = response.status();
        if !status.is_success() {
            return Err(ToolError::Message(format!(
                "fetching `{current}` failed with HTTP {status}"
            )));
        }

        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(';').next().unwrap_or(s).trim().to_ascii_lowercase());

        if let Some(ct) = &content_type
            && !is_supported_content_type(ct)
        {
            return Err(ToolError::Message(format!(
                "`{current}` returned unsupported binary/media content-type `{ct}`; `web_fetch` reads text, HTML, JSON, or XML"
            )));
        }

        let (bytes, download_truncated) =
            read_bounded(response, MAX_DOWNLOAD_BYTES, context).await?;
        let text = String::from_utf8_lossy(&bytes).into_owned();

        let is_html = !raw_mode
            && (content_type
                .as_deref()
                .is_some_and(|ct| ct == "text/html" || ct == "application/xhtml+xml")
                || (content_type.is_none() && looks_like_html(&text)));

        let (title, rendered) = if is_html {
            html_to_text(&text)
        } else {
            (None, text)
        };

        let sliced = slice_chars(&rendered, offset, max_chars);
        let mut out = format!("URL: {current}\n");
        if let Some(title) = title.filter(|t| !t.is_empty()) {
            out.push_str(&format!("Title: {title}\n"));
        }
        if sliced.total_chars > sliced.end_char || offset > 0 || download_truncated {
            out.push_str(&format!(
                "Chars: {}-{} of {}{}\n",
                sliced.start_char,
                sliced.end_char,
                sliced.total_chars,
                if download_truncated {
                    " (download capped at 2 MiB)"
                } else {
                    ""
                }
            ));
        }
        out.push('\n');
        out.push_str(sliced.text);

        if sliced.end_char < sliced.total_chars {
            out.push_str(&format!(
                "\n\n[more content available; call `web_fetch` with `offset: {}` to continue]",
                sliced.end_char
            ));
        }

        Ok(truncate_output(&out, context.limits.max_output_bytes))
    }

    async fn check_destination(&self, url: &Url, context: &ToolContext) -> Result<(), ToolError> {
        if self.config.allow_private_ips {
            return Ok(());
        }
        let host = url
            .host_str()
            .ok_or_else(|| ToolError::InvalidArguments(format!("URL `{url}` has no host")))?;
        let lower = host.trim_end_matches('.').to_ascii_lowercase();
        if lower == "localhost"
            || lower.ends_with(".localhost")
            || lower.ends_with(".local")
            || lower.ends_with(".internal")
        {
            return Err(ToolError::Message(format!(
                "refused `{url}`: local or internal hostnames cannot be fetched"
            )));
        }

        let clean_host = lower.trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = clean_host.parse::<IpAddr>() {
            if is_disallowed_ip(ip) {
                return Err(ToolError::Message(format!(
                    "refused `{url}`: private, loopback, or link-local IP addresses cannot be fetched"
                )));
            }
            return Ok(());
        }

        let port = url.port_or_known_default().unwrap_or(443);
        let addrs = tokio::select! {
            _ = context.cancel.cancelled() => return Err(ToolError::Cancelled),
            res = tokio::net::lookup_host((clean_host, port)) => res.map_err(|err| {
                ToolError::Io(format!("could not resolve host `{host}` for `{url}`: {err}"))
            })?,
        };
        let mut saw_addr = false;
        for addr in addrs {
            saw_addr = true;
            if is_disallowed_ip(addr.ip()) {
                return Err(ToolError::Message(format!(
                    "refused `{url}`: host `{host}` resolves to a private, loopback, or link-local IP"
                )));
            }
        }
        if !saw_addr {
            return Err(ToolError::Io(format!(
                "host `{host}` resolved to no addresses for `{url}`"
            )));
        }
        Ok(())
    }
}

fn parse_and_validate_url(raw: &str) -> Result<Url, ToolError> {
    let parsed = Url::parse(raw)
        .map_err(|err| ToolError::InvalidArguments(format!("invalid URL `{raw}`: {err}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ToolError::InvalidArguments(format!(
            "unsupported URL scheme `{}` in `{raw}`; only `http://` and `https://` are allowed",
            parsed.scheme()
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ToolError::InvalidArguments(
            "URLs with embedded credentials are not allowed".to_owned(),
        ));
    }
    if parsed.host_str().is_none() {
        return Err(ToolError::InvalidArguments(format!(
            "URL `{raw}` must include a host"
        )));
    }
    Ok(parsed)
}

fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_ipv4(v4),
        IpAddr::V6(v6) => is_disallowed_ipv6(v6),
    }
}

fn is_disallowed_ipv4(v4: Ipv4Addr) -> bool {
    let octets = v4.octets();
    let is_cgnat = octets[0] == 100 && (octets[1] & 0b1100_0000) == 64;
    let is_this_network = octets[0] == 0;
    v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_unspecified()
        || v4.is_documentation()
        || v4.is_multicast()
        || is_cgnat
        || is_this_network
}

fn is_disallowed_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_disallowed_ipv4(v4);
    }
    let seg0 = v6.segments()[0];
    let is_unique_local = (seg0 & 0xfe00) == 0xfc00;
    let is_unicast_link_local = (seg0 & 0xffc0) == 0xfe80;
    v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        || is_unique_local
        || is_unicast_link_local
}

fn is_supported_content_type(ct: &str) -> bool {
    ct.starts_with("text/")
        || matches!(
            ct,
            "application/json"
                | "application/ld+json"
                | "application/xml"
                | "application/xhtml+xml"
                | "application/javascript"
                | "application/ecmascript"
                | "application/yaml"
                | "application/x-yaml"
                | "application/toml"
        )
        || ct.ends_with("+json")
        || ct.ends_with("+xml")
}

fn looks_like_html(text: &str) -> bool {
    let sample = text.trim_start();
    let lower: String = sample
        .chars()
        .take(256)
        .collect::<String>()
        .to_ascii_lowercase();
    lower.starts_with("<!doctype html") || lower.starts_with("<html")
}

async fn read_bounded(
    mut response: reqwest::Response,
    limit: usize,
    context: &ToolContext,
) -> Result<(Vec<u8>, bool), ToolError> {
    let mut buf = Vec::new();
    let mut truncated = false;
    loop {
        let chunk = tokio::select! {
            _ = context.cancel.cancelled() => return Err(ToolError::Cancelled),
            res = response.chunk() => res.map_err(|err| ToolError::Io(format!("failed reading response body: {err}")))?,
        };
        let Some(chunk) = chunk else {
            break;
        };
        let remaining = limit.saturating_sub(buf.len());
        if chunk.len() > remaining {
            buf.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        buf.extend_from_slice(&chunk);
        if buf.len() >= limit {
            truncated = true;
            break;
        }
    }
    Ok((buf, truncated))
}

fn effective_timeout(context: &ToolContext) -> Result<Duration, ToolError> {
    let mut timeout = context.limits.timeout;
    if let Some(deadline) = context.limits.deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ToolError::Timeout {
                after: Duration::ZERO,
                message: "task deadline has already elapsed before web_fetch started".to_owned(),
            });
        }
        timeout = timeout.min(remaining);
    }
    Ok(timeout)
}

fn map_reqwest_error(url: &Url, timeout: Duration, err: reqwest::Error) -> ToolError {
    if err.is_timeout() {
        ToolError::Timeout {
            after: timeout,
            message: format!("fetching `{url}` timed out; retry or widen the timeout"),
        }
    } else {
        ToolError::Io(format!("fetching `{url}` failed: {err}"))
    }
}

struct CharSlice<'a> {
    text: &'a str,
    start_char: usize,
    end_char: usize,
    total_chars: usize,
}

fn slice_chars(text: &str, offset: usize, max_chars: usize) -> CharSlice<'_> {
    let total_chars = text.chars().count();
    let start_char = offset.min(total_chars);
    let end_char = start_char.saturating_add(max_chars).min(total_chars);
    let start_byte = char_to_byte(text, start_char);
    let end_byte = char_to_byte(text, end_char);
    CharSlice {
        text: &text[start_byte..end_byte],
        start_char,
        end_char,
        total_chars,
    }
}

fn char_to_byte(text: &str, char_idx: usize) -> usize {
    text.char_indices()
        .nth(char_idx)
        .map_or(text.len(), |(byte_idx, _)| byte_idx)
}

/// Converts HTML into readable plain text / light Markdown without external
/// dependencies, stripping scripts, styles, comments, and boilerplate.
pub(crate) fn html_to_text(html: &str) -> (Option<String>, String) {
    let title = extract_title(html);
    let mut out = String::with_capacity(html.len() / 3);
    let bytes = html.as_bytes();
    let mut i = 0usize;
    let mut in_pre = false;
    let mut skip_until: Option<&'static str> = None;
    let mut link_href: Option<String> = None;
    let mut link_buf = String::new();

    while i < bytes.len() {
        if let Some(end_tag) = skip_until {
            if let Some(pos) = find_ascii_ignore_case(&html[i..], end_tag) {
                i += pos + end_tag.len();
                skip_until = None;
                continue;
            }
            break;
        }

        if html[i..].starts_with("<!--") {
            if let Some(end) = html[i + 4..].find("-->") {
                i += 4 + end + 3;
                continue;
            }
            break;
        }

        if bytes[i] == b'<' {
            let Some(rel_end) = html[i..].find('>') else {
                break;
            };
            let raw_tag = &html[i + 1..i + rel_end];
            i += rel_end + 1;

            let trimmed = raw_tag.trim();
            if trimmed.is_empty() || trimmed.starts_with('!') || trimmed.starts_with('?') {
                continue;
            }
            let is_closing = trimmed.starts_with('/');
            let name_part = trimmed.trim_start_matches('/');
            let tag_name = name_part
                .split(|c: char| c.is_ascii_whitespace() || c == '/')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();

            if !is_closing {
                match tag_name.as_str() {
                    "script" => {
                        skip_until = Some("</script>");
                        continue;
                    }
                    "style" => {
                        skip_until = Some("</style>");
                        continue;
                    }
                    "noscript" => {
                        skip_until = Some("</noscript>");
                        continue;
                    }
                    "svg" => {
                        skip_until = Some("</svg>");
                        continue;
                    }
                    "template" => {
                        skip_until = Some("</template>");
                        continue;
                    }
                    "title" => {
                        skip_until = Some("</title>");
                        continue;
                    }
                    _ => {}
                }
            }

            let target = if link_href.is_some() {
                &mut link_buf
            } else {
                &mut out
            };

            match tag_name.as_str() {
                "pre" => {
                    if !is_closing {
                        ensure_newlines(target, 2);
                        target.push_str("```\n");
                        in_pre = true;
                    } else if in_pre {
                        if !target.ends_with('\n') {
                            target.push('\n');
                        }
                        target.push_str("```");
                        ensure_newlines(target, 2);
                        in_pre = false;
                    }
                }
                "br" if !is_closing => {
                    target.push('\n');
                }
                "hr" if !is_closing => {
                    ensure_newlines(target, 2);
                    target.push_str("---");
                    ensure_newlines(target, 2);
                }
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                    if !is_closing {
                        ensure_newlines(target, 2);
                        let level = tag_name[1..].parse::<usize>().unwrap_or(1);
                        for _ in 0..level {
                            target.push('#');
                        }
                        target.push(' ');
                    } else {
                        ensure_newlines(target, 2);
                    }
                }
                "li" => {
                    if !is_closing {
                        ensure_newlines(target, 1);
                        target.push_str("- ");
                    } else {
                        ensure_newlines(target, 1);
                    }
                }
                "p" | "div" | "section" | "article" | "header" | "footer" | "main"
                | "blockquote" | "tr" | "ul" | "ol" => {
                    ensure_newlines(target, 1);
                }
                "td" | "th" if is_closing => {
                    if !target.ends_with(' ') && !target.ends_with('\n') {
                        target.push_str(" | ");
                    }
                }
                "a" => {
                    if !is_closing && link_href.is_none() {
                        if let Some(href) = extract_attr(trimmed, "href")
                            && is_useful_href(&href)
                        {
                            link_href = Some(href);
                            link_buf.clear();
                        }
                    } else if is_closing && let Some(href) = link_href.take() {
                        let label = normalize_inline(&link_buf);
                        link_buf.clear();
                        if !label.is_empty() {
                            if label == href {
                                out.push_str(&label);
                            } else {
                                out.push_str(&format!("[{label}]({href})"));
                            }
                        }
                    }
                }
                _ => {}
            }
            continue;
        }

        let next_tag = html[i..].find('<').map_or(html.len(), |rel| i + rel);
        let chunk = decode_entities(&html[i..next_tag]);
        i = next_tag;

        if link_href.is_some() {
            link_buf.push_str(&chunk);
        } else if in_pre {
            out.push_str(&chunk);
        } else {
            push_collapsed_text(&mut out, &chunk);
        }
    }

    if let Some(href) = link_href.take() {
        let label = normalize_inline(&link_buf);
        if !label.is_empty() {
            out.push_str(&format!("[{label}]({href})"));
        }
    }

    (title, clean_blank_lines(&out))
}

fn extract_title(html: &str) -> Option<String> {
    let start = find_ascii_ignore_case(html, "<title")?;
    let after_open = html[start..].find('>')? + start + 1;
    let end = find_ascii_ignore_case(&html[after_open..], "</title>")?;
    let decoded = decode_entities(&html[after_open..after_open + end]);
    let normalized = normalize_inline(&decoded);
    (!normalized.is_empty()).then_some(normalized)
}

fn find_ascii_ignore_case(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return None;
    }
    for idx in 0..=h.len() - n.len() {
        if h[idx..idx + n.len()].eq_ignore_ascii_case(n) && haystack.is_char_boundary(idx) {
            return Some(idx);
        }
    }
    None
}

fn extract_attr(tag: &str, attr_name: &str) -> Option<String> {
    let lower = tag.to_ascii_lowercase();
    let pattern = format!("{attr_name}=");
    let pos = lower.find(&pattern)?;
    let after = tag[pos + pattern.len()..].trim_start();
    let value = if let Some(rest) = after.strip_prefix('"') {
        rest.split('"').next()?
    } else if let Some(rest) = after.strip_prefix('\'') {
        rest.split('\'').next()?
    } else {
        after.split_whitespace().next()?
    };
    let decoded = decode_entities(value.trim());
    (!decoded.is_empty()).then_some(decoded)
}

fn is_useful_href(href: &str) -> bool {
    let lower = href.trim().to_ascii_lowercase();
    !lower.is_empty() && !lower.starts_with('#') && !lower.starts_with("javascript:")
}

fn ensure_newlines(out: &mut String, count: usize) {
    if out.is_empty() {
        return;
    }
    let existing = out.chars().rev().take_while(|&c| c == '\n').count();
    for _ in existing..count {
        out.push('\n');
    }
}

fn push_collapsed_text(out: &mut String, chunk: &str) {
    for ch in chunk.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() && !out.ends_with([' ', '\n']) {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
    }
}

fn normalize_inline(text: &str) -> String {
    let mut out = String::new();
    push_collapsed_text(&mut out, text);
    out.trim().to_owned()
}

fn clean_blank_lines(text: &str) -> String {
    let mut lines = Vec::new();
    let mut empty_run = 0usize;
    for line in text.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            empty_run += 1;
            if empty_run <= 1 && !lines.is_empty() {
                lines.push("");
            }
        } else {
            empty_run = 0;
            lines.push(trimmed);
        }
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

fn decode_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let rest = &input[i..];
        if let Some(amp) = rest.find('&') {
            out.push_str(&rest[..amp]);
            let after_amp = &rest[amp..];
            if let Some(semi) = after_amp[1..].find(';').filter(|&idx| idx <= 12) {
                let entity = &after_amp[1..1 + semi];
                if let Some(decoded) = decode_one_entity(entity) {
                    out.push_str(&decoded);
                    i += amp + 1 + semi + 1;
                    continue;
                }
            }
            out.push('&');
            i += amp + 1;
        } else {
            out.push_str(rest);
            break;
        }
    }
    out
}

fn decode_one_entity(entity: &str) -> Option<String> {
    let named = match entity {
        "amp" => Some("&"),
        "lt" => Some("<"),
        "gt" => Some(">"),
        "quot" => Some("\""),
        "apos" | "#39" => Some("'"),
        "nbsp" => Some(" "),
        "ndash" => Some("-"),
        "mdash" => Some("--"),
        "hellip" => Some("..."),
        "copy" => Some("(c)"),
        _ => None,
    };
    if let Some(s) = named {
        return Some(s.to_owned());
    }
    if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        let code = u32::from_str_radix(hex, 16).ok()?;
        return char::from_u32(code).map(|c| c.to_string());
    }
    if let Some(dec) = entity.strip_prefix('#') {
        let code = dec.parse::<u32>().ok()?;
        return char::from_u32(code).map(|c| c.to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_to_text_strips_scripts_and_formats_headings_and_links() {
        let html = r#"
        <html>
          <head><title>Keel &amp; Docs</title><style>body { color: red; }</style></head>
          <body>
            <!-- secret comment -->
            <h1>Getting Started</h1>
            <p>Read the <a href="https://docs.rs/reqwest">reqwest docs</a> today.</p>
            <script>console.log("ignore me");</script>
            <ul><li>First item</li><li>Second &lt;item&gt;</li></ul>
          </body>
        </html>
        "#;
        let (title, text) = html_to_text(html);
        assert_eq!(title.as_deref(), Some("Keel & Docs"));
        assert!(text.contains("# Getting Started"), "{text}");
        assert!(
            text.contains("Read the [reqwest docs](https://docs.rs/reqwest) today."),
            "{text}"
        );
        assert!(text.contains("- First item"), "{text}");
        assert!(text.contains("- Second <item>"), "{text}");
        assert!(!text.contains("ignore me"), "{text}");
        assert!(!text.contains("color: red"), "{text}");
        assert!(!text.contains("secret comment"), "{text}");
    }

    #[test]
    fn disallowed_ip_blocks_loopback_private_link_local_and_cgnat() {
        assert!(is_disallowed_ip("127.0.0.1".parse().unwrap()));
        assert!(is_disallowed_ip("10.0.0.5".parse().unwrap()));
        assert!(is_disallowed_ip("172.16.1.2".parse().unwrap()));
        assert!(is_disallowed_ip("192.168.1.1".parse().unwrap()));
        assert!(is_disallowed_ip("169.254.169.254".parse().unwrap()));
        assert!(is_disallowed_ip("100.64.0.1".parse().unwrap()));
        assert!(is_disallowed_ip("::1".parse().unwrap()));
        assert!(is_disallowed_ip("fe80::1".parse().unwrap()));
        assert!(is_disallowed_ip("fc00::1".parse().unwrap()));
        assert!(is_disallowed_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!is_disallowed_ip("1.1.1.1".parse().unwrap()));
        assert!(!is_disallowed_ip("2606:4700:4700::1111".parse().unwrap()));
    }
}
