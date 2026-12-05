# Keel Harness build policy

Applies to every agent and workstream that works in this repository. Ask the human before any exception.

## Build output

- Use `/Users/kevinananda/Codes/keel-harness/target` as the shared Cargo target. From any other checkout or worktree, set `CARGO_TARGET_DIR=/Users/kevinananda/Codes/keel-harness/target`. Do not create per-agent, per-worktree, or per-task target directories.

### Target storage budget

- The entire shared `target/` has a maximum storage budget of **8 GiB**. Measure it with `du -sk /Users/kevinananda/Codes/keel-harness/target` before and after any command that can grow it (8 GiB = 8,388,608 KiB). A missing target counts as zero.
- Do not start a command that would grow an at-budget or over-budget target, or that you expect to exceed the budget. If a command crosses the budget, stop further build and test runs. Report the measured size and ask the human to authorize a cleanup or a one-time exception. Do not run `cargo clean`, delete artifacts, or use another target directory to work around the budget.
