//! Built-in and file-discovered subagent definitions.
//!
//! Discovery mirrors [`crate::skills::SkillCatalog`] and [`crate::hooks::HookConfig`],
//! supporting the agent file layouts used by Claude Code (`.claude/agents/*.md`),
//! Codex (`.codex/agents/*.toml`), and Keel (`.keel/agents/*.{md,toml}`).
//!
//! Precedence is deterministic (later wins on name collision):
//! 1. Built-in profiles (`explore`, `plan`, `worker`, `general`)
//! 2. User `~/.codex/agents`, `~/.claude/agents`, `~/.keel/agents`
//! 3. Workspace `.codex/agents`, `.claude/agents`, `.keel/agents`

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use keel_llm_types::ReasoningEffort;
use serde::{Deserialize, Serialize};

const MAX_LISTED_AGENTS: usize = 64;
const MAX_DESCRIPTION_CHARS: usize = 512;
const MAX_FILE_BYTES: usize = 512 * 1024;

const EXPLORE_PROMPT: &str = include_str!("../prompts/subagents/explore.md");
const PLAN_PROMPT: &str = include_str!("../prompts/subagents/plan.md");
const WORKER_PROMPT: &str = include_str!("../prompts/subagents/worker.md");
const GENERAL_PROMPT: &str = include_str!("../prompts/subagents/general.md");

/// How a subagent accesses the repository workspace.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceIsolation {
    /// Shares the parent's workspace directory (read-only agents run concurrently;
    /// write-capable agents serialize on the runtime's shared write lock).
    #[default]
    Shared,
    /// Runs inside an isolated `git worktree` checkout outside the user's repo.
    Worktree,
}

impl WorkspaceIsolation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Worktree => "worktree",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "shared" | "inherit" | "" => Some(Self::Shared),
            "worktree" => Some(Self::Worktree),
            _ => None,
        }
    }
}

/// Where a [`SubagentDefinition`] came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubagentSource {
    Builtin,
    File(PathBuf),
}

/// One configured subagent profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubagentDefinition {
    pub name: String,
    pub description: String,
    pub instructions: String,
    /// Explicit tool allowlist (`None` inherits the parent's allowed tools).
    pub tools: Option<Vec<String>>,
    /// Tools explicitly removed from this subagent.
    pub disallowed_tools: Vec<String>,
    /// `None` (or `"inherit"`) clones the parent's route. Otherwise `<provider>/<model>`
    /// or `<model>` resolved against the catalog.
    pub model: Option<String>,
    pub reasoning: Option<ReasoningEffort>,
    pub max_turns: Option<usize>,
    /// Enforces read-only tools and plan-mode sandbox confinement.
    pub read_only: bool,
    /// When `read_only` is true, permits `bash` only if the platform supports
    /// the read-only, network-disabled plan-mode OS sandbox.
    pub allow_bash_in_read_only: bool,
    pub isolation: WorkspaceIsolation,
    /// Optional skill names preloaded into the subagent's system prompt.
    pub skills: Vec<String>,
    pub source: SubagentSource,
}

impl SubagentDefinition {
    pub fn builtin_explore() -> Self {
        Self {
            name: "explore".to_owned(),
            description: "Fast, read-only codebase researcher for finding files, tracing symbols, \
                          mapping architecture, and answering questions without cluttering the \
                          main context."
                .to_owned(),
            instructions: EXPLORE_PROMPT.trim().to_owned(),
            tools: None,
            disallowed_tools: Vec::new(),
            model: None,
            reasoning: None,
            max_turns: Some(16),
            read_only: true,
            allow_bash_in_read_only: true,
            isolation: WorkspaceIsolation::Shared,
            skills: Vec::new(),
            source: SubagentSource::Builtin,
        }
    }

    pub fn builtin_plan() -> Self {
        Self {
            name: "plan".to_owned(),
            description: "Read-only architect for inspecting code and designing a step-by-step \
                          implementation plan with file paths, trade-offs, and verification steps."
                .to_owned(),
            instructions: PLAN_PROMPT.trim().to_owned(),
            tools: None,
            disallowed_tools: Vec::new(),
            model: None,
            reasoning: None,
            max_turns: Some(20),
            read_only: true,
            allow_bash_in_read_only: true,
            isolation: WorkspaceIsolation::Shared,
            skills: Vec::new(),
            source: SubagentSource::Builtin,
        }
    }

    pub fn builtin_worker() -> Self {
        Self {
            name: "worker".to_owned(),
            description: "Focused read-write implementer for executing a self-contained coding \
                          subtask, running targeted checks, and returning a concise change summary. \
                          Supports `isolation: \"worktree\"` for parallel edits."
                .to_owned(),
            instructions: WORKER_PROMPT.trim().to_owned(),
            tools: None,
            disallowed_tools: Vec::new(),
            model: None,
            reasoning: None,
            max_turns: Some(24),
            read_only: false,
            allow_bash_in_read_only: false,
            isolation: WorkspaceIsolation::Shared,
            skills: Vec::new(),
            source: SubagentSource::Builtin,
        }
    }

    pub fn builtin_general() -> Self {
        Self {
            name: "general".to_owned(),
            description: "General-purpose read-write subagent for open-ended multi-step tasks \
                          combining investigation, edits, and verification."
                .to_owned(),
            instructions: GENERAL_PROMPT.trim().to_owned(),
            tools: None,
            disallowed_tools: Vec::new(),
            model: None,
            reasoning: None,
            max_turns: Some(24),
            read_only: false,
            allow_bash_in_read_only: false,
            isolation: WorkspaceIsolation::Shared,
            skills: Vec::new(),
            source: SubagentSource::Builtin,
        }
    }
}

/// Discovered subagent profiles in deterministic name order.
#[derive(Clone, Debug)]
pub struct SubagentCatalog {
    definitions: Arc<[SubagentDefinition]>,
    warnings: Arc<[String]>,
}

impl Default for SubagentCatalog {
    fn default() -> Self {
        Self::builtins()
    }
}

impl SubagentCatalog {
    /// An empty catalog with no built-in or file-discovered subagents.
    pub fn empty() -> Self {
        Self {
            definitions: Arc::from([]),
            warnings: Arc::from([]),
        }
    }

    /// Only the four built-in subagent profiles (`explore`, `plan`, `worker`, `general`).
    pub fn builtins() -> Self {
        let mut map = BTreeMap::new();
        for def in [
            SubagentDefinition::builtin_explore(),
            SubagentDefinition::builtin_plan(),
            SubagentDefinition::builtin_worker(),
            SubagentDefinition::builtin_general(),
        ] {
            map.insert(def.name.clone(), def);
        }
        Self {
            definitions: map.into_values().collect::<Vec<_>>().into(),
            warnings: Arc::from([]),
        }
    }

    /// Built-ins overlaid with user and workspace custom agent definitions.
    pub fn discover(workspace: &Path) -> Self {
        Self::discover_with_home(workspace, home_dir().as_deref())
    }

    pub fn discover_with_home(workspace: &Path, home: Option<&Path>) -> Self {
        let mut map = BTreeMap::new();
        for def in [
            SubagentDefinition::builtin_explore(),
            SubagentDefinition::builtin_plan(),
            SubagentDefinition::builtin_worker(),
            SubagentDefinition::builtin_general(),
        ] {
            map.insert(def.name.clone(), def);
        }

        let mut warnings = Vec::new();
        for (root, format) in agent_roots(workspace, home) {
            scan_root(&root, format, &mut map, &mut warnings);
        }

        Self {
            definitions: map.into_values().collect::<Vec<_>>().into(),
            warnings: warnings.into(),
        }
    }

    /// Adds or replaces a definition programmatically (useful for embedders and tests).
    pub fn with_definition(self, definition: SubagentDefinition) -> Self {
        let mut map: BTreeMap<String, SubagentDefinition> = self
            .definitions
            .iter()
            .cloned()
            .map(|def| (def.name.clone(), def))
            .collect();
        map.insert(definition.name.clone(), definition);
        Self {
            definitions: map.into_values().collect::<Vec<_>>().into(),
            warnings: self.warnings,
        }
    }

    pub fn get(&self, name: &str) -> Option<&SubagentDefinition> {
        let trimmed = name.trim();
        self.definitions
            .iter()
            .find(|def| def.name.eq_ignore_ascii_case(trimmed))
    }

    pub fn definitions(&self) -> &[SubagentDefinition] {
        &self.definitions
    }

    pub fn names(&self) -> Vec<&str> {
        self.definitions
            .iter()
            .map(|def| def.name.as_str())
            .collect()
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn is_empty(&self) -> bool {
        self.definitions.is_empty()
    }

    pub fn len(&self) -> usize {
        self.definitions.len()
    }

    /// Deterministic system-prompt listing of available subagents.
    ///
    /// Kept static per `plan_mode` state so repeated turns preserve provider
    /// prompt caches.
    pub fn listing(&self, plan_mode: bool) -> Option<String> {
        if self.definitions.is_empty() {
            return None;
        }
        let mut out = String::from(
            "Subagents are available via the `agent` tool. Delegate independent work that can run \
             in parallel, or a specific unresolved question that benefits from a separate context. \
             Work directly when you can answer with less work yourself. Use returned evidence before \
             delegating again. Resume only for a named gap that could change the answer and is not \
             cheaper to resolve directly. Set `max_turns` to fit that gap. Invoke independent \
             `agent` calls in one turn to run them concurrently. Use `isolation: \"worktree\"` \
             for parallel write workers in a git repository.\n",
        );
        if plan_mode {
            out.push_str(
                "\nPlan mode is active: only read-only subagents may run; write-capable subagents \
                 will be refused.\n",
            );
        }
        let listed = self.definitions.len().min(MAX_LISTED_AGENTS);
        for def in self.definitions.iter().take(listed) {
            if plan_mode && !def.read_only {
                continue;
            }
            let mode = if def.read_only {
                "read-only"
            } else {
                "read-write"
            };
            out.push_str("\n- name: ");
            out.push_str(&def.name);
            out.push_str(" (");
            out.push_str(mode);
            if def.isolation == WorkspaceIsolation::Worktree {
                out.push_str(", worktree");
            }
            out.push_str(")\n  description: ");
            out.push_str(&one_line(&def.description));
            out.push('\n');
        }
        if self.definitions.len() > listed {
            out.push_str(&format!(
                "\n{} more subagents are configured and can be invoked by name.\n",
                self.definitions.len() - listed
            ));
        }
        Some(out)
    }

    pub(crate) fn available_list(&self, plan_mode: bool) -> String {
        let names: Vec<&str> = self
            .definitions
            .iter()
            .filter(|def| !plan_mode || def.read_only)
            .map(|def| def.name.as_str())
            .collect();
        if names.is_empty() {
            "(none)".to_owned()
        } else {
            names.join(", ")
        }
    }
}

/// Normalizes Claude Code / Codex tool names onto Keel's lowercase tool names.
pub fn normalize_tool_name(name: &str) -> String {
    let trimmed = name.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "read" | "read_file" => "read".to_owned(),
        "write" | "write_file" => "write".to_owned(),
        "edit" | "edit_file" => "edit".to_owned(),
        "apply_patch" | "applypatch" => "apply_patch".to_owned(),
        "bash" | "shell" => "bash".to_owned(),
        "glob" | "find_files" => "glob".to_owned(),
        "grep" | "search" | "grep_search" => "search".to_owned(),
        "view_image" | "viewimage" => "view_image".to_owned(),
        "skill" => "skill".to_owned(),
        "jobs" => "jobs".to_owned(),
        "web_search" | "websearch" => "web_search".to_owned(),
        "web_fetch" | "webfetch" => "web_fetch".to_owned(),
        "agent" | "task" | "subagent" => "agent".to_owned(),
        _ => trimmed.to_owned(),
    }
}

#[derive(Clone, Copy)]
enum RootFormat {
    TomlOnly,
    MarkdownOnly,
    Both,
}

fn agent_roots(workspace: &Path, home: Option<&Path>) -> Vec<(PathBuf, RootFormat)> {
    let mut roots = Vec::new();
    if let Some(home) = home {
        roots.push((home.join(".codex").join("agents"), RootFormat::TomlOnly));
        roots.push((
            home.join(".claude").join("agents"),
            RootFormat::MarkdownOnly,
        ));
        roots.push((home.join(".keel").join("agents"), RootFormat::Both));
    }
    roots.push((
        workspace.join(".codex").join("agents"),
        RootFormat::TomlOnly,
    ));
    roots.push((
        workspace.join(".claude").join("agents"),
        RootFormat::MarkdownOnly,
    ));
    roots.push((workspace.join(".keel").join("agents"), RootFormat::Both));
    roots
}

fn scan_root(
    root: &Path,
    format: RootFormat,
    into: &mut BTreeMap<String, SubagentDefinition>,
    warnings: &mut Vec<String>,
) {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            files.push(path);
        }
    }
    files.sort();

    for path in files {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        let is_md = ext.as_deref() == Some("md");
        let is_toml = ext.as_deref() == Some("toml");
        match format {
            RootFormat::TomlOnly if !is_toml => continue,
            RootFormat::MarkdownOnly if !is_md => continue,
            RootFormat::Both if !is_md && !is_toml => continue,
            _ => {}
        }

        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => {
                warnings.push(format!(
                    "could not read subagent definition {}: {error}",
                    path.display()
                ));
                continue;
            }
        };
        if text.len() > MAX_FILE_BYTES {
            warnings.push(format!(
                "subagent definition {} is larger than 512 KiB and was skipped",
                path.display()
            ));
            continue;
        }
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();

        let parsed = if is_toml {
            parse_toml_agent(&text, &stem, &path)
        } else {
            parse_markdown_agent(&text, &stem, &path)
        };
        match parsed {
            Ok(def) => {
                into.insert(def.name.clone(), def);
            }
            Err(warning) => warnings.push(warning),
        }
    }
}

#[derive(Debug, Deserialize)]
struct TomlAgentFile {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default, alias = "instructions", alias = "prompt")]
    developer_instructions: Option<String>,
    #[serde(default)]
    tools: Option<Vec<String>>,
    #[serde(default, alias = "disallowedTools")]
    disallowed_tools: Vec<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(
        default,
        alias = "model_reasoning_effort",
        alias = "reasoning_effort",
        alias = "reasoningEffort"
    )]
    reasoning: Option<String>,
    #[serde(default, alias = "maxTurns")]
    max_turns: Option<usize>,
    #[serde(default, alias = "readOnly")]
    read_only: Option<bool>,
    #[serde(default)]
    sandbox_mode: Option<String>,
    #[serde(default)]
    isolation: Option<String>,
    #[serde(default)]
    skills: Vec<String>,
}

fn parse_toml_agent(text: &str, stem: &str, path: &Path) -> Result<SubagentDefinition, String> {
    let parsed: TomlAgentFile = toml::from_str(text)
        .map_err(|error| format!("could not parse TOML subagent {}: {error}", path.display()))?;
    let name = parsed
        .name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(stem);
    if !valid_agent_name(name) {
        return Err(format!(
            "subagent {} has invalid name `{name}`; skipped",
            path.display()
        ));
    }
    let instructions = parsed
        .developer_instructions
        .unwrap_or_default()
        .trim()
        .to_owned();
    let description = parsed
        .description
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| first_content_line(&instructions))
        .unwrap_or_else(|| format!("Custom subagent `{name}`."));

    let sandbox_ro = parsed
        .sandbox_mode
        .as_deref()
        .is_some_and(|mode| mode.trim().eq_ignore_ascii_case("read-only"));
    let read_only = parsed.read_only.unwrap_or(sandbox_ro);
    let isolation = match parsed.isolation.as_deref() {
        Some(raw) => WorkspaceIsolation::parse(raw).ok_or_else(|| {
            format!(
                "subagent {} has unknown isolation `{raw}` (expected `shared` or `worktree`); skipped",
                path.display()
            )
        })?,
        None => WorkspaceIsolation::Shared,
    };
    let reasoning = match parsed.reasoning.as_deref() {
        Some(raw) if !raw.trim().is_empty() => Some(parse_reasoning(raw).ok_or_else(|| {
            format!(
                "subagent {} has unknown reasoning effort `{raw}`; skipped",
                path.display()
            )
        })?),
        _ => None,
    };

    Ok(SubagentDefinition {
        name: name.to_owned(),
        description: truncate_chars(&description, MAX_DESCRIPTION_CHARS),
        instructions: if instructions.is_empty() {
            GENERAL_PROMPT.trim().to_owned()
        } else {
            instructions
        },
        tools: parsed
            .tools
            .map(|list| list.into_iter().map(|t| normalize_tool_name(&t)).collect()),
        disallowed_tools: parsed
            .disallowed_tools
            .into_iter()
            .map(|t| normalize_tool_name(&t))
            .collect(),
        model: normalize_model_field(parsed.model.as_deref()),
        reasoning,
        max_turns: parsed.max_turns.filter(|&turns| turns > 0),
        read_only,
        allow_bash_in_read_only: read_only,
        isolation,
        skills: parsed
            .skills
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect(),
        source: SubagentSource::File(path.to_path_buf()),
    })
}

fn parse_markdown_agent(text: &str, stem: &str, path: &Path) -> Result<SubagentDefinition, String> {
    let (front, body) = split_frontmatter(text);
    let fields = front.map(parse_frontmatter_fields).unwrap_or_default();

    let name = fields
        .scalar("name")
        .filter(|value| !value.is_empty())
        .unwrap_or(stem);
    if !valid_agent_name(name) {
        return Err(format!(
            "subagent {} has invalid name `{name}`; skipped",
            path.display()
        ));
    }

    let body = body.trim().to_owned();
    let description = fields
        .scalar("description")
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| first_content_line(&body))
        .unwrap_or_else(|| format!("Custom subagent `{name}`."));

    let tools = fields
        .list("tools")
        .map(|items| items.into_iter().map(|t| normalize_tool_name(&t)).collect());
    let disallowed_tools = fields
        .list("disallowedTools")
        .or_else(|| fields.list("disallowed_tools"))
        .unwrap_or_default()
        .into_iter()
        .map(|t| normalize_tool_name(&t))
        .collect();

    let max_turns = match fields
        .scalar("maxTurns")
        .or_else(|| fields.scalar("max_turns"))
    {
        Some(raw) => {
            let parsed = raw.parse::<usize>().map_err(|_| {
                format!(
                    "subagent {} has invalid maxTurns `{raw}`; skipped",
                    path.display()
                )
            })?;
            (parsed > 0).then_some(parsed)
        }
        None => None,
    };

    let read_only = fields
        .scalar("readOnly")
        .or_else(|| fields.scalar("read_only"))
        .is_some_and(parse_bool)
        || fields
            .scalar("permissionMode")
            .or_else(|| fields.scalar("permission_mode"))
            .is_some_and(|mode| mode.eq_ignore_ascii_case("plan"));

    let isolation = match fields.scalar("isolation") {
        Some(raw) => WorkspaceIsolation::parse(raw).ok_or_else(|| {
            format!(
                "subagent {} has unknown isolation `{raw}` (expected `shared` or `worktree`); skipped",
                path.display()
            )
        })?,
        None => WorkspaceIsolation::Shared,
    };

    let reasoning = match fields
        .scalar("reasoning")
        .or_else(|| fields.scalar("reasoningEffort"))
        .or_else(|| fields.scalar("reasoning_effort"))
    {
        Some(raw) if !raw.is_empty() => Some(parse_reasoning(raw).ok_or_else(|| {
            format!(
                "subagent {} has unknown reasoning effort `{raw}`; skipped",
                path.display()
            )
        })?),
        _ => None,
    };

    let skills = fields
        .list("skills")
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();

    Ok(SubagentDefinition {
        name: name.to_owned(),
        description: truncate_chars(&description, MAX_DESCRIPTION_CHARS),
        instructions: if body.is_empty() {
            GENERAL_PROMPT.trim().to_owned()
        } else {
            body
        },
        tools,
        disallowed_tools,
        model: normalize_model_field(fields.scalar("model")),
        reasoning,
        max_turns,
        read_only,
        allow_bash_in_read_only: read_only,
        isolation,
        skills,
        source: SubagentSource::File(path.to_path_buf()),
    })
}

fn normalize_model_field(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("inherit") {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn parse_reasoning(raw: &str) -> Option<ReasoningEffort> {
    ReasoningEffort::parse(raw)
}

fn parse_bool(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "true" | "1" | "yes"
    )
}

fn valid_agent_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[derive(Default)]
struct FrontmatterFields {
    scalars: BTreeMap<String, String>,
    lists: BTreeMap<String, Vec<String>>,
}

impl FrontmatterFields {
    fn scalar(&self, key: &str) -> Option<&str> {
        self.scalars.get(key).map(|value| value.trim())
    }

    fn list(&self, key: &str) -> Option<Vec<String>> {
        if let Some(items) = self.lists.get(key) {
            return Some(items.clone());
        }
        let scalar = self.scalars.get(key)?;
        let trimmed = scalar.trim();
        let inner = trimmed
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(trimmed);
        let items: Vec<String> = inner
            .split(',')
            .map(|part| unquote(part.trim()))
            .filter(|part| !part.is_empty())
            .collect();
        Some(items)
    }
}

fn split_frontmatter(text: &str) -> (Option<&str>, &str) {
    let start = if text.starts_with("---\r\n") {
        5
    } else if text.starts_with("---\n") {
        4
    } else {
        return (None, text);
    };
    let mut offset = start;
    for line in text[start..].split_inclusive('\n') {
        let bare = line.trim_end_matches(['\r', '\n']);
        if bare == "---" {
            let body_at = offset + line.len();
            return (Some(&text[start..offset]), &text[body_at..]);
        }
        offset += line.len();
    }
    (None, text)
}

fn parse_frontmatter_fields(front: &str) -> FrontmatterFields {
    let lines: Vec<&str> = front.split('\n').collect();
    let mut fields = FrontmatterFields::default();
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index].trim_end_matches('\r');
        index += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, raw_value)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty() || key.contains(' ') {
            continue;
        }
        let raw_value = raw_value.trim();
        if raw_value == "|" || raw_value == "|-" || raw_value == ">" || raw_value == ">-" {
            let fold = raw_value.starts_with('>');
            let mut block = Vec::new();
            while index < lines.len() {
                let next = lines[index].trim_end_matches('\r');
                if next.is_empty() {
                    block.push(String::new());
                    index += 1;
                    continue;
                }
                if next.starts_with(' ') || next.starts_with('\t') {
                    block.push(next.trim().to_owned());
                    index += 1;
                } else {
                    break;
                }
            }
            let value = if fold {
                fold_block(&block)
            } else {
                block.join("\n")
            };
            fields.scalars.insert(key.to_owned(), value);
        } else if raw_value.is_empty() {
            let mut items = Vec::new();
            while index < lines.len() {
                let next = lines[index].trim_end_matches('\r');
                if next.is_empty() {
                    index += 1;
                    continue;
                }
                if next.starts_with(' ') || next.starts_with('\t') {
                    let trimmed_next = next.trim();
                    if let Some(item) = trimmed_next.strip_prefix("- ") {
                        let cleaned = unquote(item.trim());
                        if !cleaned.is_empty() {
                            items.push(cleaned);
                        }
                    }
                    index += 1;
                } else {
                    break;
                }
            }
            if !items.is_empty() {
                fields.lists.insert(key.to_owned(), items);
            }
        } else {
            fields.scalars.insert(key.to_owned(), unquote(raw_value));
        }
    }
    fields
}

fn fold_block(lines: &[String]) -> String {
    let mut out = String::new();
    for line in lines {
        if line.is_empty() {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            continue;
        }
        if !out.is_empty() && !out.ends_with('\n') {
            out.push(' ');
        }
        out.push_str(line);
    }
    out
}

fn unquote(value: &str) -> String {
    let bytes = value.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
    {
        let inner = &value[1..value.len() - 1];
        if bytes[0] == b'"' {
            return inner
                .replace("\\n", "\n")
                .replace("\\\"", "\"")
                .replace("\\\\", "\\");
        }
        return inner.to_owned();
    }
    value.to_owned()
}

fn first_content_line(body: &str) -> Option<String> {
    body.lines().map(str::trim).find_map(|line| {
        let line = line.trim_start_matches('#').trim();
        if line.is_empty() {
            None
        } else {
            Some(line.to_owned())
        }
    })
}

fn one_line(text: &str) -> String {
    truncate_chars(
        &text.split_whitespace().collect::<Vec<_>>().join(" "),
        MAX_DESCRIPTION_CHARS,
    )
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn home_dir() -> Option<PathBuf> {
    for name in home_vars() {
        if let Some(value) = std::env::var_os(name).filter(|value| !value.is_empty()) {
            return Some(PathBuf::from(value));
        }
    }
    None
}

fn home_vars() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &["USERPROFILE", "HOME"]
    }
    #[cfg(not(windows))]
    {
        &["HOME"]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(dir: &Path, relative: &str, text: &str) {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn builtins_include_four_standard_roles() {
        let catalog = SubagentCatalog::builtins();
        assert_eq!(
            catalog.names(),
            vec!["explore", "general", "plan", "worker"]
        );
        assert!(catalog.get("explore").unwrap().read_only);
        assert!(catalog.get("plan").unwrap().read_only);
        assert!(!catalog.get("worker").unwrap().read_only);
        assert!(!catalog.get("general").unwrap().read_only);
    }

    #[test]
    fn parses_claude_markdown_and_codex_toml_with_precedence() {
        let workspace = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();

        write_file(
            home.path(),
            ".codex/agents/reviewer.toml",
            r#"
name = "reviewer"
description = "User Codex reviewer"
sandbox_mode = "read-only"
max_turns = 10
developer_instructions = "Review carefully from user codex."
"#,
        );
        write_file(
            home.path(),
            ".claude/agents/reviewer.md",
            "\
---
name: reviewer
description: User Claude reviewer
tools: Read, Grep, Glob
disallowedTools:
  - Bash
maxTurns: 12
readOnly: true
---
Review carefully from user claude.
",
        );
        write_file(
            workspace.path(),
            ".claude/agents/reviewer.md",
            "\
---
name: reviewer
description: Project Claude reviewer
tools:
  - Read
  - Grep
model: openai/gpt-4.1
reasoning: high
maxTurns: 15
readOnly: true
skills:
  - review-diff
---
Project reviewer body.
",
        );
        write_file(
            workspace.path(),
            ".codex/agents/fixer.toml",
            r#"
description = "Fixes build errors"
isolation = "worktree"
tools = ["Read", "Edit", "Bash"]
developer_instructions = "Fix the build."
"#,
        );
        write_file(
            workspace.path(),
            ".keel/agents/broken.toml",
            "not = [valid toml",
        );

        let catalog = SubagentCatalog::discover_with_home(workspace.path(), Some(home.path()));
        assert_eq!(
            catalog.names(),
            vec!["explore", "fixer", "general", "plan", "reviewer", "worker"]
        );

        let reviewer = catalog.get("reviewer").unwrap();
        assert_eq!(reviewer.description, "Project Claude reviewer");
        assert_eq!(reviewer.instructions, "Project reviewer body.");
        assert_eq!(
            reviewer.tools.as_deref(),
            Some(&["read".to_owned(), "search".to_owned()][..])
        );
        assert_eq!(reviewer.model.as_deref(), Some("openai/gpt-4.1"));
        assert_eq!(reviewer.reasoning, Some(ReasoningEffort::High));
        assert_eq!(reviewer.max_turns, Some(15));
        assert!(reviewer.read_only);
        assert_eq!(reviewer.skills, vec!["review-diff"]);

        let fixer = catalog.get("fixer").unwrap();
        assert_eq!(fixer.isolation, WorkspaceIsolation::Worktree);
        assert_eq!(
            fixer.tools.as_deref(),
            Some(&["read".to_owned(), "edit".to_owned(), "bash".to_owned()][..])
        );
        assert!(!fixer.read_only);

        assert!(
            catalog
                .warnings()
                .iter()
                .any(|warning| warning.contains("broken.toml")),
            "{:?}",
            catalog.warnings()
        );
    }

    #[test]
    fn listing_in_plan_mode_omits_write_agents() {
        let catalog = SubagentCatalog::builtins();
        let normal = catalog.listing(false).unwrap();
        assert!(normal.contains("explore"));
        assert!(normal.contains("worker"));

        let plan = catalog.listing(true).unwrap();
        assert!(plan.contains("explore"));
        assert!(plan.contains("plan"));
        assert!(!plan.contains("- name: worker"));
        assert!(!plan.contains("- name: general"));
    }
}
