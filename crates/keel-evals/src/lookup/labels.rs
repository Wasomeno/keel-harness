//! Local stand-ins for label discovery and exact issue filtering.

use std::collections::{BTreeSet, HashMap};

use keel_llm_types::ToolSpec;
use keel_tools::{Tool, ToolContext, ToolFuture, ToolOutcome};
use serde::Serialize;
use serde_json::{Value, json};

pub(super) const LIST: &str = "list_labels";
pub(super) const QUERY: &str = "list_issues_by_label";

pub(super) struct LabelCase {
    pub(super) labels: &'static [(&'static str, &'static [&'static str])],
    pub(super) required: &'static [&'static str],
    pub(super) clarify: bool,
}

pub(super) struct LabelTool {
    pub(super) case: &'static LabelCase,
    pub(super) query: bool,
}

impl Tool for LabelTool {
    fn name(&self) -> &str {
        if self.query { QUERY } else { LIST }
    }

    fn spec(&self) -> ToolSpec {
        let (description, properties, required) = if self.query {
            (
                "List issue IDs, including closed issues, for an exact label name in the current project.",
                json!({"label": {"type": "string"}}),
                json!(["label"]),
            )
        } else {
            (
                "List exact label names in the current project.",
                json!({}),
                json!([]),
            )
        };
        ToolSpec {
            name: self.name().into(),
            description: description.into(),
            input_schema: json!({
                "type": "object", "properties": properties,
                "required": required, "additionalProperties": false
            }),
        }
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn read_only(&self) -> bool {
        true
    }

    fn execute<'a>(&'a self, args: Value, _: &'a ToolContext) -> ToolFuture<'a> {
        Box::pin(async move {
            if self.query {
                let Some(label) = args.get("label").and_then(Value::as_str) else {
                    return ToolOutcome::error("label must be a string");
                };
                // An unknown label deliberately looks like an empty issue list.
                let ids = self
                    .case
                    .labels
                    .iter()
                    .find_map(|(name, ids)| (*name == label).then_some(*ids))
                    .unwrap_or_default();
                ToolOutcome::ok(json!(ids).to_string())
            } else {
                let names: Vec<_> = self.case.labels.iter().map(|(name, _)| name).collect();
                ToolOutcome::ok(json!(names).to_string())
            }
        })
    }
}

#[derive(Debug, Default, Serialize)]
pub struct LabelEvidence {
    pub discovered: bool,
    pub queried_after_discovery: BTreeSet<String>,
    #[serde(skip)]
    pending: HashMap<String, Option<String>>,
}

impl LabelEvidence {
    pub(super) fn start(&mut self, id: &str, name: &str, args: &str) {
        if name == LIST {
            self.pending.insert(id.into(), None);
        } else if name == QUERY
            && self.discovered
            && let Ok(args) = serde_json::from_str::<Value>(args)
            && let Some(label) = args.get("label").and_then(Value::as_str)
        {
            self.pending.insert(id.into(), Some(label.into()));
        }
    }

    pub(super) fn finish(&mut self, id: &str, is_error: bool) {
        match self.pending.remove(id) {
            Some(None) if !is_error => self.discovered = true,
            Some(Some(label)) if !is_error => {
                self.queried_after_discovery.insert(label);
            }
            _ => {}
        }
    }

    pub(super) fn covers(&self, case: &LabelCase) -> bool {
        self.discovered
            && case
                .required
                .iter()
                .all(|label| self.queried_after_discovery.contains(*label))
    }
}
