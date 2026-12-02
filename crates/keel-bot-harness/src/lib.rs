//! Dedicated bot runtime harness built on `keel-core`, `keel-optmem`, and `keel-tools`.
//!
//! Regular coding chats continue using [`keel_core::Harness`] directly.
//! [`BotHarness`] wraps it with persistent bot identity (`system_prompt`,
//! `anti_jobs`), isolated per-bot OptMem memory (`bot_note`, `bot_recall`,
//! `bot_zoom`, `bot_forget`), automatic O(log N) `wake` context injection,
//! and asynchronous `one_shot` `nap` tree compression.

pub mod harness;
pub mod nap;
pub mod profile;
pub mod prompt;

pub use harness::{BotEvent, BotHarness, BotRunOutcome};
pub use nap::{NapDrainOutcome, NapEvent, RouteNapSummarizer};
pub use profile::{BotHarnessConfig, BotProfile, NapMode};
pub use prompt::{
    BOT_MEMORY_WAKE_TAG, BOT_MEMORY_WAKE_UPDATE_TAG, build_bot_base_system_prompt,
    format_wake_block, format_wake_update,
};
