//! Session loop, route resolution and event assembly.
//!
//! Dependency rule: this is the top of the provider stack. Types, protocols and
//! routes flow upward into it; nothing here leaks into them.

pub mod assemble;
pub mod budget;
pub mod builder;
mod code_mode;
pub mod compact;
pub mod hooks;
pub mod instructions;
pub mod prompt;
pub mod run;
pub mod session;
pub mod skills;
pub mod store;
pub mod subagent;
pub mod test_loop;
mod timing;
pub mod tokens;
pub mod working_memory;

pub use assemble::{Assembler, Turn};
pub use budget::{
    BudgetConfig, PhaseProgress, PrematureReason, ProgressCounters, ProgressPhase,
    RESERVE_PROMPT_PREFIX, STALL_PROMPT_PREFIX, StallDetail, StallSignal,
};
pub use builder::{build_openai_codex_route, build_route};
pub use code_mode::{ScriptToolRecord, ToolMode};
pub use compact::{
    COMPACT_USER_MESSAGE_MAX_TOKENS, COMPACTION_PROMPT, CompactionReason, CompactionStats,
    SUMMARY_MAX_OUTPUT_TOKENS, SUMMARY_MIN_OUTPUT_TOKENS, SUMMARY_PREFIX, compacted_view,
    compacted_view_with_budget, is_verbatim_user_message, summary_message, summary_output_budget,
    user_message_budget,
};
pub use hooks::HookConfig;
pub use instructions::{
    DEFAULT_MAX_BYTES as DEFAULT_INSTRUCTIONS_MAX_BYTES, InstructionFile, InstructionScope,
    ProjectInstructions,
};
pub use prompt::{
    DEFAULT_SYSTEM_PROMPT, PLAN_MODE_OFF_NOTICE, PLAN_MODE_PROMPT, PLAN_MODE_PROMPT_WITH_BASH,
    SYSTEM_PROMPT_SEPARATOR, default_working_rules, effective_system_prompt, plan_mode_prompt,
};
pub use run::{Harness, RunEvent, RunOutcome, RunStop, short_limits};
pub use session::{Session, SessionSink, StepOutcome};
pub use skills::{LoadedSkill, Skill, SkillCatalog, SkillError, SkillTool};
pub use store::{
    CompactionRecord, LOG_VERSION, SessionLog, SessionMeta, SessionSummary, StoreError,
    SubagentLogRecord,
};
pub use subagent::{
    AGENT_TOOL_NAME, AgentTool, DEFAULT_MAX_CONCURRENT, DEFAULT_MAX_DEPTH,
    DEFAULT_SUBAGENT_TIMEOUT, FRESH_AGENT_NAME, MAX_RESULT_CHARS, MAX_SPAWN_TASKS,
    MAX_SUBAGENT_DEPTH, SPAWN_TOOL_NAME, SpawnTask, SubagentCatalog, SubagentConfig,
    SubagentDefinition, SubagentEvent, SubagentSource, SubagentStopper, WorkspaceIsolation,
};
pub use test_loop::{
    TestOutcome, TestRun, TestStatus, VERIFY_PROMPT_PREFIX, is_test_command, parse_test_output,
    test_command, verification_prompt,
};
pub use timing::{TimingPhase, TimingProbe, TimingSample};
pub use tokens::{
    estimate_message_tokens, estimate_messages_tokens, estimate_request_input_tokens,
    estimate_text_tokens, estimate_tools_tokens,
};
pub use working_memory::{
    CommandFact, Decision, MAX_COMMANDS, MAX_FILES, MAX_WORKING_MEMORY_TOKENS, MemoryStats,
    NarrativeMemory, ObservedFacts, ParsedSummary, PlanStep, WORKING_MEMORY_FOOTER,
    WORKING_MEMORY_HEADER, WorkingMemory, parse_summary,
};
