use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::OptMemError;

/// Fixed width (bytes, including trailing `\n`) of every record in `LOG.txt`.
pub const LOG_REC: usize = 320;

/// Fixed width (bytes, including trailing `\n`) of every record in `TREE/<size>`.
pub const TREE_REC: usize = 288;

/// Blocks up to this size compress directly from raw `LOG.txt` rows; larger
/// blocks merge two half-sized `TREE/` summaries.
pub const RAW_MAX: u64 = 16;

/// Default number of lines rendered by `wake`.
pub const DEFAULT_WAKE_LINES: usize = 96;

/// Default UTF-8 byte ceiling for a single note or summary line.
pub const DEFAULT_ENTRY_CHARS: usize = 280;

/// Default output byte ceiling for `recall`.
pub const DEFAULT_PART_CHARS: usize = 20_000;

/// Default line ceiling for paginated output.
pub const DEFAULT_PART_LINES: usize = 500;

/// Hard upper bound for `entry_chars` so entries fit inside both `LOG_REC`
/// (with `#<id> YYYY-MM-DD ` prefix + `\n`) and `TREE_REC` (with `\n`).
pub const MAX_ENTRY_CHARS: usize = 280;

/// Tuning knobs for an [`crate::OptMemStore`], compatible with OptMem's `config` file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptMemConfig {
    pub wake_lines: usize,
    pub entry_chars: usize,
    pub part_chars: usize,
    pub part_lines: usize,
}

impl Default for OptMemConfig {
    fn default() -> Self {
        Self {
            wake_lines: DEFAULT_WAKE_LINES,
            entry_chars: DEFAULT_ENTRY_CHARS,
            part_chars: DEFAULT_PART_CHARS,
            part_lines: DEFAULT_PART_LINES,
        }
    }
}

impl OptMemConfig {
    pub fn validate(&self) -> Result<(), OptMemError> {
        if self.wake_lines == 0 {
            return Err(OptMemError::InvalidConfig(
                "WAKE_LINES must be at least 1".to_owned(),
            ));
        }
        if self.entry_chars == 0 || self.entry_chars > MAX_ENTRY_CHARS {
            return Err(OptMemError::InvalidConfig(format!(
                "ENTRY_CHARS must be in 1..={MAX_ENTRY_CHARS}, got {}",
                self.entry_chars
            )));
        }
        if self.part_chars == 0 {
            return Err(OptMemError::InvalidConfig(
                "PART_CHARS must be at least 1".to_owned(),
            ));
        }
        if self.part_lines == 0 {
            return Err(OptMemError::InvalidConfig(
                "PART_LINES must be at least 1".to_owned(),
            ));
        }
        Ok(())
    }

    /// Reads overrides from `<memory_dir>/config` on top of `base` when present.
    pub(crate) fn load_with_base(dir: &Path, base: &Self) -> Result<Self, OptMemError> {
        let path = dir.join("config");
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(OptMemError::Symlink(path));
            }
            Ok(meta) if !meta.is_file() => {
                return Err(OptMemError::NotAFile(path));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(base.clone()),
            Err(err) => return Err(OptMemError::Io { path, source: err }),
        }

        let raw = fs::read_to_string(&path).map_err(|source| OptMemError::Io {
            path: path.clone(),
            source,
        })?;
        let mut cfg = base.clone();
        for (idx, raw_line) in raw.lines().enumerate() {
            let line_no = idx + 1;
            let stripped = raw_line.split('#').next().unwrap_or("").trim();
            if stripped.is_empty() {
                continue;
            }
            let Some((k, v)) = stripped.split_once('=') else {
                continue;
            };
            let key = k.trim().to_ascii_uppercase();
            let val_str = v.trim();
            let val: usize = val_str.parse().map_err(|_| {
                OptMemError::InvalidConfig(format!(
                    "{} line {line_no}: `{key}` must be a positive integer, got `{val_str}`",
                    path.display()
                ))
            })?;
            match key.as_str() {
                "WAKE_LINES" => cfg.wake_lines = val,
                "ENTRY_CHARS" => cfg.entry_chars = val,
                "PART_CHARS" => cfg.part_chars = val,
                "PART_LINES" => cfg.part_lines = val,
                other => {
                    return Err(OptMemError::InvalidConfig(format!(
                        "{} line {line_no}: unknown config key `{other}`",
                        path.display()
                    )));
                }
            }
        }
        cfg.validate()?;
        Ok(cfg)
    }

    pub(crate) fn render_default_file(&self) -> String {
        format!(
            "# OptMem sizes for this bot memory.\n\
             WAKE_LINES = {}\n\
             ENTRY_CHARS = {}\n\
             PART_CHARS = {}\n\
             PART_LINES = {}\n",
            self.wake_lines, self.entry_chars, self.part_chars, self.part_lines
        )
    }
}
