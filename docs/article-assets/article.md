# Creating my own agent harness in Rust from scratch

*How an AI coding agent actually works under the hood (and why I built one in Rust)*

![Creating an Agent Harness in Rust](00-hero-banner.svg)

## What is an agent harness?

Strip away the demos and product launches, and an AI coding agent is surprisingly simple on paper.

A large language model on its own is a text predictor.

It takes text in and produces text out.

It cannot open a file on your laptop, run your tests, or read a compiler error.

To make a model do real work, you wrap it in a second program that sends your prompt, runs the tools the model asks for, hands the results back, and repeats until the job is done.

That wrapper is an agent harness.

![The Agent Loop](01-agent-loop.svg)

The diagram above shows the whole cycle in four steps:

- Your Request: you give the harness a task, and it sends your message, conversation history, and available tools to the AI model.
- AI Decides: the model decides whether to answer directly or ask for a tool first.
- Run Tools: the harness executes the tool on your machine, checking permissions and keeping work inside your project.
- Send Results: the harness captures the output, hands it back to the model, and starts the next turn.

Core takeaway: the model predicts text, and the harness is the system that makes it safe, reliable, and useful on a real codebase.

Writing a toy loop takes an afternoon in fifty lines of code.

The hard part starts the next day: stalled streams, broken history after a cancelled call, incompatible provider APIs, full context windows, and safety boundaries on your machine.

## Breakdown: 5 components that make an agent harness work

You do not need to write Rust (or be a systems engineer) to follow how a solid harness is put together, though Rust turns out to be unusually good at keeping these five pieces cleanly separated.

Each piece has one clear job, so a bug in file editing can never leak into networking or model routing.

![5 Pieces of an Agent Harness](02-five-components.svg)

### 1. Provider layer and conversation repair

AI provider APIs look similar on paper and diverge fast in real traffic.

- Some providers stream text deltas; others are event-sourced and return encrypted reasoning blocks that must be sent back verbatim.
- Some allow images inside tool results; others only allow text and require images in a separate user message.
- Hard request deadlines kill legitimate long thinking turns, while no timeout hangs forever, so a practical harness resets an idle timer every time new bytes arrive.

Before every request, a single repair pass cleans a preview of the conversation history without touching the raw log on disk.

It drops failed turns, removes incompatible reasoning blocks, downgrades unsupported images, and fills in missing tool results so every outgoing request stays valid.

In Rust, every message type, tool call, and error is modeled as a strict set of allowed shapes, so the compiler catches missing edge cases before the program ever runs.

### 2. The loop and tool contract

The golden rule of the loop is simple: every tool call gets exactly one result.

Even if the model invents a fake tool, sends broken arguments, gets denied by a permission prompt, times out, or gets stopped with Ctrl-C, the harness still returns a structured error result.

Two small details make a big difference here:

- Clear error messages tell the model what failed and what to try next (like reading a file before trying an exact edit), instead of letting it guess in circles.
- Read-only tools (searching, reading files) run in parallel for speed, while edits and shell commands act as barriers so writes never collide with reads.

![Fast Reads, Safe Edits](03-parallel-reads-safe-writes.svg)

Rust's async model makes running read-only tools in parallel and stopping cleanly on Ctrl-C predictable, without race conditions creeping into the conversation.

External plugins (like MCP servers) and delegated subagents plug into this exact same tool contract instead of needing a second loop.

### 3. Safety and OS boundaries

Asking a model politely in a prompt not to touch sensitive files is not a security boundary.

Real guardrails live in the harness and the operating system:

- Deny-by-default permissions: nothing sensitive runs automatically, and repo configs for external plugins stay inert until you opt in.
- Filesystem protection: file tools stay strictly inside the workspace root, refuse symlinks, and write to a temporary file before atomically swapping it into place so crashes never corrupt files.
- OS-sandboxed plan mode: read-only planning removes write tools from the prompt and confines shell commands inside an OS sandbox with the workspace mounted read-only and network access blocked.

Because Rust compiles directly to native machine code with no heavy runtime in the way, talking to OS sandboxes and safe filesystem calls feels straightforward rather than bolted on.

### 4. Session logs and context compaction

Storing sessions as append-only logs outside the project folder keeps your repository clean and lets you resume right after a crash.

When a long task hits the model's context window, pure prose summaries tend to drop concrete details after a couple of rounds.

A more reliable approach pairs two sources of memory:

- A short structured checkpoint and summary written by the model (with no tools offered).
- Deterministic facts observed directly by the harness: edited files, shell commands with exit codes, and the latest test results.

### 5. Offline testing and stall detection

A test suite that calls live AI APIs is slow, expensive, and flaky, so you will stop running it.

A maintainable harness tests its entire loop offline using a local mock server, golden request snapshots, redacted recorded exchanges, and coding tasks graded by mechanical pass/fail scripts rather than another LLM.

Real benchmark runs also show that stuck agents rarely crash loudly; they loop quietly, repeating the exact same failing call or re-running the same broken test.

Simple, countable stall rules catch those loops early and stop the run with a clear diagnosis.

## Building a realistic harness in Rust

A full production harness quickly grows into a multi-crate workspace, while a 50-line toy script skips everything that actually breaks in practice. Here is the intermediate sweet spot: a clean, single-crate Rust layout that already includes protocol separation, transcript repair, workspace sandboxing, parallel read batches, and clean cancellation.

### Project structure

Seven focused modules keep networking, transcript state, and filesystem access from tangling together:

```text
agent-harness/
├── Cargo.toml
└── src/
    ├── main.rs        # CLI entry point & Ctrl-C cancellation token
    ├── types.rs       # Canonical Message, Part, Source, and LlmError
    ├── protocol.rs    # Provider trait (encode request + decode SSE stream)
    ├── repair.rs      # Pure transcript repair pass before every request
    ├── tools.rs       # Async Tool trait, registry, and built-in tools
    ├── sandbox.rs     # Workspace path guard & PermissionGate
    └── harness.rs     # Multi-turn loop, parallel batches, and JSONL log
```

### The Rust stack

Five lean crates handle all the plumbing without pulling in a framework:

- `tokio` and `tokio-util`: async runtime, per-chunk timeouts, and `CancellationToken` for clean Ctrl-C stops.
- `reqwest` and `futures-util`: streaming HTTP requests and concurrent batch execution via `join_all`.
- `serde` and `serde_json`: wire JSON encoding, tool argument parsing, and append-only JSONL session logs.
- `thiserror`: typed error taxonomy (`Retryable`, `ContextOverflow`, `Fatal`) so retry logic stays explicit.
- `ignore`: gitignore-aware file walking for workspace search and globbing.

### 1. Canonical types and pure transcript repair (`types.rs`, `repair.rs`)

Every model-produced part carries its origin (`Source`). Before every request, `repair_transcript` produces a clean preview without mutating the raw history on disk:

```rust
pub struct Source {
    pub provider: String,
    pub model: String,
}

pub enum Message {
    User(String),
    Assistant {
        source: Source,
        text: Option<String>,
        tool_calls: Vec<ToolCall>,
        failed: bool,
    },
    ToolResult {
        call_id: String,
        output: String,
        is_error: bool,
    },
}

/// Pure pass: drops failed turns and fills in any missing tool results.
pub fn repair_transcript(history: &[Message]) -> Vec<Message> {
    let mut out = Vec::with_capacity(history.len());
    for msg in history {
        if matches!(msg, Message::Assistant { failed: true, .. }) {
            continue;
        }
        out.push(msg.clone());
    }
    synthesize_missing_results(out)
}
```

### 2. The provider seam (`protocol.rs`)

Instead of letting OpenAI or Anthropic JSON leak into the session loop, each wire format implements one small trait:

```rust
pub trait Protocol: Send + Sync {
    fn encode(&self, req: &Request) -> Result<EncodedRequest, LlmError>;
    fn decoder(&self) -> Box<dyn StreamDecoder>;
}

pub trait StreamDecoder: Send {
    fn frame(&mut self, data: &str) -> Result<Vec<LlmEvent>, LlmError>;
    fn finish(&mut self) -> Result<Vec<LlmEvent>, LlmError>;
}
```

### 3. Async tools, permissions, and workspace boundary (`tools.rs`, `sandbox.rs`)

Tools never receive raw host paths. Every path is resolved through `Workspace`, and every call passes through a deny-by-default `PermissionGate`:

```rust
pub enum PermissionGate {
    AllowAll,
    DenyAll,
    Ask,
}

pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    pub fn resolve(&self, rel: &str) -> Result<PathBuf, ToolError> {
        let path = Path::new(rel);
        if path.is_absolute()
            || path.components().any(|c| matches!(c, Component::ParentDir))
        {
            return Err(ToolError::EscapesWorkspace(rel.into()));
        }
        let joined = self.root.join(path).canonicalize()?;
        if !joined.starts_with(&self.root) {
            return Err(ToolError::EscapesWorkspace(rel.into()));
        }
        Ok(joined)
    }
}
```

### 4. The loop with parallel read batches and write barriers (`harness.rs`)

Consecutive read-only calls run concurrently with `join_all`. The moment a mutating tool like `edit` or `bash` appears, it acts as a barrier and runs solo, while results still land in exact call order:

```rust
pub async fn run_turn_tools(
    registry: &ToolRegistry,
    ctx: &ToolContext,
    calls: &[ToolCall],
) -> Vec<Message> {
    let mut results = Vec::with_capacity(calls.len());
    let mut i = 0;

    while i < calls.len() {
        if ctx.cancel.is_cancelled() {
            results.push(cancelled_result(&calls[i]));
            i += 1;
            continue;
        }

        // Collect consecutive parallel-safe (read-only) calls, up to 8 at a time.
        if registry.is_parallel_safe(&calls[i].name) {
            let end = (i..calls.len().min(i + 8))
                .take_while(|&j| registry.is_parallel_safe(&calls[j].name))
                .last()
                .map_or(i + 1, |j| j + 1);

            let futs = calls[i..end].iter().map(|c| execute_one(registry, ctx, c));
            results.extend(futures_util::future::join_all(futs).await);
            i = end;
        } else {
            // Write / shell barrier: run solo so edits never race with reads.
            results.push(execute_one(registry, ctx, &calls[i]).await);
            i += 1;
        }
    }
    results
}
```

Once these four seams are in place, scaling up to full production features (descriptor-relative `O_NOFOLLOW` opens, Landlock/Seatbelt sandboxes, structured compaction, MCP servers, and offline cassette replay) is incremental engineering rather than a rewrite.

## Why I built my own in Rust

If you just want to ship code today, plenty of good tools already exist. Most of them are written in Python or TypeScript, which are great for moving fast.

I chose Rust to build my own from scratch for four practical reasons:

- One fast binary, zero setup headaches: Rust compiles down to a single executable that starts instantly, with no Python virtual environments, Node versions, or dependency mismatches to fight on a new machine.
- Walls that stay walls: in a scripting language, networking, file edits, and prompt logic tend to blur into one pile over time. Rust lets you split the harness into separate packages where the compiler literally refuses to let unrelated layers import each other.
- No silent surprises: an agent harness spends most of its life handling failure modes (stalled streams, cancelled tools, malformed JSON). Rust forces you to handle every error path up front, and you can forbid unsafe memory code across the whole workspace.
- Real benchmark feedback: owning the whole loop let me test ideas instead of guessing. I built a second persistent terminal tool alongside regular shell commands, then watched models call it zero times across 339 actions once regular shell commands remembered their folder. I deleted it. Fewer, sharper tools beat a bigger toolbox.

![How Real Tests Shape a Harness](04-benchmark-lesson.svg)

## Check out the result: keel

The final product of this research is [keel](https://github.com/Wasomeno/keel-harness), my open-source agent harness written in Rust.

Everything in this breakdown is running inside it:

- Direct OpenAI and Anthropic wire protocol support without a third-party unified SDK.
- An offline model catalog built from [models.dev](https://models.dev).
- Symlink-safe atomic file tools, OS-sandboxed read-only plan mode, and append-only logs with structured compaction.
- Opt-in MCP and subagent support, backed by over 1,000 offline tests across Rust and Python.

If you want to see how these pieces look in real code (or you are thinking about building your own harness), check out the [keel repository](https://github.com/Wasomeno/keel-harness) and try it out.
