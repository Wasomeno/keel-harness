//! Project and user instruction files (`AGENTS.md`, `CLAUDE.md`, `KEEL.md`).
//!
//! Discovers cross-harness instruction files from the user's home directory and
//! from the git repository root down to the active workspace, merges them in
//! specificity order (global -> repository -> workspace -> local overrides),
//! deduplicates symlinks and identical canonical paths, and enforces a total
//! byte cap so large files cannot crowd the context window.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Default total byte cap across all discovered instruction files (32 KiB).
pub const DEFAULT_MAX_BYTES: usize = 32 * 1024;

const GLOBAL_CANDIDATES: &[(&str, &str)] = &[
    (".agents", "AGENTS.md"),
    (".claude", "CLAUDE.md"),
    (".keel", "KEEL.md"),
];

const SHARED_FILENAMES: &[&str] = &["AGENTS.md", "CLAUDE.md", "KEEL.md"];
const LOCAL_FILENAMES: &[&str] = &["AGENTS.local.md", "CLAUDE.local.md", "KEEL.local.md"];

/// Where an instruction file was discovered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstructionScope {
    /// User-global instructions under `~` (`~/.agents/AGENTS.md`,
    /// `~/.claude/CLAUDE.md`, `~/.keel/KEEL.md`).
    Global,
    /// Shared instructions in an ancestor directory between the git root and
    /// the active workspace.
    Repository,
    /// Shared instructions directly in the active workspace root.
    Workspace,
    /// Local override files (`AGENTS.local.md`, `CLAUDE.local.md`,
    /// `KEEL.local.md`), typically gitignored.
    Local,
}

/// One loaded instruction file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionFile {
    pub path: PathBuf,
    pub scope: InstructionScope,
    pub content: String,
    pub truncated: bool,
}

/// Instruction files discovered for a workspace, in specificity order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectInstructions {
    files: Vec<InstructionFile>,
    warnings: Vec<String>,
    total_bytes: usize,
    truncated: bool,
}

impl ProjectInstructions {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Discovers instruction files for `workspace` using the current process's
    /// home directory (`HOME` / `USERPROFILE`) and [`DEFAULT_MAX_BYTES`].
    pub fn discover(workspace: &Path) -> Self {
        Self::discover_with_limit(workspace, home_dir().as_deref(), DEFAULT_MAX_BYTES)
    }

    /// Discovers instruction files for `workspace` with an explicit `home`
    /// directory and [`DEFAULT_MAX_BYTES`].
    pub fn discover_with_home(workspace: &Path, home: Option<&Path>) -> Self {
        Self::discover_with_limit(workspace, home, DEFAULT_MAX_BYTES)
    }

    /// Discovers instruction files for `workspace` with explicit `home` and
    /// total byte limit.
    pub fn discover_with_limit(workspace: &Path, home: Option<&Path>, max_bytes: usize) -> Self {
        let candidates = candidate_paths(workspace, home);
        let mut seen: HashSet<PathBuf> = HashSet::new();
        let mut files = Vec::new();
        let mut warnings = Vec::new();
        let mut total_bytes = 0usize;
        let mut truncated = false;
        let mut skipped_after_cap = 0usize;

        for (candidate, scope) in candidates {
            let Ok(meta) = fs::metadata(&candidate) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let canonical = match fs::canonicalize(&candidate) {
                Ok(path) => path,
                Err(error) => {
                    warnings.push(format!(
                        "instructions: skipped {}: {error}",
                        candidate.display()
                    ));
                    continue;
                }
            };
            if !seen.insert(canonical.clone()) {
                continue;
            }

            if total_bytes >= max_bytes {
                truncated = true;
                skipped_after_cap += 1;
                continue;
            }

            let remaining = max_bytes - total_bytes;
            match read_bounded_utf8(&canonical, remaining) {
                Ok(ReadResult::Empty) => {}
                Ok(ReadResult::Loaded {
                    content,
                    was_truncated,
                }) => {
                    total_bytes += content.len();
                    if was_truncated {
                        truncated = true;
                        warnings.push(format!(
                            "instructions: truncated {} at the {max_bytes}-byte total limit",
                            candidate.display()
                        ));
                    }
                    files.push(InstructionFile {
                        path: candidate,
                        scope,
                        content,
                        truncated: was_truncated,
                    });
                }
                Err(reason) => {
                    warnings.push(format!(
                        "instructions: skipped {}: {reason}",
                        candidate.display()
                    ));
                }
            }
        }

        if skipped_after_cap > 0 {
            warnings.push(format!(
                "instructions: skipped {skipped_after_cap} additional file(s) after reaching the {max_bytes}-byte total limit"
            ));
        }

        Self {
            files,
            warnings,
            total_bytes,
            truncated,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn files(&self) -> &[InstructionFile] {
        &self.files
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// Renders all discovered instructions as one deterministic prompt section.
    /// Returns `None` when no instruction files were loaded.
    pub fn render(&self) -> Option<String> {
        if self.files.is_empty() {
            return None;
        }
        let mut out = String::from(
            "Project instructions loaded from disk. Follow them alongside the rules above; \
             later sections are more specific and win on conflicts.",
        );
        for file in &self.files {
            out.push_str("\n\n## Instructions (");
            out.push_str(&file.path.display().to_string());
            out.push_str(")\n\n");
            out.push_str(&file.content);
            if file.truncated {
                out.push_str("\n\n[truncated at total instruction byte limit]");
            }
        }
        Some(out)
    }
}

enum ReadResult {
    Empty,
    Loaded {
        content: String,
        was_truncated: bool,
    },
}

fn read_bounded_utf8(path: &Path, limit: usize) -> Result<ReadResult, String> {
    let file = File::open(path).map_err(|error| error.to_string())?;
    let mut bytes = Vec::new();
    // Read up to `limit + 1` bytes so we can tell if the file exceeded the
    // remaining budget without pulling a multi-megabyte file into memory.
    file.take(limit.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;

    let exceeded = bytes.len() > limit;
    if exceeded {
        bytes.truncate(limit);
    }

    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => {
            if exceeded && error.utf8_error().error_len().is_none() {
                // Truncating mid-codepoint at the byte cap leaves a valid UTF-8
                // prefix up to `valid_up_to()`.
                let valid = error.utf8_error().valid_up_to();
                let mut valid_bytes = error.into_bytes();
                valid_bytes.truncate(valid);
                String::from_utf8(valid_bytes).map_err(|_| "file is not valid UTF-8".to_owned())?
            } else {
                return Err("file is not valid UTF-8".to_owned());
            }
        }
    };

    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(ReadResult::Empty);
    }

    Ok(ReadResult::Loaded {
        content: trimmed.to_owned(),
        was_truncated: exceeded,
    })
}

fn candidate_paths(workspace: &Path, home: Option<&Path>) -> Vec<(PathBuf, InstructionScope)> {
    let mut candidates = Vec::new();

    if let Some(home) = home {
        for (dir, file) in GLOBAL_CANDIDATES {
            candidates.push((home.join(dir).join(file), InstructionScope::Global));
        }
    }

    let workspace_dir = fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let chain = directory_chain(&workspace_dir);
    let last_index = chain.len().saturating_sub(1);

    for (index, dir) in chain.into_iter().enumerate() {
        let shared_scope = if index == last_index {
            InstructionScope::Workspace
        } else {
            InstructionScope::Repository
        };
        for name in SHARED_FILENAMES {
            candidates.push((dir.join(name), shared_scope));
        }
        for name in LOCAL_FILENAMES {
            candidates.push((dir.join(name), InstructionScope::Local));
        }
    }

    candidates
}

/// Returns directories from the git root down to `workspace` (inclusive), or
/// just `[workspace]` when `workspace` is not inside a git repository.
fn directory_chain(workspace: &Path) -> Vec<PathBuf> {
    let mut chain = Vec::new();
    let mut current = Some(workspace);
    let mut found_git = false;

    while let Some(dir) = current {
        chain.push(dir.to_path_buf());
        if dir.join(".git").exists() {
            found_git = true;
            break;
        }
        current = dir.parent();
    }

    if found_git {
        chain.reverse();
        chain
    } else {
        vec![workspace.to_path_buf()]
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_text(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(path, content).expect("write file");
    }

    #[test]
    fn empty_workspace_loads_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let home = tempfile::tempdir().expect("home");
        let loaded = ProjectInstructions::discover_with_home(dir.path(), Some(home.path()));
        assert!(loaded.is_empty());
        assert_eq!(loaded.len(), 0);
        assert!(loaded.warnings().is_empty());
        assert_eq!(loaded.render(), None);
    }

    #[test]
    fn loads_global_repo_workspace_and_local_in_specificity_order() {
        let home = tempfile::tempdir().expect("home");
        let repo = tempfile::tempdir().expect("repo");
        fs::create_dir(repo.path().join(".git")).expect("git dir");
        let sub = repo.path().join("packages/app");
        fs::create_dir_all(&sub).expect("subdir");

        write_text(&home.path().join(".agents/AGENTS.md"), "global agents");
        write_text(&home.path().join(".claude/CLAUDE.md"), "global claude");
        write_text(&home.path().join(".keel/KEEL.md"), "global keel");

        write_text(&repo.path().join("AGENTS.md"), "repo agents");
        write_text(&repo.path().join("KEEL.local.md"), "repo local");

        write_text(&sub.join("CLAUDE.md"), "sub claude");
        write_text(&sub.join("KEEL.md"), "sub keel");
        write_text(&sub.join("CLAUDE.local.md"), "sub local");

        let loaded = ProjectInstructions::discover_with_home(&sub, Some(home.path()));
        assert!(loaded.warnings().is_empty(), "{:?}", loaded.warnings());

        let contents: Vec<&str> = loaded.files().iter().map(|f| f.content.as_str()).collect();
        assert_eq!(
            contents,
            vec![
                "global agents",
                "global claude",
                "global keel",
                "repo agents",
                "repo local",
                "sub claude",
                "sub keel",
                "sub local",
            ]
        );

        let scopes: Vec<InstructionScope> = loaded.files().iter().map(|f| f.scope).collect();
        assert_eq!(
            scopes,
            vec![
                InstructionScope::Global,
                InstructionScope::Global,
                InstructionScope::Global,
                InstructionScope::Repository,
                InstructionScope::Local,
                InstructionScope::Workspace,
                InstructionScope::Workspace,
                InstructionScope::Local,
            ]
        );

        let rendered = loaded.render().expect("rendered instructions");
        assert!(rendered.contains("Project instructions loaded from disk."));
        let pos_global = rendered.find("global agents").unwrap();
        let pos_repo = rendered.find("repo agents").unwrap();
        let pos_sub = rendered.find("sub keel").unwrap();
        let pos_local = rendered.find("sub local").unwrap();
        assert!(pos_global < pos_repo && pos_repo < pos_sub && pos_sub < pos_local);
    }

    #[test]
    fn skips_empty_and_whitespace_only_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_text(&dir.path().join("AGENTS.md"), "   \n\t\n");
        write_text(&dir.path().join("KEEL.md"), "real rule");

        let loaded = ProjectInstructions::discover_with_home(dir.path(), None);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.files()[0].content, "real rule");
    }

    #[cfg(unix)]
    #[test]
    fn deduplicates_symlinked_instruction_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let agents = dir.path().join("AGENTS.md");
        write_text(&agents, "shared instructions");
        std::os::unix::fs::symlink(&agents, dir.path().join("CLAUDE.md")).expect("symlink");

        let loaded = ProjectInstructions::discover_with_home(dir.path(), None);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.files()[0].content, "shared instructions");
    }

    #[test]
    fn enforces_total_byte_cap_and_warns_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        write_text(&dir.path().join("AGENTS.md"), "1234567890");
        write_text(&dir.path().join("CLAUDE.md"), "abcdefghij");
        write_text(&dir.path().join("KEEL.md"), "should be skipped");

        let loaded = ProjectInstructions::discover_with_limit(dir.path(), None, 15);
        assert!(loaded.is_truncated());
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.files()[0].content, "1234567890");
        assert!(!loaded.files()[0].truncated);
        assert_eq!(loaded.files()[1].content, "abcde");
        assert!(loaded.files()[1].truncated);
        assert_eq!(loaded.total_bytes(), 15);
        assert_eq!(loaded.warnings().len(), 2);
        assert!(loaded.warnings()[0].contains("truncated"));
        assert!(loaded.warnings()[1].contains("skipped 1 additional file"));

        let rendered = loaded.render().expect("rendered");
        assert!(rendered.contains("[truncated at total instruction byte limit]"));
    }

    #[test]
    fn truncates_multibyte_utf8_on_char_boundary() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Each 'é' is 2 bytes; limit 5 should keep two 'é's (4 bytes) without error.
        write_text(&dir.path().join("AGENTS.md"), "éééé");

        let loaded = ProjectInstructions::discover_with_limit(dir.path(), None, 5);
        assert!(loaded.is_truncated());
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.files()[0].content, "éé");
    }

    #[test]
    fn skips_invalid_utf8_with_warning() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("AGENTS.md"), [0xff, 0xfe, 0x00]).expect("write binary");
        write_text(&dir.path().join("KEEL.md"), "valid rule");

        let loaded = ProjectInstructions::discover_with_home(dir.path(), None);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.files()[0].content, "valid rule");
        assert_eq!(loaded.warnings().len(), 1);
        assert!(loaded.warnings()[0].contains("not valid UTF-8"));
    }

    #[test]
    fn ignores_directories_named_like_instruction_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir(dir.path().join("AGENTS.md")).expect("dir named AGENTS.md");
        write_text(&dir.path().join("KEEL.md"), "valid rule");

        let loaded = ProjectInstructions::discover_with_home(dir.path(), None);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.files()[0].content, "valid rule");
        assert!(loaded.warnings().is_empty());
    }

    #[test]
    fn without_git_root_only_scans_workspace_directory() {
        let outer = tempfile::tempdir().expect("outer");
        let inner = outer.path().join("project");
        fs::create_dir_all(&inner).expect("inner");
        write_text(&outer.path().join("AGENTS.md"), "outer should not load");
        write_text(&inner.join("AGENTS.md"), "inner loads");

        let loaded = ProjectInstructions::discover_with_home(&inner, None);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.files()[0].content, "inner loads");
        assert_eq!(loaded.files()[0].scope, InstructionScope::Workspace);
    }
}
