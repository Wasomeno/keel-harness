use std::io::Read;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::builtin::line_numbers::format_line;
use crate::tool::{
    Tool, ToolContext, ToolError, ToolFuture, ToolOutcome, ToolSpec, parse_arguments, tool_spec,
};
use crate::truncate::truncate_output;

pub struct ReadTool;

#[derive(Deserialize)]
struct ReadArguments {
    path: String,
    /// 0-based line offset.
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

impl Tool for ReadTool {
    fn name(&self) -> &str {
        "read"
    }

    fn spec(&self) -> ToolSpec {
        tool_spec(
            "read",
            "Use when: you need the contents of a known file, before editing it, or after an edit failed to match.\n\
             Prefer: `search` to find text across files and `glob` to find paths; use `bash` only for commands these tools cannot run. `edit` accepts a block copied from this output and removes the line-number gutter when the literal text does not match.\n\
             Returns: every file line prefixed with its 1-based line number and `→`, for example `    12→fn main() {`; the gutter is output, not file content. With offset and a 0-based limit, that line range, followed by `[lines A-B of N]` when the range is partial. An empty file returns `[empty file]`.\n\
             On failure: the error says whether the path escaped the workspace (and names the root), was not found, is a directory, is binary, or could not be read, plus what to try next. A symbolic link is refused; if you trust its target, read it with `bash cat <path>`.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path relative to the workspace root."},
                    "offset": {"type": "integer", "description": "0-based line offset."},
                    "limit": {"type": "integer", "description": "Maximum number of lines to return."}
                },
                "required": ["path"]
            }),
        )
    }

    fn summarize(&self, arguments: &Value) -> String {
        format!(
            "read {}",
            arguments.get("path").and_then(Value::as_str).unwrap_or("?")
        )
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn read_only(&self) -> bool {
        true
    }

    fn bounded_read_compatible(&self) -> bool {
        true
    }

    fn execute<'a>(&'a self, arguments: Value, context: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            match read(arguments, context).await {
                Ok(text) => ToolOutcome::ok(text),
                Err(error) => error.into_outcome(),
            }
        })
    }
}

async fn read(arguments: Value, context: &ToolContext) -> Result<String, ToolError> {
    let arguments: ReadArguments = parse_arguments(arguments)?;
    let workspace = context.workspace.clone();
    let requested = arguments.path.clone();
    let name = workspace.display_path(&requested);
    let read_name = name.clone();
    let bytes = tokio::task::spawn_blocking(move || {
        let mut file = workspace.open_existing(&requested)?;
        let metadata = file.metadata().map_err(|error| {
            ToolError::Io(format!(
                "could not inspect `{read_name}`: {error}; check that it is a readable text file"
            ))
        })?;
        if metadata.is_dir() {
            return Err(ToolError::Message(format!(
                "`{requested}` is a directory; use `glob` to list the files in it, then read one"
            )));
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(|error| {
            ToolError::Io(format!(
                "could not read `{read_name}`: {error}; check that it is a readable text file, \
                 or use `glob` to find the right path"
            ))
        })?;
        Ok::<_, ToolError>(bytes)
    })
    .await
    .map_err(|error| {
        ToolError::Io(format!(
            "could not read `{name}`: the blocking reader failed: {error}"
        ))
    })??;

    if bytes.iter().take(8192).any(|byte| *byte == 0) {
        return Err(ToolError::Message(format!(
            "`{name}` looks like a binary file; read a text file instead, or use `bash` \
             with an available inspection command if you need its type"
        )));
    }

    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();

    let start = arguments.offset.unwrap_or(0).min(total);
    let end = match arguments.limit {
        Some(limit) => (start + limit).min(total),
        None => total,
    };
    let mut selected = lines[start..end]
        .iter()
        .enumerate()
        .map(|(index, line)| format_line(start + index + 1, line))
        .collect::<Vec<_>>()
        .join("\n");
    selected = truncate_output(&selected, context.limits.max_output_bytes);

    if start > 0 || end < total {
        selected.push_str(&format!("\n\n[lines {}-{} of {}]", start + 1, end, total));
    }
    if selected.is_empty() {
        return Ok("[empty file]".to_owned());
    }
    Ok(selected)
}
