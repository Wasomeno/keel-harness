//! Visible-test tracking and the pre-final verification prompt.
//!
//! Benchmark runs need two things normal chat does not: a record of whether the
//! agent ran the repository's own tests, and one final nudge that asks for the
//! change/test/unverified summary instead of accepting the first `EndTurn`.
//!
//! The loop is opt-in through [`Harness::with_test_loop`](crate::Harness::with_test_loop).
//! It never runs tests itself: it watches `bash` calls whose command looks
//! like a test runner, parses the result the tool already returned, and keeps
//! the last status on the session so compaction can carry it forward.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Prefix of the one pre-final user message this module injects.
pub const VERIFY_PROMPT_PREFIX: &str = "Before you finish:";

/// At most this many failing test names are kept from one run.
const MAX_FAILING_TESTS: usize = 8;

/// At most this many bytes of failure excerpt are kept.
const MAX_EXCERPT_BYTES: usize = 600;

/// One visible test command's outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestOutcome {
    Passed,
    Failed,
    Unknown,
    Stale,
}

impl TestOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
            Self::Stale => "stale",
        }
    }
}

/// What one test command did. `failing_tests` and `excerpt` are empty on a pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TestRun {
    pub command: String,
    pub outcome: TestOutcome,
    pub failing_tests: Vec<String>,
    pub excerpt: Option<String>,
}

/// The latest visible-test status for a session.
///
/// `runs` counts test commands started, including a command that failed to
/// start. `failing_tests` and `excerpt` describe the latest run only, so a
/// later pass clears an earlier failure.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestStatus {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved: Vec<String>,
    /// Report the shell exit separately, even if the underlying test exit is masked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_exit: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_revision: Option<u64>,
    pub runs: usize,
    pub last_command: Option<String>,
    pub last_outcome: Option<TestOutcome>,
    pub failing_tests: Vec<String>,
    pub excerpt: Option<String>,
}

impl TestStatus {
    pub fn tests_run(&self) -> bool {
        self.runs > 0
    }

    /// Records one run and replaces the latest-run fields.
    pub fn record(&mut self, run: TestRun) {
        self.runs += 1;
        self.shell_exit = None;
        self.duration_ms = None;
        self.checked_revision = None;
        if run.outcome == TestOutcome::Passed {
            self.unresolved.retain(|command| command != &run.command);
        } else if run.outcome == TestOutcome::Failed && !self.unresolved.contains(&run.command) {
            // Bound the prompt even when many distinct checks fail.
            if self.unresolved.len() < MAX_FAILING_TESTS {
                self.unresolved
                    .push(run.command.chars().take(512).collect());
            }
        }
        self.last_command = Some(run.command);
        self.last_outcome = Some(run.outcome);
        self.failing_tests = run.failing_tests;
        self.excerpt = run.excerpt;
    }

    /// A compact block for the compaction summary and the post-compaction view.
    /// `None` before any test command.
    pub fn working_memory(&self) -> Option<String> {
        if self.runs == 0 {
            return None;
        }
        let mut lines = vec![format!(
            "Visible test status (tracked by the harness): {} run(s); last {}",
            self.runs,
            self.last_outcome
                .map(TestOutcome::as_str)
                .unwrap_or("unknown")
        )];
        if !self.unresolved.is_empty() {
            lines.push(format!(
                "- unresolved checks: {}",
                self.unresolved.join(", ")
            ));
        }
        if let Some(code) = self.shell_exit
            && ((self.last_outcome == Some(TestOutcome::Failed) && code == 0)
                || matches!(code, 126 | 127))
        {
            lines.push(format!("- shell exit: {code}"));
        }
        if let Some(command) = &self.last_command {
            lines.push(format!("- last command: `{command}`"));
        }
        if !self.failing_tests.is_empty() {
            lines.push(format!(
                "- failing tests: {}",
                self.failing_tests.join(", ")
            ));
        }
        if let Some(excerpt) = &self.excerpt {
            lines.push(format!("- last failure excerpt: {excerpt}"));
        }
        Some(lines.join("\n"))
    }
}

/// The one pre-final message. It asks for the three things a benchmark trace
/// needs and, when appropriate, names the missing or failing test.
pub fn verification_prompt(status: &TestStatus) -> String {
    let mut text = String::from(
        "Before you finish: state what you changed, what you ran, and what is \
         still unverified.",
    );
    if !status.tests_run() {
        text.push_str(
            "\nYou have not run a visible test in this workspace. Run the \
             narrowest test that exercises your change, then the module it \
             belongs to, and the full suite only if time allows.",
        );
    } else if status.last_outcome == Some(TestOutcome::Stale) {
        text.push_str("\nThe previous check predates the latest changes or task. Rerun it on the current workspace.");
    } else if status.last_outcome == Some(TestOutcome::Unknown) {
        text.push_str("\nThe runner outcome is unknown. Run the test directly without a pipeline or shell wrapper.");
    } else if status.last_outcome == Some(TestOutcome::Failed) {
        text.push_str("\nYour last visible test run failed.");
        if status.shell_exit == Some(0) {
            text.push_str(" (The surrounding shell command exited 0, masking the runner failure.)");
        }
        if status.failing_tests.is_empty() {
            text.push_str(
                " No failing test names could be parsed from its output, so \
                 do not describe it as zero failures. Read the run's output \
                 and either fix the failure or say plainly why it cannot pass.",
            );
        } else {
            text.push_str(
                " Fix the cause and run that test again, or say plainly why \
                 it cannot pass.",
            );
        }
    }
    if !status.unresolved.is_empty() {
        text.push_str(&format!(
            "\nUnresolved checks: {}",
            status.unresolved.join(", ")
        ));
    }
    text.push_str(
        "\nDo not change or delete tests to make them pass. After the test \
         result, give the final summary.",
    );
    text
}

/// The `command` argument of a `bash` call when it looks like a test command.
pub fn test_command(arguments: &Value) -> Option<String> {
    let command = arguments.get("command")?.as_str()?;
    is_test_command(command).then(|| command.to_owned())
}

/// Whether a shell command invokes a recognisable test runner.
///
/// The check is deliberately narrow: a `grep pytest` or `cat pytest.ini` is not
/// a test run. Wrappers such as `uv run`, `poetry run` and `npx` are followed.
pub fn is_test_command(command: &str) -> bool {
    for segment in command.split(['&', '|', ';', '\n']) {
        if segment_is_test_command(segment) {
            return true;
        }
    }
    false
}

fn segment_is_test_command(segment: &str) -> bool {
    let tokens: Vec<&str> = segment.split_whitespace().collect();
    let mut index = 0;
    // Skip environment assignments, `sudo`, `time`, `command` and the timeout
    // value that belongs to `timeout`.
    while index < tokens.len() {
        let token = tokens[index];
        if (token.contains('=') && !token.starts_with('-'))
            || matches!(token, "sudo" | "time" | "command" | "exec" | "builtin")
        {
            index += 1;
        } else if token == "env" {
            index += 1;
            while index < tokens.len()
                && (tokens[index].starts_with('-') || tokens[index].contains('='))
            {
                index += 1;
            }
        } else if token == "timeout" {
            index += 1;
            while index < tokens.len() && tokens[index].starts_with('-') {
                index += 1;
            }
            if index < tokens.len() && tokens[index].chars().all(|c| c.is_ascii_digit()) {
                index += 1;
            }
        } else if matches!(token, "cd" | "pushd" | "popd") {
            return false;
        } else {
            break;
        }
    }
    if index >= tokens.len() {
        return false;
    }
    let first = tokens[index];
    let name = std::path::Path::new(first)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(first);
    let rest = &tokens[index + 1..];

    if is_runner_name(name) {
        return true;
    }
    if matches!(
        name,
        "python" | "python3" | "python3.11" | "python3.12" | "python3.13"
    ) || name.starts_with("python3.")
    {
        return python_runs_tests(rest);
    }
    if let Some(wrapped) = wrapper_remainder(name, rest) {
        return segment_is_test_command(&wrapped);
    }
    match name {
        "cargo" => rest.first() == Some(&"test") || rest.first() == Some(&"nextest"),
        "go" => rest.first() == Some(&"test"),
        "node" => node_runs_tests(rest),
        "deno" => rest.first() == Some(&"test"),
        "npm" | "pnpm" | "yarn" | "bun" => {
            rest.first() == Some(&"test")
                || (rest.first() == Some(&"run") && rest.get(1) == Some(&"test"))
        }
        "make" => rest
            .iter()
            .any(|token| matches!(*token, "test" | "tests" | "check")),
        "mvn" | "mvnw" => rest.iter().any(|token| matches!(*token, "test" | "verify")),
        "gradle" | "gradlew" => rest.iter().any(|token| matches!(*token, "test" | "check")),
        "dotnet" | "swift" | "mix" => rest.first() == Some(&"test"),
        _ => is_test_script(name),
    }
}

fn is_runner_name(name: &str) -> bool {
    matches!(
        name,
        "pytest"
            | "py.test"
            | "tox"
            | "nox"
            | "ctest"
            | "rspec"
            | "phpunit"
            | "jest"
            | "vitest"
            | "mocha"
    )
}

fn python_runs_tests(rest: &[&str]) -> bool {
    if let Some(position) = rest.iter().position(|token| *token == "-m") {
        return matches!(
            rest.get(position + 1),
            Some(&"pytest") | Some(&"unittest") | Some(&"tox") | Some(&"nox")
        );
    }
    // ``python tests/runtests.py`` runs a script, and a script named like a
    // test runner counts. ``-c`` code and stdin are not file names, so they
    // never match.  Django spells its runner as a subcommand of ``manage.py``.
    let mut args = rest.iter().copied().filter(|token| !token.starts_with('-'));
    let Some(script) = args.next() else {
        return false;
    };
    let name = std::path::Path::new(script)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if name == "manage.py" {
        return args.next() == Some("test");
    }
    is_test_script(name)
}

fn wrapper_remainder<'a>(name: &str, rest: &'a [&'a str]) -> Option<String> {
    let wrapped = match name {
        "uv" | "poetry" | "pdm" | "hatch" | "pipenv" | "rye" if rest.first() == Some(&"run") => {
            &rest[1..]
        }
        "bundle" if rest.first() == Some(&"exec") => &rest[1..],
        "npx" | "pnpx" => rest,
        _ => return None,
    };
    (!wrapped.is_empty()).then(|| wrapped.join(" "))
}

fn is_test_script(name: &str) -> bool {
    matches!(
        name,
        "test"
            | "tests"
            | "run_tests"
            | "run-tests"
            | "runtests"
            | "test.sh"
            | "run_tests.sh"
            | "runtests.py"
            | "run_tests.py"
            | "runtest.py"
            | "test.py"
            | "check.py"
            | "check.sh"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellOp {
    Start,
    Semi,
    And,
    Or,
    Pipe,
}

/// Splits a shell command into `(preceding_op, segment)` pairs while honoring
/// single quotes, double quotes and backslash escapes. Returns `None` for
/// constructs whose exit behavior we cannot verify statically (subshells,
/// command substitutions, multi-line scripts, backgrounding).
fn split_shell_segments(command: &str) -> Option<Vec<(ShellOp, String)>> {
    if command.contains(['\n', '\r', '`']) {
        return None;
    }
    let chars: Vec<char> = command.chars().collect();
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut op = ShellOp::Start;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            current.push(ch);
            i += 1;
            continue;
        }
        if in_double {
            if ch == '\\' && i + 1 < chars.len() {
                current.push(ch);
                current.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if ch == '`' || (ch == '$' && chars.get(i + 1) == Some(&'(')) {
                return None;
            }
            if ch == '"' {
                in_double = false;
            }
            current.push(ch);
            i += 1;
            continue;
        }
        match ch {
            '\\' if i + 1 < chars.len() => {
                current.push(ch);
                current.push(chars[i + 1]);
                i += 2;
            }
            '\'' => {
                in_single = true;
                current.push(ch);
                i += 1;
            }
            '"' => {
                in_double = true;
                current.push(ch);
                i += 1;
            }
            '(' | ')' => return None,
            '$' if chars.get(i + 1) == Some(&'(') => return None,
            '<' | '>' if chars.get(i + 1) == Some(&'(') => return None,
            ';' => {
                let seg = current.trim().to_owned();
                if !seg.is_empty() {
                    segments.push((op, seg));
                }
                current.clear();
                op = ShellOp::Semi;
                i += 1;
            }
            '&' if chars.get(i + 1) == Some(&'&') => {
                let seg = current.trim().to_owned();
                if !seg.is_empty() {
                    segments.push((op, seg));
                }
                current.clear();
                op = ShellOp::And;
                i += 2;
            }
            '&' => {
                // Allow fd redirections like `2>&1` or `&>`, reject background `&`.
                let prev = chars.get(i.wrapping_sub(1)).copied();
                let next = chars.get(i + 1).copied();
                if (i > 0 && prev == Some('>')) || next == Some('>') {
                    current.push(ch);
                    i += 1;
                } else {
                    return None;
                }
            }
            '|' if chars.get(i + 1) == Some(&'|') => {
                let seg = current.trim().to_owned();
                if !seg.is_empty() {
                    segments.push((op, seg));
                }
                current.clear();
                op = ShellOp::Or;
                i += 2;
            }
            '|' => {
                let seg = current.trim().to_owned();
                if !seg.is_empty() {
                    segments.push((op, seg));
                }
                current.clear();
                op = ShellOp::Pipe;
                i += 1;
            }
            _ => {
                current.push(ch);
                i += 1;
            }
        }
    }
    if in_single || in_double {
        return None;
    }
    let seg = current.trim().to_owned();
    if !seg.is_empty() {
        segments.push((op, seg));
    }
    if segments.is_empty() {
        None
    } else {
        Some(segments)
    }
}

fn is_cd_segment(segment: &str) -> bool {
    let mut tokens = segment.split_whitespace();
    tokens.next() == Some("cd") && tokens.next().is_some()
}

fn is_benign_readonly_segment(segment: &str) -> bool {
    let first = segment.split_whitespace().next().unwrap_or_default();
    let name = std::path::Path::new(first)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(first);
    matches!(name, "echo" | "printf" | "true")
}

/// If `segment` is `echo ...$?...` (with optional single/double quotes),
/// returns `(prefix, suffix)` around `$?` so we can read the runner's exact
/// exit code from the last non-empty stdout line.
fn exit_echo_template(segment: &str) -> Option<(String, String)> {
    let rest = segment.trim().strip_prefix("echo")?.trim_start();
    if rest.is_empty() {
        return None;
    }
    // Strip optional outer matching quotes around the single echo argument.
    let unquoted = if (rest.starts_with('"') && rest.ends_with('"') && rest.len() >= 2)
        || (rest.starts_with('\'') && rest.ends_with('\'') && rest.len() >= 2)
    {
        &rest[1..rest.len() - 1]
    } else if rest.contains(char::is_whitespace) {
        // Multi-word unquoted echo args join with single spaces; handle simple
        // `echo exit $?` without accepting arbitrary commands.
        let mut parts = rest.split_whitespace();
        let a = parts.next()?;
        let b = parts.next()?;
        if parts.next().is_some() || b != "$?" {
            return None;
        }
        return Some((format!("{a} "), String::new()));
    } else {
        rest
    };
    let (prefix, suffix) = unquoted.split_once("$?")?;
    if suffix.contains("$?") {
        return None;
    }
    Some((prefix.to_owned(), suffix.to_owned()))
}

fn parse_echoed_exit(output: &str, prefix: &str, suffix: &str) -> Option<i32> {
    let last = output.lines().rev().find(|line| !line.trim().is_empty())?.trim();
    let rest = last.strip_prefix(prefix)?;
    let num = rest.strip_suffix(suffix)?;
    if num.is_empty() || !num.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    num.parse::<i32>().ok()
}

fn node_runs_tests(rest: &[&str]) -> bool {
    let mut index = 0;
    while index < rest.len() {
        let token = rest[index];
        match token {
            "--" => return false,
            "--test" => return true,
            "-e" | "--eval" | "-p" | "--print" => return false,
            "-r" | "--require" | "--import" | "--loader" | "--conditions" | "-C" => index += 2,
            _ if token.starts_with('-') => index += 1,
            _ => return false,
        }
    }
    false
}

fn is_nonzero_tap_count(line: &str, prefix: &str) -> bool {
    line.strip_prefix(prefix)
        .and_then(|rest| rest.trim().parse::<usize>().ok())
        .is_some_and(|n| n > 0)
}

fn is_tap_failure_line(line: &str) -> bool {
    line.starts_with("not ok ") && !line.contains(" # TODO") && !line.contains(" # SKIP")
}

fn strip_trailing_duration_ms(name: &str) -> &str {
    let Some((base, tail)) = name.rsplit_once(" (") else {
        return name;
    };
    if let Some(ms) = tail.strip_suffix("ms)")
        && !ms.is_empty()
        && ms.chars().all(|c| c.is_ascii_digit() || c == '.')
    {
        return base.trim();
    }
    name
}

fn is_empty_test_run(output: &str) -> bool {
    let empty_cargo_run = output.contains("running 0 tests")
        && !output.lines().any(|line| {
            line.strip_prefix("running ")
                .and_then(|s| s.split_whitespace().next())
                .and_then(|n| n.parse::<usize>().ok())
                .is_some_and(|n| n > 0)
        });
    if empty_cargo_run {
        return true;
    }
    output.lines().any(|raw| {
        let line = raw.trim();
        line.starts_with("Ran 0 tests")
            || line.starts_with("no tests ran")
            || line.starts_with("collected 0 items")
            || line.starts_with("No tests found")
            || line.starts_with("no tests to run")
            || line == "# tests 0"
            || line == "ℹ tests 0"
            || (line.starts_with("? ") && line.ends_with("[no test files]"))
            || line.contains("\t[no test files]")
            || (line.starts_with("===") && line.contains("no tests ran") && line.ends_with("==="))
    })
}

fn is_launch_failure(output: &str, is_error: bool) -> bool {
    if !is_error {
        return false;
    }
    let first = output.lines().next().map(str::trim);
    let last = output.lines().rev().find(|l| !l.trim().is_empty()).map(str::trim);
    matches!(first, Some("exit: 126" | "exit: 127"))
        || matches!(last, Some("exit: 126" | "exit: 127"))
}

/// Parses one test command's output (raw when available from the harness).
pub fn parse_test_output(command: &str, output: &str, is_error: bool) -> TestRun {
    let unknown = || TestRun {
        command: command.to_owned(),
        outcome: TestOutcome::Unknown,
        failing_tests: Vec::new(),
        excerpt: None,
    };

    if is_empty_test_run(output)
        || is_launch_failure(output, is_error)
        || command.split_whitespace().any(|word| {
            matches!(
                word,
                "--collect-only" | "--no-run" | "--list" | "--listTests" | "--dry-run"
            )
        })
    {
        return unknown();
    }

    // Strip the harness's `[cwd: ...]` prefix before parsing shell syntax.
    let shell_command = command
        .strip_prefix("[cwd: ")
        .and_then(|rest| rest.split_once("] ").map(|(_, cmd)| cmd))
        .unwrap_or(command);

    let Some(segments) = split_shell_segments(shell_command) else {
        return unknown();
    };
    if segments
        .iter()
        .any(|(op, _)| matches!(op, ShellOp::Pipe | ShellOp::Or))
    {
        return unknown();
    }

    // Allow optional leading `cd <dir> &&` segments before the single test command.
    let mut start = 0usize;
    while start < segments.len() && is_cd_segment(&segments[start].1) {
        if start + 1 >= segments.len() || segments[start + 1].0 != ShellOp::And {
            return unknown();
        }
        start += 1;
    }
    let Some((_, test_seg)) = segments.get(start) else {
        return unknown();
    };
    if !segment_is_test_command(test_seg) {
        return unknown();
    }

    let trailing = &segments[start + 1..];
    let runner_failed_override: Option<bool> = if trailing.is_empty() {
        None
    } else if trailing
        .iter()
        .all(|(op, seg)| *op == ShellOp::And && is_benign_readonly_segment(seg))
    {
        // `&&` short-circuits, so shell exit 0 means the test command exited 0.
        None
    } else if trailing.len() == 1 && trailing[0].0 == ShellOp::Semi {
        // Recover the exact runner exit from `<test>; echo EXIT:$?`.
        let Some((prefix, suffix)) = exit_echo_template(&trailing[0].1) else {
            return unknown();
        };
        let Some(code) = parse_echoed_exit(output, &prefix, &suffix) else {
            return unknown();
        };
        if matches!(code, 126 | 127) || (code == 0 && is_error) {
            return unknown();
        }
        Some(code != 0)
    } else {
        return unknown();
    };

    let failed_marker = output.lines().any(|line| {
        let line = line.trim();
        line.starts_with("test result: FAILED")
            || line.starts_with("FAILED (")
            || line.starts_with("FAILURES!")
            || line == "FAILED"
            || is_nonzero_tap_count(line, "# fail ")
            || is_nonzero_tap_count(line, "ℹ fail ")
            || is_tap_failure_line(line)
    });
    let failed = runner_failed_override.unwrap_or(is_error) || failed_marker;
    if !failed {
        return TestRun {
            command: command.to_owned(),
            outcome: TestOutcome::Passed,
            failing_tests: Vec::new(),
            excerpt: None,
        };
    }

    let (failing_tests, excerpt) = failure_details(output);
    TestRun {
        command: command.to_owned(),
        outcome: TestOutcome::Failed,
        failing_tests,
        excerpt,
    }
}

fn failure_details(output: &str) -> (Vec<String>, Option<String>) {
    let mut names: Vec<String> = Vec::new();
    let mut excerpt_lines: Vec<String> = Vec::new();
    let mut in_cargo_failure_list = false;

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            in_cargo_failure_list = false;
            continue;
        }
        if trimmed.eq_ignore_ascii_case("failures:") {
            // Cargo prints a detail block first and a plain name list second.
            // Only the second block's entries look like bare test paths.
            in_cargo_failure_list = true;
            continue;
        }
        if in_cargo_failure_list {
            if trimmed.starts_with("test result:") {
                in_cargo_failure_list = false;
            } else if is_cargo_failure_name(trimmed) {
                push_name(&mut names, trimmed);
                continue;
            } else {
                in_cargo_failure_list = false;
            }
        }

        if let Some(rest) = trimmed.strip_prefix("FAILED ") {
            push_name(&mut names, failure_name(rest));
        } else if let Some(rest) = trimmed.strip_prefix("ERROR: ") {
            push_name(&mut names, rest.split(" (").next().unwrap_or(rest).trim());
        } else if let Some(rest) = trimmed.strip_prefix("ERROR ") {
            push_name(&mut names, failure_name(rest));
        } else if let Some(rest) = trimmed.strip_prefix("FAIL: ") {
            push_name(&mut names, rest.split(" (").next().unwrap_or(rest).trim());
        } else if is_tap_failure_line(trimmed) {
            let rest = trimmed.strip_prefix("not ok ").unwrap_or(trimmed);
            let name = rest.split_once(" - ").map(|(_, n)| n).unwrap_or(rest);
            push_name(&mut names, name.trim());
        } else if let Some(rest) = trimmed.strip_prefix("✖ ") {
            let rest = rest.trim();
            if rest != "failing tests:" {
                push_name(&mut names, strip_trailing_duration_ms(rest));
            }
        } else if let Some(rest) = trimmed.strip_prefix("test ") {
            if let Some((name, tail)) = rest.split_once(" ... ") {
                if tail.trim_start().starts_with("FAILED") {
                    push_name(&mut names, name.trim());
                }
            }
        }

        if let Some(rest) = trimmed.strip_prefix("E   ") {
            push_excerpt(&mut excerpt_lines, rest.trim());
        } else if trimmed.starts_with("E ") {
            push_excerpt(&mut excerpt_lines, trimmed.trim_start_matches("E ").trim());
        } else if trimmed.contains("AssertionError")
            || trimmed.starts_with("assert ")
            || trimmed.starts_with("panic")
            || trimmed.starts_with("thread '")
            || trimmed.starts_with("error:")
            || trimmed.starts_with("expected:")
            || trimmed.starts_with("actual:")
        {
            push_excerpt(&mut excerpt_lines, trimmed);
        }
    }

    if excerpt_lines.is_empty() {
        let tail: Vec<String> = output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .rev()
            .take(5)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(str::to_owned)
            .collect();
        excerpt_lines = tail;
    }

    let excerpt = (!excerpt_lines.is_empty()).then(|| {
        let joined = excerpt_lines
            .into_iter()
            .take(5)
            .collect::<Vec<_>>()
            .join("\n");
        truncate_excerpt(&joined)
    });
    (names, excerpt)
}

fn is_cargo_failure_name(line: &str) -> bool {
    if line.contains(char::is_whitespace)
        || line.starts_with("----")
        || line.contains("panicked")
        || line.contains("assertion")
        || line.contains('=')
    {
        return false;
    }
    // Module paths contain `::`; a single colon is detail text, not a name.
    !line.contains(':') || line.contains("::")
}

fn failure_name(rest: &str) -> &str {
    rest.split(" - ").next().unwrap_or(rest).trim()
}

fn push_name(names: &mut Vec<String>, name: &str) {
    let name = name.trim();
    if name.is_empty() || name.starts_with('(') || names.iter().any(|existing| existing == name) {
        return;
    }
    if names.len() < MAX_FAILING_TESTS {
        names.push(name.to_owned());
    }
}

fn push_excerpt(lines: &mut Vec<String>, line: &str) {
    let line = line.trim();
    if line.is_empty() || lines.iter().any(|existing| existing == line) {
        return;
    }
    if lines.len() < 5 {
        lines.push(line.to_owned());
    }
}

fn truncate_excerpt(text: &str) -> String {
    if text.len() <= MAX_EXCERPT_BYTES {
        return text.to_owned();
    }
    let mut end = MAX_EXCERPT_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const PYTEST_FAILURE: &str = "\
============================= test session starts ==============================
collected 2 items

tests/test_app.py F.                                                       [100%]

=================================== FAILURES ===================================
________________________________ test_value ____________________________________

    def test_value():
>       assert load() == 2
E       assert 1 == 2

tests/test_app.py:5: AssertionError
=========================== short test summary info ============================
FAILED tests/test_app.py::test_value - assert 1 == 2
========================= 1 failed, 1 passed in 0.04s ==========================
";

    const CARGO_FAILURE: &str = "\
running 2 tests
test tests::loads ... ok
test tests::saves ... FAILED

failures:

---- tests::saves stdout ----
thread 'tests::saves' panicked at src/lib.rs:10:5:
assertion `left == right` failed
  left: 1
 right: 2

failures:
    tests::saves

test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out
";

    // Captured from django__django-10914's `python tests/runtests.py` output
    // in the M12 wave-1 session.
    const DJANGO_RUNTESTS_FAILURE: &str = "\
======================================================================
ERROR: test_content_saving (file_storage.tests.ContentFileStorageTestCase)
----------------------------------------------------------------------
Traceback (most recent call last):
  File \"/testbed/tests/file_storage/tests.py\", line 969, in test_content_saving
    self.storage.save('unicode.txt', ContentFile(\"espa\u{f1}ol\"))
UnicodeEncodeError: 'ascii' codec can't encode character '\\xf1' in position 4

======================================================================
FAIL: test_override_file_upload_permissions (test_utils.tests.OverrideSettingsTests)
----------------------------------------------------------------------
Traceback (most recent call last):
  File \"/testbed/tests/test_utils/tests.py\", line 1102, in test_override_file_upload_permissions
    self.assertIsNone(default_storage.file_permissions_mode)
AssertionError: 420 is not None

----------------------------------------------------------------------
Ran 114 tests in 0.122s

FAILED (failures=1, skipped=1)
Destroying test database for alias 'default'...
";

    #[test]
    fn ambiguous_commands_and_empty_runs_cannot_certify_a_pass() {
        for (cmd, output) in [
            ("pytest || true", "exit: 0"),
            ("pytest | tail -5", "exit: 0"),
            ("true || cargo test", "exit: 0"),
            ("pytest; echo done", "exit: 0\nstdout:\ndone"),
            ("pytest; echo EXIT:$?", "exit: 0\nstdout:\nno marker"),
            ("(pytest)", "exit: 0"),
            ("pytest --collect-only", "exit: 0"),
            ("cargo test foo", "running 0 tests"),
            ("go test", "? example [no test files]"),
            ("python -m unittest", "Ran 0 tests in 0s"),
            ("pytest", "no tests ran in 1s"),
        ] {
            assert_eq!(
                parse_test_output(cmd, output, false).outcome,
                TestOutcome::Unknown,
                "{cmd}"
            );
        }
    }

    #[test]
    fn shell_segment_parser_recovers_safe_chains_and_echoed_exits() {
        assert_eq!(
            parse_test_output("cd sub && python3 tests/check.py", "exit: 0\nstdout:\nok", false)
                .outcome,
            TestOutcome::Passed
        );
        assert_eq!(
            parse_test_output("pytest && echo ok", "exit: 0\nstdout:\nok", false).outcome,
            TestOutcome::Passed
        );
        assert_eq!(
            parse_test_output(
                "python3 tests/check.py; echo EXIT:$?",
                "exit: 0\nstdout:\nok: all\nEXIT:0",
                false
            )
            .outcome,
            TestOutcome::Passed
        );
        let masked = parse_test_output(
            "python3 tests/check.py; echo \"exit: $?\"",
            "exit: 0\nstdout:\nFAIL - format_table\nexit: 1",
            false,
        );
        assert_eq!(masked.outcome, TestOutcome::Failed);
        assert_eq!(
            parse_test_output(
                "python3 tests/check.py; echo EXIT:$?",
                "exit: 0\nstdout:\nEXIT:127",
                false
            )
            .outcome,
            TestOutcome::Unknown
        );
        // Substring inside a passing test's output must not falsely yield Unknown.
        assert_eq!(
            parse_test_output(
                "cargo test",
                "test logs_no_tests_ran_message ... ok\noutput: \"no tests ran\"\ntest result: ok. 1 passed",
                false
            )
            .outcome,
            TestOutcome::Passed
        );
        // Surfacing masked shell exit in working_memory and verification_prompt.
        let mut status = TestStatus::default();
        status.record(masked);
        status.shell_exit = Some(0);
        assert!(status.working_memory().unwrap().contains("shell exit: 0"));
        assert!(verification_prompt(&status).contains("exited 0, masking"));
    }

    #[test]
    fn a_narrow_success_does_not_clear_an_unrelated_failure() {
        let mut status = TestStatus::default();
        status.record(parse_test_output("pytest", PYTEST_FAILURE, true));
        status.record(parse_test_output("pytest other.py", "exit: 0", false));
        assert_eq!(status.unresolved, ["pytest"]);
        assert!(verification_prompt(&status).contains("Unresolved checks: pytest"));
        status.record(parse_test_output("pytest", "exit: 0", false));
        assert!(status.unresolved.is_empty());
    }

    #[test]
    fn pytest_failure_keeps_the_name_and_an_assertion_excerpt() {
        let run = parse_test_output("python -m pytest tests/test_app.py", PYTEST_FAILURE, true);
        assert_eq!(run.outcome, TestOutcome::Failed);
        assert_eq!(run.failing_tests, vec!["tests/test_app.py::test_value"]);
        let excerpt = run.excerpt.expect("a failure excerpt");
        assert!(excerpt.contains("assert 1 == 2"), "{excerpt}");
    }

    #[test]
    fn cargo_failure_keeps_the_failing_test_name() {
        let run = parse_test_output("cargo test", CARGO_FAILURE, true);
        assert_eq!(run.outcome, TestOutcome::Failed);
        assert_eq!(run.failing_tests, vec!["tests::saves"]);
        assert!(run.excerpt.is_some());
    }

    #[test]
    fn a_passing_run_clears_the_failure_details() {
        let run = parse_test_output(
            "python -m pytest",
            "================ 2 passed in 0.01s ================\n",
            false,
        );
        assert_eq!(run.outcome, TestOutcome::Passed);
        assert!(run.failing_tests.is_empty());
        assert!(run.excerpt.is_none());
    }

    #[test]
    fn a_launch_failure_is_not_a_test_result() {
        let run = parse_test_output("make test", "not found\nexit: 127", true);
        assert_eq!(run.outcome, TestOutcome::Unknown);
    }

    #[test]
    fn unittest_failures_are_named() {
        let run = parse_test_output(
            "python3 -m unittest",
            "FAIL: test_value (tests.test_app.TestApp.test_value)\n\
             FAILED (failures=1)\n",
            true,
        );
        assert_eq!(run.failing_tests, vec!["test_value"]);
    }

    #[test]
    fn test_commands_are_recognised_through_wrappers() {
        for command in [
            "pytest -q",
            "python -m pytest tests/test_app.py",
            "uv run pytest",
            "poetry run python -m pytest",
            "cargo test --workspace",
            "cargo nextest run",
            "go test ./...",
            "npm test",
            "npm run test -- --watch=false",
            "pnpm run test",
            "make test",
            "make -C repo check",
            "mvn test",
            "./gradlew test",
            "ctest",
            "dotnet test",
            "tox -e py311",
            "npx vitest run",
            "./tests/run_tests.sh",
            "python3 tests/check.py",
            "./scripts/check.sh",
            "timeout 60 python3 -m unittest discover",
            "cd repo && pytest",
            "FOO=1 pytest",
        ] {
            assert!(is_test_command(command), "expected test command: {command}");
        }
    }

    #[test]
    fn node_and_deno_test_commands_are_recognised() {
        for command in [
            "node --test",
            "node --test tests/cron.test.js",
            "node --enable-source-maps --test --test-name-pattern='step from start' tests/cron.test.js",
            "node --test-reporter=spec --test tests/cron.test.js",
            "cd sub && node --test",
            "deno test",
            "deno test --allow-read",
            "npx node --test",
        ] {
            assert!(is_test_command(command), "expected test command: {command}");
        }
        for command in [
            "node app.js",
            "node -e \"console.log('--test')\"",
            "node --eval \"process.exit(0)\" --test",
            "node script.js --test",
            "node --version",
            "node -- --test",
            "deno run app.ts",
        ] {
            assert!(!is_test_command(command), "not a test command: {command}");
        }
    }

    #[test]
    fn node_tap_and_spec_outcomes_and_failures_are_parsed() {
        let tap_pass = "TAP version 13\n# Subtest: step\nok 1 - step\n1..1\n# tests 1\n# pass 1\n# fail 0\n";
        assert_eq!(
            parse_test_output("node --test", tap_pass, false).outcome,
            TestOutcome::Passed
        );

        let tap_todo = "TAP version 13\nnot ok 1 - pending feature # TODO\n# tests 1\n# pass 0\n# fail 0\n# todo 1\n";
        assert_eq!(
            parse_test_output("node --test", tap_todo, false).outcome,
            TestOutcome::Passed
        );

        let tap_fail = "\
TAP version 13
# Subtest: step from start value runs to max
not ok 1 - step from start value runs to max
  ---
  error: 'Expected values to be strictly deep-equal'
  expected: [5, 20, 35, 50]
  actual: [0, 15, 30, 45]
  ...
1..1
# tests 1
# pass 0
# fail 1
";
        let run = parse_test_output("node --test tests/cron.test.js", tap_fail, true);
        assert_eq!(run.outcome, TestOutcome::Failed);
        assert_eq!(run.failing_tests, vec!["step from start value runs to max"]);
        let excerpt = run.excerpt.expect("excerpt");
        assert!(excerpt.contains("expected: [5, 20, 35, 50]"), "{excerpt}");

        let spec_fail = "\
✖ leap day feb 29 nextMatch finds 2028 (1.42ms)
ℹ tests 4
ℹ pass 3
ℹ fail 1
✖ failing tests:
✖ leap day feb 29 nextMatch finds 2028 (1.42ms)
";
        let spec_run = parse_test_output("node --test", spec_fail, false);
        assert_eq!(spec_run.outcome, TestOutcome::Failed);
        assert_eq!(
            spec_run.failing_tests,
            vec!["leap day feb 29 nextMatch finds 2028"]
        );

        assert_eq!(
            parse_test_output("node --test", "TAP version 13\n# tests 0\n", false).outcome,
            TestOutcome::Unknown
        );
        assert_eq!(
            parse_test_output("node --test", "ℹ tests 0\nℹ fail 0\n", false).outcome,
            TestOutcome::Unknown
        );
    }

    #[test]
    fn ordinary_commands_are_not_test_commands() {
        for command in [
            "grep -rn pytest src",
            "cat pytest.ini",
            "python -m pip install pytest",
            "cargo build",
            "make build",
            "echo cargo test",
            "npm install",
            "ls tests",
        ] {
            assert!(!is_test_command(command), "not a test command: {command}");
        }
    }

    #[test]
    fn the_command_argument_is_the_only_source() {
        assert_eq!(
            test_command(&json!({"command": "pytest -q"})),
            Some("pytest -q".to_owned())
        );
        assert_eq!(test_command(&json!({"path": "pytest"})), None);
    }

    #[test]
    fn django_runtests_commands_are_recognised() {
        for command in [
            "python tests/runtests.py file_storage -v1 2>&1 | tail -30",
            "python tests/runtests.py file_storage.tests.FileStoragePermissions -v2 2>&1 | grep -E \"^(test_|Ran|OK|FAILED|FAIL:|ERROR:)\"",
            "python tests/runtests.py --parallel=8 -v0 2>&1 | grep -E \"^(FAIL|ERROR): \" | sort",
            "./tests/runtests.py file_storage",
            "cd /testbed && python ./tests/runtests.py test_utils",
            "timeout 115 python -u tests/runtests.py --parallel=8 -v0",
            "python manage.py test",
            "python manage.py test app.tests.ExampleTests --keepdb",
            "cd /testbed && python ./manage.py test app",
            "python tests/runtest.py",
            "python tests/test.py -q",
            "python tests/run_tests.py",
        ] {
            assert!(is_test_command(command), "expected test command: {command}");
        }
        for command in [
            "python setup.py sdist",
            "python -c \"print('tests')\"",
            "python bin/other.py",
            "python scripts/build.py",
            "python manage.py runserver",
            "python manage.py makemigrations",
            "python manage.py",
            "./manage.py runserver",
        ] {
            assert!(!is_test_command(command), "not a test command: {command}");
        }
    }

    #[test]
    fn django_runtests_failures_keep_the_unittest_names() {
        let run = parse_test_output(
            "python tests/runtests.py file_storage.tests.FileStoragePermissions test_utils",
            DJANGO_RUNTESTS_FAILURE,
            false,
        );
        assert_eq!(run.outcome, TestOutcome::Failed);
        assert_eq!(
            run.failing_tests,
            vec![
                "test_content_saving",
                "test_override_file_upload_permissions"
            ]
        );
        assert!(
            run.excerpt
                .unwrap()
                .contains("AssertionError: 420 is not None")
        );
    }

    #[test]
    fn a_failure_without_parsed_names_is_not_reported_as_zero_failures() {
        let mut status = TestStatus::default();
        status.record(parse_test_output("make test", "boom\nexit: 1", true));
        assert!(status.failing_tests.is_empty());
        let prompt = verification_prompt(&status);
        assert!(
            prompt.contains("No failing test names could be parsed"),
            "{prompt}"
        );
        assert!(!prompt.contains("0 failing"), "{prompt}");
    }

    #[test]
    fn a_failure_with_parsed_names_keeps_the_existing_verification_wording() {
        let mut status = TestStatus::default();
        status.record(parse_test_output("pytest", PYTEST_FAILURE, true));
        let prompt = verification_prompt(&status);
        assert!(
            prompt.contains(
                "Your last visible test run failed. Fix the cause and run that \
                 test again, or say plainly why it cannot pass."
            ),
            "{prompt}"
        );
        assert!(!prompt.contains("could be parsed"), "{prompt}");
    }

    #[test]
    fn working_memory_names_the_latest_failure() {
        let mut status = TestStatus::default();
        status.record(parse_test_output("pytest", PYTEST_FAILURE, true));
        let memory = status.working_memory().expect("a test status block");
        assert!(memory.contains("1 run(s)"));
        assert!(memory.contains("tests/test_app.py::test_value"));
        assert!(memory.contains("assert 1 == 2"));
    }

    #[test]
    fn the_verification_prompt_asks_for_the_missing_test() {
        let status = TestStatus::default();
        let prompt = verification_prompt(&status);
        assert!(prompt.starts_with(VERIFY_PROMPT_PREFIX));
        assert!(prompt.contains("what you changed"));
        assert!(prompt.contains("have not run a visible test"));
    }
}
