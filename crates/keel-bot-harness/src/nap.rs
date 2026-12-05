use std::sync::Arc;
use std::time::Duration;

use keel_core::Session;
use keel_llm_route::{Client, Route};
use keel_llm_types::{CachePolicy, ReasoningEffort, Usage};
use keel_optmem::{
    BlockRange, NapError, NapFuture, NapSummarizer, NapTask, OptMemError, OptMemStore,
    validate_entry_text,
};
use tokio::sync::{Mutex, Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::profile::NapMode;

const NAP_SYSTEM_PROMPT: &str = "\
You compress long-term bot memories into a single crisp summary line. \
Preserve concrete facts, user preferences, decisions, constraints, names, and durable outcomes. \
Never invent details, never emit multiple lines, and strictly respect the UTF-8 byte budget.";

const NAP_STEP_TIMEOUT: Duration = Duration::from_secs(60);

/// Lifecycle events emitted by async or catch-up OptMem `nap` compressions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NapEvent {
    Started {
        range: BlockRange,
        remaining_after: usize,
    },
    Finished {
        range: BlockRange,
        usage: Usage,
        remaining_naps: usize,
    },
    Failed {
        range: BlockRange,
        error: String,
    },
}

/// Summary outcome produced when draining pending `nap` merges.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NapDrainOutcome {
    pub completed: usize,
    pub failed: usize,
    pub usage: Usage,
    pub errors: Vec<String>,
}

/// Executes OptMem `nap` merges via a toolless `one_shot` `keel_core::Session`
/// turn (`CachePolicy::None`).
#[derive(Clone, Debug)]
pub struct RouteNapSummarizer {
    route: Route,
    client: Client,
    timeout: Duration,
}

impl RouteNapSummarizer {
    pub fn new(route: Route, client: Client) -> Self {
        Self {
            route,
            client,
            timeout: NAP_STEP_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    async fn one_shot(&self, prompt: &str) -> Result<(String, Usage), NapError> {
        let mut session = Session::new(self.route.clone(), self.client.clone())
            .with_cache(CachePolicy::None)
            .with_max_output_tokens(256);
        if self.route.protocol.compat().supports_reasoning {
            session = session.with_reasoning(ReasoningEffort::Low);
        }
        session.system = Some(NAP_SYSTEM_PROMPT.to_owned());

        let outcome = tokio::time::timeout(self.timeout, session.step(Some(prompt)))
            .await
            .map_err(|_| NapError::Failed("one-shot nap request timed out".to_owned()))?
            .map_err(|err| NapError::Failed(err.to_string()))?;
        if let Some(err) = outcome.error {
            return Err(NapError::Failed(err.to_string()));
        }
        Ok((outcome.text(), outcome.message.usage))
    }

    pub(crate) async fn summarize_with_usage(
        &self,
        task: &NapTask,
    ) -> Result<(String, Usage), NapError> {
        let mut total_usage = Usage::default();
        let prompt = task.render_prompt();
        let (raw, usage) = self.one_shot(&prompt).await?;
        total_usage += usage;

        let candidate = normalize_summary_candidate(&raw);
        if let Ok(valid) = validate_entry_text(&candidate, task.entry_chars) {
            return Ok((valid, total_usage));
        }

        // One squeeze retry if the model returned extra lines or exceeded the byte budget.
        let reason = match validate_entry_text(&candidate, task.entry_chars) {
            Ok(valid) => return Ok((valid, total_usage)),
            Err(err) => err.to_string(),
        };
        let retry_prompt = format!(
            "Your summary for {} failed validation ({reason}).\n\
             Rewrite it as ONE single line of at most {} UTF-8 bytes with no extra text:\n{}",
            task.range, task.entry_chars, candidate
        );
        let (retry_raw, retry_usage) = self.one_shot(&retry_prompt).await?;
        total_usage += retry_usage;
        let retry_candidate = normalize_summary_candidate(&retry_raw);
        let valid = validate_entry_text(&retry_candidate, task.entry_chars)
            .map_err(|err| NapError::InvalidSummary(err.to_string()))?;
        Ok((valid, total_usage))
    }
}

impl NapSummarizer for RouteNapSummarizer {
    fn summarize<'a>(&'a self, task: &'a NapTask) -> NapFuture<'a> {
        Box::pin(async move {
            let (summary, _) = self.summarize_with_usage(task).await?;
            Ok(summary)
        })
    }
}

fn normalize_summary_candidate(raw: &str) -> String {
    let trimmed = raw.trim();
    let trimmed = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed);
    trimmed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Coordinates serialized execution of pending OptMem `nap` merges.
pub(crate) enum SummarizerBackend {
    Route(Box<RouteNapSummarizer>),
    Custom(Arc<dyn NapSummarizer>),
}

impl SummarizerBackend {
    async fn run(&self, task: &NapTask) -> Result<(String, Usage), NapError> {
        match self {
            Self::Route(route) => route.summarize_with_usage(task).await,
            Self::Custom(custom) => {
                let text = custom.summarize(task).await?;
                Ok((text, Usage::default()))
            }
        }
    }
}

pub(crate) struct NapRunner {
    store: Arc<OptMemStore>,
    backend: Option<Arc<SummarizerBackend>>,
    mode: NapMode,
    notify: Arc<Notify>,
    cancel: CancellationToken,
    /// Serializes `next_nap -> summarize -> commit_nap` across background
    /// worker, pre-wake catch-up, and explicit drains.
    run_mu: Arc<Mutex<()>>,
    usage_accum: Arc<std::sync::Mutex<Usage>>,
    event_tx: mpsc::UnboundedSender<NapEvent>,
    event_rx: Mutex<mpsc::UnboundedReceiver<NapEvent>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl NapRunner {
    pub(crate) fn new(
        store: Arc<OptMemStore>,
        backend: Option<Arc<SummarizerBackend>>,
        mode: NapMode,
        notify: Arc<Notify>,
        cancel: CancellationToken,
    ) -> Self {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        Self {
            store,
            backend,
            mode,
            notify,
            cancel,
            run_mu: Arc::new(Mutex::new(())),
            usage_accum: Arc::new(std::sync::Mutex::new(Usage::default())),
            event_tx,
            event_rx: Mutex::new(event_rx),
            worker: Mutex::new(None),
        }
    }

    pub(crate) fn has_summarizer(&self) -> bool {
        self.backend.is_some() && self.mode != NapMode::Disabled
    }

    pub(crate) async fn ensure_background_started(&self) {
        if self.mode != NapMode::Background || self.backend.is_none() {
            return;
        }
        let mut guard = self.worker.lock().await;
        if guard.is_some() {
            return;
        }
        let store = Arc::clone(&self.store);
        let backend = self.backend.clone().expect("checked is_some");
        let notify = Arc::clone(&self.notify);
        let cancel = self.cancel.clone();
        let run_mu = Arc::clone(&self.run_mu);
        let usage_accum = Arc::clone(&self.usage_accum);
        let event_tx = self.event_tx.clone();

        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    () = notify.notified() => {}
                }
                if cancel.is_cancelled() {
                    break;
                }
                let _ = drain_loop(
                    &store,
                    &backend,
                    &run_mu,
                    &cancel,
                    &usage_accum,
                    Some(&event_tx),
                    false,
                )
                .await;
            }
        });
        *guard = Some(handle);
    }

    pub(crate) fn trigger_background(&self) {
        if self.mode == NapMode::Background && self.backend.is_some() {
            self.notify.notify_one();
        }
    }

    /// Compresses missing blocks required by `wake`'s current cover before a run starts.
    pub(crate) async fn catch_up_cover(&self) -> NapDrainOutcome {
        let Some(backend) = &self.backend else {
            return NapDrainOutcome::default();
        };
        if self.mode == NapMode::Disabled {
            return NapDrainOutcome::default();
        }
        drain_loop(
            &self.store,
            backend,
            &self.run_mu,
            &self.cancel,
            &self.usage_accum,
            Some(&self.event_tx),
            true,
        )
        .await
    }

    /// Drains every pending `nap` merge on disk sequentially.
    pub(crate) async fn drain_all(&self) -> NapDrainOutcome {
        let Some(backend) = &self.backend else {
            return NapDrainOutcome::default();
        };
        if self.mode == NapMode::Disabled {
            return NapDrainOutcome::default();
        }
        drain_loop(
            &self.store,
            backend,
            &self.run_mu,
            &self.cancel,
            &self.usage_accum,
            Some(&self.event_tx),
            false,
        )
        .await
    }

    pub(crate) async fn drain_events(&self) -> Vec<NapEvent> {
        let mut rx = self.event_rx.lock().await;
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }

    pub(crate) fn take_usage(&self) -> Usage {
        let mut guard = self
            .usage_accum
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *guard)
    }

    pub(crate) async fn shutdown(&self) {
        self.cancel.cancel();
        let handle = self.worker.lock().await.take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }
}

impl Drop for NapRunner {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn drain_loop(
    store: &Arc<OptMemStore>,
    backend: &SummarizerBackend,
    run_mu: &Mutex<()>,
    cancel: &CancellationToken,
    usage_accum: &std::sync::Mutex<Usage>,
    event_tx: Option<&mpsc::UnboundedSender<NapEvent>>,
    stop_when_cover_satisfied: bool,
) -> NapDrainOutcome {
    let _guard = run_mu.lock().await;
    let mut outcome = NapDrainOutcome::default();

    loop {
        if cancel.is_cancelled() {
            break;
        }
        if stop_when_cover_satisfied {
            let store_clone = Arc::clone(store);
            let needs_cover = tokio::task::spawn_blocking(move || store_clone.cover_has_missing())
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(false);
            if !needs_cover {
                break;
            }
        }

        let store_clone = Arc::clone(store);
        let task = match tokio::task::spawn_blocking(move || store_clone.next_nap()).await {
            Ok(Ok(Some(task))) => task,
            Ok(Ok(None)) => break,
            Ok(Err(err)) => {
                outcome.failed += 1;
                outcome.errors.push(err.to_string());
                break;
            }
            Err(err) => {
                outcome.failed += 1;
                outcome
                    .errors
                    .push(format!("nap task lookup panicked: {err}"));
                break;
            }
        };

        if let Some(tx) = event_tx {
            let _ = tx.send(NapEvent::Started {
                range: task.range,
                remaining_after: task.remaining_after,
            });
        }

        match backend.run(&task).await {
            Ok((summary, usage)) => {
                outcome.usage += usage;
                {
                    let mut guard = usage_accum
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    *guard += usage;
                }
                let store_commit = Arc::clone(store);
                let expected_gen = task.generation;
                let range = task.range;
                let commit = tokio::task::spawn_blocking(move || {
                    store_commit.commit_nap(expected_gen, range, &summary)
                })
                .await;
                match commit {
                    Ok(Ok(done)) => {
                        outcome.completed += 1;
                        if let Some(tx) = event_tx {
                            let _ = tx.send(NapEvent::Finished {
                                range: done.range,
                                usage,
                                remaining_naps: done.remaining_naps,
                            });
                        }
                    }
                    Ok(Err(OptMemError::StaleGeneration { .. })) => {
                        // Interleaved `bot_note` or `bot_forget` bumped generation;
                        // discard stale summary and re-evaluate `next_nap`.
                        continue;
                    }
                    Ok(Err(err)) => {
                        outcome.failed += 1;
                        let msg = err.to_string();
                        outcome.errors.push(msg.clone());
                        if let Some(tx) = event_tx {
                            let _ = tx.send(NapEvent::Failed {
                                range: task.range,
                                error: msg,
                            });
                        }
                        break;
                    }
                    Err(err) => {
                        outcome.failed += 1;
                        let msg = format!("nap commit panicked: {err}");
                        outcome.errors.push(msg.clone());
                        if let Some(tx) = event_tx {
                            let _ = tx.send(NapEvent::Failed {
                                range: task.range,
                                error: msg,
                            });
                        }
                        break;
                    }
                }
            }
            Err(err) => {
                outcome.failed += 1;
                let msg = err.to_string();
                outcome.errors.push(msg.clone());
                if let Some(tx) = event_tx {
                    let _ = tx.send(NapEvent::Failed {
                        range: task.range,
                        error: msg,
                    });
                }
                break;
            }
        }
    }

    outcome
}
