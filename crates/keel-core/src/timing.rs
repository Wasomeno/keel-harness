//! Opt-in, payload-free boundaries for one local harness run.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use keel_llm_route::client::HttpPhase;
use keel_llm_types::LlmEvent;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimingPhase {
    NativeProbeStarted,
    ToolBatchReady,
    ToolResultsCommitted,
    CompactionStarted,
    CompactionFinished,
    RequestPreparing,
    RequestPrepared,
    HttpSend,
    HttpHeaders,
    /// Decoded nonadministrative traffic, including reasoning and tool input.
    /// This does not mean user-visible text or useful evidence.
    FirstMeaningfulEvent,
    FirstText,
    ProviderTerminal,
    RequestFinished,
    NativeTerminalQueued,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimingSample {
    /// Ordinal within this probe, not a chat or provider identifier. Transport
    /// retries can send multiple times within a standalone request scope.
    pub request: Option<u64>,
    pub elapsed: Duration,
    pub phase: TimingPhase,
}

#[derive(Clone)]
pub struct TimingProbe(Arc<Probe>);

struct Probe {
    start: Instant,
    next_request: AtomicU64,
    record: Box<dyn Fn(TimingSample) + Send + Sync>,
}

impl std::fmt::Debug for TimingProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TimingProbe").finish_non_exhaustive()
    }
}

impl TimingProbe {
    pub fn new(record: impl Fn(TimingSample) + Send + Sync + 'static) -> Self {
        Self(Arc::new(Probe {
            start: Instant::now(),
            next_request: AtomicU64::new(1),
            record: Box::new(record),
        }))
    }

    pub fn record(&self, phase: TimingPhase) {
        self.emit(None, phase);
    }

    fn emit(&self, request: Option<u64>, phase: TimingPhase) {
        (self.0.record)(TimingSample {
            request,
            elapsed: self.0.start.elapsed(),
            phase,
        });
    }

    pub(crate) fn request(&self) -> RequestTiming {
        let id = self.0.next_request.fetch_add(1, Ordering::Relaxed);
        self.emit(Some(id), TimingPhase::RequestPreparing);
        RequestTiming {
            probe: self.clone(),
            id,
            first_meaningful: false,
            first_text: false,
        }
    }

    pub(crate) fn compaction(&self) -> CompactionTiming {
        self.record(TimingPhase::CompactionStarted);
        CompactionTiming(self.clone())
    }
}

pub(crate) struct CompactionTiming(TimingProbe);

impl Drop for CompactionTiming {
    fn drop(&mut self) {
        self.0.record(TimingPhase::CompactionFinished);
    }
}

pub(crate) struct RequestTiming {
    probe: TimingProbe,
    id: u64,
    first_meaningful: bool,
    first_text: bool,
}

impl RequestTiming {
    pub(crate) fn record(&self, phase: TimingPhase) {
        self.probe.emit(Some(self.id), phase);
    }

    pub(crate) fn transport(&self, phase: HttpPhase) {
        self.record(match phase {
            HttpPhase::Send => TimingPhase::HttpSend,
            HttpPhase::Headers => TimingPhase::HttpHeaders,
        });
    }

    pub(crate) fn event(&mut self, event: &LlmEvent) {
        let text = match event {
            LlmEvent::TextDelta { delta: text, .. } | LlmEvent::TextEnd { text, .. } => {
                !text.trim().is_empty()
            }
            _ => false,
        };
        if !self.first_meaningful
            && (text
                || match event {
                    LlmEvent::ReasoningDelta { delta, .. }
                    | LlmEvent::ToolInputDelta { delta, .. } => !delta.trim().is_empty(),
                    LlmEvent::ReasoningEnd { text, signature, .. } => {
                        !text.trim().is_empty() || signature.is_some()
                    }
                    LlmEvent::RedactedReasoning { data, .. } => !data.is_empty(),
                    LlmEvent::ToolCall { .. } => true,
                    _ => false,
                })
        {
            self.first_meaningful = true;
            self.record(TimingPhase::FirstMeaningfulEvent);
        }
        if !self.first_text && text {
            self.first_text = true;
            self.record(TimingPhase::FirstText);
        }
        if matches!(event, LlmEvent::Done { .. }) {
            self.record(TimingPhase::ProviderTerminal);
        }
    }
}

impl Drop for RequestTiming {
    fn drop(&mut self) {
        // This is the local boundary on either success or failure, not an
        // assertion that an authoritative provider terminal was received.
        self.record(TimingPhase::RequestFinished);
    }
}
