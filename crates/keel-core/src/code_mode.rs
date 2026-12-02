//! Programmatic tool calling ("code mode") powered by a sandboxed JavaScript
//! (`boa_engine`) interpreter.
//!
//! Scripts run on a blocking worker with strict loop, recursion, stack, memory,
//! child-call, and wall-clock limits. Dynamic code generation (`eval`,
//! `Function`) is disabled, and the interpreter has no direct filesystem,
//! process, or network access; every tool action goes through the host bridge
//! and its normal permission, hook, sandbox, and plan-mode checks.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use boa_engine::builtins::promise::PromiseState;
use boa_engine::context::{ContextBuilder, HostHooks};
use boa_engine::object::ObjectInitializer;
use boa_engine::object::builtins::{JsArray, JsPromise};
use boa_engine::property::{Attribute, PropertyKey};
use boa_engine::realm::Realm;
use boa_engine::{
    Context, JsError, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, Script,
    Source,
};
use keel_llm_types::ToolSpec;
use keel_tools::{ToolOutcome, tool_spec, truncate_output};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::subagent::AGENT_TOOL_NAME;
use crate::working_memory::CommandFact;

pub(crate) const SCRIPT: &str = "script";
pub(crate) const CATALOG: &str = "script_tools";
pub(crate) const MAX_CALLS: usize = 24;
pub(crate) const MAX_BATCH: usize = 8;
pub(crate) const MAX_TOOL_BYTES: usize = 32 * 1024;
pub(crate) const MAX_RESULT_BYTES: usize = 16 * 1024;
pub(crate) const MAX_CODE_BYTES: usize = 32 * 1024;
const MAX_ARG_BYTES: usize = 128 * 1024;
const MAX_LOG_BYTES: usize = 32 * 1024;
const MAX_JSON_DEPTH: usize = 16;
const LOOP_ITERATION_LIMIT: u64 = 50_000;
const RECURSION_LIMIT: usize = 64;
const STACK_SIZE_LIMIT: usize = 1024;
pub(crate) const TIMEOUT: Duration = Duration::from_secs(120);

/// Model-facing tool interface. `Direct` stays the `Harness::new` default for
/// library callers and recorded eval cassettes; `keel chat` defaults new
/// sessions to `CodeV1`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolMode {
    #[default]
    Direct,
    CodeV1,
}

/// Auxiliary audit record for a tool call executed inside `script`. Raw child
/// arguments and outputs stay out of the session log; only bounded file paths
/// and command summaries needed to reconstruct compaction working memory are
/// kept.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptToolRecord {
    pub parent_call_id: String,
    pub call_id: String,
    pub name: String,
    pub is_error: bool,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<CommandFact>,
}

/// Tools that stay native top-level model tools in code mode instead of folding
/// into `script`.
pub(crate) fn stays_native(name: &str) -> bool {
    matches!(
        name,
        SCRIPT | CATALOG | "view_image" | "skill" | AGENT_TOOL_NAME
    ) || name.starts_with("keel-ui__")
}

fn builtin_signature(name: &str) -> Option<&'static str> {
    match name {
        "read" => Some("read({ path, offset?, limit? })"),
        "glob" => Some("glob({ pattern, path?, max_results? })"),
        "search" => Some(
            "search({ pattern, path?, glob?, case_sensitive?, max_results?, context?, before?, after? })",
        ),
        "write" => Some("write({ path, content })"),
        "edit" => Some("edit({ path, old_string, new_string, replace_all? })"),
        "apply_patch" => Some("apply_patch({ patch /* unified diff ---/+++/@@ */ })"),
        "bash" => Some("bash({ command, workdir?, timeout_ms? })"),
        "jobs" => Some(
            "jobs({ action: \"start\"|\"poll\"|\"wait\"|\"kill\"|\"list\", command?, workdir?, timeout_ms?, job?, offset?, view?, max_bytes? })",
        ),
        "web_search" => Some("web_search({ query, max_results?, search_depth?, topic?, days? })"),
        "web_fetch" => Some("web_fetch({ url, offset?, max_chars?, raw? })"),
        _ => None,
    }
}

pub(crate) fn specs(tools: &[ToolSpec]) -> Vec<ToolSpec> {
    let mut signatures = Vec::with_capacity(tools.len());
    let mut extra_names = Vec::new();
    for tool in tools {
        if let Some(sig) = builtin_signature(&tool.name) {
            signatures.push(sig);
        } else {
            extra_names.push(tool.name.as_str());
        }
    }
    let mut surface = String::new();
    if !signatures.is_empty() {
        surface.push_str("Built-in signatures: ");
        surface.push_str(&signatures.join("; "));
        surface.push('.');
    }
    if !extra_names.is_empty() {
        if !surface.is_empty() {
            surface.push(' ');
        }
        surface.push_str("Additional tools (inspect schema with `script_tools`): ");
        surface.push_str(&extra_names.join(", "));
        surface.push('.');
    }
    let footer = if extra_names.is_empty() {
        "Check `r.is_error` on results, and filter or summarize large outputs in JS before \
         returning."
    } else {
        "Check `r.is_error` on results, filter or summarize large outputs in JS before \
         returning, and call `script_tools` when you need full parameter schemas or tool \
         details."
    };

    let mut advertised = vec![tool_spec(
        SCRIPT,
        format!(
            "Run a bounded JavaScript (ECMAScript) program to call and compose \
             workspace tools without extra model round-trips. No `import`, `require`, `eval`, \
             or `fetch`; `tool` and `batch` execute synchronously (top-level `await` is also \
             accepted).\n\
             API:\n\
             - `tool(name, args = {{}})` (or `tools.<name>(args)`) -> `{{ text, is_error, ok }}`\n\
             - `batch([{{ name, args }}, ...])` -> array of `{{ text, is_error, ok }}` in input \
               order (1..={MAX_BATCH} calls; read-only calls run concurrently; up to \
               {MAX_CALLS} child calls per script)\n\
             - `console.log(...)` / `print(...)` appends output lines; a final expression or \
               top-level `return value` is also returned.\n\
             {surface}\n\
             {footer}"
        ),
        json!({
            "type": "object",
            "properties": {
                "code": {
                    "type": "string",
                    "description": "JavaScript source code to execute."
                },
                "label": {
                    "type": "string",
                    "description": "Required short plain-language progress label describing what you are doing (3-8 words, present participle, no raw commands or paths, no trailing dots)."
                }
            },
            "required": ["code", "label"],
            "additionalProperties": false
        }),
    )];
    if !extra_names.is_empty() {
        advertised.push(tool_spec(
            CATALOG,
            "Return names, descriptions, and JSON input schemas of the tools available inside \
             `script`. Omit `name` to list all available tool names, or pass `name` to inspect \
             one tool's full schema.",
            json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Exact tool name to inspect, or omit to list names."
                    },
                    "label": {
                        "type": "string",
                        "description": "Required short plain-language progress label describing what you are doing (3-8 words, present participle, no raw commands or paths, no trailing dots)."
                    }
                },
                "required": ["label"],
                "additionalProperties": false
            }),
        ));
    }
    advertised
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Invocation {
    pub name: String,
    #[serde(default = "empty_object")]
    pub args: Value,
}

fn empty_object() -> Value {
    Value::Object(Map::new())
}

pub(crate) struct Request {
    pub calls: Vec<Invocation>,
    pub reply: oneshot::Sender<Vec<ToolOutcome>>,
}

struct BridgeState {
    send: mpsc::Sender<Request>,
    cancel: CancellationToken,
    deadline: Instant,
    logs: String,
    logs_truncated: bool,
}

thread_local! {
    static BRIDGE: RefCell<Option<BridgeState>> = const { RefCell::new(None) };
}

struct BridgeGuard;

impl Drop for BridgeGuard {
    fn drop(&mut self) {
        BRIDGE.with(|cell| {
            *cell.borrow_mut() = None;
        });
    }
}

struct SandboxHooks;

impl HostHooks for SandboxHooks {
    fn ensure_can_compile_strings(
        &self,
        _realm: Realm,
        _parameters: &[JsString],
        _body: &JsString,
        _direct: bool,
        _context: &mut Context,
    ) -> JsResult<()> {
        Err(JsNativeError::eval()
            .with_message("eval and Function constructor are disabled in script")
            .into())
    }
}

pub(crate) fn execute(
    code: &str,
    tool_names: &[String],
    send: mpsc::Sender<Request>,
    cancel: CancellationToken,
    deadline: Instant,
) -> Result<String, String> {
    BRIDGE.with(|cell| {
        *cell.borrow_mut() = Some(BridgeState {
            send,
            cancel,
            deadline,
            logs: String::new(),
            logs_truncated: false,
        });
    });
    let _guard = BridgeGuard;

    let mut context = ContextBuilder::new()
        .host_hooks(&SandboxHooks)
        .build()
        .map_err(|error| error.to_string())?;
    context
        .runtime_limits_mut()
        .set_loop_iteration_limit(LOOP_ITERATION_LIMIT);
    context
        .runtime_limits_mut()
        .set_recursion_limit(RECURSION_LIMIT);
    context
        .runtime_limits_mut()
        .set_stack_size_limit(STACK_SIZE_LIMIT);

    register_globals(&mut context, tool_names).map_err(|error| format_js_error(&error))?;

    let script = parse_user_script(code, &mut context).map_err(|error| format_js_error(&error))?;
    let mut value = script
        .evaluate(&mut context)
        .map_err(|error| format_js_error(&error))?;

    if let Some(obj) = value.as_object()
        && let Ok(promise) = JsPromise::from_object(obj.clone())
    {
        context.run_jobs();
        value = match promise.state() {
            PromiseState::Fulfilled(resolved) => resolved,
            PromiseState::Rejected(reason) => {
                return Err(format_js_error(&JsError::from_opaque(reason)));
            }
            PromiseState::Pending => {
                return Err("script returned an unresolved Promise".to_owned());
            }
        };
    }

    check_active().map_err(|error| format_js_error(&error))?;

    let rendered_value = render_completion(&value, &mut context)?;
    let logs = BRIDGE.with(|cell| {
        cell.borrow_mut()
            .as_mut()
            .map(|state| std::mem::take(&mut state.logs))
            .unwrap_or_default()
    });

    let logs_trimmed = logs.trim_end_matches('\n');
    match (!logs_trimmed.is_empty(), rendered_value) {
        (true, Some(val)) if !val.is_empty() => Ok(format!("{logs_trimmed}\n{val}")),
        (true, _) => Ok(logs_trimmed.to_owned()),
        (false, Some(val)) => Ok(val),
        (false, None) => Ok(String::new()),
    }
}

/// Parses `code` as a standard ECMAScript `Script`. If parsing fails with a
/// syntax error (for example because the model wrote a top-level `return ...`
/// or `await ...`), retries wrapped in an async IIFE
/// `(async function () {\n...\n})()` so expression-style scripts, top-level
/// `return`, and top-level `await` all work naturally.
fn parse_user_script(code: &str, context: &mut Context) -> JsResult<Script> {
    match Script::parse(Source::from_bytes(code.as_bytes()), None, context) {
        Ok(script) => Ok(script),
        Err(original_err) => {
            let async_wrapped = format!("(async function () {{\n{code}\n}})()");
            match Script::parse(Source::from_bytes(async_wrapped.as_bytes()), None, context) {
                Ok(script) => Ok(script),
                Err(_) => Err(original_err),
            }
        }
    }
}

fn register_globals(context: &mut Context, tool_names: &[String]) -> JsResult<()> {
    context.register_global_callable(
        JsString::from("tool"),
        2,
        NativeFunction::from_fn_ptr(js_tool),
    )?;
    context.register_global_callable(
        JsString::from("call"),
        2,
        NativeFunction::from_fn_ptr(js_tool),
    )?;
    context.register_global_callable(
        JsString::from("batch"),
        1,
        NativeFunction::from_fn_ptr(js_batch),
    )?;
    context.register_global_callable(
        JsString::from("print"),
        1,
        NativeFunction::from_fn_ptr(js_log),
    )?;

    let console = ObjectInitializer::new(context)
        .function(
            NativeFunction::from_fn_ptr(js_log),
            JsString::from("log"),
            1,
        )
        .function(
            NativeFunction::from_fn_ptr(js_log),
            JsString::from("info"),
            1,
        )
        .function(
            NativeFunction::from_fn_ptr(js_log),
            JsString::from("warn"),
            1,
        )
        .function(
            NativeFunction::from_fn_ptr(js_log),
            JsString::from("error"),
            1,
        )
        .build();
    context.register_global_property(
        JsString::from("console"),
        console,
        Attribute::WRITABLE | Attribute::CONFIGURABLE,
    )?;

    // Install `tools.<name>(args)` convenience wrappers for every in-scope tool.
    let names_json = Value::Array(
        tool_names
            .iter()
            .cloned()
            .map(Value::String)
            .collect::<Vec<_>>(),
    );
    let js_names = JsValue::from_json(&names_json, context)?;
    context.register_global_property(
        JsString::from("__keel_tool_names"),
        js_names,
        Attribute::CONFIGURABLE,
    )?;
    let bootstrap = r#"
        (function () {
            const ns = {};
            for (const name of __keel_tool_names) {
                ns[name] = function (args) {
                    return tool(name, args);
                };
            }
            Object.freeze(ns);
            Object.defineProperty(globalThis, "tools", {
                value: ns,
                writable: true,
                enumerable: false,
                configurable: true
            });
            delete globalThis.__keel_tool_names;
        })();
    "#;
    let init = Script::parse(Source::from_bytes(bootstrap.as_bytes()), None, context)?;
    init.evaluate(context)?;
    Ok(())
}

fn check_active() -> JsResult<()> {
    BRIDGE.with(|cell| {
        let borrow = cell.borrow();
        let Some(state) = borrow.as_ref() else {
            return Err(JsNativeError::runtime_limit()
                .with_message("script bridge unavailable")
                .into());
        };
        if state.cancel.is_cancelled() {
            return Err(JsNativeError::runtime_limit()
                .with_message("cancelled")
                .into());
        }
        if Instant::now() >= state.deadline {
            return Err(JsNativeError::runtime_limit()
                .with_message("deadline reached")
                .into());
        }
        Ok(())
    })
}

fn js_tool(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    check_active()?;
    let Some(name_val) = args.first() else {
        return Err(JsNativeError::typ()
            .with_message("tool(name, args) requires a tool name string")
            .into());
    };
    let Some(name_js) = name_val.as_string() else {
        return Err(JsNativeError::typ()
            .with_message("tool name must be a string")
            .into());
    };
    let name = name_js.to_std_string_escaped();
    let json_args = match args.get(1) {
        None | Some(JsValue::Undefined) => empty_object(),
        Some(other) => js_to_json(other, context, 0)?.unwrap_or_else(empty_object),
    };
    if !json_args.is_object() {
        return Err(JsNativeError::typ()
            .with_message("tool arguments must be a plain object")
            .into());
    }
    let mut outcomes = invoke_host(vec![Invocation {
        name,
        args: json_args,
    }])?;
    let outcome = outcomes.pop().ok_or_else(|| {
        JsError::from_native(JsNativeError::runtime_limit().with_message("missing tool result"))
    })?;
    outcome_to_js(outcome, context)
}

fn js_batch(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    check_active()?;
    let Some(first) = args.first() else {
        return Err(JsNativeError::typ()
            .with_message("batch([...]) requires an array of 1 to 8 calls")
            .into());
    };
    let Some(array_obj) = first.as_object().filter(|obj| obj.is_array()) else {
        return Err(JsNativeError::typ()
            .with_message("batch([...]) requires an array of { name, args } objects")
            .into());
    };
    let array = JsArray::from_object(array_obj.clone())?;
    let len = array.length(context)?;
    if len == 0 || len > MAX_BATCH as u64 {
        return Err(JsNativeError::range()
            .with_message(format!("batch needs 1 to {MAX_BATCH} calls, got {len}"))
            .into());
    }
    let mut calls = Vec::with_capacity(len as usize);
    for idx in 0..len {
        let entry = array.at(idx as i64, context)?;
        let entry_json = js_to_json(&entry, context, 0)?.ok_or_else(|| {
            JsError::from_native(
                JsNativeError::typ().with_message("each batch entry must be an object"),
            )
        })?;
        let invocation: Invocation = serde_json::from_value(entry_json).map_err(|error| {
            JsError::from_native(
                JsNativeError::typ()
                    .with_message(format!("invalid batch entry at index {idx}: {error}")),
            )
        })?;
        calls.push(invocation);
    }
    let outcomes = invoke_host(calls)?;
    let rendered: Vec<Value> = outcomes.into_iter().map(outcome_to_json).collect();
    JsValue::from_json(&Value::Array(rendered), context)
}

fn js_log(_this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    check_active()?;
    let mut parts = Vec::with_capacity(args.len());
    for arg in args {
        parts.push(format_log_arg(arg, context)?);
    }
    let line = parts.join(" ");
    BRIDGE.with(|cell| {
        if let Some(state) = cell.borrow_mut().as_mut() {
            if state.logs_truncated {
                return;
            }
            let remaining = MAX_LOG_BYTES.saturating_sub(state.logs.len());
            if remaining == 0 {
                state.logs_truncated = true;
                return;
            }
            if !state.logs.is_empty() {
                state.logs.push('\n');
            }
            if line.len() <= remaining {
                state.logs.push_str(&line);
            } else {
                let mut cut = remaining;
                while !line.is_char_boundary(cut) {
                    cut -= 1;
                }
                state.logs.push_str(&line[..cut]);
                state.logs_truncated = true;
            }
        }
    });
    Ok(JsValue::Undefined)
}

fn invoke_host(calls: Vec<Invocation>) -> JsResult<Vec<ToolOutcome>> {
    for call in &calls {
        if call.name.trim().is_empty() || call.name.len() > 128 {
            return Err(JsNativeError::typ()
                .with_message("each call needs a non-empty tool name of at most 128 bytes")
                .into());
        }
        if !call.args.is_object() {
            return Err(JsNativeError::typ()
                .with_message("each call's `args` must be a JSON object")
                .into());
        }
        let serialized_len = serde_json::to_vec(&call.args)
            .map(|bytes| bytes.len())
            .unwrap_or(usize::MAX);
        if serialized_len > MAX_ARG_BYTES {
            return Err(JsNativeError::range()
                .with_message(format!(
                    "tool arguments for `{}` exceed the {MAX_ARG_BYTES}-byte limit",
                    call.name
                ))
                .into());
        }
    }

    let sender = BRIDGE.with(|cell| cell.borrow().as_ref().map(|state| state.send.clone()));
    let Some(sender) = sender else {
        return Err(JsNativeError::runtime_limit()
            .with_message("script stopped")
            .into());
    };

    let (reply, receive) = oneshot::channel();
    sender
        .blocking_send(Request { calls, reply })
        .map_err(|_| JsNativeError::runtime_limit().with_message("script stopped"))?;
    receive.blocking_recv().map_err(|_| {
        JsNativeError::runtime_limit()
            .with_message("script stopped")
            .into()
    })
}

fn outcome_to_json(outcome: ToolOutcome) -> Value {
    let ok = !outcome.is_error;
    json!({
        "text": outcome.text,
        "is_error": outcome.is_error,
        "ok": ok,
    })
}

fn outcome_to_js(outcome: ToolOutcome, context: &mut Context) -> JsResult<JsValue> {
    JsValue::from_json(&outcome_to_json(outcome), context)
}

fn js_to_json(val: &JsValue, context: &mut Context, depth: usize) -> JsResult<Option<Value>> {
    if depth > MAX_JSON_DEPTH {
        return Err(JsNativeError::range()
            .with_message("object nesting exceeds maximum depth of 16")
            .into());
    }
    match val {
        JsValue::Undefined => Ok(None),
        JsValue::Null => Ok(Some(Value::Null)),
        JsValue::Boolean(b) => Ok(Some(Value::Bool(*b))),
        JsValue::Integer(i) => Ok(Some(Value::from(*i))),
        JsValue::Rational(f) => {
            if !f.is_finite() {
                return Err(JsNativeError::typ()
                    .with_message("non-finite number (NaN or Infinity) is not valid in JSON")
                    .into());
            }
            let num = serde_json::Number::from_f64(*f).ok_or_else(|| {
                JsNativeError::typ().with_message("could not convert number to JSON")
            })?;
            Ok(Some(Value::Number(num)))
        }
        JsValue::String(s) => Ok(Some(Value::String(s.to_std_string_escaped()))),
        JsValue::BigInt(_) => Err(JsNativeError::typ()
            .with_message("BigInt cannot be serialized to JSON")
            .into()),
        JsValue::Symbol(_) => Ok(None),
        JsValue::Object(obj) => js_object_to_json(obj, context, depth + 1).map(Some),
    }
}

fn js_object_to_json(obj: &JsObject, context: &mut Context, depth: usize) -> JsResult<Value> {
    if obj.is_callable() {
        return Err(JsNativeError::typ()
            .with_message("functions cannot be serialized to tool arguments")
            .into());
    }
    if obj.is_array() {
        let array = JsArray::from_object(obj.clone())?;
        let len = array.length(context)?;
        if len > 4096 {
            return Err(JsNativeError::range()
                .with_message("array exceeds maximum length of 4096 in tool arguments")
                .into());
        }
        let mut items = Vec::with_capacity(len as usize);
        for idx in 0..len {
            let elem = array.at(idx as i64, context)?;
            items.push(js_to_json(&elem, context, depth)?.unwrap_or(Value::Null));
        }
        return Ok(Value::Array(items));
    }

    let keys = obj.own_property_keys(context)?;
    let mut map = Map::new();
    for key in keys {
        let key_name = match &key {
            PropertyKey::String(s) => s.to_std_string_escaped(),
            PropertyKey::Index(idx) => idx.get().to_string(),
            PropertyKey::Symbol(_) => continue,
        };
        let prop_val = obj.get(key, context)?;
        if prop_val.is_callable() {
            continue;
        }
        if let Some(json_val) = js_to_json(&prop_val, context, depth)? {
            map.insert(key_name, json_val);
        }
    }
    Ok(Value::Object(map))
}

fn format_log_arg(val: &JsValue, context: &mut Context) -> JsResult<String> {
    match val {
        JsValue::String(s) => Ok(s.to_std_string_escaped()),
        JsValue::Undefined => Ok("undefined".to_owned()),
        JsValue::Null => Ok("null".to_owned()),
        JsValue::Boolean(b) => Ok(b.to_string()),
        JsValue::Integer(i) => Ok(i.to_string()),
        JsValue::Rational(f) => Ok(f.to_string()),
        _ => match js_to_json(val, context, 0) {
            Ok(Some(json_val)) => Ok(json_val.to_string()),
            _ => Ok(val
                .to_string(context)
                .map(|s| s.to_std_string_escaped())
                .unwrap_or_else(|_| "[object]".to_owned())),
        },
    }
}

fn render_completion(val: &JsValue, context: &mut Context) -> Result<Option<String>, String> {
    match val {
        JsValue::Undefined => Ok(None),
        JsValue::String(s) => Ok(Some(s.to_std_string_escaped())),
        _ => match js_to_json(val, context, 0) {
            Ok(Some(json_val)) => Ok(Some(json_val.to_string())),
            Ok(None) => Ok(None),
            Err(error) => val
                .to_string(context)
                .map(|s| Some(s.to_std_string_escaped()))
                .map_err(|_| format_js_error(&error)),
        },
    }
}

fn format_js_error(error: &JsError) -> String {
    error.to_string()
}

/// `truncate_output` is a soft budget; enforce the hard bridge limit as well.
pub(crate) fn bounded_output(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut output = truncate_output(text, limit.saturating_sub(64));
    if output.len() > limit {
        let mut boundary = limit;
        while !output.is_char_boundary(boundary) {
            boundary -= 1;
        }
        output.truncate(boundary);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_pure_js(code: &str) -> Result<String, String> {
        let (send, _recv) = mpsc::channel(1);
        execute(
            code,
            &["read".to_owned(), "bash".to_owned()],
            send,
            CancellationToken::new(),
            Instant::now() + Duration::from_secs(5),
        )
    }

    #[test]
    fn evaluates_expression_return_and_console_output() {
        assert_eq!(run_pure_js("const x = 2 + 3; `sum=${x}`").unwrap(), "sum=5");
        assert_eq!(
            run_pure_js("const items = [1, 2, 3]; return items.map(n => n * 2).join(',');")
                .unwrap(),
            "2,4,6"
        );
        assert_eq!(
            run_pure_js("console.log('step 1'); console.warn({ ok: true }); 'done'").unwrap(),
            "step 1\n{\"ok\":true}\ndone"
        );
    }

    #[test]
    fn blocks_eval_and_function_constructor() {
        let eval_err = run_pure_js("eval('1 + 1')").unwrap_err();
        assert!(eval_err.contains("disabled"), "{eval_err}");

        let fn_err = run_pure_js("new Function('return 1')()").unwrap_err();
        assert!(fn_err.contains("disabled"), "{fn_err}");
    }

    #[test]
    fn enforces_loop_limit_even_inside_try_catch() {
        let err = run_pure_js("try { while (true) {} } catch (e) {} 'escaped'").unwrap_err();
        assert!(
            err.to_ascii_lowercase().contains("limit") || err.contains("RuntimeLimit"),
            "{err}"
        );
    }

    #[test]
    fn handles_undefined_properties_without_panicking() {
        let out =
            run_pure_js("const obj = { path: 'a.txt', offset: undefined }; JSON.stringify(obj)")
                .unwrap();
        assert_eq!(out, r#"{"path":"a.txt"}"#);
    }

    #[test]
    fn accepts_top_level_await_and_surfaces_rejected_errors() {
        assert_eq!(
            run_pure_js("const x = await (2 + 3); console.log('logged'); return x * 10;").unwrap(),
            "logged\n50"
        );
        assert_eq!(
            run_pure_js("const a = await Promise.resolve('ok'); console.log(a);").unwrap(),
            "ok"
        );
        let err = run_pure_js("await Promise.resolve(); throw new Error('boom');").unwrap_err();
        assert!(err.contains("boom"), "{err}");
    }

    #[test]
    fn omits_script_tools_when_only_documented_builtins_are_in_scope() {
        let builtins_only = specs(&[
            tool_spec("read", "read", json!({})),
            tool_spec("glob", "glob", json!({})),
        ]);
        let names: Vec<_> = builtins_only.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, [SCRIPT]);
        assert!(!builtins_only[0].description.contains("script_tools"));

        let with_extra = specs(&[
            tool_spec("read", "read", json!({})),
            tool_spec("mcp__issues__list", "list issues", json!({})),
        ]);
        let names: Vec<_> = with_extra.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, [SCRIPT, CATALOG]);
        assert!(with_extra[0].description.contains("script_tools"));
    }
}
