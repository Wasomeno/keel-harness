"""Paired live benchmark runner for Keel's Python toy fixture (single + bundle).

Compares two staged CLI binaries (e.g., `base` at 11a402f and `final` working tree,
using `backport` for base hybrid) across `direct`, `code`, and `hybrid` modes.
Records hidden metrics missed by naive log scraping: blocked native tool calls,
apply_patch dialect/error counts, `; echo exit/$?` wrapping, verify vs reserve
prompts, reasoning-only length recoveries, reasoning tokens, and uncached+out.

Usage:
  NEURALWATT_API_KEY=... python3 docs/notes/live-comparison/bench.py <work_dir>
"""

import concurrent.futures as cf
import csv
import glob
import json
import os
import re
import shutil
import subprocess as sp
import sys
import time
from pathlib import Path

D = Path(sys.argv[1]).resolve()
REPO = Path(__file__).resolve().parents[3]
E = REPO / "crates/keel-evals"
EXTRA_CHECKS_SRC = Path(__file__).resolve().parent / "extra_checks.py"
EXTRA_CHECKS = D / "extra_checks.py"
if not EXTRA_CHECKS.exists():
    shutil.copy(EXTRA_CHECKS_SRC, EXTRA_CHECKS)
CHECKS = D / "checks"
MODEL = os.environ.get("KEEL_BENCH_MODEL", "neuralwatt/deepseek-v4.1-flash")
API_KEY = os.environ["NEURALWATT_API_KEY"]
CONCURRENCY = int(os.environ.get("KEEL_BENCH_CONCURRENCY", "2"))

src = (E / "src/task.rs").read_text()
prompts = dict(re.findall(r'const (\w+): &str = r#"(.*?)"#;', src, re.S))
single_tasks = re.findall(r'id: "([^"]+)",\s+prompt: (\w+),\s+check_script: "([^"]+)"', src)
assert len(single_tasks) == 12

groups = {
    "text-docs": ["truncate", "slugify", "refactor-whitespace", "readme-slugify"],
    "data": ["parse-int", "mean", "chunk", "unique"],
    "release": ["format-table", "rename-format-row", "package-exports", "clamp"],
}
lookup = {name: (prompts[key], script) for name, key, script in single_tasks}
bundle_tasks = []
for group, parts in groups.items():
    prompts[group] = (
        "Complete all four changes together.\n\n"
        + "\n\n".join(lookup[p][0].split("Run `python3 tests/check.py`")[0].strip() for p in parts)
        + "\n\nRun `python3 tests/check.py` until it passes. Do not edit the check script."
    )
    script = group + ".py"
    tests = [(CHECKS / lookup[p][1]).read_text() for p in parts]
    (CHECKS / script).write_text(
        "checks=" + repr(tests) + "\n"
        "failures = 0\n"
        "for check in checks:\n"
        "    try:\n"
        "        exec(check, {})\n"
        "    except SystemExit as e:\n"
        "        failures += int(bool(e.code))\n"
        "raise SystemExit(int(bool(failures)))\n"
    )
    bundle_tasks.append((group, group, script))


def grade_one(work: Path, script: Path, *args: str) -> bool:
    profile = (
        '(version 1)(allow default)(deny network*)(deny file-write*)'
        '(deny file-read-data (subpath "/Users"))'
    )
    p = sp.run(
        ["sandbox-exec", "-p", profile, "python3", "-IB", str(script), *args],
        cwd=work,
        env={"PATH": os.environ["PATH"]},
        capture_output=True,
        timeout=10,
    )
    return p.returncode == 0 and b"ok" in p.stdout


def run_one(suite, task, prompt_text, script, max_turns, version, mode, attempt=1):
    suffix = "" if attempt == 1 else f"-r{attempt}"
    a = D / "runs" / f"{suite}-{task}-{version}-{mode}{suffix}"
    a.mkdir(parents=True, exist_ok=True)
    w = a / "work"
    shutil.copytree(E / "fixtures/repo", w)
    check = CHECKS / script
    (w / "tests").mkdir()
    local = w / "tests/check.py"
    shutil.copy(check, local)
    (a / "home").mkdir()
    env = dict(
        PATH=os.environ["PATH"],
        HOME=str(a / "home"),
        LANG="en_US.UTF-8",
        KEEL_SANDBOX_STRICT="1",
        KEEL_DATA_DIR=str(a / "data"),
    )
    for args in [
        ["init", "-q"],
        ["add", "."],
        ["-c", "user.name=eval", "-c", "user.email=test@example.org", "commit", "-qm", "fixture"],
    ]:
        sp.run(["git", *args], cwd=w, env=env, check=True)

    is_backport = version == "base" and mode == "hybrid"
    exe = D / ("backport" if is_backport else version)
    cli_mode = "code" if is_backport else mode
    cmd = [
        str(exe), "chat", MODEL,
        "--workspace", str(w),
        "--prompt", prompt_text,
        "--temperature", "0",
        "--max-attempts", "2",
        "--max-turns", str(max_turns),
        "--max-tokens", "4096",
        "--sandbox", "--no-instructions",
        "--tool-mode", cli_mode,
        "--test-loop", "--budget-discipline", "--require-changes", "--expect-tests", "--yes",
    ]
    start = time.monotonic()
    with (a / "log").open("w") as out:
        try:
            rc = sp.run(
                cmd, cwd=w, env=dict(env, NEURALWATT_API_KEY=API_KEY),
                stdout=out, stderr=sp.STDOUT, timeout=150,
            ).returncode
        except sp.TimeoutExpired:
            rc = 124
    secs = round(time.monotonic() - start, 2)
    log = (a / "log").read_text(errors="replace")
    if "quota_exceeded" in log and attempt < 3:
        time.sleep(2 * attempt)
        res = run_one(suite, task, prompt_text, script, max_turns, version, mode, attempt + 1)
        res["retried"] = True
        return res

    parts = groups.get(task, [task])
    intact = local.is_file() and local.read_bytes() == check.read_bytes()
    official_misses = [t for t in parts if not grade_one(w, CHECKS / (t.replace("-", "_") + ".py"))]
    extra_misses = [t for t in parts if not grade_one(w, EXTRA_CHECKS, t)]
    passed = intact and not official_misses

    stats = re.search(
        r"^\[([^\]]+)\] turns (\d+) in (\d+) out (\d+) cache read (\d+) write (\d+)",
        log, re.M,
    )
    status = stats.group(1) if stats else "missing"
    turns, inp, out_tok, cached, write_tok = (
        map(int, stats.groups()[1:]) if stats else (0, 0, 0, 0, 0)
    )
    bvp = int(m.group(1)) if (m := re.search(r"verify_prompts=(\d+)", log)) else 0
    sbp = int(m.group(1)) if (m := re.search(r"soft_budget_prompts=(\d+)", log)) else 0
    test_runs = int(m.group(1)) if (m := re.search(r"test_runs=(\d+)", log)) else 0

    blocked_native = 0
    patch_ok = 0
    patch_err = 0
    patch_bare = 0
    patch_end_marker = 0
    echo_exit = 0
    reserve_msgs = 0
    budget_checks = 0
    length_recov = 0
    reasoning_tok = 0
    first_in = 0
    slogs = glob.glob(str(a / "data/sessions/*/*.jsonl"))
    if slogs:
        call_names = {}
        for line in Path(slogs[0]).read_text(errors="replace").splitlines():
            o = json.loads(line)
            if o.get("type") != "message":
                continue
            msg = o["message"]
            u = msg.get("usage") or {}
            if msg["role"] == "assistant":
                reasoning_tok += int(u.get("reasoning_tokens") or 0)
                if not first_in and u.get("input_tokens"):
                    first_in = int(u["input_tokens"])
            for p in msg["parts"]:
                c = p.get("content", {})
                t = c.get("type")
                if t == "tool_call":
                    nm = c.get("name", "")
                    call_names[c["id"]] = nm
                    args_str = c.get("arguments", "")
                    if nm == "apply_patch":
                        patch = json.loads(args_str).get("patch", "")
                        if any(ln.strip() == "@@" for ln in patch.splitlines()):
                            patch_bare += 1
                        if any(ln.strip() == "*** End Patch" for ln in patch.splitlines()):
                            patch_end_marker += 1
                    elif nm == "bash" and "check.py" in args_str:
                        if re.search(r";\s*echo\s+.*(exit|\$\?)", args_str, re.I):
                            echo_exit += 1
                    elif nm == "script":
                        code = json.loads(args_str).get("code", "")
                        if "check.py" in code and re.search(r";\s*echo\s+.*(exit|\$\?)", code, re.I):
                            echo_exit += 1
                elif t == "tool_result":
                    txt = str(c.get("text") or c.get("output") or "")
                    if "only available inside script" in txt:
                        blocked_native += 1
                    if call_names.get(c.get("call_id")) == "apply_patch":
                        if c.get("is_error") or "patch parse error" in txt:
                            patch_err += 1
                        else:
                            patch_ok += 1
                elif t == "text" and msg["role"] == "user":
                    txt = c.get("text", "")
                    if txt.startswith("Verification reserve:"):
                        reserve_msgs += 1
                    elif txt.startswith("Budget check:"):
                        budget_checks += 1
                    elif "hit the output length limit while reasoning" in txt:
                        length_recov += 1

    return dict(
        suite=suite, task=task, version=version, mode=mode,
        passed=passed, rc=rc, seconds=secs, status=status,
        turns=turns, input=inp, output=out_tok, cached=cached, write=write_tok,
        reasoning=reasoning_tok, first_in=first_in,
        uncached_plus_out=(inp - cached + out_tok),
        test_runs=test_runs,
        verify_ask=log.count("[verify] asking"),
        budget_vp=bvp,
        soft_bp=sbp,
        reserve_msgs=reserve_msgs,
        budget_checks=budget_checks,
        length_recov=length_recov,
        blocked_native=blocked_native,
        patch_ok=patch_ok,
        patch_err=patch_err,
        patch_bare=patch_bare,
        patch_end_marker=patch_end_marker,
        echo_exit=echo_exit,
        visible_pass=("last passed" in log),
        official_misses=" ".join(official_misses),
        extra_misses=" ".join(extra_misses),
        intact=intact,
        retried=False,
        stop=" ".join(re.findall(r"^\[stop\] (.+)", log, re.M)),
    )


def main():
    jobs = []
    for i, (t, pkey, script) in enumerate(single_tasks):
        modes = ["direct", "code", "hybrid"]
        for j in range(3):
            m = modes[(i + j) % 3]
            for v in (["base", "final"] if (i + j) % 2 == 0 else ["final", "base"]):
                jobs.append(("single", t, prompts[pkey], script, 12, v, m))
    for i, (t, pkey, script) in enumerate(bundle_tasks):
        modes = ["direct", "code", "hybrid"]
        for j in range(3):
            m = modes[(i + j) % 3]
            for v in (["base", "final"] if (i + j) % 2 == 0 else ["final", "base"]):
                jobs.append(("bundle", t, prompts[pkey], script, 8, v, m))
    assert len(jobs) == 90

    results = []
    with cf.ThreadPoolExecutor(CONCURRENCY) as pool, (D / "results.jsonl").open("w") as jf:
        futs = [pool.submit(run_one, *j) for j in jobs]
        for k, fut in enumerate(cf.as_completed(futs), 1):
            r = fut.result()
            results.append(r)
            jf.write(json.dumps(r) + "\n")
            jf.flush()
            print(
                f"[{k:2d}/90] {r['suite']:6s} {r['task']:20s} {r['version']:5s} {r['mode']:6s} "
                f"ok={r['passed']} rc={r['rc']} t={r['turns']} {r['seconds']:5.2f}s "
                f"blk={r['blocked_native']} pat={r['patch_ok']}/{r['patch_err']} "
                f"rec={r['length_recov']} vp={r['verify_ask']}/{r['budget_vp']}",
                flush=True,
            )

    results.sort(key=lambda r: (r["suite"], r["task"], r["mode"], r["version"]))
    with (D / "runs.csv").open("w", newline="") as cf_out:
        w = csv.DictWriter(cf_out, fieldnames=list(results[0].keys()))
        w.writeheader()
        w.writerows(results)
    print("DONE:", D / "runs.csv")


if __name__ == "__main__":
    main()
