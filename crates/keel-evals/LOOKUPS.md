# Read-only Code Mode benchmark

This track runs short lookups in fresh Code Mode sessions. It is separate
from the coding cassettes. It uses only synthetic data, not a live issue
tracker. The file tasks use the real `read`, `glob`, and `search` tools.

The fixtures cover assigned issues mixed with other To-Dos, an empty
assigned-issue result, and failed jobs across two build reports. A pass
requires successful tool use and the exact JSON string array. Order does
not matter. Duplicates, extra results, and prose fail.

Three more tasks use local stand-ins for listing labels and querying issues
by exact label. An unknown label returns `[]`, just like a real empty
result. They reproduce the difference between searching for `todo` and
resolving it against the project's available labels:

| Task | Expected answer |
| --- | --- |
| `label-shorthand` | Two issue IDs. `To Do` has matches; `ToDo` does not. |
| `label-empty` | `[]` after confirming and querying the existing `To Do` label. |
| `label-ambiguous` | `{"clarify":["To Do","ToDo"]}`. Both labels have matches. |

For these tasks the trace must show successful label discovery **before**
successful exact-label queries for the relevant candidates. A correct
guess, a blind query, or an empty response for the wrong label does not
pass. The report includes `label_evidence` for diagnosing failures.

From the `keel-harness` root, run the offline checks:

```sh
cargo test -p keel-evals --test lookup
```

For a model comparison, set the catalog providers' API credentials in the
environment and explicitly opt into live requests:

```sh
KEEL_EVALS_LIVE=1 \
KEEL_LOOKUP_MATRIX='openai/gpt-4.1-mini@default,openai/gpt-4.1@default' \
KEEL_LOOKUP_REPEATS=2 \
cargo test -p keel-evals --test lookup live_lookup_matrix -- --ignored --nocapture
```

Use a supported effort such as `@medium` for a fixed setting. `@default`
omits the effort and is useful for non-reasoning models. The runner accepts
one to six entries and one to three repetitions; each trial is capped at
eight model rounds. Live runs can incur provider charges and are refused
under CI. By default, they use environment-based API credentials.

To use an existing Keel OpenAI sign-in on macOS, point `KEEL_CREDENTIALS`
at the desktop credential store and opt into the ChatGPT/Codex route:

```sh
KEEL_CREDENTIALS="$HOME/Library/Application Support/Keel/harnesses/keel/agent/credentials.json" \
KEEL_LOOKUP_OPENAI_OAUTH=1 \
KEEL_EVALS_LIVE=1 \
KEEL_LOOKUP_MATRIX='openai/gpt-6-luna@medium,openai/gpt-5.6-luna@medium' \
cargo test -p keel-evals --test lookup live_lookup_matrix -- --ignored --nocapture
```

For a custom Keel data directory, use its `harnesses/keel/agent/credentials.json`.
If the sign-in is missing or revoked, reconnect OpenAI in Keel before
running. OAuth mode uses the official Codex endpoint and does not fall back
to an API key. Trials count toward your account's usage limits.

Set `KEEL_LOOKUP_FILTER_AB=1` on either live command to run only the three
label tasks, paired with and without a benchmark-only instruction to verify
user-named filters. Each pair uses the same model, effort, tools, and
grader; the runner alternates which variant goes first across tasks and
repeats. Results identify the `baseline` and `verify_filter` variants.
Compare correctness and evidence coverage before rounds or latency. The
test exits nonzero if either variant fails a case; all trial results are
printed before that assertion. Without this flag, the matrix runs all six
tasks once per requested repetition with the baseline instructions.

Use `KEEL_LOOKUP_HOLDOUT_AB=1` instead to test the same general instruction on
three fixed non-label cases: a branch nickname, two people with the same
display name, and an explicit request to combine results across environments.
The grader requires the complete contents of both designated source files
to have been read and the exact answer or clarification. The holdouts are
for checking whether the rule transfers, not for tuning the instruction.

Use `KEEL_LOOKUP_DEPTH_AB=1` to compare investigation-depth guidance on a
synthetic export walkthrough, branch lookup, and ambiguous person lookup.
Both arms keep the verification rule and the same exact-answer and source
requirements. The `match_depth` arm adds only a general stop and delegation
instruction. This fixture uses read-only tools and has no subagents, so it
tests stopping and evidence gathering, not actual delegation or performance
on large repositories.

Use `KEEL_LOOKUP_DELEGATION_AB=1` instead for a synthetic invoice walkthrough
and two independent delivery workers. `direct` uses Code Mode without an
agent tool. `delegated` uses one Explore agent for the connected flow and
two concurrent Explore agents for the independent workers; each gets at
most four model rounds. The parent can verify the handoff with its own
reads. Both arms require exact answers and successful reads of the supporting
files by the parent or child. Check `workflow_met` separately from `passed`
before comparing latency, parent and child rounds, and parent rereads of
sources already read by a child. This compares explicit workflows on small
fixtures, not automatic routing or performance on the original repository.

Use `KEEL_LOOKUP_PARALLEL_AB=1` for just the independent delivery case.
The `parallel_dispatch` arm gives the parent one fixture-only tool that
dispatches both real Explore agents together with separate branch briefs.
The run counts as following the workflow only if both invocations overlap.
The `direct` arm and the answer/evidence checks are unchanged. This tests
bundled dispatch plus scoped handoffs, not a change to the production tool.

The runner prints one JSON record per trial. Compare correctness first,
then `first_answer_ms` (first nonblank text in the final round),
`model_requests`, `script_calls`, and `catalog_calls`. `tool_wall_ms`
counts overlapping tool intervals once. `non_tool_wall_ms` is the rest of
the elapsed time, including model/provider wait and harness overhead.
Offline fixture timings verify the measurement, not live model speed.
