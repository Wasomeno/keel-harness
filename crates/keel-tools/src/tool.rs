//! The tool seam: a registry, a context and an outcome.
//!
//! `parallel_safe` declares that a tool may run beside another. The run loop
//! executes consecutive safe calls concurrently, up to a small bound, while an
//! unsafe call acts as a barrier.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub use keel_llm_types::ToolSpec;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::workspace::Workspace;

pub type ToolFuture<'a> = Pin<Box<dyn Future<Output = ToolOutcome> + Send + 'a>>;

#[derive(Clone, Debug)]
pub struct ToolLimits {
    pub timeout: Duration,
    pub max_output_bytes: usize,
    /// Optional wall-clock deadline for the whole run. A background job caps
    /// its per-command timeout by the time remaining, so a job cannot outlive
    /// the task that started it. `None` means the host did not set a budget.
    pub deadline: Option<Instant>,
}

impl Default for ToolLimits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(120),
            max_output_bytes: 64 * 1024,
            deadline: None,
        }
    }
}

/// Durable state that belongs to one session rather than one tool instance.
///
/// The harness attaches a store to every [`ToolContext`] in a session. A tool
/// that keeps a value between calls asks the store instead of a field of its
/// own, so the value can survive a process restart. Implementations must be
/// safe to call from several tool calls at once.
pub trait SessionState: Send + Sync + std::fmt::Debug {
    /// The directory the one-shot `bash` tool should start in, if the session
    /// recorded one.
    fn bash_cwd(&self) -> Option<PathBuf>;

    /// Records the directory a one-shot `bash` call finished in. A store that
    /// cannot persist the value reports it to its host; the tool call itself
    /// is not failed for a state-write error.
    fn set_bash_cwd(&self, cwd: &Path);
}

#[derive(Clone, Debug)]
pub struct ToolContext {
    pub workspace: Workspace,
    pub cancel: CancellationToken,
    pub limits: ToolLimits,
    /// Durable per-session state. `None` means a stateful tool keeps its value
    /// for the lifetime of the tool instance instead (the default registry and
    /// most embedders), which is enough within one run.
    pub session_state: Option<Arc<dyn SessionState>>,
    /// When true, `bash` and `jobs` confine the child with Landlock before
    /// exec. File tools stay on their `O_NOFOLLOW` path, and the keel process
    /// itself is not confined. Off unless the host sets it (`--sandbox` /
    /// `KEEL_SANDBOX=1`).
    pub sandbox: bool,
    /// When true, `bash` runs in the read-only, network-disabled plan-mode
    /// sandbox: workspace (including `.git` and `.keel`) is read-only, writes
    /// are limited to a private `TMPDIR` (also `HOME`), and
    /// `GIT_OPTIONAL_LOCKS=0` / `GIT_PAGER=cat` are set.
    pub plan_mode: bool,
}

/// One raster image a tool returns for the model to see.
///
/// A tool result is text on every supported protocol, so the run loop places
/// each attachment in a separate user message after the tool result. The
/// caption is the first text part of that message, which keeps the image
/// addressable by the model and the log.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ImageAttachment {
    /// Media type such as `image/png`.
    pub mime: String,
    /// Base64 payload without the `data:` prefix.
    pub data: String,
    /// One-line description, for example `image from view_image: render.png`.
    pub caption: String,
    /// Provider hint (`low` or `high`) where the protocol has a field for it.
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolOutcome {
    pub text: String,
    pub is_error: bool,
    /// The tool may have committed a side effect without a reliable result.
    /// Never infer this bit from server-provided text. See `unknown_effect`.
    pub effect_unknown: bool,
    /// Optional app-facing evidence. Never added to model tool-result text.
    pub observed_file_change: Option<crate::ObservedFileChange>,
    /// Images the run loop sends after the tool result, in order. Empty for
    /// text-only tools.
    pub images: Vec<ImageAttachment>,
}

impl ToolOutcome {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
            ..Self::default()
        }
    }

    /// A lost reply is neither success nor proof that nothing happened.
    /// Keep the warning in text too, so ordinary tool-result logs retain it.
    pub fn unknown_effect(detail: impl std::fmt::Display) -> Self {
        Self {
            text: format!(
                "Effect unknown. Do not repeat this operation; verify its state first. {detail}"
            ),
            is_error: true,
            effect_unknown: true,
            ..Self::default()
        }
    }

    /// Attaches one image to a successful outcome.
    pub fn with_image(mut self, image: ImageAttachment) -> Self {
        self.images.push(image);
        self
    }
}

#[derive(Clone, Debug, thiserror::Error)]
pub enum ToolError {
    #[error("invalid arguments: {0}")]
    InvalidArguments(String),
    #[error(
        "path `{path}` escapes the workspace root `{root}`; \
         use a workspace-relative path or an absolute path inside the root"
    )]
    OutsideWorkspace { path: String, root: String },
    #[error(
        "path not found: `{path}` (workspace root `{root}`); \
         use `glob` to list matching paths, or `write` to create the file"
    )]
    NotFound { path: String, root: String },
    #[error("{0}")]
    Io(String),
    #[error("timed out after {after:?}: {message}")]
    Timeout { after: Duration, message: String },
    #[error("cancelled before it finished; the run was cancelled")]
    Cancelled,
    #[error("{0}")]
    Message(String),
}

impl ToolError {
    pub fn into_outcome(self) -> ToolOutcome {
        ToolOutcome::error(self.to_string())
    }
}

pub trait Tool: Send + Sync {
    fn name(&self) -> &str;

    fn spec(&self) -> ToolSpec;

    /// A short human-readable description for a permission prompt.
    fn summarize(&self, arguments: &Value) -> String {
        format!("{}({})", self.name(), compact(arguments))
    }

    /// Whether the tool may run concurrently with another `parallel_safe` tool.
    fn parallel_safe(&self) -> bool {
        false
    }

    /// Whether the tool is strictly read-only. Defaults to `false`
    /// (fail-closed) so mutating or external tools do not opt in by accident.
    fn read_only(&self) -> bool {
        false
    }

    /// Opts a known native glob/read into the coordinator's stricter backend.
    /// Different tools with the same name cannot be substituted silently.
    fn bounded_read_compatible(&self) -> bool {
        false
    }

    /// Arguments used to recognize an exact replay after an uncertain result.
    /// Wrappers may strip presentation-only metadata they also strip before
    /// execution. Never omit fields that can change the operation.
    fn effect_arguments(&self, arguments: Value) -> Value {
        arguments
    }

    /// Whether the tool is advertised and executable in plan mode. Defaults to
    /// [`Tool::read_only`] so mutating or external tools stay blocked unless
    /// they explicitly opt in (for example `bash` for inspection commands).
    fn allowed_in_plan_mode(&self) -> bool {
        self.read_only()
    }

    /// Per-call wall-clock timeout enforced by the harness.
    ///
    /// Defaults to `Some(limits.timeout)`. Return `None` when the tool manages
    /// its own bounded deadline internally (for example, a multi-turn subagent
    /// capped by `limits.deadline`).
    fn timeout(&self, limits: &ToolLimits) -> Option<Duration> {
        Some(limits.timeout)
    }

    fn execute<'a>(&'a self, arguments: Value, context: &'a ToolContext) -> ToolFuture<'a>;
}

#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl std::fmt::Debug for ToolRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolRegistry")
            .field("tools", &self.tools.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: impl Tool + 'static) -> &mut Self {
        let name = tool.name().to_owned();
        debug_assert_eq!(tool.spec().name, name);
        self.tools.insert(name, Arc::new(tool));
        self
    }

    /// Inserts an already-boxed tool handle, preserving stable name ordering.
    pub fn register_arc(&mut self, tool: Arc<dyn Tool>) -> &mut Self {
        let name = tool.name().to_owned();
        debug_assert_eq!(tool.spec().name, name);
        self.tools.insert(name, tool);
        self
    }

    /// Returns a new registry containing only tools for which `predicate`
    /// returns `true`. Ordering stays deterministic (`BTreeMap`).
    pub fn filter(&self, mut predicate: impl FnMut(&str, &dyn Tool) -> bool) -> Self {
        let mut out = Self::new();
        for (name, tool) in &self.tools {
            if predicate(name, tool.as_ref()) {
                out.tools.insert(name.clone(), Arc::clone(tool));
            }
        }
        out
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|tool| tool.spec()).collect()
    }

    /// Specs for tools that declare themselves [`Tool::read_only`].
    pub fn read_only_specs(&self) -> Vec<ToolSpec> {
        self.tools
            .values()
            .filter(|tool| tool.read_only())
            .map(|tool| tool.spec())
            .collect()
    }

    /// Specs for tools that declare themselves [`Tool::allowed_in_plan_mode`].
    pub fn plan_mode_specs(&self) -> Vec<ToolSpec> {
        self.tools
            .values()
            .filter(|tool| tool.allowed_in_plan_mode())
            .map(|tool| tool.spec())
            .collect()
    }

    pub fn names(&self) -> Vec<&str> {
        self.tools.keys().map(String::as_str).collect()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

pub fn tool_spec(
    name: impl Into<String>,
    description: impl Into<String>,
    input_schema: Value,
) -> ToolSpec {
    ToolSpec {
        name: name.into(),
        description: description.into(),
        input_schema,
    }
}

pub(crate) fn parse_arguments<T: serde::de::DeserializeOwned>(
    arguments: Value,
) -> Result<T, ToolError> {
    serde_json::from_value(arguments).map_err(|error| {
        ToolError::InvalidArguments(format!(
            "{error}; pass arguments as a JSON object that matches the tool's schema"
        ))
    })
}

fn compact(arguments: &Value) -> String {
    let text = serde_json::to_string(arguments).unwrap_or_else(|_| "{}".to_owned());
    if text.chars().count() <= 120 {
        return text;
    }
    let mut short: String = text.chars().take(120).collect();
    short.push('…');
    short
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_keeps_specs_in_name_order() {
        struct Echo;

        impl Tool for Echo {
            fn name(&self) -> &str {
                "echo"
            }

            fn spec(&self) -> ToolSpec {
                tool_spec("echo", "echo", serde_json::json!({"type": "object"}))
            }

            fn execute<'a>(
                &'a self,
                _arguments: Value,
                _context: &'a ToolContext,
            ) -> ToolFuture<'a> {
                Box::pin(async { ToolOutcome::ok("echo") })
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register(Echo);
        assert_eq!(registry.names(), vec!["echo"]);
        assert_eq!(registry.specs()[0].name, "echo");
        assert_eq!(
            registry
                .get("echo")
                .unwrap()
                .timeout(&ToolLimits::default()),
            Some(ToolLimits::default().timeout)
        );
        let filtered = registry.filter(|name, _| name != "echo");
        assert!(filtered.is_empty());
    }
}
