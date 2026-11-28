//! run ledger。
//!
//! 并发原语：
//! - 创建时依赖部分唯一索引 `runs_one_running_per_thread`（同线程唯一 running）；
//! - 终结用 CAS：`UPDATE … WHERE id = $1 AND status = 'running'`，只有一次能成功。

use chrono::{DateTime, Utc};
use roostbot_core::{RunId, ThreadId, TurnId, Usage};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatusDb {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl RunStatusDb {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }

    /// 是否为终态（终态不可再迁移）。
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }

    /// 从数据库文本解析。未知取值按 `Failed` 处理（读路径不把坏数据当成功）。
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw {
            "queued" => Self::Queued,
            "running" => Self::Running,
            "completed" => Self::Completed,
            "cancelled" => Self::Cancelled,
            "interrupted" => Self::Interrupted,
            _ => Self::Failed,
        }
    }
}

#[derive(Debug, Clone, FromRow)]
pub struct Run {
    pub id: uuid::Uuid,
    pub thread_id: uuid::Uuid,
    /// 这个 run 服务的回合（迁移 `0019` 的 `runs.turn_id`）。
    ///
    /// 准入时还没有 turn id，`TurnStarted` 落库时才补齐（见
    /// [`RunRepo::start_with_id`]），所以这一列**可空**：旧行 / 刚准入的 run
    /// 是 `NULL`。`GET /runs/{id}` 原样暴露给客户端（取消流程靠它省一次
    /// "先查最新 turn"的 GET，避免竞态）。
    pub turn_id: Option<uuid::Uuid>,
    pub status: String,
    pub error: Option<String>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    /// 回合用量对象（`roostbot_core::Usage` 的 JSON 形状，含缓存读/写）。
    pub usage: Option<serde_json::Value>,
}

/// 用量 → `runs.usage` 列的 JSON 形状。
///
/// 单列一个函数，是为了让"缓存字段一定在里面"这件事可测：
/// `Usage` 的序列化字段就是线上 `turn_completed.usage` 与 `GET /v1/runs/{id}.usage`
/// 的字段，两处必须同源。
#[must_use]
pub fn usage_json(usage: &Usage) -> serde_json::Value {
    serde_json::to_value(usage).unwrap_or(serde_json::Value::Null)
}

#[derive(Debug, Clone, Default)]
pub struct RunRepo;

impl RunRepo {
    /// 开一个 run。同线程已有 running 时返回 `Err(sqlx::Error::Database)`（唯一冲突），
    /// 调用方翻译成 409。
    pub async fn create(pool: &PgPool, thread_id: ThreadId) -> Result<RunId, sqlx::Error> {
        let id = RunId::now();
        sqlx::query("insert into runs (id, thread_id, status) values ($1, $2, 'running')")
            .bind(id.as_uuid())
            .bind(thread_id.as_uuid())
            .execute(pool)
            .await?;
        Ok(id)
    }

    /// 用调用方已经生成好的 `run_id` 落一行 running。
    ///
    /// 与 [`RunRepo::create`] 的区别：id 由上层（HTTP 已回给客户端）决定。
    /// `turn_id` 在 `TurnStarted` 落库时补齐（准入时还没有 turn id）；
    /// 同一个 run 重复写入不覆盖已有的 `turn_id`。
    pub async fn start_with_id(
        pool: &PgPool,
        run_id: RunId,
        thread_id: ThreadId,
        turn_id: Option<TurnId>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            // 只忽略**主键**冲突（幂等重放同一个 run_id）。
            // 不能写成裸 `on conflict do nothing`：那会把
            // `runs_one_running_per_thread` 的唯一冲突一起吞掉，
            // 于是"同线程第二个回合"变成静默成功，API 回 503 而不是 409。
            "insert into runs (id, thread_id, turn_id, status) values ($1, $2, $3, 'running') \
             on conflict (id) do update set turn_id = coalesce(runs.turn_id, excluded.turn_id)",
        )
        .bind(run_id.as_uuid())
        .bind(thread_id.as_uuid())
        .bind(turn_id.map(|turn_id| turn_id.as_uuid()))
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 终结一个 run。返回 `true` 表示本次迁移生效（CAS 赢家）。
    pub async fn finalize(
        pool: &PgPool,
        run_id: RunId,
        status: RunStatusDb,
        error: Option<&str>,
        usage: Option<&serde_json::Value>,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "update runs set status = $2, error = $3, finished_at = now(), \
             usage = coalesce($4, usage) \
             where id = $1 and status = 'running'",
        )
        .bind(run_id.as_uuid())
        .bind(status.as_str())
        .bind(error)
        .bind(usage)
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn get(pool: &PgPool, run_id: RunId) -> Result<Option<Run>, sqlx::Error> {
        sqlx::query_as::<_, Run>(
            "select id, thread_id, turn_id, status, error, started_at, finished_at, usage \
             from runs where id = $1",
        )
        .bind(run_id.as_uuid())
        .fetch_optional(pool)
        .await
    }

    /// 按 `(thread_id, turn_id)` 反查 run。interrupt / status 依赖这一条。
    pub async fn run_for_turn(
        pool: &PgPool,
        thread_id: ThreadId,
        turn_id: TurnId,
    ) -> Result<Option<Run>, sqlx::Error> {
        sqlx::query_as::<_, Run>(
            "select id, thread_id, turn_id, status, error, started_at, finished_at, usage \
             from runs where thread_id = $1 and turn_id = $2",
        )
        .bind(thread_id.as_uuid())
        .bind(turn_id.as_uuid())
        .fetch_optional(pool)
        .await
    }

    /// 该线程当前 running 的 run（部分唯一索引保证最多一条）。
    pub async fn running_for_thread(
        pool: &PgPool,
        thread_id: ThreadId,
    ) -> Result<Option<RunId>, sqlx::Error> {
        let row: Option<(uuid::Uuid,)> = sqlx::query_as(
            "select id from runs where thread_id = $1 and status = 'running' limit 1",
        )
        .bind(thread_id.as_uuid())
        .fetch_optional(pool)
        .await?;
        Ok(row.map(|(id,)| RunId::from_uuid(id)))
    }

    /// 线程用量聚合的输入：回合数 + 每个 run 的 `usage`（按开始时间升序）。
    ///
    /// 回合数只数 `turn_id is not null` 的行：`begin_run` 先落一行 running，
    /// 准入失败（429）留下的行没有 `TurnStarted`，不是回合；把它们算进去
    /// 会让 UI 的"轮数"比历史里的 turns 多。
    ///
    /// 用量列按**原值**返回，不在这里解析：旧行可能没有 `steps` / `model_ms`，
    /// 解析与缺省交给 [`roostbot_core::Usage`] 的 `serde(default)`。
    pub async fn thread_usage_rows(
        pool: &PgPool,
        thread_id: ThreadId,
    ) -> Result<(i64, Vec<Option<serde_json::Value>>), sqlx::Error> {
        let turns: i64 = sqlx::query_scalar(
            "select count(*) from runs where thread_id = $1 and turn_id is not null",
        )
        .bind(thread_id.as_uuid())
        .fetch_one(pool)
        .await?;
        let usages: Vec<Option<serde_json::Value>> = sqlx::query_scalar(
            "select usage from runs where thread_id = $1 order by started_at asc, id asc",
        )
        .bind(thread_id.as_uuid())
        .fetch_all(pool)
        .await?;
        Ok((turns, usages))
    }
}
