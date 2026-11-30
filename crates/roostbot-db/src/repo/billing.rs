//! #231：沙箱用量事实与回合结算队列。
//!
//! 两张表都只在**数据库**里做并发控制：
//! - [`SandboxRunRepo::claim_due`] / [`RunSettlementRepo::claim_due`] 用
//!   `for update skip locked` + 租约列，多个 worker 并发扫也只会各拿各的；
//! - `sandbox_runs` 的主键 `(provider, sandbox_id, started_at)`（一段已关闭区间
//!   一行）与 `run_settlements.run_id` 是幂等的最后一道闸。
//!
//! 这里不调用 Console、不算钱；worker 只按 console 的回答更新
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

/// 一行待 release 的回合结算。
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
    pub async fn mark_settled(
        pool: &PgPool,
        run_id: uuid::Uuid,
        charged_credits: Option<f64>,
    ) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update run_settlements \
             set status = 'settled', charged_credits = $2, last_error = null, \
                 lease_until = null, updated_at = now() \
             where run_id = $1 and status = 'pending'",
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

    async fn pool_or_skip(case: &str) -> Option<PgPool> {
        let Ok(url) = std::env::var("DATABASE_URL") else {
            eprintln!("skip {case}: DATABASE_URL 未设置（真库断言由 scripts/pg-smoke.sh 覆盖）");
            return None;
        };
        let pool = PgPool::connect(&url).await.expect("连接数据库失败");
        Some(pool)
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

    /// 同一段区间（provider + sandbox_id + started_at）重复写只留一行。
    #[tokio::test]
    async fn closed_sandbox_insert_is_idempotent() {
        let Some(pool) = pool_or_skip("closed_sandbox_insert_is_idempotent").await else {
            return;
        };
        let id = format!("sb-idem-{}", uuid::Uuid::now_v7());
        let started_at = Utc::now() - TimeDelta::minutes(5);
        assert!(
            SandboxRunRepo::insert_closed(&pool, &sample("docker", &id, started_at))
                .await
                .expect("首次写入")
        );
        assert!(
            !SandboxRunRepo::insert_closed(&pool, &sample("docker", &id, started_at))
                .await
                .expect("重复写入"),
            "重复关闭不能生成第二行（否则幂等键失去意义）"
        );
    }

    /// resume：同一个 `(provider, sandbox_id)` 的**下一段**区间必须也能落库。
    ///
    /// Daytona 唤醒 / Docker 固定容器名都会复用同一个 sandbox_id，若仍按
    /// `(provider, sandbox_id)` 去重，这一段用量会被上一段吞掉。
    #[tokio::test]
    async fn resumed_interval_is_a_new_row() {
        let Some(pool) = pool_or_skip("resumed_interval_is_a_new_row").await else {
            return;
        };
        let id = format!("sb-resume-{}", uuid::Uuid::now_v7());
        let first = Utc::now() - TimeDelta::hours(1);
        let resumed = first + TimeDelta::minutes(30);
        assert!(
            SandboxRunRepo::insert_closed(&pool, &sample("daytona", &id, first))
                .await
                .expect("第一段")
        );
        assert!(
            SandboxRunRepo::insert_closed(&pool, &sample("daytona", &id, resumed))
                .await
                .expect("resume 后的第二段"),
            "同一沙箱的新区间必须是新行"
        );
        let rows: i64 = sqlx::query_scalar(
            "select count(*) from sandbox_runs where provider = 'daytona' and sandbox_id = $1",
        )
        .bind(&id)
        .fetch_one(&pool)
        .await
        .expect("读行数");
        assert_eq!(rows, 2, "两段区间都必须持久化");

        // 每段区间单独标记上报：标记第一段不能顺带把第二段标成已上报，
        // 同一段重复标记也只生效一次（最多上报一次）。
        assert!(
            SandboxRunRepo::mark_reported(&pool, "daytona", &id, first)
                .await
                .expect("标记第一段")
        );
        assert!(
            !SandboxRunRepo::mark_reported(&pool, "daytona", &id, first)
                .await
                .expect("重复标记第一段"),
            "同一区间只能被标记一次"
        );
        let reported: Vec<(DateTime<Utc>, Option<DateTime<Utc>>)> = sqlx::query_as(
            "select started_at, reported_at from sandbox_runs \
             where provider = 'daytona' and sandbox_id = $1 order by started_at",
        )
        .bind(&id)
        .fetch_all(&pool)
        .await
        .expect("读上报状态");
        assert_eq!(reported.len(), 2);
        assert!(reported[0].1.is_some(), "第一段已上报");
        assert!(reported[1].1.is_none(), "第二段必须仍是待上报");
    }

    /// CAS：两个并发 claim 拿到的行互不相交，所有行合计只被认领一次。
    #[tokio::test]
    async fn concurrent_claims_are_disjoint() {
        let Some(pool) = pool_or_skip("concurrent_claims_are_disjoint").await else {
            return;
        };
        let tag = uuid::Uuid::now_v7().to_string();
        for index in 0..2 {
            let id = format!("sb-cas-{tag}-{index}");
            SandboxRunRepo::insert_closed(
                &pool,
                &sample("daytona", &id, Utc::now() - TimeDelta::minutes(5)),
            )
            .await
            .expect("写入");
        }
        let (first, second) = tokio::join!(
            SandboxRunRepo::claim_due(&pool, 10, 60),
            SandboxRunRepo::claim_due(&pool, 10, 60)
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
    }

    /// 可重试失败保留 pending 语义；不可重试失败落 settled + error。
    #[tokio::test]
    async fn retry_and_rejection_have_distinct_terminal_states() {
        let Some(pool) = pool_or_skip("retry_and_rejection_have_distinct_terminal_states").await
        else {
            return;
        };
        let retry_id = format!("sb-retry-{}", uuid::Uuid::now_v7());
        let reject_id = format!("sb-reject-{}", uuid::Uuid::now_v7());
        for id in [&retry_id, &reject_id] {
            SandboxRunRepo::insert_closed(
                &pool,
                &sample("docker", id, Utc::now() - TimeDelta::minutes(5)),
            )
            .await
            .expect("写入");
        }
        let claimed = SandboxRunRepo::claim_due(&pool, 10_000, 60)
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
            &pool,
            &retry_row.provider,
            &retry_row.sandbox_id,
            retry_row.started_at,
            "console 502",
            Utc::now() + TimeDelta::seconds(1),
        )
        .await
        .expect("重试落库");
        SandboxRunRepo::mark_rejected(
            &pool,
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
        .fetch_all(&pool)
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
    }
}
