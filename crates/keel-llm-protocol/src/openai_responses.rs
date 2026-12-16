//! OpenAI Responses.
//!
//! Responses is event-sourced: every SSE frame is a typed event about an item in
//! the output list, and `response.completed` is the terminal one. There is no
//! `[DONE]` marker. Reasoning arrives as an opaque `encrypted_content` blob,
//! which is what makes a `store: false` transcript replayable.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use keel_llm_types::{
    Compat, Content, ErrorKind, LlmError, LlmEvent, ModelId, ProtocolId, Request, Role, StopReason,
    ToolCall, ToolCallId, ToolChoice, Usage,
};

use crate::cache::add_openai_cache_fields;
use crate::protocol::{
    EncodedRequest, Protocol, StreamDecoder, check_json_text_depth, check_value_depth, parse_frame,
};

#[derive(Debug)]
pub struct OpenAiResponses {
    compat: Compat,
    /// ChatGPT Codex subscription backend (`chatgpt.com/backend-api/codex/responses`):
    /// requires a non-empty `instructions` field on every request and rejects
    /// `max_output_tokens`.
    codex_backend: bool,
}

impl OpenAiResponses {
    pub fn new(compat: Compat) -> Self {
        Self {
            compat,
            codex_backend: false,
        }
    }

    /// Responses wire encoder configured for the ChatGPT Codex OAuth backend.
    pub fn codex(compat: Compat) -> Self {
        Self {
            compat,
            codex_backend: true,
        }
    }
}

impl Protocol for OpenAiResponses {
    fn id(&self) -> ProtocolId {
        ProtocolId::OpenAiResponses
    }

    fn compat(&self) -> Compat {
        self.compat
    }

    fn encode(&self, request: &Request) -> Result<EncodedRequest, LlmError> {
        if request.messages.is_empty() {
            return Err(invalid("openai-responses: request has no messages"));
        }

        let mut warnings = Vec::new();
        let mut cache_warnings = Vec::new();
        let mut instructions: Vec<String> = Vec::new();
        if let Some(system) = request.system.as_deref().filter(|s| !s.trim().is_empty()) {
            instructions.push(system.to_owned());
        }

        let mut input: Vec<Value> = Vec::new();

        for (message_index, message) in request.messages.iter().enumerate() {
            match message.role {
                Role::System => {
                    let text = message.text();
                    if !text.is_empty() {
                        instructions.push(text);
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
                                let output = if *is_error {
                                    format!("ERROR: {output}")
                                } else {
                                    output.clone()
                                };
                                input.push(json!({
                                    "type": "function_call_output",
                                    "call_id": call_id.as_str(),
                                    "output": output
                                }));
                            }
                            Content::Text { text } => {
                                blocks.push(json!({"type": "input_text", "text": text}));
                            }
                            Content::Image { mime, detail, data } => {
                                if self.compat.supports_images {
                                    let mut block = json!({
                                        "type": "input_image",
                                        "image_url": format!("data:{mime};base64,{data}")
                                    });
                                    if let Some(detail) = detail {
                                        block["detail"] = json!(detail);
                                    }
                                    blocks.push(block);
                                } else {
                                    blocks.push(json!({
                                        "type": "input_text",
                                        "text": format!("[image omitted: {mime}]")
                                    }));
                                }
                            }
                            _ => {}
                        }
                    }
                    if !blocks.is_empty() {
                        input.push(json!({"role": "user", "content": blocks}));
                    }
                }
                Role::Assistant => {
                    let mut content: Vec<Value> = Vec::new();
                    for (part_index, part) in message.parts.iter().enumerate() {
                        match &part.content {
                            Content::Reasoning { text, signature } => {
                                flush_assistant(&mut input, &mut content);
                                match signature {
                                    Some(signature) => {
                                        input.push(reasoning_item(Some(text), signature));
                                    }
                                    None => warnings.push(
                                        "openai-responses: dropped reasoning without encrypted content"
                                            .to_owned(),
                                    ),
                                }
                            }
                            Content::RedactedReasoning { data } => {
                                flush_assistant(&mut input, &mut content);
                                input.push(reasoning_item(None, data));
                            }
                            Content::Text { text } => {
                                content.push(json!({"type": "output_text", "text": text}));
                            }
                            Content::ToolCall {
                                id,
                                name,
                                arguments,
                            } => {
                                flush_assistant(&mut input, &mut content);
                                check_json_text_depth(
                                    "openai-responses",
                                    arguments,
                                    &format!(
                                        "messages[{message_index}].parts[{part_index}].arguments"
                                    ),
                                )?;
                                if serde_json::from_str::<Value>(arguments).is_err() {
                                    warnings.push(format!(
                                        "openai-responses: tool {} arguments were not valid JSON",
                                        id
                                    ));
                                }
                                input.push(json!({
                                    "type": "function_call",
                                    "call_id": id.as_str(),
                                    "name": name,
                                    "arguments": arguments
                                }));
                            }
                            Content::Image { .. } | Content::ToolResult { .. } => {}
                        }
                    }
                    flush_assistant(&mut input, &mut content);
                }
            }
        }

        if input.is_empty() {
            return Err(invalid(
                "openai-responses: request contains no encodable content",
            ));
        }

        let mut body = Map::new();
        body.insert("model".to_owned(), json!(request.model.as_str()));
        body.insert("input".to_owned(), Value::Array(input));
        body.insert("stream".to_owned(), json!(true));
        // keel keeps no server-side conversation state; every request carries
        // its own transcript.
        body.insert("store".to_owned(), json!(false));

        if !instructions.is_empty() {
            body.insert("instructions".to_owned(), json!(instructions.join("\n\n")));
        } else if self.codex_backend {
            body.insert(
                "instructions".to_owned(),
                json!("You are a helpful coding assistant."),
            );
        }

        if let Some(max) = request.max_output_tokens
            && !self.codex_backend
        {
            body.insert("max_output_tokens".to_owned(), json!(max));
        }

        if let Some(temperature) = request.temperature {
            if self.compat.supports_temperature {
                body.insert("temperature".to_owned(), json!(temperature));
            } else {
                warnings.push(
                    "openai-responses: temperature is not supported by this model; ignored"
                        .to_owned(),
                );
            }
        }

        if let Some(effort) = request.reasoning {
            if self.compat.supports_reasoning {
                match effort {
                    keel_llm_types::ReasoningEffort::Off
                    | keel_llm_types::ReasoningEffort::None => {
                        body.insert("reasoning".to_owned(), json!({"effort": "none"}));
                    }
                    _ => {
                        body.insert(
                            "reasoning".to_owned(),
                            json!({"effort": effort.as_str(), "summary": "detailed"}),
                        );
                        // Without this the reasoning items cannot be replayed once
                        // `store` is false.
                        body.insert("include".to_owned(), json!(["reasoning.encrypted_content"]));
                    }
                }
            } else {
                warnings.push(
                    "openai-responses: reasoning effort is not supported by this model; ignored"
                        .to_owned(),
                );
            }
        } else if self.compat.supports_reasoning {
            // Reasoning-capable models (e.g. Grok 4.5-4.7) reason even when no
            // explicit effort is requested. With `store: false`, requesting
            // `reasoning.encrypted_content` lets subsequent turns replay those
            // blocks unchanged and preserve prompt cache prefixes.
            body.insert("include".to_owned(), json!(["reasoning.encrypted_content"]));
        }

        if !request.tools.is_empty() {
            if self.compat.supports_tools {
                for (index, tool) in request.tools.iter().enumerate() {
                    check_value_depth(
                        "openai-responses",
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
                                    "name": tool.name,
                                    "description": tool.description,
                                    "parameters": tool.input_schema,
                                    "strict": false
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
                            "openai-responses: forced tool choice is not supported; using auto"
                                .to_owned(),
                        );
                        Some(json!("auto"))
                    }
                    ToolChoice::Named(name) => Some(json!({"type": "function", "name": name})),
                };
                if let Some(choice) = choice {
                    body.insert("tool_choice".to_owned(), choice);
                }
            } else {
                warnings.push("openai-responses: model does not support tools".to_owned());
            }
        }

        add_openai_cache_fields(
            ProtocolId::OpenAiResponses,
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
        Box::new(OpenAiResponsesDecoder::new())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotKind {
    Message,
    Reasoning,
    FunctionCall,
}

#[derive(Clone, Debug)]
struct Slot {
    item_id: String,
    index: usize,
    kind: SlotKind,
    text: String,
    reasoning_summary_index: Option<u64>,
    call_id: Option<ToolCallId>,
    name: String,
    args: String,
    text_done: bool,
    reasoning_done: bool,
    tool_done: bool,
}

impl Slot {
    fn new(item_id: &str, index: usize) -> Self {
        Self {
            item_id: item_id.to_owned(),
            index,
            kind: SlotKind::Message,
            text: String::new(),
            reasoning_summary_index: None,
            call_id: None,
            name: String::new(),
            args: String::new(),
            text_done: false,
            reasoning_done: false,
            tool_done: false,
        }
    }
}

struct OpenAiResponsesDecoder {
    slots: BTreeMap<String, Slot>,
    next_slot: usize,
    started: bool,
    usage: Usage,
    saw_usage: bool,
    saw_refusal: bool,
    done: bool,
    warned_signature: bool,
}

impl OpenAiResponsesDecoder {
    fn new() -> Self {
        Self {
            slots: BTreeMap::new(),
            next_slot: 0,
            started: false,
            usage: Usage::default(),
            saw_usage: false,
            saw_refusal: false,
            done: false,
            warned_signature: false,
        }
    }

    fn ensure(&mut self, item_id: &str) -> usize {
        if let Some(slot) = self.slots.get(item_id) {
            return slot.index;
        }
        let index = self.next_slot;
        self.next_slot += 1;
        self.slots
            .insert(item_id.to_owned(), Slot::new(item_id, index));
        index
    }

    fn slot(&mut self, item_id: &str) -> &mut Slot {
        self.ensure(item_id);
        self.slots.get_mut(item_id).expect("slot was just inserted")
    }

    fn begin_item(&mut self, item: &Value) {
        let item_id = item.get("id").and_then(Value::as_str).unwrap_or("item");
        let kind = match item.get("type").and_then(Value::as_str) {
            Some("function_call") => SlotKind::FunctionCall,
            Some("reasoning") => SlotKind::Reasoning,
            _ => SlotKind::Message,
        };
        let slot = self.slot(item_id);
        slot.kind = kind;
        if kind == SlotKind::FunctionCall {
            if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
                slot.call_id = Some(ToolCallId::new(call_id));
            }
            if let Some(name) = item.get("name").and_then(Value::as_str) {
                slot.name = name.to_owned();
            }
        }
    }

    fn finish_item(&mut self, item: &Value, events: &mut Vec<LlmEvent>) {
        let item_id = item.get("id").and_then(Value::as_str).unwrap_or("item");
        match item.get("type").and_then(Value::as_str) {
            Some("function_call") => self.finish_tool(item_id, item),
            Some("reasoning") => self.finish_reasoning(item_id, item, events),
            Some("message") => self.finish_text(item_id, item, events),
            _ => {}
        }
    }

    fn finish_text(&mut self, item_id: &str, item: &Value, events: &mut Vec<LlmEvent>) {
        self.saw_refusal |= is_refusal_item(item);
        let (index, done) = {
            let slot = self.slot(item_id);
            if !slot.text.is_empty() {
                // The done event's content is authoritative when present.
                if let Some(content) = item.get("content").and_then(Value::as_array) {
                    let joined: String = content
                        .iter()
                        .filter_map(|part| part.get("text").and_then(Value::as_str))
                        .collect();
                    if !joined.is_empty() {
                        slot.text = joined;
                    }
                }
            }
            (slot.index, slot.text_done)
        };
        if done {
            return;
        }
        let text = {
            let slot = self.slots.get_mut(item_id).expect("slot exists");
            slot.text_done = true;
            slot.text.clone()
        };
        if !text.is_empty() {
            events.push(LlmEvent::TextEnd { index, text });
        }
    }

    fn finish_reasoning(&mut self, item_id: &str, item: &Value, events: &mut Vec<LlmEvent>) {
        let (index, text, encrypted, done) = {
            let slot = self.slot(item_id);
            if slot.text.is_empty() {
                if let Some(summary) = item.get("summary").and_then(Value::as_array) {
                    let parts: Vec<&str> = summary
                        .iter()
                        .filter_map(|part| part.get("text").and_then(Value::as_str))
                        .filter(|text| !text.is_empty())
                        .collect();
                    slot.text = parts.join("\n\n");
                }
            }
            (
                slot.index,
                slot.text.clone(),
                item.get("encrypted_content")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                slot.reasoning_done,
            )
        };
        if done {
            return;
        }
        if let Some(data) = encrypted {
            self.slots
                .get_mut(item_id)
                .expect("slot exists")
                .reasoning_done = true;
            // The signature carries the item id and summary array as well, so
            // a replay can send the reasoning item back exactly as it arrived.
            let mut sig = json!({"id": item_id, "encrypted_content": data});
            if let Some(summary @ Value::Array(_)) = item.get("summary") {
                sig["summary"] = summary.clone();
            }
            let signature = sig.to_string();
            events.push(LlmEvent::ReasoningEnd {
                index,
                text,
                signature: Some(signature),
            });
        } else if !text.is_empty() {
            self.slots
                .get_mut(item_id)
                .expect("slot exists")
                .reasoning_done = true;
            events.push(LlmEvent::ReasoningEnd {
                index,
                text,
                signature: None,
            });
            // The turn keeps its reasoning text but has nothing to replay. That
            // is a property of the gateway, not an error, and one warning per
            // stream is enough to make it visible.
            if !self.warned_signature {
                self.warned_signature = true;
                events.push(LlmEvent::Warning(
                    "openai-responses: a reasoning item arrived without encrypted_content, \
                     so this turn cannot be replayed statelessly; the reasoning text is kept \
                     but carries no signature"
                        .to_owned(),
                ));
            }
        }
    }

    fn finish_tool(&mut self, item_id: &str, item: &Value) {
        let slot = self.slot(item_id);
        if slot.tool_done {
            return;
        }
        slot.kind = SlotKind::FunctionCall;
        if let Some(arguments) = item.get("arguments").and_then(Value::as_str) {
            slot.args = arguments.to_owned();
        }
        if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
            slot.call_id = Some(ToolCallId::new(call_id));
        }
        if let Some(name) = item.get("name").and_then(Value::as_str) {
            slot.name = name.to_owned();
        }
        // The item can be closed but still unusable, and a usable item alone
        // is not permission to run it before the enclosing response completes.
        slot.tool_done = !slot.name.is_empty()
            && item
                .get("status")
                .is_none_or(|status| status == "completed");
    }

    fn terminal_usage(&mut self, value: &Value, events: &mut Vec<LlmEvent>) {
        if let Some(usage) = value.pointer("/response/usage") {
            self.usage = parse_usage(usage);
            self.saw_usage = true;
            events.push(LlmEvent::Usage(self.usage));
        }
        self.done = true;
    }

    fn completed(&mut self, value: &Value, events: &mut Vec<LlmEvent>) {
        self.terminal_usage(value, events);
        // A compatible endpoint may send the authoritative completed item
        // only in the terminal response rather than in output_item.done.
        let output = value.pointer("/response/output").and_then(Value::as_array);
        if self.saw_refusal || output.is_some_and(|items| items.iter().any(is_refusal_item)) {
            self.slots.clear();
            events.push(LlmEvent::Done {
                stop: StopReason::Refusal,
            });
            return;
        }
        if let Some(output) = output {
            for item in output {
                if item.get("type").and_then(Value::as_str) == Some("function_call")
                    && item.get("status").and_then(Value::as_str) == Some("completed")
                    && let Some(id) = item.get("id").and_then(Value::as_str)
                {
                    self.finish_tool(id, item);
                }
            }
        }
        let mut tools: Vec<_> = std::mem::take(&mut self.slots)
            .into_values()
            .filter(|slot| slot.kind == SlotKind::FunctionCall)
            .collect();
        if tools.iter().any(|slot| !slot.tool_done) {
            events.push(LlmEvent::Error(LlmError::new(
                ErrorKind::Network,
                "openai-responses: response completed with an unfinished tool item",
            )));
            return;
        }
        let stop = if tools.is_empty() {
            StopReason::EndTurn
        } else {
            StopReason::ToolUse
        };
        tools.sort_by_key(|slot| slot.index);
        for slot in tools {
            let id = slot
                .call_id
                .unwrap_or_else(|| ToolCallId::new(&slot.item_id));
            events.push(LlmEvent::ToolInputEnd {
                index: slot.index,
                call_id: id.clone(),
                arguments: slot.args.clone(),
            });
            events.push(LlmEvent::ToolCall {
                index: slot.index,
                call: ToolCall {
                    id,
                    name: slot.name,
                    arguments: slot.args,
                },
            });
        }
        events.push(LlmEvent::Done { stop });
    }

    fn incomplete(&mut self, value: &Value, events: &mut Vec<LlmEvent>) {
        self.terminal_usage(value, events);
        self.slots.clear();
        let stop = match value
            .pointer("/response/incomplete_details/reason")
            .and_then(Value::as_str)
        {
            Some("max_output_tokens") => StopReason::MaxTokens,
            Some("content_filter") => StopReason::ContentFilter,
            _ => {
                events.push(LlmEvent::Error(LlmError::new(
                    ErrorKind::InvalidRequest,
                    "openai-responses: incomplete response without a supported stop reason",
                )));
                return;
            }
        };
        events.push(LlmEvent::Done { stop });
    }
}

impl StreamDecoder for OpenAiResponsesDecoder {
    fn frame(&mut self, data: &str) -> Result<Vec<LlmEvent>, LlmError> {
        let data = data.trim();
        if data.is_empty() || self.done {
            return Ok(Vec::new());
        }

        let value = parse_frame("openai-responses", data)?;
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();

        let mut events = Vec::new();

        if !self.started {
            self.started = true;
            let model = value
                .pointer("/response/model")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            events.push(LlmEvent::Start {
                model: ModelId::new(model),
            });
        }

        match kind {
            "response.created" | "response.in_progress" => {}
            "response.output_item.added" => {
                if let Some(item) = value.get("item") {
                    self.begin_item(item);
                }
            }
            "response.output_item.done" => {
                if let Some(item) = value.get("item") {
                    self.finish_item(item, &mut events);
                }
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                self.saw_refusal |= kind == "response.refusal.delta";
                let item_id = value
                    .get("item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("text");
                let delta = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !delta.is_empty() {
                    let index = {
                        let slot = self.slot(item_id);
                        slot.text.push_str(delta);
                        slot.index
                    };
                    events.push(LlmEvent::TextDelta {
                        index,
                        delta: delta.to_owned(),
                    });
                }
            }
            "response.output_text.done" | "response.refusal.done" => {
                let refusal = kind == "response.refusal.done";
                self.saw_refusal |= refusal;
                let item_id = value
                    .get("item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("text");
                let text = value
                    .get(if refusal { "refusal" } else { "text" })
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let (index, done) = {
                    let slot = self.slot(item_id);
                    (slot.index, slot.text_done)
                };
                if !done {
                    let slot = self.slots.get_mut(item_id).expect("slot was just inserted");
                    slot.text = text.to_owned();
                    slot.text_done = true;
                    events.push(LlmEvent::TextEnd {
                        index,
                        text: text.to_owned(),
                    });
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let item_id = value
                    .get("item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("reasoning");
                let delta = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let summary_index = (kind == "response.reasoning_summary_text.delta")
                    .then(|| value.get("summary_index").and_then(Value::as_u64))
                    .flatten();
                if !delta.is_empty() {
                    let (index, emitted_delta) = {
                        let slot = self.slot(item_id);
                        slot.kind = SlotKind::Reasoning;
                        let mut out = String::new();
                        if let Some(next_idx) = summary_index {
                            if slot
                                .reasoning_summary_index
                                .is_some_and(|prev| prev != next_idx)
                                && !slot.text.is_empty()
                                && !slot.text.ends_with("\n\n")
                            {
                                if slot.text.ends_with('\n') {
                                    out.push('\n');
                                } else {
                                    out.push_str("\n\n");
                                }
                            }
                            slot.reasoning_summary_index = Some(next_idx);
                        }
                        out.push_str(delta);
                        slot.text.push_str(&out);
                        (slot.index, out)
                    };
                    events.push(LlmEvent::ReasoningDelta {
                        index,
                        delta: emitted_delta,
                    });
                }
            }
            "response.function_call_arguments.delta" => {
                let item_id = value
                    .get("item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("call");
                let delta = value
                    .get("delta")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if !delta.is_empty() {
                    let (index, call_id) = {
                        let slot = self.slot(item_id);
                        if slot.tool_done {
                            return Ok(events);
                        }
                        slot.kind = SlotKind::FunctionCall;
                        slot.args.push_str(delta);
                        (
                            slot.index,
                            slot.call_id
                                .clone()
                                .unwrap_or_else(|| ToolCallId::new(item_id)),
                        )
                    };
                    events.push(LlmEvent::ToolInputDelta {
                        index,
                        call_id,
                        delta: delta.to_owned(),
                    });
                }
            }
            "response.function_call_arguments.done" => {
                let item_id = value
                    .get("item_id")
                    .and_then(Value::as_str)
                    .unwrap_or("call");
                if let Some(arguments) = value.get("arguments").and_then(Value::as_str) {
                    // Prefer arguments from the end event until the item is
                    // closed. Only the response terminal releases ToolCall.
                    let slot = self.slot(item_id);
                    if !slot.tool_done {
                        slot.kind = SlotKind::FunctionCall;
                        slot.args = arguments.to_owned();
                    }
                }
            }
            "response.completed"
                if value.pointer("/response/status").and_then(Value::as_str)
                    == Some("incomplete") =>
            {
                self.incomplete(&value, &mut events);
            }
            "response.completed" => {
                match value.pointer("/response/status").and_then(Value::as_str) {
                    None | Some("completed") => self.completed(&value, &mut events),
                    Some("cancelled" | "canceled") => {
                        self.terminal_usage(&value, &mut events);
                        self.slots.clear();
                        events.push(LlmEvent::Done {
                            stop: StopReason::Aborted,
                        });
                    }
                    Some(_) => {
                        self.terminal_usage(&value, &mut events);
                        self.slots.clear();
                        events.push(LlmEvent::Error(LlmError::new(
                            ErrorKind::InvalidRequest,
                            "openai-responses: completion event carried a non-complete status",
                        )));
                    }
                }
            }
            "response.incomplete" => self.incomplete(&value, &mut events),
            "response.failed" => {
                let message = value
                    .pointer("/response/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("openai-responses: response failed");
                let code = value
                    .pointer("/response/error/code")
                    .and_then(Value::as_str);
                return Err(LlmError::classify_frame(
                    ErrorKind::ServerError,
                    message,
                    code,
                ));
            }
            "error" => {
                let message = value
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("openai-responses: stream error");
                let code = value.get("code").and_then(Value::as_str);
                return Err(LlmError::classify_frame(
                    ErrorKind::ServerError,
                    message,
                    code,
                ));
            }
            "response.cancelled" | "response.canceled" => {
                self.terminal_usage(&value, &mut events);
                self.slots.clear();
                events.push(LlmEvent::Done {
                    stop: StopReason::Aborted,
                });
            }
            _ => {}
        }

        Ok(events)
    }

    fn finish(&mut self) -> Result<Vec<LlmEvent>, LlmError> {
        if self.done {
            return Ok(Vec::new());
        }

        let mut events = Vec::new();
        let mut slots: Vec<_> = std::mem::take(&mut self.slots).into_values().collect();
        slots.sort_by_key(|slot| slot.index);

        for slot in slots {
            match slot.kind {
                SlotKind::Message if !slot.text_done && !slot.text.is_empty() => {
                    events.push(LlmEvent::TextEnd {
                        index: slot.index,
                        text: slot.text,
                    });
                }
                SlotKind::Reasoning if !slot.reasoning_done && !slot.text.is_empty() => {
                    events.push(LlmEvent::ReasoningEnd {
                        index: slot.index,
                        text: slot.text,
                        signature: None,
                    });
                }
                _ => {}
            }
        }

        if !self.saw_usage {
            events.push(LlmEvent::Usage(self.usage));
        }
        events.push(LlmEvent::Error(LlmError::new(
            ErrorKind::Network,
            "openai-responses: stream ended without a confirmed response terminal",
        )));
        self.done = true;
        Ok(events)
    }
}

fn is_refusal_item(item: &Value) -> bool {
    item.get("content")
        .and_then(Value::as_array)
        .is_some_and(|parts| {
            parts
                .iter()
                .any(|part| part.get("type").and_then(Value::as_str) == Some("refusal"))
        })
}

/// Rebuilds a reasoning input item from a stored signature.
///
/// Responses hands back an opaque `encrypted_content` blob, an item id, and a
/// required `summary` array. All three are kept in the canonical `signature` as
/// JSON so a `store: false` transcript can be replayed without server-side
/// state; older signatures without `summary` fall back to `text` or `[]`.
fn reasoning_item(text: Option<&str>, signature: &str) -> Value {
    if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(signature) {
        if let Some(encrypted) = object.get("encrypted_content").and_then(Value::as_str) {
            let mut item = json!({
                "type": "reasoning",
                "encrypted_content": encrypted,
                "summary": summary_parts(text, object.get("summary")),
            });
            if let Some(id) = object.get("id").and_then(Value::as_str) {
                item["id"] = json!(id);
            }
            return item;
        }
    }
    json!({
        "type": "reasoning",
        "encrypted_content": signature,
        "summary": summary_parts(text, None),
    })
}

fn summary_parts(text: Option<&str>, stored_summary: Option<&Value>) -> Value {
    if let Some(Value::Array(parts)) = stored_summary {
        let valid: Vec<Value> = parts
            .iter()
            .filter_map(|part| {
                let text = part.get("text").and_then(Value::as_str)?;
                let kind = part
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("summary_text");
                Some(json!({
                    "type": kind,
                    "text": text,
                }))
            })
            .collect();
        if !valid.is_empty() || parts.is_empty() {
            return Value::Array(valid);
        }
    }
    match text.filter(|t| !t.is_empty()) {
        Some(t) => json!([{"type": "summary_text", "text": t}]),
        None => json!([]),
    }
}

fn parse_usage(value: &Value) -> Usage {
    Usage {
        input_tokens: value
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: value
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_read_tokens: value
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_write_tokens: value
            .pointer("/input_tokens_details/cache_write_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        reasoning_tokens: value
            .pointer("/output_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    }
}

fn invalid(message: impl Into<String>) -> LlmError {
    LlmError::new(ErrorKind::InvalidRequest, message)
}

fn flush_assistant(input: &mut Vec<Value>, blocks: &mut Vec<Value>) {
    if !blocks.is_empty() {
        input.push(json!({
            "role": "assistant",
            "content": Value::Array(std::mem::take(blocks))
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_llm_types::{Message, Part, ProviderId, Source, ToolSpec};

    use crate::protocol::MAX_JSON_DEPTH;

    /// Far past any sensible limit, and past serde_json's own parser limit.
    const DEEP: usize = 10_000;

    fn responses() -> OpenAiResponses {
        OpenAiResponses::new(Compat::for_protocol(ProtocolId::OpenAiResponses))
    }

    fn request_with(messages: Vec<Message>) -> Request {
        Request::new("test-model").messages(messages)
    }

    fn nested_value(depth: usize) -> Value {
        let mut value = Value::Null;
        for _ in 0..depth {
            let mut object = Map::new();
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
            protocol: ProtocolId::OpenAiResponses,
            provider: ProviderId::from("test"),
            model: ModelId::new("test-model"),
        }
    }

    #[test]
    fn an_image_part_becomes_an_input_image_with_its_detail() {
        let message = Message::new(Role::User)
            .with_part(Part::text("look"))
            .with_part(Part::image_with_detail(
                "image/png",
                "iVBORw0KGgo=",
                Some("high".to_owned()),
            ));
        let encoded = responses()
            .encode(&request_with(vec![message]))
            .expect("the image encodes");

        let content = &encoded.body["input"][0]["content"];
        assert_eq!(content[0]["type"], "input_text");
        assert_eq!(content[1]["type"], "input_image");
        assert_eq!(
            content[1]["image_url"],
            "data:image/png;base64,iVBORw0KGgo="
        );
        assert_eq!(content[1]["detail"], "high");
    }

    #[test]
    fn encode_rejects_deeply_nested_tool_schema() {
        let mut request = request_with(vec![Message::user("hi")]);
        request.tools = vec![ToolSpec {
            name: "deep".to_owned(),
            description: String::new(),
            input_schema: nested_value(DEEP),
        }];

        let error = responses()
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

        let error = responses()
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

        let encoded = responses()
            .encode(&request)
            .expect("nesting at the limit is allowed");
        assert!(encoded.body["tools"][0]["parameters"].is_object());
    }

    #[test]
    fn decode_rejects_deeply_nested_frame() {
        let frame = format!(
            r#"{{"type":"response.created","data":{}}}"#,
            nested_json(DEEP)
        );

        let error = responses()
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
        let frame = format!(
            r#"{{"type":"response.created","data":{}}}"#,
            nested_json(MAX_JSON_DEPTH - 1)
        );

        let events = responses()
            .decoder()
            .frame(&frame)
            .expect("nesting at the limit is allowed");
        assert!(matches!(events.first(), Some(LlmEvent::Start { .. })));
    }

    #[test]
    fn a_reasoning_item_without_a_blob_warns_once() {
        let mut decoder = responses().decoder();
        let done = |id: &str| {
            format!(
                r#"{{"type":"response.output_item.done","item":{{"type":"reasoning","id":"{id}","summary":[{{"type":"summary_text","text":"thinking"}}]}}}}"#
            )
        };

        let mut events = Vec::new();
        for id in ["rs_1", "rs_2"] {
            events.extend(decoder.frame(&done(id)).expect("the frame decodes"));
        }

        let warnings: Vec<&String> = events
            .iter()
            .filter_map(|event| match event {
                LlmEvent::Warning(message) => Some(message),
                _ => None,
            })
            .collect();
        assert_eq!(warnings.len(), 1, "{events:?}");
        assert!(
            warnings[0].contains("cannot be replayed statelessly"),
            "{}",
            warnings[0]
        );

        let signatures: Vec<Option<String>> = events
            .iter()
            .filter_map(|event| match event {
                LlmEvent::ReasoningEnd { signature, .. } => Some(signature.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(signatures.len(), 2, "{events:?}");
        assert!(signatures.iter().all(Option::is_none));
    }

    #[test]
    fn a_failed_response_with_a_context_code_is_context_overflow() {
        let frame = r#"{"type":"response.failed","response":{"status":"failed","error":{"code":"context_length_exceeded","message":"Your input exceeds the context window of this model."}}}"#;
        let error = responses()
            .decoder()
            .frame(frame)
            .expect_err("a failed response stops the stream");
        assert_eq!(error.kind, ErrorKind::ContextOverflow);
        assert_eq!(
            error.provider_code.as_deref(),
            Some("context_length_exceeded")
        );
        assert!(!error.is_retryable());
    }

    #[test]
    fn a_top_level_error_frame_is_classified_by_message_too() {
        let frame = r#"{"type":"error","code":"invalid_request_error","message":"input is too long for the requested model"}"#;
        let error = responses()
            .decoder()
            .frame(frame)
            .expect_err("an error frame stops the stream");
        assert_eq!(error.kind, ErrorKind::ContextOverflow);

        let ordinary = responses()
            .decoder()
            .frame(r#"{"type":"error","code":"server_error","message":"upstream exploded"}"#)
            .expect_err("an error frame stops the stream");
        assert_eq!(ordinary.kind, ErrorKind::ServerError);
        assert!(ordinary.is_retryable());
    }

    #[test]
    fn replayed_reasoning_items_always_include_summary() {
        let mut decoder = responses().decoder();
        let frame_empty = r#"{"type":"response.output_item.done","item":{"id":"rs_empty","type":"reasoning","encrypted_content":"enc_empty","summary":[]}}"#;
        let frame_with_text = r#"{"type":"response.output_item.done","item":{"id":"rs_text","type":"reasoning","encrypted_content":"enc_text","summary":[{"type":"summary_text","text":"step one"},{"type":"summary_text","text":"step two"}]}}"#;

        let mut sigs = Vec::new();
        for frame in [frame_empty, frame_with_text] {
            for event in decoder.frame(frame).expect("frame decodes") {
                if let LlmEvent::ReasoningEnd {
                    text, signature, ..
                } = event
                {
                    sigs.push((text, signature.expect("encrypted_content present")));
                }
            }
        }
        assert_eq!(sigs.len(), 2);

        let assistant = Message::new(Role::Assistant)
            .with_part(Part::reasoning(
                sigs[0].0.clone(),
                Some(sigs[0].1.clone()),
                source(),
            ))
            .with_part(Part::reasoning(
                sigs[1].0.clone(),
                Some(sigs[1].1.clone()),
                source(),
            ))
            // Legacy signatures stored before `summary` was captured still get `summary`.
            .with_part(Part::reasoning(
                "",
                Some(r#"{"id":"rs_legacy_empty","encrypted_content":"enc_legacy_1"}"#.to_owned()),
                source(),
            ))
            .with_part(Part::reasoning(
                "legacy summary",
                Some(r#"{"id":"rs_legacy_text","encrypted_content":"enc_legacy_2"}"#.to_owned()),
                source(),
            ))
            .with_part(Part::redacted_reasoning("enc_redacted", source()));

        let encoded = responses()
            .encode(&request_with(vec![assistant]))
            .expect("reasoning items encode");
        let input = encoded.body["input"].as_array().expect("input array");
        assert_eq!(input.len(), 5);

        assert_eq!(
            input[0],
            json!({
                "type": "reasoning",
                "id": "rs_empty",
                "encrypted_content": "enc_empty",
                "summary": []
            })
        );
        assert_eq!(
            input[1],
            json!({
                "type": "reasoning",
                "id": "rs_text",
                "encrypted_content": "enc_text",
                "summary": [
                    {"type": "summary_text", "text": "step one"},
                    {"type": "summary_text", "text": "step two"}
                ]
            })
        );
        assert_eq!(
            input[2],
            json!({
                "type": "reasoning",
                "id": "rs_legacy_empty",
                "encrypted_content": "enc_legacy_1",
                "summary": []
            })
        );
        assert_eq!(
            input[3],
            json!({
                "type": "reasoning",
                "id": "rs_legacy_text",
                "encrypted_content": "enc_legacy_2",
                "summary": [{"type": "summary_text", "text": "legacy summary"}]
            })
        );
        assert_eq!(
            input[4],
            json!({
                "type": "reasoning",
                "encrypted_content": "enc_redacted",
                "summary": []
            })
        );
    }

    #[test]
    fn reasoning_summary_parts_are_separated_by_blank_lines() {
        let mut decoder = responses().decoder();
        let frames = [
            r#"{"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":0,"delta":"**Reading task memory**"}"#,
            r#"{"type":"response.reasoning_summary_text.delta","item_id":"rs_1","summary_index":1,"delta":"**Setting task steps**"}"#,
            r#"{"type":"response.output_item.done","item":{"id":"rs_1","type":"reasoning","encrypted_content":"enc_1","summary":[{"type":"summary_text","text":"**Reading task memory**"},{"type":"summary_text","text":"**Setting task steps**"}]}}"#,
        ];

        let mut streamed = String::new();
        let mut ended = None;
        for frame in frames {
            for event in decoder.frame(frame).expect("frame decodes") {
                match event {
                    LlmEvent::ReasoningDelta { delta, .. } => streamed.push_str(&delta),
                    LlmEvent::ReasoningEnd { text, .. } => ended = Some(text),
                    _ => {}
                }
            }
        }
        assert_eq!(
            streamed,
            "**Reading task memory**\n\n**Setting task steps**"
        );
        assert_eq!(
            ended.as_deref(),
            Some("**Reading task memory**\n\n**Setting task steps**")
        );

        let mut fallback_decoder = responses().decoder();
        let mut fallback_text = None;
        for event in fallback_decoder
            .frame(r#"{"type":"response.output_item.done","item":{"id":"rs_2","type":"reasoning","encrypted_content":"enc_2","summary":[{"type":"summary_text","text":"first part"},{"type":"summary_text","text":"second part"}]}}"#)
            .expect("frame decodes")
        {
            if let LlmEvent::ReasoningEnd { text, .. } = event {
                fallback_text = Some(text);
            }
        }
        assert_eq!(fallback_text.as_deref(), Some("first part\n\nsecond part"));
    }

    #[test]
    fn reasoning_capable_model_requests_encrypted_content_even_without_explicit_effort() {
        let mut compat = Compat::for_protocol(ProtocolId::OpenAiResponses);
        compat.supports_reasoning = true;
        let proto = OpenAiResponses::new(compat);

        let encoded = proto
            .encode(&request_with(vec![Message::user("hi")]))
            .expect("request encodes");
        assert_eq!(
            encoded.body.get("include"),
            Some(&json!(["reasoning.encrypted_content"]))
        );
        assert!(encoded.body.get("reasoning").is_none());

        // Explicit `ReasoningEffort::None` opts out of encrypted reasoning.
        let encoded_none = proto
            .encode(
                &request_with(vec![Message::user("hi")])
                    .reasoning(keel_llm_types::ReasoningEffort::None),
            )
            .expect("request encodes");
        assert!(encoded_none.body.get("include").is_none());
        assert_eq!(
            encoded_none.body.get("reasoning"),
            Some(&json!({"effort": "none"}))
        );
    }

    #[test]
    fn explicit_prompt_cache_key_overrides_derived_hash() {
        let encoded = responses()
            .encode(&request_with(vec![Message::user("hi")]).prompt_cache_key("keel-grok-chat-42"))
            .expect("request encodes");
        assert_eq!(
            encoded.body.get("prompt_cache_key"),
            Some(&json!("keel-grok-chat-42"))
        );
    }
}
