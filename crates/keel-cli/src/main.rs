mod indicator;

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use indicator::{Indicator, Phase};
use keel_core::{
    AGENT_TOOL_NAME, AgentTool, BudgetConfig, Harness, HookConfig, ProjectInstructions, RunEvent,
    RunStop, Session, SkillCatalog, SubagentCatalog, SubagentConfig, SubagentEvent, ToolMode,
    build_openai_codex_route, build_route,
};
use keel_llm_catalog::{Catalog, ModelSpec, Provider};
use keel_llm_route::{
    Client, CredentialStore, DeviceCodePrompt, OAuthError, OAuthProviderConfig, RetryPolicy, Route,
    StoreResolver, default_http_client, login_device, login_pkce_or_paste,
};
use keel_llm_types::{
    CachePolicy, LlmEvent, MaxTokensField, Message, ProtocolId, ReplayTarget, Role,
    repair_transcript,
};
use keel_mcp::McpConfig;
use keel_tools::{
    PermissionDecision, PermissionGate, PermissionRequest, ToolRegistry, Workspace, builtin,
};

/// Exit code for a one-shot run that left the workspace unchanged under
/// `--require-changes`. The SWE-bench runner reads this code and retries once.
const REQUIRE_CHANGES_EXIT: i32 = 3;
const NO_CHANGES_MARKER: &str = "--require-changes: no changes in the workspace";

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(message) = run(args).await {
        let _ = writeln!(io::stderr(), "keel: {message}");
        let code = if message == "interrupted" {
            130
        } else if message.starts_with(NO_CHANGES_MARKER) {
            REQUIRE_CHANGES_EXIT
        } else {
            1
        };
        std::process::exit(code);
    }
}

async fn run(args: Vec<String>) -> Result<(), String> {
    let Some(command) = args.first().map(String::as_str) else {
        print_help();
        return Ok(());
    };

    match command {
        "providers" => list_providers(),
        "models" => list_models(args.get(1).map(String::as_str)),
        "tools" => list_tools(&args[1..]).await,
        "route" => show_route(&args[1..]),
        "chat" => chat(&args[1..]).await,
        "sessions" => sessions(&args[1..]),
        "auth" => auth(&args[1..]).await,
        "repair" => repair(&args[1..]),
        "help" | "-h" | "--help" => {
            print_help();
            Ok(())
        }
        "version" | "-V" | "--version" => {
            println!("keel {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        other => Err(format!("unknown command `{other}`; run `keel help`")),
    }
}

fn load_catalog() -> Catalog {
    let loaded = Catalog::load();
    for warning in &loaded.warnings {
        eprintln!("keel: warning: {warning}");
    }
    loaded.catalog
}

fn list_providers() -> Result<(), String> {
    let catalog = load_catalog();
    println!(
        "{:<14} {:<30} {:>6}  {:<46} ENDPOINT",
        "PROVIDER", "NAME", "MODELS", "AUTH"
    );
    for provider in &catalog.providers {
        println!(
            "{:<14} {:<30} {:>6}  {:<46} {}",
            provider.id,
            provider.name,
            provider.models.len(),
            provider.auth.describe(),
            provider.base_url
        );
    }
    if let Some(notes) = &catalog.notes {
        println!("\n{notes}");
    }
    Ok(())
}

fn list_models(provider_filter: Option<&str>) -> Result<(), String> {
    let catalog = load_catalog();
    if let Some(filter) = provider_filter {
        if catalog.provider(filter).is_none() {
            return Err(format!("unknown provider `{filter}`"));
        }
    }

    println!(
        "{:<36} {:<20} {:>9} {:>9}  {:<6} {:<6} {:<9} STATUS",
        "MODEL", "PROTOCOL", "CONTEXT", "MAX OUT", "TOOLS", "IMAGES", "REASONING"
    );
    for (provider, model) in catalog.models() {
        if let Some(filter) = provider_filter {
            if provider.id != filter {
                continue;
            }
        }
        println!(
            "{:<36} {:<20} {:>9} {:>9}  {:<6} {:<6} {:<9} {}",
            format!("{}/{}", provider.id, model.id),
            model.protocol.as_str(),
            model.context_window,
            model.max_output_tokens,
            yes_no(model.capabilities.tools),
            yes_no(model.capabilities.images),
            yes_no(model.capabilities.reasoning),
            protocol_status(model.protocol),
        );
    }
    println!(
        "\ncontext and max output are token counts from the models.dev snapshot and the keel overlay."
    );
    Ok(())
}

async fn list_tools(args: &[String]) -> Result<(), String> {
    let mut workspace_path = PathBuf::from(".");
    let mut mcp = false;
    let mut jobs = false;
    let mut web = false;
    let mut plan = false;
    let mut subagents = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--mcp" => mcp = true,
            "--jobs" => jobs = true,
            "--web" => web = true,
            "--plan" => plan = true,
            "--subagents" => subagents = true,
            "--workspace" | "-C" => {
                index += 1;
                workspace_path = PathBuf::from(args.get(index).ok_or(
                    "usage: keel tools [--mcp] [--jobs] [--web] [--plan] [--subagents] [--workspace DIR]; --workspace needs a value",
                )?);
            }
            other => {
                return Err(format!(
                    "unknown argument `{other}`; usage: keel tools [--mcp] [--jobs] [--web] [--plan] [--subagents] [--workspace DIR]"
                ));
            }
        }
        index += 1;
    }
    let plan = plan_requested(plan);
    let subagents = subagents_requested(subagents);
    let workspace = Workspace::open(&workspace_path).map_err(|error| error.to_string())?;
    let mut registry = builtin::registry();
    #[cfg(unix)]
    if jobs_requested(jobs) {
        registry.register(keel_tools::builtin::jobs::JobsTool::new());
    }
    #[cfg(not(unix))]
    if jobs_requested(jobs) {
        return Err(
            "`--jobs` is only supported on Unix; the one-shot `bash` tool is still available"
                .to_owned(),
        );
    }
    if web_requested(web) {
        register_web_tools(&mut registry);
    }
    let builtins: std::collections::BTreeSet<String> = registry
        .names()
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let skills = SkillCatalog::discover(workspace.root());
    skills.register(&mut registry);
    let subagent_catalog = if subagents {
        let discovered = SubagentCatalog::discover(workspace.root());
        for warning in discovered.warnings() {
            eprintln!("keel: warning: {warning}");
        }
        registry.register(AgentTool::preview(discovered.clone()));
        Some(discovered)
    } else {
        None
    };
    add_mcp_tools(&mut registry, workspace.root(), mcp_requested(mcp)).await;

    println!(
        "{:<24} {:<10} {:<10} DESCRIPTION",
        "TOOL", "PARALLEL", "SOURCE"
    );
    for name in registry.names() {
        let tool = registry.get(name).expect("registered tool");
        if plan && !tool.allowed_in_plan_mode() {
            continue;
        }
        let spec = tool.spec();
        let source = if builtins.contains(name) {
            "builtin"
        } else if name == "skill" {
            "skill"
        } else if name == AGENT_TOOL_NAME {
            "subagent"
        } else {
            "mcp"
        };
        println!(
            "{:<24} {:<10} {:<10} {}",
            spec.name,
            yes_no(tool.parallel_safe()),
            source,
            one_line(&spec.description, 120)
        );
    }
    println!("\n`search` requires the `rg` binary on PATH.");
    println!(
        "MCP servers are configured in `.keel/mcp.toml`; start them with `--mcp` or `KEEL_MCP=1`."
    );
    println!(
        "Skills are SKILL.md directories under .claude/skills, .agents/skills, and the same folders in your home directory. The `skill` tool is registered when at least one is found."
    );
    #[cfg(unix)]
    println!("`jobs` is Unix-only and opt-in; `--jobs` or KEEL_JOBS=1 registers it.");
    println!(
        "`web_search` and `web_fetch` are opt-in; `--web` or KEEL_WEB=1 registers them (`web_search` uses `TAVILY_API_KEY`, `keel auth set tavily`, or `KEEL_TAVILY_BASE_URL`)."
    );
    if let Some(catalog) = subagent_catalog {
        println!(
            "`agent` subagents (opt-in via `--subagents` or KEEL_SUBAGENTS=1): {}.",
            catalog.names().join(", ")
        );
    }
    Ok(())
}

fn mcp_requested(flag: bool) -> bool {
    flag || env_flag("KEEL_MCP")
}

fn hooks_requested(flag: bool) -> bool {
    flag || env_flag("KEEL_HOOKS")
}

fn jobs_requested(flag: bool) -> bool {
    flag || env_flag("KEEL_JOBS")
}

fn web_requested(flag: bool) -> bool {
    flag || env_flag("KEEL_WEB")
}

fn register_web_tools(registry: &mut ToolRegistry) {
    let resolver: keel_tools::builtin::web_search::KeyResolver = Arc::new(|| {
        CredentialStore::discover()
            .ok()
            .and_then(|store| store.get("tavily").ok().flatten())
    });
    registry.register(keel_tools::builtin::web_search::WebSearchTool::with_key_resolver(resolver));
    registry.register(keel_tools::builtin::web_fetch::WebFetchTool::new());
}

fn sandbox_requested(flag: Option<bool>) -> bool {
    if let Some(enabled) = flag {
        return enabled;
    }
    if let Ok(value) = std::env::var("KEEL_SANDBOX") {
        let normalized = value.trim().to_ascii_lowercase();
        if matches!(normalized.as_str(), "1" | "true" | "yes") {
            return true;
        }
        if matches!(normalized.as_str(), "0" | "false" | "no") {
            return false;
        }
    }
    keel_tools::workspace_sandbox_supported()
}

fn plan_requested(flag: bool) -> bool {
    flag || env_flag("KEEL_PLAN")
}

fn subagents_requested(flag: bool) -> bool {
    flag || env_flag("KEEL_SUBAGENTS")
}

fn instructions_disabled(flag: bool) -> bool {
    flag || env_flag("KEEL_NO_INSTRUCTIONS")
}

fn max_subagent_depth_from_env() -> Result<Option<usize>, String> {
    match std::env::var("KEEL_SUBAGENT_MAX_DEPTH") {
        Ok(value) => {
            let depth: usize = value.trim().parse().map_err(|_| {
                format!("KEEL_SUBAGENT_MAX_DEPTH must be a non-negative integer, got `{value}`")
            })?;
            Ok(Some(depth))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err("KEEL_SUBAGENT_MAX_DEPTH is not valid UTF-8".to_owned())
        }
    }
}

fn env_flag(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

/// Loads MCP tools when the user opted in, printing one warning per failed
/// server. Without the opt-in, config is only read: parse warnings are printed
/// too, and one line says that valid servers are configured but not started. A
/// missing or malformed config yields no MCP tools, never a CLI failure.
async fn add_mcp_tools(registry: &mut ToolRegistry, workspace: &std::path::Path, start: bool) {
    let config = match McpConfig::from_workspace(workspace) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("keel: warning: {error}; no MCP tools loaded");
            return;
        }
    };
    if !start {
        for warning in &config.warnings {
            eprintln!("keel: warning: {warning}");
        }
        let configured = config
            .servers
            .values()
            .filter(|server| server.enabled)
            .count();
        if configured > 0 {
            eprintln!(
                "keel: MCP servers are configured but not started; pass --mcp or set KEEL_MCP=1 to start them"
            );
        }
        return;
    }
    let reserved = registry
        .names()
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    let setup = config.connect(&reserved, Some(workspace)).await;
    for warning in setup.warnings {
        eprintln!("keel: warning: {warning}");
    }
    for tool in setup.tools {
        registry.register(tool);
    }
}

/// Loads workspace hooks when the user opted in. Without the opt-in, config
/// files are only parsed so warnings still surface and one line tells the user
/// that hooks are configured but not enabled.
fn load_hooks(workspace: &std::path::Path, enable: bool) -> HookConfig {
    let loaded = HookConfig::load(workspace);
    for warning in loaded.warnings() {
        eprintln!("keel: warning: {warning}");
    }
    if !enable {
        if !loaded.is_empty() {
            eprintln!(
                "keel: workspace hooks are configured but not enabled; pass --hooks or set KEEL_HOOKS=1 to run them"
            );
        }
        return HookConfig::empty();
    }
    loaded
}

async fn auth(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("set") => auth_set(&args[1..]),
        Some("login") => auth_login(&args[1..]).await,
        Some("remove" | "rm") => auth_remove(&args[1..]),
        Some("list" | "ls") => auth_list(&args[1..]),
        Some(other) => Err(format!(
            "unknown auth command `{other}`; usage: keel auth set <key> | login <provider> [--device] [--client-id ID] [--no-browser] | remove <key> | list"
        )),
        None => Err(
            "usage: keel auth set <key> | login <provider> [--device] [--client-id ID] [--no-browser] | remove <key> | list"
                .to_owned(),
        ),
    }
}

async fn auth_login(args: &[String]) -> Result<(), String> {
    let mut provider: Option<String> = None;
    let mut device = false;
    let mut no_browser = false;
    let mut client_id_override: Option<String> = None;

    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--device" | "--device-code" | "--device-auth" => device = true,
            "--no-browser" => no_browser = true,
            "--client-id" => {
                index += 1;
                let value = args.get(index).ok_or(
                    "usage: keel auth login <provider> [--device] [--client-id ID] [--no-browser]; --client-id needs a value",
                )?;
                if value.trim().is_empty() {
                    return Err("--client-id must not be empty".to_owned());
                }
                client_id_override = Some(value.clone());
            }
            other if other.starts_with('-') => {
                return Err(format!(
                    "unknown flag `{other}`; usage: keel auth login <provider> [--device] [--client-id ID] [--no-browser]"
                ));
            }
            other => {
                if provider.replace(other.to_owned()).is_some() {
                    return Err(format!(
                        "unexpected argument `{other}`; usage: keel auth login <provider> [--device] [--client-id ID] [--no-browser]"
                    ));
                }
            }
        }
        index += 1;
    }

    let provider = provider
        .ok_or("usage: keel auth login <provider> [--device] [--client-id ID] [--no-browser]")?;
    let (store_key, mut config) = oauth_provider_config(&provider)?;
    if let Some(client_id) = client_id_override {
        config.client_id = client_id;
    }

    let store = CredentialStore::discover().map_err(|error| error.to_string())?;
    let http = default_http_client().map_err(|error| error.to_string())?;

    let use_device =
        device || config.authorize_url.is_empty() || (!no_browser && is_headless_unix());
    if !device && !config.authorize_url.is_empty() && use_device {
        eprintln!(
            "keel: headless environment detected; using device authorization flow (pass --no-browser to force local callback)"
        );
    }

    let tokens = if use_device {
        login_device(&http, &config, |prompt| {
            print_device_prompt(prompt, no_browser);
        })
        .await
        .map_err(|error| error.to_string())?
    } else {
        match login_pkce_or_paste(
            &http,
            &config,
            Duration::from_secs(300),
            |url| {
                print_pkce_prompt(url, no_browser);
            },
            read_non_empty_stdin_line(),
        )
        .await
        {
            Ok(tokens) => tokens,
            Err(OAuthError::Bind { port, source })
                if !no_browser && config.device_authorize_url.is_some() =>
            {
                eprintln!(
                    "keel: warning: could not bind 127.0.0.1:{port} ({source}); falling back to device authorization flow"
                );
                login_device(&http, &config, |prompt| {
                    print_device_prompt(prompt, no_browser);
                })
                .await
                .map_err(|error| error.to_string())?
            }
            Err(error) => return Err(error.to_string()),
        }
    };

    store
        .set_oauth(store_key, &tokens)
        .map_err(|error| error.to_string())?;
    eprintln!(
        "keel: stored OAuth credential `{store_key}` in {}",
        store.path().display()
    );
    Ok(())
}

fn oauth_provider_config(provider: &str) -> Result<(&'static str, OAuthProviderConfig), String> {
    let normalized = provider.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "grok" | "xai" => {
            let mut config = OAuthProviderConfig::grok();
            if let Ok(client_id) = std::env::var("KEEL_GROK_CLIENT_ID")
                && !client_id.trim().is_empty()
            {
                config.client_id = client_id;
            }
            if let Ok(authorize_url) = std::env::var("KEEL_GROK_OAUTH_AUTHORIZE_URL")
                && !authorize_url.trim().is_empty()
            {
                config.authorize_url = authorize_url;
            }
            if let Ok(token_url) = std::env::var("KEEL_GROK_OAUTH_TOKEN_URL")
                && !token_url.trim().is_empty()
            {
                config.token_url = token_url;
            }
            if let Ok(device_url) = std::env::var("KEEL_GROK_OAUTH_DEVICE_URL")
                && !device_url.trim().is_empty()
            {
                config.device_authorize_url = Some(device_url);
            }
            if let Ok(port_raw) = std::env::var("KEEL_GROK_OAUTH_PORT")
                && !port_raw.trim().is_empty()
            {
                let port: u16 = port_raw.trim().parse().map_err(|_| {
                    format!("KEEL_GROK_OAUTH_PORT must be a TCP port number, got `{port_raw}`")
                })?;
                config.callback_port = if port == 0 { None } else { Some(port) };
            }
            Ok(("grok", config))
        }
        other => Err(format!(
            "OAuth login is currently supported for `grok`, not `{other}`; use `keel auth set {other}` to store an API key"
        )),
    }
}

fn print_pkce_prompt(url: &str, no_browser: bool) {
    if !no_browser {
        eprintln!("keel: opening browser to authenticate with Grok (xAI)...");
        if let Err(error) = open_browser(url) {
            eprintln!("keel: warning: could not open browser automatically ({error})");
        }
    }
    eprintln!("keel: if the browser does not open, visit:\n  {url}");
    eprintln!(
        "keel: waiting for browser redirect (or paste the authorization code / callback URL here and press Enter):"
    );
    let _ = io::stderr().flush();
}

async fn read_non_empty_stdin_line() -> Option<String> {
    tokio::task::spawn_blocking(|| {
        let stdin = io::stdin();
        let mut line = String::new();
        loop {
            line.clear();
            match stdin.read_line(&mut line) {
                Ok(0) => return None,
                Ok(_) => {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_owned());
                    }
                }
                Err(_) => return None,
            }
        }
    })
    .await
    .ok()
    .flatten()
}

fn print_device_prompt(prompt: &DeviceCodePrompt, no_browser: bool) {
    let target_url = prompt
        .verification_uri_complete
        .as_deref()
        .unwrap_or(&prompt.verification_uri);
    eprintln!(
        "keel: to authenticate with Grok (xAI), visit:\n  {}\nand enter code: {}",
        prompt.verification_uri, prompt.user_code
    );
    if !no_browser {
        let _ = open_browser(target_url);
    }
    let _ = io::stderr().flush();
}

fn is_headless_unix() -> bool {
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let has_display = std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty());
        let has_wayland =
            std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty());
        !has_display && !has_wayland
    }
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    {
        false
    }
}

fn open_browser(url: &str) -> Result<(), String> {
    use std::process::{Command, Stdio};

    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err("refusing to open non-HTTP URL".to_owned());
    }

    let mut command = {
        #[cfg(target_os = "macos")]
        {
            let mut cmd = Command::new("open");
            cmd.arg(url);
            cmd
        }
        #[cfg(target_os = "windows")]
        {
            let mut cmd = Command::new("rundll32");
            cmd.args(["url.dll,FileProtocolHandler", url]);
            cmd
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let mut cmd = Command::new("xdg-open");
            cmd.arg(url);
            cmd
        }
    };

    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn auth_set(args: &[String]) -> Result<(), String> {
    let key = args
        .first()
        .ok_or("usage: keel auth set <key> (the secret is read from stdin)")?;
    if args.len() > 1 {
        return Err(
            "the secret is read from stdin or a prompt; do not pass it on the command line"
                .to_owned(),
        );
    }
    let store = CredentialStore::discover().map_err(|error| error.to_string())?;
    CredentialStore::validate_key(key).map_err(|error| error.to_string())?;
    let secret = read_secret(key)?;
    store.set(key, &secret).map_err(|error| error.to_string())?;
    eprintln!(
        "keel: stored credential `{key}` in {}",
        store.path().display()
    );
    Ok(())
}

fn auth_remove(args: &[String]) -> Result<(), String> {
    let key = args.first().ok_or("usage: keel auth remove <key>")?;
    if args.len() > 1 {
        return Err("usage: keel auth remove <key>".to_owned());
    }
    let store = CredentialStore::discover().map_err(|error| error.to_string())?;
    if store.remove(key).map_err(|error| error.to_string())? {
        println!("removed credential `{key}`");
    } else {
        eprintln!("keel: credential `{key}` was not set");
    }
    Ok(())
}

fn auth_list(args: &[String]) -> Result<(), String> {
    if !args.is_empty() {
        return Err("usage: keel auth list".to_owned());
    }
    let store = CredentialStore::discover().map_err(|error| error.to_string())?;
    let keys = store.list().map_err(|error| error.to_string())?;
    if keys.is_empty() {
        eprintln!("keel: no stored credentials in {}", store.path().display());
        return Ok(());
    }
    for key in &keys {
        println!("{key}");
    }
    eprintln!(
        "keel: {} credential(s) in {}",
        keys.len(),
        store.path().display()
    );
    Ok(())
}

fn read_secret(key: &str) -> Result<String, String> {
    use std::io::IsTerminal;

    let mut secret = if io::stdin().is_terminal() {
        rpassword::prompt_password(format!("secret for {key}: "))
            .map_err(|error| format!("read the secret from the terminal: {error}"))?
    } else {
        let mut line = String::new();
        io::stdin()
            .read_line(&mut line)
            .map_err(|error| format!("read the secret from stdin: {error}"))?;
        line
    };
    while secret.ends_with('\n') || secret.ends_with('\r') {
        secret.pop();
    }
    if secret.trim().is_empty() {
        return Err("the secret is empty".to_owned());
    }
    Ok(secret)
}

fn show_route(args: &[String]) -> Result<(), String> {
    let mut target: Option<String> = None;
    let mut workspace_path = PathBuf::from(".");
    let mut openai_oauth: Option<bool> = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--workspace" | "-C" => {
                index += 1;
                workspace_path = PathBuf::from(args.get(index).ok_or("--workspace needs a value")?);
            }
            "--openai-oauth" => openai_oauth = Some(true),
            "--no-openai-oauth" => openai_oauth = Some(false),
            other if other.starts_with('-') => {
                return Err(format!("unknown flag `{other}`"));
            }
            other => {
                if target.replace(other.to_owned()).is_some() {
                    return Err(format!("unexpected argument `{other}`"));
                }
            }
        }
        index += 1;
    }
    let target =
        target.ok_or("usage: keel route <provider>/<model> [--workspace DIR] [--openai-oauth]")?;
    let catalog = load_catalog();
    let (provider, model) = resolve(&catalog, &target)?;
    let store = CredentialStore::discover().ok();
    let route = resolve_cli_route(provider, model, store.as_ref(), openai_oauth)?;
    let compat = route.protocol.compat();

    println!("provider   {}", route.provider);
    println!("model      {}", route.model);
    println!("protocol   {}", route.protocol_id());
    println!("endpoint   {}", route.endpoint);
    println!("auth       {}", route.auth.describe());
    println!("framing    {:?}", route.framing);
    println!(
        "window     {} context, {} output",
        if route.context_window == 0 {
            "unknown".to_owned()
        } else {
            route.context_window.to_string()
        },
        if route.max_output_tokens == 0 {
            "unknown".to_owned()
        } else {
            route.max_output_tokens.to_string()
        }
    );
    println!(
        "max tokens {}",
        match compat.max_tokens_field {
            MaxTokensField::MaxTokens => "max_tokens",
            MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
        }
    );
    println!(
        "supports   tools={} images={} reasoning={}",
        compat.supports_tools, compat.supports_images, compat.supports_reasoning
    );
    match McpConfig::from_workspace(&workspace_path) {
        Ok(config) => {
            let enabled = config
                .servers
                .iter()
                .filter(|(_, server)| server.enabled)
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>();
            println!(
                "mcp        {}",
                if enabled.is_empty() {
                    "none".to_owned()
                } else {
                    format!("{} (configured; not started)", enabled.join(", "))
                }
            );
        }
        Err(error) => println!("mcp        unavailable ({error})"),
    }
    if let Some(notes) = &provider.notes {
        println!("\nnote: {notes}");
    }
    Ok(())
}

struct ChatArgs {
    target: String,
    resume: Option<String>,
    prompt: Option<String>,
    system: Option<String>,
    max_tokens: Option<u32>,
    temperature: Option<f32>,
    workspace: PathBuf,
    yes: bool,
    mcp: bool,
    hooks: bool,
    jobs: bool,
    web: bool,
    sandbox: Option<bool>,
    plan: bool,
    tool_mode: Option<ToolMode>,
    subagents: bool,
    max_subagent_depth: Option<usize>,
    max_turns: usize,
    max_attempts: u32,
    cache: Option<CachePolicy>,
    no_instructions: bool,
    require_changes: bool,
    test_loop: bool,
    budget_discipline: bool,
    expect_tests: bool,
    openai_oauth: Option<bool>,
}

impl Default for ChatArgs {
    fn default() -> Self {
        Self {
            target: String::new(),
            resume: None,
            prompt: None,
            system: None,
            max_tokens: None,
            temperature: None,
            workspace: PathBuf::from("."),
            yes: false,
            mcp: false,
            hooks: false,
            jobs: false,
            web: false,
            sandbox: None,
            plan: false,
            tool_mode: None,
            subagents: false,
            max_subagent_depth: None,
            max_turns: 24,
            max_attempts: 3,
            cache: None,
            no_instructions: false,
            require_changes: false,
            test_loop: false,
            budget_discipline: false,
            expect_tests: false,
            openai_oauth: None,
        }
    }
}

fn parse_cache_policy(value: &str) -> Result<CachePolicy, String> {
    if value.eq_ignore_ascii_case("auto") {
        Ok(CachePolicy::Auto)
    } else if value.eq_ignore_ascii_case("none") {
        Ok(CachePolicy::None)
    } else {
        Err(format!(
            "cache policy must be `auto` or `none`, got `{value}`"
        ))
    }
}

/// The run's wall-clock deadline, relative to chat start. Background jobs cap
/// their per-command timeout by the time remaining, and the harness loop stops
/// with `RunStop::TaskTimeout` at the next turn boundary after it passes.
fn task_deadline_from_env() -> Result<Option<Instant>, String> {
    match std::env::var("KEEL_TASK_DEADLINE_MS") {
        Ok(value) => {
            let millis: u64 = value.parse().map_err(|_| {
                format!("KEEL_TASK_DEADLINE_MS must be a number of milliseconds, got `{value}`")
            })?;
            let deadline = Instant::now()
                .checked_add(Duration::from_millis(millis))
                .ok_or_else(|| "KEEL_TASK_DEADLINE_MS is too large".to_owned())?;
            Ok(Some(deadline))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err("KEEL_TASK_DEADLINE_MS is not valid UTF-8".to_owned())
        }
    }
}

/// Resolves the budget policy before any filesystem work. The flag selects the
/// benchmark preset; `KEEL_STALL_*` then overrides individual thresholds and,
/// on its own, enables only the rules whose variables are present.
fn budget_config_from_args(chat: &ChatArgs) -> Result<BudgetConfig, String> {
    let base = if chat.budget_discipline {
        BudgetConfig::benchmark()
    } else {
        BudgetConfig::default()
    };
    let mut config = base.with_env(|name| std::env::var(name).ok())?;
    if chat.expect_tests {
        config.expect_tests = true;
    }
    Ok(config)
}

fn cache_from_env() -> Result<Option<CachePolicy>, String> {
    match std::env::var("KEEL_CACHE") {
        Ok(value) => parse_cache_policy(&value)
            .map(Some)
            .map_err(|_| format!("KEEL_CACHE must be `auto` or `none`, got `{value}`")),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err("KEEL_CACHE is not valid UTF-8".to_owned()),
    }
}

fn parse_tool_mode(value: &str) -> Result<ToolMode, String> {
    if value.eq_ignore_ascii_case("code") {
        Ok(ToolMode::CodeV1)
    } else if value.eq_ignore_ascii_case("hybrid") {
        Ok(ToolMode::Hybrid)
    } else if value.eq_ignore_ascii_case("direct") {
        Ok(ToolMode::Direct)
    } else {
        Err(format!(
            "--tool-mode expects `code`, `direct` or `hybrid`, got `{value}`"
        ))
    }
}

fn tool_mode_from_env() -> Result<Option<ToolMode>, String> {
    match std::env::var("KEEL_TOOL_MODE") {
        Ok(value) => parse_tool_mode(&value).map(Some).map_err(|_| {
            format!("KEEL_TOOL_MODE must be `code`, `direct` or `hybrid`, got `{value}`")
        }),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err("KEEL_TOOL_MODE is not valid UTF-8".to_owned())
        }
    }
}

async fn chat(args: &[String]) -> Result<(), String> {
    let mut chat = ChatArgs::default();
    let mut iter = args.iter();

    while let Some(argument) = iter.next() {
        match argument.as_str() {
            "--prompt" | "-p" => {
                chat.prompt = Some(iter.next().ok_or("--prompt needs a value")?.clone());
            }
            "--resume" => {
                chat.resume = Some(iter.next().ok_or("--resume needs a value")?.clone());
            }
            "--system" => {
                chat.system = Some(iter.next().ok_or("--system needs a value")?.clone());
            }
            "--max-tokens" => {
                chat.max_tokens = Some(
                    iter.next()
                        .ok_or("--max-tokens needs a value")?
                        .parse()
                        .map_err(|_| "--max-tokens must be a number".to_owned())?,
                );
            }
            "--temperature" => {
                chat.temperature = Some(
                    iter.next()
                        .ok_or("--temperature needs a value")?
                        .parse()
                        .map_err(|_| "--temperature must be a number".to_owned())?,
                );
            }
            "--workspace" | "-C" => {
                chat.workspace = PathBuf::from(iter.next().ok_or("--workspace needs a value")?);
            }
            "--max-turns" => {
                chat.max_turns = iter
                    .next()
                    .ok_or("--max-turns needs a value")?
                    .parse()
                    .map_err(|_| "--max-turns must be a number".to_owned())?;
            }
            "--max-attempts" => {
                chat.max_attempts = iter
                    .next()
                    .ok_or("--max-attempts needs a value")?
                    .parse()
                    .map_err(|_| "--max-attempts must be a number".to_owned())?;
                if chat.max_attempts == 0 {
                    return Err("--max-attempts must be at least 1".to_owned());
                }
            }
            "--cache" => {
                chat.cache = Some(parse_cache_policy(
                    iter.next().ok_or("--cache needs a value")?,
                )?);
            }
            "--no-instructions" => chat.no_instructions = true,
            "--yes" | "-y" => chat.yes = true,
            "--mcp" => chat.mcp = true,
            "--hooks" => chat.hooks = true,
            "--jobs" => chat.jobs = true,
            "--web" => chat.web = true,
            "--sandbox" => chat.sandbox = Some(true),
            "--no-sandbox" => chat.sandbox = Some(false),
            "--plan" => chat.plan = true,
            "--tool-mode" => {
                chat.tool_mode = Some(parse_tool_mode(
                    iter.next().ok_or("--tool-mode expects direct or code")?,
                )?);
            }
            "--subagents" => chat.subagents = true,
            "--max-subagent-depth" => {
                chat.max_subagent_depth = Some(
                    iter.next()
                        .ok_or("--max-subagent-depth needs a value")?
                        .parse()
                        .map_err(|_| "--max-subagent-depth must be a number".to_owned())?,
                );
            }
            "--require-changes" => chat.require_changes = true,
            "--test-loop" => chat.test_loop = true,
            "--budget-discipline" => chat.budget_discipline = true,
            "--expect-tests" => chat.expect_tests = true,
            "--openai-oauth" => chat.openai_oauth = Some(true),
            "--no-openai-oauth" => chat.openai_oauth = Some(false),
            other if other.starts_with('-') => {
                return Err(format!("unknown flag `{other}`"));
            }
            other => {
                if chat.target.is_empty() {
                    chat.target = other.to_owned();
                } else {
                    return Err(format!("unexpected argument `{other}`"));
                }
            }
        }
    }

    let plan_mode = plan_requested(chat.plan);
    if chat.target.is_empty() && chat.resume.is_none() {
        return Err(
            "usage: keel chat <provider>/<model> | --resume last|<id> [--prompt TEXT] [--workspace DIR] [--mcp] [--hooks] [--jobs] [--web] [--sandbox | --no-sandbox] [--plan] [--cache auto|none] [--require-changes] [--test-loop] [--budget-discipline] [--expect-tests] [--yes]"
                .to_owned(),
        );
    }
    if chat.require_changes && chat.prompt.is_none() {
        return Err(
            "--require-changes needs --prompt: it checks a one-shot run for workspace changes"
                .to_owned(),
        );
    }
    if plan_mode && chat.require_changes {
        return Err(
            "--plan and --require-changes cannot be used together: plan mode is read-only"
                .to_owned(),
        );
    }

    // Resolve before any filesystem work: an invalid KEEL_CACHE or
    // KEEL_TASK_DEADLINE_MS must fail without creating a session directory or
    // printing a session id.
    let requested_cache = match chat.cache.clone() {
        Some(cache) => Some(cache),
        None => cache_from_env()?,
    };
    let requested_tool_mode = match chat.tool_mode {
        Some(mode) => Some(mode),
        None => tool_mode_from_env()?,
    };
    let task_deadline = task_deadline_from_env()?;
    let mut budget = budget_config_from_args(&chat)?;
    if plan_mode {
        budget.premature_finish = false;
        budget.reserve_turns = 0;
    }
    let max_subagent_depth = match chat.max_subagent_depth {
        Some(depth) => Some(depth),
        None => max_subagent_depth_from_env()?,
    };
    let subagents_enabled = subagents_requested(chat.subagents);

    let catalog = load_catalog();
    let workspace = Workspace::open(&chat.workspace)
        .map_err(|error| error.to_string())?
        .with_observed_diffs();
    let workspace_root = workspace.root().to_path_buf();
    let mut registry = builtin::registry();
    let jobs_requested = jobs_requested(chat.jobs);
    #[cfg(unix)]
    if jobs_requested {
        registry.register(keel_tools::builtin::jobs::JobsTool::new());
    }
    #[cfg(not(unix))]
    if jobs_requested {
        return Err(
            "--jobs is only supported on Unix; the one-shot `bash` tool is still available"
                .to_owned(),
        );
    }
    if web_requested(chat.web) {
        register_web_tools(&mut registry);
    }
    let mcp_requested = mcp_requested(chat.mcp);
    let skills = SkillCatalog::discover(workspace.root());
    skills.register(&mut registry);
    let hooks = load_hooks(workspace.root(), hooks_requested(chat.hooks));
    add_mcp_tools(&mut registry, workspace.root(), mcp_requested).await;
    let tools: Arc<ToolRegistry> = Arc::new(registry);

    let indicator = Indicator::new(mcp_requested);
    let grants = ReadGrants::default();
    let permissions = if chat.yes {
        PermissionGate::AllowAll
    } else {
        let (gate, receiver) = PermissionGate::ask();
        spawn_permission_prompter(receiver, indicator.clone(), grants.clone());
        gate
    };

    let data = keel_core::store::data_dir().ok_or("no data directory; set KEEL_DATA_DIR")?;
    let directory = keel_core::store::project_dir(&data, &chat.workspace);

    let resumed = match &chat.resume {
        Some(selector) => Some(find_session(&directory, selector)?),
        None => None,
    };
    if let Some(meta) = &resumed {
        if !chat.target.is_empty() {
            let (provider, model) = resolve(&catalog, &chat.target)?;
            let asked = format!("{}/{}", provider.id, model.id);
            let stored = format!("{}/{}", meta.provider, meta.model);
            if asked != stored {
                eprintln!("keel: warning: the session runs {stored}; keeping it over {asked}");
            }
        }
    }
    let target = match &resumed {
        Some(meta) => format!("{}/{}", meta.provider, meta.model),
        None => chat.target.clone(),
    };
    if target.is_empty() {
        return Err("a session needs a provider/model to run against".to_owned());
    }

    let (provider, model) = resolve(&catalog, &target)?;
    let store = match CredentialStore::discover() {
        Ok(store) => Some(store),
        Err(error) => {
            eprintln!("keel: warning: {error}; using environment variables only");
            None
        }
    };
    let route = resolve_cli_route(provider, model, store.as_ref(), chat.openai_oauth)?;
    let client = match store {
        Some(store) => Client::with_resolver(Arc::new(StoreResolver::new(store))),
        None => Client::new(),
    }
    .map_err(|error| error.to_string())?;

    let hook_source = if resumed.is_some() {
        "resume"
    } else {
        "startup"
    };
    let tool_mode = match requested_tool_mode {
        Some(mode) => mode,
        None => match &resumed {
            Some(meta) => meta.tool_mode.unwrap_or(ToolMode::Direct),
            None => ToolMode::CodeV1,
        },
    };
    let (mut session, log, session_id) = match resumed {
        Some(meta) => {
            let session_id = meta.id.clone();
            let (log, meta, messages, working_memory) =
                keel_core::store::SessionLog::open_with_state(&directory, &meta.id)
                    .map_err(|error| error.to_string())?;
            let log = Arc::new(log);
            let mut session = Session::new(route, client).with_sink(log.clone());
            session.history = messages;
            if let Some(memory) = working_memory {
                session.restore_working_memory(memory);
            }
            session.restore_script_facts(log.pending_script_facts().clone());
            // Resume starts from the recorded prompt, not from the default, so
            // the default is never prepended twice. `Session::new` already set
            // the default; the stored header wins, including `None` for a
            // session recorded before the default existed.
            session.system = meta.system.clone();
            // Request-shaping config is recorded in version-2 headers so a
            // resumed compacted session sends the same request. Command-line
            // flags still win and are applied below.
            session.max_output_tokens = meta.max_output_tokens;
            session.temperature = meta.temperature;
            // Restore the recorded policy first; an explicit flag or env value
            // overrides it below for this run without rewriting the header.
            session = session.with_cache(meta.cache.clone().unwrap_or_default());
            if let Some(system) = &chat.system {
                session = session.with_system(system.clone());
            }
            eprintln!(
                "keel: resumed {} with {} messages ({})",
                meta.id,
                session.history.len(),
                log.path().display()
            );
            (session, log, session_id)
        }
        None => {
            let cache = requested_cache.clone().unwrap_or_default();
            let mut session = Session::new(route, client).with_cache(cache);
            if !instructions_disabled(chat.no_instructions) {
                let instructions = ProjectInstructions::discover(&workspace_root);
                for warning in instructions.warnings() {
                    eprintln!("keel: warning: {warning}");
                }
                if !instructions.is_empty() {
                    let names: Vec<String> = instructions
                        .files()
                        .iter()
                        .map(|file| {
                            file.path
                                .file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_else(|| file.path.display().to_string())
                        })
                        .collect();
                    eprintln!(
                        "keel: loaded {} instruction file(s) ({})",
                        instructions.len(),
                        names.join(", ")
                    );
                    session = session.with_project_instructions(&instructions);
                }
            }
            if let Some(system) = &chat.system {
                session = session.with_system(system.clone());
            }
            if let Some(max_tokens) = chat.max_tokens {
                session = session.with_max_output_tokens(max_tokens);
            }
            if let Some(temperature) = chat.temperature {
                session = session.with_temperature(temperature);
            }
            let meta = keel_core::store::SessionMeta::new(
                keel_core::store::new_id(),
                session.route.provider.as_str(),
                session.route.model.as_str(),
                &session.route.protocol_id().to_string(),
            )
            .workspace(
                chat.workspace
                    .canonicalize()
                    .unwrap_or_else(|_| chat.workspace.clone())
                    .display()
                    .to_string(),
            )
            // Header text is the effective prompt exactly as this session
            // sends it, not just the text supplied with `--system`.
            .system(session.system.clone())
            .max_output_tokens(session.max_output_tokens)
            .temperature(session.temperature)
            .cache(Some(session.cache.clone()))
            .tool_mode(tool_mode);
            let log = Arc::new(
                keel_core::store::SessionLog::create(&directory, &meta)
                    .map_err(|error| error.to_string())?,
            );
            let session_id = meta.id.clone();
            eprintln!(
                "keel: session {} (resume with `keel chat --resume {}`)",
                meta.id, meta.id
            );
            (session.with_sink(log.clone()), log, session_id)
        }
    };

    if let Some(cache) = requested_cache {
        session = session.with_cache(cache);
    }
    if let Some(max_tokens) = chat.max_tokens {
        session = session.with_max_output_tokens(max_tokens);
    }
    if let Some(temperature) = chat.temperature {
        session = session.with_temperature(temperature);
    }
    if session.route.context_window == 0 {
        eprintln!("keel: compaction disabled: this route has no catalog context window");
    }
    session.retry.max_attempts = chat.max_attempts;
    let retry = RetryPolicy {
        max_attempts: chat.max_attempts,
        ..RetryPolicy::default()
    };

    let sandbox_enabled = sandbox_requested(chat.sandbox);
    if sandbox_enabled
        && !plan_mode
        && let Some(warning) = keel_tools::sandbox_startup_warning()
    {
        eprintln!("keel: warning: {warning}");
    }

    let mut harness = Harness::new(session, tools, workspace)
        .with_permissions(permissions)
        .with_retry(retry)
        .with_max_turns(chat.max_turns)
        .with_deadline(task_deadline)
        .with_budget(budget)
        .with_session_state(log.clone())
        .with_skills(skills)
        .with_hooks(hooks)
        .with_hook_context(session_id.clone(), hook_source)
        .with_sandbox(sandbox_enabled)
        .with_plan_mode(plan_mode)
        .with_tool_mode(tool_mode);
    if subagents_enabled {
        let subagent_catalog = SubagentCatalog::discover(&workspace_root);
        for warning in subagent_catalog.warnings() {
            eprintln!("keel: warning: {warning}");
        }
        let mut config = SubagentConfig::new(subagent_catalog)
            .with_model_catalog(Arc::new(catalog.clone()))
            .with_log_dir(log.subagent_dir())
            .with_worktree_dir(data.join("worktrees").join(&session_id));
        if let Some(depth) = max_subagent_depth {
            config = config.with_max_depth(depth);
        }
        harness = harness.with_subagents(config);
    }
    if chat.test_loop {
        harness = harness.with_test_loop();
    }

    if let Some(prompt) = chat.prompt {
        let baseline = chat
            .require_changes
            .then(|| workspace_state(&workspace_root))
            .transpose()?;
        let result = run_turn(&mut harness, &prompt, &indicator).await;
        report_log_failure(&log);
        let stop = result?;
        if chat.test_loop {
            print_test_status(&harness);
        }
        if stop == RunStop::Cancelled {
            return Err("interrupted".to_owned());
        }
        if let Some(before) = baseline {
            match stop {
                RunStop::Failed => {
                    return Err(
                        "--require-changes: the turn failed before workspace changes could be checked"
                            .into(),
                    );
                }
                RunStop::Cancelled => {
                    return Err(
                        "--require-changes: the run was cancelled before workspace changes could be checked"
                            .into(),
                    );
                }
                // Preserve the dedicated exit 3 for the benchmark's
                // unchanged-workspace retry, even if the guard cut the turn.
                _ if workspace_state(&workspace_root)? == before => {
                    return Err(format!(
                        "{NO_CHANGES_MARKER}; retry once with a prompt that asks for the required edit"
                    ));
                }
                _ => {}
            }
        }
        if stop.is_harness_cut() {
            return Err(format!("turn did not complete ({})", stop.as_str()));
        }
        return Ok(());
    }

    let mut retry_allowed = false;
    loop {
        io::stdout()
            .write_all(b"> ")
            .and_then(|()| io::stdout().flush())
            .map_err(|source| {
                OutputWriteError {
                    stream: "stdout",
                    source,
                }
                .to_string()
            })?;
        let Some(line) = read_prompt() else {
            break;
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if matches!(line, "/exit" | "exit" | "quit") {
            break;
        }
        if let Some(next) = parse_plan_command(line, harness.plan_mode()) {
            harness.set_plan_mode(next);
            if next {
                eprintln!("keel: plan mode on (read-only)");
            } else {
                eprintln!("keel: plan mode off");
            }
            continue;
        }
        let input = match line {
            "/status" => {
                eprintln!(
                    "Session {session_id} | {:?} | plan {} | {} messages",
                    tool_mode,
                    harness.plan_mode(),
                    harness.session().history.len()
                );
                print_test_status(&harness);
                for (id, tool) in harness.pending_effects() {
                    eprintln!("Uncertain {tool:?} {id}. Verify independently, then /resolve {id}");
                }
                continue;
            }
            "/diff" => {
                let output = std::process::Command::new("git")
                    .current_dir(&workspace_root)
                    .args([
                        "--no-pager",
                        "--no-optional-locks",
                        "-c",
                        "core.fsmonitor=false",
                        "-c",
                        "core.hooksPath=/dev/null",
                        "diff",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--stat",
                        "HEAD",
                        "--",
                        ".",
                    ])
                    .output()
                    .map_err(|e| e.to_string())?;
                for line in String::from_utf8_lossy(if output.status.success() {
                    &output.stdout
                } else {
                    &output.stderr
                })
                .lines()
                {
                    eprintln!("{}", line.escape_debug());
                }
                continue;
            }
            "/grants" => {
                for grant in grants.lock().unwrap().iter() {
                    eprintln!("{grant:?}");
                }
                continue;
            }
            "/revoke" => {
                grants.lock().unwrap().clear();
                eprintln!("Cleared session read grants.");
                continue;
            }
            _ if line.starts_with("/resolve ") => {
                if harness.resolve_effect(line[9..].trim()) {
                    eprintln!("Marked independently verified.");
                } else {
                    eprintln!("Unknown effect ID. See /status.");
                }
                continue;
            }
            "/retry" if retry_allowed => {
                "Continue the previous incomplete task. Inspect the current state before retrying. Do not repeat actions with uncertain effects."
            }
            "/retry" => {
                eprintln!("No incomplete turn to retry.");
                continue;
            }
            "/help" => {
                eprintln!(
                    "/status  /diff (tracked changes)  /retry  /paste (end with /send)  /plan  /grants  /revoke  /exit"
                );
                continue;
            }
            _ => line,
        };
        let stop = run_turn(&mut harness, input, &indicator).await?;
        if stop == RunStop::Cancelled {
            report_log_failure(&log);
            return Err("interrupted".to_owned());
        }
        retry_allowed = stop.is_harness_cut();
    }
    report_log_failure(&log);
    Ok(())
}

fn report_log_failure(log: &keel_core::SessionLog) {
    if let Some(failure) = log.failure() {
        let _ = writeln!(
            io::stderr(),
            "keel: the session log could not be written: {failure}"
        );
    }
    let _ = writeln!(io::stderr(), "keel: session log {}", log.path().display());
}

/// One stable stderr line a benchmark adapter can read. The session log
/// carries the same status as a `test_status` record.
fn print_test_status(harness: &Harness) {
    let status = harness.test_status();
    if status.runs == 0 {
        eprintln!("[tests] no visible test command was recognised");
        return;
    }
    let outcome = status
        .last_outcome
        .map(|outcome| outcome.as_str())
        .unwrap_or("unknown");
    if !status.unresolved.is_empty() {
        eprintln!("[tests] unresolved checks: {:?}", status.unresolved);
    }
    let failing = if status.failing_tests.is_empty() {
        String::new()
    } else {
        format!(
            "; failing: {}",
            status.failing_tests.join(", ").escape_debug()
        )
    };
    let shell_note = match status.shell_exit {
        Some(code) if (outcome == "failed" && code == 0) || matches!(code, 126 | 127) => {
            format!("; shell exit {code}")
        }
        _ => String::new(),
    };
    eprintln!(
        "[tests] {} visible test run(s); last {outcome}{shell_note}{failing}",
        status.runs
    );
}

/// Include dirty contents, since the same status code can describe different edits.
fn workspace_state(root: &std::path::Path) -> Result<u64, String> {
    use std::hash::{Hash, Hasher};
    use std::io::Read;
    let git = |args: &[&str]| -> Result<Vec<u8>, String> {
        let output = std::process::Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("-C")
            .arg(root)
            .args([
                "--no-pager",
                "--no-optional-locks",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.untrackedCache=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .output()
            .map_err(|err| format!("--require-changes: git: {err}"))?;
        // A newly initialized repository has no committed tree yet.
        if args.starts_with(&["rev-parse", "--verify", "--quiet"])
            && output.status.code() == Some(1)
        {
            return Ok(Vec::new());
        }
        if !output.status.success() {
            return Err(format!(
                "--require-changes: git {} failed in {}: {}",
                args[0],
                root.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(output.stdout)
    };
    let status = git(&[
        "status",
        "--porcelain=v1",
        "-z",
        "--no-renames",
        "--untracked-files=all",
        "--",
        ".",
    ])?;
    let prefix = git(&["rev-parse", "--show-prefix"])?;
    let prefix = prefix.strip_suffix(b"\n").unwrap_or(&prefix);
    let ws = Workspace::open(root).map_err(|e| e.to_string())?;
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    // Compare the committed subtree as well as uncommitted edits.
    let subtree = format!(
        "HEAD:{}",
        std::str::from_utf8(prefix)
            .map_err(|_| "--require-changes: invalid workspace prefix")?
            .trim_end_matches('/')
    );
    git(&["rev-parse", "--verify", "--quiet", &subtree])?.hash(&mut hash);
    let mut remaining = 256 * 1024 * 1024u64;
    for entry in status.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let rel_bytes = entry
            .get(3..)
            .and_then(|p| p.strip_prefix(prefix))
            .ok_or("--require-changes: invalid Git path")?;
        let is_ignored_cache = rel_bytes.split(|b| *b == b'/').any(|part| {
            std::str::from_utf8(part).is_ok_and(|name| {
                matches!(
                    name,
                    "__pycache__"
                        | ".pytest_cache"
                        | ".mypy_cache"
                        | ".ruff_cache"
                        | ".hypothesis"
                        | "htmlcov"
                        | "build"
                        | "dist"
                        | ".next"
                        | ".cache"
                        | "coverage"
                        | "node_modules"
                        | "target"
                        | ".venv"
                        | ".DS_Store"
                        | ".coverage"
                ) || name.ends_with(".egg-info")
                    || name.ends_with(".pyc")
                    || name.ends_with(".pyo")
                    || name.ends_with("-wal")
                    || name.ends_with("-shm")
            })
        });
        if is_ignored_cache && entry.starts_with(b"??") {
            continue;
        }
        entry.hash(&mut hash);
        #[cfg(unix)]
        let full_path = {
            use std::os::unix::ffi::OsStrExt;
            root.join(std::ffi::OsStr::from_bytes(rel_bytes))
        };
        #[cfg(not(unix))]
        let full_path = root.join(
            std::str::from_utf8(rel_bytes).map_err(|_| "--require-changes: invalid Git path")?,
        );
        match full_path.symlink_metadata() {
            Ok(meta) if meta.is_symlink() => std::fs::read_link(&full_path)
                .map_err(|e| e.to_string())?
                .hash(&mut hash),
            Ok(meta) if meta.is_file() => {
                let mut file = if let Some(path) = std::str::from_utf8(rel_bytes).ok() {
                    ws.open_existing(path).map_err(|e| e.to_string())?
                } else {
                    std::fs::File::open(&full_path).map_err(|e| e.to_string())?
                };
                let mut buf = [0; 16384];
                loop {
                    let n = file.read(&mut buf).map_err(|e| e.to_string())?;
                    if n == 0 {
                        break;
                    }
                    remaining = remaining
                        .checked_sub(n as u64)
                        .ok_or("--require-changes: dirty files exceed 256 MiB scan limit")?;
                    hash.write(&buf[..n]);
                }
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.to_string()),
            _ => {}
        }
    }
    Ok(hash.finish())
}

fn find_session(
    directory: &std::path::Path,
    selector: &str,
) -> Result<keel_core::SessionMeta, String> {
    let sessions = keel_core::store::list(directory).map_err(|error| error.to_string())?;
    if selector == "last" {
        return sessions
            .into_iter()
            .next_back()
            .map(|summary| summary.meta)
            .ok_or_else(|| format!("no sessions in {}", directory.display()));
    }
    sessions
        .into_iter()
        .find(|summary| summary.meta.id == selector)
        .map(|summary| summary.meta)
        .ok_or_else(|| {
            format!(
                "no session `{selector}` in {}; run `keel sessions`",
                directory.display()
            )
        })
}

fn sessions(args: &[String]) -> Result<(), String> {
    let mut workspace = PathBuf::from(".");
    let mut show: Option<String> = None;
    let mut iter = args.iter();

    while let Some(argument) = iter.next() {
        match argument.as_str() {
            "--project" | "-C" => {
                workspace = PathBuf::from(iter.next().ok_or("--project needs a value")?);
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown flag `{other}`"));
            }
            other if show.is_none() => show = Some(other.to_owned()),
            other => return Err(format!("unexpected argument `{other}`")),
        }
    }

    let data = keel_core::store::data_dir().ok_or("no data directory; set KEEL_DATA_DIR")?;
    let directory = keel_core::store::project_dir(&data, &workspace);
    match show {
        Some(id) => show_session(&directory, &id),
        None => list_sessions(&directory),
    }
}

fn list_sessions(directory: &std::path::Path) -> Result<(), String> {
    let sessions = keel_core::store::list(directory).map_err(|error| error.to_string())?;
    if sessions.is_empty() {
        println!("no sessions in {}", directory.display());
        return Ok(());
    }
    println!(
        "{:<20} {:<20} {:<26} {:>8}  WORKSPACE",
        "ID", "CREATED", "MODEL", "MESSAGES"
    );
    for summary in sessions {
        println!(
            "{:<20} {:<20} {:<26} {:>8}  {}",
            summary.meta.id,
            keel_core::store::timestamp(summary.meta.created_at),
            format!("{}/{}", summary.meta.provider, summary.meta.model),
            summary.messages,
            summary.meta.workspace.as_deref().unwrap_or("")
        );
    }
    Ok(())
}

fn show_session(directory: &std::path::Path, id: &str) -> Result<(), String> {
    let (meta, messages) = keel_core::store::read(&keel_core::store::path_for(directory, id))
        .map_err(|error| error.to_string())?;
    println!(
        "session   {}  {}",
        meta.id,
        keel_core::store::timestamp(meta.created_at)
    );
    println!(
        "model     {}/{} via {}",
        meta.provider, meta.model, meta.protocol
    );
    if let Some(workspace) = &meta.workspace {
        println!("workspace {workspace}");
    }
    if let Some(system) = &meta.system {
        println!("system    {}", one_line(system, 120));
    }
    for (index, message) in messages.iter().enumerate() {
        let results = message.tool_results().count();
        let mut marks = String::new();
        if message.has_tool_calls() {
            marks.push_str("[calls] ");
        }
        if results > 0 {
            marks.push_str(&format!("[{results} results] "));
        }
        println!(
            "{:>3} {:<9} {}{}",
            index + 1,
            role_label(&message.role),
            marks,
            one_line(&message.text(), 160)
        );
    }
    Ok(())
}

fn role_label(role: &Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::System => "system",
    }
}

fn one_line(text: &str, limit: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= limit {
        return flat;
    }
    let mut short: String = flat.chars().take(limit).collect();
    short.push('…');
    short
}

#[derive(Debug)]
struct OutputWriteError {
    stream: &'static str,
    source: io::Error,
}

impl std::fmt::Display for OutputWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "failed printing to {}: {}", self.stream, self.source)
    }
}

impl std::error::Error for OutputWriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn check_output_write(
    error: &mut Option<OutputWriteError>,
    stream: &'static str,
    result: io::Result<()>,
    on_error: impl FnOnce(),
) -> bool {
    match result {
        Ok(()) => true,
        Err(source) => {
            if error.is_none() {
                *error = Some(OutputWriteError { stream, source });
            }
            on_error();
            false
        }
    }
}

async fn run_turn(
    harness: &mut Harness,
    input: &str,
    indicator: &Indicator,
) -> Result<RunStop, String> {
    let cancel = harness.cancellation_token();
    let defer_answer = harness.test_loop_enabled();
    let compact_activity = io::stderr().is_terminal() && !env_flag("KEEL_VERBOSE");
    let mut write_error: Option<OutputWriteError> = None;
    let mut wrote_text = false;
    let mut deferred_turn_text = String::new();
    let mut last_deferred_text = String::new();
    let interrupt = cancel.clone();
    indicator.begin_turn(move || interrupt.cancel());

    let result = harness
        .run(input, |event| {
            if write_error.is_some() {
                return;
            }
            match event {
                RunEvent::Model(LlmEvent::Start { .. }) => {
                    deferred_turn_text.clear();
                    // A retry opens a new request after the backoff; stop reading
                    // as "retrying" once the attempt is actually in flight.
                    indicator.model_started();
                }
                RunEvent::Model(LlmEvent::TextDelta { delta, .. }) => {
                    if defer_answer {
                        deferred_turn_text.push_str(delta);
                        return;
                    }
                    if check_output_write(&mut write_error, "stdout", indicator.text(delta), || {
                        cancel.cancel();
                    }) {
                        wrote_text = true;
                    }
                }
                RunEvent::TurnFinished { .. } => {
                    if defer_answer && !deferred_turn_text.trim().is_empty() {
                        last_deferred_text = std::mem::take(&mut deferred_turn_text);
                    }
                }
                RunEvent::Model(LlmEvent::Warning(message)) => {
                    check_output_write(
                        &mut write_error,
                        "stderr",
                        indicator.stderr_line(format_args!("warning: {message}")),
                        || cancel.cancel(),
                    );
                }
                RunEvent::Model(LlmEvent::Error(error)) => {
                    check_output_write(
                        &mut write_error,
                        "stderr",
                        indicator.stderr_line(format_args!("error: {error}")),
                        || cancel.cancel(),
                    );
                }
                RunEvent::Retrying {
                    attempt,
                    after,
                    error,
                } => {
                    if wrote_text {
                        wrote_text = false;
                        if !check_output_write(
                            &mut write_error,
                            "stdout",
                            indicator.end_text_line(),
                            || cancel.cancel(),
                        ) {
                            return;
                        }
                    }
                    if check_output_write(
                        &mut write_error,
                        "stderr",
                        indicator.stderr_line(format_args!(
                            "[retry] attempt {attempt} failed ({error}); retrying in {:.1}s",
                            after.as_secs_f64()
                        )),
                        || cancel.cancel(),
                    ) {
                        indicator.set_phase(Phase::Retry { attempt });
                    }
                }
                RunEvent::ToolStarted { name, summary, .. } => {
                    if wrote_text {
                        wrote_text = false;
                        if !check_output_write(
                            &mut write_error,
                            "stdout",
                            indicator.end_text_line(),
                            || cancel.cancel(),
                        ) {
                            return;
                        }
                    }
                    let summary = summary.strip_prefix("bash: ").unwrap_or(summary);
                    if check_output_write(
                        &mut write_error,
                        "stderr",
                        indicator.stderr_line(format_args!("[tool] {name}: {}",summary.escape_debug())),
                        || cancel.cancel(),
                    ) {
                        indicator.tool_started(name);
                    }
                }
                RunEvent::ToolFinished {
                    name,
                    is_error,
                    preview, effect_unknown, duration_ms, observed_file_change, summarizes_children,
                    ..
                } => {
                    if compact_activity && !is_error && !effect_unknown && (summarizes_children || preview=="result retained inside script") {
                        indicator.tool_finished(name);
                        return;
                    }
                    if effect_unknown {eprintln!("Effect unknown. Verify before retrying. See /status.");}
                    let elapsed = duration_ms.map(|ms|format!(" ({ms}ms)")).unwrap_or_default();
                    let change = observed_file_change.map(|file|format!(" | changed {:?}",file.path)).unwrap_or_default();
                    let label = if is_error { "error" } else { "ok" };
                    if check_output_write(
                        &mut write_error,
                        "stderr",
                        indicator.stderr_line(format_args!(
                            "[{name} {label}] {}{change}{elapsed}",
                            preview.replace('\n', " ").escape_debug()
                        )),
                        || cancel.cancel(),
                    ) {
                        indicator.tool_finished(name);
                    }
                }
                RunEvent::Compacted {
                    reason,
                    before_messages,
                    after_messages,
                    kept_user_messages,
                    estimated_tokens_before,
                    estimated_tokens_after,
                    memory,
                    ..
                } => {
                    if check_output_write(
                        &mut write_error,
                        "stderr",
                        indicator.stderr_line(format_args!(
                            "[compact] {}: {} -> {} messages ({} kept user), ~{} -> ~{} tokens | \
                             memory {} B~{} tok, {} files, {} commands, {} compactions",
                            reason.as_str(),
                            before_messages,
                            after_messages,
                            kept_user_messages,
                            estimated_tokens_before,
                            estimated_tokens_after,
                            memory.memory_bytes,
                            memory.memory_tokens,
                            memory.files_remembered,
                            memory.commands_remembered,
                            memory.compactions_so_far
                        )),
                        || cancel.cancel(),
                    ) {
                        indicator.set_phase(Phase::Waiting);
                    }
                }
                RunEvent::VerifyRequested {
                    tests_run,
                    last_failed,
                    failing_tests,
                } => {
                    if wrote_text {
                        wrote_text = false;
                        if !check_output_write(
                            &mut write_error,
                            "stdout",
                            indicator.end_text_line(),
                            || cancel.cancel(),
                        ) {
                            return;
                        }
                    }
                    let detail = if !tests_run {
                        "no current conclusive test result".to_owned()
                    } else if last_failed && failing_tests == 0 {
                        "visible tests ran; the last run failed without a parsed failure list"
                            .to_owned()
                    } else {
                        format!("visible tests ran; {failing_tests} failing test(s)")
                    };
                    if check_output_write(
                        &mut write_error,
                        "stderr",
                        indicator.stderr_line(format_args!(
                            "[verify] asking for the final summary ({detail})"
                        )),
                        || cancel.cancel(),
                    ) {
                        indicator.set_phase(Phase::Waiting);
                    }
                }
                RunEvent::Subagent(subagent_event) => match subagent_event {
                    SubagentEvent::Rejected { id, description, reason, .. } => {
                        check_output_write(
                            &mut write_error,
                            "stderr",
                            indicator.stderr_line(format_args!("[subagent:{id}] rejected before start ({description}): {reason}")),
                            || cancel.cancel(),
                        );
                    }
                    SubagentEvent::Started {
                        id,
                        agent,
                        description,
                        model,
                        resumed,
                        worktree,
                        ..
                    } => {
                        if wrote_text {
                            wrote_text = false;
                            if !check_output_write(
                                &mut write_error,
                                "stdout",
                                indicator.end_text_line(),
                                || cancel.cancel(),
                            ) {
                                return;
                            }
                        }
                        let verb = if *resumed { "resumed" } else { "started" };
                        let wt = worktree
                            .as_ref()
                            .map(|path| format!(" [worktree {}]", path.display()))
                            .unwrap_or_default();
                        if check_output_write(
                            &mut write_error,
                            "stderr",
                            indicator.stderr_line(format_args!(
                                "[subagent:{id}/{agent}] {verb} ({model}): {description}{wt}"
                            )),
                            || cancel.cancel(),
                        ) {
                            indicator.subagent_started(id, agent);
                        }
                    }
                    SubagentEvent::ToolStarted {
                        id,
                        agent,
                        tool,
                        summary,
                        ..
                    } => {
                        check_output_write(
                            &mut write_error,
                            "stderr",
                            indicator.stderr_line(format_args!(
                                "  [subagent:{id}/{agent}] tool {tool}: {summary}"
                            )),
                            || cancel.cancel(),
                        );
                    }
                    SubagentEvent::Finished {
                        id,
                        agent,
                        stop,
                        turns,
                        usage,
                        duration_ms,
                        ..
                    } => {
                        if check_output_write(
                            &mut write_error,
                            "stderr",
                            indicator.stderr_line(format_args!(
                                "[subagent:{id}/{agent}] finished ({}, {turns} turns, in {} out {}, {duration_ms}ms)",
                                stop.as_str(),
                                usage.input_tokens,
                                usage.output_tokens
                            )),
                            || cancel.cancel(),
                        ) {
                            indicator.subagent_finished(id);
                        }
                    }
                    SubagentEvent::TextDelta { .. }
                    | SubagentEvent::ReasoningDelta { .. }
                    | SubagentEvent::ToolFinished { .. }
                    | SubagentEvent::TurnFinished { .. } => {}
                },
                _ => {}
            }
        })
        .await;
    if let Some(error) = write_error {
        indicator.finish();
        return Err(error.to_string());
    }
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error) => {
            // A failed run returns no outcome, but a summary request may
            // already have been paid for. The harness leaves that usage on
            // the session; print it before the error so it is not lost at
            // exit.
            let side_usage = harness.session_mut().take_compaction_usage();
            if !side_usage.is_zero() {
                let _ = indicator.stderr_line(format_args!(
                    "[compact] summary usage paid before the run failed: in {} out {}",
                    side_usage.input_tokens, side_usage.output_tokens
                ));
            }
            let subagent_side = harness.take_subagent_usage();
            if !subagent_side.is_zero() {
                let _ = indicator.stderr_line(format_args!(
                    "[subagent] usage paid before the run failed: in {} out {}",
                    subagent_side.input_tokens, subagent_side.output_tokens
                ));
            }
            indicator.finish();
            return Err(error.to_string());
        }
    };

    if defer_answer {
        let last_text = outcome.last.as_ref().map(Message::text).unwrap_or_default();
        let fallback = if !last_text.is_empty() {
            last_text.as_str()
        } else if outcome.stop != RunStop::EndTurn && !last_deferred_text.is_empty() {
            last_deferred_text.as_str()
        } else {
            ""
        };
        if !fallback.is_empty() {
            indicator.text(fallback).map_err(|e| e.to_string())?;
            wrote_text = true;
        }
    }
    let finish_write = |stream: &'static str, write_result: io::Result<()>| -> Result<(), String> {
        write_result.map_err(|source| {
            indicator.finish();
            OutputWriteError { stream, source }.to_string()
        })
    };

    if wrote_text {
        finish_write("stdout", indicator.end_text_line())?;
    }

    let usage = outcome.usage;
    let compaction_usage = outcome.compaction_usage;
    let subagent_usage = outcome.subagent_usage;
    let mut summary_line = format!(
        "[{}] turns {} in {} out {} cache read {} write {}",
        stop_label(outcome.stop),
        outcome.turns,
        usage.input_tokens,
        usage.output_tokens,
        usage.cache_read_tokens,
        usage.cache_write_tokens
    );
    if !compaction_usage.is_zero() {
        summary_line.push_str(&format!(
            " | compact in {} out {}",
            compaction_usage.input_tokens, compaction_usage.output_tokens
        ));
    }
    if !subagent_usage.is_zero() {
        summary_line.push_str(&format!(
            " | subagents in {} out {}",
            subagent_usage.input_tokens, subagent_usage.output_tokens
        ));
    }
    finish_write(
        "stdout",
        indicator.stdout_line(format_args!("{summary_line}")),
    )?;

    if harness.budget_config().is_enabled() {
        let progress = &outcome.progress;
        finish_write(
            "stdout",
            indicator.stdout_line(format_args!(
                "[budget] mutations={} workspace_changes={} test_runs={} test_improvements={} \
                 new_information={} idle_turns={} repeated_calls={} soft_budget_prompts={} verify_prompts={} phase={} exploring_turns={} \
                 implementing_turns={}",
                progress.run.mutations,
                progress.run.workspace_changes,
                progress.run.test_runs,
                progress.run.test_improvements,
                progress.run.new_information,
                progress.idle_turns,
                progress.repeated_calls,
                progress.soft_budget_prompts,
                progress.verify_prompts,
                progress.phase.as_str(),
                progress.exploring.turns,
                progress.implementing.turns
            )),
        )?;
    }
    if let Some(detail) = &outcome.stop_detail {
        finish_write(
            "stdout",
            indicator.stdout_line(format_args!("[stop] {}: {detail}", outcome.stop.as_str())),
        )?;
    }

    if let Some(message) = &outcome.last {
        if let Some(error) = &message.error {
            finish_write(
                "stderr",
                indicator.stderr_line(format_args!("turn failed: {error}")),
            )?;
        }
    }
    indicator.finish();
    Ok(outcome.stop)
}

type ReadGrants = Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>;

fn spawn_permission_prompter(
    mut receiver: tokio::sync::mpsc::Receiver<PermissionRequest>,
    indicator: Indicator,
    grants: ReadGrants,
) {
    // An interrupted terminal read must not keep Tokio shutdown waiting.
    std::thread::spawn(move || {
        while let Some(request) = receiver.blocking_recv() {
            if request.responder.is_closed() {
                continue;
            }
            let grant = (request.tool == "read")
                .then(|| format!("{} {}", request.summary, request.arguments));
            if grant
                .as_ref()
                .is_some_and(|key| grants.lock().unwrap().contains(key))
            {
                request.respond(PermissionDecision::Allow);
                continue;
            }
            indicator.suspend();
            eprintln!();
            eprintln!(
                "[permission] {}: {}",
                request.tool.escape_debug(),
                request.summary.escape_debug()
            );
            if let Some(command) = request.arguments.get("command").and_then(|v| v.as_str()) {
                for (i, line) in command.split('\n').enumerate() {
                    eprintln!("  {:>3} | {}", i + 1, line.escape_debug());
                }
            }
            if !io::stdin().is_terminal() {
                eprintln!("keel: approval requires an interactive terminal. Denying this action.");
                indicator.resume();
                request.respond(PermissionDecision::deny("no interactive terminal"));
                continue;
            }
            let answer = {
                if grant.is_some() {
                    eprintln!("Type session to allow this exact read for the session.");
                }
                eprint!("allow? [y/N] ");
                let _ = io::stderr().flush();
                let mut line = String::new();
                io::stdin()
                    .read_line(&mut line)
                    .map(|_| line)
                    .unwrap_or_default()
            };
            indicator.resume();
            if let Some(key) = grant
                && answer.trim() == "session"
                && !request.responder.is_closed()
            {
                grants.lock().unwrap().insert(key);
                request.respond(PermissionDecision::Allow);
                continue;
            }

            let decision = if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                PermissionDecision::Allow
            } else {
                PermissionDecision::deny("denied by user")
            };
            request.respond(decision);
        }
    });
}

fn parse_plan_command(line: &str, current: bool) -> Option<bool> {
    match line {
        "/plan" => Some(!current),
        "/plan on" => Some(true),
        "/plan off" => Some(false),
        _ => None,
    }
}

struct BracketedPasteGuard(bool);

impl Drop for BracketedPasteGuard {
    fn drop(&mut self) {
        if self.0 {
            print!("\x1b[?2004l");
            let _ = io::stdout().flush();
        }
    }
}

fn read_prompt() -> Option<String> {
    let tty = io::stdin().is_terminal() && io::stdout().is_terminal();
    if tty {
        print!("\x1b[?2004h");
        let _ = io::stdout().flush();
    }
    let _guard = BracketedPasteGuard(tty);
    let mut input = read_line();
    if let Some(text) = &mut input {
        if text.trim() == "/paste" {
            text.clear();
            loop {
                let Some(line) = read_line() else {
                    text.clear();
                    break;
                };
                if line.trim() == "/send" {
                    break;
                }
                text.push_str(&line);
            }
        } else if text.contains("\x1b[200~") {
            while !text.contains("\x1b[201~") {
                let Some(line) = read_line() else {
                    text.clear();
                    break;
                };
                text.push_str(&line);
            }
            *text = text.replace("\x1b[200~", "").replace("\x1b[201~", "");
        }
    }
    input
}

fn read_line() -> Option<String> {
    let mut line = String::new();
    match io::stdin().read_line(&mut line) {
        Ok(0) => None,
        Ok(_) => Some(line),
        Err(_) => None,
    }
}

fn repair(args: &[String]) -> Result<(), String> {
    let path = args
        .first()
        .ok_or("usage: keel repair <messages.json> <provider>/<model>")?;
    let target_arg = args
        .get(1)
        .ok_or("usage: keel repair <messages.json> <provider>/<model>")?;

    let catalog = load_catalog();
    let (provider, model) = resolve(&catalog, target_arg)?;
    let text = std::fs::read_to_string(path).map_err(|error| format!("read {path}: {error}"))?;
    let messages: Vec<Message> =
        serde_json::from_str(&text).map_err(|error| format!("parse {path}: {error}"))?;

    let target = ReplayTarget::new(model.protocol, provider.id.clone(), model.id.clone())
        .with_images(model.capabilities.images);
    let outcome = repair_transcript(messages, &target);

    let json =
        serde_json::to_string_pretty(&outcome.messages).map_err(|error| error.to_string())?;
    println!("{json}");
    for note in &outcome.notes {
        eprintln!("repair: {note}");
    }
    Ok(())
}

fn resolve<'a>(
    catalog: &'a Catalog,
    target: &str,
) -> Result<(&'a Provider, &'a ModelSpec), String> {
    if let Some((provider_id, model_id)) = target.split_once('/') {
        return catalog.find(provider_id, model_id).ok_or_else(|| {
            if catalog.provider(provider_id).is_some() {
                format!("provider `{provider_id}` has no model `{model_id}`")
            } else {
                format!("unknown provider `{provider_id}`")
            }
        });
    }

    let matches = catalog.find_model(target);
    match matches.len() {
        1 => Ok(matches[0]),
        0 => Err(format!(
            "unknown model `{target}`; run `keel models` to list models"
        )),
        _ => {
            let list = matches
                .iter()
                .map(|(provider, model)| format!("{}/{}", provider.id, model.id))
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!("model `{target}` is ambiguous: {list}"))
        }
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn protocol_status(protocol: ProtocolId) -> &'static str {
    match protocol {
        ProtocolId::OpenAiChat | ProtocolId::AnthropicMessages => "ready",
        ProtocolId::OpenAiResponses => "phase 2",
        ProtocolId::GoogleGenerative => "phase 3",
    }
}

fn stop_label(stop: RunStop) -> &'static str {
    stop.as_str()
}

fn print_help() {
    println!(
        "keel {} — provider seam and agent loop for an LLM harness

usage:
  keel providers
  keel models [provider]
  keel tools [--mcp] [--jobs] [--web] [--plan] [--subagents] [--workspace DIR]
  keel route <provider>/<model> [--workspace DIR] [--openai-oauth]
  keel chat <provider>/<model> [--resume last|ID]
                                  [--prompt TEXT] [--system APPEND]
                                  [--workspace DIR] [--mcp] [--hooks] [--jobs] [--web] [--subagents] [--max-subagent-depth N] [--sandbox | --no-sandbox] [--plan]
                                  [--cache auto|none] [--no-instructions]
                                  [--max-turns N] [--max-attempts N]
                                  [--require-changes] [--test-loop] [--tool-mode code|direct|hybrid]
                                  [--budget-discipline] [--expect-tests] [--openai-oauth]
                                  [--max-tokens N] [--temperature F] [--yes]
  keel sessions [--project DIR] [ID]
  keel auth set <key>
  keel auth login <provider> [--device] [--client-id ID] [--no-browser]
  keel auth remove <key>
  keel auth list
  keel repair <messages.json> <provider>/<model>
  keel version | help

chat:
  Tools run in the workspace (default: the current directory). Every tool call
  asks for permission unless --yes is passed. `search` needs the `rg` binary.
  Every session starts with keel's default system prompt, followed by any
  discovered project/user instruction files (AGENTS.md, CLAUDE.md, KEEL.md and
  *.local.md overrides under ~/.agents, ~/.claude, ~/.keel and from the git root
  down to the workspace, capped at 32 KiB total; pass --no-instructions or set
  KEEL_NO_INSTRUCTIONS=1 to skip them). --system APPEND adds your text after
  that instead of replacing it. A resumed session keeps the prompt recorded in
  its header, and --system appends to that. Skills are directories
  with a SKILL.md (name, description, body). Keel reads
  .claude/skills and .agents/skills in the workspace, then the same directories
  under your home directory. The prompt lists each skill's name and description
  only. Call the skill tool, or load the skill by name, to bring the body into
  the session. There is no skill marketplace. Workspace command hooks are off by
  default; `--hooks` or KEEL_HOOKS=1 enables hooks from .claude/settings.json
  (the hooks object) and .codex/hooks.json. PreToolUse and PostToolUse run
  around tool calls; SessionStart runs once when a run begins. A hook runs as a
  child process with your full privileges, outside the OS sandbox, so only opt
  in for a workspace you trust. A hook that exits non-zero blocks the tool, and
  the error names that hook.
  A turn that fails after output arrives is replayed up to --max-attempts times
  (default 3) when the
  failure is retryable; the failed attempt stays in the log and repair keeps it
  off the wire. A response body that goes 300 seconds without a chunk fails the
  stream with a timeout; a non-2xx error body is capped at 30 seconds and does
  not block a pre-stream retry. KEEL_STREAM_IDLE_TIMEOUT_SECS changes the
  stream bound and 0 disables it. This is not a total request deadline. Cache
  policy defaults to auto: Anthropic gets its two
  breakpoints and OpenAI gets a deterministic prompt_cache_key. Use
  --cache none (or KEEL_CACHE=none) for a strict OpenAI-compatible endpoint
  that rejects the key; compaction summaries always use no cache fields. The
  resolved policy is stored in the session header and restored on resume; a
  new flag or KEEL_CACHE value overrides it for that run. With --prompt and
  --require-changes, a run that leaves `git status --short` empty exits 3 with
  a retry hint, so a benchmark adapter can re-prompt once. A failed or
  cancelled turn is still an error, not an empty run. One-shot runs cut by a
  harness limit also exit nonzero and preserve any partial report. The guard compares Git state and dirty file contents before and after the turn.
  Interactive commands include /status, /diff, /retry, /plan, /paste (end with
  /send), /grants, /revoke and /resolve ID after independent verification.
  Piped input cannot grant permission. A session grant covers one exact read.
  --test-loop tracks visible `bash` test commands (pytest, cargo
  test, make test, and similar runners), records the latest failing test names
  and a short excerpt in the session log, and injects one pre-final message at
  the first EndTurn without a current clean result. A later edit makes earlier checks stale.
  If no visible test ran, that message asks for one. The default chat path does
  not inject it; benchmark adapters opt in.

  --budget-discipline is the benchmark budget mode: it counts observable
  progress, stops a run that is not converging, injects one soft-budget message
  when no file has changed and the turn reserve is nearly gone, and rejects a
  model EndTurn that produced no mutation or, with --expect-tests, a mutation
  and no visible test. It is off by default. The three stall thresholds are N
  consecutive no-progress turns (8), K identical tool calls (3) and M visible
  test runs without the failing set shrinking (3); the soft reserve is 5 turns.
  KEEL_STALL_* overrides each one. A stall stops the run with
  stalled_no_progress, stalled_repeated_call or stalled_test_failures_unshrunk;
  the CLI prints one [budget] counters line and one [stop] detail line.
  `--expect-tests` says the adapter discovered a test command in this
  repository; it only narrows the premature-finish check.

  Before a request would exceed the model's catalog context window, keel
  compacts the session: it asks the same model, with no tools, for a structured
  working memory and a handoff summary, then continues with the recent user
  messages plus that summary. The memory records observed write/edit paths,
  bash commands and the visible-test status, is merged rather than re-summarized
  on a later cut, is bounded by a token budget, and is restored on resume. A
  provider context-overflow error gets one compaction and one retry. One
  [compact] status line is printed on stderr, including memory counters.

sessions:
  Every run is logged as JSONL under the keel data directory, in a directory per
  project. `keel chat --resume last` continues the newest one, and a resumed
  session keeps the provider and model it was recorded with.

mcp:
  MCP is off by default. `--mcp` or KEEL_MCP=1 starts the enabled servers in
  `.keel/mcp.toml`; without it keel lists no MCP tools. A server command runs
  with your full privileges, outside the workspace sandbox, equivalent to
  `bash`, so only opt in for a workspace you trust. Keel registers tools as
  `server__tool` and gates calls like built-ins. A missing or crashing server is
  a warning and contributes no tools. MCP calls are barriers unless the server
  sets parallel_safe = true. The env allowlist is hygiene, not a security
  boundary; args are free-form, so never put secrets in them.

jobs:
  `--jobs` (or KEEL_JOBS=1) registers one Unix tool, `jobs`, a session-scoped
  background job table. It starts a command in its own process group and
  returns an id; `poll` reads new output from an absolute offset (or the
  head/tail view), `wait` blocks up to a timeout, `kill` signals the whole
  group, and dropping the session kills the remaining jobs. Output keeps
  64 KiB from the start and the newest 1 MiB, so a long build log stays
  readable without growing memory. Jobs start in the workspace root or their
  own `workdir`, not in `bash`'s remembered directory. KEEL_TASK_DEADLINE_MS
  caps each job's timeout by the run's remaining wall-clock time and stops the
  loop at the next turn boundary with the task_timeout stop reason. The tool
  is off by default and absent on Windows, where `bash` still starts every
  call in the workspace root. `--jobs` never changes the default chat toolset.

sandbox:
  On supported Unix hosts (Linux 5.13+ with Landlock or macOS with Seatbelt
  `sandbox-exec`), `keel chat` enables OS sandboxing by default for `bash` and
  `jobs` children; pass `--no-sandbox` or set `KEEL_SANDBOX=0` to disable it,
  or `--sandbox` / `KEEL_SANDBOX=1` to require it on any host. The workspace
  and a private per-command `TMPDIR` are read-write (with `.git` and `.keel`
  kept read-only, including APFS case variants on macOS; on Linux that
  carve-out needs an unprivileged user namespace, and when user namespaces are
  blocked keel emits a startup warning unless `KEEL_SANDBOX_STRICT=1` is set
  to fail closed); system toolchain paths and `/dev/urandom` are read-only;
  `/dev/null` and `/dev/zero` are read-write. Content opens outside these paths
  are denied, including host `/tmp` siblings, `/home`, and `/proc`
  (stat/metadata checks are not mediated). Provider credential env vars are
  scrubbed from confined children, and signal isolation is enforced (Seatbelt
  `same-sandbox` on macOS, Landlock ABI v6 on Linux 6.12+). Network stays open.
  A denied open fails the command and the result names the path, and the
  session continues. The keel process itself is not confined, and the file
  tools keep their `O_NOFOLLOW` opens. If an explicit `--sandbox` is requested
  where the OS sandbox is unavailable, the tool is refused and the reason is
  reported; the command does not run unsandboxed.

auth:
  A credential is resolved from the environment first, then from the credential
  store. `keel auth set <key>` reads the secret from stdin, or prompts without
  echo on a terminal; never pass it as an argument. `keel auth login grok`
  launches an OAuth 2.0 browser redirect (PKCE) flow (or `--device` for
  headless terminals) and stores auto-refreshing OAuth tokens under key `grok`.
  `keel auth list` prints keys only. The store lives at KEEL_CREDENTIALS when
  set, otherwise the platform config directory; on Unix the file is 0600 inside
  a 0700 directory. The catalog's store key is the provider id (`openai`,
  `anthropic`, ...).

environment:
  provider keys       OPENAI_API_KEY, ANTHROPIC_API_KEY, OPENCODE_API_KEY,
                      COMMANDCODE_API_KEY, XAI_API_KEY, ...
  base URL override   KEEL_<PROVIDER>_BASE_URL
  custom endpoint     KEEL_CUSTOM_BASE_URL, KEEL_CUSTOM_API_KEY
  catalog overlay     KEEL_CATALOG (default: platform config directory)
  credential store    KEEL_CREDENTIALS (default: platform config directory)
  data directory      KEEL_DATA_DIR (default: the platform data directory)
  cache policy        KEEL_CACHE=auto|none (default: auto)
  project instructions KEEL_NO_INSTRUCTIONS=1 (same as --no-instructions)
  stream idle bound   KEEL_STREAM_IDLE_TIMEOUT_SECS (default: 300; 0 disables)
  start MCP servers   KEEL_MCP=1 (same as --mcp)
  workspace hooks     KEEL_HOOKS=1 (same as --hooks)
  job table           KEEL_JOBS=1 (same as --jobs; Unix only)
  web tools           KEEL_WEB=1 (same as --web; registers web_search and web_fetch)
  web search key      TAVILY_API_KEY (or store under `tavily` via `keel auth set tavily`)
  web search proxy    KEEL_TAVILY_BASE_URL (optional Tavily-compatible proxy endpoint)
  OS sandbox          KEEL_SANDBOX=0|1 (default: on for supported Unix hosts; --sandbox / --no-sandbox)
  strict OS sandbox   KEEL_SANDBOX_STRICT=1 (Linux: fail closed if user namespaces are blocked)
  plan mode           KEEL_PLAN=1 (same as --plan; read-only tools plus read-only/no-network bash)
  tool mode           KEEL_TOOL_MODE=code|direct|hybrid (default: code for new sessions; same as --tool-mode)
  subagents           KEEL_SUBAGENTS=1 (same as --subagents; registers the `agent` delegation tool)
  subagent depth      KEEL_SUBAGENT_MAX_DEPTH (default 1, capped at 3; same as --max-subagent-depth)
  job deadline        KEEL_TASK_DEADLINE_MS (Unix jobs; caps per-job timeouts
                      and stops the loop at the next turn boundary)
  stall thresholds    KEEL_STALL_NO_PROGRESS_TURNS (default 8; 0 disables)
                      KEEL_STALL_REPEATED_CALLS (default 3; 0 disables)
                      KEEL_STALL_UNSHRUNK_TEST_RUNS (default 3; 0 disables)
                      KEEL_STALL_RESERVE_TURNS (default 5; 0 disables)
                      KEEL_STALL_PREMATURE_FINISH (0 or 1; default 1 in the preset)
                      KEEL_STALL_EXPECT_TESTS (0 or 1; set by the adapter)

The catalog is a committed models.dev snapshot plus the checked-in keel overlay,
embedded at compile time; a build never fetches models.dev. KEEL_CATALOG adds a
runtime overlay that can add or override providers and models without a rebuild.
Regenerate the snapshot with `cargo run -p keel-catalog-gen`.",
        env!("CARGO_PKG_VERSION")
    );
}

fn resolve_cli_route(
    provider: &Provider,
    model: &ModelSpec,
    store: Option<&CredentialStore>,
    explicit_openai_oauth: Option<bool>,
) -> Result<Route, String> {
    resolve_cli_route_with_env(provider, model, store, explicit_openai_oauth, |name| {
        std::env::var(name).ok()
    })
}

fn resolve_cli_route_with_env<F>(
    provider: &Provider,
    model: &ModelSpec,
    store: Option<&CredentialStore>,
    explicit_openai_oauth: Option<bool>,
    env_lookup: F,
) -> Result<Route, String>
where
    F: Fn(&str) -> Option<String>,
{
    let env_flag = match env_lookup("KEEL_OPENAI_OAUTH") {
        Some(value) => match value.trim().to_ascii_lowercase().as_str() {
            "" => None,
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            other => {
                return Err(format!("KEEL_OPENAI_OAUTH must be 0 or 1, got `{other}`"));
            }
        },
        None => None,
    };
    let use_openai_oauth = match explicit_openai_oauth.or(env_flag) {
        Some(true) => {
            if provider.id != "openai" {
                return Err("--openai-oauth requires an `openai/<model>` target".to_owned());
            }
            true
        }
        Some(false) => false,
        None => {
            let env_non_empty = |key: &str| {
                env_lookup(key)
                    .map(|value| !value.trim().is_empty())
                    .unwrap_or(false)
            };
            provider.id == "openai"
                && model.protocol == ProtocolId::OpenAiResponses
                && !env_non_empty("OPENAI_API_KEY")
                && !env_non_empty("KEEL_OPENAI_BASE_URL")
                && store.is_some_and(|s| matches!(s.get_oauth("openai"), Ok(Some(_))))
        }
    };

    if use_openai_oauth {
        build_openai_codex_route(provider, model).map_err(|error| error.to_string())
    } else {
        build_route(provider, model).map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_llm_route::{Auth, OAuthTokenSet, OPENAI_CODEX_RESPONSES_URL};

    fn luna_catalog() -> Catalog {
        Catalog::builtin()
            .with_overlay(include_str!(
                "../../keel-evals/tests/fixtures/lookup-luna.toml"
            ))
            .expect("luna overlay loads")
    }

    fn oauth_store() -> (tempfile::TempDir, CredentialStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = CredentialStore::at(dir.path().join("credentials.json"));
        store
            .set_oauth(
                "openai",
                &OAuthTokenSet {
                    access_token: "oauth-access-token".to_owned(),
                    refresh_token: Some("oauth-refresh-token".to_owned()),
                    expires_at: Some(9_999_999_999),
                    token_type: "Bearer".to_owned(),
                    client_id: None,
                    token_url: None,
                },
            )
            .unwrap();
        (dir, store)
    }

    #[test]
    fn resolve_cli_route_auto_selects_openai_oauth_for_luna_when_no_api_key() {
        let catalog = luna_catalog();
        let (_dir, store) = oauth_store();
        let (provider, luna) = catalog.find("openai", "gpt-6-luna").unwrap();

        let route =
            resolve_cli_route_with_env(provider, luna, Some(&store), None, |_| None).unwrap();
        assert_eq!(route.endpoint, OPENAI_CODEX_RESPONSES_URL);
        assert!(matches!(route.auth, Auth::OpenAiCodexBearer { .. }));

        // Explicit OPENAI_API_KEY or base URL keeps standard API route.
        let api_route = resolve_cli_route_with_env(provider, luna, Some(&store), None, |key| {
            (key == "OPENAI_API_KEY").then(|| "sk-test".to_owned())
        })
        .unwrap();
        assert!(api_route.endpoint.contains("api.openai.com"));
        assert!(matches!(api_route.auth, Auth::Bearer { .. }));

        // Explicit --no-openai-oauth disables OAuth auto-selection.
        let forced_api =
            resolve_cli_route_with_env(provider, luna, Some(&store), Some(false), |_| None)
                .unwrap();
        assert!(forced_api.endpoint.contains("api.openai.com"));
    }

    #[test]
    fn resolve_cli_route_rejects_openai_oauth_for_non_openai_or_chat_models() {
        let catalog = luna_catalog();
        let (anthropic, claude) = catalog.find("anthropic", "claude-sonnet-4-5").unwrap();
        let err =
            resolve_cli_route_with_env(anthropic, claude, None, Some(true), |_| None).unwrap_err();
        assert!(err.contains("--openai-oauth requires"), "{err}");

        let (openai, gpt41) = catalog.find("openai", "gpt-4.1").unwrap();
        let err =
            resolve_cli_route_with_env(openai, gpt41, None, Some(true), |_| None).unwrap_err();
        assert!(err.contains("OpenAI subscription OAuth"), "{err}");
    }
}
