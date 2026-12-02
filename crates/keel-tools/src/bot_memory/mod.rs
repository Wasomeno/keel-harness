//! OptMem memory tools for Keel bots (`bot_note`, `bot_recall`, `bot_zoom`, `bot_forget`).
//!
//! These tools operate strictly on a bot's isolated [`OptMemStore`] rather
//! than the workspace directory. They are not registered in
//! [`crate::builtin::registry`]; bot harnesses attach them via [`register`].

use std::sync::Arc;

use keel_llm_types::ToolSpec;
use keel_optmem::{BlockRange, OptMemError, OptMemStore};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::tool::{
    Tool, ToolContext, ToolError, ToolFuture, ToolOutcome, ToolRegistry, parse_arguments, tool_spec,
};

pub const BOT_NOTE_TOOL: &str = "bot_note";
pub const BOT_RECALL_TOOL: &str = "bot_recall";
pub const BOT_ZOOM_TOOL: &str = "bot_zoom";
pub const BOT_FORGET_TOOL: &str = "bot_forget";

/// Returns the tool names belonging to the bot memory toolset.
pub const BOT_MEMORY_TOOL_NAMES: &[&str] = &[
    BOT_NOTE_TOOL,
    BOT_RECALL_TOOL,
    BOT_ZOOM_TOOL,
    BOT_FORGET_TOOL,
];

/// Registers `bot_note`, `bot_recall`, `bot_zoom`, and `bot_forget` bound to `store`.
///
/// When `nap_notify` is provided, mutating calls (`bot_note`, `bot_forget`)
/// signal it whenever tree compression work is pending.
pub fn register(
    registry: &mut ToolRegistry,
    store: Arc<OptMemStore>,
    nap_notify: Option<Arc<Notify>>,
) {
    registry.register(BotNoteTool::new(Arc::clone(&store), nap_notify.clone()));
    registry.register(BotRecallTool::new(Arc::clone(&store)));
    registry.register(BotZoomTool::new(Arc::clone(&store)));
    registry.register(BotForgetTool::new(store, nap_notify));
}

#[derive(Clone, Debug)]
pub struct BotNoteTool {
    store: Arc<OptMemStore>,
    nap_notify: Option<Arc<Notify>>,
}

impl BotNoteTool {
    pub fn new(store: Arc<OptMemStore>, nap_notify: Option<Arc<Notify>>) -> Self {
        Self { store, nap_notify }
    }
}

#[derive(Deserialize)]
struct NoteArgs {
    text: String,
}

impl Tool for BotNoteTool {
    fn name(&self) -> &str {
        BOT_NOTE_TOOL
    }

    fn spec(&self) -> ToolSpec {
        let max_bytes = self.store.config().entry_chars;
        tool_spec(
            BOT_NOTE_TOOL,
            format!(
                "Record a durable single-line memory (at most {max_bytes} UTF-8 bytes) in this bot's \
                 append-only long-term log.\n\
                 Use when: you learn a lasting user preference, fact, constraint, decision, or outcome \
                 that should survive future conversation clears or compactions.\n\
                 Avoid: redundant restatements or multi-line blocks; tree compression runs automatically."
            ),
            json!({
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": format!("Single-line memory text, at most {max_bytes} UTF-8 bytes.")
                    }
                },
                "required": ["text"]
            }),
        )
    }

    fn summarize(&self, arguments: &Value) -> String {
        let preview = arguments
            .get("text")
            .and_then(Value::as_str)
            .map(|s| compact_preview(s, 72))
            .unwrap_or_else(|| "?".to_owned());
        format!("bot_note: {preview}")
    }

    fn execute<'a>(&'a self, arguments: Value, _context: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            let args: NoteArgs = match parse_arguments(arguments) {
                Ok(parsed) => parsed,
                Err(err) => return err.into_outcome(),
            };
            let store = Arc::clone(&self.store);
            let res = tokio::task::spawn_blocking(move || store.note(&args.text)).await;
            match res {
                Ok(Ok(receipt)) => {
                    if receipt.pending_naps > 0
                        && let Some(notify) = &self.nap_notify
                    {
                        notify.notify_one();
                    }
                    ToolOutcome::ok(format!(
                        "Saved as #{} ({}, {} total memories).",
                        receipt.id, receipt.date, receipt.total_entries
                    ))
                }
                Ok(Err(err)) => map_optmem_err(err).into_outcome(),
                Err(err) => ToolOutcome::error(format!("bot_note worker panicked: {err}")),
            }
        })
    }
}

#[derive(Clone, Debug)]
pub struct BotRecallTool {
    store: Arc<OptMemStore>,
}

impl BotRecallTool {
    pub fn new(store: Arc<OptMemStore>) -> Self {
        Self { store }
    }
}

#[derive(Deserialize)]
struct RecallArgs {
    pattern: String,
    #[serde(default)]
    max_bytes: Option<usize>,
}

impl Tool for BotRecallTool {
    fn name(&self) -> &str {
        BOT_RECALL_TOOL
    }

    fn spec(&self) -> ToolSpec {
        tool_spec(
            BOT_RECALL_TOOL,
            "Search every raw memory ever recorded in this bot's append-only log using a \
             case-insensitive regular expression.\n\
             Use when: compressed wake summaries omit an exact keyword, name, command, date, or value.\n\
             Returns: newest matching raw `#id YYYY-MM-DD text` lines within the output cap.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Case-insensitive Rust regular expression."
                    },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 256,
                        "description": "Optional byte limit for returned matches (defaults to store part_chars)."
                    }
                },
                "required": ["pattern"]
            }),
        )
    }

    fn summarize(&self, arguments: &Value) -> String {
        let pat = arguments
            .get("pattern")
            .and_then(Value::as_str)
            .unwrap_or("?");
        format!("bot_recall /{pat}/")
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn read_only(&self) -> bool {
        true
    }

    fn execute<'a>(&'a self, arguments: Value, _context: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            let args: RecallArgs = match parse_arguments(arguments) {
                Ok(parsed) => parsed,
                Err(err) => return err.into_outcome(),
            };
            let store = Arc::clone(&self.store);
            let res =
                tokio::task::spawn_blocking(move || store.recall(&args.pattern, args.max_bytes))
                    .await;
            match res {
                Ok(Ok(outcome)) => ToolOutcome::ok(outcome.rendered),
                Ok(Err(err)) => map_optmem_err(err).into_outcome(),
                Err(err) => ToolOutcome::error(format!("bot_recall worker panicked: {err}")),
            }
        })
    }
}

#[derive(Clone, Debug)]
pub struct BotZoomTool {
    store: Arc<OptMemStore>,
}

impl BotZoomTool {
    pub fn new(store: Arc<OptMemStore>) -> Self {
        Self { store }
    }
}

#[derive(Deserialize)]
struct BlockIdArgs {
    block_id: String,
}

impl Tool for BotZoomTool {
    fn name(&self) -> &str {
        BOT_ZOOM_TOOL
    }

    fn spec(&self) -> ToolSpec {
        tool_spec(
            BOT_ZOOM_TOOL,
            "Open a summary node (`#lo-hi`, such as `0-15` or `16-31`) from wake memory into its \
             two child halves, walking down the binary tree toward raw memories.",
            json!({
                "type": "object",
                "properties": {
                    "block_id": {
                        "type": "string",
                        "description": "Aligned power-of-two block id printed in wake or zoom output (e.g. `0-1` or `16-31`)."
                    }
                },
                "required": ["block_id"]
            }),
        )
    }

    fn summarize(&self, arguments: &Value) -> String {
        let id = arguments
            .get("block_id")
            .and_then(Value::as_str)
            .unwrap_or("?");
        format!("bot_zoom #{id}")
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn read_only(&self) -> bool {
        true
    }

    fn execute<'a>(&'a self, arguments: Value, _context: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            let args: BlockIdArgs = match parse_arguments(arguments) {
                Ok(parsed) => parsed,
                Err(err) => return err.into_outcome(),
            };
            let range = match BlockRange::parse_tree_id(&args.block_id) {
                Ok(r) => r,
                Err(err) => return map_optmem_err(err).into_outcome(),
            };
            let store = Arc::clone(&self.store);
            let res = tokio::task::spawn_blocking(move || store.zoom(range)).await;
            match res {
                Ok(Ok(view)) => ToolOutcome::ok(view.rendered),
                Ok(Err(err)) => map_optmem_err(err).into_outcome(),
                Err(err) => ToolOutcome::error(format!("bot_zoom worker panicked: {err}")),
            }
        })
    }
}

#[derive(Clone, Debug)]
pub struct BotForgetTool {
    store: Arc<OptMemStore>,
    nap_notify: Option<Arc<Notify>>,
}

impl BotForgetTool {
    pub fn new(store: Arc<OptMemStore>, nap_notify: Option<Arc<Notify>>) -> Self {
        Self { store, nap_notify }
    }
}

impl Tool for BotForgetTool {
    fn name(&self) -> &str {
        BOT_FORGET_TOOL
    }

    fn spec(&self) -> ToolSpec {
        tool_spec(
            BOT_FORGET_TOOL,
            "Invalidate a flawed or inaccurate summary block (`lo-hi`) and its ancestor tree \
             nodes so background compression rebuilds them cleanly. Raw entries in LOG.txt are \
             never deleted.",
            json!({
                "type": "object",
                "properties": {
                    "block_id": {
                        "type": "string",
                        "description": "Aligned power-of-two block id to drop and rebuild (e.g. `0-1` or `16-31`)."
                    }
                },
                "required": ["block_id"]
            }),
        )
    }

    fn summarize(&self, arguments: &Value) -> String {
        let id = arguments
            .get("block_id")
            .and_then(Value::as_str)
            .unwrap_or("?");
        format!("bot_forget #{id}")
    }

    fn execute<'a>(&'a self, arguments: Value, _context: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            let args: BlockIdArgs = match parse_arguments(arguments) {
                Ok(parsed) => parsed,
                Err(err) => return err.into_outcome(),
            };
            let range = match BlockRange::parse_tree_id(&args.block_id) {
                Ok(r) => r,
                Err(err) => return map_optmem_err(err).into_outcome(),
            };
            let store = Arc::clone(&self.store);
            let res = tokio::task::spawn_blocking(move || store.forget(range)).await;
            match res {
                Ok(Ok(outcome)) => {
                    if outcome.forgotten.is_empty() {
                        ToolOutcome::ok(format!("No cached summary existed at {}.", range))
                    } else {
                        if let Some(notify) = &self.nap_notify {
                            notify.notify_one();
                        }
                        ToolOutcome::ok(format!(
                            "Forgot {} cached summary block(s) starting from {}; compression will rebuild them.",
                            outcome.forgotten.len(),
                            range
                        ))
                    }
                }
                Ok(Err(err)) => map_optmem_err(err).into_outcome(),
                Err(err) => ToolOutcome::error(format!("bot_forget worker panicked: {err}")),
            }
        })
    }
}

fn map_optmem_err(err: OptMemError) -> ToolError {
    match err {
        OptMemError::InvalidInput(_)
        | OptMemError::EntryTooLong { .. }
        | OptMemError::InvalidRange(_)
        | OptMemError::InvalidRegex { .. }
        | OptMemError::OutOfBounds { .. } => ToolError::InvalidArguments(err.to_string()),
        other => ToolError::Message(other.to_string()),
    }
}

fn compact_preview(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        return flat;
    }
    let mut out: String = flat.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::ToolLimits;
    use crate::workspace::Workspace;
    use keel_optmem::OptMemConfig;
    use tokio_util::sync::CancellationToken;

    fn test_ctx(ws_dir: &std::path::Path) -> ToolContext {
        ToolContext {
            workspace: Workspace::open(ws_dir).unwrap(),
            cancel: CancellationToken::new(),
            limits: ToolLimits::default(),
            session_state: None,
            sandbox: false,
            plan_mode: false,
        }
    }

    #[tokio::test]
    async fn bot_memory_tools_register_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mem_dir = dir.path().join("bot-mem");
        let ws_dir = dir.path().join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();

        let store = Arc::new(OptMemStore::open_or_init(&mem_dir, OptMemConfig::default()).unwrap());
        let notify = Arc::new(Notify::new());
        let mut reg = ToolRegistry::new();
        register(&mut reg, Arc::clone(&store), Some(Arc::clone(&notify)));

        assert_eq!(
            reg.names(),
            vec!["bot_forget", "bot_note", "bot_recall", "bot_zoom"]
        );
        assert!(reg.get(BOT_RECALL_TOOL).unwrap().read_only());
        assert!(reg.get(BOT_ZOOM_TOOL).unwrap().read_only());
        assert!(!reg.get(BOT_NOTE_TOOL).unwrap().read_only());
        assert!(!reg.get(BOT_FORGET_TOOL).unwrap().read_only());

        let ctx = test_ctx(&ws_dir);
        let note_tool = reg.get(BOT_NOTE_TOOL).unwrap();
        let out1 = note_tool
            .execute(json!({"text": "User prefers Rust 2024"}), &ctx)
            .await;
        assert!(!out1.is_error, "{}", out1.text);
        let out2 = note_tool
            .execute(json!({"text": "Never use unsafe code"}), &ctx)
            .await;
        assert!(!out2.is_error, "{}", out2.text);

        // Compress block 0-1 so zoom and forget have a tree summary to inspect.
        let task = store.next_nap().unwrap().unwrap();
        store
            .commit_nap(
                task.generation,
                task.range,
                "User prefers Rust 2024 without unsafe",
            )
            .unwrap();

        let recall_out = reg
            .get(BOT_RECALL_TOOL)
            .unwrap()
            .execute(json!({"pattern": "unsafe"}), &ctx)
            .await;
        assert!(!recall_out.is_error);
        assert!(recall_out.text.contains("Never use unsafe code"));

        let zoom_out = reg
            .get(BOT_ZOOM_TOOL)
            .unwrap()
            .execute(json!({"block_id": "0-1"}), &ctx)
            .await;
        assert!(!zoom_out.is_error);
        assert!(zoom_out.text.contains("#0"));
        assert!(zoom_out.text.contains("#1"));

        let forget_out = reg
            .get(BOT_FORGET_TOOL)
            .unwrap()
            .execute(json!({"block_id": "0-1"}), &ctx)
            .await;
        assert!(!forget_out.is_error);
        assert!(forget_out.text.contains("Forgot 1"));
        assert_eq!(store.pending_count().unwrap(), 1);
    }
}
