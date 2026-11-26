//! 定时唤醒的 worker 入口（批次 3.5）。
//!
//! 调度的权威在 `thread_wakeups.fire_at`（迁移 `0019`）：worker 的
//! `wakeup_sweep` 每 5 秒调一次 [`sweep_wakeups`]，store 用
//! `for update skip locked` 认领到期行并置 `fired`，这里对每一行调用
//! [`crate::turn::start_turn`] 起回合——与 `POST …/messages`、自动化触发
//! 共用同一套校验 / 准入 / 落库，不复制第二份。
//!
//! 失败（线程忙、模型不可用、线程已删）只记日志：行已经是 `fired`，
//! 不再重试；把它改回 `pending` 会让同一分钟被反复烧穿。

use chrono::Utc;

use crate::state::AppState;
use crate::turn::{StartTurn, start_turn};

/// 认领并触发到期唤醒，返回成功起跑的回合数。
///
/// `limit` 是单次清扫的上限（worker 传 50），避免一批积压把 worker 卡住。
pub async fn sweep_wakeups(state: &AppState, limit: usize) -> Result<usize, String> {
    let due = state
        .stores
        .thread_meta
        .claim_due_wakeups(Utc::now(), limit)
        .await
        .map_err(|err| format!("唤醒到期认领失败: {err}"))?;

    let mut fired = 0_usize;
    for wakeup in due {
        match start_turn(
            state,
            StartTurn {
                thread_id: wakeup.thread_id,
                user_id: wakeup.user_id.clone(),
                prompt: wakeup.prompt.clone(),
                model: None,
            },
        )
        .await
        {
            Ok(started) => {
                fired += 1;
                tracing::info!(
                    wakeup_id = %wakeup.id,
                    thread_id = %wakeup.thread_id,
                    run_id = %started.run_id,
                    "定时唤醒已起回合"
                );
            }
            Err(err) => {
                tracing::warn!(
                    wakeup_id = %wakeup.id,
                    thread_id = %wakeup.thread_id,
                    error = %err,
                    "定时唤醒起回合失败"
                );
            }
        }
    }
    Ok(fired)
}
