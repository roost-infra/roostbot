//! 自动化仓储（迁移 `0011_automations.sql` + `0036_automations_align.sql`）。
//!
//! 并发原语：
//! - `due_for_update` 用 `for update skip locked` 认领到期行：多 worker 同时扫，
//!   只有一行被拿到；认领、推进 `next_run_at`、插执行记录、排 `automation_fire`
//!   全在调用方的事务里，**不存在"认领了但没推进"的窗口**；
//! - 熔断是单条 CAS：`consecutive_failures + 1 >= max_failures` 时同一条 update
//!   把 `enabled = false`、`next_run_at = null`、`disable_reason = 'max_failures'`
//!   一起写掉，不靠应用层读改写；
//! - 状态转换（pending → running → waiting → running）都是带 `status in (...)` 的
//!   CAS，重复消费同一条执行记录不会起两个回合；
//! - 手动触发只插执行记录 + job，不动 `next_run_at`（不改变调度节奏）。
//!
//! 时间戳统一按 UTC、毫秒精度、RFC 3339 输出（与其它仓储一致）。

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{FromRow, PgConnection, PgPool};
use uuid::Uuid;

/// `timestamptz` → RFC 3339（UTC，毫秒，`Z`）。
const RFC3339_SQL: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'";

/// `automation_fire`：worker 消费后起回合。**唯一**的 job kind 来源。
pub const AUTOMATION_FIRE_JOB: &str = "automation_fire";

fn automation_columns() -> String {
    // 新列是权威；旧列 `cron` / `prompt` 只在迁移前的行（或回滚写入）里兜底。
    format!(
        "id, user_id, \
         coalesce(name, '') as name, \
         description, \
         coalesce(trigger_type, 'cron') as trigger_type, \
         coalesce(cron_expression, cron) as cron_expression, \
         coalesce(timezone, 'UTC') as timezone, \
         trigger_config, \
         to_char(next_run_at at time zone 'UTC', {RFC3339_SQL}) as next_run_at, \
         to_char(last_run_at at time zone 'UTC', {RFC3339_SQL}) as last_run_at, \
         coalesce(instruction, prompt) as instruction, \
         workspace_id, llm_model, bot_id, \
         coalesce(thread_strategy, 'continue') as thread_strategy, \
         conversation_thread_id, enabled, \
         coalesce(max_failures, 3) as max_failures, \
         consecutive_failures, disable_reason, delivery_config, metadata, last_error, \
         to_char(created_at at time zone 'UTC', {RFC3339_SQL}) as created_at, \
         to_char(updated_at at time zone 'UTC', {RFC3339_SQL}) as updated_at"
    )
}

fn execution_columns() -> String {
    format!(
        "id, automation_id, status, trigger_kind, \
         to_char(scheduled_for at time zone 'UTC', {RFC3339_SQL}) as scheduled_for, \
         to_char(started_at at time zone 'UTC', {RFC3339_SQL}) as started_at, \
         to_char(finished_at at time zone 'UTC', {RFC3339_SQL}) as completed_at, \
         run_id, error as error_message, skip_reason, failure_reason, delivery_result, \
         conversation_thread_id, \
         to_char(created_at at time zone 'UTC', {RFC3339_SQL}) as created_at, \
         to_char(dismissed_at at time zone 'UTC', {RFC3339_SQL}) as dismissed_at"
    )
}

/// 一行自动化。
#[derive(Debug, Clone, FromRow)]
pub struct AutomationRow {
    pub id: Uuid,
    pub user_id: String,
    pub name: String,
    pub description: Option<String>,
    pub trigger_type: String,
    pub cron_expression: Option<String>,
    pub timezone: String,
    pub trigger_config: Option<Value>,
    pub next_run_at: Option<String>,
    pub last_run_at: Option<String>,
    pub instruction: String,
    pub workspace_id: Option<Uuid>,
    pub llm_model: Option<String>,
    pub bot_id: Option<Uuid>,
    pub thread_strategy: String,
    pub conversation_thread_id: Option<Uuid>,
    pub enabled: bool,
    pub max_failures: i32,
    pub consecutive_failures: i32,
    pub disable_reason: Option<String>,
    pub delivery_config: Option<Value>,
    pub metadata: Option<Value>,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// 建一条自动化的输入。旧列由仓储从新字段派生写入。
#[derive(Debug, Clone)]
pub struct NewAutomationRow {
    pub id: Uuid,
    pub user_id: String,
    pub name: String,
    pub description: Option<String>,
    pub trigger_type: String,
    pub cron_expression: Option<String>,
    pub timezone: String,
    pub trigger_config: Option<Value>,
    pub next_run_at: Option<DateTime<Utc>>,
    pub instruction: String,
    pub workspace_id: Option<Uuid>,
    pub llm_model: Option<String>,
    pub bot_id: Option<Uuid>,
    pub thread_strategy: String,
    pub conversation_thread_id: Option<Uuid>,
    pub enabled: bool,
    pub max_failures: i32,
    pub delivery_config: Option<Value>,
    pub metadata: Option<Value>,
}

/// 一行执行记录。
#[derive(Debug, Clone, FromRow)]
pub struct ExecutionRow {
    pub id: Uuid,
    pub automation_id: Uuid,
    pub status: String,
    pub trigger_kind: String,
    pub scheduled_for: String,
    pub started_at: Option<String>,
    pub completed_at: Option<String>,
    pub run_id: Option<Uuid>,
    pub error_message: Option<String>,
    pub skip_reason: Option<String>,
    pub failure_reason: Option<String>,
    pub delivery_result: Option<Value>,
    pub conversation_thread_id: Option<Uuid>,
    pub created_at: String,
    pub dismissed_at: Option<String>,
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

/// 部分更新。`None` 表示该字段不动。
#[derive(Debug, Clone, Default)]
pub struct AutomationUpdateRow {
    pub name: Option<String>,
    pub description: Option<String>,
    pub cron_expression: Option<String>,
    pub timezone: Option<String>,
    pub trigger_config: Option<Value>,
    pub instruction: Option<String>,
    pub workspace_id: Option<Uuid>,
    pub llm_model: Option<String>,
    pub bot_id: Option<Uuid>,
    pub thread_strategy: Option<String>,
    pub conversation_thread_id: Option<Uuid>,
    pub enabled: Option<bool>,
    pub max_failures: Option<i32>,
    pub delivery_config: Option<Value>,
    pub metadata: Option<Value>,
    /// `None` = 保留；`Some(None)` = 清空；`Some(Some(t))` = 写入。
    pub next_run_at: Option<Option<DateTime<Utc>>>,
}

#[derive(Debug, Clone, Default)]
pub struct AutomationRepo;

impl AutomationRepo {
    pub async fn create(
        pool: &PgPool,
        new: &NewAutomationRow,
    ) -> Result<AutomationRow, sqlx::Error> {
        // 旧列保留（迁移 0036 的兼容读）：prompt/cron/target_* 仍然非空或有 check，
        // 写入时从新字段派生，回滚到旧版本仍能读同一行。
        let legacy_target = new
            .conversation_thread_id
            .or(new.workspace_id)
            .unwrap_or_else(Uuid::nil);
        sqlx::query(
            "insert into automations \
                 (id, user_id, name, description, trigger_type, cron_expression, timezone, \
                  trigger_config, next_run_at, instruction, workspace_id, llm_model, bot_id, \
                  thread_strategy, conversation_thread_id, enabled, max_failures, \
                  delivery_config, metadata, \
                  target_kind, target_id, cron, prompt, delivery) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                     $16, $17, $18, $19, 'thread', $20, $21, $22, 'thread')",
        )
        .bind(new.id)
        .bind(&new.user_id)
        .bind(&new.name)
        .bind(&new.description)
        .bind(&new.trigger_type)
        .bind(&new.cron_expression)
        .bind(&new.timezone)
        .bind(&new.trigger_config)
        .bind(new.next_run_at)
        .bind(&new.instruction)
        .bind(new.workspace_id)
        .bind(&new.llm_model)
        .bind(new.bot_id)
        .bind(&new.thread_strategy)
        .bind(new.conversation_thread_id)
        .bind(new.enabled)
        .bind(new.max_failures)
        .bind(&new.delivery_config)
        .bind(&new.metadata)
        .bind(legacy_target)
        .bind(new.cron_expression.clone().unwrap_or_default())
        .bind(&new.instruction)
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
        let (next_clear, next_set) = match patch.next_run_at {
            Some(None) => (true, None),
            Some(Some(at)) => (false, Some(at)),
            None => (false, None),
        };
        let sql = format!(
            "update automations set \
                 name = coalesce($3, name), \
                 description = coalesce($4, description), \
                 cron_expression = coalesce($5, cron_expression), \
                 cron = coalesce($5, cron), \
                 timezone = coalesce($6, timezone), \
                 trigger_config = coalesce($7, trigger_config), \
                 instruction = coalesce($8, instruction), \
                 prompt = coalesce($8, prompt), \
                 workspace_id = coalesce($9, workspace_id), \
                 llm_model = coalesce($10, llm_model), \
                 bot_id = coalesce($11, bot_id), \
                 thread_strategy = coalesce($12, thread_strategy), \
                 conversation_thread_id = coalesce($13, conversation_thread_id), \
                 enabled = coalesce($14, enabled), \
                 disable_reason = case when coalesce($14, enabled) then null else disable_reason end, \
                 max_failures = coalesce($15, max_failures), \
                 delivery_config = coalesce($16, delivery_config), \
                 metadata = coalesce($17, metadata), \
                 next_run_at = case when $18 then null when $19 then $20 else next_run_at end, \
                 updated_at = now() \
             where id = $1 and user_id = $2 \
             returning {}",
            automation_columns()
        );
        sqlx::query_as::<_, AutomationRow>(&sql)
            .bind(id)
            .bind(user_id)
            .bind(patch.name.as_deref())
            .bind(patch.description.as_deref())
            .bind(patch.cron_expression.as_deref())
            .bind(patch.timezone.as_deref())
            .bind(patch.trigger_config.as_ref())
            .bind(patch.instruction.as_deref())
            .bind(patch.workspace_id)
            .bind(patch.llm_model.as_deref())
            .bind(patch.bot_id)
            .bind(patch.thread_strategy.as_deref())
            .bind(patch.conversation_thread_id)
            .bind(patch.enabled)
            .bind(patch.max_failures)
            .bind(patch.delivery_config.as_ref())
            .bind(patch.metadata.as_ref())
            .bind(next_clear)
            .bind(next_set.is_some())
            .bind(next_set)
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
    /// `price` 行没有 `next_run_at`，被 `trigger_type` 条件挡在索引外。
    pub async fn due_for_update(
        tx: &mut PgConnection,
        now: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<AutomationRow>, sqlx::Error> {
        let sql = format!(
            "select {} from automations \
             where enabled and next_run_at is not null and next_run_at <= $1 \
               and trigger_type in ('cron', 'once') \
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

    /// 推进调度指针（与认领同一事务）。`None` = 置空（once 已触发）。
    pub async fn set_next_run(
        tx: &mut PgConnection,
        id: Uuid,
        next_run_at: Option<DateTime<Utc>>,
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
        reason: &str,
        error: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "update automations \
             set enabled = false, next_run_at = null, disable_reason = $2, \
                 last_error = $3, updated_at = now() \
             where id = $1",
        )
        .bind(id)
        .bind(reason)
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
                 (id, automation_id, status, trigger_kind, scheduled_for, heartbeat_at) \
             values ($1, $2, $3, $4, $5, now())",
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

    pub async fn last_execution(
        pool: &PgPool,
        automation_id: Uuid,
    ) -> Result<Option<ExecutionRow>, sqlx::Error> {
        let sql = format!(
            "select {} from automation_executions where automation_id = $1 \
             order by scheduled_for desc, id desc limit 1",
            execution_columns()
        );
        sqlx::query_as::<_, ExecutionRow>(&sql)
            .bind(automation_id)
            .fetch_optional(pool)
            .await
    }

    /// 用户维度的执行记录（跨自动化，按计划时间倒序）。
    pub async fn list_user_executions(
        pool: &PgPool,
        user_id: &str,
        limit: i64,
    ) -> Result<Vec<ExecutionRow>, sqlx::Error> {
        let list = format!(
            "e.id, e.automation_id, e.status, e.trigger_kind, \
             to_char(e.scheduled_for at time zone 'UTC', {RFC3339_SQL}) as scheduled_for, \
             to_char(e.started_at at time zone 'UTC', {RFC3339_SQL}) as started_at, \
             to_char(e.finished_at at time zone 'UTC', {RFC3339_SQL}) as completed_at, \
             e.run_id, e.error as error_message, e.skip_reason, e.failure_reason, \
             e.delivery_result, e.conversation_thread_id, \
             to_char(e.created_at at time zone 'UTC', {RFC3339_SQL}) as created_at, \
             to_char(e.dismissed_at at time zone 'UTC', {RFC3339_SQL}) as dismissed_at"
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

    /// `pending`/`waiting` → `running` 的 CAS。
    pub async fn mark_running(
        pool: &PgPool,
        automation_id: Uuid,
        execution_id: Uuid,
        thread_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update automation_executions \
             set status = 'running', conversation_thread_id = $3, \
                 started_at = coalesce(started_at, now()), heartbeat_at = now() \
             where id = $2 and automation_id = $1 and status in ('pending', 'waiting')",
        )
        .bind(automation_id)
        .bind(execution_id)
        .bind(thread_id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected == 1)
    }

    /// `pending`/`waiting`/`running` → `waiting`（线程忙），记下等的是哪条线程。
    pub async fn mark_waiting(
        pool: &PgPool,
        automation_id: Uuid,
        execution_id: Uuid,
        thread_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update automation_executions \
             set status = 'waiting', conversation_thread_id = $3, \
                 started_at = coalesce(started_at, now()), heartbeat_at = now() \
             where id = $2 and automation_id = $1 \
               and status in ('pending', 'waiting', 'running')",
        )
        .bind(automation_id)
        .bind(execution_id)
        .bind(thread_id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected == 1)
    }

    pub async fn touch_execution(pool: &PgPool, execution_id: Uuid) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update automation_executions set heartbeat_at = now() \
             where id = $1 and status in ('pending', 'waiting', 'running')",
        )
        .bind(execution_id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected == 1)
    }

    /// 同一条自动化里是否有排在 `execution_id` 之前的 waiting。
    pub async fn has_earlier_waiting_execution(
        pool: &PgPool,
        automation_id: Uuid,
        execution_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let (exists,): (bool,) = sqlx::query_as(
            "select exists( \
                 select 1 from automation_executions e \
                  where e.automation_id = $1 and e.status = 'waiting' and e.id <> $2 \
                    and (e.scheduled_for, e.created_at, e.id) < ( \
                        select x.scheduled_for, x.created_at, x.id \
                          from automation_executions x where x.id = $2 \
                    ) \
             )",
        )
        .bind(automation_id)
        .bind(execution_id)
        .fetch_one(pool)
        .await?;
        Ok(exists)
    }

    /// 把未结算的执行标成 skipped 并写原因。
    pub async fn settle_skipped(
        pool: &PgPool,
        automation_id: Uuid,
        execution_id: Uuid,
        skip_reason: &str,
    ) -> Result<Option<ExecutionRow>, sqlx::Error> {
        let sql = format!(
            "update automation_executions \
             set status = 'skipped', skip_reason = $3, error = null, \
                 finished_at = now(), heartbeat_at = now() \
             where id = $2 and automation_id = $1 \
               and status in ('pending', 'waiting', 'running') \
             returning {}",
            execution_columns()
        );
        sqlx::query_as::<_, ExecutionRow>(&sql)
            .bind(automation_id)
            .bind(execution_id)
            .bind(skip_reason)
            .fetch_optional(pool)
            .await
    }

    /// 成功：清零连续失败、写 `last_run_at`，执行记录 completed。
    ///
    /// 两条 update 放同一事务：计数与执行记录不能只落一半。
    #[allow(clippy::too_many_arguments)]
    pub async fn record_success(
        pool: &PgPool,
        automation_id: Uuid,
        execution_id: Uuid,
        run_id: Uuid,
        thread_id: Uuid,
        delivery_result: &Value,
    ) -> Result<(), sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query(
            "update automations \
             set consecutive_failures = 0, last_error = null, \
                 last_run_at = now(), updated_at = now() \
             where id = $1",
        )
        .bind(automation_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "update automation_executions \
             set status = 'completed', run_id = $3, conversation_thread_id = $4, \
                 delivery_result = $5, error = null, skip_reason = null, \
                 failure_reason = null, started_at = coalesce(started_at, now()), \
                 finished_at = now(), heartbeat_at = now() \
             where id = $2 and automation_id = $1",
        )
        .bind(automation_id)
        .bind(execution_id)
        .bind(run_id)
        .bind(thread_id)
        .bind(delivery_result)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// 失败：计数 +1；达到该行的 `max_failures` 时在**同一条 update** 里停用、
    /// 清空调度指针并写 `disable_reason = 'max_failures'`。
    ///
    /// 返回更新后的自动化行，调用方据此知道是否刚刚熔断。
    pub async fn record_failure(
        pool: &PgPool,
        automation_id: Uuid,
        execution_id: Uuid,
        error: &str,
        failure_reason: &str,
    ) -> Result<Option<AutomationRow>, sqlx::Error> {
        let mut tx = pool.begin().await?;
        let sql = format!(
            "update automations set \
                 consecutive_failures = consecutive_failures + 1, \
                 last_error = $2, \
                 last_run_at = now(), \
                 enabled = case when consecutive_failures + 1 >= max_failures \
                                then false else enabled end, \
                 next_run_at = case when consecutive_failures + 1 >= max_failures \
                                    then null else next_run_at end, \
                 disable_reason = case when consecutive_failures + 1 >= max_failures \
                                       then 'max_failures' else disable_reason end, \
                 updated_at = now() \
             where id = $1 \
             returning {}",
            automation_columns()
        );
        let row = sqlx::query_as::<_, AutomationRow>(&sql)
            .bind(automation_id)
            .bind(error)
            .fetch_optional(&mut *tx)
            .await?;
        sqlx::query(
            "update automation_executions \
             set status = 'failed', error = $3, failure_reason = $4, \
                 skip_reason = null, finished_at = now(), heartbeat_at = now() \
             where id = $2 and automation_id = $1 \
               and status in ('pending', 'waiting', 'running')",
        )
        .bind(automation_id)
        .bind(execution_id)
        .bind(error)
        .bind(failure_reason)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row)
    }

    pub async fn set_conversation_thread(
        pool: &PgPool,
        automation_id: Uuid,
        thread_id: Uuid,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "update automations set conversation_thread_id = $2, updated_at = now() where id = $1",
        )
        .bind(automation_id)
        .bind(thread_id)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 用户跳过：只结算 pending/waiting 的行（running 的回合由用户停）。
    pub async fn skip_execution(
        pool: &PgPool,
        automation_id: Uuid,
        execution_id: Uuid,
    ) -> Result<Option<ExecutionRow>, sqlx::Error> {
        let sql = format!(
            "update automation_executions \
             set status = 'skipped', skip_reason = 'user', finished_at = now(), \
                 heartbeat_at = now() \
             where id = $2 and automation_id = $1 and status in ('pending', 'waiting') \
             returning {}",
            execution_columns()
        );
        sqlx::query_as::<_, ExecutionRow>(&sql)
            .bind(automation_id)
            .bind(execution_id)
            .fetch_optional(pool)
            .await
    }

    /// 用户忽略一次失败：`dismissed_at` 写一次；pending/waiting 的行顺手结算。
    pub async fn dismiss_execution(
        pool: &PgPool,
        automation_id: Uuid,
        execution_id: Uuid,
    ) -> Result<Option<ExecutionRow>, sqlx::Error> {
        let sql = format!(
            "update automation_executions \
             set dismissed_at = coalesce(dismissed_at, now()), \
                 status = case when status in ('pending', 'waiting') then 'skipped' else status end, \
                 skip_reason = case when status in ('pending', 'waiting') \
                                    then 'user' else skip_reason end, \
                 finished_at = case when status in ('pending', 'waiting') \
                                    then now() else finished_at end, \
                 heartbeat_at = now() \
             where id = $2 and automation_id = $1 \
             returning {}",
            execution_columns()
        );
        sqlx::query_as::<_, ExecutionRow>(&sql)
            .bind(automation_id)
            .bind(execution_id)
            .fetch_optional(pool)
            .await
    }

    /// 心跳超时仍未结算的执行：标 failed + `failure_reason = interrupted`。
    pub async fn settle_abandoned(
        pool: &PgPool,
        now: DateTime<Utc>,
        idle: chrono::TimeDelta,
    ) -> Result<Vec<(Uuid, Uuid)>, sqlx::Error> {
        let cutoff = now - idle;
        sqlx::query_as(
            "update automation_executions \
             set status = 'failed', failure_reason = 'interrupted', \
                 error = 'service restarted before the run was settled', \
                 finished_at = $1, heartbeat_at = $1 \
             where status in ('pending', 'waiting', 'running') \
               and coalesce(heartbeat_at, started_at, created_at) < $2 \
             returning automation_id, id",
        )
        .bind(now)
        .bind(cutoff)
        .fetch_all(pool)
        .await
    }
}

#[cfg(test)]
mod tests {
    /// 迁移 0036 的口径是"旧行保留旧行为"：这里用文本断言守住两条最容易
    /// 被后来的手改破坏的回填——thread_strategy 与 cron_expression。
    #[test]
    fn migration_backfills_legacy_rows_to_continue_and_cron_compatible() {
        let sql = include_str!("../../migrations/0036_automations_align.sql");
        assert!(sql.contains("cron_expression     text"));
        assert!(sql.contains("add column workspace_id        uuid"));
        assert!(sql.contains("add column llm_model           text"));
        assert!(
            sql.contains("update automations\n   set cron_expression = cron"),
            "旧 cron 必须回填 cron_expression"
        );
        assert!(
            sql.contains("set thread_strategy        = 'continue'"),
            "旧行必须回填 continue，不能悄悄改成 new"
        );
        assert!(
            sql.contains("conversation_thread_id = case"),
            "旧 target_id 必须回填成 pin"
        );
        assert!(
            sql.contains("where status = 'fired'") && sql.contains("where status = 'dismissed'"),
            "旧执行状态必须折叠到新词表"
        );
        assert!(
            sql.contains("'pending', 'waiting', 'running', 'completed'"),
            "新状态词表必须包含 waiting"
        );
    }

    #[test]
    fn due_index_excludes_price_rows() {
        let sql = include_str!("../../migrations/0036_automations_align.sql");
        assert!(
            sql.contains("trigger_type in ('cron', 'once')"),
            "price 没有 next_run_at，不应进到期索引"
        );
    }
}
