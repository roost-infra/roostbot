//! run ledger。
//!
//! 并发原语：
//! - 创建时依赖部分唯一索引 `runs_one_running_per_thread`（同线程唯一 running）；
//! - 终结用 CAS：`UPDATE … WHERE id = $1 AND status = 'running'`，只有一次能成功；
//! - 崩溃恢复的清扫也是条件 UPDATE（`where status = 'running' and 心跳已过期`），
//!   多进程同时扫只有一次拿到行（issue #55，语义见 `docs/design/run-recovery.md`）。

use chrono::{DateTime, TimeDelta, Utc};
use roostbot_core::{RunId, ThreadId, TurnId, Usage};
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus};
use serde::{Deserialize, Serialize};
use sqlx::{FromRow, PgPool};

use crate::repo::items::ItemRepo;

/// 崩溃恢复收口时写进 `runs.error` 的机器可读原因（不是给用户看的文案）。
///
/// 与 `automation_executions.failure_reason = 'interrupted'` 同一口径：查询 /
/// 告警按这个值筛"被清扫的回合"，用户读的解释在历史里的 `error` item。
pub const INTERRUPTED_ERROR: &str = "interrupted";

/// 子代理 run 被清扫后，唤醒父回合时回给模型的摘要（issue #81）。
///
/// 与 [`crate::repo::runs`] 的 `INTERRUPTED_ERROR` 一样是**机器可读**原因的
/// 伴随文案：`run_waits.outcome = 'interrupted'`，`wait_agent` 的结果形状里
/// `message` 就是这句。刻意与 `SubAgentSpawner` 的 `"子代理被中断"` 同字面量。
pub const WAIT_CHILD_INTERRUPTED_SUMMARY: &str = "子代理被中断";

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
    /// 回合用量对象（`roostbot_core::Usage` 的 JSON 形状，含缓存读/写与
    /// issue #229 的逐模型 `model_usage[]`；旧行没有该字段也能读）。
    pub usage: Option<serde_json::Value>,
    /// 这个 run 是一次 retry 时，被重试的 turn（issue #122，迁移 `0048`）。
    ///
    /// 普通 run 为 `None`。部分唯一索引 `runs_retry_of_turn` 保证同一个失败
    /// turn 最多被重试一次。
    pub retry_of_turn_id: Option<uuid::Uuid>,
}

const RUN_COLUMNS: &str =
    "id, thread_id, turn_id, status, error, started_at, finished_at, usage, retry_of_turn_id";

/// 被清扫收口的一条 run（崩溃恢复用）。
///
/// 返回它而不是只返回行数，是因为调用方要写一条**历史 item**解释"为什么断了"：
/// item 挂在 `turn_id` 上，而 `turn_id` 可能为 `NULL`（进程死在 `TurnStarted`
/// 落库之前：这个 run 连回合都没开始，没有历史可补）。
#[derive(Debug, Clone, Copy, FromRow)]
pub struct ReapedRun {
    pub run_id: uuid::Uuid,
    pub thread_id: uuid::Uuid,
    pub turn_id: Option<uuid::Uuid>,
}

/// 清扫时写进历史的那条 item（`ItemKind::Error`，状态 `failed`）。
///
/// 公开给**两个存储实现**共用（PG 在这里同事务写入，内存实现自己 push）：
/// 历史形状只有一份定义，否则"崩溃后用户看到什么"会随部署的存储而变。
///
/// `message` 是用户可读正文，由 store 层提供；本函数只管形状。
#[must_use]
pub fn interrupted_item(turn_id: TurnId, message: &str) -> Item {
    Item {
        seq: None,
        id: ItemId::now(),
        turn_id,
        status: ItemStatus::Failed,
        kind: ItemKind::Error {
            message: message.to_owned(),
        },
    }
}

/// 用量 → `runs.usage` 列的 JSON 形状。
///
/// 单列一个函数，是为了让"缓存字段一定在里面"这件事可测：
/// `Usage` 的序列化字段就是线上 `turn_completed.usage` 与 `GET /v1/runs/{id}.usage`
/// 的字段，两处必须同源。issue #229 的 `model_usage[]` 是 `Usage` 的字段，
/// 因此随同一份 JSON 持久化（空列表不序列化，旧行形状不变）。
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

    /// [`RunRepo::start_with_id`] 的事务内版本。
    ///
    /// `ThreadStore::begin_run` 先在同一事务里 `select … for update` 锁线程行
    /// （与 fork / rewind 共用），再插 run；否则 fork/rewind 检查 "没有 running"
    /// 与起回合的 insert 之间会有一个窗口。
    pub async fn start_with_id_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        run_id: RunId,
        thread_id: ThreadId,
        turn_id: Option<TurnId>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into runs (id, thread_id, turn_id, status) values ($1, $2, $3, 'running') \
             on conflict (id) do update set turn_id = coalesce(runs.turn_id, excluded.turn_id)",
        )
        .bind(run_id.as_uuid())
        .bind(thread_id.as_uuid())
        .bind(turn_id.map(|turn_id| turn_id.as_uuid()))
        .execute(&mut **tx)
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

    /// 续租：回合运行期间定期把 `heartbeat_at` 推到 `now()`。
    ///
    /// 条件 `status = 'running'` 是关键的 fencing 信号：返回 `false` 表示这个 run
    /// **已经不在 running**（被清扫收口 / 已终结 / 行不存在）。在飞的引擎收到
    /// `false` 后应主动停下——否则它会继续写一个"已经收口"的回合，出现两个写手。
    ///
    /// 不做 CAS 重试、不建新行：心跳只是"我还活着"的证词，写不进去说明租约已经
    /// 不属于自己。
    pub async fn heartbeat(pool: &PgPool, run_id: RunId) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "update runs set heartbeat_at = now() where id = $1 and status = 'running'",
        )
        .bind(run_id.as_uuid())
        .execute(pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    /// 崩溃恢复清扫：把**心跳过期**的 running run 收口成 `failed`
    /// （`error = 'interrupted'`），并在同一事务里写一条 `error` item 解释原因。
    ///
    /// 并发安全靠条件 UPDATE：`where status = 'running' and coalesce(heartbeat_at,
    /// started_at) < cutoff`。多进程同时扫时，先提交的那个把行改走，后一个在
    /// READ COMMITTED 下重判条件后命中 0 行——同一条 run **只会被收口一次**，
    /// 不会写两条历史（也不会与 `finalize` 的 CAS 打架）。
    ///
    /// `coalesce(heartbeat_at, started_at)` 是租约的起点：刚准入、还没有第一次心跳
    /// 的 run 用 `started_at` 兜底（迁移 `0046` 故意不回填旧行，崩溃留下的孤儿
    /// 因此第一次清扫就能收口）。
    ///
    /// `message` 是写进历史那条 item 的用户可读正文（由 store 层决定文案，
    /// 本函数只管"形状"）。
    pub async fn reap_stale(
        pool: &PgPool,
        now: DateTime<Utc>,
        lease: TimeDelta,
        message: &str,
    ) -> Result<Vec<ReapedRun>, sqlx::Error> {
        let cutoff = now - lease;
        let mut tx = pool.begin().await?;
        let reaped = sqlx::query_as::<_, ReapedRun>(
            "update runs \
             set status = 'failed', error = $3, finished_at = $1 \
             where status = 'running' and coalesce(heartbeat_at, started_at) < $2 \
             returning id as run_id, thread_id, turn_id",
        )
        .bind(now)
        .bind(cutoff)
        .bind(INTERRUPTED_ERROR)
        .fetch_all(&mut *tx)
        .await?;

        for run in &reaped {
            // `turn_id` 为空 = 进程死在 `TurnStarted` 落库之前。这个 run 没有历史
            // 可补（items.turn_id 非空），只能收口账本本身。
            let Some(turn_id) = run.turn_id else {
                continue;
            };
            let item = interrupted_item(TurnId::from_uuid(turn_id), message);
            ItemRepo::upsert_tx(
                &mut tx,
                ThreadId::from_uuid(run.thread_id),
                RunId::from_uuid(run.run_id),
                &item,
            )
            .await?;
        }

        // issue #81：被收口的是子代理 run 时，等它的父回合必须在**同一个事务**里
        // 被置为可唤醒——否则父回合会等到下一个租约窗口，或者永远等下去
        // （watcher 与子 run 一起死在崩掉的进程里）。
        if !reaped.is_empty() {
            let ids: Vec<uuid::Uuid> = reaped.iter().map(|run| run.run_id).collect();
            sqlx::query(
                "update run_waits set status = 'ready', outcome = 'interrupted', \
                 summary = $2, available_at = $1, updated_at = $1 \
                 where child_run_id = any($3) and status = 'waiting'",
            )
            .bind(now)
            .bind(WAIT_CHILD_INTERRUPTED_SUMMARY)
            .bind(&ids)
            .execute(&mut *tx)
            .await?;
        }

        tx.commit().await?;
        Ok(reaped)
    }

    pub async fn get(pool: &PgPool, run_id: RunId) -> Result<Option<Run>, sqlx::Error> {
        sqlx::query_as::<_, Run>(&format!("select {RUN_COLUMNS} from runs where id = $1"))
            .bind(run_id.as_uuid())
            .fetch_optional(pool)
            .await
    }

    /// run → thread 归属。帧 / 事件流的归属校验用它（**不要**拿调用方传的
    /// `thread_id` 反过来证明 run 属于那个线程）。
    pub async fn thread_of(pool: &PgPool, run_id: RunId) -> Result<Option<ThreadId>, sqlx::Error> {
        let row: Option<(uuid::Uuid,)> = sqlx::query_as("select thread_id from runs where id = $1")
            .bind(run_id.as_uuid())
            .fetch_optional(pool)
            .await?;
        Ok(row.map(|(thread_id,)| ThreadId::from_uuid(thread_id)))
    }

    /// 按 `(thread_id, turn_id)` 反查 run。interrupt / status 依赖这一条。
    pub async fn run_for_turn(
        pool: &PgPool,
        thread_id: ThreadId,
        turn_id: TurnId,
    ) -> Result<Option<Run>, sqlx::Error> {
        sqlx::query_as::<_, Run>(&format!(
            "select {RUN_COLUMNS} from runs where thread_id = $1 and turn_id = $2"
        ))
        .bind(thread_id.as_uuid())
        .bind(turn_id.as_uuid())
        .fetch_optional(pool)
        .await
    }

    /// 线程最新的 run（按开始时间，同刻按 id）。retry 的「只允许重试最新一次尝试」
    /// 依赖这一条；没有 run 的线程返回 `None`。
    pub async fn latest_for_thread(
        pool: &PgPool,
        thread_id: ThreadId,
    ) -> Result<Option<Run>, sqlx::Error> {
        sqlx::query_as::<_, Run>(&format!(
            "select {RUN_COLUMNS} from runs where thread_id = $1 \
             order by started_at desc, id desc limit 1"
        ))
        .bind(thread_id.as_uuid())
        .fetch_optional(pool)
        .await
    }

    /// 某个 turn 的 retry run（幂等检查 / 409 回显已有 run_id）。
    pub async fn retry_for_turn(
        pool: &PgPool,
        thread_id: ThreadId,
        retried_turn_id: TurnId,
    ) -> Result<Option<Run>, sqlx::Error> {
        sqlx::query_as::<_, Run>(&format!(
            "select {RUN_COLUMNS} from runs where thread_id = $1 and retry_of_turn_id = $2"
        ))
        .bind(thread_id.as_uuid())
        .bind(retried_turn_id.as_uuid())
        .fetch_optional(pool)
        .await
    }

    /// 落一行**重试** run：`retry_of_turn_id` 指向失败的 turn。
    ///
    /// 没有 `on conflict`：重复重试必须让 `runs_retry_of_turn` 的唯一冲突冒出来，
    /// 由上层翻成 409 `retry_already_started`（不能静默成功）。
    pub async fn start_retry_with_id(
        pool: &PgPool,
        run_id: RunId,
        thread_id: ThreadId,
        retried_turn_id: TurnId,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into runs (id, thread_id, status, retry_of_turn_id) \
             values ($1, $2, 'running', $3)",
        )
        .bind(run_id.as_uuid())
        .bind(thread_id.as_uuid())
        .bind(retried_turn_id.as_uuid())
        .execute(pool)
        .await?;
        Ok(())
    }

    /// [`RunRepo::start_retry_with_id`] 的事务内版本（锁线程行后再插入）。
    ///
    /// 插入是**有条件的**：只有这个 turn 仍有一条 `failed` 的 run（`turn_id`
    /// 尚未被 `rewind` 清空）时才落行。路由层在事务外已经校验过 `latest_run`，
    /// 但 `rewind` 可能在"校验"与"拿到线程锁"之间提交；锁内复核关掉这段窗口，
    /// 避免 retry run 引用一个已被截掉的 turn。
    ///
    /// 返回 `false` = 复核未通过、没有写入，由调用方翻成 409 冲突。
    pub async fn start_retry_with_id_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        run_id: RunId,
        thread_id: ThreadId,
        retried_turn_id: TurnId,
    ) -> Result<bool, sqlx::Error> {
        let inserted = sqlx::query(
            "insert into runs (id, thread_id, status, retry_of_turn_id) \
             select $1, $2, 'running', $3 \
             where exists (select 1 from runs r \
                           where r.thread_id = $2 and r.turn_id = $3 and r.status = 'failed')",
        )
        .bind(run_id.as_uuid())
        .bind(thread_id.as_uuid())
        .bind(retried_turn_id.as_uuid())
        .execute(&mut **tx)
        .await?;
        Ok(inserted.rows_affected() == 1)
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

/// 崩溃恢复的 SQL 语义需要真库才测得出来（条件 UPDATE / coalesce / 事务）。
///
/// 没设 `DATABASE_URL` 时**跳过而不是假过**（与 `apps/server/tests` 的约定一致）；
/// 真库路径在 CI 里由 `scripts/pg-smoke.sh` 覆盖。
///
/// 手工跑时请用**独立空库** + `--test-threads=1`：清扫是一条**全局** SQL
/// （扫整张 `runs` 表），并行跑时别的测试留下的 running 行也会被扫到。
#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_protocol::item::{ItemKind, ItemStatus};

    async fn pool_or_skip(case: &str) -> Option<PgPool> {
        let url = match std::env::var("DATABASE_URL") {
            Ok(url) if !url.trim().is_empty() => url,
            _ => {
                eprintln!(
                    "skip {case}: DATABASE_URL 未设置（真库断言由 scripts/pg-smoke.sh 覆盖）"
                );
                return None;
            }
        };
        let pool = PgPool::connect(&url).await.expect("连接数据库失败");
        crate::migrate(&pool).await.expect("迁移失败");
        Some(pool)
    }

    async fn seed_running_run(
        pool: &PgPool,
        heartbeat: Option<DateTime<Utc>>,
    ) -> (ThreadId, RunId, TurnId) {
        let thread_id = ThreadId::now();
        crate::ThreadRepo::upsert(pool, thread_id, "user-run-recovery", None, None, None, None)
            .await
            .expect("建线程");
        let run_id = RunId::now();
        let turn_id = TurnId::now();
        RunRepo::start_with_id(pool, run_id, thread_id, Some(turn_id))
            .await
            .expect("写 run");
        if let Some(heartbeat) = heartbeat {
            sqlx::query("update runs set heartbeat_at = $2 where id = $1")
                .bind(run_id.as_uuid())
                .bind(heartbeat)
                .execute(pool)
                .await
                .expect("写心跳");
        }
        (thread_id, run_id, turn_id)
    }

    /// 心跳只在 `running` 时写：终结之后返回 `false`（fencing 信号）。
    #[tokio::test]
    async fn heartbeat_only_extends_a_running_run() {
        let Some(pool) = pool_or_skip("heartbeat_only_extends_a_running_run").await else {
            return;
        };
        let (_, run_id, _) = seed_running_run(&pool, None).await;

        assert!(RunRepo::heartbeat(&pool, run_id).await.expect("心跳"));
        let heartbeat: Option<DateTime<Utc>> =
            sqlx::query_scalar("select heartbeat_at from runs where id = $1")
                .bind(run_id.as_uuid())
                .fetch_one(&pool)
                .await
                .expect("读心跳");
        assert!(heartbeat.is_some(), "running 的 run 心跳必须落库");

        assert!(
            RunRepo::finalize(&pool, run_id, RunStatusDb::Completed, None, None)
                .await
                .expect("终结")
        );
        assert!(
            !RunRepo::heartbeat(&pool, run_id).await.expect("心跳"),
            "已终结的 run 不能再续租（否则清扫永远收不了尾）"
        );
    }

    /// 租约边界：未过期的不动；过期的收口一次；再扫一次 0 行（条件 UPDATE 幂等）。
    #[tokio::test]
    async fn reaping_is_bounded_by_the_lease_and_idempotent() {
        let Some(pool) = pool_or_skip("reaping_is_bounded_by_the_lease_and_idempotent").await
        else {
            return;
        };
        let lease = TimeDelta::minutes(15);
        let now = Utc::now();
        let (_, fresh_run, _) = seed_running_run(&pool, Some(now)).await;
        let (stale_thread, stale_run, stale_turn) =
            seed_running_run(&pool, Some(now - TimeDelta::minutes(16))).await;

        let reaped = RunRepo::reap_stale(&pool, now, lease, "被中断")
            .await
            .expect("清扫");
        // 清扫是**全局**的：同一张库里可能还有别的测试留下的 running 行，
        // 所以断言按 run_id 取自己那一条，而不是数总数。
        let mine = reaped
            .iter()
            .find(|run| run.run_id == stale_run.as_uuid())
            .expect("过期的那一条必须被收口");
        assert_eq!(mine.thread_id, stale_thread.as_uuid());
        assert_eq!(mine.turn_id, Some(stale_turn.as_uuid()));
        assert!(
            !reaped.iter().any(|run| run.run_id == fresh_run.as_uuid()),
            "未过期的 run 不能被误杀"
        );

        let fresh: Run = RunRepo::get(&pool, fresh_run)
            .await
            .expect("读 run")
            .expect("fresh run 存在");
        assert_eq!(fresh.status, "running", "未过期的 run 不能被误杀");

        let reaped_again = RunRepo::reap_stale(&pool, now, lease, "被中断")
            .await
            .expect("再扫");
        assert!(
            !reaped_again
                .iter()
                .any(|run| run.run_id == stale_run.as_uuid()),
            "同一行只能被收口一次"
        );

        let stale: Run = RunRepo::get(&pool, stale_run)
            .await
            .expect("读 run")
            .expect("stale run 存在");
        assert_eq!(stale.status, "failed");
        assert_eq!(stale.error.as_deref(), Some(INTERRUPTED_ERROR));
        assert!(stale.finished_at.is_some());

        // 同一事务里写的解释性 item：形状是 `error`，挂在被中断的 turn 上。
        let (kind, status, payload): (String, String, serde_json::Value) = sqlx::query_as(
            "select kind, status, payload from items where thread_id = $1 and run_id = $2",
        )
        .bind(stale_thread.as_uuid())
        .bind(stale_run.as_uuid())
        .fetch_one(&pool)
        .await
        .expect("清扫必须写一条历史 item");
        assert_eq!(kind, "error");
        assert_eq!(status, "failed");
        let kind: ItemKind = serde_json::from_value(payload).expect("payload 是 ItemKind");
        assert!(matches!(kind, ItemKind::Error { .. }));
    }

    /// 没有心跳的崩溃孤儿（`heartbeat_at is null`）退回 `started_at` 判定：
    /// 迁移 0046 故意不回填旧行，就是为了让它们第一次清扫就能被收口。
    #[tokio::test]
    async fn null_heartbeat_falls_back_to_started_at() {
        let Some(pool) = pool_or_skip("null_heartbeat_falls_back_to_started_at").await else {
            return;
        };
        let (_, run_id, _) = seed_running_run(&pool, None).await;
        sqlx::query("update runs set started_at = now() - interval '2 hours' where id = $1")
            .bind(run_id.as_uuid())
            .execute(&pool)
            .await
            .expect("把 started_at 推老");

        let reaped = RunRepo::reap_stale(&pool, Utc::now(), TimeDelta::minutes(15), "被中断")
            .await
            .expect("清扫");
        assert!(
            reaped.iter().any(|run| run.run_id == run_id.as_uuid()),
            "heartbeat_at 为空时必须用 started_at 兜底"
        );
    }

    /// 没有 turn 的 run（死在 `TurnStarted` 之前）只收口账本，不写 item
    /// （items.turn_id 非空，没有挂点）。
    #[tokio::test]
    async fn run_without_turn_is_reaped_without_an_item() {
        let Some(pool) = pool_or_skip("run_without_turn_is_reaped_without_an_item").await else {
            return;
        };
        let thread_id = ThreadId::now();
        crate::ThreadRepo::upsert(
            &pool,
            thread_id,
            "user-run-recovery",
            None,
            None,
            None,
            None,
        )
        .await
        .expect("建线程");
        let run_id = RunId::now();
        RunRepo::start_with_id(&pool, run_id, thread_id, None)
            .await
            .expect("写 run");

        let reaped = RunRepo::reap_stale(&pool, Utc::now(), TimeDelta::zero(), "被中断")
            .await
            .expect("清扫");
        let mine = reaped
            .iter()
            .find(|run| run.run_id == run_id.as_uuid())
            .expect("刚写的 running 行必须被收口");
        assert!(mine.turn_id.is_none());
        let items: i64 = sqlx::query_scalar("select count(*) from items where thread_id = $1")
            .bind(thread_id.as_uuid())
            .fetch_one(&pool)
            .await
            .expect("数 item");
        assert_eq!(items, 0, "没有 turn 的 run 没有可写历史的位置");
        assert_eq!(
            RunRepo::get(&pool, run_id)
                .await
                .expect("读 run")
                .expect("存在")
                .status,
            "failed"
        );
    }

    /// 被清扫之后同一线程可以再起一个 run（部分唯一索引的槽位被释放）。
    #[tokio::test]
    async fn reaping_frees_the_one_running_slot() {
        let Some(pool) = pool_or_skip("reaping_frees_the_one_running_slot").await else {
            return;
        };
        let (thread_id, _, _) =
            seed_running_run(&pool, Some(Utc::now() - TimeDelta::hours(1))).await;
        assert!(
            RunRepo::start_with_id(&pool, RunId::now(), thread_id, None)
                .await
                .is_err(),
            "收口前第二个 running 应被部分唯一索引拒绝"
        );
        RunRepo::reap_stale(&pool, Utc::now(), TimeDelta::minutes(15), "被中断")
            .await
            .expect("清扫");
        RunRepo::start_with_id(&pool, RunId::now(), thread_id, None)
            .await
            .expect("收口后线程必须能再起回合");
    }

    /// 清扫写出的 item 不影响投影：`error` 是给用户看的，不进下一轮 prompt。
    #[test]
    fn interrupted_item_shape_is_a_failed_error() {
        let turn_id = TurnId::now();
        let item = interrupted_item(turn_id, "被中断");
        assert_eq!(item.status, ItemStatus::Failed);
        assert_eq!(item.turn_id, turn_id);
        assert!(matches!(item.kind, ItemKind::Error { .. }));
        assert!(item.seq.is_none(), "序号由存储分配");
    }
}
