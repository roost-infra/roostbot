//! 用户级 MCP 与内置开关的 Postgres 实现。
//!
//! 并发原语与工作区级一致：
//! - 单用户上限：`pg_advisory_xact_lock` 按 `user_id` 串行化后 count→insert；
//! - `import` 整批一个事务，任一条冲突整体回滚；
//! - 唯一性权威：`mcp_servers_user_scope_name` 部分唯一索引（`scope='user'`）。
//!
//! 所有语句都带 `scope = 'user'`：工作区级的行（`workspace_id` 非空）永远不会被
//! 这些查询碰到，反之亦然。

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};

use super::{
    MAX_USER_SERVERS, PendingOAuthState, UserMcpBinding, UserMcpServer, UserMcpServerDraft,
    UserMcpStore, user_config_changed,
};
use crate::mcp::{McpPlacement, McpStoreError, McpTool, McpToolExposureMode, McpTransport};

/// 与 [`crate::mcp::pg`] 一致：UTC、毫秒精度、RFC 3339 `Z`。
const RFC3339_SQL: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'";

fn server_columns() -> String {
    format!(
        "user_id, name, transport, command, args, env_refs, url, header_refs, enabled, \
         new_workspaces, placement, discovery_uses_secrets, \
         description, instruction, tool_exposure_mode, version, tools, \
         provider_config, \
         to_char(tools_synced_at at time zone 'UTC', {RFC3339_SQL}) as tools_synced_at, \
         to_char(created_at at time zone 'UTC', {RFC3339_SQL}) as created_at, \
         to_char(updated_at at time zone 'UTC', {RFC3339_SQL}) as updated_at"
    )
}

#[derive(Debug, Clone)]
pub struct PgUserMcpStore {
    pool: PgPool,
}

impl PgUserMcpStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_error(err: &sqlx::Error) -> McpStoreError {
    McpStoreError::Unavailable(err.to_string())
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

fn to_json<T: serde::Serialize>(value: &T) -> Result<Value, McpStoreError> {
    serde_json::to_value(value)
        .map_err(|err| McpStoreError::Unavailable(format!("序列化用户级 MCP 配置失败: {err}")))
}

fn string_list(value: Value) -> Vec<String> {
    serde_json::from_value(value).unwrap_or_default()
}

fn tool_list(value: Value) -> Vec<McpTool> {
    serde_json::from_value(value).unwrap_or_default()
}

#[derive(Debug, sqlx::FromRow)]
struct UserServerRow {
    user_id: String,
    name: String,
    transport: String,
    command: Option<String>,
    args: Value,
    env_refs: Value,
    url: Option<String>,
    header_refs: Value,
    enabled: bool,
    new_workspaces: bool,
    placement: String,
    discovery_uses_secrets: bool,
    description: String,
    instruction: String,
    tool_exposure_mode: String,
    version: i64,
    tools: Value,
    provider_config: Value,
    tools_synced_at: Option<String>,
    created_at: String,
    updated_at: String,
}

impl UserServerRow {
    fn into_server(self) -> Result<UserMcpServer, McpStoreError> {
        let transport = McpTransport::parse(&self.transport).ok_or_else(|| {
            McpStoreError::Unavailable(format!("数据库里的 transport 非法: {}", self.transport))
        })?;
        let tool_exposure_mode =
            McpToolExposureMode::parse(&self.tool_exposure_mode).ok_or_else(|| {
                McpStoreError::Unavailable(format!(
                    "数据库里的 tool_exposure_mode 非法: {}",
                    self.tool_exposure_mode
                ))
            })?;
        let placement = McpPlacement::parse(&self.placement).ok_or_else(|| {
            McpStoreError::Unavailable(format!("数据库里的 placement 非法: {}", self.placement))
        })?;
        Ok(UserMcpServer {
            user_id: self.user_id,
            name: self.name,
            transport,
            command: self.command,
            args: string_list(self.args),
            env_refs: string_list(self.env_refs),
            url: self.url,
            header_refs: string_list(self.header_refs),
            enabled: self.enabled,
            new_workspaces: self.new_workspaces,
            placement,
            discovery_uses_secrets: self.discovery_uses_secrets,
            description: self.description,
            instruction: self.instruction,
            tool_exposure_mode,
            version: u64::try_from(self.version).unwrap_or(1),
            tools: tool_list(self.tools),
            provider_config: self.provider_config,
            tools_synced_at: self.tools_synced_at,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

async fn fetch_server(
    tx: &mut Transaction<'_, Postgres>,
    user_id: &str,
    name: &str,
) -> Result<UserMcpServer, McpStoreError> {
    let sql = format!(
        "select {} from mcp_servers where scope = 'user' and user_id = $1 and name = $2",
        server_columns()
    );
    sqlx::query_as::<_, UserServerRow>(&sql)
        .bind(user_id)
        .bind(name)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|err| db_error(&err))?
        .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?
        .into_server()
}

/// 配置变更时清掉这个用户的 server 的工具快照 + 发现缓存（issue #256）。
///
/// 与配置写入在同一个事务里；`server_id` 用子查询解析，不额外查一次 id。
async fn clear_server_snapshots(
    tx: &mut Transaction<'_, Postgres>,
    user_id: &str,
    name: &str,
) -> Result<(), McpStoreError> {
    for sql in [
        "delete from mcp_tool_snapshots where server_id = \
         (select id from mcp_servers where scope = 'user' and user_id = $1 and name = $2)",
        "delete from mcp_discovery_snapshots where server_id = \
         (select id from mcp_servers where scope = 'user' and user_id = $1 and name = $2)",
    ] {
        sqlx::query(sql)
            .bind(user_id)
            .bind(name)
            .execute(&mut **tx)
            .await
            .map_err(|err| db_error(&err))?;
    }
    Ok(())
}

#[async_trait]
impl UserMcpStore for PgUserMcpStore {
    async fn create_servers(
        &self,
        user_id: &str,
        drafts: Vec<UserMcpServerDraft>,
    ) -> Result<Vec<UserMcpServer>, McpStoreError> {
        if drafts.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = self.pool.begin().await.map_err(|err| db_error(&err))?;

        // 上限是"读 count 再写"，必须在用户粒度串行化。命名空间前缀避免与
        // 工作区级的锁（workspace uuid）意外撞同一个 hash。
        sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(format!("user-mcp:{user_id}"))
            .execute(&mut *tx)
            .await
            .map_err(|err| db_error(&err))?;
        let existing: i64 = sqlx::query_scalar(
            "select count(*) from mcp_servers where scope = 'user' and user_id = $1",
        )
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|err| db_error(&err))?;
        let existing = usize::try_from(existing).unwrap_or(usize::MAX);
        if existing.saturating_add(drafts.len()) > MAX_USER_SERVERS {
            return Err(McpStoreError::TooManyServers {
                limit: MAX_USER_SERVERS,
            });
        }

        let sql = format!(
            "insert into mcp_servers \
             (workspace_id, scope, user_id, name, transport, command, args, env_refs, url, \
              header_refs, enabled, new_workspaces, description, instruction, \
              tool_exposure_mode, placement, discovery_uses_secrets) \
             values (null, 'user', $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, \
                     $14, $15) \
             returning {}",
            server_columns()
        );
        let mut created = Vec::with_capacity(drafts.len());
        for draft in drafts {
            let args = to_json(&draft.args)?;
            let env_refs = to_json(&draft.env_refs)?;
            let header_refs = to_json(&draft.header_refs)?;
            let row = sqlx::query_as::<_, UserServerRow>(&sql)
                .bind(user_id)
                .bind(&draft.name)
                .bind(draft.transport.as_str())
                .bind(&draft.command)
                .bind(args)
                .bind(env_refs)
                .bind(&draft.url)
                .bind(header_refs)
                .bind(draft.enabled)
                .bind(draft.new_workspaces)
                .bind(&draft.description)
                .bind(&draft.instruction)
                .bind(draft.tool_exposure_mode.as_str())
                .bind(draft.placement.as_str())
                .bind(draft.discovery_uses_secrets)
                .fetch_one(&mut *tx)
                .await
                .map_err(|err| {
                    if is_unique_violation(&err) {
                        McpStoreError::ServerExists(draft.name.clone())
                    } else {
                        db_error(&err)
                    }
                })?;
            created.push(row.into_server()?);
        }
        tx.commit().await.map_err(|err| db_error(&err))?;
        Ok(created)
    }

    async fn list_servers(&self, user_id: &str) -> Result<Vec<UserMcpServer>, McpStoreError> {
        let sql = format!(
            "select {} from mcp_servers where scope = 'user' and user_id = $1 order by name",
            server_columns()
        );
        let rows = sqlx::query_as::<_, UserServerRow>(&sql)
            .bind(user_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|err| db_error(&err))?;
        rows.into_iter().map(UserServerRow::into_server).collect()
    }

    async fn list_inherited_servers(
        &self,
        user_id: &str,
    ) -> Result<Vec<UserMcpServer>, McpStoreError> {
        let sql = format!(
            "select {} from mcp_servers \
             where scope = 'user' and user_id = $1 and new_workspaces order by name",
            server_columns()
        );
        let rows = sqlx::query_as::<_, UserServerRow>(&sql)
            .bind(user_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|err| db_error(&err))?;
        rows.into_iter().map(UserServerRow::into_server).collect()
    }

    async fn get_server(&self, user_id: &str, name: &str) -> Result<UserMcpServer, McpStoreError> {
        let sql = format!(
            "select {} from mcp_servers where scope = 'user' and user_id = $1 and name = $2",
            server_columns()
        );
        sqlx::query_as::<_, UserServerRow>(&sql)
            .bind(user_id)
            .bind(name)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| db_error(&err))?
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?
            .into_server()
    }

    async fn update_server(
        &self,
        user_id: &str,
        name: &str,
        draft: UserMcpServerDraft,
    ) -> Result<UserMcpServer, McpStoreError> {
        let mut tx = self.pool.begin().await.map_err(|err| db_error(&err))?;
        let old = fetch_server(&mut tx, user_id, name).await?;
        let invalidate = user_config_changed(&old, &draft);
        // 快照失效的口径与 0073 触发器推进版本的列集合一致（issue #256）：配置变了，
        // 旧工具面就不能继续被读到，等下一次 discover 重写。
        let config_changed = invalidate
            || old.enabled != draft.enabled
            || old.new_workspaces != draft.new_workspaces
            || old.discovery_uses_secrets != draft.discovery_uses_secrets
            || old.description != draft.description
            || old.instruction != draft.instruction
            || old.tool_exposure_mode != draft.tool_exposure_mode;
        let tools = if invalidate {
            Value::Array(Vec::new())
        } else {
            to_json(&old.tools)?
        };
        let synced_at = if invalidate {
            None
        } else {
            old.tools_synced_at
        };

        let args = to_json(&draft.args)?;
        let env_refs = to_json(&draft.env_refs)?;
        let header_refs = to_json(&draft.header_refs)?;
        let sql = format!(
            "update mcp_servers set transport = $3, command = $4, args = $5, env_refs = $6, \
             url = $7, header_refs = $8, enabled = $9, new_workspaces = $10, \
             description = $11, instruction = $12, tool_exposure_mode = $13, \
             placement = $14, discovery_uses_secrets = $15, tools = $16, \
             tools_synced_at = $17::timestamptz, updated_at = now() \
             where scope = 'user' and user_id = $1 and name = $2 returning {}",
            server_columns()
        );
        let row = sqlx::query_as::<_, UserServerRow>(&sql)
            .bind(user_id)
            .bind(name)
            .bind(draft.transport.as_str())
            .bind(&draft.command)
            .bind(args)
            .bind(env_refs)
            .bind(&draft.url)
            .bind(header_refs)
            .bind(draft.enabled)
            .bind(draft.new_workspaces)
            .bind(&draft.description)
            .bind(&draft.instruction)
            .bind(draft.tool_exposure_mode.as_str())
            .bind(draft.placement.as_str())
            .bind(draft.discovery_uses_secrets)
            .bind(tools)
            .bind(synced_at)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| db_error(&err))?
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?;
        if config_changed {
            clear_server_snapshots(&mut tx, user_id, name).await?;
        }
        tx.commit().await.map_err(|err| db_error(&err))?;
        row.into_server()
    }

    async fn delete_server(&self, user_id: &str, name: &str) -> Result<(), McpStoreError> {
        let affected = sqlx::query(
            "delete from mcp_servers where scope = 'user' and user_id = $1 and name = $2",
        )
        .bind(user_id)
        .bind(name)
        .execute(&self.pool)
        .await
        .map_err(|err| db_error(&err))?
        .rows_affected();
        if affected == 0 {
            return Err(McpStoreError::ServerNotFound(name.to_owned()));
        }
        Ok(())
    }

    async fn set_enabled(
        &self,
        user_id: &str,
        name: &str,
        enabled: bool,
    ) -> Result<UserMcpServer, McpStoreError> {
        let sql = format!(
            "update mcp_servers set enabled = $3, updated_at = now() \
             where scope = 'user' and user_id = $1 and name = $2 returning {}",
            server_columns()
        );
        sqlx::query_as::<_, UserServerRow>(&sql)
            .bind(user_id)
            .bind(name)
            .bind(enabled)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| db_error(&err))?
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?
            .into_server()
    }

    async fn set_new_workspaces(
        &self,
        user_id: &str,
        name: &str,
        new_workspaces: bool,
    ) -> Result<UserMcpServer, McpStoreError> {
        let sql = format!(
            "update mcp_servers set new_workspaces = $3, updated_at = now() \
             where scope = 'user' and user_id = $1 and name = $2 returning {}",
            server_columns()
        );
        sqlx::query_as::<_, UserServerRow>(&sql)
            .bind(user_id)
            .bind(name)
            .bind(new_workspaces)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| db_error(&err))?
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?
            .into_server()
    }

    async fn set_binding(
        &self,
        user_id: &str,
        name: &str,
        binding: UserMcpBinding,
    ) -> Result<UserMcpServer, McpStoreError> {
        let env_refs = binding.env_refs.map(|refs| to_json(&refs)).transpose()?;
        let header_refs = binding.header_refs.map(|refs| to_json(&refs)).transpose()?;
        let sql = format!(
            "update mcp_servers set env_refs = coalesce($3, env_refs), \
             header_refs = coalesce($4, header_refs), updated_at = now() \
             where scope = 'user' and user_id = $1 and name = $2 returning {}",
            server_columns()
        );
        sqlx::query_as::<_, UserServerRow>(&sql)
            .bind(user_id)
            .bind(name)
            .bind(env_refs)
            .bind(header_refs)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| db_error(&err))?
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?
            .into_server()
    }

    async fn set_tools(
        &self,
        user_id: &str,
        name: &str,
        tools: Vec<McpTool>,
        synced_at: &str,
    ) -> Result<UserMcpServer, McpStoreError> {
        let tools = to_json(&tools)?;
        let sql = format!(
            "update mcp_servers set tools = $3, tools_synced_at = $4::timestamptz, \
             updated_at = now() where scope = 'user' and user_id = $1 and name = $2 returning {}",
            server_columns()
        );
        sqlx::query_as::<_, UserServerRow>(&sql)
            .bind(user_id)
            .bind(name)
            .bind(tools)
            .bind(synced_at)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| db_error(&err))?
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?
            .into_server()
    }

    async fn builtin_enabled(
        &self,
        user_id: &str,
    ) -> Result<BTreeMap<String, bool>, McpStoreError> {
        let rows: Vec<(String, bool)> = sqlx::query_as(
            "select name, enabled from mcp_builtin_enabled where user_id = $1 order by name",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|err| db_error(&err))?;
        Ok(rows.into_iter().collect())
    }

    async fn set_builtin_enabled(
        &self,
        user_id: &str,
        name: &str,
        enabled: bool,
    ) -> Result<(), McpStoreError> {
        sqlx::query(
            "insert into mcp_builtin_enabled (user_id, name, enabled) values ($1, $2, $3) \
             on conflict (user_id, name) do update set enabled = excluded.enabled, \
             updated_at = now()",
        )
        .bind(user_id)
        .bind(name)
        .bind(enabled)
        .execute(&self.pool)
        .await
        .map_err(|err| db_error(&err))?;
        Ok(())
    }

    async fn set_provider_config(
        &self,
        user_id: &str,
        name: &str,
        provider_config: Value,
    ) -> Result<UserMcpServer, McpStoreError> {
        let sql = format!(
            "update mcp_servers set provider_config = $3, updated_at = now() \
             where scope = 'user' and user_id = $1 and name = $2 returning {}",
            server_columns()
        );
        sqlx::query_as::<_, UserServerRow>(&sql)
            .bind(user_id)
            .bind(name)
            .bind(provider_config)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| db_error(&err))?
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?
            .into_server()
    }

    async fn create_pending_oauth(&self, pending: PendingOAuthState) -> Result<(), McpStoreError> {
        sqlx::query(
            "insert into mcp_oauth_pending \
             (state, user_id, server_name, redirect_uri, return_to, code_verifier, \
              created_at, expires_at) \
             values ($1, $2, $3, $4, $5, $6, $7::timestamptz, $8::timestamptz)",
        )
        .bind(&pending.state)
        .bind(&pending.user_id)
        .bind(&pending.server_name)
        .bind(&pending.redirect_uri)
        .bind(&pending.return_to)
        .bind(&pending.code_verifier)
        .bind(&pending.created_at)
        .bind(&pending.expires_at)
        .execute(&self.pool)
        .await
        .map_err(|err| db_error(&err))?;
        Ok(())
    }

    async fn claim_pending_oauth(
        &self,
        state: &str,
    ) -> Result<Option<PendingOAuthState>, McpStoreError> {
        // 单条 UPDATE 就是单次认领：两个并发的 callback 只有一个能拿到行
        // （另一个的 `consumed_at is null` 已经不成立）。
        let sql = format!(
            "update mcp_oauth_pending set consumed_at = now() \
             where state = $1 and consumed_at is null and expires_at > now() \
             returning state, user_id, server_name, redirect_uri, return_to, code_verifier, \
               to_char(created_at at time zone 'UTC', {RFC3339_SQL}) as created_at, \
               to_char(expires_at at time zone 'UTC', {RFC3339_SQL}) as expires_at"
        );
        #[allow(clippy::items_after_statements)] // 行类型只服务这一条查询，就地声明更好读
        #[derive(sqlx::FromRow)]
        struct PendingRow {
            state: String,
            user_id: String,
            server_name: String,
            redirect_uri: String,
            return_to: Option<String>,
            code_verifier: String,
            created_at: String,
            expires_at: String,
        }
        let row = sqlx::query_as::<_, PendingRow>(&sql)
            .bind(state)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(row.map(|row| PendingOAuthState {
            state: row.state,
            user_id: row.user_id,
            server_name: row.server_name,
            redirect_uri: row.redirect_uri,
            return_to: row.return_to,
            code_verifier: row.code_verifier,
            created_at: row.created_at,
            expires_at: row.expires_at,
        }))
    }

    async fn delete_pending_oauth(&self, state: &str) -> Result<(), McpStoreError> {
        sqlx::query("delete from mcp_oauth_pending where state = $1")
            .bind(state)
            .execute(&self.pool)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(())
    }
}
