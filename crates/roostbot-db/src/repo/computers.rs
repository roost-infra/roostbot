//! 电脑仓储（契约 `docs/contracts/computers.md` §7）。
//!
//! 并发原语（对应迁移 `0016_computers.sql`）：
//! - `computers_kind_provider_ref`：一个供应商沙箱只绑一台机器（23505 → 409）；
//! - `computers_one_primary_per_user`：每人恰好一台主机器；
//!   [`ComputerRepo::make_primary`] 靠"先清旧主、再 CAS 认领 + 部分唯一索引"决出赢家；
//! - tombstone（`status='deleted'`）不占名额：两个部分唯一索引都带 `status <> 'deleted'`。
//!
//! 时间列统一由 SQL 产出 RFC 3339（UTC，毫秒），与 `workspaces` / `share_links` 一致。
//! `provider_ref` / `provider_config` 只在这里与存储层出现，**不进入任何响应**。

use roostbot_core::ComputerId;
use serde_json::Value;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

/// `computers` 的完整行。时间列已由 SQL 渲染成 RFC 3339 字符串。
#[derive(Debug, Clone, FromRow)]
pub struct ComputerRow {
    pub computer_id: Uuid,
    pub user_id: String,
    pub kind: String,
    pub provider_ref: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub is_primary: bool,
    pub status: String,
    pub resource_tier: String,
    pub is_always_on: bool,
    pub os_platform: Option<String>,
    pub os_image: Option<String>,
    pub region: Option<String>,
    pub root_dir: String,
    pub provider_config: Value,
    pub last_error: Option<String>,
    /// RFC 3339（UTC，毫秒）；可为空。
    pub last_activity_at: Option<String>,
    pub stopped_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// 选列清单：所有查询共用，避免某处漏渲染时间列。
fn columns() -> String {
    "computer_id, user_id, kind, provider_ref, name, description, is_primary, status, \
     resource_tier, is_always_on, os_platform, os_image, region, root_dir, provider_config, \
     last_error, \
     case when last_activity_at is null then null else \
       to_char(last_activity_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') end \
       as last_activity_at, \
     case when stopped_at is null then null else \
       to_char(stopped_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') end \
       as stopped_at, \
     to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, \
     to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at"
        .to_owned()
}

/// 新增一台机器。`is_primary` 由 SQL 计算：该用户还没有主机器时自动成为主机器。
#[derive(Debug, Clone, Copy)]
pub struct NewComputerRow<'a> {
    pub computer_id: ComputerId,
    pub user_id: &'a str,
    pub kind: &'a str,
    pub provider_ref: Option<&'a str>,
    pub name: &'a str,
    pub description: Option<&'a str>,
    pub resource_tier: &'a str,
    pub is_always_on: bool,
    pub os_platform: Option<&'a str>,
    pub os_image: Option<&'a str>,
    pub region: Option<&'a str>,
    pub root_dir: &'a str,
    pub provider_config: &'a Value,
}

/// `make_primary` 的结果。CAS 输（已经是主机器）与不存在要能区分。
#[derive(Debug)]
pub enum PrimaryOutcome {
    /// 认领成功。装箱：`ComputerRow` 很大，避免整个 enum 被撑到 440 字节。
    Claimed(Box<ComputerRow>),
    /// 这台机器已经是主机器（CAS 输）。
    AlreadyPrimary,
    /// 不存在或不属于该用户（统一 404）。
    NotFound,
}

#[derive(Debug, Clone, Default)]
pub struct ComputerRepo;

impl ComputerRepo {
    /// 建行。**先落库再起沙箱**（契约 §3.2）：起沙箱失败时行还在，`status=error`。
    pub async fn create(
        pool: &PgPool,
        new: &NewComputerRow<'_>,
    ) -> Result<ComputerRow, sqlx::Error> {
        let sql = format!(
            "insert into computers (computer_id, user_id, kind, provider_ref, name, description, \
                 is_primary, status, resource_tier, is_always_on, os_platform, os_image, region, \
                 root_dir, provider_config) \
             values ($1, $2, $3, $4, $5, $6, \
                 not exists (select 1 from computers c \
                              where c.user_id = $2 and c.is_primary and c.status <> 'deleted'), \
                 'creating', $7, $8, $9, $10, $11, $12, $13) \
             returning {}",
            columns()
        );
        sqlx::query_as::<_, ComputerRow>(&sql)
            .bind(new.computer_id.as_uuid())
            .bind(new.user_id)
            .bind(new.kind)
            .bind(new.provider_ref)
            .bind(new.name)
            .bind(new.description)
            .bind(new.resource_tier)
            .bind(new.is_always_on)
            .bind(new.os_platform)
            .bind(new.os_image)
            .bind(new.region)
            .bind(new.root_dir)
            .bind(new.provider_config)
            .fetch_one(pool)
            .await
    }

    /// 该用户的全部机器（tombstone 不返回），按 `updated_at` 倒序。
    pub async fn list_by_user(
        pool: &PgPool,
        user_id: &str,
    ) -> Result<Vec<ComputerRow>, sqlx::Error> {
        let sql = format!(
            "select {} from computers \
             where user_id = $1 and status <> 'deleted' \
             order by updated_at desc, computer_id desc",
            columns()
        );
        sqlx::query_as::<_, ComputerRow>(&sql)
            .bind(user_id)
            .fetch_all(pool)
            .await
    }

    /// 归属校验写在 SQL 的 `where` 里：不存在与不是本人都是一个结果（404）。
    pub async fn get(
        pool: &PgPool,
        user_id: &str,
        computer_id: ComputerId,
    ) -> Result<Option<ComputerRow>, sqlx::Error> {
        let sql = format!(
            "select {} from computers \
             where computer_id = $1 and user_id = $2 and status <> 'deleted'",
            columns()
        );
        sqlx::query_as::<_, ComputerRow>(&sql)
            .bind(computer_id.as_uuid())
            .bind(user_id)
            .fetch_optional(pool)
            .await
    }

    /// 整行更新可变列。状态机在应用层，但"deleted 不可复活"写在 SQL 里。
    ///
    /// `last_activity_at` / `stopped_at` 用字符串传入并显式 `::timestamptz`：
    /// 上层只有 RFC 3339 字符串，转成 `DateTime` 再 bind 没有额外收益。
    pub async fn update(
        pool: &PgPool,
        row: &ComputerRow,
    ) -> Result<Option<ComputerRow>, sqlx::Error> {
        let sql = format!(
            "update computers set \
                 name = $3, description = $4, provider_ref = $5, status = $6, \
                 resource_tier = $7, is_always_on = $8, provider_config = $9, \
                 last_error = $10, last_activity_at = $11::timestamptz, \
                 stopped_at = $12::timestamptz, updated_at = now() \
             where computer_id = $1 and user_id = $2 and status <> 'deleted' \
             returning {}",
            columns()
        );
        sqlx::query_as::<_, ComputerRow>(&sql)
            .bind(row.computer_id)
            .bind(&row.user_id)
            .bind(&row.name)
            .bind(&row.description)
            .bind(&row.provider_ref)
            .bind(&row.status)
            .bind(&row.resource_tier)
            .bind(row.is_always_on)
            .bind(&row.provider_config)
            .bind(&row.last_error)
            .bind(&row.last_activity_at)
            .bind(&row.stopped_at)
            .fetch_optional(pool)
            .await
    }

    /// 软删：状态置 `deleted` 并让出主机器名额（否则永久占住唯一索引）。
    pub async fn soft_delete(
        pool: &PgPool,
        user_id: &str,
        computer_id: ComputerId,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "update computers set status = 'deleted', is_primary = false, updated_at = now() \
             where computer_id = $1 and user_id = $2 and status <> 'deleted'",
        )
        .bind(computer_id.as_uuid())
        .bind(user_id)
        .execute(pool)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// #231 review：软删与这段沙箱的关闭意图**同一事务**提交。
    ///
    /// worker 只会在事务提交后看到意图：软删失败（回滚）不会把仍在运行的区间
    /// 补写成关闭事实；软删成功而进程在补写事实前退出时，意图仍可被 worker
    /// 补写。返回 `false` = 不存在 / 非本人 / 已删（与 [`Self::soft_delete`] 一致）。
    pub async fn soft_delete_with_close_intent(
        pool: &PgPool,
        user_id: &str,
        computer_id: ComputerId,
        run: &crate::repo::billing::NewSandboxRun,
    ) -> Result<bool, sqlx::Error> {
        let mut tx = pool.begin().await?;
        let deleted = sqlx::query(
            "update computers set status = 'deleted', is_primary = false, updated_at = now() \
             where computer_id = $1 and user_id = $2 and status <> 'deleted'",
        )
        .bind(computer_id.as_uuid())
        .bind(user_id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if deleted {
            sqlx::query(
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
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(deleted)
    }

    /// CAS 切换主机器。
    ///
    /// 顺序是"先清旧主（排除目标）、再认领目标"：
    /// - 目标已是主机器 → 认领 0 行 → [`PrimaryOutcome::AlreadyPrimary`]；
    /// - 两个并发请求抢同一台 → 行锁让后者看到 `is_primary = true` → 一个 409；
    /// - 两个并发请求抢不同机器 → `computers_one_primary_per_user` 让一个提交失败
    ///   （23505，调用方翻译成 `primary_conflict`）。
    pub async fn make_primary(
        pool: &PgPool,
        user_id: &str,
        computer_id: ComputerId,
    ) -> Result<PrimaryOutcome, sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query(
            "update computers set is_primary = false, updated_at = now() \
             where user_id = $1 and is_primary and computer_id <> $2 and status <> 'deleted'",
        )
        .bind(user_id)
        .bind(computer_id.as_uuid())
        .execute(&mut *tx)
        .await?;

        let sql = format!(
            "update computers set is_primary = true, updated_at = now() \
             where computer_id = $1 and user_id = $2 and status <> 'deleted' and not is_primary \
             returning {}",
            columns()
        );
        let claimed = sqlx::query_as::<_, ComputerRow>(&sql)
            .bind(computer_id.as_uuid())
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?;

        if let Some(row) = claimed {
            tx.commit().await?;
            Ok(PrimaryOutcome::Claimed(Box::new(row)))
        } else {
            // 目标是别的用户 / 已软删 / 已经是主机器，三选一。
            let already_primary = sqlx::query_scalar::<_, bool>(
                "select exists (select 1 from computers \
                 where computer_id = $1 and user_id = $2 and status <> 'deleted' \
                   and is_primary)",
            )
            .bind(computer_id.as_uuid())
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
            tx.rollback().await?;
            Ok(if already_primary {
                PrimaryOutcome::AlreadyPrimary
            } else {
                PrimaryOutcome::NotFound
            })
        }
    }

    /// always-on 配额：只数活着的机器（tombstone 不占配额）。
    pub async fn count_always_on(pool: &PgPool, user_id: &str) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar::<_, i64>(
            "select count(*) from computers \
             where user_id = $1 and is_always_on and status <> 'deleted'",
        )
        .bind(user_id)
        .fetch_one(pool)
        .await
    }

    /// 开/关 always-on。
    pub async fn set_always_on(
        pool: &PgPool,
        user_id: &str,
        computer_id: ComputerId,
        enabled: bool,
    ) -> Result<Option<ComputerRow>, sqlx::Error> {
        let sql = format!(
            "update computers set is_always_on = $3, updated_at = now() \
             where computer_id = $1 and user_id = $2 and status <> 'deleted' \
             returning {}",
            columns()
        );
        sqlx::query_as::<_, ComputerRow>(&sql)
            .bind(computer_id.as_uuid())
            .bind(user_id)
            .bind(enabled)
            .fetch_optional(pool)
            .await
    }

    /// 绑定在这台机器上的工作区（id + 目录名）。删除前的 409 与备份都用它。
    pub async fn bound_workspaces(
        pool: &PgPool,
        computer_id: ComputerId,
    ) -> Result<Vec<(Uuid, Option<String>)>, sqlx::Error> {
        sqlx::query_as::<_, (Uuid, Option<String>)>(
            "select id, dir_name from workspaces where computer_id = $1 order by id",
        )
        .bind(computer_id.as_uuid())
        .fetch_all(pool)
        .await
    }

    // ------------------------------------------------------------ SSH

    /// 用户的客户端公钥（没有就是 `None`，由 API 首次生成）。
    pub async fn get_ssh_key(
        pool: &PgPool,
        user_id: &str,
    ) -> Result<Option<SshKeyRow>, sqlx::Error> {
        sqlx::query_as::<_, SshKeyRow>(
            "select user_id, ciphertext, fingerprint, public_key, \
               to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') \
                 as created_at \
             from ssh_client_keys where user_id = $1",
        )
        .bind(user_id)
        .fetch_optional(pool)
        .await
    }

    /// 写入（或覆写）用户的客户端密钥。同一用户只有一把。
    pub async fn put_ssh_key(
        pool: &PgPool,
        user_id: &str,
        ciphertext: &[u8],
        fingerprint: &str,
        public_key: &str,
    ) -> Result<SshKeyRow, sqlx::Error> {
        sqlx::query_as::<_, SshKeyRow>(
            "insert into ssh_client_keys (user_id, ciphertext, fingerprint, public_key) \
             values ($1, $2, $3, $4) \
             on conflict (user_id) do update set \
                 ciphertext = excluded.ciphertext, \
                 fingerprint = excluded.fingerprint, \
                 public_key = excluded.public_key, \
                 created_at = now() \
             returning user_id, ciphertext, fingerprint, public_key, \
               to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') \
                 as created_at",
        )
        .bind(user_id)
        .bind(ciphertext)
        .bind(fingerprint)
        .bind(public_key)
        .fetch_one(pool)
        .await
    }

    pub async fn create_pairing(
        pool: &PgPool,
        token: &str,
        user_id: &str,
        payload: &Value,
        expires_at: &str,
    ) -> Result<SshPairingRow, sqlx::Error> {
        sqlx::query_as::<_, SshPairingRow>(
            "insert into ssh_pairings (token, user_id, payload, expires_at) \
             values ($1, $2, $3, $4::timestamptz) \
             returning token, user_id, status, host_fingerprint, payload, \
               to_char(expires_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') \
                 as expires_at, \
               to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') \
                 as created_at, \
               to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') \
                 as updated_at",
        )
        .bind(token)
        .bind(user_id)
        .bind(payload)
        .bind(expires_at)
        .fetch_one(pool)
        .await
    }

    pub async fn get_pairing(
        pool: &PgPool,
        user_id: &str,
        token: &str,
    ) -> Result<Option<SshPairingRow>, sqlx::Error> {
        sqlx::query_as::<_, SshPairingRow>(
            "select token, user_id, status, host_fingerprint, payload, \
               to_char(expires_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') \
                 as expires_at, \
               to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') \
                 as created_at, \
               to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') \
                 as updated_at \
             from ssh_pairings where token = $1 and user_id = $2",
        )
        .bind(token)
        .bind(user_id)
        .fetch_optional(pool)
        .await
    }

    pub async fn update_pairing(
        pool: &PgPool,
        user_id: &str,
        token: &str,
        status: &str,
        host_fingerprint: Option<&str>,
    ) -> Result<Option<SshPairingRow>, sqlx::Error> {
        sqlx::query_as::<_, SshPairingRow>(
            "update ssh_pairings set status = $3, \
                 host_fingerprint = coalesce($4, host_fingerprint), updated_at = now() \
             where token = $1 and user_id = $2 \
             returning token, user_id, status, host_fingerprint, payload, \
               to_char(expires_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') \
                 as expires_at, \
               to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') \
                 as created_at, \
               to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') \
                 as updated_at",
        )
        .bind(token)
        .bind(user_id)
        .bind(status)
        .bind(host_fingerprint)
        .fetch_optional(pool)
        .await
    }
}

/// `ssh_client_keys` 的一行。`ciphertext` **只进存储层**，绝不出现在 API 响应里。
#[derive(Debug, Clone, FromRow)]
pub struct SshKeyRow {
    pub user_id: String,
    pub ciphertext: Vec<u8>,
    pub fingerprint: String,
    pub public_key: String,
    pub created_at: String,
}

/// `ssh_pairings` 的一行。
#[derive(Debug, Clone, FromRow)]
pub struct SshPairingRow {
    pub token: String,
    pub user_id: String,
    pub status: String,
    pub host_fingerprint: Option<String>,
    pub payload: Value,
    pub expires_at: String,
    pub created_at: String,
    pub updated_at: String,
}
