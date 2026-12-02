# Read-only Code Mode benchmark

This track runs short lookups in fresh Code Mode sessions. It is separate
from the coding cassettes and uses synthetic local files, not a live issue
tracker. Only the real `read`, `glob`, and `search` tools are available.

The fixtures cover assigned issues mixed with other To-Dos, an empty
assigned-issue result, and failed jobs across two build reports. A pass
requires successful tool use and the exact JSON string array. Order does
not matter. Duplicates, extra results, and prose fail.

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

The runner prints one JSON record per trial. Compare correctness first,
then `first_answer_ms` (first nonblank text in the final round),
`model_requests`, `script_calls`, and `catalog_calls`. `tool_wall_ms`
counts overlapping tool intervals once. `non_tool_wall_ms` is the rest of
the elapsed time, including model/provider wait and harness overhead.
Offline fixture timings verify the measurement, not live model speed.
