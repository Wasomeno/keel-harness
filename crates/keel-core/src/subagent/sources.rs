//! Bounded source pointers for incomplete read-only handoffs.

use std::collections::{HashSet, VecDeque};
use std::path::{Component, Path};

const MAX_LOCATIONS: usize = 8;
const MAX_PATH_BYTES: usize = 240;
const MAX_MATCHES_PER_SEARCH: usize = 4;

#[derive(Debug, Default)]
pub(crate) struct SourceLocations {
    recent: VecDeque<Location>,
}

#[derive(Debug)]
struct Location {
    path: String,
    line: u32,
}

impl SourceLocations {
    pub(crate) fn observe(&mut self, root: &Path, name: &str, args: &str, output: &str) {
        match name {
            "read" => {
                let Ok(args) = serde_json::from_str::<serde_json::Value>(args) else {
                    return;
                };
                // An empty or out-of-range read is not source evidence.
                if let Some(path) = args.get("path").and_then(serde_json::Value::as_str)
                    && let Some(line) = output
                        .lines()
                        .next()
                        .and_then(|row| row.split_once('→'))
                        .and_then(|(number, _)| positive_line(number.trim()))
                {
                    self.remember(root, path, line);
                }
            }
            "search" => {
                let mut paths = HashSet::new();
                for (path, line) in output
                    .lines()
                    .filter_map(search_location)
                    .filter(|(path, _)| paths.insert(*path))
                    .take(MAX_MATCHES_PER_SEARCH)
                {
                    self.remember(root, path, line);
                }
            }
            _ => {}
        }
    }

    fn remember(&mut self, root: &Path, path: &str, line: u32) {
        let path = Path::new(path);
        let path = if path.is_absolute() {
            let Ok(relative) = path.strip_prefix(root) else {
                return;
            };
            relative
        } else {
            path
        };
        // Keep only workspace-relative paths without control characters.
        if !path
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir))
        {
            return;
        }
        let path = path.strip_prefix(".").unwrap_or(path);
        let Some(path) = path.to_str().filter(|path| {
            !path.is_empty() && path.len() <= MAX_PATH_BYTES && !path.chars().any(char::is_control)
        }) else {
            return;
        };
        let location = Location {
            path: path.into(),
            line,
        };
        self.recent.retain(|item| item.path != location.path);
        if self.recent.len() == MAX_LOCATIONS {
            self.recent.pop_front();
        }
        self.recent.push_back(location);
    }

    pub(crate) fn render(&self) -> Option<String> {
        if self.recent.is_empty() {
            return None;
        }
        let mut out = String::from("Partial source locations (not a final conclusion):");
        for location in self.recent.iter().rev() {
            out.push_str("\n- ");
            out.push_str(&location.path);
            out.push(':');
            out.push_str(&location.line.to_string());
        }
        Some(out)
    }
}

fn positive_line(text: &str) -> Option<u32> {
    text.parse::<u32>().ok().filter(|line| *line > 0)
}

fn search_location(row: &str) -> Option<(&str, u32)> {
    // `search` emits path:number:text for matches. Ignore context and footer.
    let (path, remainder) = row.split_once(':')?;
    let (number, _) = remainder.split_once(':')?;
    Some((path, positive_line(number)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evidence_is_bounded_deduplicated_and_contains_no_file_contents() {
        let root = Path::new("/workspace");
        let mut evidence = SourceLocations::default();
        for i in 1..=20 {
            evidence.observe(root, "search", "{}", &format!("file{i}.ts:{i}:raw content"));
        }
        evidence.observe(root, "search", "{}", "file20.ts:20:raw content\n../outside.ts:1:raw content\n/elsewhere/hidden.ts:8:raw content");
        evidence.observe(
            root,
            "read",
            r#"{"path":"./file20.ts"}"#,
            "    20→raw content",
        );
        let rendered = evidence.render().unwrap();
        assert_eq!(rendered.lines().count(), MAX_LOCATIONS + 1);
        assert_eq!(rendered.matches("file20.ts:20").count(), 1);
        assert!(!rendered.contains("file12.ts:12\n"));
        assert!(
            !rendered.contains("outside")
                && !rendered.contains("hidden")
                && !rendered.contains("raw content")
        );
    }
}
