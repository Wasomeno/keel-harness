//! OpenAI Chat Completions.
//!
//! This module is the compatibility path for OpenAI, Grok, CommandCode's open
//! models, OpenCode's translated routes and any OpenAI-compatible endpoint.
//! Vendor differences belong in `Compat`, not in a copy of this file.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use keel_llm_types::{
    Compat, Content, ErrorKind, LlmError, LlmEvent, MaxTokensField, ModelId, ProtocolId, Request,
    Role, StopReason, ToolCall, ToolCallId, ToolChoice, Usage,
};

use crate::cache::add_openai_cache_fields;
use crate::protocol::{
    EncodedRequest, Protocol, StreamDecoder, check_json_text_depth, check_value_depth, parse_frame,
};

#[derive(Debug)]
pub struct OpenAiChat {
    compat: Compat,
}

impl OpenAiChat {
    pub fn new(compat: Compat) -> Self {
        Self { compat }
    }
}

impl Protocol for OpenAiChat {
    fn id(&self) -> ProtocolId {
        ProtocolId::OpenAiChat
    }

    fn compat(&self) -> Compat {
        self.compat
    }

    fn encode(&self, request: &Request) -> Result<EncodedRequest, LlmError> {
        if request.messages.is_empty() {
            return Err(LlmError::new(
                ErrorKind::InvalidRequest,
                "openai-chat: request has no messages",
            ));
        }

        let mut warnings = Vec::new();
        let mut cache_warnings = Vec::new();
        let mut messages: Vec<Value> = Vec::new();

        if let Some(system) = request.system.as_deref().filter(|s| !s.trim().is_empty()) {
            if self.compat.system_in_messages {
                messages.push(json!({"role": "system", "content": system}));
            } else {
                warnings.push(
                    "openai-chat: this model takes a top-level system field; it was sent as a message"
                        .to_owned(),
                );
                messages.push(json!({"role": "system", "content": system}));
            }
        }

        for (message_index, message) in request.messages.iter().enumerate() {
            match message.role {
                Role::System => {
                    let text = message.text();
                    if !text.is_empty() {
                        messages.push(json!({"role": "system", "content": text}));
                    }
                }
                Role::User => {
                    let mut blocks: Vec<Value> = Vec::new();
                    for part in &message.parts {
                        match &part.content {
                            Content::ToolResult {
                                call_id,
                                output,
                                is_error,
                            } => {
                                let content = if *is_error {
                                    format!("ERROR: {output}")
                                } else {
                                    output.clone()
                                };
                                messages.push(json!({
                                    "role": "tool",
                                    "tool_call_id": call_id.as_str(),
                                    "content": content
                                }));
                            }
                            Content::Text { text } => {
                                blocks.push(json!({"type": "text", "text": text}));
                            }
                            Content::Image { mime, detail, data } => {
                                if self.compat.supports_images {
                                    let mut image_url = json!({
                                        "url": format!("data:{mime};base64,{data}")
                                    });
                                    if let Some(detail) = detail {
                                        image_url["detail"] = json!(detail);
                                    }
                                    blocks.push(json!({
                                        "type": "image_url",
                                        "image_url": image_url
                                    }));
                                } else {
                                    blocks.push(json!({
                                        "type": "text",
                                        "text": format!("[image omitted: {mime}]")
                                    }));
                                }
                            }
                            Content::Reasoning { .. }
                            | Content::RedactedReasoning { .. }
                            | Content::ToolCall { .. } => {}
                        }
                    }

                    if blocks.is_empty() {
                        continue;
                    }

                    // A single text block as a plain string is the most widely
                    // accepted form across OpenAI-compatible servers.
                    let content = if blocks.len() == 1
                        && blocks[0].get("type").and_then(Value::as_str) == Some("text")
                    {
                        blocks[0]
                            .get("text")
                            .cloned()
                            .unwrap_or(Value::String(String::new()))
                    } else {
                        Value::Array(blocks)
                    };
                    messages.push(json!({"role": "user", "content": content}));
                }
                Role::Assistant => {
                    let mut text = String::new();
                    let mut calls = Vec::new();
                    for (part_index, part) in message.parts.iter().enumerate() {
                        match &part.content {
                            Content::Text { text: value } => text.push_str(value),
                            Content::ToolCall {
                                id,
                                name,
                                arguments,
                            } => {
                                check_json_text_depth(
                                    "openai-chat",
                                    arguments,
                                    &format!(
                                        "messages[{message_index}].parts[{part_index}].arguments"
                                    ),
                                )?;
                                calls.push(json!({
                                    "id": id.as_str(),
                                    "type": "function",
                                    "function": {"name": name, "arguments": arguments}
                                }));
                            }
                            _ => {}
                        }
                    }

                    if text.is_empty() && calls.is_empty() {
                        continue;
                    }

                    let mut object = serde_json::Map::new();
                    object.insert("role".to_owned(), json!("assistant"));
                    object.insert(
                        "content".to_owned(),
                        if text.is_empty() {
                            Value::Null
                        } else {
                            Value::String(text)
                        },
                    );
                    if !calls.is_empty() {
                        if self.compat.supports_tools {
                            object.insert("tool_calls".to_owned(), Value::Array(calls));
                        } else {
                            warnings.push(
                                "openai-chat: model does not support tools; tool calls dropped"
                                    .to_owned(),
                            );
                        }
                    }
                    messages.push(Value::Object(object));
                }
            }
        }

        if messages.is_empty() {
            return Err(LlmError::new(
                ErrorKind::InvalidRequest,
                "openai-chat: request contains no encodable content",
            ));
        }

        let mut body = serde_json::Map::new();
        body.insert("model".to_owned(), json!(request.model.as_str()));
        body.insert("messages".to_owned(), Value::Array(messages));
        body.insert("stream".to_owned(), json!(true));
        if self.compat.supports_stream_options {
            body.insert("stream_options".to_owned(), json!({"include_usage": true}));
        }

        if let Some(max) = request.max_output_tokens {
            let field = match self.compat.max_tokens_field {
                MaxTokensField::MaxTokens => "max_tokens",
                MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
            };
            body.insert(field.to_owned(), json!(max));
        } else if matches!(
            self.compat.max_tokens_field,
            MaxTokensField::MaxCompletionTokens
        ) {
            warnings.push(
                "openai-chat: this model requires max_completion_tokens; none was set".to_owned(),
            );
        }

        if let Some(temperature) = request.temperature {
            if self.compat.supports_temperature {
                body.insert("temperature".to_owned(), json!(temperature));
            } else {
                warnings.push(
                    "openai-chat: temperature is not supported by this model; ignored".to_owned(),
                );
            }
        }

        if let Some(effort) = request.reasoning {
            if self.compat.supports_reasoning {
                body.insert("reasoning_effort".to_owned(), json!(effort.as_str()));
            } else {
                warnings.push(
                    "openai-chat: reasoning effort is not supported by this model; ignored"
                        .to_owned(),
                );
            }
        }

        if !request.tools.is_empty() {
            if self.compat.supports_tools {
                for (index, tool) in request.tools.iter().enumerate() {
                    check_value_depth(
                        "openai-chat",
                        &tool.input_schema,
                        &format!("tools[{index}].input_schema"),
                    )?;
                }
                body.insert(
                    "tools".to_owned(),
                    Value::Array(
                        request
                            .tools
                            .iter()
                            .map(|tool| {
                                json!({
                                    "type": "function",
                                    "function": {
                                        "name": tool.name,
                                        "description": tool.description,
                                        "parameters": tool.input_schema
                                    }
                                })
                            })
                            .collect(),
                    ),
                );
                let choice = match &request.tool_choice {
                    ToolChoice::Auto => Some(json!("auto")),
                    ToolChoice::None => Some(json!("none")),
                    ToolChoice::Required if self.compat.supports_tool_choice_required => {
                        Some(json!("required"))
                    }
                    ToolChoice::Required => {
                        warnings.push(
                            "openai-chat: forced tool choice is not supported; using auto"
                                .to_owned(),
                        );
                        Some(json!("auto"))
                    }
                    ToolChoice::Named(name) => Some(json!({
                        "type": "function",
                        "function": {"name": name}
                    })),
                };
                if let Some(choice) = choice {
                    body.insert("tool_choice".to_owned(), choice);
                }
            } else {
                warnings.push("openai-chat: model does not support tools".to_owned());
            }
        }

        add_openai_cache_fields(
            ProtocolId::OpenAiChat,
            request,
            &mut body,
            &mut cache_warnings,
        );

        Ok(EncodedRequest {
            body: Value::Object(body),
            headers: vec![
                ("content-type".to_owned(), "application/json".to_owned()),
                ("accept".to_owned(), "text/event-stream".to_owned()),
            ],
            warnings,
            cache_warnings,
        })
    }

    fn decoder(&self) -> Box<dyn StreamDecoder> {
        Box::new(OpenAiChatDecoder::new())
    }
}

struct TextBuf {
    slot: usize,
    text: String,
}

struct ToolBuf {
    slot: usize,
    id: ToolCallId,
    name: String,
    args: String,
}

struct OpenAiChatDecoder {
    started: bool,
    next_slot: usize,
    text: Option<TextBuf>,
    reasoning: Option<TextBuf>,
    tools: BTreeMap<String, ToolBuf>,
    usage: Usage,
    stop: Option<StopReason>,
    saw_refusal: bool,
    done: bool,
}

impl OpenAiChatDecoder {
    fn new() -> Self {
        Self {
            started: false,
            next_slot: 0,
            text: None,
            reasoning: None,
            tools: BTreeMap::new(),
            usage: Usage::default(),
            stop: None,
            saw_refusal: false,
            done: false,
        }
    }

    fn text_slot(&mut self) -> usize {
        if self.text.is_none() {
            let slot = self.next_slot;
            self.next_slot += 1;
            self.text = Some(TextBuf {
                slot,
                text: String::new(),
            });
        }
        self.text.as_ref().map(|buf| buf.slot).unwrap_or(0)
    }

    fn reasoning_slot(&mut self) -> usize {
        if self.reasoning.is_none() {
            let slot = self.next_slot;
            self.next_slot += 1;
            self.reasoning = Some(TextBuf {
                slot,
                text: String::new(),
            });
        }
        self.reasoning.as_ref().map(|buf| buf.slot).unwrap_or(0)
    }
}

impl StreamDecoder for OpenAiChatDecoder {
    fn frame(&mut self, data: &str) -> Result<Vec<LlmEvent>, LlmError> {
        let data = data.trim();
        if data.is_empty() || self.done {
            return Ok(Vec::new());
        }
        if data == "[DONE]" {
            // Some gateways send a sentinel without a finish reason for
            // text-only turns. This does not authorize buffered tool calls.
            if self.stop.is_none() && self.started && self.tools.is_empty() {
                self.stop = Some(StopReason::EndTurn);
            }
            return self.finish();
        }

        let value = parse_frame("openai-chat", data)?;

        let mut events = Vec::new();

        if !self.started {
            self.started = true;
            let model = value
                .get("model")
                .and_then(Value::as_str)
                .map(ModelId::new)
                .unwrap_or_else(|| ModelId::new("unknown"));
            events.push(LlmEvent::Start { model });
        }

        if let Some(error) = value.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("provider error");
            let code = error.get("code").and_then(|code| {
                code.as_str()
                    .map(str::to_owned)
                    .or_else(|| code.as_u64().map(|n| n.to_string()))
            });
            return Err(LlmError::classify_frame(
                ErrorKind::ServerError,
                message,
                code.as_deref(),
            ));
        }

        if let Some(usage) = value.get("usage").filter(|usage| !usage.is_null()) {
            self.usage = parse_usage(usage);
            events.push(LlmEvent::Usage(self.usage));
        }

        if let Some(choices) = value.get("choices").and_then(Value::as_array) {
            for choice in choices {
                // Requests ask for one choice. Deltas and its terminal
                // disposition may not be merged with another choice.
                if choice.get("index").and_then(Value::as_u64).unwrap_or(0) != 0 {
                    continue;
                }
                if let Some(delta) = choice.get("delta") {
                    let refusal = delta
                        .get("refusal")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty());
                    self.saw_refusal |= refusal.is_some();
                    if let Some(content) = delta
                        .get("content")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .or(refusal)
                    {
                        let slot = self.text_slot();
                        if let Some(buf) = self.text.as_mut() {
                            buf.text.push_str(content);
                        }
                        events.push(LlmEvent::TextDelta {
                            index: slot,
                            delta: content.to_owned(),
                        });
                    }

                    let reasoning = delta
                        .get("reasoning_content")
                        .or_else(|| delta.get("reasoning"))
                        .and_then(Value::as_str);
                    if let Some(reasoning) = reasoning.filter(|text| !text.is_empty()) {
                        let slot = self.reasoning_slot();
                        if let Some(buf) = self.reasoning.as_mut() {
                            buf.text.push_str(reasoning);
                        }
                        events.push(LlmEvent::ReasoningDelta {
                            index: slot,
                            delta: reasoning.to_owned(),
                        });
                    }

                    if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                        for call in calls {
                            // OpenAI keys a call by `index`; some compatible
                            // servers omit it and send every delta under its
                            // own id instead.
                            let key = call
                                .get("index")
                                .and_then(Value::as_u64)
                                .map(|index| format!("index:{index}"))
                                .or_else(|| {
                                    call.get("id")
                                        .and_then(Value::as_str)
                                        .filter(|id| !id.is_empty())
                                        .map(|id| format!("id:{id}"))
                                })
                                .unwrap_or_else(|| "index:0".to_owned());
                            let slot = match self.tools.get(&key) {
                                Some(tool) => tool.slot,
                                None => {
                                    let slot = self.next_slot;
                                    self.next_slot += 1;
                                    slot
                                }
                            };
                            let tool = self.tools.entry(key).or_insert_with(|| ToolBuf {
                                slot,
                                id: ToolCallId::new(format!("call_{slot}")),
                                name: String::new(),
                                args: String::new(),
                            });

                            if let Some(id) = call.get("id").and_then(Value::as_str) {
                                if !id.is_empty() {
                                    tool.id = ToolCallId::new(id);
                                }
                            }

                            if let Some(function) = call.get("function") {
                                if let Some(name) = function.get("name").and_then(Value::as_str) {
                                    if !name.is_empty() {
                                        tool.name = name.to_owned();
                                    }
                                }
                                if let Some(arguments) =
                                    function.get("arguments").and_then(Value::as_str)
                                {
                                    if !arguments.is_empty() {
                                        tool.args.push_str(arguments);
                                        events.push(LlmEvent::ToolInputDelta {
                                            index: slot,
                                            call_id: tool.id.clone(),
                                            delta: arguments.to_owned(),
                                        });
                                    }
                                }
                            }
                        }
                    }
                }

                if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                    let stop = map_stop(reason);
                    self.stop = Some(if self.stop.is_some_and(|prior| prior != stop) {
                        StopReason::Error
                    } else {
                        stop
                    });
                }
            }
        }

        Ok(events)
    }

    fn finish(&mut self) -> Result<Vec<LlmEvent>, LlmError> {
        if self.done {
            return Ok(Vec::new());
        }
        self.done = true;
        let mut events = Vec::new();

        if let Some(buf) = self.text.take() {
            if !buf.text.is_empty() {
                events.push(LlmEvent::TextEnd {
                    index: buf.slot,
                    text: buf.text,
                });
            }
        }

        if let Some(buf) = self.reasoning.take() {
            if !buf.text.is_empty() {
                events.push(LlmEvent::ReasoningEnd {
                    index: buf.slot,
                    text: buf.text,
                    signature: None,
                });
            }
        }

        events.push(LlmEvent::Usage(self.usage));
        let mut stop = match self.stop {
            Some(StopReason::Error) => {
                events.push(LlmEvent::Error(LlmError::new(
                    ErrorKind::InvalidRequest,
                    "openai-chat: unrecognized finish reason",
                )));
                return Ok(events);
            }
            Some(StopReason::EndTurn | StopReason::ToolUse) if self.saw_refusal => {
                StopReason::Refusal
            }
            Some(stop) => stop,
            None => {
                self.tools.clear();
                events.push(LlmEvent::Error(LlmError::new(
                    ErrorKind::Network,
                    "openai-chat: stream ended without a confirmed finish",
                )));
                return Ok(events);
            }
        };

        let mut tools: Vec<ToolBuf> = std::mem::take(&mut self.tools).into_values().collect();
        if stop == StopReason::ToolUse && tools.is_empty() {
            events.push(LlmEvent::Error(LlmError::new(
                ErrorKind::Network,
                "openai-chat: tool finish signal arrived without a tool call",
            )));
            return Ok(events);
        }
        if matches!(stop, StopReason::ToolUse | StopReason::EndTurn) && !tools.is_empty() {
            // Some compatible providers label a complete tool turn "stop".
            // Length, filter and cancellation never promote collected calls.
            stop = StopReason::ToolUse;
            tools.sort_by_key(|tool| tool.slot);
            for tool in tools {
                events.push(LlmEvent::ToolInputEnd {
                    index: tool.slot,
                    call_id: tool.id.clone(),
                    arguments: tool.args.clone(),
                });
                events.push(LlmEvent::ToolCall {
                    index: tool.slot,
                    call: ToolCall {
                        id: tool.id,
                        name: tool.name,
                        arguments: tool.args,
                    },
                });
            }
        }
        events.push(LlmEvent::Done { stop });
        Ok(events)
    }
}

fn parse_usage(value: &Value) -> Usage {
    Usage {
        input_tokens: value
            .get("prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: value
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_read_tokens: value
            .get("prompt_tokens_details")
            .and_then(|details| details.get("cached_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_write_tokens: 0,
        reasoning_tokens: value
            .get("completion_tokens_details")
            .and_then(|details| details.get("reasoning_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
    }
}

fn map_stop(reason: &str) -> StopReason {
    match reason {
        "length" => StopReason::MaxTokens,
        "tool_calls" | "function_call" => StopReason::ToolUse,
        "content_filter" => StopReason::ContentFilter,
        "stop" => StopReason::EndTurn,
        "cancelled" | "canceled" => StopReason::Aborted,
        _ => StopReason::Error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_llm_types::{Message, Part, ProviderId, Source, ToolSpec};

    use crate::protocol::MAX_JSON_DEPTH;

    /// Far past any sensible limit, and past serde_json's own parser limit.
    const DEEP: usize = 10_000;

    fn chat() -> OpenAiChat {
        OpenAiChat::new(Compat::for_protocol(ProtocolId::OpenAiChat))
    }

    fn request_with(messages: Vec<Message>) -> Request {
        Request::new("test-model").messages(messages)
    }

    fn nested_value(depth: usize) -> Value {
        let mut value = Value::Null;
        for _ in 0..depth {
            let mut object = serde_json::Map::new();
            object.insert("a".to_owned(), value);
            value = Value::Object(object);
        }
        value
    }

    fn nested_json(depth: usize) -> String {
        let mut out = String::with_capacity(depth * 6 + 4);
        out.push_str(&"{\"a\":".repeat(depth));
        out.push_str("null");
        out.push_str(&"}".repeat(depth));
        out
    }

    fn source() -> Source {
        Source {
            protocol: ProtocolId::OpenAiChat,
            provider: ProviderId::from("test"),
            model: ModelId::new("test-model"),
        }
    }

    #[test]
    fn an_image_part_becomes_a_data_uri_with_its_detail() {
        let message = Message::new(Role::User)
            .with_part(Part::text("look"))
            .with_part(Part::image_with_detail(
                "image/png",
                "iVBORw0KGgo=",
                Some("high".to_owned()),
            ));
        let encoded = chat()
            .encode(&request_with(vec![message]))
            .expect("the image encodes");

        let content = &encoded.body["messages"][0]["content"];
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(
            content[1]["image_url"]["url"],
            "data:image/png;base64,iVBORw0KGgo="
        );
        assert_eq!(content[1]["image_url"]["detail"], "high");
    }

    #[test]
    fn encode_rejects_deeply_nested_tool_schema() {
        let mut request = request_with(vec![Message::user("hi")]);
        request.tools = vec![ToolSpec {
            name: "deep".to_owned(),
            description: String::new(),
            input_schema: nested_value(DEEP),
        }];

        let error = chat()
            .encode(&request)
            .expect_err("a tool schema nested deeper than the limit must be rejected");
        // Dropping a `Value` this deep is itself recursive; leak it so the
        // test process does not overflow while cleaning up.
        std::mem::forget(request);
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(
            error.message.contains("tools[0].input_schema"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains(&MAX_JSON_DEPTH.to_string()),
            "{}",
            error.message
        );
    }

    #[test]
    fn encode_rejects_deeply_nested_tool_arguments() {
        let message = Message::new(Role::Assistant).with_part(Part::tool_call(
            ToolCallId::new("call_1"),
            "deep",
            nested_json(DEEP),
            source(),
        ));

        let error = chat()
            .encode(&request_with(vec![message]))
            .expect_err("tool arguments nested deeper than the limit must be rejected");
        assert_eq!(error.kind, ErrorKind::InvalidRequest);
        assert!(
            error.message.contains("messages[0].parts[0].arguments"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains(&MAX_JSON_DEPTH.to_string()),
            "{}",
            error.message
        );
    }

    #[test]
    fn encode_accepts_nesting_at_the_limit() {
        let mut request = request_with(vec![Message::user("hi")]);
        request.tools = vec![ToolSpec {
            name: "deep".to_owned(),
            description: String::new(),
            input_schema: nested_value(MAX_JSON_DEPTH),
        }];

        let encoded = chat()
            .encode(&request)
            .expect("nesting at the limit is allowed");
        assert!(encoded.body["tools"][0]["function"]["parameters"].is_object());
    }

    #[test]
    fn decode_rejects_deeply_nested_frame() {
        let frame = format!(r#"{{"id":"x","data":{}}}"#, nested_json(DEEP));

        let error = chat()
            .decoder()
            .frame(&frame)
            .expect_err("a frame nested deeper than the limit must be rejected");
        assert_eq!(error.kind, ErrorKind::Decode);
        assert!(
            error.message.contains(&MAX_JSON_DEPTH.to_string()),
            "{}",
            error.message
        );
        assert!(error.message.contains("nesting depth"), "{}", error.message);
    }

    #[test]
    fn decode_accepts_nesting_at_the_limit() {
        // The frame's own object consumes one level of the budget.
        let frame = format!(r#"{{"id":"x","data":{}}}"#, nested_json(MAX_JSON_DEPTH - 1));

        let events = chat()
            .decoder()
            .frame(&frame)
            .expect("nesting at the limit is allowed");
        assert!(matches!(events.first(), Some(LlmEvent::Start { .. })));
    }

    #[test]
    fn an_in_stream_context_error_frame_is_not_a_server_error() {
        let frame = r#"{"error":{"message":"This model's maximum context length is 10000 tokens. Please reduce the length of the messages.","type":"invalid_request_error","code":"context_length_exceeded"}}"#;
        let error = chat()
            .decoder()
            .frame(frame)
            .expect_err("an error frame stops the stream");
        assert_eq!(error.kind, ErrorKind::ContextOverflow);
        assert_eq!(
            error.provider_code.as_deref(),
            Some("context_length_exceeded")
        );
        assert!(!error.is_retryable());
    }

    #[test]
    fn an_ordinary_in_stream_error_stays_a_server_error() {
        let frame = r#"{"error":{"message":"upstream exploded","code":"server_error"}}"#;
        let error = chat()
            .decoder()
            .frame(frame)
            .expect_err("an error frame stops the stream");
        assert_eq!(error.kind, ErrorKind::ServerError);
        assert!(error.is_retryable());
    }
}
