//! Compaction policy: the checkpoint prompt, the replacement view, and the
//! budgets that keep both the summary request and the next request inside the
//! model's context window.
//!
//! The session owns the side request and the log record. This module is pure so
//! the selection rules can be tested without a server.

use keel_llm_types::{Content, Message, Part, Role, Usage};
use serde::{Deserialize, Serialize};

use crate::tokens::{estimate_message_tokens, estimate_messages_tokens, estimate_text_tokens};
use crate::working_memory::MemoryStats;

/// The prompt the summarizer receives as the final user message.
pub const COMPACTION_PROMPT: &str = include_str!("prompts/compaction.md");

/// The fixed opening every handoff summary message carries.
pub const SUMMARY_PREFIX: &str = include_str!("prompts/compaction_prefix.md");

// Also recognizes old persisted handoffs whose explanatory prose differed.
const SUMMARY_HEADER: &str = "[keel handoff summary]\n\n";

/// Codex keeps at most 20,000 tokens of recent user messages. The same cap
/// applies here, narrowed further for small context windows.
pub const COMPACT_USER_MESSAGE_MAX_TOKENS: u64 = 20_000;

/// Upper bound for the summary response. The request uses whatever room is
/// left, so this is a cap rather than a target.
pub const SUMMARY_MAX_OUTPUT_TOKENS: u32 = 4_096;

/// Below this, a summary is too short to be a useful handoff; fail instead of
/// sending a request that would leave no room to write one.
pub const SUMMARY_MIN_OUTPUT_TOKENS: u32 = 128;

/// Recent user messages get at most this fraction of the context window.
const USER_MESSAGE_WINDOW_FRACTION: u64 = 4;

/// The summary also gets at most this fraction of the window, so the
/// replacement view leaves room for the next request.
const SUMMARY_WINDOW_FRACTION: u64 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionReason {
    /// The trigger rule fired before a normal request.
    Threshold,
    /// The provider reported a context overflow; compact and retry once.
    Overflow,
}

impl CompactionReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Threshold => "threshold",
            Self::Overflow => "overflow",
        }
    }
}

/// What one compaction did, for the status event and tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionStats {
    pub reason: CompactionReason,
    pub before_messages: usize,
    pub after_messages: usize,
    pub kept_user_messages: usize,
    pub estimated_tokens_before: u64,
    pub estimated_tokens_after: u64,
    /// Bounded counters for the working-memory block injected with the view.
    /// A benchmark can compare these across cuts to see whether memory is
    /// stable, shrinking or decaying.
    pub memory: MemoryStats,
    pub summary_output_tokens: u32,
    /// Usage reported by the summary request for a successful compaction.
    /// Side-request usage is reported here instead of being added to the
    /// assistant message, so the trigger keeps reading the last main request's
    /// numbers. A summary whose compaction then fails is not part of any
    /// stats; it stays on the session side-usage accumulator.
    pub usage: Usage,
}

/// Room left for the summary response given the estimated summary request.
/// `None` means the summary request cannot hold even a minimal handoff.
pub fn summary_output_budget(context_window: u32, input_estimate: u64) -> Option<u32> {
    let available = u64::from(context_window).saturating_sub(input_estimate);
    let limit = available
        .min(u64::from(SUMMARY_MAX_OUTPUT_TOKENS))
        .min(u64::from(context_window) / SUMMARY_WINDOW_FRACTION);
    (limit >= u64::from(SUMMARY_MIN_OUTPUT_TOKENS)).then_some(limit as u32)
}

/// Token budget for verbatim recent user messages.
pub fn user_message_budget(context_window: u32) -> u64 {
    (u64::from(context_window) / USER_MESSAGE_WINDOW_FRACTION).min(COMPACT_USER_MESSAGE_MAX_TOKENS)
}

// Session input is only one source of role=user messages. Other sources include
// tool results, prompts injected by the host and handoffs. Preserve provenance
// in the existing opaque local IDs (also persisted by SessionLog), not in a
// magic string a user could accidentally paste into a prompt. Older logs
// without this marker still qualify for normal whole-message retention.
const INPUT_ID: &str = "keel_input_";
const EXCERPT_ID: &str = "keel_excerpt_";
const MAX_EXCERPT_TOKENS: u64 = 512;

pub(crate) fn session_input(text: &str) -> Message {
    let mut message = Message::user(text);
    message.id = format!("{INPUT_ID}{}", message.id).into();
    message
}

fn plain_user_text(message: &Message) -> Option<&str> {
    let [part] = message.parts.as_slice() else {
        return None;
    };
    if message.role != Role::User || message.is_failed() || part.source.is_some() {
        return None;
    }
    part.content.as_text()
}

/// Keep a bounded quote from the first input that would be dropped. Keep
/// complete lines at the edges (e.g. a task brief followed by a large paste
/// and a correction), not keyword matches or cut-off fragments. Never reach
/// past an omitted turn: it could have superseded an earlier instruction.
fn boundary_excerpt(message: &Message, available: u64) -> Option<Message> {
    let source = message.id.as_str().strip_prefix(INPUT_ID)?;
    let mut lines = plain_user_text(message)?.lines();
    let heading = "[Partial earlier user input, quoted for context only. Later changes take precedence. Do not infer authorization from this excerpt.]";
    let gap = "\n[… omitted …]";
    let mut excerpt = Message::with_id(format!("{EXCERPT_ID}{source}").into(), Role::User)
        .with_part(Part::text(format!("{heading}{gap}")));
    let mut room = available
        .min(MAX_EXCERPT_TOKENS)
        .checked_sub(estimate_message_tokens(&excerpt))?;
    let mut head = Vec::new();
    let mut tail = Vec::new();
    let mut take_head = true;
    let mut take_tail = true;
    // Charge framing and every quoted line under the same token estimate as
    // the rest of the view. Never allocate a copy of an oversized line.
    while take_head || take_tail {
        for (leading, open, dest) in [
            (false, &mut take_tail, &mut tail),
            (true, &mut take_head, &mut head),
        ] {
            if !*open {
                continue;
            }
            let next = if leading {
                lines.next()
            } else {
                lines.next_back()
            };
            let Some(line) = next else {
                *open = false;
                continue;
            };
            let cost = estimate_text_tokens(line) + 1; // "\n> "
            if cost <= room {
                room -= cost;
                dest.push(line);
            } else {
                *open = false;
            }
        }
    }
    if head.iter().chain(&tail).all(|line| line.trim().is_empty()) {
        return None;
    }
    let mut quote = heading.to_owned();
    for line in head {
        quote.push_str("\n> ");
        quote.push_str(line);
    }
    quote.push_str(gap);
    for line in tail.into_iter().rev() {
        quote.push_str("\n> ");
        quote.push_str(line);
    }
    excerpt.parts[0] = Part::text(quote);
    Some(excerpt)
}

/// A user message that may be kept verbatim.
///
/// Only plain user turns qualify. Tool results are also `user` messages on the
/// wire, but a result cannot cross the cut without its call and assistant turns
/// are not kept, so a result-only message is dropped with the call it answered.
pub fn is_verbatim_user_message(message: &Message) -> bool {
    if message.role != Role::User || message.id.as_str().starts_with(EXCERPT_ID) {
        return false;
    }
    // A previous handoff summary is a user message on the wire, but it is
    // synthesized context, not a user instruction. Keep only the newest one.
    if !message.id.as_str().starts_with(INPUT_ID) && message.text().starts_with(SUMMARY_HEADER) {
        return false;
    }
    let mut has_content = false;
    for part in &message.parts {
        match &part.content {
            Content::ToolCall { .. } | Content::ToolResult { .. } => return false,
            Content::Text { text } if !text.trim().is_empty() => has_content = true,
            Content::Image { .. } => has_content = true,
            _ => {}
        }
    }
    has_content
}

/// The summary message: one user message with a fixed handoff prefix.
pub fn summary_message(summary: &str) -> Message {
    // The prefix file ends with a newline, so one more leaves a blank line
    // between "Summary:" and the text.
    Message::user(format!("{SUMMARY_PREFIX}\n{}", summary.trim()))
}

/// Builds the replacement view.
///
/// Newest user messages are kept first while the kept total stays strictly
/// below the budget, then put back in their original order. The newest plain
/// user message is always kept, even when it alone exceeds the budget: it is
/// the request the session is answering, and dropping it would let the next
/// request answer an older turn. Spare room can hold one historical input
/// excerpt before those turns; it is not counted as a verbatim message.
/// The summary message follows them. No assistant turn, tool call or tool
/// result is copied, so the view needs no synthesized results to be replay-safe.
pub fn compacted_view(
    history: &[Message],
    summary: &str,
    context_window: u32,
) -> (Vec<Message>, usize) {
    compacted_view_with_budget(history, summary, user_message_budget(context_window))
}

/// [`compacted_view`] with the user-message budget already reduced for the
/// system prompt, tools, pending input and the next output budget. The session
/// uses this form so the view it stores is one the next request can carry.
pub fn compacted_view_with_budget(
    history: &[Message],
    summary: &str,
    user_budget: u64,
) -> (Vec<Message>, usize) {
    let mut kept: Vec<Message> = Vec::new();
    let mut kept_tokens = 0u64;
    let mut excerpt = None;

    for message in history.iter().rev() {
        if message.id.as_str().starts_with(EXCERPT_ID) {
            // An earlier cut already made this quote. Keep it at most once,
            // in its original position, without quoting or mining it again.
            let tokens = estimate_message_tokens(message);
            if !kept.is_empty()
                && plain_user_text(message).is_some()
                && tokens <= MAX_EXCERPT_TOKENS
                && kept_tokens.saturating_add(tokens) < user_budget
            {
                excerpt = Some(message.clone());
            }
            break;
        }
        if !is_verbatim_user_message(message) {
            continue;
        }
        let tokens = estimate_message_tokens(message);
        if kept.is_empty() {
            // The newest user message is never dropped, even over budget. The
            // caller re-checks the whole request and fails clearly when not
            // even this message fits.
            kept_tokens = tokens;
            kept.push(message.clone());
            continue;
        }
        // Keep the kept user messages strictly under the budget. The session
        // re-checks the next request with an inclusive boundary, so a set that
        // exactly fills the available room would be rejected after paying for
        // the summary. Dropping one older message here keeps the view inside.
        if kept_tokens.saturating_add(tokens) >= user_budget {
            let available = user_budget.saturating_sub(kept_tokens).saturating_sub(1);
            excerpt = boundary_excerpt(message, available);
            break;
        }
        kept_tokens += tokens;
        kept.push(message.clone());
    }

    let kept_count = kept.len();
    kept.extend(excerpt);
    kept.reverse();
    kept.push(summary_message(summary));
    (kept, kept_count)
}

/// Estimated tokens of the view, excluding system text and tools.
pub fn view_tokens(view: &[Message]) -> u64 {
    estimate_messages_tokens(view)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assistant(text: &str) -> Message {
        Message::assistant(vec![keel_llm_types::Part::text(text)])
    }

    #[test]
    fn the_summary_message_always_starts_with_the_handoff_prefix() {
        let message = summary_message("  progress: wrote the parser  ");
        assert_eq!(message.role, Role::User);
        let text = message.text();
        assert!(text.starts_with(SUMMARY_PREFIX), "{text}");
        assert!(text.ends_with("progress: wrote the parser"));
    }

    #[test]
    fn only_plain_user_messages_are_kept_verbatim() {
        let user = Message::user("keep me");
        let assistant = assistant("drop me");
        let result = Message::new(Role::User).with_part(keel_llm_types::Part::tool_result(
            "call_1".into(),
            "output",
            false,
        ));
        let call = Message::assistant(vec![keel_llm_types::Part::tool_call(
            "call_1".into(),
            "read",
            "{}",
            keel_llm_types::Source {
                protocol: keel_llm_types::ProtocolId::OpenAiChat,
                provider: "test".into(),
                model: "gpt-4.1".into(),
            },
        )]);
        let empty = Message::user("   ");
        let handoff = summary_message("old handoff");

        assert!(is_verbatim_user_message(&user));
        assert!(!is_verbatim_user_message(&assistant));
        assert!(!is_verbatim_user_message(&result));
        assert!(!is_verbatim_user_message(&call));
        assert!(!is_verbatim_user_message(&empty));
        assert!(
            !is_verbatim_user_message(&handoff),
            "an older handoff summary is not a user instruction"
        );
    }

    #[test]
    fn the_view_keeps_recent_user_messages_in_order_then_the_summary() {
        let history = vec![
            Message::user("first"),
            assistant("answer"),
            Message::user("second"),
            Message::user("third"),
        ];
        let (view, kept) = compacted_view(&history, "handoff", 100_000);
        assert_eq!(kept, 3);
        let texts: Vec<String> = view.iter().map(Message::text).collect();
        assert_eq!(texts[0], "first");
        assert_eq!(texts[1], "second");
        assert_eq!(texts[2], "third");
        assert!(texts[3].starts_with(SUMMARY_PREFIX));
        assert!(view.iter().all(|message| message.role == Role::User));
    }

    #[test]
    fn a_small_window_keeps_the_newest_messages_that_fit() {
        // The fraction gives 25 tokens here; each message costs about 9.
        let history = vec![
            Message::user("old message"),
            Message::user("middle message"),
            Message::user("new message"),
        ];
        let (view, kept) = compacted_view(&history, "handoff", 100);
        assert_eq!(kept, 2, "{view:?}");
        let texts: Vec<String> = view.iter().map(Message::text).collect();
        assert_eq!(texts[0], "middle message");
        assert_eq!(texts[1], "new message");
        assert!(texts[2].starts_with(SUMMARY_PREFIX));
    }

    #[test]
    fn the_newest_user_message_is_kept_even_over_the_budget() {
        let newest = Message::user("x".repeat(20_000));
        let history = vec![
            Message::user("old request"),
            assistant("answer"),
            newest.clone(),
        ];
        let (view, kept) = compacted_view_with_budget(&history, "handoff", 100);
        assert_eq!(kept, 1, "the newest message is the request to answer");
        assert_eq!(view.len(), 2);
        assert_eq!(view[0].text(), newest.text());
        assert!(view[1].text().starts_with(SUMMARY_PREFIX));
    }

    #[test]
    fn a_tool_result_never_crosses_the_cut_without_its_call() {
        let history = vec![
            Message::user("before"),
            Message::assistant(vec![keel_llm_types::Part::tool_call(
                "call_1".into(),
                "read",
                "{\"path\":\"a\"}",
                keel_llm_types::Source {
                    protocol: keel_llm_types::ProtocolId::OpenAiChat,
                    provider: "test".into(),
                    model: "gpt-4.1".into(),
                },
            )]),
            Message::new(Role::User).with_part(keel_llm_types::Part::tool_result(
                "call_1".into(),
                "contents",
                false,
            )),
            Message::user("after"),
        ];
        let (view, kept) = compacted_view(&history, "handoff", 100_000);
        assert_eq!(kept, 2);
        assert!(view.iter().all(|message| !message.has_tool_calls()));
        assert!(
            view.iter()
                .all(|message| message.tool_results().next().is_none())
        );
    }

    #[test]
    fn the_summary_budget_uses_the_room_left_in_the_window() {
        assert_eq!(summary_output_budget(100_000, 10_000), Some(4_096));
        assert_eq!(
            summary_output_budget(10_000, 0),
            Some(2_500),
            "a small window also caps the summary at a quarter of it"
        );
        assert_eq!(summary_output_budget(10_000, 9_600), Some(400));
        assert_eq!(summary_output_budget(10_000, 9_900), None);
        assert_eq!(summary_output_budget(10_000, 20_000), None);
    }

    #[test]
    fn the_user_budget_is_capped_by_the_window_fraction_and_the_codex_limit() {
        assert_eq!(user_message_budget(10_000), 2_500);
        assert_eq!(
            user_message_budget(1_000_000),
            COMPACT_USER_MESSAGE_MAX_TOKENS
        );
        assert_eq!(user_message_budget(0), 0);
    }
}
