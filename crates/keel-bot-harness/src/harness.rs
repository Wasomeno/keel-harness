use std::sync::Arc;

use keel_core::{Harness, ProjectInstructions, RunEvent, RunOutcome, RunStop, Session};
use keel_llm_types::{LlmError, Message, Usage};
use keel_optmem::{NapSummarizer, OptMemError, OptMemStore, WakeMissing, WakeView};
use keel_tools::Workspace;
use keel_tools::bot_memory::{self, BOT_MEMORY_TOOL_NAMES};
use tokio::sync::Notify;

use crate::nap::{NapDrainOutcome, NapEvent, NapRunner, RouteNapSummarizer, SummarizerBackend};
use crate::profile::{BotHarnessConfig, NapMode};
use crate::prompt::{
    append_system_block, build_bot_base_system_prompt, format_wake_block, format_wake_update,
    has_wake_in_system, last_wake_state,
};

/// Events emitted during a [`BotHarness::run`] execution.
#[derive(Debug)]
pub enum BotEvent<'a> {
    Harness(RunEvent<'a>),
    WakeInjected {
        total_entries: u64,
        generation: u64,
        in_system: bool,
    },
    Nap(NapEvent),
}

/// Outcome of one [`BotHarness::run`] turn sequence.
#[derive(Debug)]
pub struct BotRunOutcome {
    pub run: RunOutcome,
    /// Usage billed to `one_shot` `nap` compressions (kept separate from
    /// conversation usage so context-window compaction triggers remain exact).
    pub nap_usage: Usage,
    pub nap_drain: Option<NapDrainOutcome>,
    pub wake: WakeView,
}

impl BotRunOutcome {
    pub fn text(&self) -> String {
        self.run.text()
    }

    pub fn stop(&self) -> RunStop {
        self.run.stop
    }
}

/// Dedicated runtime harness for persistent Keel Bots backed by [`OptMemStore`].
pub struct BotHarness {
    inner: Harness,
    store: Arc<OptMemStore>,
    nap: NapRunner,
    nap_mode: NapMode,
}

impl BotHarness {
    /// Builds a `BotHarness` around an initialized or fresh [`Session`] and
    /// opens/initializes the bot's isolated OptMem store at `config.profile.memory_dir`.
    pub fn new(
        session: Session,
        workspace: Workspace,
        mut config: BotHarnessConfig,
    ) -> Result<Self, OptMemError> {
        let summarizer = {
            let route = config
                .nap_route
                .clone()
                .unwrap_or_else(|| session.route.clone());
            let client = config
                .nap_client
                .clone()
                .unwrap_or_else(|| session.client.clone());
            Some(Arc::new(SummarizerBackend::Route(Box::new(
                RouteNapSummarizer::new(route, client),
            ))))
        };
        Self::with_backend(session, workspace, &mut config, summarizer)
    }

    /// Builds a `BotHarness` with a custom [`NapSummarizer`] (primarily for tests
    /// or host-supplied summarizers).
    pub fn with_summarizer(
        session: Session,
        workspace: Workspace,
        mut config: BotHarnessConfig,
        summarizer: Arc<dyn NapSummarizer>,
    ) -> Result<Self, OptMemError> {
        Self::with_backend(
            session,
            workspace,
            &mut config,
            Some(Arc::new(SummarizerBackend::Custom(summarizer))),
        )
    }

    fn with_backend(
        mut session: Session,
        workspace: Workspace,
        config: &mut BotHarnessConfig,
        backend: Option<Arc<SummarizerBackend>>,
    ) -> Result<Self, OptMemError> {
        let store = Arc::new(OptMemStore::open_or_init(
            &config.profile.memory_dir,
            config.optmem.clone(),
        )?);
        let nap_notify = Arc::new(Notify::new());

        // Set the bot persona prompt on a fresh session while preserving resumed
        // session headers that already hold it.
        if session.history.is_empty() && !has_wake_in_system(session.system.as_deref()) {
            let workspace_instructions = config
                .include_workspace_instructions
                .then(|| ProjectInstructions::discover(workspace.root()));
            let base = build_bot_base_system_prompt(
                &config.profile,
                config.include_working_rules,
                workspace_instructions.as_ref(),
            );
            session.system = Some(base);
        }

        let mut registry = config.extra_tools.filter(|_, _| true);
        bot_memory::register(
            &mut registry,
            Arc::clone(&store),
            (config.nap_mode != NapMode::Disabled).then(|| Arc::clone(&nap_notify)),
        );
        // Ensure session.tools reflects the merged bot + host registry unless
        // the caller intentionally curated a custom list.
        session.tools = registry.specs();

        let mut harness = Harness::new(session, Arc::new(registry), workspace)
            .with_permissions(config.permissions.clone())
            .with_limits(config.limits.clone())
            .with_max_turns(config.max_turns)
            .with_retry(config.retry.clone())
            .with_cancellation(config.cancel.clone())
            .with_hooks(config.hooks.clone())
            .with_sandbox(config.sandbox)
            .with_skills(config.skills.clone());

        if let Some(subagent_cfg) = config.subagents.take() {
            let subagent_cfg =
                subagent_cfg.with_excluded_tools(BOT_MEMORY_TOOL_NAMES.iter().copied());
            harness = harness.with_subagents(subagent_cfg);
        }

        let nap = NapRunner::new(
            Arc::clone(&store),
            backend,
            config.nap_mode,
            nap_notify,
            config.cancel.child_token(),
        );

        Ok(Self {
            inner: harness,
            store,
            nap,
            nap_mode: config.nap_mode,
        })
    }

    pub fn store(&self) -> &Arc<OptMemStore> {
        &self.store
    }

    pub fn inner(&self) -> &Harness {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut Harness {
        &mut self.inner
    }

    pub fn session(&self) -> &Session {
        self.inner.session()
    }

    pub fn session_mut(&mut self) -> &mut Session {
        self.inner.session_mut()
    }

    /// Runs pre-wake catch-up `nap` merges if needed and injects the bot's
    /// bounded `wake` block into `session.system` (fresh thread) or pushes a
    /// `<bot_memory_wake_update>` user message (resumed/updated thread), doing
    /// nothing if memory is unchanged since the last wake.
    pub async fn prepare_wake(&mut self) -> Result<(WakeView, bool, bool), OptMemError> {
        self.nap.ensure_background_started().await;
        if self.nap.has_summarizer() {
            let _ = self.nap.catch_up_cover().await;
        }
        let store = Arc::clone(&self.store);
        let wake = tokio::task::spawn_blocking(move || store.wake(WakeMissing::ExpandToChildren))
            .await
            .map_err(|err| OptMemError::InvalidInput(format!("wake worker panicked: {err}")))??;

        let session = self.inner.session_mut();
        if !has_wake_in_system(session.system.as_deref()) {
            let block = format_wake_block(&wake);
            append_system_block(&mut session.system, &block);
            return Ok((wake, true, true));
        }

        let current_state = (wake.total_entries, wake.generation);
        let last_state = last_wake_state(session.system.as_deref(), &session.history);
        if last_state != Some(current_state) {
            session.push_message(Message::user(format_wake_update(&wake)));
            return Ok((wake, true, false));
        }

        Ok((wake, false, false))
    }

    /// Runs one bot DM turn sequence, automatically injecting wake context and
    /// driving async `one_shot` `nap` tree merges according to [`NapMode`].
    pub async fn run<F>(&mut self, input: &str, mut on_event: F) -> Result<BotRunOutcome, LlmError>
    where
        F: for<'a> FnMut(BotEvent<'a>),
    {
        let (wake, injected, in_system) = self.prepare_wake().await.map_err(|err| {
            LlmError::new(
                keel_llm_types::ErrorKind::InvalidRequest,
                format!("bot wake failed: {err}"),
            )
        })?;
        for ev in self.nap.drain_events().await {
            on_event(BotEvent::Nap(ev));
        }
        if injected {
            on_event(BotEvent::WakeInjected {
                total_entries: wake.total_entries,
                generation: wake.generation,
                in_system,
            });
        }

        let run = self
            .inner
            .run(input, |ev| on_event(BotEvent::Harness(ev)))
            .await?;

        let nap_drain = match self.nap_mode {
            NapMode::Background => {
                if self.store.pending_count().unwrap_or(0) > 0 {
                    self.nap.trigger_background();
                }
                None
            }
            NapMode::DrainAfterRun => Some(self.nap.drain_all().await),
            NapMode::Disabled => None,
        };

        for ev in self.nap.drain_events().await {
            on_event(BotEvent::Nap(ev));
        }
        let nap_usage = self.nap.take_usage();

        Ok(BotRunOutcome {
            run,
            nap_usage,
            nap_drain,
            wake,
        })
    }

    /// Awaits completion of all pending `nap` tree merges regardless of [`NapMode`].
    pub async fn flush_naps(&self) -> NapDrainOutcome {
        self.nap.drain_all().await
    }

    /// Drains any accumulated `nap` usage not yet returned in a [`BotRunOutcome`].
    pub fn take_nap_usage(&self) -> Usage {
        self.nap.take_usage()
    }

    /// Stops any background `nap` worker cleanly.
    pub async fn shutdown(&self) {
        self.nap.shutdown().await;
    }

    /// Drains any pending `nap` tree merges and then stops the background worker.
    /// Useful after emitting a user-facing completion event so background naps
    /// finish cleanly without blocking turn latency or leaking tasks.
    pub async fn flush_and_shutdown(self) {
        let _ = self.nap.drain_all().await;
        self.nap.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BotProfile;
    use keel_core::Session;
    use keel_llm_route::{Client, EnvResolver, Framing, Route};
    use keel_llm_types::ProtocolId;
    use keel_optmem::WakeMissing;
    use keel_testkit::{Chunk, FauxProvider, Turn};

    fn test_route(base_url: String) -> Route {
        Route {
            provider: "test".into(),
            model: "gpt-4.1".into(),
            endpoint: format!("{base_url}/chat/completions"),
            protocol: keel_llm_protocol::for_protocol(ProtocolId::OpenAiChat, Default::default())
                .unwrap()
                .into(),
            auth: keel_llm_route::Auth::None,
            framing: Framing::Sse,
            headers: Vec::new(),
            context_window: 128_000,
            max_output_tokens: 4_096,
        }
    }

    fn answer_turn(text: &str) -> Turn {
        let text_json = serde_json::to_string(text).unwrap();
        Turn::sse(vec![
            Chunk::text(format!(
                "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{text_json}}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":5}}}}\n\n"
            )),
            Chunk::text("data: [DONE]\n\n"),
        ])
    }

    fn tool_turn(call_id: &str, name: &str, args: &str) -> Turn {
        let args_json = serde_json::to_string(args).unwrap();
        Turn::sse(vec![
            Chunk::text(format!(
                "data: {{\"model\":\"gpt-4.1\",\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"{call_id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{args_json}}}}}]}},\"finish_reason\":null}}]}}\n\n"
            )),
            Chunk::text(
                "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}\n\n",
            ),
            Chunk::text("data: [DONE]\n\n"),
        ])
    }

    #[tokio::test]
    async fn bot_memory_survives_clearing_conversation_thread_and_preserves_cache_when_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let mem_dir = dir.path().join("bots/scout/memory");
        let ws_dir = dir.path().join("scratch");
        std::fs::create_dir_all(&ws_dir).unwrap();

        // Thread 1: bot notes two facts, DrainAfterRun merges block 0-1 via one_shot nap.
        let provider1 = FauxProvider::start(vec![
            tool_turn(
                "c1",
                "bot_note",
                r#"{"text":"User timezone is Asia/Jakarta (UTC+7)"}"#,
            ),
            tool_turn(
                "c2",
                "bot_note",
                r#"{"text":"Report deploys in bullet lists only"}"#,
            ),
            answer_turn("Got it, saved both preferences."),
            // One-shot nap merge for #0-1:
            answer_turn("User is in Asia/Jakarta (UTC+7); report deploys in bullet lists."),
        ])
        .await;

        let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
        let route1 = test_route(provider1.url().to_owned());
        let session1 = Session::new(route1.clone(), client.clone());
        let profile = BotProfile::new("scout", "Scout", &mem_dir)
            .with_tagline("Release watcher")
            .with_system_prompt("Be concise.")
            .with_anti_jobs(["never merge PRs automatically"]);
        let mut cfg1 = BotHarnessConfig::new(profile.clone());
        cfg1.nap_mode = NapMode::DrainAfterRun;

        let mut harness1 =
            BotHarness::new(session1, Workspace::open(&ws_dir).unwrap(), cfg1).unwrap();
        let out1 = harness1
            .run("Remember my timezone and style.", |_| {})
            .await
            .unwrap();
        assert_eq!(out1.stop(), RunStop::EndTurn);
        assert_eq!(out1.nap_drain.as_ref().unwrap().completed, 1);
        assert!(out1.nap_usage.total() > 0);

        // Same thread, unchanged memory -> second run must NOT emit a duplicate wake update!
        let reqs_before = provider1.requests().await.len();
        // Verify nap request used no tools.
        let nap_req = provider1.requests().await[reqs_before - 1].json();
        assert!(nap_req.get("tools").is_none());

        // Thread 2 (simulates clearing bot conversation thread): brand-new Session, same memory_dir.
        let provider2 = FauxProvider::start(vec![
            answer_turn("You are in UTC+7 and prefer bullet lists."),
            answer_turn("Understood."),
        ])
        .await;
        let session2 = Session::new(test_route(provider2.url().to_owned()), client);
        let mut cfg2 = BotHarnessConfig::new(profile);
        cfg2.nap_mode = NapMode::DrainAfterRun;
        let mut harness2 =
            BotHarness::new(session2, Workspace::open(&ws_dir).unwrap(), cfg2).unwrap();

        let out2 = harness2.run("What do you remember?", |_| {}).await.unwrap();
        assert_eq!(out2.stop(), RunStop::EndTurn);
        // Second turn in cleared thread with unchanged memory: no <bot_memory_wake_update>.
        let _out3 = harness2.run("Thanks!", |_| {}).await.unwrap();

        let reqs2 = provider2.requests().await;
        let sys_msg = reqs2[0].json()["messages"][0]["content"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(sys_msg.contains("You are Scout, a specialized Keel bot."));
        assert!(sys_msg.contains("never merge PRs automatically"));
        assert!(sys_msg.contains("<bot_memory_wake entries=\"2\""));
        assert!(sys_msg.contains("Asia/Jakarta"));

        // Second request must NOT inject `<bot_memory_wake_update>` since nothing changed.
        let req2_str = serde_json::to_string(&reqs2[1].json()).unwrap();
        assert!(!req2_str.contains("bot_memory_wake_update"), "{req2_str}");
        assert_eq!(
            harness2
                .store()
                .wake(WakeMissing::Fail)
                .unwrap()
                .total_entries,
            2
        );
    }

    #[tokio::test]
    async fn subagents_attached_to_bot_harness_exclude_bot_memory_tools() {
        let dir = tempfile::tempdir().unwrap();
        let mem_dir = dir.path().join("bots/helper/memory");
        let ws_dir = dir.path().join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();

        let provider = FauxProvider::start(vec![
            tool_turn("p1", "agent", r#"{"agent":"general","prompt":"check"}"#),
            answer_turn("child ok"),
            answer_turn("parent ok"),
        ])
        .await;

        let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
        let session = Session::new(test_route(provider.url().to_owned()), client);
        let mut cfg = BotHarnessConfig::new(BotProfile::new("helper", "Helper", mem_dir));
        cfg.nap_mode = NapMode::Disabled;
        cfg.extra_tools = keel_tools::builtin::registry();
        cfg.subagents = Some(keel_core::SubagentConfig::default());

        let mut harness = BotHarness::new(session, Workspace::open(&ws_dir).unwrap(), cfg).unwrap();
        let out = harness.run("delegate", |_| {}).await.unwrap();
        assert_eq!(out.stop(), RunStop::EndTurn);

        let reqs = provider.requests().await;
        let parent_tools: Vec<String> = reqs[0].json()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap().to_owned())
            .collect();
        let child_tools: Vec<String> = reqs[1].json()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap().to_owned())
            .collect();

        assert!(parent_tools.iter().any(|n| n == "bot_note"));
        for forbidden in BOT_MEMORY_TOOL_NAMES {
            assert!(
                !child_tools.iter().any(|n| n == forbidden),
                "child subagent must not see {forbidden}: {child_tools:?}"
            );
        }
    }

    #[tokio::test]
    async fn background_nap_mode_runs_merges_and_flushes_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let mem_dir = dir.path().join("bots/bg/memory");
        let ws_dir = dir.path().join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();

        let chat_provider = FauxProvider::start(vec![
            tool_turn("c1", "bot_note", r#"{"text":"Fact one"}"#),
            tool_turn("c2", "bot_note", r#"{"text":"Fact two"}"#),
            answer_turn("Noted both."),
        ])
        .await;
        let nap_provider =
            FauxProvider::start(vec![answer_turn("Summary of Fact one and Fact two.")]).await;

        let client = Client::with_resolver(Arc::new(EnvResolver)).unwrap();
        let session = Session::new(test_route(chat_provider.url().to_owned()), client);
        let mut cfg = BotHarnessConfig::new(BotProfile::new("bg", "BG", mem_dir));
        cfg.nap_mode = NapMode::Background;
        cfg.nap_route = Some(test_route(nap_provider.url().to_owned()));

        let mut harness = BotHarness::new(session, Workspace::open(&ws_dir).unwrap(), cfg).unwrap();
        let out = harness.run("save two notes", |_| {}).await.unwrap();
        assert_eq!(out.stop(), RunStop::EndTurn);

        // Flush ensures background worker finished or drains remaining cleanly.
        let drain = harness.flush_naps().await;
        assert_eq!(harness.store().pending_count().unwrap(), 0);
        assert!(drain.errors.is_empty());
        assert_eq!(
            harness.store().wake(WakeMissing::Fail).unwrap().lines.len(),
            2
        );
        harness.shutdown().await;
    }
}
