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

/// Drain to EOF even after reaching the limit so neither pipe blocks the child.
/// Retained memory per stream is bounded by the head, tail and one read buffer.
async fn capture<A: AsyncRead + Unpin>(io: &mut Option<A>, limit: usize) -> io::Result<Vec<u8>> {
    use std::collections::VecDeque;
    let Some(io) = io.as_mut() else {
        return Ok(Vec::new());
    };
    let head_size = limit / 5 * 3;
    let tail_size = limit - head_size;
    let mut head = Vec::new();
    let mut tail = VecDeque::new();
    let mut total = 0u64;
    let mut buf = [0u8; 8192];
    loop {
        let n = io.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        total += n as u64;
        let prefix = (head_size - head.len()).min(n);
        head.extend_from_slice(&buf[..prefix]);
        let rest = &buf[prefix.max(n.saturating_sub(tail_size))..n];
        tail.drain(..(tail.len() + rest.len()).saturating_sub(tail_size));
        tail.extend(rest.iter().copied());
    }
    let omitted = total - (head.len() + tail.len()) as u64;
    if omitted > 0 {
        head.extend_from_slice(format!("\n[... {omitted} bytes truncated ...]\n").as_bytes());
    }
    head.extend(tail);
    Ok(head)
}

/// Hold both pipe handles until the child exits to avoid premature EPIPE.
pub async fn wait_with_output(mut child: Child, limit: usize) -> io::Result<Output> {
    let limit = limit.clamp(256, 8 * 1024 * 1024);
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let status_fut = wait_child(&mut child);
    let stdout_fut = capture(&mut stdout_pipe, limit);
    let stderr_fut = capture(&mut stderr_pipe, limit);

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

        let out = wait_with_output(child, 4096)
            .await
            .expect("wait_with_output");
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

        let out = wait_with_output(child, 4096)
            .await
            .expect("wait_with_output");
        assert!(out.status.success());
        assert!((4096..4200).contains(&out.stdout.len()));
        assert!(String::from_utf8_lossy(&out.stdout).contains("bytes truncated"));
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

        let err = tokio::time::timeout(Duration::from_millis(40), wait_with_output(child, 4096))
            .await
            .expect_err("sleep should time out");
        let _ = err;
    }
}
