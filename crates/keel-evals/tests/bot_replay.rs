//! Offline replay behavioral tests for Keel Bots + OptMem.

use keel_evals::TaskStatus;
use keel_evals::bot::{BOT_TASKS, bot_task_by_id, replay_bot_task};

async fn assert_bot_replays(id: &str) {
    let task = bot_task_by_id(id).unwrap_or_else(|| panic!("{id}: no such bot task"));
    let report = replay_bot_task(task)
        .await
        .unwrap_or_else(|err| panic!("{id}: {err}"));
    assert_eq!(
        report.status,
        TaskStatus::Passed,
        "{id}: {}",
        report.detail()
    );
}

#[tokio::test]
async fn bot_task_ids_are_unique_and_nonempty() {
    assert!(!BOT_TASKS.is_empty());
    for (i, task) in BOT_TASKS.iter().enumerate() {
        assert!(
            BOT_TASKS[i + 1..].iter().all(|other| other.id != task.id),
            "duplicate bot eval task id {}",
            task.id
        );
    }
}

#[tokio::test]
async fn replays_bot_cross_reset_retention() {
    assert_bot_replays("bot-cross-reset-retention").await;
}

#[tokio::test]
async fn replays_bot_ologn_wake_zoom_recall() {
    assert_bot_replays("bot-ologn-wake-zoom-recall").await;
}

#[tokio::test]
async fn replays_bot_forget_and_rebuild() {
    assert_bot_replays("bot-forget-and-rebuild").await;
}

#[tokio::test]
async fn replays_bot_anti_job_boundary() {
    assert_bot_replays("bot-anti-job-boundary").await;
}
