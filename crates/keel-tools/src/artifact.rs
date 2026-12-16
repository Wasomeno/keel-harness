//! Private tool-execution evidence, not provider tool text. Successful
//! writes produce a preview only when a bounded readback matches the bytes
//! the tool actually wrote. Unavailable evidence never becomes a prediction.

use std::collections::HashSet;
use std::io::Read;

use crate::{ToolError, Workspace};

const SNAPSHOT_BYTES: u64 = 256 * 1024;
pub(crate) const PREVIEW_BYTES: usize = 64 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub struct ObservedFileChange {
    pub path: String,
    pub before: Option<String>,
    pub after: String,
}

impl std::fmt::Debug for ObservedFileChange {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.debug_struct("ObservedFileChange")
            .field("before_bytes", &self.before.as_ref().map(String::len))
            .field("after_bytes", &self.after.len())
            .finish_non_exhaustive()
    }
}

/// Outer None: can't verify; inner None: a scoped lookup observed no file.
/// No regular-file metadata probe or read is made outside the admitted tool.
pub(crate) fn snapshot(workspace: &Workspace, requested: &str) -> Option<Option<String>> {
    // On Unix open_patch_target is descriptor-relative, no-follow and
    // nonblocking. Do not add preview reads on the weaker fallback.
    if !cfg!(unix) || !workspace.observes_diffs() || workspace.allow_external() {
        return None;
    }
    let file = match workspace.open_patch_target(requested) {
        Ok(file) => file,
        Err(ToolError::NotFound { .. }) => return Some(None),
        Err(_) => return None,
    };
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > SNAPSHOT_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(SNAPSHOT_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > SNAPSHOT_BYTES || bytes.contains(&0) {
        return None;
    }
    String::from_utf8(bytes).ok().map(Some)
}

pub(crate) fn observe_change(
    workspace: &Workspace,
    requested: &str,
    before: Option<&str>,
    expected_after: &str,
) -> Option<ObservedFileChange> {
    if (expected_after.len() as u64) > SNAPSHOT_BYTES
        || before.is_some_and(|text| text.len() as u64 > SNAPSHOT_BYTES || text.contains('\0'))
    {
        return None;
    }
    let observed_after = snapshot(workspace, requested)??;
    if observed_after != expected_after {
        return None;
    }
    let (before, after) = match before {
        Some(before) => {
            if before == observed_after {
                return None;
            }
            let (before, after) = changed_text(before, &observed_after)?;
            (Some(before.to_owned()), after.to_owned())
        }
        None => (None, observed_after),
    };
    if before.as_ref().map_or(0, String::len) + after.len() > PREVIEW_BYTES {
        return None;
    }
    Some(ObservedFileChange {
        path: workspace.display_path(requested),
        before,
        after,
    })
}

// Trim unchanged whole lines. If multiple hunks would reveal unrelated text
// between them, withhold the single-interval UI preview rather than expose it.
fn changed_text<'a>(before: &'a str, after: &'a str) -> Option<(&'a str, &'a str)> {
    let start: usize = before
        .split_inclusive('\n')
        .zip(after.split_inclusive('\n'))
        .take_while(|(a, b)| a == b)
        .map(|(line, _)| line.len())
        .sum();
    let before = &before[start..];
    let after = &after[start..];
    let end: usize = before
        .split_inclusive('\n')
        .rev()
        .zip(after.split_inclusive('\n').rev())
        .take_while(|(a, b)| a == b)
        .map(|(line, _)| line.len())
        .sum();
    let before = &before[..before.len() - end];
    let after = &after[..after.len() - end];
    let lines: HashSet<_> = before
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    (!after.lines().any(|line| lines.contains(line))).then_some((before, after))
}

#[cfg(all(test, unix))]
mod tests {
    use super::{observe_change, snapshot};
    use crate::Workspace;

    #[test]
    fn source_and_readback_must_both_be_observable() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(dir.path()).unwrap().with_observed_diffs();
        assert_eq!(snapshot(&workspace, "fixture.txt"), Some(None));
        std::fs::write(dir.path().join("fixture.txt"), "untouched\nbeta\n").unwrap();
        let before = "untouched\nalpha\n";
        assert!(observe_change(&workspace, "fixture.txt", Some(before), "mismatch\n").is_none());
        let diff =
            observe_change(&workspace, "fixture.txt", Some(before), "untouched\nbeta\n").unwrap();
        assert_eq!(diff.before.as_deref(), Some("alpha\n"));
        assert_eq!(diff.after, "beta\n");
    }

    #[test]
    fn previews_do_not_include_unrelated_interleaved_text() {
        assert!(super::changed_text("alpha\nuntouched\nold\n", "beta\nuntouched\nnew\n").is_none());
    }
}
