# Architecture

## Shape

```
                       keel-cli                  the `keel` binary
                          |
                       keel-core                 session, harness loop, assembly, routing
                  ______/    |    \______
        keel-llm-catalog  keel-tools  keel-llm-route
             catalog         tools     Route + HTTP + SSE
                                          |
                             keel-llm-protocol    one module per wire format
                                          |
                                keel-llm-types    canonical types, events, repair
```

Dependencies point down. A protocol module cannot see the catalog, the session,
or a provider's name. The session cannot see JSON. `keel-tools` depends only on
`keel-llm-types`; it has no idea a model exists. `keel-mcp` sits beside the tool
seam: it depends on `keel-tools` and `keel-llm-types`, and `keel-cli` starts its
servers. `keel-testkit` is a dev-only crate used by route and core tests, and is
not part of the runtime graph. `keel-mcp-testkit` is dev-only too: its
`mcp_fixture` binary and integration tests exercise `keel-mcp` and `Harness`
through a real stdio subprocess, and its HTTP tests drive `FauxProvider`.
`keel-evals` is dev-only as well: it depends on core,
catalog, route, tools, testkit and types, drives `Harness` as a library, and
nothing in the runtime graph depends on it. `keel-catalog-gen` is dev-only too:
it depends on the catalog and writes the committed models.dev snapshot; no build
or runtime code depends on it.

## One request's path

1. `Session::step_streaming` first checks the compaction trigger. If the next
   request would not fit, it summarizes and replaces history before anything is
   sent (see [Compaction](#compaction)).
2. It appends the pending user message to a *preview* of history. History is not
   committed yet.
3. `repair_transcript(preview, target)` returns a replay-safe message list and a
   list of notes (what it dropped, normalized, or synthesized).
4. The canonical `Request` is built: system (keel's default plus any appended
   host text), repaired messages, tools, limits, cache policy.
5. `build_route` has already resolved provider + model + compat into a `Route`:
   endpoint, protocol module, auth reference, framing, context and output limits.
6. `Client::stream` lowers the request through the protocol, resolves the
   credential (environment first, then the store when the resolver has one),
   sends it, and returns an `EventStream` after the response status is known.
7. `EventStream` de-frames SSE, feeds each payload to the protocol decoder, and
   yields canonical `LlmEvent`s, ending with `Done`. A per-chunk idle timer
   bounds the gap between body chunks; a stalled body fails the stream instead
   of waiting forever (see [Stream idle timeout](#stream-idle-timeout)).
8. `Assembler` turns events into parts, using end events as authoritative and
   keeping partial content if an error arrives.
9. The assistant message gets provenance from the target, is appended to
   history, and `StepOutcome` reports text, usage, notes and warnings.

## The agent loop

`Session` is one model turn. `Harness::run` is the loop above it:

```
input
  └→ Session::step_streaming            one model turn, streamed
       └→ any tool calls in that message?
            ├→ no:  RunStop::EndTurn
            └→ yes: for each call, in order
                 ├→ look up the tool, parse arguments
                 ├→ permission gate
                 ├→ PreToolUse hooks (a non-zero exit blocks the tool)
                 ├→ Tool::execute (timeout + cancellation)
                 ├→ PostToolUse hooks
                 ├→ one ToolResult part, truncated
                 └→ next model turn with no new user input
```

The loop holds these properties:

- **One result per call.** Unknown tool, malformed arguments, denial, timeout
  and cancellation all produce a tool result with `is_error` set. A provider
  never sees a call without an answer.
- **Results are ordinary parts.** They are appended as one user message carrying
  `Content::ToolResult`, so the transcript the model sees, the transcript the UI
  renders, and the transcript repair reads are the same thing.
- **Cancellation leaves a complete transcript.** The in-flight call gets
  `cancelled`; calls that never started get `cancelled before execution`. The
  loop returns `RunStop::Cancelled` and the history stays replayable.
- **The turn budget is a stop, not an error.** `RunStop::MaxTurns` returns with
  history intact and `last` holding the model's final message. The task
  deadline, a stall rule or the premature-finish guard can also cut the run;
  each has its own `RunStop` label (see
  [Budget discipline](#budget-discipline)).
- **Usage accumulates.** `RunOutcome::usage` sums every completed turn,
  including a turn that failed after producing output. A compaction summary
  request's usage is reported in `CompactionStats`, not added to the assistant
  message, so the trigger keeps reading the last main request's numbers.
- **A failed model turn is retried when the policy allows it.** A retryable
  failure replays the turn with no new input; once retries are exhausted the loop
  returns `RunStop::Failed` with the partial message in `last`.
- **The test loop is opt-in.** `Harness::with_test_loop` watches `bash`
  commands that invoke a known test runner, records the latest
  result on the session, and injects one pre-final message at the first
  `EndTurn`. The default chat path never injects it. See
  [Test loop and pre-final verification](#test-loop-and-pre-final-verification).
- **Budget discipline is opt-in.** `Harness::with_budget` (or the benchmark
  preset, `Harness::with_budget_guard`) counts observable progress, stops three
  documented stall shapes, injects one soft-budget message and rejects a
  premature finish. `BudgetConfig::default()` disables every rule. See
  [Budget discipline](#budget-discipline).

## Test loop and pre-final verification

`keel-core/src/test_loop.rs` implements the benchmark mode selected by
`keel chat --test-loop` (and `Harness::with_test_loop`).

**Command detection.** Only `bash` calls are considered. The
command must invoke a recognised runner after shell wrappers: `pytest`,
`python -m pytest|unittest|tox|nox`, `cargo test`/`nextest`, `go test`,
`npm|pnpm|yarn|bun test`, `make test|tests|check`, `mvn test`, `gradle test`,
`ctest`, `rspec`, `phpunit`, `jest`, `vitest`, `mocha`, `dotnet|swift|mix test`,
or a test script such as `./tests/run_tests.sh`. `grep pytest`, `cat pytest.ini`
and `python -m pip install pytest` are not test runs. It never executes a test
the model did not ask for.

**Parsing.** The finished tool result is parsed after the tool's normal 64 KiB
head-and-tail truncation. Pytest `FAILED`/`ERROR` lines, cargo `test ... FAILED`
lines and the second `failures:` list, and unittest `FAIL:` lines yield up to
eight names. A short excerpt prefers assertion and panic lines and otherwise
uses the output tail. An error exit or a failure marker marks the run failed; a
passing output clears the previous failing names.

**Persistence.** `Session::note_test_run` stores a `TestStatus` with the run
count, last command, last outcome, failing names and excerpt. `SessionLog`
appends a `{"type":"test_status",...}` record; it is auxiliary, so `read`
ignores it for history and resume is unchanged. Compaction includes the status
in the summarizer's request and appends it to the handoff summary message in
the replacement view, so repeated compactions keep the failing test name even
when the summarizer leaves it out.

**Pre-final verify.** At the first `EndTurn`, the harness emits
`RunEvent::VerifyRequested` and appends one user message starting with
`Before you finish:`. It asks for what changed, what ran and what is still
unverified; when no visible test ran it asks for the narrowest test, and when
the last test failed it asks for a fix or an explanation. If that turn ends
normally, the run stops with `RunStop::EndTurn`; with budget discipline on, the
premature-finish guard may reject that finish instead. The flag is per run, not
per turn, so the reminder cannot loop. A turn-budget stop still returns
`RunStop::MaxTurns`.

## Budget discipline

`crates/keel-core/src/budget.rs` implements optional progress accounting,
stall detection, one soft-budget message and the premature-finish guard.
`keel chat --budget-discipline` selects the benchmark preset; without that flag
or a `KEEL_STALL_*` variable, `BudgetConfig::default()` leaves normal chat
unchanged.

**Progress accounting.** A successful `write`, `edit` or `apply_patch` counts a
mutation. A bounded workspace scan counts a workspace change (the scan is a
metadata fingerprint, not a watcher, and it is capped at 12,000 entries while
skipping `.git`, `target`, `node_modules`, virtualenvs and test caches). A
recognised visible-test run counts parsed outcomes: a new failing set, a strict
subset of the previous failing names, or a pass counts a test improvement. A
tool result not seen before in this run counts new information, capped at 512
distinct results. The run starts in `exploring` and moves to `implementing`
after the first successful mutation. `Harness::run` emits one
`RunEvent::Progress` after each completed turn, and `RunOutcome::progress`
carries the same `ProgressCounters` snapshot: per-run and per-phase turns,
mutations, workspace changes, test runs, test improvements and new information,
plus `idle_turns`, `repeated_calls`, `repeated_call_streak`,
`test_runs_without_shrink`, `distinct_results`, `soft_budget_prompts` and
`verify_prompts`. Counters saturate.

**Stall rules.** Three count-based rules are checked after each tool turn. A
threshold of `0` disables that rule. The first rule that matches stops the run
with `RunStop::Stalled(signal)` and a one-sentence `stop_detail` naming the
signal, what was last observed and the cheapest next step. The diagnosis is also
appended to history as a `[keel stall]` message so a `--resume` retry sees it.

| rule | default | fires when |
| --- | --- | --- |
| `stalled_repeated_call` | 3 (`KEEL_STALL_REPEATED_CALLS`) | the same tool name and raw arguments run 3 times in a row; a mutation or test improvement resets the streak |
| `stalled_test_failures_unshrunk` | 3 (`KEEL_STALL_UNSHRUNK_TEST_RUNS`) | 3 visible test runs pass no strict, non-empty subset of the previous failing names and do not pass; an empty failed set on a failed run is not a shrink |
| `stalled_no_progress` | 8 (`KEEL_STALL_NO_PROGRESS_TURNS`) | 8 consecutive completed turns produced no mutation, workspace change, visible-test improvement or new tool result |

The rule order is repeated call, then unshrunk failures, then no progress. A
repeated call is more specific than "nothing new", and an unshrunk test set can
follow several different test commands.

**Soft turn reserve.** When fewer than `reserve_turns` (default 5,
`KEEL_STALL_RESERVE_TURNS`) remain and no successful mutation exists yet, the
harness injects exactly one user message starting with `Budget check:`. It tells
the model to land the smallest correct edit now and that the harness stops hard
at the cap. It is never sent after a mutation, so a run that is already testing
its change is not interrupted; it is also not a stall, and the run still ends at
`max_turns` if the model does not finish.

**Premature finish.** The guard is consulted only on a model `EndTurn`, after
the test-loop verification prompt has had its chance. It returns
`RunStop::PrematureFinish(NoChanges)` when no successful mutation exists, or
`RunStop::PrematureFinish(NoVisibleTest)` when a mutation exists, `expect_tests`
is set and no visible test ran. `--expect-tests` is adapter wiring: it says a
test command exists in the repository, so "changed a file but ran no visible
test" is a real omission. It never changes the default chat path, and a genuine
failure or cancellation is returned unchanged.

**Stop reasons.** `RunStop::as_str` is the stable label used by the CLI summary,
the adapters and the trace:

| path | label |
| --- | --- |
| model ended its turn normally | `end` |
| hard turn cap | `max_turns` |
| wall-clock deadline at a turn boundary | `task_timeout` |
| stall | `stalled_no_progress`, `stalled_repeated_call`, `stalled_test_failures_unshrunk` |
| premature finish | `premature_finish_no_changes`, `premature_finish_no_test` |
| cancellation | `cancelled` |
| model turn failed | `failed` |

A harness cut never reports the model's `end_turn`. The CLI prints one
`[budget] mutations=... workspace_changes=... ...` line when the budget is
enabled and one `[stop] <label>: <detail>` line when there is a diagnosis. The
SWE-bench trace records the counters in `progress`, the diagnosis in
`stop_detail`, and `loops`/`nudges` in `harness_health`; the reporter counts the
labels in `stop_reasons`.

`KEEL_TASK_DEADLINE_MS` sets the deadline used by `Harness::with_deadline`. The
loop checks it before each model request and again after the turn's tools
finish, so it stops gracefully at a turn boundary and never kills a command
mid-write.

## Plan mode

`--plan` / `KEEL_PLAN=1` makes a session read-only. Two mechanisms enforce it,
and they are deliberately separate.

**Tool filter.** `Harness` keeps the full configured list (`configured_tools`)
and advertises a filtered one while plan mode is on: only tools whose
`Tool::allowed_in_plan_mode` returns true. That method defaults to
`read_only`, which itself defaults to false, so a tool has to opt in explicitly.
`read`, `glob`, `search`, `view_image` and the skill tool are read-only.
`bash` opts in only when `plan_sandbox_supported()` is true.

**Call gate.** `Harness::prepare` refuses any call to a tool that does not
allow plan mode, before permissions, hooks or execution. A hallucinated `write`
or `apply_patch` cannot slip through, and it never reaches a permission prompt.

**Shell confinement.** `bash` in plan mode always runs under
`SandboxMode::PlanReadOnly`, independently of `--sandbox`. On Linux the
Landlock ruleset adds the workspace with read access only, grants write access
to the private temp directory, handles TCP bind/connect with no allow rule so
the network is denied, and keeps `.git` and `.keel` read-only; a seccomp filter
also denies non-`AF_UNIX` `socket(2)` and `io_uring_setup(2)` as defense in
depth. On macOS a separate Seatbelt profile does the same with
`(deny network*)` plus a workspace write deny. Both set `HOME` to the scratch
directory and `GIT_OPTIONAL_LOCKS=0` / `GIT_PAGER=cat`, so `git status` and
`git diff` do not try to refresh the index. The cwd state file is allowed
explicitly, so the persistent `bash` directory keeps working inside the
sandbox.

**Platform rule.** `plan_sandbox_supported()` probes instead of assuming:
Linux needs Landlock ABI 4 (kernel 6.7 or newer, the first ABI that can deny
network access), macOS needs
`/usr/bin/sandbox-exec`, and everything else is false. Where it is false,
`bash` is not advertised at all rather than advertised and failing, and the
prompt says shell commands are disabled.

**Prompt.** `plan_mode_prompt(bash_available)` picks between
`prompts/plan_mode.md` and `prompts/plan_mode_with_bash.md`, so the model is
never told about a shell it cannot use. A fresh session appends the chosen
variant to its system prompt, and `Harness` stores which one it appended so
that turning plan mode off strips exactly that text. A resumed session does not
inherit it: only the base prompt is persisted in the header, so a later run
without `--plan` starts with no plan instructions. A mid-session toggle pushes
one `[plan mode]` user message instead of editing the system prompt, and
turning it off pushes the matching off notice.

## Sessions

A session's transcript is its log. `store::SessionLog` is a sink on `Session`:
every append to history goes through `Session::push_message`, which writes one
JSONL record before adding it to memory. A crash therefore loses at most the turn
in flight, and a half-written final line is dropped on read rather than treated
as corruption.

The file is a header followed by message records and, after a compaction, one
compaction record:

```
{"type":"meta","version":2,"id":"1763550000-a1b2","provider":"neuralwatt",...,"max_output_tokens":8192,"temperature":0.2,"cache":"none"}
{"type":"message","at":1763550009,"message":{"role":"user",...}}
{"type":"compaction","at":1763550010,"reason":"threshold","summary":{...},"messages":[...]}
```

With `--test-loop`, an auxiliary record can follow a message:

```
{"type":"test_status","at":1763550011,"status":{"runs":2,"last_command":"python -m pytest","last_outcome":"failed","failing_tests":["tests/test_app.py::test_value"],"excerpt":"assert 1 == 2"}}
```

The one-shot `bash` tool appends its own auxiliary record after a call that
completed:

```
{"type":"bash_cwd","at":1763550012,"cwd":"/tmp/project/sub"}
```

`read` skips both when rebuilding history, so resume starts from the same
messages as before. The trace reporter's `tests` metric and the SWE-bench trace
read the latest test status; `SessionLog` restores the newest `bash_cwd` as the
next call's start directory. Log version 4 adds this record. A version-1,
version-2 or version-3 log still loads and simply starts `bash` at the
workspace root.

Files live under the platform data directory (`KEEL_DATA_DIR` overrides it), one
directory per project, derived from the canonical project path: keel never writes
into the repository, and two projects cannot collide. Resume reads the messages
back into `history` and reopens the file for appending. It also keeps the
recorded route, because switching model mid-session makes repair drop the foreign
reasoning, so the stored target wins and a different command-line target only
warns. The header also records the effective system prompt; resume uses that
stored text as-is. Version 2 additionally records `max_output_tokens`,
`temperature` and the resolved cache policy, which resume applies unless a
command-line flag or `KEEL_CACHE` overrides them; version-1 headers and older
version-2 headers load with those fields as `None`. The cache field makes an
opt-out durable: `--cache none` followed by `--resume` does not silently
re-enable `prompt_cache_key`, and an explicit new flag or env value applies
only to that run without rewriting the header.

## Compaction

A session keeps going when the transcript reaches the model's context window
(O-009 remainder). `Session::step_streaming` checks the trigger before every
request:

```
last_reported_input + last_reported_output + next_output_budget >= context_window
```

`last_reported_*` comes from the newest message carrying provider usage;
`next_output_budget` is `Session::max_output_tokens` (the CLI's `--max-tokens`)
or, when that is unset, the catalog's output limit on the `Route`. The check is
inclusive: equality compacts. When no usage exists yet (the first request, or a
resumed compacted view that carries no assistant usage), the preview request is
measured with the estimator instead; an ordinary resume has the last assistant
message's usage and uses the reported rule. The estimator preview includes the
pending input, while the reported branch is exactly the formula above and does
not: a very large new paste therefore relies on the provider's overflow path
rather than the threshold check. At most one threshold compaction runs per
step.

The typed `ContextOverflow` comes from the HTTP classifier (400/422 context
wording, and 413 as request-too-large) and from in-stream error frames in all
three protocols, which run the same wording and provider-code classifier.
Realistic `prompt is too long`, `input is too long`, `reduce the length of the
messages` and `context_length_exceeded` reach the compaction path instead of
the retry path.

A provider `ContextOverflow` is handled the same way: pre-stream, the request
was never committed, so the user input stays pending; mid-stream, the user input
and the failed assistant turn are already in history, and the replacement view
drops the assistant turn. Either path compacts once and replays the request
once. A second overflow is a normal failure: pre-stream it returns `Err`, mid
stream it returns `StepOutcome::error` and the harness stops with
`RunStop::Failed`. User input is never sent twice.

The summarizer is the session's own route and model, offered no tools
(`ToolChoice::None`, empty tool list). It receives the repaired committed
history, then one user message with the harness-tracked working memory when
there is state to carry, then `COMPACTION_PROMPT` from
`crates/keel-core/src/prompts/compaction.md` as a final user message. For a
threshold or pre-stream compaction the pending input is not committed, so it is
not part of the summary request; on a mid-stream overflow it is already
committed and is included. Either way the pending input is sent exactly once by
the replay, which is what prevents duplication.
The request is checked before it is sent:
`input_estimate + summary_output <= context_window`, where `summary_output` is
`min(4096, context_window / 4, window - input_estimate)`. If that leaves fewer
than 128 tokens, compaction fails with
`cannot compact: the summary request needs about ...`; nothing is sent. A
summary stopped at `MaxTokens` fails with
`cannot compact: the summary was truncated at the output budget` rather than
being accepted. The summary request's reported usage is returned in
`CompactionStats` for a successful compaction and is added to a persistent
session side-usage accumulator as soon as the summary turn finishes. It is not
added to the step's assistant message, so the trigger keeps reading the last
main request's numbers. A summary that is then rejected (truncated, empty, or
followed by an unfit view) still leaves its usage on the session counter: the
compaction returns `Err`, so a caller drains it with
`Session::take_compaction_usage`. A successful run drains the counter into
`RunOutcome::compaction_usage`; the eval budget and the CLI usage line add it to
main usage. The eval gate charges it after the request. A gated run can contain
two compactions (threshold then overflow), so the cap can be exceeded by up to
two summary requests, not one.

### Working memory

Prose alone is a lossy carrier. The summary request therefore asks for a small
structured block first, then the prose handoff. The block has `goal` (one line),
`plan` (steps with `pending`, `in_progress`, `done` or `blocked` status),
`decisions` (decision and reason), `blockers`, and `next_step`. A fenced `json`
block anywhere in the response, or an object at the very start followed by
prose, is parsed with `serde_json`; the prose after it is the summary. A missing
or malformed block keeps the old behaviour: the whole response is the summary.
Each field has a character cap, and the block itself is capped by count:
24 files, 24 commands, 8 plan steps, 6 decisions and 6 blockers.

Alongside the model's narrative, `keel-core/src/working_memory.rs` scans the
history being dropped for facts the harness saw directly:

- successful `write` and `edit` calls, with the path from the call arguments and
  a matching non-error result; repeated paths are deduplicated and the newest
  occurrence determines its position;
- `bash` calls with a matching result, the command, the exit status parsed from
  the tool's leading `exit: N` line, and the first non-empty output line;
- the latest `TestStatus` the harness already tracks, including failing test
  names and the bounded failure excerpt.

Both lists keep their newest 24 entries in stable order, newest last. A
failed or missing `write`/`edit` result is not a fact. A command's non-zero exit
is a fact, because it is evidence, not an error to hide. The deterministic
facts never come from model prose, so a second compaction cannot invent or
forget them.

A later compaction passes the previous structured memory to the summarizer and
merges rather than re-summarizes. Files and commands are the previous list plus
the new scan, deduplicated with the newest occurrence last, then capped. The
narrative field from the new response replaces the old one only when it is
non-empty; an empty string or array inherits the previous value. This is what
keeps a plan or a fact recorded before the first cut present after the second.

The rendered block is bounded by
`MAX_WORKING_MEMORY_TOKENS = 2_500`, estimated with the same one token per
three UTF-8 bytes rule as the rest of compaction. If it does not fit, the
oldest commands are dropped first, then the oldest files. The goal, plan,
decisions, blockers and next step are never dropped, and the goal and blockers
are never removed by the trimmer. The narrative field caps keep the
non-trimmable part well below the limit, so the trimmer always has room to
remove commands and then files.

The block is appended to the prose summary inside the single summary message,
under `[keel working memory]` ... `[/keel working memory]`. A session that never
compacted has no working memory and sends exactly the request it sent before;
the block, the extra summary-request message and the parser only run on a
compaction path. Rendering is deterministic, so the same memory produces the
same bytes.

The replacement view is, in order:

1. the system prompt (unchanged; it lives on the request, not in history),
2. an optional historical quote from the first user input that did not fit,
3. the newest plain user message, always kept verbatim even when it alone
   exceeds the user budget, and preceding whole messages selected newest-first
   while the total stays strictly below `min(20_000, context_window / 4)`
   estimated tokens (and below the room left by the system prompt, tools,
   summary, pending input and output budget), restored to their original order,
4. one user message built by `summary_message`: `SUMMARY_PREFIX` from
   `crates/keel-core/src/prompts/compaction_prefix.md`, the prose summary, then
   the rendered working-memory block when there is one.

Only `Role::User` messages with text or images and no tool calls or results
qualify. A prior handoff summary is excluded, so summaries do not accumulate.
Assistant turns, tool calls and tool results never cross the cut: a call and its
result leave together, and `repair_transcript` on the view synthesizes no
results. The view is not mutated further by repair; repair still runs on every
request as usual.

Whole messages have priority. If the next older turn is plain text admitted
through `Session::step` or its streaming variants, any remaining user budget
can carry up to 512 estimated tokens of complete lines from its end and
beginning. This preserves, for example, a one-line constraint above a large
paste even if the summary omits it. The quote stays in the user role, before
newer corrections, and conveys no new authorization. It is not counted in
`kept_user_messages`. The session uses opaque local message IDs to identify
admitted inputs and previous quotes, not tags in the text. Older unmarked
turns still qualify for whole-message retention, not extraction. A later cut
may keep the quote unchanged if it fits; it never skips over a dropped turn
to recover it. This does not guarantee retention of details buried in the
middle, very long lines, or earlier turns.

The view is then checked as the next request: system, view, pending input,
tools and the next output budget must be strictly below the window, matching
the trigger's inclusive boundary. If they do not fit, compaction fails with
`cannot compact: ...` instead of dropping the newest user message or sending an
oversized request. The message names the actual cause: the output budget alone,
the pending input, the summary/system/tools, or the unavoidable newest user
message. The stored view and the logged record are only written after that
check.

The log appends one `{"type":"compaction", ...}` record holding `reason`
(`threshold` or `overflow`), the summary message, and the full replacement view.
Earlier bytes are never rewritten. Resume applies the latest compaction record
and then appends the message records after it, which reconstructs the same
history the live session held; the next request from either path is byte-equal
for the same header config. The summary message in the record is also the last
element of `messages`, so a reader can use either. Log version 3 adds
`working_memory` and the `memory` counters to that record. Version-1 and
version-2 logs still load: the missing fields default to `None`, and a resumed
session can gain version-3 compaction records later without rewriting its
header.

`read_with_state` and `SessionLog::open_with_state` return the working memory
from the latest compaction record. `keel chat --resume` calls
`Session::restore_working_memory`, which also restores the tracked test status
carried in it. The stored summary already contains the rendered block; when a
legacy summary does not, the block is injected into the request view (not the
logged history) so the first request after a resume still carries it.

`Harness` drains the session's compactions after each step and emits one
`RunEvent::Compacted` per compaction with the reason, message counts, estimated
tokens, summary usage and the bounded `MemoryStats` counters: `memory_bytes`,
`memory_tokens`, `files_remembered` and `commands_remembered` (the counts
actually injected after trimming), and `compactions_so_far`. On a successful
run it also drains the side-usage accumulator into
`RunOutcome::compaction_usage`; if the run returns `Err`, the accumulator stays
on the session so a budgeting caller can drain it, including usage from a
summary whose compaction failed. A step that threshold-compacts and then
overflow-compacts emits two. The CLI prints one stderr line per compaction:
`[compact] threshold|overflow: M -> N messages (K kept user), ~A -> ~B tokens | memory X B~Y tok, F files, C commands, Z compactions`.
A route with no catalog window (`context_window = 0`, such as a custom entry or
a hand-built route) disables compaction; `keel chat` prints one warning at
startup rather than failing silently.

The estimate is deliberately conservative and tokenizer-free:
one token per three UTF-8 bytes (`ceil`), plus 4 tokens per message, 2 per part,
8 per tool spec, and a flat 2,000 per image (base64 is not text). It is used for
the summary-request fit check, the post-compaction view fit check, the
post-compaction trigger fallback, and nothing on the wire.
`crates/keel-core/src/tokens.rs` documents and tests it.

## System prompt

`keel-core/src/prompt.rs` embeds
`crates/keel-core/src/prompts/default_system.md` at compile time as
`DEFAULT_SYSTEM_PROMPT`. There is one prompt, the same for every model and
protocol; when-to-use guidance for each tool stays in the M2 tool descriptions.

`Session::new` starts with the default, so an embedder that never calls
`with_system` still sends it. `Session::with_system(TEXT)` and the CLI's
`--system TEXT` append rather than replace: the effective text is the current
prompt, `SYSTEM_PROMPT_SEPARATOR` (a horizontal rule), then `TEXT`. Assigning
`Session::system` directly replaces the prompt entirely.

When `keel chat` creates a session, the header records that effective text
exactly. `SessionLog` itself writes whatever `SessionMeta` the caller passes,
so a library embedder that writes a log must record `session.system` itself to
keep the same property. Resume sets `Session::system` from the header before
applying any `--system` append, so the default is never prepended twice.
A header written before M3 has `system: None`; resume keeps it prompt-less
rather than injecting the default into an existing transcript, and `--system`
on such a session applies alone. The header is append-only, so a resume with
`--system` appends for that run while the header keeps the prompt recorded at
creation.

## Skills and hooks

Skills follow the [Agent Skills](https://agentskills.io/specification) layout
that Claude Code and Codex both load. A skill is a directory containing
`SKILL.md`: YAML frontmatter with `name` and `description`, then a markdown
body. Keel reads, in order, `~/.agents/skills`, `~/.claude/skills`,
`<workspace>/.agents/skills`, and `<workspace>/.claude/skills`. The same name
later in that list replaces an earlier skill. There is no marketplace.

The first run appends a listing of name, description, and `SKILL.md` path to
the in-memory system prompt. The body is not in that listing. The model loads
it by calling the `skill` tool (Claude Code's Skill tool, named `skill` here)
with `{"skill": "<name>"}`. A host loads the same body with
`SkillCatalog::load`. The returned text starts with the skill's base directory,
then the markdown body. The listing is not written back into the append-only
session header; the next process discovers skills again.

Hooks are the command handlers Claude Code and Codex share. Keel reads the
`hooks` object from `<workspace>/.claude/settings.json` and from
`<workspace>/.codex/hooks.json` (a top-level event object is accepted in the
Codex file too). A group has an optional matcher and a list of
`{"type": "command", "command": "..."}` handlers. Matchers are exact tool
names, case-insensitive, so `Bash` and `^Bash$` both match keel's `bash` tool.
`|` and `,` separate alternatives. `PreToolUse` runs after permission allows
the call and before the tool. `PostToolUse` runs after the tool returns.
`SessionStart` runs once per harness run; plain stdout, or JSON
`additionalContext`, is appended to the system prompt and does not stop the
session.

A hook is a child process with the workspace as its working directory and the
event JSON on stdin. The keel process is not sandboxed to run it, and the
command is not sent through `bash`, so it stays outside any later `--sandbox`
applied to `bash` and `jobs`. Claude Code and Codex block `PreToolUse` on exit
code 2. Keel blocks the tool on any non-zero exit, and the tool error includes
the hook command. Exit 0 with `permissionDecision: "deny"` or
`decision: "block"` also blocks. A non-zero `PostToolUse` cannot undo the tool;
the result becomes an error that names the hook. Only synchronous command
hooks run. `SubagentStart` and `SubagentStop` follow the same command-hook
contract around child subagent execution, matching on the subagent profile name.

## Subagents

`keel-core/src/subagent/` implements an opt-in orchestrator-worker subagent
runtime behind the `agent` tool (`Harness::with_subagents`, CLI `--subagents` or
`KEEL_SUBAGENTS=1`). It lives in `keel-core` rather than `keel-tools` so
`keel-tools` stays model-blind and the one-way crate graph (D-002) is unchanged.

**Built-in roles and discovery.** Four built-in profiles ship embedded in
`keel-core`: `explore` (read-only codebase researcher), `plan` (read-only
architect), `worker` (scoped read-write implementer), and `general`
(open-ended read-write). `SubagentCatalog::discover` overlays custom agent
definitions with deterministic precedence (later wins):
`~/.codex/agents/*.toml`, `~/.claude/agents/*.md`, `~/.keel/agents/*.{md,toml}`,
then the same three folders inside the workspace. Claude Code Markdown YAML
frontmatter (`tools`, `disallowedTools`, `model`, `reasoning`, `maxTurns`,
`readOnly`, `isolation`, `skills`) and Codex TOML (`developer_instructions`,
`sandbox_mode`, `model`, `tools`, `isolation`) are both supported, with
PascalCase tool names normalized onto keel's lowercase names.

**Execution, parallelism and resume.** `AgentTool` declares
`parallel_safe() = true` and `timeout() = None` (enforcing
`min(parent_deadline, default_timeout)` internally while each inner tool keeps
`ToolLimits::timeout`). Consecutive `agent` calls in a parent turn fan out
concurrently through `Harness::run`'s batch runner, bounded by a tree-wide
concurrency semaphore (`max_concurrent`, default 4). Non-worktree write
subagents additionally serialize on a shared workspace write lock so parallel
writes never collide. Each completed child keeps its `Session` snapshot in
memory and persists its own JSONL log under `<parent>.subagents/<id>.jsonl`
(log version 5 adds an auxiliary `subagent` summary record to the parent log),
allowing the parent to continue any child with `resume: "<subagent_id>"`.

**Non-escalation and isolation.** A child can never escalate capabilities beyond
its parent: tools are filtered from the parent's configured registry, nesting is
capped at `max_depth` (default `1`, ceiling `3`, stripping `agent` at max
depth), parent `--plan` mode refuses write-capable subagents, read-only profiles
run under `plan_mode = true` (confining `bash` to `SandboxMode::PlanReadOnly`
when supported), parent `--sandbox` is always inherited, interactive `Ask`
prompts tag the subagent id, and cancellation propagates through a child
`CancellationToken`. Passing `isolation: "worktree"` checks out a locked,
hardened git worktree under `KEEL_DATA_DIR/worktrees/...` (outside the user's
repo); clean worktrees are removed automatically on finish while dirty
worktrees are unlocked and reported with their path, branch and `diff --stat`.

**Usage and live visibility.** Child token usage (including any child
compaction summaries) accumulates into `RunOutcome::subagent_usage` rather than
the parent's `usage` or message history, so child turns never skew the parent's
compaction trigger. While a batch runs, `Harness::run` polls the subagent event
channel alongside `run_batch` via `tokio::select!`, streaming
`RunEvent::Subagent` lifecycle events live to the caller and CLI indicator.

## Tools

`keel-tools` is a library. It knows nothing about models, protocols or SSE.

**`Tool`** — `name`, `spec` (the schema the model sees), `summarize` (one line
for the UI), `parallel_safe`, `execute(context)`. Arguments arrive as raw JSON
text, exactly as the model produced them; the tool parses its own arguments, so
a malformed call is a tool error rather than a harness error.

**`ToolRegistry`** — a `BTreeMap` from name to tool. Encoding a request asks for
`specs()`; execution looks up by the name in the call. Ordering is stable, which
keeps prompts and tests stable.

**`Workspace`** — the sandbox. Tools never receive a host path; they resolve
relative paths through a root. `..` is rejected lexically before any filesystem
call. On Unix the file tools do not resolve a path and then open it: every
component is opened with `openat` from an open root directory descriptor, with
`O_NOFOLLOW` and `O_CLOEXEC`, and writes create missing parents with `mkdirat`
at each level. A symlink swapped in between the lexical check and the open
therefore cannot redirect the open outside the root; symlinks inside the root
are refused too, rather than followed. The refusal names the requested path and
points at `bash cat` as the trusted escape hatch. The root descriptor is opened
once with `O_DIRECTORY | O_NOFOLLOW` and shared by clones of the workspace.
`read`, `write` and `edit` run their blocking descriptor I/O on the blocking
pool. `write` and `edit` replace atomically: the new bytes go to a `.keel-*`
temp file created with `openat` in the target's directory
(`O_CREAT | O_EXCL | O_NOFOLLOW`), are fsynced, renamed over the target with
`renameat`, and the directory is fsynced best-effort. A failed write leaves the
old file intact. An existing target's permission bits are applied with `fchmod` right
after the temp is created, masked with `0o777`: the new inode does not carry
setuid, setgid or sticky bits, which an in-place write would have cleared. A
new file gets the process umask through the `0o666` create mode. The target is opened `O_WRONLY | O_NOFOLLOW | O_NONBLOCK` before
the temp is created, so a read-only file is refused rather than replaced just
because its directory is writable. `fstat` must report a regular file, so a
FIFO, socket or device is refused instead of hanging the blocking thread or
being replaced by a regular file. Because the temp entry is created beside the
target, replacement needs write permission on the directory; a writable file
in a read-only directory can no longer be rewritten. The cost is inode
replacement: a replaced file gets a new inode, so hard links keep the old
contents, and ownership, ACLs and extended attributes are not copied.

`bash`, `glob` and `search` still hand a canonical path to a child process, so
they use the canonicalizing resolvers: the lexical check catches `..`, then the
nearest existing ancestor is canonicalized and must start with the canonical
root. That closes the ordinary symlink escape but not a swap between that
canonicalization and the child's own open, which is why those tools are
policy-scoped. `bash` in particular is not OS-confined; it starts in the
remembered directory or the workspace root, but the command can `cd` and read or
write anything the user can.
`glob` and the `ignore` walker behind `search` skip symlinks by default. On
non-Unix the canonicalizing fallback is used for every tool and the TOCTOU
window remains; Windows is covered by the same CI job as Linux and macOS, so
the fallback's paths and error text are tested, but it is still not
descriptor-relative. Tool output renders workspace paths with `/` on every
platform, and `bash` results normalize CRLF to LF, so a transcript means the
same thing on every OS. On Windows `bash` prefers Git Bash (`KEEL_BASH`, the
standard Git for Windows install roots, or the install root of `git.exe` on
`PATH`); if none is found it falls back to plain `bash`, which is the WSL
launcher in `System32` when Git for Windows is not installed.

Parallel execution is the run loop's, not the tool's. Consecutive calls whose
tools return `parallel_safe()` run as one batch, at most eight at a time, while
a non-safe call is a barrier. Permission checks still happen sequentially before
a batch starts, so an `Ask` host sees one prompt at a time. `ToolStarted` is
emitted in call order as each call is prepared; executions are polled with
`join_all`, and `ToolFinished` and the transcript results are emitted in call
order after the batch, regardless of completion order. Cancellation still
leaves one result per call: an in-flight call gets `cancelled`, a call that
never started gets `cancelled before execution`.

`ToolOutcome` is text plus an optional `images: Vec<ImageAttachment>`. A tool
returns the text result and the images together, but the run loop does not put
an image inside a tool result: it appends one user message per image-producing
call, immediately after the results message and in call order. The message
starts with the attachment's caption (`image from view_image: <path>`) and then
for each image a `Content::Image` part. This works unchanged on all three
protocols because a user message with an image part is already encodable;
Anthropic's `tool_result` supports images, but OpenAI Chat's `tool` message is
text-only. `Content::Image` carries an optional `detail` hint. OpenAI Chat puts
it inside `image_url`, OpenAI Responses sends it beside `image_url`, and
Anthropic has no field and ignores it. A target with `supports_images = false`
is handled by the ordinary repair pass: it keeps the caption, replaces each
image with `[image omitted: <mime>]`, and records `RepairNote::DowngradedImage`.
Images are charged a flat 2,000 tokens and the base64 payload stays in the
canonical history and log.

**`PermissionGate`** — `AllowAll`, `DenyAll`, or `Ask`. `Ask` sends a
`PermissionRequest` (tool, one-line summary, raw arguments, a responder) to the
host over an `mpsc` channel and waits. Cancellation, a dropped responder, or no
host at all is a denial. `Harness::new` defaults to `DenyAll`; an embedder must
opt in.

Built-ins:

| tool | does | notes |
|---|---|---|
| `read` | reads a text file with offset/limit | every line carries a right-aligned 1-based number and `→`; rejects binary content, notes the line range |
| `write` | creates or overwrites a file | atomic replace; creates parent directories; keeps an existing mode; strips a wholly numbered read block |
| `edit` | replaces one exact string | atomic replace; accepts a copied `read` gutter when the literal fails; zero or multiple matches is an error unless `replace_all` |
| `apply_patch` | applies a unified diff with several hunks or files | validates every hunk in memory before any write; strict content with trailing-whitespace tolerance; not full `git apply` |
| `bash` | `bash -lc <command>` from the session's remembered directory (Unix) | `cd` persists between calls and across `--resume`; a missing directory falls back to the workspace root with a note; timeout, cancellation, non-zero exit is an error result |
| `jobs` | background commands in their own process groups (Unix, opt-in) | `start`/`poll`/`wait`/`kill`/`list`; bounded head and tail; session drop kills and reaps |
| `glob` | path patterns | ignore-aware walker, `literal_separator` |
| `search` | ripgrep `--json` | case sensitivity, glob filter, result cap, bounded before/after context |
| `view_image` | shows a local raster image | PNG, JPEG, WEBP or GIF by magic bytes; SVG refused with a rasterise hint; 2 MiB cap; width/height from the header; image sent in a follow-up user message |

`read` renders one file line per output line as `{:>6}→{text}`: a right-aligned
line number, the `→` marker, then the file line unchanged. The number is the
real 1-based file line even when `offset` starts in the middle, so a search
result's `path:line:` can be read directly and a multi-hunk patch's `@@` range
can be checked against what the model saw. `offset` is still 0-based, `limit`
still counts file lines, and a partial range keeps `[lines A-B of N]`. The
gutter is display only: `edit` first tries the literal `old_string`, then, if
that finds nothing, strips a uniform consecutive gutter from the block and
tries the stripped text once. `new_string` loses its gutter only when it has the
same numbered shape. `write` applies the same conservative rule to the whole
`content` block and reports the strip in its result. A block that does not
parse as read output is passed through unchanged, so file content that merely
looks numbered is safe.

`bash` keeps only the working directory between calls. On Unix the tool wraps
the command in a login shell that `cd`s to the last recorded directory,
installs an `EXIT` trap that appends `pwd -P` to a private temporary file, and
re-exits with the command's exact status; stdout and stderr are untouched. The
record is read before the call and written after it while the tool's async
mutex is held across both, so concurrent calls on one tool instance serialize
and one call's `cd` is the next call's start. The value lives in the session
log as a `bash_cwd` record (log version 4), which is why a fresh process after
`--resume` starts where the previous run stopped. A record that is missing, is
no longer a directory, or cannot be entered falls back to the workspace root
and adds one `note:` line; a command that `exec`s or kills its shell skips the
trap and leaves the previous record. Windows keeps the previous one-shot
behavior: every call starts in the workspace root. `read`, `write`, `edit`,
`apply_patch`, `glob`, `search` and `view_image` continue to resolve paths from
the workspace root; the shell's directory is not a second root. The full contract is in
`docs/notes/bash-cwd.md`.

`search` adds `context` (0-20 lines, clamped) and the `before`/`after`
overrides. Match lines stay `path:line:text`; context lines are
`path-line-text`, and a non-adjacent group starts after `--`, the GNU grep
convention. With no context argument the output is byte-identical to the old
format, which keeps the eval replay and prompts stable. `max_results` counts
matches, not context lines, and the result is still clipped by the same 64 KiB
head-and-tail truncation.

`apply_patch` parses the common unified-diff shape: one or more `---`/`+++`
sections, each with `@@ -old_start,old_count +new_start,new_count @@` hunks.
Context lines start with a space, removals with `-`, additions with `+`; an
optional `\ No newline at end of file` marker is honored. `a/` and `b/` prefixes
and tab-separated timestamps are stripped, and `diff --git`/`index` metadata is
ignored. A file can be created from `/dev/null`; deletion and rename are
rejected. Context and removed lines compare with trailing spaces and tabs
ignored, but content and leading whitespace must match, and a hunk is only tried
at its stated position plus the shift from earlier hunks: there is no fuzzy
relocation. Every hunk is applied to an in-memory copy first; a mismatch names
the file, hunk number, expected line and closest actual line, and no file is
written. If every context and removed line in the hunk carries a uniform,
consecutive read gutter, the mismatch adds a hint to remove the line-number
prefix; the patch itself is never stripped or shifted. A header-count mismatch
reports the declared and actual body counts and says to fix the header or use
`edit`; a Codex-style `*** End Patch` is rejected as not part of a unified
diff. Only after every file validates are the files replaced through the
same atomic `edit_file`/`write_file` path. The tool checks the preimage
before each write and reads back the postimages before reporting success.
On failure, it attempts to restore acknowledged writes only while their
postimages still match. It then checks the attempted targets against their
original contents or absence. A residual or unreadable target, or a newly
created parent directory left behind, is reported as an unknown effect.
This is a byte and presence check, not transaction isolation, metadata
restoration, or a guarantee against concurrent writers. The tool is narrower
than `git apply`: no binary patches, mode changes, copies, renames, dry-run
or fuzz.

For scoped Unix workspaces that opt in, successful `write`, `edit`, and
single-file `apply_patch` can return bounded observed text for an app diff.
The tool must observe the preimage (or known absence) and read back the
expected postimage. An unscoped workspace, unreadable or oversized file,
unsupported input, or ambiguous preview gets no diff. Multi-file patches
retain their tool outcome but don't invent a single-file preview. The
evidence is app-facing metadata, not model tool-result text.

Every built-in's `spec().description` has four labelled lines: `Use when`,
`Prefer`, `Returns`, and `On failure`. The `Prefer` line is where the model is
told to use `search` for file contents, `glob` for paths, and `bash` only for
work the structured tools cannot do. Names and JSON schema shapes are part of
the wire contract; the description text is not, so it can change without a
protocol change (the golden bodies still record the text they send).

Failure results are actionable rather than bare: each names the value that
caused the error and the next step. `edit` with zero matches says to `read` the
file and copy the exact text; multiple matches say to add context or set
`replace_all`. A path that escapes the sandbox names the workspace root, and a
missing path points at `glob` or `write`. A malformed glob or regex names the
pattern and the syntax to use. A non-zero `bash` exit keeps the exit code,
stdout and stderr, and adds a retry hint; a timeout names the command and the
cap and stays a typed `ToolError::Timeout` (now carrying a message), so
embedders can still distinguish it; a write failure names the file or parent
directory and says whether to check permissions, disk space, or the parent
path. Successful file operations (`read`, `write`, `edit`, and
`glob`/`search` with matches) keep their text. The `glob` and `search`
no-match lines are `Ok` results, not errors, and now carry check-the-pattern
guidance.

`bash` and `search` shell out, so they need `bash` and `rg` on `PATH`. Tool
output is truncated to 64 KiB by default, keeping a 60/40 head-and-tail split
with an explicit marker, so a failure at the end of a long log stays visible.

### Background jobs (Unix, opt-in)

`builtin::jobs::JobsTool` is registered by the CLI's `--jobs` / `KEEL_JOBS=1`
opt-in, so the default registry, the normal chat request and the SWE-bench
runner stay unchanged. The Harbor Terminal-Bench adapter passes `--jobs`, so
its model gets the tool. Windows has no `jobs` tool: `--jobs` is rejected on
non-Unix, the module is not compiled there, and `bash` starts every call in the
workspace root. The API is one tool with an `action` field:

- `start` (`command`, optional `workdir`, optional `timeout_ms`) runs
  `bash -lc` in the workspace (or the resolved `workdir`) with
  `process_group(0)`, so the child is its own process-group leader and its
  process group is the child pid. It returns `job: N`, the pid, state and the
  effective timeout. The job is held by the tool, not by the call, so it
  survives later `bash` calls and model turns.
- `poll` (`job`, optional `offset`, `view`, `max_bytes`) returns the job state,
  pid, elapsed time, timeout, absolute output offsets, retained/dropped counts
  and `next offset`, followed by the requested bytes. `view` is `new` (the
  default, from `offset`), `head` (the oldest retained bytes) or `tail` (the
  newest). `max_bytes` defaults to 16 KiB and is capped at 32 KiB so the
  harness's 64 KiB result limit still leaves the header intact.
- `wait` (`job`, optional `timeout_ms`) polls every 25 ms until the job stops
  or its own bound expires, then returns the same view. A cancelled `wait`
  returns `ToolError::Cancelled` and leaves the job running.
- `kill` marks a running job killed, signals its process group, and reaps the
  direct child. `list` shows every job in id order.

Output is stored as a 64 KiB head plus a 1 MiB `VecDeque` tail; two detached
reader threads append stdout and stderr under one mutex in arrival order, so
mixed output is approximate interleaving but never blocks the harness. A `new`
read below the retained tail reports the skipped byte count and resumes at the
oldest retained tail byte; the head remains readable first. Job status comes
from `Child::try_wait`, never from pipe EOF, so a grandchild that keeps the
stdout pipe open does not delay `wait`, `start` or drop. Reader threads are
detached and hold only the output buffer.

Each job has a deadline at `started + effective timeout`. `timeout_ms` defaults
to 10 minutes and is always clamped to 30 minutes. When `ToolLimits.deadline`
is set (the CLI reads `KEEL_TASK_DEADLINE_MS`; embedders can use
`Harness::with_deadline`), the job timeout is also clamped to the remaining
wall-clock budget, a `start` after the deadline is refused, and the harness
stops with `RunStop::TaskTimeout` at the next turn boundary. A monitor
thread wakes at the deadline and sends SIGTERM then SIGKILL to the group even
if the model stops polling. A command that calls `setsid` creates its own
session, so that service survives the job timeout; that is the documented
escape hatch for a service the task still needs.

Drop drains the job table, sends SIGTERM to every group, waits one 150 ms
grace period, sends SIGKILL, then reaps each direct child with `wait`. That
covers a normal end, an error, a cancelled run and a panic unwind, and it is
idempotent with an explicit `close`. Entries are never reused, and the table
is capped at 64 jobs.

### MCP tools

`keel-mcp` is a tool source, not a second harness. It connects to configured
servers, performs the MCP handshake, fetches `tools/list`, and wraps each remote
tool in `McpTool`, which implements `Tool`. `Harness` therefore treats an MCP
call exactly like a built-in: the permission gate runs first, the same
`ToolLimits` timeout wraps it, cancellation drops the future, and
`truncate_output` applies to the final text.

Configuration is per workspace at `.keel/mcp.toml`. Starting it is an explicit
CLI opt-in: `chat --mcp`, `tools --mcp`, or `KEEL_MCP=1` for scripts. Without
it, `chat` and `tools` read the file only to print parse warnings and one
"configured but not started" line for valid servers, list no MCP tools, and
start no server, stdio or HTTP. The `enabled` flag is a secondary filter after
opt-in. `keel route --workspace DIR` names enabled servers without starting
them. `keel tools` shows the registry with a `SOURCE` column and truncates
descriptions.

A server is exactly one transport: `command` runs a stdio child, `url` names a
Streamable HTTP endpoint. A server with both or neither is skipped with a
warning. A stdio server command is arbitrary code with the user's full
privileges, outside the workspace sandbox, equivalent to `bash`. An HTTP server
is contacted only after the same opt-in and receives exactly the static headers
in the file. Neither `--yes` nor the tool permission gate applies to startup;
the opt-in is the trust decision. Config is parsed one server at a time, so one
bad entry is a warning and does not disable its neighbors. `args` and `env`
apply only to stdio; `headers` applies only to HTTP, and a wrong pair is a
warning that leaves the server usable. Header values expand `${VAR}` once from
the process environment; a missing or empty variable, a non-token name, a
CR/LF or other non-visible byte, or a reserved transport header skips that
server. Only `http` and `https` URLs are accepted, with no userinfo and no
fragment. Header values are redacted from `Debug`, warnings and errors.
`startup_timeout_ms` is clamped to 60 seconds, and the handshake and all
`tools/list` pages share one deadline.

`McpClient` is the shared seam: start/connect, `list_tools`, `call_tool` and
`shutdown` dispatch to the stdio or HTTP transport, while the handshake,
pagination, result rendering, timeout and error taxonomy live once.

**stdio transport.** The wire is newline-delimited JSON-RPC 2.0 over stdio.
Keel offers MCP `2025-06-18` and accepts `2025-06-18` or `2024-11-05`; it sends
`notifications/initialized` after a successful handshake. `tools/list` follows
`nextCursor` to a bounded page/tool count. A dedicated reader task skips blank
lines, strips CRLF, routes responses by numeric or numeric-string id, ignores
notifications, answers `ping`, and returns `-32601` for another server-initiated
request. It never routes a method-bearing message to a pending call. A method
without an id is a notification; a response with an unknown or unusable id is
logged distinctly under `KEEL_MCP_DEBUG`. A 1 MiB line cap is enforced before
allocating more. A malformed, non-UTF-8 or overlong line marks the server
closed, fails every pending call, and kills and reaps the child. A dead server
is not restarted.

One writer task owns stdin and writes each line whole. A cancelled or timed-out
call removes its pending entry, sends `notifications/cancelled`, and never
interrupts a partially written line, so the next call still behaves. The request
line is still delivered, so a timed-out call may already have executed on the
server. Dropping the last client aborts both tasks, sends `start_kill`, and
relies on `kill_on_drop` as a fallback. The stderr pipe is drained into a
bounded tail so a crash warning can say something and a chatty server cannot
block.

**Streamable HTTP transport.** One JSON-RPC request is one POST to the
configured URL with `Content-Type: application/json`, `Accept:
application/json, text/event-stream` and the configured headers. A `200` with
`application/json` is one message; a `200` with `text/event-stream` is read as
SSE `data:` frames, one JSON-RPC message per frame. Notifications are ignored;
a server-initiated request is answered with a bounded, best-effort `-32601`
POST. After `initialize`, every request carries `MCP-Protocol-Version` with the
negotiated version and `Mcp-Session-Id` when the server offered one; the
`initialize` POST carries neither. `202 Accepted` is success for notifications.
The response body, an SSE line and an SSE frame are each capped at 1 MiB, and a
JSON-RPC batch array is a protocol error because `2025-06-18` removed batches.
A stream that ends before the matching response is a protocol error.

Non-2xx responses read a bounded body and map to typed errors: 401/403 mean the
server rejected the request, and the message asks the user to check the URL and
any configured headers; 404 after a session means the session expired and keel
must restart; 429/5xx carry the status. No MCP call is retried. The HTTP client
follows no redirects, so the session and configured headers cannot move to
another origin. There is no writer task: `reqwest`'s client is cloneable and
each call owns its POST, so `parallel_safe` calls overlap naturally.
Cancellation or timeout drops the in-flight request and spawns a bounded
`notifications/cancelled`; shutdown sends `DELETE` with the session id and
ignores its error, as does dropping the last client. HTTP errors never mention
stderr, and configured header values are scrubbed from text the server
supplies, including JSON-RPC error messages and their `data`. The optional GET
server-to-client stream, SSE resumability (`Last-Event-ID`), JSON-RPC batching
and MCP OAuth are out of scope; authentication is the static header table,
expanded from the process environment.

Names are `server__tool`. Dots and colons in a remote tool name map to `_`;
other invalid or over-64-character names are skipped with a warning. If a
built-in or an earlier MCP tool already owns the qualified name, the later tool
is skipped with a warning. Remote metadata is bounded: a non-object
`inputSchema`, a schema without `type: "object"`, and a schema over 16 KiB skip
the tool; a missing `properties` is normalized to `{}` for the provider, and
descriptions are cut at 2 KiB with a warning.
Only text content is flattened; images, audio, resources and links become
placeholders, and `structuredContent` is used only when `content` is absent. A
JSON-RPC error, `isError: true`, a closed server, or a protocol error is a tool
result with `is_error` set, never a harness error.

Each call uses `ToolContext.limits.timeout` and honors `ToolContext.cancel`.
The stdio client keeps a request-id pending map; dropping a call removes its
entry and sends `notifications/cancelled` on a best-effort writer send, so the
harness can return one `cancelled` result without waiting for the server. The
reader keeps draining stdout, so a server that writes while a call is cancelled
cannot block on a full pipe. The HTTP path has no pending map or writer: a
cancelled call drops its POST future and sends the same notification on a
detached, bounded task. MCP tools are barriers by default; `parallel_safe =
true` opts a server into the bounded batch. Commands run with `env_clear` plus
an allowlist and a small baseline such as `PATH` and `HOME`. That is hygiene,
not a security boundary: the arbitrary command can still reach anything the
user can, and `env_clear` drops variables such as `SSL_CERT_FILE` and `XDG_*`
unless listed. `args` is free-form; never putting secrets there is guidance,
not enforcement. HTTP header values are the only credential source for a URL
server; there is no OAuth flow, keyring lookup or interactive prompt, and the
server sees every configured value on every request.

`keel-evals` wraps these tools for replay without changing them: the temp
workspace path becomes `<workspace>`, `search` result lines are sorted, and the
eval shell rejects `find`, `ls`, `stat`, `du`, and `tree` because their output
depends on the machine. The model is told to use `glob` instead; the permission
gate is still `AllowAll` and every tool is registered.


## Where the decisions land

Summaries of `D-001`..`D-012` and `O-001`..`O-013` live in
[`docs/decisions.md`](decisions.md).

| Decision | Code |
|---|---|
| D-001 own the provider seam | `keel-llm-protocol` implements the wire; no third-party unified client |
| D-002 hybrid, Rust-native | `Route`, per-model protocol, generated-catalog-shaped data, mock-wire tests |
| D-003 Pi replay discipline | `Source` on every model part; `repair_transcript` is one pure pass |
| D-004 coverage | four `ProtocolId`s; Chat, Messages and Responses implemented; Google is a typed "unsupported" |
| D-005 Antigravity is a provider | catalog entry + auth data; its protocol module is first-party in M11 |
| D-006 Rust | workspace, traits, enums, no `unsafe` |
| D-007 tool execution | `Tool` + `ToolRegistry`, `Harness` loop, channel permission gate, descriptor-relative workspace on Unix, ordered parallel-safe batches, and the opt-in `jobs` table behind the same `Tool` seam |
| D-008 scripted wire, goldens, recorded streams | `keel-testkit` faux server, `keel-llm-protocol` golden requests (`UPDATE_GOLDEN=1`), offline borrowed decoder fixtures, first-party NeuralWatt cassettes (M8), `keel-evals` replay/live suite |
| D-009 stateless Responses replay | `store: false`, `{"id", "encrypted_content"}` reasoning signatures, `call_id` addressing, tool calls emitted at `output_item.done` |
| D-010 ordered request-keyed cassettes and manifest | `CassetteServer`'s cursor (422 miss) + loopback `Recorder` with header/query/body redaction, `UPDATE_CASSETTE=1`, `scenarios.toml` coverage gate |
| D-011 MCP tools are ordinary tools | `keel-mcp` stdio and Streamable HTTP client + `McpTool` adapters; explicit `--mcp`/`KEEL_MCP=1` opt-in; `server__tool` naming; unsafe-by-default barriers; `keel-cli` starts opted-in `.keel/mcp.toml` servers and the harness applies the same gate, timeout, cancellation and truncation |
| D-012 stream idle timeout | `EventStream` re-arms a per-chunk timer and ends at a terminal event in `keel-llm-route/src/client.rs`; `KEEL_STREAM_IDLE_TIMEOUT_SECS` (default 300, `0` disables the streaming bound) and `Client::with_stream_idle_timeout` (clamped at 30 years); no total deadline; non-2xx error bodies capped; transport retries only before a successful stream opens |

## Protocol module anatomy

A module implements two traits:

```rust
trait Protocol {
    fn id(&self) -> ProtocolId;
    fn compat(&self) -> Compat;
    fn encode(&self, request: &Request) -> Result<EncodedRequest, LlmError>;
    fn decoder(&self) -> Box<dyn StreamDecoder>;
}

trait StreamDecoder {
    fn frame(&mut self, data: &str) -> Result<Vec<LlmEvent>, LlmError>;
    fn finish(&mut self) -> Result<Vec<LlmEvent>, LlmError>;
}
```

`encode` owns body shape and the headers the protocol requires.
`StreamDecoder` owns the state machine. Neither knows where the bytes came from.

Responses is the odd one out: it is event-sourced rather than delta-shaped. Each
frame names an event and an output item, `response.completed` is the terminal
event (there is no `[DONE]`), and reasoning comes back as an opaque
`encrypted_content` blob with an item id. keel stores both in the part's
signature as JSON so a `store: false` transcript can be replayed without
server-side state. A tool call is addressed by `call_id`, not by item id.
`output_item.done` supplies the name and complete arguments. The decoder
holds that call until the response itself confirms completion.

Event contract:

- `TextDelta` / `ReasoningDelta` / `ToolInputDelta` are progress only.
- `TextEnd` / `ReasoningEnd` / `ToolInputEnd` / `ToolCall` are authoritative.
- `Usage` is cumulative; the assembler assigns, it does not add.
- A provider-confirmed `Done` or an `Error` ends the stream. Progress
  and raw end-of-file do not prove completion.
- Event `index` values are stable slots; ordering of parts is by index.
- Tool calls are keyed by `index` when the provider sends one, and by call `id`
  otherwise. Gemini's OpenAI-compatible endpoint sends parallel calls one per
  chunk with no index; keying by index alone merged them into one malformed
  call. Chat may normalize an explicit `stop` with complete calls to
  `ToolUse` for compatible providers. A terminal length, refusal, filter or
  cancellation never releases pending tool calls.
- An unconfirmed end of stream reports a retryable network error; the primary
  attempt budget still governs replay. An explicit compatible stop may finish
  at a clean transport close without a separate marker.

## Prompt caching

`Request::cache` is the only place a policy lives; `Session::with_cache` sets it
for every model turn, and the default `Auto` is what every caller got before M10
(plus the OpenAI key). Compaction summaries always use `None`: they are one-shot
requests over a different message list, so session positions need not fit and
their dropped-position warnings would not be surfaced on that path. `Route` does
not carry a policy: the protocol module decides how to express it. `keel chat`
chooses between `auto` and `none` with `--cache`, or `KEEL_CACHE` when the flag
is absent; strict OpenAI-compatible endpoints that reject `prompt_cache_key`
should opt out with `none`.

Breakpoint indices address the repaired request the encoder actually sends, not
the caller's un-repaired history: `repair_transcript` can remove failed turns
and merge blocks, so a caller deriving positions from its own log must run the
same repair first.

- `None` removes every cache field.
- `Auto` places the last system block and the last cacheable block of the final
  message for Anthropic, and a deterministic `prompt_cache_key` for OpenAI Chat
  and Responses.
- `Object` carries protocol-neutral `CacheBreakpoint`s (`System`, `Tool(i)`,
  `Message(i)`, `Part { message, part }`, `LastMessage`) and a `CacheTtl`
  (`5m`, serialized without a `ttl` field, or `1h`). Anthropic resolves each
  position against the emitted wire blocks, drops missing, non-cacheable
  (thinking/redacted) and duplicate targets, keeps the first four in the order
  given (caller priority) and warns about the rest; list durable tool/system
  anchors before a newest-turn breakpoint if those should survive the cap. A
  system-role message flattens to one block, so only part 0 addresses it; a
  later part is non-cacheable. OpenAI has no explicit breakpoint or TTL field,
  so it sends the key and warns `Unsupported` for what it cannot express; a
  five-minute TTL is OpenAI's default and is not warned.

The encoder sends the stable Messages API version `2023-06-01`. The
prompt-caching documentation checked 2026-11-19 shows `ttl` with no beta
header, so the encoder emits `ttl` without `anthropic-beta`; a test pins the
one-hour body and the absent header. A live Anthropic acceptance run for the
one-hour TTL is not part of the suite. The OpenAI key is a short FNV-1a hash of
the version, protocol, model, system text and tool names/descriptions/schemas;
it is stable across replays and identical prefixes, and excludes the provider
because protocol modules do not know it.

Warnings are typed on `EncodedRequest::cache_warnings` and rendered into the
existing warning stream by `Client::stream`, so a dropped breakpoint appears as
`LlmEvent::Warning` before the first provider frame and reaches
`StepOutcome::warnings` and the CLI. A pre-stream HTTP error opens no stream, so
there is no warning channel for it.

## Route anatomy

```rust
Route {
    provider, model,
    endpoint,            // base URL + protocol path
    protocol: Arc<dyn Protocol>,
    auth: Auth,          // none | bearer | optional bearer | header | query
    framing: Framing,    // Sse
    headers,             // static per route
}
```

Auth is a reference, not a value: `CredentialRef { env, store_key }` is resolved
per request through `SecretResolver`. Resolution order is environment first,
then the store. `EnvResolver` implements environment-only lookup and is still
what `Client::new()` uses; `StoreResolver` layers the persistent store behind
it, and `keel chat` passes that resolver to `Client::with_resolver`.

The store is JSON at the platform config path (`KEEL_CREDENTIALS` overrides it):
`{ "version": 1, "credentials": { "<key>": "<secret>" } }`. Keys are account
labels; `build_route` uses the provider id from the catalog. On Unix the file is
written 0600 and a directory the store creates is 0700; an existing override
parent is left alone, because changing an arbitrary user-chosen path would be
harmful. A symlink at the credential path is refused (the read opens with
`O_NOFOLLOW` after a metadata pre-check), while a symlinked config directory is
followed and never chmodded, so a dotfiles-managed or synced directory works.
The reader opens with `O_NONBLOCK` and requires a regular file, so a directory,
FIFO or other special file is refused instead of blocking. It does not check the
mode of a file it did not write; 0600/0700 are guarantees for writes. Writes go
to a private temporary file in the same directory, are fsynced, and are renamed
over the target, so a reader sees either the old file or the new one, never a
partial one. Temp creation retries on name collision left by an earlier process,
and the temp chmod is skipped when the create mode is already 0600 (some
filesystems reject `fchmod`).

`StoreResolver` keeps a snapshot. Resolve checks env, then the snapshot; a hit
does not read the file. Empty or whitespace-only values count as absent, like an
empty environment variable. A miss takes a refresh lock, reloads the file once,
and stores the new snapshot with a new generation. Concurrent callers that
observed the older generation use that reload's result instead of reading again.
A failed reload leaves the old snapshot in place and is surfaced as a typed auth
error; optional bearer auth is the exception and treats a broken store as
absent, keeping anonymous local servers working. There is no TTL: OAuth refresh
is M11, so a cached key lives until the process ends or `reload()` is called.
Errors and `Debug` include keys, variable names and paths, never values.

Concurrent `keel auth set` processes have no cross-process lock: each write is
atomic, but the read-modify-write can lose one of two simultaneous updates
(last-writer-wins). Windows uses the per-user `%APPDATA%` ACL; CI runs the store
tests on Windows and a Windows-only auth test covers the `%APPDATA%` default
path, but it does not assert ACL specifics.

## Transcript repair

`repair_transcript` is pure and returns notes, not mutations. Order matters:

1. Drop failed assistant turns (`error` set, or stop reason `Aborted`/`Error`).
2. Drop reasoning that is not portable to the target: unsigned reasoning from
   another origin, and redacted reasoning from another origin.
3. Downgrade images the target cannot see to `[image omitted: <mime>]`.
4. Drop messages with nothing replayable left.
5. Hoist system messages that landed between a tool call and its result, since
   they would break the call/result adjacency the wire requires.
6. Normalize tool call ids into the target's charset and length, rewriting the
   matching results through the same map.
7. Walk forward with a set of open calls: results that answer no open call are
   dropped, calls that never got a result get a synthesized error result placed
   first in the next user turn.

The raw history is never rewritten. Repair produces the view for one request, so
failed turns remain inspectable.

## Stream idle timeout

`Client` sets a 30 s connect timeout and no total request deadline. Once the
response status is known, `EventStream` arms a separate timer that measures the
gap between body chunks. Every chunk re-arms it. If the gap reaches
`KEEL_STREAM_IDLE_TIMEOUT_SECS` (default 300; `0` disables the streaming
bound), the stream yields one `Err` with `ErrorKind::Timeout` and the message
`no data from the provider for 300s`, then ends. Text, reasoning and tool-
argument deltas all count as data; a two-minute generation that keeps streaming
is unaffected, while a provider that sends headers and then goes silent is
bounded. The timer is clamped at 30 years so re-arming cannot overflow.

A terminal event ends the stream: once the decoder queues `Done` or `Error`, the
rest of the HTTP body is ignored. Responses uses `response.completed`; Chat
and Messages end at their respective `[DONE]` and `message_stop` markers.
Compatible Chat or Messages streams can also finish at a clean close with a
valid explicit stop reason. Pending tool calls still require a compatible
successful terminal. A body left open without a terminal event remains subject
to the idle timeout.

A non-2xx response reads its error body under a 30 s total cap, or the idle
bound when that is smaller. A stalled error body is classified from the HTTP
status and carries the status code, so a stalled 429/5xx body cannot block
`stream_with_retry` before its retry, and a stalled 401 stays non-retryable.

The streaming timer lives in `EventStream` after `Client::stream` returns.
Once a successful response stream is handed to the caller, transport never
replays it. The error reaches the harness's per-step policy, which may retry
under the existing repair rules (see [Retry boundary](#retry-boundary)).
Embedders can override the bound with `Client::with_stream_idle_timeout`.

## Retry boundary

The harness gives each model step one allowance for primary requests.
By default that is one request plus at most two retries, whether failures occur
before the stream opens or while reading it. A follow-up model step after tool
results gets a fresh allowance. `--max-attempts` changes this limit.

Each primary request calls `Client::stream` once. For a retryable failure,
`Harness` applies `RetryPolicy` to the cumulative count for the step and emits
one `RunEvent::Retrying` with the failed request number, typed cause summary,
and backoff. The next request number is the failed request number plus one.
Provider `Retry-After` hints are honored up to the policy's cap. Cancellation
interrupts the backoff and prevents the next request.

Input is committed once when a stream opens. A failed streamed reply stays in
history, but `repair_transcript` excludes it from the next request. Tool calls
from failed replies are never executed. Invalid requests, auth, quota, decode,
and abort errors are not retried. Exhaustion preserves the terminal provider
failure instead of replacing it with a synthetic limit error.

When budget remains, context overflow can trigger one compaction and one
primary replay for that step (see [Compaction](#compaction)). The summary is a
distinct side request, not another primary model attempt; it and standalone
`Session` calls keep `Client::stream_with_retry` for pre-stream failures.
Context recovery does not reset the primary allowance; if exhausted, the
original overflow is returned without another summary. Model fallback is not
implemented (O-004 remainder).

## Catalog

The catalog has three layers, merged by provider and model id. Precedence,
highest first: a runtime overlay, the checked-in overlay, the generated
snapshot, and struct defaults.

- `catalog/models.dev.toml` is a committed snapshot of model facts generated
  from <https://models.dev>: ids, names, context and output limits, and
  tool/image/reasoning capabilities. It is keyed by models.dev ids, and an
  overlay `models_dev_id` maps a keel id onto one. It is written only by
  `keel-catalog-gen`; provenance and the MIT license are in
  `catalog/PROVENANCE.md`.
- `catalog/overlay.toml` is the checked-in keel overlay. It carries provider
  `base_url`, `base_url_env`, auth and notes, plus per-model `protocol`,
  optional `path`, `compat` overrides, and pins for facts that must not move
  when the snapshot is refreshed. A value here wins over the snapshot; a field
  omitted here comes from the snapshot. Models.dev does not carry a protocol,
  so every model names one here.
- The optional runtime overlay (`KEEL_CATALOG`, else
  `$XDG_CONFIG_HOME/keel/catalog.toml`, `~/.config/keel/catalog.toml` or
  `%APPDATA%\keel\catalog.toml`) is parsed as a patch. Every field except an
  entry's `id` is optional when patching an existing entry, so it can override
  one field without restating the entry. It can also append a provider or
  model; existing order is preserved and new entries append in file order. A new
  provider needs a name, a base URL (or `base_url_env`) and at least one model;
  a new model needs a name and `protocol`. `auth` is replaced as a whole, while
  `capabilities` and `compat` merge field by field. There is no remove operation
  and no way to clear `base_url_env`, `notes` or a model's `path`. A provider
  listed twice in one patch applies in order and prints a warning.

`Catalog::builtin` embeds the two committed files with `include_str!` and merges
them once. It never reads the environment or the filesystem, so a clean
checkout builds and tests offline and deterministically. `Catalog::load` adds
the runtime layer; the CLI uses it for `providers`, `models`, `route`, `chat` and
`repair`. `keel-evals` keeps using `Catalog::builtin()`, so a runtime overlay
never affects cassette replay. A malformed runtime file, an unknown key, a
missing required field on a new entry, or any validation issue after the merge
produces one warning and the embedded catalog is used instead, so a bad overlay
never fails a run.

The generator is an explicit developer action, never a build step:

```sh
cargo run -p keel-catalog-gen -- --from /tmp/models-dev.json
cargo run -p keel-catalog-gen
```

It reads `overlay.toml` to learn which providers and model ids keel routes,
renders a snapshot, and writes through a temporary file in the destination
directory before renaming it into place. Any fetch, JSON parse, schema,
pinned-fact or provenance failure leaves the previous file byte-for-byte
untouched: that committed file is the last-known-good snapshot every build
embeds. A mapped model that models.dev no longer lists is reported and omitted;
regeneration refuses to write unless its overlay entry pins `name`,
`context_window`, `max_output_tokens` and `capabilities` (an explicit `0` counts
as a pinned window), because an unpinned name, window or capabilities value
would fail or silently change the route. The snapshot records today's UTC date
and `PROVENANCE.md` must record the same `Fetched:` date. Skipped providers and
models are printed on stderr.

`keel models` and `keel providers` keep their columns and row order; their
footer and notes text now name the snapshot and overlay, and both are pinned by
exact-output tests.

Each final model carries `protocol` (the wire it speaks, not the provider's
default), an optional `path` override, context and output limits (carried onto
the `Route` as `context_window` and `max_output_tokens`; zero `context_window`
disables compaction for a custom or uncatalogued route), capabilities (tools,
images, reasoning, cache), and `compat` overrides. Providers carry `base_url`,
an optional `base_url_env`, auth shape, and notes. Notes are documentation for
humans and are never used for routing.

## Testing

Seven layers. The default suite is offline; live recording is ignored and
opt-in:

1. **Scripted wire** (`keel-testkit`). A real socket serving a queue of turns.
   Chunks can be gated until the test releases them, a response can stall after
   its headers, and every request is recorded with its body. This is where
   cancellation, retry, chunk splitting and truncation are tested.
2. **Golden requests** (`keel-llm-protocol/tests/requests.rs`). One canonical
   request per policy and protocol (`Auto`, `None`, `Object`), encoded and
   compared byte-for-byte against a checked-in body. `UPDATE_GOLDEN=1` rewrites
   the files. A diff here means the request changed, which is the regression
   that matters most and the one a decode test cannot see.
3. **Recorded responses** (`keel-llm-route/tests/recorded.rs`). Raw SSE bodies
   captured from real providers and borrowed from opencode's MIT-licensed
   recordings, replayed through our framing and decoder. They are decoder
   conformance fixtures, not first-party keel captures; provenance and the MIT
   license are in `fixtures/recorded/PROVENANCE.md`. The
   Gemini recording is what exposed the missing-`index` merge; the Responses
   recordings drive its event-sourced decoder, including encrypted reasoning.
4. **Cassettes** (`keel-llm-route/tests/cassettes.rs`). A whole exchange
   replayed through `Client`, the route, the framing and the decoder: the
   request keel encoded, the status, the headers and the raw body. The request
   half comes from the encoder (`UPDATE_CASSETTE=1` rewrites it), so a changed
   request is a miss instead of a decode test that got weaker without anyone
   noticing. The player consumes interactions in recorded order, once each; a
   miss is HTTP 422 (non-retryable) and an unconsumed interaction fails the
   replay. `fixtures/cassettes/scenarios.toml` fails when a cassette on disk is
   not covered. Five entries are first-party whole exchanges recorded live from
   NeuralWatt (M8); the other two pair an encoder-produced request with a
   borrowed decoder fixture, so they are replay tests rather than captures.
5. **Behavioral evals** (`keel-evals`). Twelve coding tasks over a Python
   fixture. Replay loads one multi-turn cassette per task and drives `Harness`
   through the real client, route and decoder while executing tool calls against
   a temp copy; the task ends with one mechanical command that exits 0, never an
   LLM judge. A check has a 30-second deadline and bounded captured output: a
   hanging check fails the task, while chatty output is drained and truncated
   instead of stalling the suite. Live
   mode is `#[ignore]`d, opt-in, refused under `CI`, records through the
   loopback recorder with `deepseek-v4.1-flash`, and stops before a request
   would cross the $10 cap. A freshly recorded cassette replays from a temp file
   before it replaces the baseline. Cassettes are listed in
   `crates/keel-evals/fixtures/cassettes/scenarios.toml`; the committed baseline
   report is `crates/keel-evals/reports/live.md`. A pass requires a clean stop
   (`EndTurn` or `MaxTurns`) and a passing check; `Failed` and `Cancelled` fail,
   and never replace a committed cassette. Replay reports per task, not a
   `RunReport`; only live recording writes the aggregate report. The committed
   cassettes and report are the M3 run: 12/12, $0.039297. The twelve committed
   cassettes hold live NeuralWatt responses, so they are first-party captures
   too (M8). The shell guard is a
   token-based determinism aid, not a sandbox.
6. **MCP fixture and HTTP server** (`keel-mcp-testkit/tests/`). The
   `mcp_fixture` binary is a real stdio server, so the client and `Harness`
   tests exercise process startup, the handshake, pagination, progress, ping,
   unsupported server requests, CRLF and blank lines, string and out-of-order
   ids, malformed, non-UTF-8 and oversized lines, child reaping, mid-call
   crashes, a timeout followed by a usable call, cancellation, metadata limits
   including a zero-argument schema, and truncation without a network. The
   Streamable HTTP tests run against `FauxProvider` and cover the JSON and SSE
   response paths, session and protocol headers, configured headers, a
   server-initiated `-32601` answer, batch rejection, 1 MiB body/line/frame
   caps, 202/401/403/404/429/5xx mapping, a reflected header in a JSON-RPC
   error, a 202 answer to a request, no redirect following, cancellation,
   `DELETE` on shutdown, overlapping parallel-safe calls, and the unsafe
   barrier. A separate set
   asserts a missing or crashing server is a warning with no tools; a denied
   call uses a marker file (stdio) or a request count (HTTP) to prove it never
   reached the server. CLI tests prove config is not started or contacted
   without `--mcp`, is started with it, and reports parse warnings.
7. **Benchmark adapters** (`benchmarks/harbor/`). The Harbor `KeelAgent`
   uploads a Linux `keel` binary into a Terminal-Bench task container and runs
   one `keel chat` turn in the task workspace. Its unit tests stub Harbor's
   installed-agent API and drive a fake environment, so they assert the upload
   and `chmod` paths, the runtime env and data directory, prompt quoting,
   `skip_install` reconstruction, and extraction of the canonical trace plus
   the Harbor-specific trial metadata without Docker, a model key, or Harbor
   installed. Harbor runs the verifier after the agent, so the trace records
   `verifier_result=not_run` and leaves patch fields empty. A live Harbor trial
   is opt-in and never part of the default suite.

Credentials have their own tests in `keel-llm-route/tests/credentials.rs`, with
the CLI surface in `keel-cli/tests/auth.rs`: store round-trip and version checks,
0600/0700 modes on Unix, symlinked file refusal and symlinked-parent follow, FIFO
and directory refusal, empty-value fallback, optional-bearer behavior with a
broken or newer store, an atomic file replaced under a concurrent reader, env
precedence and fallback, missing-source text, `Debug`/error/CLI output checks
that no value leaks, one coalesced reload for sixteen concurrent resolves, two
concurrent `Client` requests that share one store read, a real `Client` request
authenticated only from the store, and query-string redaction in transport
errors with their causes. The CLI tests run the binary for `auth set/list/remove`,
check key validation before the prompt, reject extra arguments, and run `chat`
turns whose key comes only from the store and where the environment wins.

Workspace tests include a smoke test that swaps a directory for an outside
symlink while `open_existing` runs; it checks that any successful read is the
inside file, but the real race window is sub-microsecond, so it is not a
regression test for the old resolver. Internal-symlink refusal and `mkdirat`
parent creation are pinned deterministically. Atomic replacement is covered by
a failed write and a failed edit leaving the old bytes, mode preservation on
both paths, a new file's umask mode, no `.keel-*` temp left after success or
failure, a read-only file not being replaced, a FIFO and a Unix socket being
refused without blocking or replacement, special mode bits being dropped, an
`edit` that does not match leaving the file byte-identical, and a symlink
swapped in before the rename being replaced rather than followed. Harness tests prove concurrency
with a barrier that two tools on one turn can only pass together, check that a
`safe, unsafe, safe` turn never overlaps, compare a parallel run's results with
the same tools marked unsafe, run ten safe calls across the eight-call chunk
boundary, compare cancellation before a batch with the sequential loop, and
check that cancellation inside a batch still leaves one result per call.

The one-shot directory record has its own tests in
`crates/keel-tools/src/builtin/bash.rs`: a `cd` visible in the next call, a
fresh tool reading the directory from the session store, an explicit `workdir`
becoming the record, an exact exit code, a stdout byte-for-byte check with no
trailing newline, a removed record falling back to the workspace with a note, a
command that deletes its own directory, `exec` and `kill -9 $$` tolerance,
concurrent calls leaving one coherent record, the workspace root on the first
call, and the Windows workspace-root behavior. `keel-core` tests that the `bash_cwd` record is auxiliary, the newest
one wins, and reopening the log restores it. CLI tests drive two bash calls in
one turn (the second `pwd` sees the first call's `cd`) and a `--resume` whose
first bash call starts in a directory recorded by the previous run. The log
version 4 bump has a tombstone test for version-1, -2 and -3 files.

The `jobs` tool has Unix-only tests in `crates/keel-tools/tests/jobs.rs`: a
synthetic server-plus-test task starts a Python HTTP server, polls until its
ready line, runs a test script against it, kills the job and checks the port
and pid are gone; a 10 MiB writer reports a bounded retained size and reads in
monotonic chunks; a grandchild holding stdout open does not delay `wait`; a
255 ms timeout kills the direct shell and its child while an unrelated job
survives; a `setsid` service survives its job timeout until the test kills it;
a timeout is enforced by the monitor with no further poll; a job keeps printing
across foreground `bash` calls; drop leaves no orphan;
a cancelled `wait` leaves the job running; and a `ToolLimits.deadline` caps the
timeout and refuses a late start. Four unit tests cover the head/tail buffer
and the skipped-byte report; an integration test covers the job table and id
reuse. CLI tests pin the `jobs` listing under `--jobs` and drive `start`,
`poll` and `kill` through a real harness turn.

Catalog tests pin the two committed files to what is embedded, the eight
providers and all 21 model ids, protocols, endpoint paths, windows,
capabilities and deprecated status (`keel-llm-catalog/tests/providers.rs`),
generated-vs-overlay-vs-runtime precedence, a runtime overlay that appends a
provider and model, an empty overlay, a duplicate provider warning, an
unreadable file, malformed input and unknown keys falling back with a warning,
and unknown lookups. The committed snapshot's `fetched_at` is asserted equal to
the `Fetched:` line in `PROVENANCE.md`. The generator tests use a fixed JSON
fixture to prove that a parse, schema, dropped model missing a pinned fact or
provenance-date failure leaves the previous snapshot untouched, warnings are
forwarded before a later error, a successful run leaves no temporary file,
aliases keep the source id, and a skipped model is reported. CLI tests pin the exact `keel models` and
`keel providers` output and exercise a runtime overlay through both `models` and
`route`.

Plus the existing unit, repair, HTTP, session, tool and harness tests. Cassettes
are produced mechanically, never typed by hand: the recorder is a loopback proxy
that captures a live call, redacts credentials by header name, query name and
body pattern (bearer tokens, `sk-` keys, `AIza` keys, PEM blocks), and writes
the format the player reads. It captured five real exchanges from
NeuralWatt — chat text, a chat tool call, Anthropic Messages with a signed
thinking block, and two Responses turns — so those cassettes hold both halves as
the provider saw them, across all three protocols. The other two cassettes are
the second mechanical path: the request half is the encoder's output and the
response half is a borrowed decoder fixture; they are conformance/replay tests,
not first-party captures. Recording a non-loopback origin requires
`KEEL_CASSETTE_RECORD=1`, and `CI` refuses it outright.

The live captures corrected two assumptions. A chat tool turn arrives with
`delta.reasoning` in the same stream even when no reasoning effort, which the
decoder already maps alongside `reasoning_content`. And NeuralWatt answers
`include: ["reasoning.encrypted_content"]` with a summary and an item id but no
encrypted blob, so that turn decodes with no reasoning signature: the stateless
replay in D-009 depends on a provider that actually returns one.

M8 was re-scoped to these NeuralWatt captures: they cover all three implemented
protocols, while OpenAI- and Anthropic-endpoint-specific captures are explicitly
out of scope (O-008).

## Next steps

Ordered per [`docs/BLUEPRINT.md`](BLUEPRINT.md):

1. Google/Antigravity protocol module, OAuth PKCE, discovery, schema sanitizer,
   and Google captures (D-005, O-012, M11).
