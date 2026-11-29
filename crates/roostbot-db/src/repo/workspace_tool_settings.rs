//! 工作区级工具面配置仓储（迁移 `0050_workspace_tool_settings.sql`，ADR 0032）。
//!
//! 形状极简：一个工作区最多一行 jsonb。两件事刻意留给领域层
//! （`roostbot-store`，与 `bots.rs` 的分工一致）：
//!
//! - **默认值**：没有行 / 行里缺键都读成"不裁剪 + `detailed`"——默认值属于语义，
//!   不是 SQL；
//! - **键的合法性**：`unknown_tool` / `tool_conflict` 这类判定要看工作区可见的
//!   MCP server 与内置工具名集合，数据库无法独立判定。
//!
//! 并发原语：`workspace_id` 是主键，`insert … on conflict (workspace_id) do update`
//! 让"两个请求同时第一次保存"收敛成一行，不需要应用层加锁（ADR 0003）。
//! `references workspaces (id) on delete cascade` 保证删工作区不会留下孤儿行。

use roostbot_core::WorkspaceId;
use serde_json::Value;
use sqlx::{FromRow, PgPool};

/// 一行工作区工具面配置。
#[derive(Debug, Clone, FromRow)]
pub struct WorkspaceToolSettingsRow {
    pub workspace_id: uuid::Uuid,
    /// 原样的 jsonb（校验在领域层）。
    pub settings: Value,
    /// RFC 3339（UTC，毫秒）。
    pub updated_at: String,
}

/// 时间列统一由 SQL 产出 RFC 3339（UTC，毫秒），与 `workspaces.rs` 同一口径。
const SELECT_COLUMNS: &str = "workspace_id, settings, \
     to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') as updated_at";

#[derive(Debug, Clone, Default)]
pub struct WorkspaceToolSettingsRepo;

impl WorkspaceToolSettingsRepo {
    /// 读配置。`None` = 从没保存过（等价于默认配置）。
    pub async fn get(
        pool: &PgPool,
        workspace_id: WorkspaceId,
    ) -> Result<Option<WorkspaceToolSettingsRow>, sqlx::Error> {
        sqlx::query_as::<_, WorkspaceToolSettingsRow>(&format!(
            "select {SELECT_COLUMNS} from workspace_tool_settings where workspace_id = $1"
        ))
        .bind(workspace_id.as_uuid())
        .fetch_optional(pool)
        .await
    }

    /// 整份覆盖写。返回 `None` = 工作区不存在（外键拒绝），由 HTTP 层翻成 404。
    ///
    /// 外键冲突的 SQLSTATE 是 `23503`，这里显式识别：调用方（handler）已经先查过
    /// 工作区，只剩"查完就被删"的竞态，翻成 404 比 500 诚实。
    pub async fn put(
        pool: &PgPool,
        workspace_id: WorkspaceId,
        settings: &Value,
    ) -> Result<Option<WorkspaceToolSettingsRow>, sqlx::Error> {
        let result = sqlx::query_as::<_, WorkspaceToolSettingsRow>(&format!(
            "insert into workspace_tool_settings (workspace_id, settings) \
             values ($1, $2) \
             on conflict (workspace_id) do update \
                 set settings = excluded.settings, updated_at = now() \
             returning {SELECT_COLUMNS}"
        ))
        .bind(workspace_id.as_uuid())
        .bind(settings)
        .fetch_optional(pool)
        .await;
        match result {
            Ok(row) => Ok(row),
            Err(sqlx::Error::Database(database)) if database.code().as_deref() == Some("23503") => {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }
}
