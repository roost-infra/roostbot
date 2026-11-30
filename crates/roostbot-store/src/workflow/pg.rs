//! Postgres 实现（迁移 `0091_workflows.sql`）。

use async_trait::async_trait;
use serde_json::Value;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use super::{
    NewWorkflowRun, WorkflowRecord, WorkflowRun, WorkflowRunStatus, WorkflowRunStep,
    WorkflowSource, WorkflowStore, WorkflowStoreError,
};

/// `timestamptz` → RFC 3339（UTC，毫秒，`Z`）。
const RFC3339_SQL: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'";

fn workflow_columns() -> String {
    format!(
        "id, owner_id, org_id, name, description, source, definition, definition_hash, \
         version, enabled, \
         to_char(created_at at time zone 'UTC', {RFC3339_SQL}) as created_at, \
         to_char(updated_at at time zone 'UTC', {RFC3339_SQL}) as updated_at"
    )
}

fn run_columns() -> String {
    format!(
        "id, workflow_id, name, owner_id, org_id, thread_id, parent_run_id, status, params, \
         result_ref, error, tokens, current_step, \
         to_char(started_at at time zone 'UTC', {RFC3339_SQL}) as started_at, \
         to_char(ended_at at time zone 'UTC', {RFC3339_SQL}) as ended_at, \
         to_char(created_at at time zone 'UTC', {RFC3339_SQL}) as created_at"
    )
}

#[derive(Debug, Clone, FromRow)]
struct WorkflowRow {
    id: Uuid,
    owner_id: String,
    org_id: Option<Uuid>,
    name: String,
    description: Option<String>,
    source: String,
    definition: Value,
    definition_hash: String,
    version: i64,
    enabled: bool,
    created_at: String,
    updated_at: String,
}

impl From<WorkflowRow> for WorkflowRecord {
    fn from(row: WorkflowRow) -> Self {
        Self {
            id: row.id,
            owner_id: row.owner_id,
            org_id: row.org_id,
            name: row.name,
            description: row.description,
            source: WorkflowSource::parse(&row.source).unwrap_or(WorkflowSource::User),
            definition: row.definition,
            definition_hash: row.definition_hash,
            version: row.version,
            enabled: row.enabled,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

#[derive(Debug, Clone, FromRow)]
struct RunRow {
    id: Uuid,
    workflow_id: Option<Uuid>,
    name: String,
    owner_id: String,
    org_id: Option<Uuid>,
    thread_id: Uuid,
    parent_run_id: Option<Uuid>,
    status: String,
    params: Value,
    result_ref: Option<String>,
    error: Option<String>,
    tokens: Option<Value>,
    current_step: Option<String>,
    started_at: Option<String>,
    ended_at: Option<String>,
    created_at: String,
}

impl From<RunRow> for WorkflowRun {
    fn from(row: RunRow) -> Self {
        Self {
            id: row.id,
            workflow_id: row.workflow_id,
            name: row.name,
            owner_id: row.owner_id,
            org_id: row.org_id,
            thread_id: row.thread_id,
            parent_run_id: row.parent_run_id,
            status: WorkflowRunStatus::parse(&row.status).unwrap_or(WorkflowRunStatus::Failed),
            params: row.params,
            result_ref: row.result_ref,
            error: row.error,
            tokens: row.tokens,
            current_step: row.current_step,
            started_at: row.started_at,
            ended_at: row.ended_at,
            created_at: row.created_at,
        }
    }
}

#[derive(Debug, Clone, FromRow)]
struct StepRow {
    run_id: Uuid,
    step_id: String,
    attempt: i32,
    status: String,
    output_ref: Option<String>,
    error: Option<String>,
    started_at: Option<String>,
    ended_at: Option<String>,
}

impl From<StepRow> for WorkflowRunStep {
    fn from(row: StepRow) -> Self {
        Self {
            run_id: row.run_id,
            step_id: row.step_id,
            attempt: row.attempt,
            status: row.status,
            output_ref: row.output_ref,
            error: row.error,
            started_at: row.started_at,
            ended_at: row.ended_at,
        }
    }
}

/// Postgres workflow 存储。
#[derive(Debug, Clone)]
pub struct PgWorkflowStore {
    pool: PgPool,
}

impl PgWorkflowStore {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

#[async_trait]
impl WorkflowStore for PgWorkflowStore {
    async fn create(&self, record: WorkflowRecord) -> Result<WorkflowRecord, WorkflowStoreError> {
        let sql = format!(
            "insert into workflows \
             (id, owner_id, org_id, name, description, source, definition, definition_hash, \
              version, enabled) \
             values ($1, $2, $3, $4, $5, 'user', $6, $7, 1, true) \
             returning {}",
            workflow_columns()
        );
        let row = sqlx::query_as::<_, WorkflowRow>(&sql)
            .bind(record.id)
            .bind(&record.owner_id)
            .bind(record.org_id)
            .bind(&record.name)
            .bind(&record.description)
            .bind(&record.definition)
            .bind(&record.definition_hash)
            .fetch_one(&self.pool)
            .await
            .map_err(|err| {
                if is_unique_violation(&err) {
                    WorkflowStoreError::Conflict(record.name.clone())
                } else {
                    WorkflowStoreError::unavailable(&err)
                }
            })?;
        Ok(row.into())
    }

    async fn update(
        &self,
        record: WorkflowRecord,
        expected_version: Option<i64>,
    ) -> Result<WorkflowRecord, WorkflowStoreError> {
        let sql = format!(
            "update workflows set \
             description = $3, definition = $4, definition_hash = $5, \
             version = version + 1, updated_at = now() \
             where owner_id = $1 and name = $2 \
               and ($6::bigint is null or version = $6) \
             returning {}",
            workflow_columns()
        );
        let row = sqlx::query_as::<_, WorkflowRow>(&sql)
            .bind(&record.owner_id)
            .bind(&record.name)
            .bind(&record.description)
            .bind(&record.definition)
            .bind(&record.definition_hash)
            .bind(expected_version)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| WorkflowStoreError::unavailable(&err))?;
        if let Some(row) = row {
            Ok(row.into())
        } else {
            let exists: Option<(Uuid,)> =
                sqlx::query_as("select id from workflows where owner_id = $1 and name = $2")
                    .bind(&record.owner_id)
                    .bind(&record.name)
                    .fetch_optional(&self.pool)
                    .await
                    .map_err(|err| WorkflowStoreError::unavailable(&err))?;
            if exists.is_some() {
                Err(WorkflowStoreError::VersionConflict)
            } else {
                Err(WorkflowStoreError::NotFound(record.name))
            }
        }
    }

    async fn get(
        &self,
        owner_id: &str,
        name: &str,
    ) -> Result<Option<WorkflowRecord>, WorkflowStoreError> {
        let sql = format!(
            "select {} from workflows where owner_id = $1 and name = $2",
            workflow_columns()
        );
        let row = sqlx::query_as::<_, WorkflowRow>(&sql)
            .bind(owner_id)
            .bind(name)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| WorkflowStoreError::unavailable(&err))?;
        Ok(row.map(Into::into))
    }

    async fn get_by_id(&self, id: Uuid) -> Result<Option<WorkflowRecord>, WorkflowStoreError> {
        let sql = format!("select {} from workflows where id = $1", workflow_columns());
        let row = sqlx::query_as::<_, WorkflowRow>(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| WorkflowStoreError::unavailable(&err))?;
        Ok(row.map(Into::into))
    }

    async fn list(
        &self,
        owner_id: &str,
        limit: usize,
    ) -> Result<Vec<WorkflowRecord>, WorkflowStoreError> {
        let sql = format!(
            "select {} from workflows where owner_id = $1 \
             order by updated_at desc, name asc limit $2",
            workflow_columns()
        );
        let rows = sqlx::query_as::<_, WorkflowRow>(&sql)
            .bind(owner_id)
            .bind(i64::try_from(limit).unwrap_or(i64::MAX))
            .fetch_all(&self.pool)
            .await
            .map_err(|err| WorkflowStoreError::unavailable(&err))?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    async fn delete(&self, owner_id: &str, name: &str) -> Result<bool, WorkflowStoreError> {
        let result = sqlx::query("delete from workflows where owner_id = $1 and name = $2")
            .bind(owner_id)
            .bind(name)
            .execute(&self.pool)
            .await
            .map_err(|err| WorkflowStoreError::unavailable(&err))?;
        Ok(result.rows_affected() > 0)
    }

    async fn create_run(&self, new: NewWorkflowRun) -> Result<WorkflowRun, WorkflowStoreError> {
        let sql = format!(
            "insert into workflow_runs \
             (id, workflow_id, name, owner_id, org_id, thread_id, parent_run_id, status, params) \
             values ($1, $2, $3, $4, $5, $6, $7, 'queued', $8) \
             returning {}",
            run_columns()
        );
        let row = sqlx::query_as::<_, RunRow>(&sql)
            .bind(new.id)
            .bind(new.workflow_id)
            .bind(&new.name)
            .bind(&new.owner_id)
            .bind(new.org_id)
            .bind(new.thread_id)
            .bind(new.parent_run_id)
            .bind(&new.params)
            .fetch_one(&self.pool)
            .await
            .map_err(|err| WorkflowStoreError::unavailable(&err))?;
        Ok(row.into())
    }

    async fn get_run(&self, run_id: Uuid) -> Result<Option<WorkflowRun>, WorkflowStoreError> {
        let sql = format!("select {} from workflow_runs where id = $1", run_columns());
        let row = sqlx::query_as::<_, RunRow>(&sql)
            .bind(run_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| WorkflowStoreError::unavailable(&err))?;
        Ok(row.map(Into::into))
    }

    async fn list_runs(
        &self,
        owner_id: &str,
        workflow_name: Option<&str>,
        limit: usize,
    ) -> Result<Vec<WorkflowRun>, WorkflowStoreError> {
        let sql = format!(
            "select {} from workflow_runs \
             where owner_id = $1 and ($2::text is null or name = $2) \
             order by created_at desc limit $3",
            run_columns()
        );
        let rows = sqlx::query_as::<_, RunRow>(&sql)
            .bind(owner_id)
            .bind(workflow_name)
            .bind(i64::try_from(limit).unwrap_or(i64::MAX))
            .fetch_all(&self.pool)
            .await
            .map_err(|err| WorkflowStoreError::unavailable(&err))?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    async fn claim_run(&self, run_id: Uuid) -> Result<bool, WorkflowStoreError> {
        let result = sqlx::query(
            "update workflow_runs set status = 'running', started_at = coalesce(started_at, now()) \
             where id = $1 and status = 'queued'",
        )
        .bind(run_id)
        .execute(&self.pool)
        .await
        .map_err(|err| WorkflowStoreError::unavailable(&err))?;
        Ok(result.rows_affected() > 0)
    }

    async fn set_current_step(
        &self,
        run_id: Uuid,
        step: Option<&str>,
    ) -> Result<(), WorkflowStoreError> {
        sqlx::query("update workflow_runs set current_step = $2 where id = $1")
            .bind(run_id)
            .bind(step)
            .execute(&self.pool)
            .await
            .map_err(|err| WorkflowStoreError::unavailable(&err))?;
        Ok(())
    }

    async fn finish_run(
        &self,
        run_id: Uuid,
        status: WorkflowRunStatus,
        result_ref: Option<&str>,
        error: Option<&str>,
        tokens: Option<&Value>,
    ) -> Result<bool, WorkflowStoreError> {
        let result = sqlx::query(
            "update workflow_runs set status = $2, result_ref = $3, error = $4, tokens = $5, \
             current_step = null, ended_at = now() \
             where id = $1 and status in ('queued', 'running')",
        )
        .bind(run_id)
        .bind(status.as_str())
        .bind(result_ref)
        .bind(error)
        .bind(tokens)
        .execute(&self.pool)
        .await
        .map_err(|err| WorkflowStoreError::unavailable(&err))?;
        Ok(result.rows_affected() > 0)
    }

    async fn cancel_run(&self, run_id: Uuid, owner_id: &str) -> Result<bool, WorkflowStoreError> {
        let result = sqlx::query(
            "update workflow_runs set status = 'cancelled', ended_at = now(), current_step = null \
             where id = $1 and owner_id = $2 and status in ('queued', 'running')",
        )
        .bind(run_id)
        .bind(owner_id)
        .execute(&self.pool)
        .await
        .map_err(|err| WorkflowStoreError::unavailable(&err))?;
        Ok(result.rows_affected() > 0)
    }

    async fn is_cancelled(&self, run_id: Uuid) -> Result<bool, WorkflowStoreError> {
        let row: Option<(String,)> =
            sqlx::query_as("select status from workflow_runs where id = $1")
                .bind(run_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|err| WorkflowStoreError::unavailable(&err))?;
        Ok(row.is_some_and(|(status,)| status == WorkflowRunStatus::Cancelled.as_str()))
    }

    async fn upsert_step(&self, step: WorkflowRunStep) -> Result<(), WorkflowStoreError> {
        sqlx::query(
            "insert into workflow_run_steps \
             (run_id, step_id, attempt, status, output_ref, error, started_at, ended_at) \
             values ($1, $2, $3, $4, $5, $6, \
                     case when $7::text is null then null else $7::timestamptz end, \
                     case when $8::text is null then null else $8::timestamptz end) \
             on conflict (run_id, step_id, attempt) do update set \
               status = excluded.status, output_ref = excluded.output_ref, \
               error = excluded.error, started_at = excluded.started_at, \
               ended_at = excluded.ended_at",
        )
        .bind(step.run_id)
        .bind(&step.step_id)
        .bind(step.attempt)
        .bind(&step.status)
        .bind(&step.output_ref)
        .bind(&step.error)
        .bind(&step.started_at)
        .bind(&step.ended_at)
        .execute(&self.pool)
        .await
        .map_err(|err| WorkflowStoreError::unavailable(&err))?;
        Ok(())
    }

    async fn list_steps(&self, run_id: Uuid) -> Result<Vec<WorkflowRunStep>, WorkflowStoreError> {
        let sql = format!(
            "select run_id, step_id, attempt, status, output_ref, error, \
             to_char(started_at at time zone 'UTC', {RFC3339_SQL}) as started_at, \
             to_char(ended_at at time zone 'UTC', {RFC3339_SQL}) as ended_at \
             from workflow_run_steps where run_id = $1 \
             order by started_at nulls last, step_id, attempt"
        );
        let rows = sqlx::query_as::<_, StepRow>(&sql)
            .bind(run_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|err| WorkflowStoreError::unavailable(&err))?;
        Ok(rows.into_iter().map(Into::into).collect())
    }
}
