//! Terminal boundaries are tested against inert in-memory protocol events only.

use keel_llm_protocol::{
    Protocol, StreamDecoder, anthropic_messages::AnthropicMessages, openai_chat::OpenAiChat,
    openai_responses::OpenAiResponses,
};
use keel_llm_types::{Compat, ErrorKind, LlmEvent, ProtocolId, StopReason};

const CHAT_TOOL: &str = r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"test","type":"function","function":{"name":"fixture_noop","arguments":"{}"}}]},"finish_reason":null}]}"#;
const CHAT_TEXT: &str =
    r#"{"choices":[{"index":0,"delta":{"content":"partial"},"finish_reason":null}]}"#;
const CHAT_TOOL_STOP: &str = r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#;
const CHAT_COMPAT_STOP: &str = r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;
const CHAT_LENGTH: &str = r#"{"choices":[{"index":0,"delta":{},"finish_reason":"length"}]}"#;
const RESPONSES_ITEM: &str = r#"{"type":"response.output_item.added","item":{"id":"fixture","type":"function_call","call_id":"test","name":"fixture_noop"}}"#;
const RESPONSES_TOOL: &str = r#"{"type":"response.output_item.done","item":{"id":"fixture","type":"function_call","status":"completed","call_id":"test","name":"fixture_noop","arguments":"{}"}}"#;
const RESPONSES_DONE: &str = r#"{"type":"response.completed","response":{"status":"completed"}}"#;
const RESPONSES_LIMIT: &str = r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"usage":{"input_tokens":12,"output_tokens":3}}}"#;
const RESPONSES_CANCEL: &str = r#"{"type":"response.cancelled","response":{"status":"cancelled"}}"#;
const MESSAGES_TOOL: &str = r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"test","name":"fixture_noop","input":{}}}"#;
const MESSAGES_ITEM_END: &str = r#"{"type":"content_block_stop","index":0}"#;
const MESSAGES_TOOL_STOP: &str = r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#;
const MESSAGES_LIMIT: &str = r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#;
const MESSAGES_STOP: &str = r#"{"type":"message_stop"}"#;

fn chat() -> Box<dyn StreamDecoder> {
    OpenAiChat::new(Compat::for_protocol(ProtocolId::OpenAiChat)).decoder()
}

fn responses() -> Box<dyn StreamDecoder> {
    OpenAiResponses::new(Compat::for_protocol(ProtocolId::OpenAiResponses)).decoder()
}

fn messages() -> Box<dyn StreamDecoder> {
    AnthropicMessages::new(Compat::for_protocol(ProtocolId::AnthropicMessages)).decoder()
}

fn feed(decoder: &mut dyn StreamDecoder, frames: &[&str]) -> Vec<LlmEvent> {
    frames
        .iter()
        .flat_map(|frame| decoder.frame(frame).unwrap())
        .collect()
}

fn without_tool(events: &[LlmEvent]) {
    assert!(
        !events.iter().any(|event| matches!(
            event,
            LlmEvent::ToolCall { .. } | LlmEvent::ToolInputEnd { .. }
        )),
        "{events:?}"
    );
}

fn interrupted(events: &[LlmEvent]) {
    without_tool(events);
    assert!(
        matches!(events.last(), Some(LlmEvent::Error(error))
        if error.kind == ErrorKind::Network && error.is_retryable()),
        "{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, LlmEvent::Done { .. }))
    );
}

fn valid_tool(events: &[LlmEvent]) {
    let calls: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            LlmEvent::ToolCall { call, .. } => Some(call),
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), 1, "{events:?}");
    assert_eq!(calls[0].name, "fixture_noop");
    // Anthropic's empty initial input and absent input deltas are encoded
    // as an empty argument string; the core treats it as the empty object.
    let arguments = match calls[0].arguments.as_str() {
        "" => "{}",
        args => args,
    };
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(arguments).unwrap(),
        serde_json::json!({})
    );
    assert!(matches!(
        events.last(),
        Some(LlmEvent::Done {
            stop: StopReason::ToolUse
        })
    ));
}

#[test]
fn chat_incomplete_text_is_visible_but_not_successful() {
    let mut decoder = chat();
    let events = feed(decoder.as_mut(), &[CHAT_TEXT]);
    assert!(
        events
            .iter()
            .any(|event| matches!(event, LlmEvent::TextDelta { delta, .. } if delta == "partial"))
    );
    interrupted(&decoder.finish().unwrap());
}

#[test]
fn chat_tool_use_requires_a_confirmed_finish() {
    for sentinel in [false, true] {
        let mut decoder = chat();
        without_tool(&feed(decoder.as_mut(), &[CHAT_TOOL]));
        let terminal = if sentinel {
            feed(decoder.as_mut(), &["[DONE]"])
        } else {
            decoder.finish().unwrap()
        };
        interrupted(&terminal);
    }

    for stop in [CHAT_TOOL_STOP, CHAT_COMPAT_STOP] {
        let mut decoder = chat();
        without_tool(&feed(decoder.as_mut(), &[CHAT_TOOL, stop]));
        valid_tool(&decoder.finish().unwrap()); // explicit finish without sentinel
        assert!(decoder.finish().unwrap().is_empty());
    }
}

#[test]
fn messages_requires_a_closed_tool_block_and_confirmed_stop_reason() {
    let mut decoder = messages();
    without_tool(&feed(decoder.as_mut(), &[MESSAGES_TOOL, MESSAGES_ITEM_END]));
    interrupted(&decoder.finish().unwrap());

    let mut decoder = messages();
    without_tool(&feed(
        decoder.as_mut(),
        &[MESSAGES_TOOL, MESSAGES_TOOL_STOP],
    ));
    interrupted(&feed(decoder.as_mut(), &[MESSAGES_STOP]));

    for sender_marker in [false, true] {
        let mut decoder = messages();
        without_tool(&feed(
            decoder.as_mut(),
            &[MESSAGES_TOOL, MESSAGES_ITEM_END, MESSAGES_TOOL_STOP],
        ));
        let terminal = if sender_marker {
            feed(decoder.as_mut(), &[MESSAGES_STOP])
        } else {
            decoder.finish().unwrap()
        };
        valid_tool(&terminal);
        assert!(decoder.finish().unwrap().is_empty());
    }
}

#[test]
fn responses_requires_a_completed_item_and_response() {
    let mut decoder = responses();
    without_tool(&feed(decoder.as_mut(), &[RESPONSES_ITEM, RESPONSES_TOOL]));
    interrupted(&decoder.finish().unwrap());

    let mut decoder = responses();
    without_tool(&feed(decoder.as_mut(), &[RESPONSES_ITEM]));
    interrupted(&feed(decoder.as_mut(), &[RESPONSES_DONE]));

    let mut decoder = responses();
    without_tool(&feed(decoder.as_mut(), &[RESPONSES_ITEM, RESPONSES_TOOL]));
    valid_tool(&feed(decoder.as_mut(), &[RESPONSES_DONE]));
    assert!(decoder.finish().unwrap().is_empty());
}

#[test]
fn explicit_abnormal_terminations_do_not_release_pending_tools() {
    let mut chat = chat();
    without_tool(&feed(chat.as_mut(), &[CHAT_TOOL, CHAT_LENGTH]));
    let end = chat.finish().unwrap();
    without_tool(&end);
    assert!(matches!(
        end.last(),
        Some(LlmEvent::Done {
            stop: StopReason::MaxTokens
        })
    ));

    let mut messages = messages();
    let events = feed(
        messages.as_mut(),
        &[
            MESSAGES_TOOL,
            MESSAGES_ITEM_END,
            MESSAGES_LIMIT,
            MESSAGES_STOP,
        ],
    );
    without_tool(&events);
    assert!(matches!(
        events.last(),
        Some(LlmEvent::Done {
            stop: StopReason::MaxTokens
        })
    ));

    for (frame, expected) in [
        (RESPONSES_LIMIT, StopReason::MaxTokens),
        (RESPONSES_CANCEL, StopReason::Aborted),
    ] {
        let mut responses = responses();
        let events = feed(responses.as_mut(), &[RESPONSES_ITEM, RESPONSES_TOOL, frame]);
        without_tool(&events);
        assert!(matches!(events.last(), Some(LlmEvent::Done { stop }) if *stop == expected));
        if expected == StopReason::MaxTokens {
            assert!(events.iter().any(|event| matches!(event, LlmEvent::Usage(usage) if usage.input_tokens == 12 && usage.output_tokens == 3)));
        }
    }
}

#[test]
fn refusal_and_chat_content_filter_never_release_a_tool() {
    for (frames, expected) in [
        (
            [
                CHAT_TOOL,
                r#"{"choices":[{"index":0,"delta":{"refusal":"Declined."},"finish_reason":"stop"}]}"#,
            ],
            StopReason::Refusal,
        ),
        (
            [
                CHAT_TOOL,
                r#"{"choices":[{"index":0,"delta":{},"finish_reason":"content_filter"}]}"#,
            ],
            StopReason::ContentFilter,
        ),
    ] {
        let mut decoder = chat();
        without_tool(&feed(decoder.as_mut(), &frames));
        let end = decoder.finish().unwrap();
        without_tool(&end);
        assert!(matches!(end.last(), Some(LlmEvent::Done { stop }) if *stop == expected));
    }
    let mut decoder = responses();
    let events = feed(
        decoder.as_mut(),
        &[
            RESPONSES_TOOL,
            r#"{"type":"response.refusal.delta","item_id":"msg","delta":"Declined."}"#,
            RESPONSES_DONE,
        ],
    );
    without_tool(&events);
    assert!(matches!(
        events.last(),
        Some(LlmEvent::Done {
            stop: StopReason::Refusal
        })
    ));
}
