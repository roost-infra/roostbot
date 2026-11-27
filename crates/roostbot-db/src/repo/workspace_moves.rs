//! 工作区迁移（`workspace_moves`）仓储。
//!
//! 一行 = 一次迁移；phase 是状态机（`claimed → copying → committing → done`，
//! 失败 `failed`，取消 `cancelled`）。并发不变量在数据库里：
//! `workspace_moves_one_active` 只允许同一工作区有一个未结束的 move。
//!
//! 所有"推进"都用**带条件的 UPDATE**（CAS）而不是先读后写：runner 的 lease 过期
//! 后可能有第二个 worker 认领同一条 job，CAS 让它只能有一个赢家。

use roostbot_core::{ComputerId, WorkspaceId};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

/// 时间列统一 RFC 3339（UTC，毫秒），与 `workspaces` 仓储一致。
macro_rules! select_columns {
    () => {
        "move_id, workspace_id, user_id, source_computer_id, target_computer_id, \
         phase, error_code, \
         to_char(created_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as created_at, \
         to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at"
    };
}

#[derive(Debug, Clone, FromRow)]
pub struct WorkspaceMoveRow {
    pub move_id: Uuid,
    pub workspace_id: Uuid,
    pub user_id: String,
    pub source_computer_id: Option<Uuid>,
    pub target_computer_id: Uuid,
    pub phase: String,
    pub error_code: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl WorkspaceMoveRow {
    #[must_use]
    pub fn workspace_id(&self) -> WorkspaceId {
        WorkspaceId::from_uuid(self.workspace_id)
    }

    #[must_use]
    pub fn source_computer_id(&self) -> Option<ComputerId> {
        self.source_computer_id.map(ComputerId::from_uuid)
    }

    #[must_use]
    pub fn target_computer_id(&self) -> ComputerId {
        ComputerId::from_uuid(self.target_computer_id)
    }
}

/// 新建一行。`move_id` 由调用方生成（与 job payload 一致）。
#[derive(Debug, Clone)]
pub struct NewWorkspaceMove<'a> {
    pub move_id: Uuid,
    pub workspace_id: WorkspaceId,
    pub user_id: &'a str,
    pub source_computer_id: Option<Uuid>,
    pub target_computer_id: Uuid,
}

#[derive(Debug, Clone, Default)]
pub struct WorkspaceMoveRepo;

impl WorkspaceMoveRepo {
    /// 建行。同一工作区已有未结束的 move → 23505（调用方翻成 409）。
    pub async fn create(
        pool: &PgPool,
        new: &NewWorkspaceMove<'_>,
    ) -> Result<WorkspaceMoveRow, sqlx::Error> {
        let sql = format!(
            "insert into workspace_moves \
                 (move_id, workspace_id, user_id, source_computer_id, target_computer_id) \
             values ($1, $2, $3, $4, $5) \
             returning {}",
            select_columns!()
        );
        sqlx::query_as::<_, WorkspaceMoveRow>(&sql)
            .bind(new.move_id)
            .bind(new.workspace_id.as_uuid())
            .bind(new.user_id)
            .bind(new.source_computer_id)
            .bind(new.target_computer_id)
            .fetch_one(pool)
            .await
    }

    pub async fn get(
        pool: &PgPool,
        move_id: Uuid,
    ) -> Result<Option<WorkspaceMoveRow>, sqlx::Error> {
        let sql = format!(
            "select {} from workspace_moves where move_id = $1",
            select_columns!()
        );
        sqlx::query_as::<_, WorkspaceMoveRow>(&sql)
            .bind(move_id)
            .fetch_optional(pool)
            .await
    }

    /// 最新一次（含已结束的）。
    pub async fn latest(
        pool: &PgPool,
        workspace_id: WorkspaceId,
    ) -> Result<Option<WorkspaceMoveRow>, sqlx::Error> {
        let sql = format!(
            "select {} from workspace_moves where workspace_id = $1 \
             order by created_at desc, move_id desc limit 1",
            select_columns!()
        );
        sqlx::query_as::<_, WorkspaceMoveRow>(&sql)
            .bind(workspace_id.as_uuid())
            .fetch_optional(pool)
            .await
    }

    /// 未结束的那一条（claimed / copying / committing）。
    pub async fn active(
        pool: &PgPool,
        workspace_id: WorkspaceId,
    ) -> Result<Option<WorkspaceMoveRow>, sqlx::Error> {
        let sql = format!(
            "select {} from workspace_moves where workspace_id = $1 \
             and phase in ('claimed','copying','committing') limit 1",
            select_columns!()
        );
        sqlx::query_as::<_, WorkspaceMoveRow>(&sql)
            .bind(workspace_id.as_uuid())
            .fetch_optional(pool)
            .await
    }

    /// 认领一次执行：`claimed → copying`；`copying` 超过 `stale_secs` 才允许接管。
    ///
    /// 返回 `None` = 别的 runner 在跑、或已被取消/结束。
    pub async fn claim(
        pool: &PgPool,
        move_id: Uuid,
        stale_secs: i64,
    ) -> Result<Option<WorkspaceMoveRow>, sqlx::Error> {
        let sql = format!(
            "update workspace_moves set phase = 'copying', updated_at = now() \
             where move_id = $1 \
               and (phase = 'claimed' \
                    or (phase = 'copying' \
                        and updated_at < now() - make_interval(secs => $2))) \
             returning {}",
            select_columns!()
        );
        sqlx::query_as::<_, WorkspaceMoveRow>(&sql)
            .bind(move_id)
            .bind(f64::from(i32::try_from(stale_secs).unwrap_or(i32::MAX)))
            .fetch_optional(pool)
            .await
    }

    /// `copying → committing`（提交窗口开始；之后不可取消）。
    pub async fn begin_commit(
        pool: &PgPool,
        move_id: Uuid,
    ) -> Result<Option<WorkspaceMoveRow>, sqlx::Error> {
        let sql = format!(
            "update workspace_moves set phase = 'committing', updated_at = now() \
             where move_id = $1 and phase = 'copying' \
             returning {}",
            select_columns!()
        );
        sqlx::query_as::<_, WorkspaceMoveRow>(&sql)
            .bind(move_id)
            .fetch_optional(pool)
            .await
    }

    /// 提交：同一事务里更新 `workspaces` 的绑定 + move 置 `done`。
    ///
    /// **幂等**：`where phase = 'committing'` 是 CAS；重试时若已经 done，调用方
    /// 先按 `workspace.computer_id == target` 判断并直接收口。返回 `false` =
    /// 已被取消 / 不是 committing（整个事务回滚）。
    pub async fn finish_commit(
        pool: &PgPool,
        move_id: Uuid,
        workspace_id: WorkspaceId,
        target_computer_id: Uuid,
    ) -> Result<bool, sqlx::Error> {
        let mut tx = pool.begin().await?;
        let affected = sqlx::query(
            "update workspaces set computer_id = $2, updated_at = now() \
             where id = $1",
        )
        .bind(workspace_id.as_uuid())
        .bind(target_computer_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if affected == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        let moved = sqlx::query(
            "update workspace_moves set phase = 'done', updated_at = now() \
             where move_id = $1 and phase = 'committing'",
        )
        .bind(move_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if moved == 0 {
            tx.rollback().await?;
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    /// 置终态（`failed` / `cancelled` / `done`），可带 `error_code`。
    ///
    /// 只从**未结束**的 phase 推进：已经 done / failed / cancelled 的行不改。
    pub async fn finish(
        pool: &PgPool,
        move_id: Uuid,
        phase: &str,
        error_code: Option<&str>,
    ) -> Result<Option<WorkspaceMoveRow>, sqlx::Error> {
        let sql = format!(
            "update workspace_moves set phase = $2, error_code = $3, updated_at = now() \
             where move_id = $1 and phase in ('claimed','copying','committing') \
             returning {}",
            select_columns!()
        );
        sqlx::query_as::<_, WorkspaceMoveRow>(&sql)
            .bind(move_id)
            .bind(phase)
            .bind(error_code)
            .fetch_optional(pool)
            .await
    }

    /// 取消：只取消 `committing` 之前的那两条 phase。
    ///
    /// 返回 `None` = 没有可取消的（已结束 / 已进入 committing / 没有 move）。
    pub async fn cancel(
        pool: &PgPool,
        workspace_id: WorkspaceId,
    ) -> Result<Option<WorkspaceMoveRow>, sqlx::Error> {
        let sql = format!(
            "update workspace_moves set phase = 'cancelled', updated_at = now() \
             where workspace_id = $1 and phase in ('claimed','copying') \
             returning {}",
            select_columns!()
        );
        sqlx::query_as::<_, WorkspaceMoveRow>(&sql)
            .bind(workspace_id.as_uuid())
            .fetch_optional(pool)
            .await
    }

    /// 心跳：让并发的第二个 runner 认不出"这一条已经没人管了"。
    pub async fn touch(pool: &PgPool, move_id: Uuid) -> Result<bool, sqlx::Error> {
        let affected = sqlx::query(
            "update workspace_moves set updated_at = now() \
             where move_id = $1 and phase in ('claimed','copying','committing')",
        )
        .bind(move_id)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }
}
