use std::path::PathBuf;
use std::time::Duration;

use keel_core::{HookConfig, SkillCatalog, SubagentConfig};
use keel_llm_route::{Client, RetryPolicy, Route};
use keel_optmem::OptMemConfig;
use keel_tools::{PermissionGate, ToolLimits, ToolRegistry};
use tokio_util::sync::CancellationToken;

/// Persistent identity and memory location for one Keel Bot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BotProfile {
    pub id: String,
    pub name: String,
    pub tagline: String,
    pub system_prompt: String,
    pub anti_jobs: Vec<String>,
    /// Isolated per-bot OptMem directory (e.g. `{data_dir}/bots/<bot_id>/memory`).
    pub memory_dir: PathBuf,
}

impl BotProfile {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        memory_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            tagline: String::new(),
            system_prompt: String::new(),
            anti_jobs: Vec::new(),
            memory_dir: memory_dir.into(),
        }
    }

    pub fn with_tagline(mut self, tagline: impl Into<String>) -> Self {
        self.tagline = tagline.into();
        self
    }

    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = prompt.into();
        self
    }

    pub fn with_anti_jobs<I, S>(mut self, anti_jobs: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.anti_jobs = anti_jobs
            .into_iter()
            .map(Into::into)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        self
    }
}

/// Controls when `one_shot` OptMem `nap` tree merges execute.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NapMode {
    /// Spawn a background worker triggered by `bot_note`/`bot_forget`; never
    /// blocks user turns.
    #[default]
    Background,
    /// Drain all pending `nap` merges sequentially right after each `run()`.
    /// Ensures deterministic HTTP request ordering for cassette replay in `keel-evals`.
    DrainAfterRun,
    /// Do not run automatic `nap` merges; `wake` falls back to raw children.
    Disabled,
}

/// Configuration for constructing a [`crate::BotHarness`].
#[derive(Debug)]
pub struct BotHarnessConfig {
    pub profile: BotProfile,
    pub optmem: OptMemConfig,
    pub nap_mode: NapMode,
    /// Optional dedicated route (e.g. a fast/low-cost model) for `nap` merges.
    /// When `None`, the bot session's own route is reused.
    pub nap_route: Option<Route>,
    /// Optional dedicated HTTP client for `nap` merges. When `None`, clones `session.client`.
    pub nap_client: Option<Client>,
    /// Appends `keel_core::default_working_rules()` after the bot's identity prompt.
    pub include_working_rules: bool,
    /// Discovers workspace `AGENTS.md`/`CLAUDE.md`/`KEEL.md` files into the prompt.
    /// Defaults to `false` so bots keep their persona clean unless opted in.
    pub include_workspace_instructions: bool,
    /// Additional host/workspace tools exposed alongside `bot_note`/`bot_recall`/`bot_zoom`/`bot_forget`.
    pub extra_tools: ToolRegistry,
    pub permissions: PermissionGate,
    pub limits: ToolLimits,
    pub max_turns: usize,
    pub retry: RetryPolicy,
    pub cancel: CancellationToken,
    pub hooks: HookConfig,
    pub sandbox: bool,
    pub skills: SkillCatalog,
    pub subagents: Option<SubagentConfig>,
}

impl BotHarnessConfig {
    pub fn new(profile: BotProfile) -> Self {
        Self {
            profile,
            optmem: OptMemConfig::default(),
            nap_mode: NapMode::Background,
            nap_route: None,
            nap_client: None,
            include_working_rules: true,
            include_workspace_instructions: false,
            extra_tools: ToolRegistry::new(),
            permissions: PermissionGate::AllowAll,
            limits: ToolLimits {
                timeout: Duration::from_secs(120),
                ..ToolLimits::default()
            },
            max_turns: 48,
            retry: RetryPolicy::default(),
            cancel: CancellationToken::new(),
            hooks: HookConfig::empty(),
            sandbox: false,
            skills: SkillCatalog::empty(),
            subagents: None,
        }
    }
}
