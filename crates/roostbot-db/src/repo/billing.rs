//! #231：沙箱用量事实与回合结算队列。
//!
//! 两张表都只在**数据库**里做并发控制：
//! - [`SandboxRunRepo::claim_due`] / [`RunSettlementRepo::claim_due`] 用
//!   `for update skip locked` + 租约列，多个 worker 并发扫也只会各拿各的；
//! - `sandbox_runs` 的主键 `(provider, sandbox_id, started_at)`（一段已关闭区间
//!   一行）与 `run_settlements.run_id` 是幂等的最后一道闸。
//!
//! 这里不调用 Console、不算钱；worker 只按 Console 的回答更新
//! `reported_at` / `status` / `charged_credits`。

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{FromRow, PgPool};

/// 一段已关闭沙箱的用量事实（`sandbox_runs` 的一行）。
#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct SandboxRunRow {
    pub sandbox_id: String,
    pub user_id: String,
    pub provider: String,
    pub cpu: f64,
    pub memory_gb: f64,
    pub disk_gb: i32,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub tier: String,
    pub reported_at: Option<DateTime<Utc>>,
    pub report_error: Option<String>,
    pub report_attempts: i32,
    pub next_report_at: DateTime<Utc>,
    pub report_lease_until: Option<DateTime<Utc>>,
}

/// 写入一段已关闭沙箱的用量。
#[derive(Debug, Clone, PartialEq)]
pub struct NewSandboxRun {
    pub sandbox_id: String,
    pub user_id: String,
    pub provider: String,
    pub cpu: f64,
    pub memory_gb: f64,
    pub disk_gb: i32,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub tier: String,
}

/// `sandbox_close_intents` 的一行：已确认关闭、但事实行可能还没写进
/// `sandbox_runs` 的用量。worker 每轮把它补写成 [`NewSandboxRun`] 再删除意图。
#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct SandboxCloseIntentRow {
    pub sandbox_id: String,
    pub user_id: String,
    pub provider: String,
    pub cpu: f64,
    pub memory_gb: f64,
    pub disk_gb: i32,
    pub started_at: DateTime<Utc>,
    pub ended_at: DateTime<Utc>,
    pub tier: String,
    pub created_at: DateTime<Utc>,
}

impl From<&SandboxCloseIntentRow> for NewSandboxRun {
    fn from(row: &SandboxCloseIntentRow) -> Self {
        Self {
            sandbox_id: row.sandbox_id.clone(),
            user_id: row.user_id.clone(),
            provider: row.provider.clone(),
            cpu: row.cpu,
            memory_gb: row.memory_gb,
            disk_gb: row.disk_gb,
            started_at: row.started_at,
            ended_at: row.ended_at,
            tier: row.tier.clone(),
        }
    }
}

/// 一行待 release / charge 的结算。
#[derive(Debug, Clone, FromRow, PartialEq)]
pub struct RunSettlementRow {
    pub run_id: uuid::Uuid,
    pub payload: Value,
    pub status: String,
    pub attempts: i32,
    pub next_at: DateTime<Utc>,
    pub charged_credits: Option<f64>,
    pub lease_until: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// `run_settlements.status` 的取值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettlementStatus {
    Pending,
    Settled,
}

impl SettlementStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Settled => "settled",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SandboxRunRepo;

impl SandboxRunRepo {
    /// 记一段沙箱关闭事实。同一段区间（`provider` + `sandbox_id` + `started_at`）
    /// 只留一行（幂等）；resume 之后 `started_at` 变了就是新的一行，不会被上一段吞掉。
    ///
    /// 返回 `true` = 本次新插入；`false` = 该区间已存在（重复关闭 / 重试写入）。
    pub async fn insert_closed(pool: &PgPool, run: &NewSandboxRun) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "insert into sandbox_runs \
                 (sandbox_id, user_id, provider, cpu, memory_gb, disk_gb, started_at, ended_at, tier) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
             on conflict (provider, sandbox_id, started_at) do nothing",
        )
        .bind(&run.sandbox_id)
        .bind(&run.user_id)
        .bind(&run.provider)
        .bind(run.cpu)
        .bind(run.memory_gb)
        .bind(run.disk_gb)
        .bind(run.started_at)
        .bind(run.ended_at)
        .bind(&run.tier)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// #231 review：先写**关闭意图**，再写 `sandbox_runs` 事实行。
    ///
    /// 事实行写入失败（但后续 computers 状态更新成功）时，意图留在本表，worker
    /// 每轮把它补写成 `sandbox_runs`，不会只剩一行日志。主键与 `sandbox_runs`
    /// 一致，重复关闭 / 重复补写都幂等。
    pub async fn insert_close_intent(
        pool: &PgPool,
        run: &NewSandboxRun,
    ) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "insert into sandbox_close_intents \
                 (sandbox_id, user_id, provider, cpu, memory_gb, disk_gb, started_at, ended_at, tier) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
             on conflict (provider, sandbox_id, started_at) do nothing",
        )
        .bind(&run.sandbox_id)
        .bind(&run.user_id)
        .bind(&run.provider)
        .bind(run.cpu)
        .bind(run.memory_gb)
        .bind(run.disk_gb)
        .bind(run.started_at)
        .bind(run.ended_at)
        .bind(&run.tier)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// worker 取一批待补写的关闭意图（最老的优先）。
    ///
    /// 不租约：补写本身幂等（`insert_closed` 冲突忽略），多个 worker 同时处理
    /// 同一批也只是重复一次 `on conflict do nothing`。
    pub async fn list_close_intents(
        pool: &PgPool,
        limit: i64,
    ) -> Result<Vec<SandboxCloseIntentRow>, sqlx::Error> {
        sqlx::query_as::<_, SandboxCloseIntentRow>(
            "select sandbox_id, user_id, provider, cpu, memory_gb, disk_gb, \
                    started_at, ended_at, tier, created_at \
             from sandbox_close_intents \
             order by created_at, started_at \
             limit $1",
        )
        .bind(limit)
        .fetch_all(pool)
        .await
    }

    /// 事实行已经落地：删掉意图（幂等）。
    pub async fn delete_close_intent(
        pool: &PgPool,
        run: &NewSandboxRun,
    ) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "delete from sandbox_close_intents \
             where provider = $1 and sandbox_id = $2 and started_at = $3",
        )
        .bind(&run.provider)
        .bind(&run.sandbox_id)
        .bind(run.started_at)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// 认领到期未上报的行。
    ///
    /// 在**同一条 UPDATE** 里延长租约并让 `report_attempts + 1`：
    /// 两个 worker 同时扫，`skip locked` 保证同一行只会进一个人的 `returning`。
    pub async fn claim_due(
        pool: &PgPool,
        limit: i64,
        lease_seconds: i32,
    ) -> Result<Vec<SandboxRunRow>, sqlx::Error> {
        sqlx::query_as::<_, SandboxRunRow>(
            "update sandbox_runs r \
             set report_lease_until = now() + make_interval(secs => $2), \
                 report_attempts = report_attempts + 1 \
             where (r.provider, r.sandbox_id, r.started_at) in ( \
                 select provider, sandbox_id, started_at from sandbox_runs \
                 where ended_at is not null and reported_at is null \
                   and next_report_at <= now() \
                   and (report_lease_until is null or report_lease_until < now()) \
                 order by next_report_at, ended_at \
                 for update skip locked \
                 limit $1 \
             ) \
             returning sandbox_id, user_id, provider, cpu, memory_gb, disk_gb, \
                       started_at, ended_at, tier, reported_at, report_error, \
                       report_attempts, next_report_at, report_lease_until",
        )
        .bind(limit)
        .bind(f64::from(lease_seconds))
        .fetch_all(pool)
        .await
    }

    /// Console 已接受（含幂等去重）。清掉失败原因与租约。
    pub async fn mark_reported(
        pool: &PgPool,
        provider: &str,
        sandbox_id: &str,
        started_at: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update sandbox_runs \
             set reported_at = now(), report_error = null, \
                 report_lease_until = null, next_report_at = now() \
             where provider = $1 and sandbox_id = $2 and started_at = $3 and reported_at is null",
        )
        .bind(provider)
        .bind(sandbox_id)
        .bind(started_at)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected == 1)
    }

    /// 可重试失败：保留 `reported_at = null`，退避到 `next_at` 再扫。
    pub async fn mark_retryable(
        pool: &PgPool,
        provider: &str,
        sandbox_id: &str,
        started_at: DateTime<Utc>,
        error: &str,
        next_at: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update sandbox_runs \
             set report_error = $4, report_lease_until = null, next_report_at = $5 \
             where provider = $1 and sandbox_id = $2 and started_at = $3 and reported_at is null",
        )
        .bind(provider)
        .bind(sandbox_id)
        .bind(started_at)
        .bind(error)
        .bind(next_at)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected == 1)
    }

    /// 不可重试 4xx：settled + error（留痕，不再扫）。
    pub async fn mark_rejected(
        pool: &PgPool,
        provider: &str,
        sandbox_id: &str,
        started_at: DateTime<Utc>,
        error: &str,
    ) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update sandbox_runs \
             set reported_at = now(), report_error = $4, report_lease_until = null \
             where provider = $1 and sandbox_id = $2 and started_at = $3 and reported_at is null",
        )
        .bind(provider)
        .bind(sandbox_id)
        .bind(started_at)
        .bind(error)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected == 1)
    }

    /// 未上报行数（观测 / 运维排查）。
    pub async fn pending_count(pool: &PgPool) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("select count(*) from sandbox_runs where reported_at is null")
            .fetch_one(pool)
            .await
    }
}

/// 写入一条 `run_settlements`。
#[derive(Debug, Clone, PartialEq)]
pub struct NewRunSettlement {
    pub run_id: uuid::Uuid,
    pub payload: Value,
    pub status: SettlementStatus,
    pub attempts: i32,
    pub charged_credits: Option<f64>,
    pub next_at: DateTime<Utc>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RunSettlementRepo;

impl RunSettlementRepo {
    /// 写一条待结算 / 已结算记录。`run_id` 主键冲突时保持第一条（幂等）。
    pub async fn insert(pool: &PgPool, settlement: &NewRunSettlement) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "insert into run_settlements \
                 (run_id, payload, status, attempts, charged_credits, next_at, last_error) \
             values ($1, $2, $3, $4, $5, $6, $7) \
             on conflict (run_id) do nothing",
        )
        .bind(settlement.run_id)
        .bind(&settlement.payload)
        .bind(settlement.status.as_str())
        .bind(settlement.attempts)
        .bind(settlement.charged_credits)
        .bind(settlement.next_at)
        .bind(settlement.last_error.as_deref())
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// 认领到期 pending 行。语义同 [`SandboxRunRepo::claim_due`]。
    pub async fn claim_due(
        pool: &PgPool,
        limit: i64,
        lease_seconds: i32,
    ) -> Result<Vec<RunSettlementRow>, sqlx::Error> {
        sqlx::query_as::<_, RunSettlementRow>(
            "update run_settlements s \
             set lease_until = now() + make_interval(secs => $2), \
                 attempts = attempts + 1, updated_at = now() \
             where s.run_id in ( \
                 select run_id from run_settlements \
                 where status = 'pending' and next_at <= now() \
                   and (lease_until is null or lease_until < now()) \
                 order by next_at, created_at \
                 for update skip locked \
                 limit $1 \
             ) \
             returning run_id, payload, status, attempts, next_at, charged_credits, \
                       lease_until, last_error, created_at",
        )
        .bind(limit)
        .bind(f64::from(lease_seconds))
        .fetch_all(pool)
        .await
    }

    /// 结算成功（或 Console 回 409 已结算）。`charged_credits` 为 Console 回执。
    ///
    /// 允许两种迁移：
    /// - `pending` → `settled`；
    /// - `settled` 且 `charged_credits`/`last_error` 都为空（409 先到把行结算了）
    ///   → 补写成功回执里的 `charged_credits`，避免本地永久丢扣费金额。
    ///
    /// `charged_credits` 为 `None`（409）时不会覆盖已有金额。返回 `false` = 行既不是
    /// pending、也不是“409 结算过但没金额”的状态（调用方必须把它当错误记录）。
    pub async fn mark_settled(
        pool: &PgPool,
        run_id: uuid::Uuid,
        charged_credits: Option<f64>,
    ) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update run_settlements \
             set status = 'settled', charged_credits = coalesce($2, charged_credits), \
                 last_error = null, lease_until = null, updated_at = now() \
             where run_id = $1 \
               and (status = 'pending' \
                    or (status = 'settled' \
                        and charged_credits is null and last_error is null))",
        )
        .bind(run_id)
        .bind(charged_credits)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected == 1)
    }

    /// 可重试失败：保持 pending，退避重试。
    pub async fn mark_retryable(
        pool: &PgPool,
        run_id: uuid::Uuid,
        error: &str,
        next_at: DateTime<Utc>,
    ) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update run_settlements \
             set last_error = $2, lease_until = null, next_at = $3, updated_at = now() \
             where run_id = $1 and status = 'pending'",
        )
        .bind(run_id)
        .bind(error)
        .bind(next_at)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected == 1)
    }

    /// 不可重试失败：settled + error（留痕，不再重试）。
    pub async fn mark_rejected(
        pool: &PgPool,
        run_id: uuid::Uuid,
        error: &str,
    ) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update run_settlements \
             set status = 'settled', last_error = $2, lease_until = null, updated_at = now() \
             where run_id = $1 and status = 'pending'",
        )
        .bind(run_id)
        .bind(error)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected == 1)
    }

    pub async fn pending_count(pool: &PgPool) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("select count(*) from run_settlements where status = 'pending'")
            .fetch_one(pool)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;
    use roostbot_core::ComputerId;
    use sqlx::postgres::PgPoolOptions;

    use crate::repo::computers::ComputerRepo;

    /// 真库测试隔离：每个用例独占一个 schema。
    ///
    /// `claim_due` 的语义是“认领所有到期行”，没有测试维度的过滤；共享 public
    /// schema 时并行执行的用例会互相认领对方刚插入的行
    /// （`concurrent_claims_are_disjoint` 与 `retry_and_rejection_...` 尤其明显）。
    /// 这里给每个用例建独立 schema，连接建立时 `set search_path`，并应用完整迁移
    /// （与线上同一套 DDL）。
    struct TestDb {
        pool: PgPool,
        admin: PgPool,
        schema: String,
    }

    impl TestDb {
        async fn open(case: &str) -> Option<Self> {
            let Ok(url) = std::env::var("DATABASE_URL") else {
                eprintln!(
                    "skip {case}: DATABASE_URL 未设置（真库断言由 scripts/pg-smoke.sh 覆盖）"
                );
                return None;
            };
            let schema = format!("test_billing_{}", uuid::Uuid::now_v7().simple());
            let admin = PgPool::connect(&url).await.expect("连接数据库失败");
            sqlx::query(&format!("create schema \"{schema}\""))
                .execute(&admin)
                .await
                .expect("创建测试 schema");

            let search_path = schema.clone();
            let pool = PgPoolOptions::new()
                .max_connections(5)
                .after_connect(move |conn, _metadata| {
                    let statement = format!("set search_path to \"{search_path}\"");
                    Box::pin(async move {
                        sqlx::query(&statement).execute(&mut *conn).await?;
                        Ok(())
                    })
                })
                .connect(&url)
                .await
                .expect("连接测试 schema");
            // 用真实迁移（与线上同一套 DDL），只把 search_path 指到本测试的 schema。
            sqlx::migrate!("./migrations")
                .run(&pool)
                .await
                .expect("应用完整迁移");
            Some(Self {
                pool,
                admin,
                schema,
            })
        }

        async fn cleanup(self) {
            self.pool.close().await;
            let drop_schema = format!("drop schema if exists \"{}\" cascade", self.schema);
            let _ = sqlx::query(&drop_schema).execute(&self.admin).await;
            self.admin.close().await;
        }
    }

    fn sample(provider: &str, sandbox_id: &str, started_at: DateTime<Utc>) -> NewSandboxRun {
        NewSandboxRun {
            sandbox_id: sandbox_id.to_owned(),
            user_id: "user-billing-test".to_owned(),
            provider: provider.to_owned(),
            cpu: 2.0,
            memory_gb: 4.0,
            disk_gb: 10,
            started_at,
            ended_at: started_at + TimeDelta::minutes(5),
            tier: "standard".to_owned(),
        }
    }

    fn settlement(run_id: uuid::Uuid) -> NewRunSettlement {
        NewRunSettlement {
            run_id,
            payload: serde_json::json!({"idempotency_key": "roostbot:run:test"}),
            status: SettlementStatus::Pending,
            attempts: 0,
            charged_credits: None,
            next_at: Utc::now(),
            last_error: None,
        }
    }

    /// 同一段区间（provider + sandbox_id + started_at）重复写只留一行。
    #[tokio::test]
    async fn closed_sandbox_insert_is_idempotent() {
        let Some(db) = TestDb::open("closed_sandbox_insert_is_idempotent").await else {
            return;
        };
        let pool = &db.pool;
        let id = format!("sb-idem-{}", uuid::Uuid::now_v7());
        let started_at = Utc::now() - TimeDelta::minutes(5);
        assert!(
            SandboxRunRepo::insert_closed(pool, &sample("docker", &id, started_at))
                .await
                .expect("首次写入")
        );
        assert!(
            !SandboxRunRepo::insert_closed(pool, &sample("docker", &id, started_at))
                .await
                .expect("重复写入"),
            "重复关闭不能生成第二行（否则幂等键失去意义）"
        );
        db.cleanup().await;
    }

    /// resume：同一个 `(provider, sandbox_id)` 的**下一段**区间必须也能落库。
    #[tokio::test]
    async fn resumed_interval_is_a_new_row() {
        let Some(db) = TestDb::open("resumed_interval_is_a_new_row").await else {
            return;
        };
        let pool = &db.pool;
        let id = format!("sb-resume-{}", uuid::Uuid::now_v7());
        let first = Utc::now() - TimeDelta::hours(1);
        let resumed = first + TimeDelta::minutes(30);
        assert!(
            SandboxRunRepo::insert_closed(pool, &sample("daytona", &id, first))
                .await
                .expect("第一段")
        );
        assert!(
            SandboxRunRepo::insert_closed(pool, &sample("daytona", &id, resumed))
                .await
                .expect("resume 后的第二段"),
            "同一沙箱的新区间必须是新行"
        );
        let rows: i64 = sqlx::query_scalar(
            "select count(*) from sandbox_runs where provider = 'daytona' and sandbox_id = $1",
        )
        .bind(&id)
        .fetch_one(pool)
        .await
        .expect("读行数");
        assert_eq!(rows, 2, "两段区间都必须持久化");

        // 每段区间单独标记上报：标记第一段不能顺带把第二段标成已上报，
        // 同一段重复标记也只生效一次（最多上报一次）。
        assert!(
            SandboxRunRepo::mark_reported(pool, "daytona", &id, first)
                .await
                .expect("标记第一段")
        );
        assert!(
            !SandboxRunRepo::mark_reported(pool, "daytona", &id, first)
                .await
                .expect("重复标记第一段"),
            "同一区间只能被标记一次"
        );
        let reported: Vec<(DateTime<Utc>, Option<DateTime<Utc>>)> = sqlx::query_as(
            "select started_at, reported_at from sandbox_runs \
             where provider = 'daytona' and sandbox_id = $1 order by started_at",
        )
        .bind(&id)
        .fetch_all(pool)
        .await
        .expect("读上报状态");
        assert_eq!(reported.len(), 2);
        assert!(reported[0].1.is_some(), "第一段已上报");
        assert!(reported[1].1.is_none(), "第二段必须仍是待上报");
        db.cleanup().await;
    }

    /// CAS：两个并发 claim 拿到的行互不相交，所有行合计只被认领一次。
    #[tokio::test]
    async fn concurrent_claims_are_disjoint() {
        let Some(db) = TestDb::open("concurrent_claims_are_disjoint").await else {
            return;
        };
        let pool = &db.pool;
        let tag = uuid::Uuid::now_v7().to_string();
        for index in 0..2 {
            let id = format!("sb-cas-{tag}-{index}");
            SandboxRunRepo::insert_closed(
                pool,
                &sample("daytona", &id, Utc::now() - TimeDelta::minutes(5)),
            )
            .await
            .expect("写入");
        }
        let (first, second) = tokio::join!(
            SandboxRunRepo::claim_due(pool, 10, 60),
            SandboxRunRepo::claim_due(pool, 10, 60)
        );
        let first = first.expect("第一个 claim");
        let second = second.expect("第二个 claim");
        let mine: Vec<&SandboxRunRow> = first
            .iter()
            .chain(second.iter())
            .filter(|row| row.sandbox_id.contains(&tag))
            .collect();
        assert_eq!(mine.len(), 2, "两行都必须被认领，且各一次");
        let mut ids: Vec<&str> = mine.iter().map(|row| row.sandbox_id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 2, "并发 claim 不能拿到同一行");
        db.cleanup().await;
    }

    /// 可重试失败保留 pending 语义；不可重试失败落 settled + error。
    #[tokio::test]
    async fn retry_and_rejection_have_distinct_terminal_states() {
        let Some(db) = TestDb::open("retry_and_rejection_have_distinct_terminal_states").await
        else {
            return;
        };
        let pool = &db.pool;
        let retry_id = format!("sb-retry-{}", uuid::Uuid::now_v7());
        let reject_id = format!("sb-reject-{}", uuid::Uuid::now_v7());
        for id in [&retry_id, &reject_id] {
            SandboxRunRepo::insert_closed(
                pool,
                &sample("docker", id, Utc::now() - TimeDelta::minutes(5)),
            )
            .await
            .expect("写入");
        }
        // 本测试的 schema 是独占的：这里可以放心认领所有到期行。
        let claimed = SandboxRunRepo::claim_due(pool, 10_000, 60)
            .await
            .expect("认领");
        let retry_row = claimed
            .iter()
            .find(|row| row.sandbox_id == retry_id)
            .expect("retry 行");
        let reject_row = claimed
            .iter()
            .find(|row| row.sandbox_id == reject_id)
            .expect("reject 行");

        SandboxRunRepo::mark_retryable(
            pool,
            &retry_row.provider,
            &retry_row.sandbox_id,
            retry_row.started_at,
            "console 502",
            Utc::now() + TimeDelta::seconds(1),
        )
        .await
        .expect("重试落库");
        SandboxRunRepo::mark_rejected(
            pool,
            &reject_row.provider,
            &reject_row.sandbox_id,
            reject_row.started_at,
            "console 400",
        )
        .await
        .expect("拒绝落库");

        let rows: Vec<(Option<DateTime<Utc>>, Option<String>)> = sqlx::query_as(
            "select reported_at, report_error from sandbox_runs \
             where provider = 'docker' and sandbox_id = any($1)",
        )
        .bind(vec![retry_id, reject_id])
        .fetch_all(pool)
        .await
        .expect("读结果");
        assert!(
            rows.iter().any(|(reported, error)| {
                reported.is_none() && error.as_deref() == Some("console 502")
            }),
            "可重试失败必须保持未上报"
        );
        assert!(
            rows.iter().any(|(reported, error)| {
                reported.is_some() && error.as_deref() == Some("console 400")
            }),
            "不可重试失败必须 settled + error"
        );
        db.cleanup().await;
    }

    /// #231 review：409 先到把行结算后，另一认领者的成功回执必须能补写
    /// `charged_credits`；已经写过金额的行不再接受第二次回执（返回 false）。
    #[tokio::test]
    async fn settled_row_backfills_charged_credits_after_409() {
        let Some(db) = TestDb::open("settled_row_backfills_charged_credits_after_409").await else {
            return;
        };
        let pool = &db.pool;
        let run_id = uuid::Uuid::now_v7();
        RunSettlementRepo::insert(pool, &settlement(run_id))
            .await
            .expect("写入待结算");

        // 409 路径先提交：settled，但没有金额。
        assert!(
            RunSettlementRepo::mark_settled(pool, run_id, None)
                .await
                .expect("409 结算"),
            "pending 行必须能迁移到 settled"
        );
        // 另一个认领者随后拿到成功回执：补写金额。
        assert!(
            RunSettlementRepo::mark_settled(pool, run_id, Some(1.25))
                .await
                .expect("补写回执"),
            "409 已结算但无金额的行必须允许补写 charged_credits"
        );
        let (status, charged): (String, Option<f64>) =
            sqlx::query_as("select status, charged_credits from run_settlements where run_id = $1")
                .bind(run_id)
                .fetch_one(pool)
                .await
                .expect("读结算行");
        assert_eq!(status, "settled");
        assert_eq!(charged, Some(1.25), "成功回执的金额不能丢");

        // 金额已写：再收到回执不能覆盖（调用方按 false 记错误）。
        assert!(
            !RunSettlementRepo::mark_settled(pool, run_id, Some(9.0))
                .await
                .expect("重复回执"),
            "已有 charged_credits 的行不再是可回写的 409 行"
        );
        // 409 之后再 409（None）也不允许覆盖已有金额 / 改状态。
        assert!(
            !RunSettlementRepo::mark_settled(pool, run_id, None)
                .await
                .expect("重复 409"),
            "已结算且有金额的行不需要再更新"
        );
        db.cleanup().await;
    }

    /// #231 review：关闭意图是事实行写入失败时的恢复路径；补写事实后删除，
    /// 重复写入 / 删除都幂等。
    #[tokio::test]
    async fn close_intent_is_replayed_and_deleted() {
        let Some(db) = TestDb::open("close_intent_is_replayed_and_deleted").await else {
            return;
        };
        let pool = &db.pool;
        let id = format!("sb-intent-{}", uuid::Uuid::now_v7());
        let run = sample("docker", &id, Utc::now() - TimeDelta::minutes(5));
        assert!(
            SandboxRunRepo::insert_close_intent(pool, &run)
                .await
                .expect("首次意图")
        );
        assert!(
            !SandboxRunRepo::insert_close_intent(pool, &run)
                .await
                .expect("重复意图"),
            "同一区间只能有一条关闭意图"
        );

        let intents = SandboxRunRepo::list_close_intents(pool, 10_000)
            .await
            .expect("列意图");
        let row = intents
            .iter()
            .find(|row| row.sandbox_id == id)
            .expect("意图行");
        let replay = NewSandboxRun::from(row);
        assert_eq!(replay, run, "补写看到的事实必须与关闭时一致");

        assert!(
            SandboxRunRepo::insert_closed(pool, &replay)
                .await
                .expect("补写事实")
        );
        assert!(
            SandboxRunRepo::delete_close_intent(pool, &replay)
                .await
                .expect("删除意图")
        );
        assert!(
            !SandboxRunRepo::delete_close_intent(pool, &replay)
                .await
                .expect("重复删除"),
            "删除必须幂等"
        );
        let left = SandboxRunRepo::list_close_intents(pool, 10_000)
            .await
            .expect("列意图");
        assert!(
            left.iter().all(|row| row.sandbox_id != id),
            "事实落地后意图不能残留"
        );
        db.cleanup().await;
    }

    /// #231 review：delete 的软删与关闭意图同事务提交——软删成功才产生意图，
    /// 软删失败（行不存在）不留下任何 worker 可见的关闭事实。
    #[tokio::test]
    async fn soft_delete_and_close_intent_commit_together() {
        let Some(db) = TestDb::open("soft_delete_and_close_intent_commit_together").await else {
            return;
        };
        let pool = &db.pool;
        sqlx::query("insert into users (id) values ('user-close-atomic')")
            .execute(pool)
            .await
            .expect("建用户");
        let computer_id = ComputerId::now();
        sqlx::query(
            "insert into computers (computer_id, user_id, kind, name) \
             values ($1, 'user-close-atomic', 'docker', 'close-atomic')",
        )
        .bind(computer_id.as_uuid())
        .execute(pool)
        .await
        .expect("建机器");

        let run = sample(
            "docker",
            &format!("sb-delete-{}", uuid::Uuid::now_v7()),
            Utc::now() - TimeDelta::minutes(5),
        );
        assert!(
            ComputerRepo::soft_delete_with_close_intent(
                pool,
                "user-close-atomic",
                computer_id,
                &run
            )
            .await
            .expect("原子软删"),
            "首次软删应成功"
        );
        let status: String =
            sqlx::query_scalar("select status from computers where computer_id = $1")
                .bind(computer_id.as_uuid())
                .fetch_one(pool)
                .await
                .expect("读机器状态");
        assert_eq!(status, "deleted");
        let intents = SandboxRunRepo::list_close_intents(pool, 10_000)
            .await
            .expect("列意图");
        assert!(
            intents.iter().any(|row| row.sandbox_id == run.sandbox_id),
            "软删成功后意图必须存在（worker 可在提交后补写事实行）"
        );

        // 已经 deleted：再次软删返回 false，且不会多写意图。
        assert!(
            !ComputerRepo::soft_delete_with_close_intent(
                pool,
                "user-close-atomic",
                computer_id,
                &run
            )
            .await
            .expect("重复软删"),
            "已删除的机器不能再软删一次"
        );
        let count: i64 =
            sqlx::query_scalar("select count(*) from sandbox_close_intents where sandbox_id = $1")
                .bind(&run.sandbox_id)
                .fetch_one(pool)
                .await
                .expect("数意图");
        assert_eq!(count, 1, "重复软删不能产生第二条意图");

        // 不存在的机器：软删 false，且没有留下意图（事务没有提交任何行）。
        let ghost_run = sample(
            "docker",
            &format!("sb-ghost-{}", uuid::Uuid::now_v7()),
            Utc::now() - TimeDelta::minutes(5),
        );
        assert!(
            !ComputerRepo::soft_delete_with_close_intent(
                pool,
                "user-close-atomic",
                ComputerId::now(),
                &ghost_run
            )
            .await
            .expect("软删不存在的机器")
        );
        let intents = SandboxRunRepo::list_close_intents(pool, 10_000)
            .await
            .expect("列意图");
        assert!(
            intents
                .iter()
                .all(|row| row.sandbox_id != ghost_run.sandbox_id),
            "软删失败不能留下关闭意图"
        );
        db.cleanup().await;
    }
}
