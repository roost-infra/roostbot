//! Postgres 实现。
//!
//! 并发/一致性：
//! - `replace_snapshot` 在**一个事务**里先删后插：读方要么看到旧快照，要么看到新快照；
//! - `set_binding_settings` 在同一事务里先改 server 行、再重算每一行快照的物化
//!   `binding`，所以库里的绑定值不会与设置列分成两个时刻；
//! - `server_id` 每次按 `(workspace_id, name)` / `(user_id, name)` 解析到
//!   `mcp_servers.id`（迁移 `0029` 的新主键），快照不关心 server 的其它列。
//!
//! 唯一的输入错误是 server 不存在（写快照/写设置时）→ `ServerNotFound`；读快照
//! 返回空（调用方先 `get_server` 做过 404）。

use async_trait::async_trait;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::super::McpStoreError;
use super::super::binding::{BindingPreset, BindingSettings};
use super::super::pg::{RFC3339_SQL, db_error};
use super::{
    McpServerKey, McpSnapshotStore, SnapshotTool, SnapshotToolDraft, ToolSnapshot,
    materialized_binding, normalize_drafts,
};
use crate::mcp::binding::ToolBinding;

#[derive(Debug, Clone)]
pub struct PgMcpSnapshotStore {
    pool: PgPool,
}

impl PgMcpSnapshotStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    /// 把公开的 server 键解析成 `mcp_servers.id`。
    async fn server_id(&self, key: &McpServerKey) -> Result<Option<Uuid>, McpStoreError> {
        let row: Option<(Uuid,)> = match key {
            McpServerKey::Workspace { workspace_id, name } => {
                sqlx::query_as(
                    "select id from mcp_servers \
                     where scope = 'workspace' and workspace_id = $1 and name = $2 and source = 'user'",
                )
                .bind(workspace_id.as_uuid())
                .bind(name)
                .fetch_optional(&self.pool)
                .await
            }
            McpServerKey::User { user_id, name } => {
                sqlx::query_as(
                    "select id from mcp_servers \
                     where scope = 'user' and user_id = $1 and name = $2 and source = 'user'",
                )
                .bind(user_id)
                .bind(name)
                .fetch_optional(&self.pool)
                .await
            }
        }
        .map_err(|err| db_error(&err))?;
        Ok(row.map(|(id,)| id))
    }

    async fn require_server_id(&self, key: &McpServerKey) -> Result<Uuid, McpStoreError> {
        self.server_id(key)
            .await?
            .ok_or_else(|| McpStoreError::ServerNotFound(key.name().to_owned()))
    }

    /// 读 `binding_preset` / `tool_binding` 两列。非法值按"未设置"处理（旧行/手工数据
    /// 不应该让整个 tools 端点 500）。
    async fn read_settings(&self, server_id: Uuid) -> Result<BindingSettings, McpStoreError> {
        let row: Option<(Option<String>, serde_json::Value)> =
            sqlx::query_as("select binding_preset, tool_binding from mcp_servers where id = $1")
                .bind(server_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|err| db_error(&err))?;
        Ok(row
            .map(|(preset, overrides)| BindingSettings {
                overrides: serde_json::from_value(overrides).unwrap_or_default(),
                preset: preset.as_deref().and_then(BindingPreset::parse),
            })
            .unwrap_or_default())
    }

    /// 用新设置重算这个 server 的每条快照行（在调用方的事务里）。
    async fn rematerialize(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        server_id: Uuid,
        settings: &BindingSettings,
    ) -> Result<(), McpStoreError> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "select tool_name, folded_name from mcp_tool_snapshots where server_id = $1",
        )
        .bind(server_id)
        .fetch_all(&mut **tx)
        .await
        .map_err(|err| db_error(&err))?;
        for (name, folded_name) in rows {
            let binding = materialized_binding(&name, settings);
            sqlx::query(
                "update mcp_tool_snapshots set binding = $1 \
                 where server_id = $2 and folded_name = $3",
            )
            .bind(binding.as_str())
            .bind(server_id)
            .bind(folded_name)
            .execute(&mut **tx)
            .await
            .map_err(|err| db_error(&err))?;
        }
        Ok(())
    }
}

#[derive(Debug, sqlx::FromRow)]
struct SnapshotRow {
    tool_name: String,
    folded_name: String,
    description: String,
    schema: serde_json::Value,
    binding: String,
    synced_at: String,
}

#[async_trait]
impl McpSnapshotStore for PgMcpSnapshotStore {
    async fn replace_snapshot(
        &self,
        key: &McpServerKey,
        tools: Vec<SnapshotToolDraft>,
        synced_at: &str,
    ) -> Result<ToolSnapshot, McpStoreError> {
        let server_id = self.require_server_id(key).await?;
        let settings = self.read_settings(server_id).await?;
        let drafts = normalize_drafts(tools);
        let rows: Vec<SnapshotTool> = drafts
            .iter()
            .map(|(folded_name, draft)| SnapshotTool {
                folded_name: folded_name.clone(),
                name: draft.name.clone(),
                description: draft.description.clone(),
                schema: draft.schema.clone(),
                binding: materialized_binding(&draft.name, &settings),
            })
            .collect();

        let mut tx = self.pool.begin().await.map_err(|err| db_error(&err))?;
        sqlx::query("delete from mcp_tool_snapshots where server_id = $1")
            .bind(server_id)
            .execute(&mut *tx)
            .await
            .map_err(|err| db_error(&err))?;
        for row in &rows {
            sqlx::query(
                "insert into mcp_tool_snapshots \
                 (server_id, tool_name, folded_name, description, schema, binding, synced_at) \
                 values ($1, $2, $3, $4, $5, $6, $7::timestamptz)",
            )
            .bind(server_id)
            .bind(&row.name)
            .bind(&row.folded_name)
            .bind(&row.description)
            .bind(&row.schema)
            .bind(row.binding.as_str())
            .bind(synced_at)
            .execute(&mut *tx)
            .await
            .map_err(|err| db_error(&err))?;
        }
        tx.commit().await.map_err(|err| db_error(&err))?;

        Ok(ToolSnapshot {
            tools: rows,
            synced_at: Some(synced_at.to_owned()),
        })
    }

    async fn snapshot(&self, key: &McpServerKey) -> Result<ToolSnapshot, McpStoreError> {
        let Some(server_id) = self.server_id(key).await? else {
            return Ok(ToolSnapshot::default());
        };
        let sql = format!(
            "select tool_name, folded_name, description, schema, binding, \
             to_char(synced_at at time zone 'UTC', {RFC3339_SQL}) as synced_at \
             from mcp_tool_snapshots where server_id = $1 order by folded_name"
        );
        let rows: Vec<SnapshotRow> = sqlx::query_as(&sql)
            .bind(server_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|err| db_error(&err))?;
        let synced_at = rows.first().map(|row| row.synced_at.clone());
        let tools = rows
            .into_iter()
            .filter_map(|row| {
                let binding = ToolBinding::parse(&row.binding)?;
                Some(SnapshotTool {
                    name: row.tool_name,
                    folded_name: row.folded_name,
                    description: row.description,
                    schema: row.schema,
                    binding,
                })
            })
            .collect();
        Ok(ToolSnapshot { tools, synced_at })
    }

    async fn binding_settings(&self, key: &McpServerKey) -> Result<BindingSettings, McpStoreError> {
        let Some(server_id) = self.server_id(key).await? else {
            return Ok(BindingSettings::default());
        };
        self.read_settings(server_id).await
    }

    async fn set_binding_settings(
        &self,
        key: &McpServerKey,
        settings: BindingSettings,
    ) -> Result<BindingSettings, McpStoreError> {
        let server_id = self.require_server_id(key).await?;
        let overrides = serde_json::to_value(&settings.overrides)
            .map_err(|err| McpStoreError::Unavailable(format!("序列化 MCP 绑定设置失败: {err}")))?;
        let mut tx = self.pool.begin().await.map_err(|err| db_error(&err))?;
        sqlx::query(
            "update mcp_servers \
             set binding_preset = $1, tool_binding = $2, updated_at = now() where id = $3",
        )
        .bind(settings.preset.map(BindingPreset::as_str))
        .bind(overrides)
        .bind(server_id)
        .execute(&mut *tx)
        .await
        .map_err(|err| db_error(&err))?;
        self.rematerialize(&mut tx, server_id, &settings).await?;
        tx.commit().await.map_err(|err| db_error(&err))?;
        Ok(settings)
    }
}
