//! PTC（`execute_code`）运行账本的 Postgres 实现。
//!
//! 与 `command_jobs.rs` 的分工一致：
//! - 工具层（`roostbot-tools::code_exec`）只认 [`PtcRunStore`] 这个 trait；
//! - 这里把领域对象翻成 `roostbot_db::PtcRunRepo` 的行；
//! - **全量** stdout/stderr 落 `ptc_runs`，回给模型的只是尾部 32 KiB。
//!
//! 没有 watcher：PTC 是同步等待，收口由持有执行器的那个任务完成；进程崩掉留下的
//! `running` 行不会被猜成终态（与交棒账本同一取舍，见迁移 `0024_ptc_runs.sql`）。

use async_trait::async_trait;
use roostbot_db::{NewPtcRunRow, PtcRunOutcomeRow, PtcRunRepo};
use roostbot_tools::{Artifact, NewPtcRun, PtcRunOutcome, PtcRunStore};
use sqlx::PgPool;

/// `ptc_runs` 的 Postgres 实现。
#[derive(Debug, Clone)]
pub struct PgPtcRunStore {
    pool: PgPool,
}

impl PgPtcRunStore {
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn store_error(err: &sqlx::Error) -> roostbot_agent::tool::ToolError {
    roostbot_agent::tool::ToolError::Failed(format!("ptc_runs 存储失败: {err}"))
}

fn artifacts_json(artifacts: &[Artifact]) -> serde_json::Value {
    serde_json::to_value(artifacts).unwrap_or(serde_json::Value::Array(Vec::new()))
}

#[async_trait]
impl PtcRunStore for PgPtcRunStore {
    async fn start(&self, run: NewPtcRun) -> Result<(), roostbot_agent::tool::ToolError> {
        PtcRunRepo::start(
            &self.pool,
            &NewPtcRunRow {
                id: run.id,
                thread_id: run.thread_id.as_uuid(),
                run_id: run.run_id.as_uuid(),
                turn_id: run.turn_id.map(|turn| turn.as_uuid()),
                code: run.code,
                // 代码上限是 64 KiB（校验在工具层），这里不会溢出。
                code_bytes: i32::try_from(run.code_bytes).unwrap_or(i32::MAX),
                capabilities: serde_json::to_value(&run.capabilities)
                    .unwrap_or(serde_json::Value::Array(Vec::new())),
            },
        )
        .await
        .map_err(|err| store_error(&err))
    }

    async fn finish(
        &self,
        id: uuid::Uuid,
        outcome: PtcRunOutcome,
    ) -> Result<(), roostbot_agent::tool::ToolError> {
        PtcRunRepo::finish(
            &self.pool,
            id,
            &PtcRunOutcomeRow {
                status: outcome.status.as_str().to_owned(),
                exit_code: outcome.exit_code,
                killed: outcome.killed,
                duration_ms: i64::try_from(outcome.duration_ms).unwrap_or(i64::MAX),
                stdout: outcome.stdout,
                stderr: outcome.stderr,
                artifacts: artifacts_json(&outcome.artifacts),
            },
        )
        .await
        .map_err(|err| store_error(&err))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use roostbot_tools::{Artifact, ArtifactChange};

    use super::*;

    /// 产物清单的落库形状：`[{path, change, size}]`，`change` 是 snake_case。
    #[test]
    fn artifact_json_matches_the_migration_contract() {
        let artifacts = vec![Artifact {
            path: "out/aapl.csv".to_owned(),
            change: ArtifactChange::Created,
            size: 42,
        }];
        let json = artifacts_json(&artifacts);
        assert_eq!(json[0]["path"], "out/aapl.csv");
        assert_eq!(json[0]["change"], "created");
        assert_eq!(json[0]["size"], 42);
    }

    /// 状态字符串与数据库 `check` 约束一致。
    #[test]
    fn status_strings_are_the_ones_the_database_allows() {
        for status in [
            roostbot_tools::PtcStatus::Done,
            roostbot_tools::PtcStatus::Failed,
            roostbot_tools::PtcStatus::Killed,
        ] {
            assert!(
                matches!(status.as_str(), "done" | "failed" | "killed"),
                "{}",
                status.as_str()
            );
        }
    }
}
