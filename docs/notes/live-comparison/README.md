# Live Keel comparison · 26 December 2026

## Tier 0–2 paired re-benchmark (`base` at `11a402f` vs final working tree)

Ran 90 fresh paired trials (`deepseek-v4.1-flash`, temperature `0`, `max-tokens 4096`, `max-attempts 2`, concurrency `2`, **0 retries**) using [bench.py](bench.py), saved in [final-runs.csv](final-runs.csv). The original Codex run below and [runs.csv](runs.csv) are preserved unchanged for history.

Binary SHA-256 digests:

```text
bc1ae8a3b61cb1091a6594cd61ddb2914ea8027298ccafe9e2f3b35bdb2de89b  base
aed973391d356874957f32d311a2790f37ea12cc54a3ccb7c1bae0057dad9a82  backport
d76672febd634238e82ee14fc90c67f7ed18ccc449be62da1b1dae7d67ce900f  final
```

| Metric (45 paired runs each: 36 single + 9 bundle) | `base` | `final` | Change |
|---|---:|---:|---:|
| Solved / extra checks | `45/45` / `45/45` | **`45/45` / `45/45`** | Tied (100%) |
| CLI zero-exit (`rc=0`) | `41/45` | **`45/45`** | **+8.9 pp** |
| Mean time (median) | `10.28s` (`9.23s`) | **`7.59s` (`5.86s`)** | **−26.2% (−36.5% med)** |
| Mean turns | `6.38` | **`4.42`** | **−30.7%** |
| Mean total tokens | `25,568` | **`17,302`** | **−32.3%** |
| Mean uncached in + out tokens | `2,901` | **`2,210`** | **−23.8%** |
| Blocked native calls (`"only available inside script"`) | `22` (12 runs) | **`0` (0 runs)** | **−100%** |
| `apply_patch` parse errors | `6/10` (60%) | **`0/7` (0%; 7 bare `@@`, 5 `*** End Patch`)** | **−100%** |
| Extra final-summary prompts (`verify_ask` / `budget_vp`) | `45/45` | **`1/1`** | **−97.8%** (exact) |
| `; echo exit/$?` test wrappers | `11` | **`3`** (recovered by shell parser) | **−72.7%** |
| Reasoning-cap recoveries | `0` | **`1`** (`release/direct` saved to `rc=0`) | — |

Combined by mode (15 paired tasks each; `final` was faster on **42/45** pairs — 14/15 in every mode):

| Mode | `rc=0` | Mean time (median) | Turns | Total tokens | Uncached+out | Blocked | `apply_patch` | `echo $?` | `vp` |
|---|---|---|---:|---:|---:|---:|---:|---:|---:|
| `direct` | `12 → 15/15` | `10.31s → 9.10s` (`-11.7%`, med `8.87s → 6.43s`) | `6.53 → 4.93` | `29,282 → 21,751` (`-25.7%`) | `2,683 → 2,295` (`-14.5%`) | `0 → 0` | `1/1 → 3/0` | `5 → 2` | `15/15 → 1/1` |
| `code` | `14 → 15/15` | `9.39s → 6.32s` (`-32.7%`, med `8.11s → 5.11s`) | `5.47 → 3.60` | `18,872 → 11,217` (`-40.6%`) | `2,924 → 1,856` (`-36.5%`) | `6 → 0` | `0/0 → 0/0` | `6 → 0` | `15/15 → 0/0` |
| `hybrid` | `15 → 15/15` | `11.15s → 7.35s` (`-34.1%`, med `10.94s → 5.86s`) | `7.13 → 4.73` | `28,550 → 18,940` (`-33.7%`) | `3,095 → 2,479` (`-19.9%`) | `16 → 0` | `3/5 → 4/0` | `0 → 1` | `15/15 → 0/0` |

**Caveats:** Small Python fixture, one model snapshot, one trial per cell. Bundles (`8` turns) reuse the 12 individual tasks. `base` hybrid uses the one-line backport. `bundle-release-final-direct` took `37.34s` (`10,132` output tokens) after hitting the 4,096 reasoning cap and recovering on turn 8/8 (`base` exited `1` with `premature_finish_no_changes`). Next confirmatory step is a multi-trial run on real multi-file repositories (SWE-bench / Terminal-Bench) and an optional `hashline` edit experiment.

---

## Original Codex run (pre–Tier 0–2)

**Code mode was the strongest choice on this fixture.** It solved every main task on both builds. The new build finished faster on 14 of 15 pairs and used 29.8% fewer tokens. The new direct build used slightly more tokens and took 12.3% longer on the three bundles.

The only main solve gained was direct mode on format-table. The old model response hit its length cap after a failed check. Both direct versions passed both repeats. The old code version hit the same cap in one repeat. These results offer stronger evidence for time savings than for a reliable accuracy gain.

Both builds reached the eight-turn limit on the release bundle in direct and hybrid modes despite passing the external grader. New direct reported unknown test status after the model appended an echo command to the test command. Only code mode finished all 15 tasks with a successful CLI exit on both builds.

Each cell runs from baseline to working tree. Times are mean seconds per task including tool execution. Tokens are mean input plus output, including cached input once. “Finished” counts zero CLI exit codes. “Solved” requires a passing external grader and an unchanged visible test. The two can differ at a turn limit.

## Individual tasks · 12 turns

| Mode | Solved | Finished | Seconds | Time change | Turns | Tokens | Token change |
|---|---:|---:|---:|---:|---:|---:|---:|
| direct | 11/12 → 12/12 | 11 → 12 | 8.42 → 7.62 | -9.5% | 5.50 → 5.50 | 21,942 → 22,260 | +1.5% |
| code | 12/12 → 12/12 | 12 → 12 | 7.99 → 5.68 | -28.9% | 5.25 → 3.75 | 14,748 → 10,147 | -31.2% |
| hybrid | 12/12 → 12/12 | 12 → 12 | 10.33 → 7.35 | -28.9% | 6.75 → 5.50 | 25,050 → 19,046 | -24.0% |
| all | 35/36 → 36/36 | 35 → 36 | 8.91 → 6.88 | -22.8% | 5.83 → 4.92 | 20,580 → 17,151 | -16.7% |

## Four changes per task · 8 turns

| Mode | Solved | Finished | Seconds | Time change | Turns | Tokens | Token change |
|---|---:|---:|---:|---:|---:|---:|---:|
| direct | 3/3 → 3/3 | 2 → 2 | 12.85 → 14.43 | +12.3% | 6.67 → 6.67 | 39,642 → 40,301 | +1.7% |
| code | 3/3 → 3/3 | 3 → 3 | 15.14 → 8.68 | -42.6% | 7.00 → 5.33 | 35,455 → 25,727 | -27.4% |
| hybrid | 3/3 → 3/3 | 2 → 2 | 13.43 → 10.49 | -21.9% | 7.00 → 6.00 | 38,522 → 32,654 | -15.2% |
| all | 9/9 → 9/9 | 7 → 7 | 13.81 → 11.20 | -18.9% | 6.89 → 6.00 | 37,873 → 32,894 | -13.1% |

## Combined · repeats excluded

| Mode | Solved | Finished | Seconds | Time change | Turns | Tokens | Token change |
|---|---:|---:|---:|---:|---:|---:|---:|
| direct | 14/15 → 15/15 | 13 → 14 | 9.30 → 8.98 | -3.5% | 5.73 → 5.73 | 25,482 → 25,868 | +1.5% |
| code | 15/15 → 15/15 | 15 → 15 | 9.42 → 6.28 | -33.3% | 5.60 → 4.07 | 18,889 → 13,263 | -29.8% |
| hybrid | 15/15 → 15/15 | 14 → 14 | 10.95 → 7.97 | -27.2% | 6.80 → 5.60 | 27,744 → 21,768 | -21.5% |
| all | 44/45 → 45/45 | 42 → 43 | 9.89 → 7.74 | -21.7% | 6.04 → 5.13 | 24,038 → 20,299 | -15.6% |

## Paired outcomes

- Direct finished faster on 9/15 runs. The median time went from 7.47s to 6.43s.
- Code finished faster on 14/15 runs. The median time went from 7.62s to 4.89s.
- Hybrid finished faster on 13/15 runs. The median time went from 9.66s to 7.40s.
- Old used 1,012,554 input and 69,167 output tokens. Keel requested 42 extra final summaries. 43/45 passed both fixture and supplementary checks.
- New used 864,718 input and 48,758 output tokens. Keel requested 3 extra final summaries. 45/45 passed both fixture and supplementary checks.

## Additional format-table trials

- Direct solved 2/2 → 2/2 on repeats alone.
- Code solved 1/2 → 2/2 on repeats alone.
- Hybrid solved 2/2 → 2/2 on repeats alone.

## How to interpret the comparison

- NeuralWatt served `deepseek-v4.1-flash` live at temperature 0, with 4,096 output tokens per response, two request attempts and a 150-second process timeout. Each run had its own Git repository, home, session and sandbox. All arms used `--yes --sandbox --no-instructions --test-loop --budget-discipline --require-changes --expect-tests`. Mode order rotated by task, alternating which version started first. Runs overlapped, so network load and shared provider cache affect timing. Token totals do not measure billed cost.
- The baseline was commit `11a402f0dcfa6fe04e0db395c029ddf6b2a37329`. The comparison used the current working tree, including its existing local changes. Both used the development profile with debug info and incremental compilation off. The baseline had no hybrid flag. Its separate proxy binary used code mode with exactly one line added after tool mode selection, `harness = harness.with_native_tools(["edit","write","apply_patch"]);`. Treat hybrid as an approximation. Direct and code used the unmodified baseline.
- The [12 prompts](../../../crates/keel-evals/src/task.rs) and [graders](../../../crates/keel-evals/fixtures/checks) were unchanged. Each bundled prompt concatenated four tasks with a single instruction to run the combined check. Text-docs grouped truncate, slugify, refactor-whitespace and readme-slugify. Data grouped parse-int, mean, chunk and unique. Release grouped format-table, rename-format-row, package-exports and clamp.
- Every saved workspace was regraded outside the CLI with the original individual scripts, even after a failed exit. The first six grader launches could not read the source checkout under the grader sandbox. They were regraded using identical copies in the temporary directory. [Supplementary cases](extra_checks.py) were hidden from the model and are exploratory. The three-column case interprets separator widths as aligned with the pipes, which the two-column example alone does not fully specify.
- Six provider concurrency errors were retried in fresh workspaces and marked in [the CSV](runs.csv). Time and token totals include only the replacement runs for those rows. Model length and turn limits count as observed. The 12 additional trials were selected after observing the first format-table failure. They are excluded from the main figures.
- One sample per version, mode and task gives limited evidence of a general quality difference. Bundles reuse the individual problems. These results cover a small Python fixture and one model. They do not measure SWE-bench, Terminal-Bench or interactive approval UX.

## Binary fingerprints

SHA-256 digests identify the CLI binaries used in the experiment.

```
bc1ae8a3b61cb1091a6594cd61ddb2914ea8027298ccafe9e2f3b35bdb2de89b  base
aed973391d356874957f32d311a2790f37ea12cc54a3ccb7c1bae0057dad9a82  backport
d2e19c8199b456fb12a1fc71ab71f7a6d5e3b5b90af6452e6f7e678b8c708552  current
```
