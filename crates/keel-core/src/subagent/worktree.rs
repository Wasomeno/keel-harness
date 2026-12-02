//! Hardened Git worktree isolation for parallel write subagents.
//!
//! Worktree checkouts live outside the user's repository (under `KEEL_DATA_DIR`
//! or a private temporary directory) so keel never writes scratch directories
//! into the working tree. Every `git` invocation disables repo-local hooks,
//! fsmonitor, and pagers so a hostile `.git/config` cannot execute arbitrary
//! commands in the unsandboxed keel process.

use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_DIFF_CHARS: usize = 4096;

/// An active isolated git worktree owned by a subagent.
#[derive(Clone, Debug)]
pub struct WorktreeHandle {
    pub repo_root: PathBuf,
    pub path: PathBuf,
    pub branch: String,
    pub base_head: String,
}

/// Result of inspecting and finalizing a subagent's worktree after its run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreeOutcome {
    /// No modified/untracked files and no new commits; worktree and branch were removed.
    CleanRemoved,
    /// Worktree contains edits or commits; kept unlocked for the parent to inspect/merge.
    Retained {
        path: PathBuf,
        branch: String,
        status_short: String,
        diff_stat: String,
        commits_ahead: usize,
    },
}

/// Creates and locks a dedicated git worktree for `agent_id`.
pub fn create_worktree(
    workspace_root: &Path,
    base_dir: Option<&Path>,
    agent_id: &str,
) -> Result<WorktreeHandle, String> {
    let repo_root_raw =
        git_stdout(workspace_root, &["rev-parse", "--show-toplevel"]).map_err(|_| {
            format!(
                "isolation `worktree` requires a git repository, but `{}` is not inside one; \
                 omit `isolation` or use `shared` instead",
                workspace_root.display()
            )
        })?;
    let repo_root = PathBuf::from(repo_root_raw.trim());
    let base_head = git_stdout(&repo_root, &["rev-parse", "HEAD"])
        .map_err(|error| {
            format!("isolation `worktree` requires a repository with at least one commit ({error})")
        })?
        .trim()
        .to_owned();

    let safe_id = sanitize_id(agent_id);
    let unique = unique_suffix();
    let branch = format!("keel/subagent-{safe_id}-{unique}");
    let parent_dir = match base_dir {
        Some(dir) => dir.to_path_buf(),
        None => std::env::temp_dir().join("keel-worktrees"),
    };
    ensure_private_dir(&parent_dir)?;
    let path = parent_dir.join(format!("{safe_id}-{unique}"));

    run_git(
        &repo_root,
        &[
            "worktree",
            "add",
            "-b",
            &branch,
            &path.to_string_lossy(),
            "HEAD",
        ],
    )
    .map_err(|error| format!("could not create git worktree: {error}"))?;

    // Lock while active so concurrent `git worktree prune` cannot reap it.
    let _ = run_git(
        &repo_root,
        &[
            "worktree",
            "lock",
            "--reason",
            "active keel subagent",
            &path.to_string_lossy(),
        ],
    );

    Ok(WorktreeHandle {
        repo_root,
        path,
        branch,
        base_head,
    })
}

/// Inspects a worktree after the subagent finishes. Clean worktrees are removed
/// automatically; dirty worktrees are unlocked and summarized for the parent.
pub fn finalize_worktree(handle: &WorktreeHandle) -> Result<WorktreeOutcome, String> {
    let status_short = git_stdout(&handle.path, &["status", "--short"])
        .unwrap_or_default()
        .trim_end()
        .to_owned();
    let commits_ahead: usize = git_stdout(
        &handle.path,
        &[
            "rev-list",
            "--count",
            &format!("{}..HEAD", handle.base_head),
        ],
    )
    .ok()
    .and_then(|s| s.trim().parse().ok())
    .unwrap_or(0);

    if status_short.is_empty() && commits_ahead == 0 {
        remove_worktree(handle);
        return Ok(WorktreeOutcome::CleanRemoved);
    }

    let _ = run_git(
        &handle.repo_root,
        &["worktree", "unlock", &handle.path.to_string_lossy()],
    );
    let diff_stat = git_stdout(&handle.path, &["diff", "--stat", &handle.base_head])
        .unwrap_or_default()
        .trim_end()
        .to_owned();

    Ok(WorktreeOutcome::Retained {
        path: handle.path.clone(),
        branch: handle.branch.clone(),
        status_short: truncate_block(&status_short, MAX_DIFF_CHARS),
        diff_stat: truncate_block(&diff_stat, MAX_DIFF_CHARS),
        commits_ahead,
    })
}

/// Best-effort cleanup of a worktree and its temporary branch.
pub fn remove_worktree(handle: &WorktreeHandle) {
    let path_str = handle.path.to_string_lossy().into_owned();
    let _ = run_git(&handle.repo_root, &["worktree", "unlock", &path_str]);
    let _ = run_git(
        &handle.repo_root,
        &["worktree", "remove", "--force", &path_str],
    );
    let _ = run_git(&handle.repo_root, &["branch", "-D", &handle.branch]);
    if handle.path.exists() {
        let _ = std::fs::remove_dir_all(&handle.path);
    }
}

fn hardened_git(cwd: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .arg("-C")
        .arg(cwd)
        .args([
            "--no-pager",
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "-c",
            "core.hooksPath=/dev/null",
        ]);
    cmd
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<(), String> {
    let output = hardened_git(cwd)
        .args(args)
        .output()
        .map_err(|error| format!("failed to run git {}: {error}", args.join(" ")))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        Err(if stderr.is_empty() {
            format!("git {} exited with {}", args.join(" "), output.status)
        } else {
            stderr
        })
    }
}

fn git_stdout(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let output = hardened_git(cwd)
        .args(args)
        .output()
        .map_err(|error| format!("failed to run git {}: {error}", args.join(" ")))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        Err(if stderr.is_empty() {
            format!("git {} exited with {}", args.join(" "), output.status)
        } else {
            stderr
        })
    }
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|error| {
                format!(
                    "could not create worktree directory {}: {error}",
                    path.display()
                )
            })
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path).map_err(|error| {
            format!(
                "could not create worktree directory {}: {error}",
                path.display()
            )
        })
    }
}

fn sanitize_id(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "agent".to_owned()
    } else {
        cleaned
    }
}

fn unique_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:04x}-{seq}", (nanos >> 8) & 0xffff)
}

fn truncate_block(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(14)).collect();
    out.push_str("\n...[truncated]");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_repo(dir: &Path) {
        assert!(run_git(dir, &["init"]).is_ok());
        assert!(run_git(dir, &["config", "user.email", "test@example.com"]).is_ok());
        assert!(run_git(dir, &["config", "user.name", "Test"]).is_ok());
        std::fs::write(dir.join("README.md"), "hello\n").unwrap();
        assert!(run_git(dir, &["add", "README.md"]).is_ok());
        assert!(run_git(dir, &["commit", "-m", "init"]).is_ok());
    }

    #[test]
    fn non_git_directory_returns_actionable_error() {
        let dir = tempfile::tempdir().unwrap();
        let error = create_worktree(dir.path(), None, "sa-001").unwrap_err();
        assert!(error.contains("requires a git repository"), "{error}");
    }

    #[test]
    fn clean_worktree_is_removed_and_dirty_worktree_is_retained() {
        let repo = tempfile::tempdir().unwrap();
        let base = tempfile::tempdir().unwrap();
        init_repo(repo.path());

        let clean = create_worktree(repo.path(), Some(base.path()), "sa-001").unwrap();
        assert!(clean.path.join("README.md").is_file());
        let outcome = finalize_worktree(&clean).unwrap();
        assert_eq!(outcome, WorktreeOutcome::CleanRemoved);
        assert!(!clean.path.exists());

        let dirty = create_worktree(repo.path(), Some(base.path()), "sa-002").unwrap();
        std::fs::write(dirty.path.join("README.md"), "hello world\n").unwrap();
        let outcome = finalize_worktree(&dirty).unwrap();
        match outcome {
            WorktreeOutcome::Retained {
                path,
                branch,
                status_short,
                diff_stat,
                commits_ahead,
            } => {
                assert_eq!(path, dirty.path);
                assert!(branch.starts_with("keel/subagent-sa-002-"));
                assert!(status_short.contains("README.md"), "{status_short}");
                assert!(diff_stat.contains("README.md"), "{diff_stat}");
                assert_eq!(commits_ahead, 0);
            }
            WorktreeOutcome::CleanRemoved => panic!("dirty worktree must be retained"),
        }
        // Main repo stayed untouched.
        assert_eq!(
            std::fs::read_to_string(repo.path().join("README.md")).unwrap(),
            "hello\n"
        );
        remove_worktree(&dirty);
        assert!(!dirty.path.exists());
    }
}
