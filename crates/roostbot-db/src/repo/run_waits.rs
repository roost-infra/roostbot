//! `run_waits`：父 run 等子 run 终态（issue #81）。
//!
//! 语义见迁移 `0047_run_waits.sql` 与 `docs/adr/0022-run-park-on-subagent.md`。
//! 这一层只搬事实，不做"唤醒"决策：
//!
//! - [`RunWaitRepo::record`]：park 时落依赖行（同一个 parent run 幂等）；
//! - [`RunWaitRepo::ready_by_child_run`]：子 run 收口时把等待置 `ready`；
//! - [`RunWaitRepo::claim`]：waker 的条件 UPDATE 认领（`for update skip locked`），
//!   多进程同时扫只有一个人拿到同一行；
//! - [`RunWaitRepo::finish`] / [`RunWaitRepo::release`]：续跑成功 / 起跑失败。
//!
//! 认领条件包含 `deadline_at <= now`：子代理一直不结束也会在工具超时后被唤醒，
//! 结果按 `timed_out` 注入，与旧的进程内 `wait_agent` 语义一致。

use chrono::{DateTime, TimeDelta, Utc};
use roostbot_core::{RunId, ThreadId, TurnId};
use serde_json::Value;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

/// 扫描 / 认领时用的行快照。
#[derive(Debug, Clone, FromRow)]
pub struct RunWaitRow {
    pub id: Uuid,
    pub parent_run_id: Uuid,
    pub parent_thread_id: Uuid,
    pub parent_turn_id: Uuid,
    pub child_run_id: Uuid,
    pub child_thread_id: Uuid,
    pub agent_name: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub tool_args: Value,
    pub deadline_at: DateTime<Utc>,
    pub status: String,
    pub outcome: Option<String>,
    pub summary: Option<String>,
    pub available_at: DateTime<Utc>,
    pub claimed_at: Option<DateTime<Utc>>,
    pub claimed_by: Option<String>,
    pub resumed_run_id: Option<Uuid>,
}

impl RunWaitRow {
    #[must_use]
    pub fn parent_run(&self) -> RunId {
        RunId::from_uuid(self.parent_run_id)
    }

    #[must_use]
    pub fn parent_thread(&self) -> ThreadId {
        ThreadId::from_uuid(self.parent_thread_id)
    }

    #[must_use]
    pub fn parent_turn(&self) -> TurnId {
        TurnId::from_uuid(self.parent_turn_id)
    }

    #[must_use]
    pub fn child_run(&self) -> RunId {
        RunId::from_uuid(self.child_run_id)
    }

    #[must_use]
    pub fn child_thread(&self) -> ThreadId {
        ThreadId::from_uuid(self.child_thread_id)
    }
}

/// `record` 的入参。
#[derive(Debug, Clone)]
pub struct NewRunWaitRow {
    pub parent_run_id: Uuid,
    pub parent_thread_id: Uuid,
    pub parent_turn_id: Uuid,
    pub child_run_id: Uuid,
    pub child_thread_id: Uuid,
    pub agent_name: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub tool_args: Value,
    pub deadline_at: DateTime<Utc>,
}

const COLUMNS: &str = "id, parent_run_id, parent_thread_id, parent_turn_id, child_run_id, \
     child_thread_id, agent_name, tool_call_id, tool_name, tool_args, deadline_at, status, \
     outcome, summary, available_at, claimed_at, claimed_by, resumed_run_id";

#[derive(Debug, Clone, Default)]
pub struct RunWaitRepo;

impl RunWaitRepo {
    /// 落一行等待。同一个 `parent_run_id` 重复调用返回已有行（park 只发生一次）。
    pub async fn record(
        pool: &PgPool,
        new: &NewRunWaitRow,
        now: DateTime<Utc>,
    ) -> Result<RunWaitRow, sqlx::Error> {
        let id = Uuid::now_v7();
        sqlx::query_as::<_, RunWaitRow>(&format!(
            "insert into run_waits \
             (id, parent_run_id, parent_thread_id, parent_turn_id, child_run_id, child_thread_id, \
              agent_name, tool_call_id, tool_name, tool_args, deadline_at, status, available_at, \
              created_at, updated_at) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, 'waiting', $12, $12, $12) \
             on conflict (parent_run_id) do update set updated_at = run_waits.updated_at \
             returning {COLUMNS}"
        ))
        .bind(id)
        .bind(new.parent_run_id)
        .bind(new.parent_thread_id)
        .bind(new.parent_turn_id)
        .bind(new.child_run_id)
        .bind(new.child_thread_id)
        .bind(&new.agent_name)
        .bind(&new.tool_call_id)
        .bind(&new.tool_name)
        .bind(&new.tool_args)
        .bind(new.deadline_at)
        .bind(now)
        .fetch_one(pool)
        .await
    }

    /// 子 run 收口：把指向它的 `waiting` 行置 `ready` 并写终态 / 摘要。
    ///
    /// 只动 `waiting`：已经被 waker 认领（`claimed`）的行不覆盖——认领方会在
    /// 唤醒时自己核对子 run 的终态。返回改到的行数（0 = 没有活跃等待）。
    pub async fn ready_by_child_run(
        pool: &PgPool,
        child_run_id: Uuid,
        outcome: &str,
        summary: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<u64, sqlx::Error> {
        let result = sqlx::query(
            "update run_waits set status = 'ready', outcome = $2, summary = $3, \
             available_at = $4, updated_at = $4 \
             where child_run_id = $1 and status = 'waiting'",
        )
        .bind(child_run_id)
        .bind(outcome)
        .bind(summary)
        .bind(now)
        .execute(pool)
        .await?;
        Ok(result.rows_affected())
    }

    /// 认领一条可唤醒的等待（条件 UPDATE + `skip locked`，多进程安全）。
    ///
    /// 可唤醒 = `available_at <= now` 且满足任一：
    /// - `ready`（子 run 已终态）；
    /// - `waiting` 且 `deadline_at <= now`（等待超时，结果按 timed_out）；
    /// - `claimed` 且认领时间早于 `stale_before`（认领进程死了，重新认领）。
    ///
    /// 返回 `None` = 这一轮没有可唤醒的行。
    pub async fn claim(
        pool: &PgPool,
        now: DateTime<Utc>,
        stale_before: DateTime<Utc>,
        worker: &str,
    ) -> Result<Option<RunWaitRow>, sqlx::Error> {
        sqlx::query_as::<_, RunWaitRow>(&format!(
            "with candidate as ( \
                 select id from run_waits \
                 where available_at <= $1 \
                   and (status = 'ready' \
                        or (status = 'waiting' and deadline_at <= $1) \
                        or (status = 'claimed' and claimed_at < $2)) \
                 order by created_at, id \
                 limit 1 \
                 for update skip locked \
             ) \
             update run_waits w set status = 'claimed', claimed_at = $1, claimed_by = $3, \
                 updated_at = $1 \
             from candidate c where w.id = c.id \
             returning {COLUMNS}"
        ))
        .bind(now)
        .bind(stale_before)
        .bind(worker)
        .fetch_optional(pool)
        .await
    }

    /// 续跑回合已经起跑：记下 `resumed_run_id` 并收口这一行。
    ///
    /// `resumed_run_id = None`：历史里已经有结果（认领进程死在了写回之前），
    /// 只把等待行收口，避免重复续跑。
    pub async fn finish(
        pool: &PgPool,
        id: Uuid,
        resumed_run_id: Option<Uuid>,
        now: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "update run_waits set status = 'done', resumed_run_id = $2, updated_at = $3 \
             where id = $1 and status = 'claimed'",
        )
        .bind(id)
        .bind(resumed_run_id)
        .bind(now)
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// 起跑失败（线程忙 / 准入满）：放回可唤醒集合，`available_at` 退避。
    ///
    /// 已经有 `outcome` 的回到 `ready`（结果还在），只有 deadline 到期的回到
    /// `waiting`——下一轮仍按超时处理，不丢等待。
    pub async fn release(
        pool: &PgPool,
        id: Uuid,
        available_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "update run_waits set \
                 status = case when outcome is null then 'waiting' else 'ready' end, \
                 available_at = $2, claimed_at = null, claimed_by = null, updated_at = $3 \
             where id = $1 and status = 'claimed'",
        )
        .bind(id)
        .bind(available_at)
        .bind(now)
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// 按父 run 读等待行（诊断 / 测试 / `GET /runs/{id}` 的后续扩展）。
    pub async fn by_parent_run(
        pool: &PgPool,
        parent_run_id: RunId,
    ) -> Result<Option<RunWaitRow>, sqlx::Error> {
        sqlx::query_as::<_, RunWaitRow>(&format!(
            "select {COLUMNS} from run_waits where parent_run_id = $1"
        ))
        .bind(parent_run_id.as_uuid())
        .fetch_optional(pool)
        .await
    }
}

/// 认领租约：`claimed` 超过这个时长仍未 finish/release，视为认领进程已死。
///
/// 与 `RunLease` 的 15 分钟不同：唤醒本身只是一个 `start_turn`，几秒内就该
/// 成功或失败；给 60 秒足够覆盖线程忙的退避与数据库抖动。
pub const CLAIM_STALE_AFTER: TimeDelta = TimeDelta::seconds(60);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claim_lease_is_short_but_nonzero() {
        assert!(CLAIM_STALE_AFTER.num_seconds() >= 30);
    }
}
