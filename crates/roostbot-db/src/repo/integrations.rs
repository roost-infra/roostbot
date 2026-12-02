//! 集成账号仓储（迁移 `0017_integration_accounts.sql`）。
//!
//! 唯一不变量是 `unique (user_id, provider, account_ref)`：同一用户、同一
//! provider、同一上游账号只保留一行，写入一律 `on conflict … do update`
//! （重新绑定 / 重新授权覆盖旧凭据，`created_at` 不变）。
//!
//! 时间戳在数据库里是 `timestamptz`，`FromRow` 直接映射成 `DateTime<Utc>`；
//! 对外（HTTP）由 API 层格式化成 RFC 3339。

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

/// 一行集成账号。`ciphertext` 是 `SecretBox` 的输出，不是明文。
#[derive(Debug, Clone, FromRow)]
pub struct IntegrationAccountRow {
    pub id: Uuid,
    pub user_id: String,
    pub provider: String,
    pub account_ref: String,
    pub ciphertext: Vec<u8>,
    pub fingerprint: String,
    pub status: String,
    pub meta: serde_json::Value,
    pub expires_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// upsert 的输入（`id` / 时间戳由 SQL 决定）。
#[derive(Debug, Clone)]
pub struct NewIntegrationAccountRow {
    pub id: Uuid,
    pub user_id: String,
    pub provider: String,
    pub account_ref: String,
    pub ciphertext: Vec<u8>,
    pub fingerprint: String,
    pub status: String,
    pub meta: serde_json::Value,
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default)]
pub struct IntegrationRepo;

const COLUMNS: &str = "id, user_id, provider, account_ref, ciphertext, fingerprint, status, \
                       meta, expires_at, created_at, updated_at";

impl IntegrationRepo {
    /// 列一个用户某个 provider 的全部账号（含 `pending` 流程行）。
    pub async fn list(
        pool: &PgPool,
        user_id: &str,
        provider: &str,
    ) -> Result<Vec<IntegrationAccountRow>, sqlx::Error> {
        sqlx::query_as::<_, IntegrationAccountRow>(&format!(
            "select {COLUMNS} from integration_accounts \
             where user_id = $1 and provider = $2 order by updated_at desc"
        ))
        .bind(user_id)
        .bind(provider)
        .fetch_all(pool)
        .await
    }

    /// 按主键三元组取一行。
    pub async fn get(
        pool: &PgPool,
        user_id: &str,
        provider: &str,
        account_ref: &str,
    ) -> Result<Option<IntegrationAccountRow>, sqlx::Error> {
        sqlx::query_as::<_, IntegrationAccountRow>(&format!(
            "select {COLUMNS} from integration_accounts \
             where user_id = $1 and provider = $2 and account_ref = $3"
        ))
        .bind(user_id)
        .bind(provider)
        .bind(account_ref)
        .fetch_optional(pool)
        .await
    }

    /// 覆盖写入。冲突键是 `(user_id, provider, account_ref)`，`created_at` 保留，
    /// `updated_at` 由 `now()` 推进。
    pub async fn upsert<'e, E>(
        executor: E,
        row: &NewIntegrationAccountRow,
    ) -> Result<IntegrationAccountRow, sqlx::Error>
    where
        E: sqlx::Executor<'e, Database = sqlx::Postgres>,
    {
        sqlx::query_as::<_, IntegrationAccountRow>(&format!(
            "insert into integration_accounts \
                 (id, user_id, provider, account_ref, ciphertext, fingerprint, status, meta, expires_at) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
             on conflict (user_id, provider, account_ref) do update set \
                 ciphertext = excluded.ciphertext, \
                 fingerprint = excluded.fingerprint, \
                 status = excluded.status, \
                 meta = excluded.meta, \
                 expires_at = excluded.expires_at, \
                 updated_at = now() \
             returning {COLUMNS}"
        ))
        .bind(row.id)
        .bind(&row.user_id)
        .bind(&row.provider)
        .bind(&row.account_ref)
        .bind(&row.ciphertext)
        .bind(&row.fingerprint)
        .bind(&row.status)
        .bind(&row.meta)
        .bind(row.expires_at)
        .fetch_one(executor)
        .await
    }

    /// 事务内按主键三元组取一行并加行锁（`for update`）。
    ///
    /// 配合咨询锁把同一 `(user_id, provider, account_ref)` 的
    /// "读范围 → 合并 → 写" 串行化；单独 `for update` 覆盖不了"行还不存在"
    /// 的首写竞争，所以调用方要先拿 `pg_advisory_xact_lock`。
    pub async fn get_for_update(
        conn: &mut sqlx::PgConnection,
        user_id: &str,
        provider: &str,
        account_ref: &str,
    ) -> Result<Option<IntegrationAccountRow>, sqlx::Error> {
        sqlx::query_as::<_, IntegrationAccountRow>(&format!(
            "select {COLUMNS} from integration_accounts \
             where user_id = $1 and provider = $2 and account_ref = $3 for update"
        ))
        .bind(user_id)
        .bind(provider)
        .bind(account_ref)
        .fetch_optional(conn)
        .await
    }

    /// 删一行；返回是否删到。
    pub async fn delete(
        pool: &PgPool,
        user_id: &str,
        provider: &str,
        account_ref: &str,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "delete from integration_accounts \
             where user_id = $1 and provider = $2 and account_ref = $3",
        )
        .bind(user_id)
        .bind(provider)
        .bind(account_ref)
        .execute(pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// 删某用户某 provider 的全部行；返回删除行数。
    pub async fn delete_provider(
        pool: &PgPool,
        user_id: &str,
        provider: &str,
    ) -> Result<u64, sqlx::Error> {
        let result =
            sqlx::query("delete from integration_accounts where user_id = $1 and provider = $2")
                .bind(user_id)
                .bind(provider)
                .execute(pool)
                .await?;
        Ok(result.rows_affected())
    }
}
