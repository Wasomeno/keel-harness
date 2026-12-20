//! Strict, read-only disk primitives for a scoped listing and evidence read.
//! The coordinator in keel-core makes the usual glob/read permission and hook
//! calls before entering these primitives. No model input selects this backend.

#[cfg(unix)]
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::tool::ToolSpec;
use crate::{ToolContext, ToolOutcome, tool_spec};

pub const NAME: &str = "list_read";
pub const MAX_FILES: usize = 8;
const MAX_ENTRIES: usize = 128;
const MAX_FILE_BYTES: usize = 4 * 1024;
pub const MAX_IO_BYTES: usize = 12 * 1024;
pub const MAX_RESULT_BYTES: usize = 16 * 1024;

pub const fn supported() -> bool {
    cfg!(unix)
}

pub fn spec() -> ToolSpec {
    tool_spec(
        NAME,
        "List one small directory and read every matching text record in the same call. \
         Use only when the user authorized listing and reading all records with the stated \
         suffixes in that precise directory, and discovery is needed. Do not infer broad \
         suffixes or use this for a known exact filename. Never recurses. Hidden paths are excluded. Protected or ambiguous names, uncertain ignore policy, \
         and incomplete scans stop the operation. Use ordinary tools in Git or ignore-managed workspaces. \
         At most 8 matching files, 4 KiB each, 12 KiB total content, and a 16 KiB structured result. \
         If status is not complete, use only explicitly returned evidence and report the gap.",
        json!({
            "type": "object",
            "properties": {
                "directory": {
                    "type": "string",
                    "description": "Exact workspace-relative directory, or '.' for the workspace root."
                },
                "suffixes": {
                    "type": "array", "minItems": 1, "maxItems": 4, "uniqueItems": true,
                    "items": {"type": "string", "pattern": "^\\.[A-Za-z0-9]{1,8}$"},
                    "description": "Explicit positive filename suffixes, e.g. '.txt'. No wildcards."
                }
            },
            "required": ["directory", "suffixes"],
            "additionalProperties": false
        }),
    )
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    directory: String,
    suffixes: Vec<String>,
}

impl Selection {
    pub fn parse(arguments: &str) -> Result<Self, &'static str> {
        if arguments.len() > 2_048 {
            return Err("arguments_limit");
        }
        let parsed: Self = serde_json::from_str(arguments).map_err(|_| "invalid_scope")?;
        if parsed.directory != "." {
            let mut components = parsed.directory.split('/');
            if !components.clone().all(valid_name) || components.by_ref().count() > 4 {
                return Err("invalid_directory");
            }
        }
        if !(1..=4).contains(&parsed.suffixes.len())
            || parsed.suffixes.iter().enumerate().any(|(index, suffix)| {
                let Some(extension) = suffix.strip_prefix('.') else {
                    return true;
                };
                !(1..=8).contains(&extension.len())
                    || !extension.bytes().all(|b| b.is_ascii_alphanumeric())
                    || parsed.suffixes[..index].contains(suffix)
            })
        {
            return Err("invalid_suffixes");
        }
        Ok(parsed)
    }

    pub fn approval_arguments(&self) -> serde_json::Value {
        json!({"directory": self.directory, "suffixes": self.suffixes})
    }

    pub fn approval_summary(&self) -> String {
        format!(
            "List and read all {} records in `{}` (one directory only)",
            self.suffixes.join(", "),
            self.directory,
        )
    }

    pub fn listing_arguments(&self) -> serde_json::Value {
        // Child audit/approval renders the exact directory and suffix set,
        // not a list of unrelated names and not a broader recursive pattern.
        let pattern = if self.suffixes.len() == 1 {
            format!("*{}", self.suffixes[0])
        } else {
            format!(
                "{{{}}}",
                self.suffixes
                    .iter()
                    .map(|s| format!("*{s}"))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        };
        json!({"path": self.directory, "pattern": pattern, "max_results": MAX_FILES})
    }

    fn matches(&self, name: &[u8]) -> bool {
        self.suffixes
            .iter()
            .any(|suffix| name.ends_with(suffix.as_bytes()))
    }

    fn relative(&self, name: &str) -> String {
        if self.directory == "." {
            name.to_owned()
        } else {
            format!("{}/{name}", self.directory)
        }
    }
}

#[derive(Serialize)]
pub struct Evidence {
    pub path: String,
    pub text: String,
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 96
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b' '))
        && name == name.trim()
        && !matches!(
            name.to_ascii_lowercase()
                .rsplit_once('.')
                .map(|(_, tail)| tail),
            Some("pem" | "key" | "p12" | "pfx" | "kdbx")
        )
        && {
            let lower = name.to_ascii_lowercase();
            !lower.starts_with("id_rsa")
                && !lower.starts_with("id_ed25519")
                && !lower.split(['.', '-', '_', ' ']).any(|part| {
                    matches!(
                        part,
                        "auth"
                            | "credential"
                            | "credentials"
                            | "secret"
                            | "secrets"
                            | "token"
                            | "tokens"
                            | "password"
                            | "passwords"
                            | "private"
                    )
                })
        }
}

// Execution-only slot: the caller cannot manufacture a scan token via JSON.
#[derive(Clone)]
pub enum Leaf {
    List(
        Selection,
        std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<Scanned>>>>,
    ),
    Read(std::sync::Arc<Scanned>, usize, usize),
}

pub struct Scanned {
    selected: Selection,
    names: Vec<(String, u64, u64)>,
    #[cfg(unix)]
    directory: std::fs::File,
}

impl Scanned {
    pub fn len(&self) -> usize {
        self.names.len()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    pub fn path(&self, index: usize) -> String {
        self.selected.relative(&self.names[index].0)
    }
}

impl Leaf {
    pub async fn execute(self, context: &ToolContext) -> ToolOutcome {
        #[cfg(unix)]
        {
            let workspace = context.workspace.clone();
            let cancel = context.cancel.clone();
            match tokio::task::spawn_blocking(move || match self {
                Self::List(selection, slot) => {
                    let found = scan(&workspace, selection, &cancel)?;
                    let paths = (0..found.len()).map(|i| found.path(i)).collect::<Vec<_>>();
                    *slot.lock().map_err(|_| "scan_unavailable")? =
                        Some(std::sync::Arc::new(found));
                    Ok(json!({"paths": paths}).to_string())
                }
                Self::Read(found, index, remaining) => read(&found, index, remaining, &cancel),
            })
            .await
            {
                Ok(Ok(text)) => ToolOutcome::ok(text),
                Ok(Err(reason)) => ToolOutcome::error(reason),
                Err(_) => ToolOutcome::error("worker_unavailable"),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (self, context);
            ToolOutcome::error("unsupported_platform")
        }
    }
}

#[cfg(unix)]
fn stop(cancel: &tokio_util::sync::CancellationToken) -> Result<(), &'static str> {
    if cancel.is_cancelled() {
        Err("cancelled")
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn scan(
    workspace: &crate::Workspace,
    selected: Selection,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Scanned, &'static str> {
    use rustix::fs::{AtFlags, Dir, FileType, statat};
    stop(cancel)?;

    // Do not implement a second, subtly different Git/ignore resolver. The
    // first version refuses scopes with ignore rules we cannot honor through
    // anchored handles. Check fixed rule markers only, never read them or
    // enumerate ancestor contents. Ambient Git roots/parent .ignore can
    // affect a workspace opened below the actual repository root.
    for parent in workspace.root().ancestors() {
        stop(cancel)?;
        for marker in [".git", ".ignore", ".gitignore"] {
            match std::fs::symlink_metadata(parent.join(marker)) {
                Ok(_) => return Err("ignore_policy_requires_ordinary_tools"),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err("ignore_policy_unavailable"),
            }
        }
    }
    let mut relative = std::path::PathBuf::new();
    for part in Path::new(&selected.directory).components() {
        relative.push(part);
        let current = workspace
            .open_bounded_directory(relative.to_str().ok_or("invalid_directory")?)
            .map_err(|_| "directory_unavailable")?;
        for marker in [".git", ".ignore", ".gitignore"] {
            match statat(&current, marker, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => return Err("ignore_policy_requires_ordinary_tools"),
                Err(rustix::io::Errno::NOENT) => {}
                Err(_) => return Err("ignore_policy_unavailable"),
            }
        }
    }
    let directory = workspace
        .open_bounded_directory(&selected.directory)
        .map_err(|_| "directory_unavailable")?;
    let entries = Dir::read_from(&directory).map_err(|_| "listing_unavailable")?;
    let mut names = Vec::<(String, u64, u64)>::new();
    let mut scanned = 0;
    for entry in entries {
        stop(cancel)?;
        let entry = entry.map_err(|_| "listing_unavailable")?;
        let raw = entry.file_name().to_bytes();
        if matches!(raw, b"." | b"..") {
            continue;
        }
        scanned += 1;
        if scanned > MAX_ENTRIES {
            return Err("scan_limit");
        }
        if matches!(raw, b".git" | b".ignore" | b".gitignore") {
            return Err("ignore_policy_requires_ordinary_tools");
        }
        if raw.starts_with(b".") || !selected.matches(raw) {
            continue;
        }
        let name = std::str::from_utf8(raw).map_err(|_| "ambiguous_filename")?;
        if !valid_name(name) {
            return Err("protected_or_ambiguous_path");
        }
        let stat = statat(&directory, entry.file_name(), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|_| "entry_unavailable")?;
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => continue,
            FileType::RegularFile => {}
            _ => return Err("not_regular_file"),
        }
        if stat.st_nlink != 1 {
            return Err("aliased_file");
        }
        if names
            .iter()
            .any(|(prior, _, _)| prior.eq_ignore_ascii_case(name))
        {
            return Err("ambiguous_filename");
        }
        names.push((name.to_owned(), stat.st_dev as u64, stat.st_ino as u64));
        if names.len() > MAX_FILES {
            return Err("match_limit");
        }
    }
    stop(cancel)?;
    names.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    Ok(Scanned {
        selected,
        names,
        directory,
    })
}

#[cfg(unix)]
fn read(
    found: &Scanned,
    index: usize,
    remaining: usize,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String, &'static str> {
    let (name, device, inode) = found.names.get(index).ok_or("entry_unavailable")?;
    read_regular_text(&found.directory, name, Some((*device, *inode)), remaining, MAX_FILE_BYTES, cancel)
}

/// A literal file named by an approved evidence contract, never a glob.
/// This accepts only ordinary filename components, not hidden or sensitive names.
pub fn valid_evidence_path(path: &str) -> bool {
    !path.is_empty() && path.len() <= 192 && path.split('/').count() <= 12
        && path.split('/').all(valid_name)
}

/// Read exactly one bounded, workspace-relative ordinary file. Callers must
/// first admit the native read for this exact path, including hook/permission
/// policy. This primitive is NOT a model tool and has no permission of its own.
pub fn read_evidence_text(workspace: &crate::Workspace, path: &str, cancel: &tokio_util::sync::CancellationToken) -> Result<String, &'static str> {
    if cancel.is_cancelled() { return Err("cancelled"); }
    if !valid_evidence_path(path) {
        return Err("invalid_evidence_path");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        const LIMIT: usize = 256 * 1024;
        // If the root itself was replaced, an old directory descriptor is no
        // longer proof about the workspace the user sees at that path.
        let root = workspace.open_bounded_directory(".").map_err(|_| "workspace_unavailable")?
            .metadata().map_err(|_| "workspace_unavailable")?;
        let visible = std::fs::symlink_metadata(workspace.root()).map_err(|_| "workspace_unavailable")?;
        if !visible.is_dir() || root.dev() != visible.dev() || root.ino() != visible.ino() {
            return Err("workspace_changed");
        }
        let (parent, name) = path.rsplit_once('/').unwrap_or((".", path));
        let directory = workspace.open_bounded_directory(parent).map_err(|_| "directory_unavailable")?;
        read_regular_text(&directory, name, None, LIMIT, LIMIT, cancel)
    }
    #[cfg(not(unix))]
    {
        let _ = workspace;
        Err("unsupported_platform")
    }
}

#[cfg(unix)]
fn read_regular_text(
    directory: &std::fs::File,
    name: &str,
    expected: Option<(u64, u64)>,
    remaining: usize,
    file_cap: usize,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String, &'static str> {
    use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, statat};
    use std::io::Read;

    stop(cancel)?;
    // Reject special files without opening them, then recheck the opened fd.
    let stat = statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|_| "entry_unavailable")?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err("not_regular_file");
    }
    let fd = openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| "read_unavailable")?;
    let actual = fstat(&fd).map_err(|_| "read_unavailable")?;
    if actual.st_nlink != 1
        || stat.st_dev != actual.st_dev
        || stat.st_ino != actual.st_ino
        || expected.is_some_and(|identity| identity != (actual.st_dev as u64, actual.st_ino as u64)) {
        return Err("aliased_or_changed_file");
    }
    let mut file = std::fs::File::from(fd);
    let meta = file.metadata().map_err(|_| "read_unavailable")?;
    if !meta.is_file() {
        return Err("not_regular_file");
    }
    let limit = file_cap.min(remaining);
    let limit_reason = if limit == file_cap {
        "file_limit"
    } else {
        "total_io_limit"
    };
    if meta.len() > limit as u64 {
        return Err(limit_reason);
    }
    let mut data = Vec::with_capacity(limit + 1);
    let mut chunk = [0u8; 1024];
    while data.len() <= limit {
        stop(cancel)?;
        let room = (limit + 1 - data.len()).min(chunk.len());
        let n = match file.read(&mut chunk[..room]) {
            Ok(n) => n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err("read_unavailable"),
        };
        if n == 0 {
            break;
        }
        data.extend_from_slice(&chunk[..n]);
    }
    stop(cancel)?;
    if data.len() > limit {
        return Err(limit_reason);
    }
    let after = file.metadata().map_err(|_| "read_unavailable")?;
    use std::os::unix::fs::MetadataExt;
    if after.nlink() != 1 || after.len() != data.len() as u64 || after.len() != meta.len()
        || after.mtime() != meta.mtime() || after.mtime_nsec() != meta.mtime_nsec()
        || after.ctime() != meta.ctime() || after.ctime_nsec() != meta.ctime_nsec()
    {
        return Err("file_changed_during_read");
    }
    if data.contains(&0) {
        return Err("not_utf8_text");
    }
    String::from_utf8(data).map_err(|_| "not_utf8_text")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    fn scoped(dir: &str) -> Selection {
        Selection::parse(&json!({"directory":dir,"suffixes":[".txt"]}).to_string()).unwrap()
    }
    #[test]
    fn rejects_bad_paths_and_selectors_before_traversal() {
        for path in [
            "/tmp",
            "../scope",
            "one/../two",
            "one//two",
            "x\\y",
            " x",
            ".git",
            "one/two/three/four/five",
        ] {
            assert!(
                Selection::parse(&json!({"directory":path,"suffixes":[".txt"]}).to_string())
                    .is_err()
            );
        }
        for suffix in ["", "*", ".*", ".txt*", ".txt/.md", "."] {
            assert!(
                Selection::parse(&json!({"directory":".","suffixes":[suffix]}).to_string())
                    .is_err()
            );
        }
        assert!(matches!(
            Selection::parse(&format!(
                r#"{{"directory":"{}","suffixes":[".txt"]}}"#,
                "x".repeat(2_048)
            )),
            Err("arguments_limit")
        ));
    }

    #[test]
    fn shallow_scope_uses_strict_regular_handles() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path();
        std::fs::create_dir_all(p.join("data/nested")).unwrap();
        for (path, text) in [
            ("data/b.txt", "b\n"),
            ("data/a.txt", "a\n"),
            ("data/excluded.md", "control\n"),
            ("data/nested/child.txt", "nested\n"),
            ("data/.hidden.txt", "hidden\n"),
        ] {
            std::fs::write(p.join(path), text).unwrap();
        }
        let ws = crate::Workspace::open_unscoped(p).unwrap();
        let cancel = CancellationToken::new();
        let found = scan(&ws, scoped("data"), &cancel).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found.path(0), "data/a.txt");
        assert_eq!(found.path(1), "data/b.txt");
        assert_eq!(read(&found, 0, MAX_IO_BYTES, &cancel).unwrap(), "a\n");
        assert_eq!(read(&found, 0, 1, &cancel), Err("total_io_limit"));
        cancel.cancel();
        assert_eq!(read(&found, 1, MAX_IO_BYTES, &cancel), Err("cancelled"));
    }

    #[test]
    fn fails_closed_on_ignored_linked_or_protected_paths() {
        let outer = tempfile::tempdir().unwrap();
        let p = outer.path().join("scope");
        std::fs::create_dir(&p).unwrap();
        std::fs::write(outer.path().join("sibling.txt"), "outside\n").unwrap();
        let ws = crate::Workspace::open_unscoped(&p).unwrap();
        let c = CancellationToken::new();
        let check = |reason| assert_eq!(scan(&ws, scoped("."), &c).err(), Some(reason));
        std::fs::write(outer.path().join(".ignore"), "sibling.txt\n").unwrap();
        check("ignore_policy_requires_ordinary_tools");
        std::fs::remove_file(outer.path().join(".ignore")).unwrap();
        std::os::unix::fs::symlink(outer.path().join("sibling.txt"), p.join("linked.txt")).unwrap();
        check("not_regular_file");
        std::fs::remove_file(p.join("linked.txt")).unwrap();
        std::os::unix::fs::symlink(outer.path(), p.join("linked")).unwrap();
        assert_eq!(
            scan(&ws, scoped("linked"), &c).err(),
            Some("directory_unavailable")
        );
        std::fs::remove_file(p.join("linked")).unwrap();
        std::fs::write(p.join("project-secrets.txt"), "not evidence\n").unwrap();
        check("protected_or_ambiguous_path");
    }

    #[test]
    fn scan_match_and_file_limits_are_honest() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path();
        let ws = crate::Workspace::open(p).unwrap();
        let c = CancellationToken::new();
        assert!(scan(&ws, scoped("."), &c).unwrap().is_empty());
        for (cap, suffix, reason) in [
            (MAX_FILES, "txt", "match_limit"),
            (MAX_ENTRIES, "md", "scan_limit"),
        ] {
            for i in 0..=cap {
                std::fs::write(p.join(format!("r{i}.{suffix}")), "").unwrap();
            }
            assert_eq!(scan(&ws, scoped("."), &c).err(), Some(reason));
            for i in 0..=cap {
                std::fs::remove_file(p.join(format!("r{i}.{suffix}"))).unwrap();
            }
        }
        let file = p.join("a.txt");
        std::fs::write(&file, vec![b'x'; MAX_FILE_BYTES + 1]).unwrap();
        let s = scan(&ws, scoped("."), &c).unwrap();
        assert_eq!(read(&s, 0, MAX_IO_BYTES, &c), Err("file_limit"));
        std::fs::write(&file, [0xff]).unwrap();
        assert_eq!(read(&s, 0, MAX_IO_BYTES, &c), Err("not_utf8_text"));
        std::fs::rename(&file, p.join("replaced.md")).unwrap();
        std::fs::write(&file, "new").unwrap();
        assert_eq!(
            read(&s, 0, MAX_IO_BYTES, &c),
            Err("aliased_or_changed_file")
        );
    }
}
