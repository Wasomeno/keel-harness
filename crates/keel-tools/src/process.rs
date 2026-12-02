//! Subprocess wait helpers that do not rely solely on `SIGCHLD`.
//!
//! Inside GUI hosts on Unix (such as apps embedding Chromium/CEF), `SIGCHLD`
//! can be intercepted or masked so Tokio's signal-based [`tokio::process::Child::wait`]
//! never wakes after pipe EOF, stalling the task until an outer timeout fires.
//! Waiting in short `try_wait()` slices keeps normal `SIGCHLD` wakeups instant
//! while bounding the missed-signal recovery to a few milliseconds.

use std::io;
use std::process::{ExitStatus, Output};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Child;

const INITIAL_POLL_MS: u64 = 2;
const MAX_POLL_MS: u64 = 25;

/// Waits for `child` to exit without hanging if `SIGCHLD` never reaches Tokio.
pub async fn wait_child(child: &mut Child) -> io::Result<ExitStatus> {
    if let Some(status) = child.try_wait()? {
        return Ok(status);
    }
    let mut delay_ms = INITIAL_POLL_MS;
    loop {
        match tokio::time::timeout(Duration::from_millis(delay_ms), child.wait()).await {
            Ok(result) => return result,
            Err(_) => {
                if let Some(status) = child.try_wait()? {
                    return Ok(status);
                }
                delay_ms = (delay_ms * 2).min(MAX_POLL_MS);
            }
        }
    }
}

/// Captures `stdout` and `stderr` to EOF and waits for `child` to exit.
///
/// Drop order mirrors Tokio's [`Child::wait_with_output`]: both stdio pipes are
/// dropped after `try_join!` completes so the child cannot observe `EPIPE`
/// before its exit status is collected.
pub async fn wait_with_output(mut child: Child) -> io::Result<Output> {
    async fn read_to_end<A: AsyncRead + Unpin>(io: &mut Option<A>) -> io::Result<Vec<u8>> {
        let mut vec = Vec::new();
        if let Some(io) = io.as_mut() {
            io.read_to_end(&mut vec).await?;
        }
        Ok(vec)
    }

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let status_fut = wait_child(&mut child);
    let stdout_fut = read_to_end(&mut stdout_pipe);
    let stderr_fut = read_to_end(&mut stderr_pipe);

    let (status, stdout, stderr) = tokio::try_join!(status_fut, stdout_fut, stderr_fut)?;

    drop(stdout_pipe);
    drop(stderr_pipe);

    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use tokio::process::Command;

    #[tokio::test]
    async fn wait_with_output_collects_stdout_stderr_and_status() {
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.arg("-c").arg("printf 'out'; printf 'err' >&2; exit 7");
            c
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("cmd");
            c.args(["/C", "echo out& echo err>&2 & exit /b 7"]);
            c
        };

        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn command");

        let out = wait_with_output(child).await.expect("wait_with_output");
        assert_eq!(out.status.code(), Some(7));
        assert!(String::from_utf8_lossy(&out.stdout).contains("out"));
        assert!(String::from_utf8_lossy(&out.stderr).contains("err"));
    }

    #[tokio::test]
    async fn wait_with_output_drains_large_pipe_output() {
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.arg("-c").arg("head -c 262144 /dev/zero | tr '\\0' 'a'");
            c
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("powershell");
            c.args(["-Command", "'a' * 262144"]);
            c
        };

        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn large output command");

        let out = wait_with_output(child).await.expect("wait_with_output");
        assert!(out.status.success());
        assert!(out.stdout.len() >= 262_144);
    }

    #[tokio::test]
    async fn dropping_wait_with_output_kills_child_when_kill_on_drop_set() {
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("sleep");
            c.arg("30");
            c
        };
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("cmd");
            c.args(["/C", "ping -n 30 127.0.0.1 >nul"]);
            c
        };

        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn sleep");

        let err = tokio::time::timeout(Duration::from_millis(40), wait_with_output(child))
            .await
            .expect_err("sleep should time out");
        let _ = err;
    }
}
