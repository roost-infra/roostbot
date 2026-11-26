//! 自动化仓储（迁移 `0011_automations.sql`）。
//!
//! 并发原语：
//! - `due_for_update` 用 `for update skip locked` 认领到期行：多 worker 同时扫，
//!   只有一行被拿到；认领、推进 `next_run_at`、插执行记录、排 `automation_fire`
//!   全在调用方的事务里，**不存在"认领了但没推进"的窗口**；
//! - 熔断是单条 CAS：`consecutive_failures + 1 >= $max` 时同一条 update 把
//!   `enabled = false` 与 `next_run_at = null` 一起写掉，不靠应用层读改写；
//! - 手动触发只插执行记录 + job，不动 `next_run_at`（不改变调度节奏）。
//!
//! 时间戳统一按 UTC、毫秒精度、RFC 3339 输出（与其它仓储一致）。

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgConnection, PgPool};
use uuid::Uuid;

/// `timestamptz` → RFC 3339（UTC，毫秒，`Z`）。
const RFC3339_SQL: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'";

/// `automation_fire`：worker 消费后起回合。**唯一**的 job kind 来源。
pub const AUTOMATION_FIRE_JOB: &str = "automation_fire";

fn automation_columns() -> String {
    format!(
        "id, user_id, target_kind, target_id, cron, prompt, delivery, enabled, \
         to_char(next_run_at at time zone 'UTC', {RFC3339_SQL}) as next_run_at, \
         last_error, consecutive_failures, \
         to_char(created_at at time zone 'UTC', {RFC3339_SQL}) as created_at, \
         to_char(updated_at at time zone 'UTC', {RFC3339_SQL}) as updated_at"
    )
}

fn execution_columns() -> String {
    format!(
        "id, automation_id, status, trigger_kind, \
         to_char(scheduled_for at time zone 'UTC', {RFC3339_SQL}) as scheduled_for, \
         run_id, error, \
         to_char(created_at at time zone 'UTC', {RFC3339_SQL}) as created_at, \
         to_char(finished_at at time zone 'UTC', {RFC3339_SQL}) as finished_at"
    )
}

/// 一行自动化。`target_kind` / `delivery` 保持数据库字符串，由存储层映射成枚举。
#[derive(Debug, Clone, FromRow)]
pub struct AutomationRow {
    pub id: Uuid,
    pub user_id: String,
    pub target_kind: String,
    pub target_id: Uuid,
    pub cron: String,
    pub prompt: String,
    pub delivery: String,
    pub enabled: bool,
    pub next_run_at: Option<String>,
    pub last_error: Option<String>,
    pub consecutive_failures: i32,
    pub created_at: String,
    pub updated_at: String,
}

/// 建一条自动化的输入（时间与默认值由存储/数据库决定）。
#[derive(Debug, Clone)]
pub struct NewAutomationRow {
    pub id: Uuid,
    pub user_id: String,
    pub target_kind: String,
    pub target_id: Uuid,
    pub cron: String,
    pub prompt: String,
    pub delivery: String,
    pub enabled: bool,
    pub next_run_at: Option<DateTime<Utc>>,
}

/// 一行执行记录。
#[derive(Debug, Clone, FromRow)]
pub struct ExecutionRow {
    pub id: Uuid,
    pub automation_id: Uuid,
    pub status: String,
    pub trigger_kind: String,
    pub scheduled_for: String,
    pub run_id: Option<Uuid>,
    pub error: Option<String>,
    pub created_at: String,
    pub finished_at: Option<String>,
}

/// 建一条执行记录的输入。
#[derive(Debug, Clone)]
pub struct NewExecutionRow {
    pub id: Uuid,
    pub automation_id: Uuid,
    pub status: String,
    pub trigger_kind: String,
    pub scheduled_for: DateTime<Utc>,
}

/// `next_run_at` 的更新方式。
///
/// 用显式三态而不是 `Option<DateTime>`：暂停要清空、编辑其它字段要保留、
/// 改 cron / 恢复要重算——三种意图不能都压进 `None`。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NextRunUpdate {
    #[default]
    Keep,
    Clear,
    Set(DateTime<Utc>),
}

impl NextRunUpdate {
    const fn mode(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Clear => "clear",
            Self::Set(_) => "set",
        }
    }

    const fn at(self) -> Option<DateTime<Utc>> {
        match self {
            Self::Set(at) => Some(at),
            Self::Keep | Self::Clear => None,
        }
    }
}

/// 部分更新。`None` 表示该字段不动。
#[derive(Debug, Clone, Default)]
pub struct AutomationUpdateRow {
    pub cron: Option<String>,
    pub prompt: Option<String>,
    pub target_id: Option<Uuid>,
    pub delivery: Option<String>,
    pub enabled: Option<bool>,
    pub next_run: NextRunUpdate,
}

#[derive(Debug, Clone, Default)]
pub struct AutomationRepo;

impl AutomationRepo {
    pub async fn create(
        pool: &PgPool,
        new: &NewAutomationRow,
    ) -> Result<AutomationRow, sqlx::Error> {
        sqlx::query(
            "insert into automations \
                 (id, user_id, target_kind, target_id, cron, prompt, delivery, enabled, next_run_at) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(new.id)
        .bind(&new.user_id)
        .bind(&new.target_kind)
        .bind(new.target_id)
        .bind(&new.cron)
        .bind(&new.prompt)
        .bind(&new.delivery)
        .bind(new.enabled)
        .bind(new.next_run_at)
        .execute(pool)
        .await?;
        Self::get(pool, new.id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)
    }

    pub async fn get(pool: &PgPool, id: Uuid) -> Result<Option<AutomationRow>, sqlx::Error> {
        let sql = format!(
            "select {} from automations where id = $1",
            automation_columns()
        );
        sqlx::query_as::<_, AutomationRow>(&sql)
            .bind(id)
            .fetch_optional(pool)
            .await
    }

    pub async fn list_by_user(
        pool: &PgPool,
        user_id: &str,
        limit: i64,
    ) -> Result<Vec<AutomationRow>, sqlx::Error> {
        let sql = format!(
            "select {} from automations where user_id = $1 order by created_at desc, id desc limit $2",
            automation_columns()
        );
        sqlx::query_as::<_, AutomationRow>(&sql)
            .bind(user_id)
            .bind(limit)
            .fetch_all(pool)
            .await
    }

    /// 部分更新。归属过滤写在 `where` 里，返回 `None` = 不存在或不是本人。
    pub async fn update(
        pool: &PgPool,
        id: Uuid,
        user_id: &str,
        patch: &AutomationUpdateRow,
    ) -> Result<Option<AutomationRow>, sqlx::Error> {
        let sql = format!(
            "update automations set \
                 cron = coalesce($3, cron), \
                 prompt = coalesce($4, prompt), \
                 target_id = coalesce($5, target_id), \
                 delivery = coalesce($6, delivery), \
                 enabled = coalesce($7, enabled), \
                 next_run_at = case $8 when 'clear' then null when 'set' then $9 else next_run_at end, \
                 updated_at = now() \
             where id = $1 and user_id = $2 \
             returning {}",
            automation_columns()
        );
        sqlx::query_as::<_, AutomationRow>(&sql)
            .bind(id)
            .bind(user_id)
            .bind(patch.cron.as_deref())
            .bind(patch.prompt.as_deref())
            .bind(patch.target_id)
            .bind(patch.delivery.as_deref())
            .bind(patch.enabled)
            .bind(patch.next_run.mode())
            .bind(patch.next_run.at())
            .fetch_optional(pool)
            .await
    }

    /// 删除。返回是否真的删了（`false` = 不存在或不是本人）。
    pub async fn delete(pool: &PgPool, id: Uuid, user_id: &str) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query("delete from automations where id = $1 and user_id = $2")
            .bind(id)
            .bind(user_id)
            .execute(pool)
            .await?
            .rows_affected();
        Ok(affected == 1)
    }

    /// 认领到期行：**在调用方事务里**执行，锁一直持有到事务提交。
    ///
    /// `for update skip locked` 让第二个 worker 直接跳过被锁的行；
    /// 而认领行的 `next_run_at` 还没推进，所以"跳过"就是"这一次认领不到"，
    /// 不会误把同一行再发一遍。
    pub async fn due_for_update(
        tx: &mut PgConnection,
        now: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<AutomationRow>, sqlx::Error> {
        let sql = format!(
            "select {} from automations \
             where enabled and next_run_at is not null and next_run_at <= $1 \
             order by next_run_at, id \
             for update skip locked \
             limit $2",
            automation_columns()
        );
        sqlx::query_as::<_, AutomationRow>(&sql)
            .bind(now)
            .bind(limit)
            .fetch_all(tx)
            .await
    }

    /// 推进调度指针（与认领同一事务）。
    pub async fn advance_next_run(
        tx: &mut PgConnection,
        id: Uuid,
        next_run_at: DateTime<Utc>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("update automations set next_run_at = $2, updated_at = now() where id = $1")
            .bind(id)
            .bind(next_run_at)
            .execute(tx)
            .await?;
        Ok(())
    }

    /// 认领时发现 cron 已无法解析（理论上创建时已校验）：停用并记原因。
    pub async fn disable_broken(
        tx: &mut PgConnection,
        id: Uuid,
        error: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "update automations \
             set enabled = false, next_run_at = null, last_error = $2, updated_at = now() \
             where id = $1",
        )
        .bind(id)
        .bind(error)
        .execute(tx)
        .await?;
        Ok(())
    }

    /// 插一条执行记录。
    pub async fn insert_execution(
        executor: &mut PgConnection,
        new: &NewExecutionRow,
    ) -> Result<ExecutionRow, sqlx::Error> {
        sqlx::query(
            "insert into automation_executions \
                 (id, automation_id, status, trigger_kind, scheduled_for) \
             values ($1, $2, $3, $4, $5)",
        )
        .bind(new.id)
        .bind(new.automation_id)
        .bind(&new.status)
        .bind(&new.trigger_kind)
        .bind(new.scheduled_for)
        .execute(&mut *executor)
        .await?;
        Self::get_execution_conn(&mut *executor, new.id)
            .await?
            .ok_or(sqlx::Error::RowNotFound)
    }

    /// 同一事务里排一条 `automation_fire`。
    pub async fn enqueue_fire(
        executor: &mut PgConnection,
        automation_id: Uuid,
        execution_id: Uuid,
        manual: bool,
    ) -> Result<Uuid, sqlx::Error> {
        let id = Uuid::now_v7();
        let payload = serde_json::json!({
            "automation_id": automation_id,
            "execution_id": execution_id,
            "manual": manual,
        });
        sqlx::query("insert into jobs (id, kind, payload) values ($1, $2, $3)")
            .bind(id)
            .bind(AUTOMATION_FIRE_JOB)
            .bind(payload)
            .execute(executor)
            .await?;
        Ok(id)
    }

    async fn get_execution_conn(
        executor: &mut PgConnection,
        id: Uuid,
    ) -> Result<Option<ExecutionRow>, sqlx::Error> {
        let sql = format!(
            "select {} from automation_executions where id = $1",
            execution_columns()
        );
        sqlx::query_as::<_, ExecutionRow>(&sql)
            .bind(id)
            .fetch_optional(executor)
            .await
    }

    pub async fn get_execution(
        pool: &PgPool,
        automation_id: Uuid,
        execution_id: Uuid,
    ) -> Result<Option<ExecutionRow>, sqlx::Error> {
        let sql = format!(
            "select {} from automation_executions where id = $1 and automation_id = $2",
            execution_columns()
        );
        sqlx::query_as::<_, ExecutionRow>(&sql)
            .bind(execution_id)
            .bind(automation_id)
            .fetch_optional(pool)
            .await
    }

    pub async fn list_executions(
        pool: &PgPool,
        automation_id: Uuid,
        limit: i64,
    ) -> Result<Vec<ExecutionRow>, sqlx::Error> {
        let sql = format!(
            "select {} from automation_executions where automation_id = $1 \
             order by scheduled_for desc, id desc limit $2",
            execution_columns()
        );
        sqlx::query_as::<_, ExecutionRow>(&sql)
            .bind(automation_id)
            .bind(limit)
            .fetch_all(pool)
            .await
    }

    /// 用户维度的执行记录（跨自动化，按计划时间倒序）。
    ///
    /// 列清单手写一份带 `e.` 前缀的展开：`execution_columns()` 是给单表查询用的，
    /// 直接拼到 join 里会撞上 `automation_id` 这类同名列。
    pub async fn list_user_executions(
        pool: &PgPool,
        user_id: &str,
        limit: i64,
    ) -> Result<Vec<ExecutionRow>, sqlx::Error> {
        let list = format!(
            "e.id, e.automation_id, e.status, e.trigger_kind, \
             to_char(e.scheduled_for at time zone 'UTC', {RFC3339_SQL}) as scheduled_for, \
             e.run_id, e.error, \
             to_char(e.created_at at time zone 'UTC', {RFC3339_SQL}) as created_at, \
             to_char(e.finished_at at time zone 'UTC', {RFC3339_SQL}) as finished_at"
        );
        let sql = format!(
            "select {list} from automation_executions e \
             join automations a on a.id = e.automation_id \
             where a.user_id = $1 \
             order by e.scheduled_for desc, e.id desc limit $2"
        );
        sqlx::query_as::<_, ExecutionRow>(&sql)
            .bind(user_id)
            .bind(limit)
            .fetch_all(pool)
            .await
    }

    /// 成功：清零连续失败、清掉 last_error，执行记录标 fired + run_id。
    ///
    /// 两条 update 放同一事务：计数与执行记录不能只落一半。
    pub async fn record_success(
        pool: &PgPool,
        automation_id: Uuid,
        execution_id: Uuid,
        run_id: Uuid,
    ) -> Result<(), sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query(
            "update automations \
             set consecutive_failures = 0, last_error = null, updated_at = now() \
             where id = $1",
        )
        .bind(automation_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "update automation_executions \
             set status = 'fired', run_id = $3, error = null, finished_at = now() \
             where id = $2 and automation_id = $1",
        )
        .bind(automation_id)
        .bind(execution_id)
        .bind(run_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// 失败：计数 +1；达到熔断阈值时在**同一条 update** 里停用并清空调度指针。
    ///
    /// 返回更新后的自动化行，调用方据此知道是否刚刚熔断。
    pub async fn record_failure(
        pool: &PgPool,
        automation_id: Uuid,
        execution_id: Uuid,
        error: &str,
        max_failures: i32,
    ) -> Result<Option<AutomationRow>, sqlx::Error> {
        let mut tx = pool.begin().await?;
        let sql = format!(
            "update automations set \
                 consecutive_failures = consecutive_failures + 1, \
                 last_error = $2, \
                 enabled = case when consecutive_failures + 1 >= $3 then false else enabled end, \
                 next_run_at = case when consecutive_failures + 1 >= $3 then null else next_run_at end, \
                 updated_at = now() \
             where id = $1 \
             returning {}",
            automation_columns()
        );
        let row = sqlx::query_as::<_, AutomationRow>(&sql)
            .bind(automation_id)
            .bind(error)
            .bind(max_failures)
            .fetch_optional(&mut *tx)
            .await?;
        sqlx::query(
            "update automation_executions \
             set status = 'failed', error = $3, finished_at = now() \
             where id = $2 and automation_id = $1",
        )
        .bind(automation_id)
        .bind(execution_id)
        .bind(error)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    /// 把一条待决/已完成的执行记录标成 skipped / dismissed。
    ///
    /// 已经是终态的行不动（幂等：重复点跳过/忽略都回同一状态）。
    pub async fn resolve_execution(
        pool: &PgPool,
        automation_id: Uuid,
        execution_id: Uuid,
        status: &str,
    ) -> Result<Option<ExecutionRow>, sqlx::Error> {
        let sql = format!(
            "update automation_executions set status = $3, finished_at = now() \
             where id = $2 and automation_id = $1 and status not in ('skipped','dismissed') \
             returning {}",
            execution_columns()
        );
        sqlx::query_as::<_, ExecutionRow>(&sql)
            .bind(automation_id)
            .bind(execution_id)
            .bind(status)
            .fetch_optional(pool)
            .await
    }

    pub async fn delivery_default(
        pool: &PgPool,
        user_id: &str,
    ) -> Result<Option<String>, sqlx::Error> {
        let row: Option<(String,)> =
            sqlx::query_as("select delivery from automation_delivery_defaults where user_id = $1")
                .bind(user_id)
                .fetch_optional(pool)
                .await?;
        Ok(row.map(|(delivery,)| delivery))
    }

    /// 写默认投递方式，并把该用户已有自动化的 `delivery` 一起刷新。
    pub async fn set_delivery_default(
        pool: &PgPool,
        user_id: &str,
        delivery: &str,
    ) -> Result<(), sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query(
            "insert into automation_delivery_defaults (user_id, delivery) values ($1, $2) \
             on conflict (user_id) do update set delivery = excluded.delivery, updated_at = now()",
        )
        .bind(user_id)
        .bind(delivery)
        .execute(&mut *tx)
        .await?;
        sqlx::query("update automations set delivery = $2, updated_at = now() where user_id = $1")
            .bind(user_id)
            .bind(delivery)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
