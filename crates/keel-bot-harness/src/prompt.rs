use keel_core::{
    ProjectInstructions, SYSTEM_PROMPT_SEPARATOR, default_working_rules, effective_system_prompt,
};
use keel_llm_types::Message;
use keel_optmem::WakeView;

use crate::profile::BotProfile;

pub const BOT_MEMORY_WAKE_TAG: &str = "bot_memory_wake";
pub const BOT_MEMORY_WAKE_UPDATE_TAG: &str = "bot_memory_wake_update";

const OPTMEM_BOT_INSTRUCTIONS: &str = "\
## Long-Term Memory (OptMem)

You have permanent, cross-thread memory that survives clearing or compacting this conversation.
Your wake memory (`<bot_memory_wake>`) is automatically injected for you—you do not need to call a wake or nap command.

- `bot_note`: Record a single concise line (max 280 UTF-8 bytes) whenever you learn a durable user preference, fact, decision, constraint, or outcome worth keeping. Do not note redundant facts.
- `bot_recall`: Search every raw memory ever recorded with a case-insensitive regex when summaries miss exact names, dates, commands, or details.
- `bot_zoom`: Open a compressed `#lo-hi` summary block from wake memory into its two halves toward raw entries.
- `bot_forget`: Invalidate a flawed `#lo-hi` summary so background compression rebuilds it cleanly (raw logs are never deleted).";

/// Builds the static system prompt prefix for a bot (identity, prompt, anti-jobs,
/// optional working rules, optional workspace instructions, and OptMem usage guide).
pub fn build_bot_base_system_prompt(
    profile: &BotProfile,
    include_working_rules: bool,
    workspace_instructions: Option<&ProjectInstructions>,
) -> String {
    let mut identity = format!("You are {}, a specialized Keel bot.", profile.name.trim());
    if !profile.tagline.trim().is_empty() {
        identity.push_str(&format!("\nRole: {}", profile.tagline.trim()));
    }
    if !profile.system_prompt.trim().is_empty() {
        identity.push_str("\n\n");
        identity.push_str(profile.system_prompt.trim());
    }
    if !profile.anti_jobs.is_empty() {
        identity.push_str("\n\n## Anti-jobs (never do these)\n");
        for rule in &profile.anti_jobs {
            identity.push_str("- ");
            identity.push_str(rule.trim());
            identity.push('\n');
        }
    }

    let mut prompt = if include_working_rules {
        effective_system_prompt(Some(identity.trim()), Some(default_working_rules()))
            .unwrap_or(identity)
    } else {
        identity.trim().to_owned()
    };

    if let Some(rendered) = workspace_instructions.and_then(ProjectInstructions::render) {
        prompt = effective_system_prompt(Some(&prompt), Some(&rendered)).unwrap_or(prompt);
    }

    effective_system_prompt(Some(&prompt), Some(OPTMEM_BOT_INSTRUCTIONS)).unwrap_or(prompt)
}

/// Renders the initial `<bot_memory_wake>` block appended to `session.system`.
pub fn format_wake_block(wake: &WakeView) -> String {
    render_tagged_wake(BOT_MEMORY_WAKE_TAG, wake)
}

/// Renders a `<bot_memory_wake_update>` message pushed on resume when memory changed.
pub fn format_wake_update(wake: &WakeView) -> String {
    render_tagged_wake(BOT_MEMORY_WAKE_UPDATE_TAG, wake)
}

fn render_tagged_wake(tag: &str, wake: &WakeView) -> String {
    let body = if wake.total_entries == 0 {
        "No memories recorded yet.".to_owned()
    } else {
        wake.rendered.clone()
    };
    format!(
        "<{tag} entries=\"{}\" generation=\"{}\">\n{}\n</{tag}>",
        wake.total_entries, wake.generation, body
    )
}

pub(crate) fn has_wake_in_system(system: Option<&str>) -> bool {
    system.is_some_and(|s| parse_tag_state(s, BOT_MEMORY_WAKE_TAG).is_some())
}

/// Returns the `(entries, generation)` from the newest wake block present in
/// `history` or `system`, so unchanged resumes skip emitting redundant messages
/// and preserve prompt-prefix caching.
pub(crate) fn last_wake_state(system: Option<&str>, history: &[Message]) -> Option<(u64, u64)> {
    for msg in history.iter().rev() {
        let text = msg.text();
        if let Some(state) = parse_tag_state(&text, BOT_MEMORY_WAKE_UPDATE_TAG) {
            return Some(state);
        }
    }
    system.and_then(|s| parse_tag_state(s, BOT_MEMORY_WAKE_TAG))
}

/// Appends `block` after a clean separator unless already present.
pub(crate) fn append_system_block(system: &mut Option<String>, block: &str) {
    let block = block.trim();
    if block.is_empty() {
        return;
    }
    *system = Some(match system.take() {
        Some(existing) if !existing.trim().is_empty() => {
            format!("{}{SYSTEM_PROMPT_SEPARATOR}{block}", existing.trim_end())
        }
        _ => block.to_owned(),
    });
}

fn parse_tag_state(text: &str, tag: &str) -> Option<(u64, u64)> {
    let prefix = format!("<{tag} ");
    let start = text.rfind(&prefix)?;
    let rest = &text[start + prefix.len()..];
    let end = rest.find('>')?;
    let attrs = &rest[..end];
    let entries = parse_attr_u64(attrs, "entries")?;
    let generation = parse_attr_u64(attrs, "generation")?;
    Some((entries, generation))
}

fn parse_attr_u64(attrs: &str, name: &str) -> Option<u64> {
    let needle = format!("{name}=\"");
    let idx = attrs.find(&needle)?;
    let tail = &attrs[idx + needle.len()..];
    let close = tail.find('"')?;
    tail[..close].parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use keel_optmem::{BlockRange, WakeLine};

    fn sample_wake(entries: u64, generation: u64) -> WakeView {
        WakeView {
            total_entries: entries,
            generation,
            lines: vec![WakeLine {
                range: BlockRange { lo: 0, hi: 1 },
                date: Some("2026-11-27".to_owned()),
                text: "hello".to_owned(),
                is_summary: false,
                is_pending: false,
            }],
            missing_blocks: Vec::new(),
            pending_naps: 0,
            truncated_uncompressed: 0,
            rendered: "#0 2026-11-27 hello".to_owned(),
        }
    }

    #[test]
    fn base_prompt_includes_identity_anti_jobs_and_optmem_rules() {
        let profile = BotProfile::new("scout", "Scout", "/tmp/scout")
            .with_tagline("Fast repo triage")
            .with_system_prompt("Keep answers to three bullets.")
            .with_anti_jobs(["never edit code without asking"]);
        let prompt = build_bot_base_system_prompt(&profile, true, None);
        assert!(prompt.contains("You are Scout, a specialized Keel bot."));
        assert!(prompt.contains("Role: Fast repo triage"));
        assert!(prompt.contains("Keep answers to three bullets."));
        assert!(prompt.contains("never edit code without asking"));
        assert!(prompt.contains("bot_note"));
        assert!(!prompt.contains("You are keel, a coding agent."));
    }

    #[test]
    fn wake_state_parses_from_system_and_update_messages() {
        let sys = format_wake_block(&sample_wake(3, 5));
        assert_eq!(last_wake_state(Some(&sys), &[]), Some((3, 5)));

        let update = Message::user(format_wake_update(&sample_wake(6, 9)));
        assert_eq!(last_wake_state(Some(&sys), &[update]), Some((6, 9)));
    }
}
