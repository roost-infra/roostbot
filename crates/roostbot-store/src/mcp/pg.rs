//! Postgres 实现。
//!
//! 并发原语：
//! - 单工作区上限 20：`pg_advisory_xact_lock` 按 workspace 串行化，再做 count→insert，
//!   避免两个并发 import 都看到 19 条而各写 1 条；
//! - import 原子性：整个批次在一个事务里，任一条冲突/失败都回滚；
//! - 唯一性权威：(workspace_id, name) 主键，重复插入由数据库拒绝。
//!
//! 跨工作区汇总依赖 `workspaces` 表（批次 1 的 0004 迁移）：本分支单独跑迁移会缺这张表，
//! 合并后按编号顺序执行即可。

use std::collections::BTreeMap;

use async_trait::async_trait;
use roostbot_core::WorkspaceId;
use serde_json::Value;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::{
    MAX_SECRETS_PER_USER, MAX_SERVERS_PER_WORKSPACE, McpPlacement, McpServer, McpServerDraft,
    McpStore, McpStoreError, McpTool, McpToolExposureMode, McpTransport, McpVaultSecret,
    UserVaultSecret, VaultSnapshot, revokes_approval_rules,
};

/// `timestamptz` 统一按 UTC、毫秒精度、RFC 3339 输出（与契约 §1 的时间形状一致）。
pub(crate) const RFC3339_SQL: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'";

/// server 行的列清单（不带表别名；需要 join 的查询用派生表）。
fn server_columns() -> String {
    format!(
        "workspace_id, name, transport, command, args, env_refs, url, header_refs, enabled, \
         placement, discovery_uses_secrets, \
         description, instruction, tool_exposure_mode, version, tools, \
         source_plugin, \
         to_char(tools_synced_at at time zone 'UTC', {RFC3339_SQL}) as tools_synced_at, \
         to_char(created_at at time zone 'UTC', {RFC3339_SQL}) as created_at, \
         to_char(updated_at at time zone 'UTC', {RFC3339_SQL}) as updated_at"
    )
}

fn secret_columns() -> String {
    format!(
        "workspace_id, name, fingerprint, \
         to_char(created_at at time zone 'UTC', {RFC3339_SQL}) as created_at"
    )
}

fn user_secret_columns() -> String {
    format!(
        "name, fingerprint, description, \
         to_char(created_at at time zone 'UTC', {RFC3339_SQL}) as created_at, \
         to_char(updated_at at time zone 'UTC', {RFC3339_SQL}) as updated_at"
    )
}

/// 密文聚合指纹：与 dsalpa 等价（`md5(string_agg(name || ':' || md5(value)))`）。
///
/// 只用密文，所以**不解密**就能算出；描述不在聚合里，改描述不推进指纹。
/// 空库聚合为 `''`（`string_agg` 返回 NULL → coalesce）。
const USER_VAULT_FINGERPRINT_SQL: &str =
    "coalesce(md5(string_agg(name || ':' || md5(value), ',' order by name)), '')";

#[derive(Debug, Clone)]
pub struct PgMcpStore {
    pool: PgPool,
}

impl PgMcpStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

pub(crate) fn db_error(err: &sqlx::Error) -> McpStoreError {
    McpStoreError::Unavailable(err.to_string())
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(err, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}

fn to_json<T: serde::Serialize>(value: &T) -> Result<Value, McpStoreError> {
    serde_json::to_value(value)
        .map_err(|err| McpStoreError::Unavailable(format!("序列化 MCP 配置失败: {err}")))
}

fn string_list(value: Value) -> Vec<String> {
    serde_json::from_value(value).unwrap_or_default()
}

fn tool_list(value: Value) -> Vec<McpTool> {
    serde_json::from_value(value).unwrap_or_default()
}

#[derive(Debug, sqlx::FromRow)]
struct ServerRow {
    workspace_id: Uuid,
    name: String,
    transport: String,
    command: Option<String>,
    args: Value,
    env_refs: Value,
    url: Option<String>,
    header_refs: Value,
    enabled: bool,
    placement: String,
    discovery_uses_secrets: bool,
    description: String,
    instruction: String,
    tool_exposure_mode: String,
    version: i64,
    tools: Value,
    source_plugin: Option<String>,
    tools_synced_at: Option<String>,
    created_at: String,
    updated_at: String,
}

impl ServerRow {
    fn into_server(self) -> Result<McpServer, McpStoreError> {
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
        Ok(McpServer {
            workspace_id: WorkspaceId::from_uuid(self.workspace_id),
            name: self.name,
            transport,
            command: self.command,
            args: string_list(self.args),
            env_refs: string_list(self.env_refs),
            url: self.url,
            header_refs: string_list(self.header_refs),
            enabled: self.enabled,
            placement,
            discovery_uses_secrets: self.discovery_uses_secrets,
            description: self.description,
            instruction: self.instruction,
            tool_exposure_mode,
            version: u64::try_from(self.version).unwrap_or(1),
            tools: tool_list(self.tools),
            tools_synced_at: self.tools_synced_at,
            source_plugin: self.source_plugin,
            created_at: self.created_at,
            updated_at: self.updated_at,
        })
    }
}

#[derive(Debug, sqlx::FromRow)]
struct SecretRow {
    workspace_id: Uuid,
    name: String,
    fingerprint: String,
    created_at: String,
}

impl SecretRow {
    fn into_secret(self) -> McpVaultSecret {
        McpVaultSecret {
            workspace_id: WorkspaceId::from_uuid(self.workspace_id),
            name: self.name,
            fingerprint: self.fingerprint,
            created_at: self.created_at,
        }
    }
}

#[derive(Debug, sqlx::FromRow)]
struct UserSecretRow {
    name: String,
    fingerprint: String,
    description: String,
    created_at: String,
    updated_at: String,
}

impl UserSecretRow {
    fn into_secret(self) -> UserVaultSecret {
        UserVaultSecret {
            name: self.name,
            fingerprint: self.fingerprint,
            description: self.description,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

#[derive(Debug, sqlx::FromRow)]
struct VaultSnapshotRow {
    fingerprint: String,
    name: Option<String>,
    value: Option<Vec<u8>>,
}

async fn fetch_server(
    tx: &mut Transaction<'_, Postgres>,
    workspace_id: WorkspaceId,
    name: &str,
) -> Result<McpServer, McpStoreError> {
    let sql = format!(
        "select {} from mcp_servers where workspace_id = $1 and name = $2 and source = 'user'",
        server_columns()
    );
    sqlx::query_as::<_, ServerRow>(&sql)
        .bind(workspace_id.as_uuid())
        .bind(name)
        .fetch_optional(&mut **tx)
        .await
        .map_err(|err| db_error(&err))?
        .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?
        .into_server()
}

/// 配置变更时清掉这个 server 的工具快照 + 发现缓存（issue #256）。
///
/// 与配置写入在**同一个事务**里：读者不会看到"新配置已生效、旧工具面还没清"的
/// 窗口。`server_id` 用子查询解析，不额外查一次 id。
async fn clear_server_snapshots(
    tx: &mut Transaction<'_, Postgres>,
    workspace_id: WorkspaceId,
    name: &str,
) -> Result<(), McpStoreError> {
    for sql in [
        "delete from mcp_tool_snapshots where server_id = \
         (select id from mcp_servers where workspace_id = $1 and name = $2 and source = 'user')",
        "delete from mcp_discovery_snapshots where server_id = \
         (select id from mcp_servers where workspace_id = $1 and name = $2 and source = 'user')",
    ] {
        sqlx::query(sql)
            .bind(workspace_id.as_uuid())
            .bind(name)
            .execute(&mut **tx)
            .await
            .map_err(|err| db_error(&err))?;
    }
    Ok(())
}

#[async_trait]
impl McpStore for PgMcpStore {
    async fn create_server(
        &self,
        workspace_id: WorkspaceId,
        draft: McpServerDraft,
    ) -> Result<McpServer, McpStoreError> {
        let mut created = self.create_servers(workspace_id, vec![draft]).await?;
        created
            .pop()
            .ok_or_else(|| McpStoreError::Unavailable("批量创建返回了空结果".to_owned()))
    }

    async fn create_servers(
        &self,
        workspace_id: WorkspaceId,
        drafts: Vec<McpServerDraft>,
    ) -> Result<Vec<McpServer>, McpStoreError> {
        if drafts.is_empty() {
            return Ok(Vec::new());
        }
        let mut tx = self.pool.begin().await.map_err(|err| db_error(&err))?;

        // 上限是"读 count 再写"的检查，必须在工作区粒度串行化，否则并发 import 会一起越界。
        sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(workspace_id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(|err| db_error(&err))?;
        let existing: i64 = sqlx::query_scalar(
            "select count(*) from mcp_servers where workspace_id = $1 and source = 'user'",
        )
        .bind(workspace_id.as_uuid())
        .fetch_one(&mut *tx)
        .await
        .map_err(|err| db_error(&err))?;
        let existing = usize::try_from(existing).unwrap_or(usize::MAX);
        if existing.saturating_add(drafts.len()) > MAX_SERVERS_PER_WORKSPACE {
            // tx 在这里 drop → 回滚（还没写任何行）。
            return Err(McpStoreError::TooManyServers {
                limit: MAX_SERVERS_PER_WORKSPACE,
            });
        }

        let sql = format!(
            "insert into mcp_servers \
             (workspace_id, name, transport, command, args, env_refs, url, header_refs, enabled, \
              placement, discovery_uses_secrets, description, instruction, tool_exposure_mode, \
              source_plugin) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15) \
             returning {}",
            server_columns()
        );
        let mut created = Vec::with_capacity(drafts.len());
        for draft in drafts {
            let args = to_json(&draft.args)?;
            let env_refs = to_json(&draft.env_refs)?;
            let header_refs = to_json(&draft.header_refs)?;
            let row = sqlx::query_as::<_, ServerRow>(&sql)
                .bind(workspace_id.as_uuid())
                .bind(&draft.name)
                .bind(draft.transport.as_str())
                .bind(&draft.command)
                .bind(args)
                .bind(env_refs)
                .bind(&draft.url)
                .bind(header_refs)
                .bind(draft.enabled)
                .bind(draft.placement.as_str())
                .bind(draft.discovery_uses_secrets)
                .bind(&draft.description)
                .bind(&draft.instruction)
                .bind(draft.tool_exposure_mode.as_str())
                .bind(&draft.source_plugin)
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

    async fn list_servers(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<McpServer>, McpStoreError> {
        let sql = format!(
            "select {} from mcp_servers where workspace_id = $1 and source = 'user' order by name",
            server_columns()
        );
        let rows = sqlx::query_as::<_, ServerRow>(&sql)
            .bind(workspace_id.as_uuid())
            .fetch_all(&self.pool)
            .await
            .map_err(|err| db_error(&err))?;
        rows.into_iter().map(ServerRow::into_server).collect()
    }

    async fn get_server(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
    ) -> Result<McpServer, McpStoreError> {
        let sql = format!(
            "select {} from mcp_servers where workspace_id = $1 and name = $2 and source = 'user'",
            server_columns()
        );
        sqlx::query_as::<_, ServerRow>(&sql)
            .bind(workspace_id.as_uuid())
            .bind(name)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| db_error(&err))?
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?
            .into_server()
    }

    async fn update_server(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        draft: McpServerDraft,
    ) -> Result<McpServer, McpStoreError> {
        let mut tx = self.pool.begin().await.map_err(|err| db_error(&err))?;
        let old = fetch_server(&mut tx, workspace_id, name).await?;

        // 配置变更清缓存（契约 §4）；审批规则撤销见 revokes_approval_rules 的文档。
        let invalidate = revokes_approval_rules(&old, &draft);
        // 快照失效的口径与 0073 触发器推进版本的列集合一致（issue #256）：配置变了，
        // 旧工具面就不能继续被读到，等下一次 discover 重写。
        let config_changed = invalidate
            || old.enabled != draft.enabled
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
             url = $7, header_refs = $8, enabled = $9, placement = $10, \
             discovery_uses_secrets = $11, description = $12, instruction = $13, \
             tool_exposure_mode = $14, tools = $15, \
             tools_synced_at = $16::timestamptz, updated_at = now() \
             where workspace_id = $1 and name = $2 and source = 'user' returning {}",
            server_columns()
        );
        let row = sqlx::query_as::<_, ServerRow>(&sql)
            .bind(workspace_id.as_uuid())
            .bind(name)
            .bind(draft.transport.as_str())
            .bind(&draft.command)
            .bind(args)
            .bind(env_refs)
            .bind(&draft.url)
            .bind(header_refs)
            .bind(draft.enabled)
            .bind(draft.placement.as_str())
            .bind(draft.discovery_uses_secrets)
            .bind(&draft.description)
            .bind(&draft.instruction)
            .bind(draft.tool_exposure_mode.as_str())
            .bind(tools)
            .bind(synced_at)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| db_error(&err))?
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?;
        if config_changed {
            clear_server_snapshots(&mut tx, workspace_id, name).await?;
        }
        tx.commit().await.map_err(|err| db_error(&err))?;
        row.into_server()
    }

    async fn delete_server(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
    ) -> Result<(), McpStoreError> {
        let affected = sqlx::query(
            "delete from mcp_servers where workspace_id = $1 and name = $2 and source = 'user'",
        )
        .bind(workspace_id.as_uuid())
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
        workspace_id: WorkspaceId,
        name: &str,
        enabled: bool,
    ) -> Result<McpServer, McpStoreError> {
        let sql = format!(
            "update mcp_servers set enabled = $3, updated_at = now() \
             where workspace_id = $1 and name = $2 and source = 'user' returning {}",
            server_columns()
        );
        sqlx::query_as::<_, ServerRow>(&sql)
            .bind(workspace_id.as_uuid())
            .bind(name)
            .bind(enabled)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| db_error(&err))?
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?
            .into_server()
    }

    async fn set_tools(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        tools: Vec<McpTool>,
        synced_at: &str,
    ) -> Result<McpServer, McpStoreError> {
        let tools = to_json(&tools)?;
        let sql = format!(
            "update mcp_servers set tools = $3, tools_synced_at = $4::timestamptz, \
             updated_at = now() where workspace_id = $1 and name = $2 and source = 'user' \
             returning {}",
            server_columns()
        );
        sqlx::query_as::<_, ServerRow>(&sql)
            .bind(workspace_id.as_uuid())
            .bind(name)
            .bind(tools)
            .bind(synced_at)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| db_error(&err))?
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?
            .into_server()
    }

    async fn list_servers_for_user(&self, user_id: &str) -> Result<Vec<McpServer>, McpStoreError> {
        // 派生表让列清单保持一份；workspaces 表由批次 1 的 0004 迁移提供。
        let sql = format!(
            "select s.* from (select {} from mcp_servers where source = 'user') s \
             join workspaces w on w.id = s.workspace_id \
             where w.user_id = $1 order by s.workspace_id, s.name",
            server_columns()
        );
        let rows = sqlx::query_as::<_, ServerRow>(&sql)
            .bind(user_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|err| db_error(&err))?;
        rows.into_iter().map(ServerRow::into_server).collect()
    }

    async fn list_servers_by_source_plugin(
        &self,
        workspace_id: WorkspaceId,
        source_plugin: &str,
    ) -> Result<Vec<McpServer>, McpStoreError> {
        let sql = format!(
            "select {} from mcp_servers where workspace_id = $1 and source_plugin = $2 \
             and source = 'user' order by name",
            server_columns()
        );
        let rows = sqlx::query_as::<_, ServerRow>(&sql)
            .bind(workspace_id.as_uuid())
            .bind(source_plugin)
            .fetch_all(&self.pool)
            .await
            .map_err(|err| db_error(&err))?;
        rows.into_iter().map(ServerRow::into_server).collect()
    }

    async fn delete_servers_by_source_plugin(
        &self,
        workspace_id: WorkspaceId,
        source_plugin: &str,
    ) -> Result<u64, McpStoreError> {
        let result = sqlx::query(
            "delete from mcp_servers where workspace_id = $1 and source_plugin = $2 \
                 and source = 'user'",
        )
        .bind(workspace_id.as_uuid())
        .bind(source_plugin)
        .execute(&self.pool)
        .await
        .map_err(|err| db_error(&err))?;
        Ok(result.rows_affected())
    }

    async fn set_enabled_by_source_plugin(
        &self,
        workspace_id: WorkspaceId,
        source_plugin: &str,
        enabled: bool,
    ) -> Result<u64, McpStoreError> {
        let result = sqlx::query(
            "update mcp_servers set enabled = $3, updated_at = now() \
             where workspace_id = $1 and source_plugin = $2 and source = 'user'",
        )
        .bind(workspace_id.as_uuid())
        .bind(source_plugin)
        .bind(enabled)
        .execute(&self.pool)
        .await
        .map_err(|err| db_error(&err))?;
        Ok(result.rows_affected())
    }

    async fn mcp_config_version(&self, workspace_id: WorkspaceId) -> Result<u64, McpStoreError> {
        // `coalesce` 让"没有这个 workspace 行"与"版本 0"同形；调用方（契约测试的
        // 内存实现、尚未落库的工作区）不该为了读版本先处理一次 NotFound。
        let version: i64 = sqlx::query_scalar(
            "select coalesce((select mcp_config_version from workspaces where id = $1), 0)",
        )
        .bind(workspace_id.as_uuid())
        .fetch_one(&self.pool)
        .await
        .map_err(|err| db_error(&err))?;
        Ok(u64::try_from(version).unwrap_or(0))
    }

    async fn list_builtin_tombstones(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<String>, McpStoreError> {
        sqlx::query_scalar::<_, String>(
            "select name from mcp_servers \
             where workspace_id = $1 and source = 'builtin' order by name",
        )
        .bind(workspace_id.as_uuid())
        .fetch_all(&self.pool)
        .await
        .map_err(|err| db_error(&err))
    }

    async fn set_builtin_disabled(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        transport: McpTransport,
        disabled: bool,
    ) -> Result<(), McpStoreError> {
        // tombstone 只是状态：transport 从部署清单抄进来（列 not null），
        // command/url 留空（0060 的 transport 形状 check 为 builtin 放行）。
        // `on conflict do nothing` 处理"同名用户行已经占了唯一键"的情况：
        // 用户行更具体，本来就会覆盖清单，不需要再插一条 tombstone。
        if disabled {
            sqlx::query(
                "insert into mcp_servers (workspace_id, name, transport, enabled, source) \
                 values ($1, $2, $3, false, 'builtin') on conflict do nothing",
            )
            .bind(workspace_id.as_uuid())
            .bind(name)
            .bind(transport.as_str())
            .execute(&self.pool)
            .await
            .map_err(|err| db_error(&err))?;
        } else {
            sqlx::query(
                "delete from mcp_servers \
                 where workspace_id = $1 and name = $2 and source = 'builtin'",
            )
            .bind(workspace_id.as_uuid())
            .bind(name)
            .execute(&self.pool)
            .await
            .map_err(|err| db_error(&err))?;
        }
        Ok(())
    }

    async fn create_secret(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        ciphertext: Vec<u8>,
        fingerprint: String,
    ) -> Result<McpVaultSecret, McpStoreError> {
        let sql = format!(
            "insert into mcp_vault_secrets (workspace_id, name, ciphertext, fingerprint) \
             values ($1, $2, $3, $4) returning {}",
            secret_columns()
        );
        sqlx::query_as::<_, SecretRow>(&sql)
            .bind(workspace_id.as_uuid())
            .bind(name)
            .bind(ciphertext)
            .bind(fingerprint)
            .fetch_one(&self.pool)
            .await
            .map_err(|err| {
                if is_unique_violation(&err) {
                    McpStoreError::SecretExists(name.to_owned())
                } else {
                    db_error(&err)
                }
            })
            .map(SecretRow::into_secret)
    }

    async fn update_secret(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        ciphertext: Vec<u8>,
        fingerprint: String,
    ) -> Result<McpVaultSecret, McpStoreError> {
        let sql = format!(
            "update mcp_vault_secrets set ciphertext = $3, fingerprint = $4 \
             where workspace_id = $1 and name = $2 returning {}",
            secret_columns()
        );
        let row = sqlx::query_as::<_, SecretRow>(&sql)
            .bind(workspace_id.as_uuid())
            .bind(name)
            .bind(ciphertext)
            .bind(fingerprint)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| db_error(&err))?
            .ok_or_else(|| McpStoreError::SecretNotFound(name.to_owned()))?;
        Ok(row.into_secret())
    }

    async fn list_secrets(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<McpVaultSecret>, McpStoreError> {
        let sql = format!(
            "select {} from mcp_vault_secrets where workspace_id = $1 order by name",
            secret_columns()
        );
        let rows = sqlx::query_as::<_, SecretRow>(&sql)
            .bind(workspace_id.as_uuid())
            .fetch_all(&self.pool)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(rows.into_iter().map(SecretRow::into_secret).collect())
    }

    async fn delete_secret(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
    ) -> Result<(), McpStoreError> {
        let affected =
            sqlx::query("delete from mcp_vault_secrets where workspace_id = $1 and name = $2")
                .bind(workspace_id.as_uuid())
                .bind(name)
                .execute(&self.pool)
                .await
                .map_err(|err| db_error(&err))?
                .rows_affected();
        if affected == 0 {
            return Err(McpStoreError::SecretNotFound(name.to_owned()));
        }
        Ok(())
    }

    async fn secret_exists(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
    ) -> Result<bool, McpStoreError> {
        let exists: bool = sqlx::query_scalar(
            "select exists(select 1 from mcp_vault_secrets where workspace_id = $1 and name = $2)",
        )
        .bind(workspace_id.as_uuid())
        .bind(name)
        .fetch_one(&self.pool)
        .await
        .map_err(|err| db_error(&err))?;
        Ok(exists)
    }

    async fn create_user_secret(
        &self,
        user_id: &str,
        name: &str,
        ciphertext: Vec<u8>,
        fingerprint: String,
        description: &str,
    ) -> Result<UserVaultSecret, McpStoreError> {
        let mut tx = self.pool.begin().await.map_err(|err| db_error(&err))?;
        // 上限是"读 count 再写"的检查，必须按用户串行化，否则并发创建会越界。
        sqlx::query("select pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(user_id)
            .execute(&mut *tx)
            .await
            .map_err(|err| db_error(&err))?;
        let count: i64 =
            sqlx::query_scalar("select count(*) from user_vault_secrets where user_id = $1")
                .bind(user_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|err| db_error(&err))?;
        if usize::try_from(count).unwrap_or(usize::MAX) >= MAX_SECRETS_PER_USER {
            return Err(McpStoreError::TooManySecrets {
                limit: MAX_SECRETS_PER_USER,
            });
        }
        let sql = format!(
            "insert into user_vault_secrets \
             (user_id, name, value, fingerprint, description) \
             values ($1, $2, $3, $4, $5) returning {}",
            user_secret_columns()
        );
        let row = sqlx::query_as::<_, UserSecretRow>(&sql)
            .bind(user_id)
            .bind(name)
            .bind(ciphertext)
            .bind(fingerprint)
            .bind(description)
            .fetch_one(&mut *tx)
            .await
            .map_err(|err| {
                if is_unique_violation(&err) {
                    McpStoreError::SecretExists(name.to_owned())
                } else {
                    db_error(&err)
                }
            })?;
        tx.commit().await.map_err(|err| db_error(&err))?;
        Ok(row.into_secret())
    }

    async fn update_user_secret(
        &self,
        user_id: &str,
        name: &str,
        ciphertext: Vec<u8>,
        fingerprint: String,
    ) -> Result<UserVaultSecret, McpStoreError> {
        let sql = format!(
            "update user_vault_secrets set value = $3, fingerprint = $4, updated_at = now() \
             where user_id = $1 and name = $2 returning {}",
            user_secret_columns()
        );
        let row = sqlx::query_as::<_, UserSecretRow>(&sql)
            .bind(user_id)
            .bind(name)
            .bind(ciphertext)
            .bind(fingerprint)
            .fetch_optional(&self.pool)
            .await
            .map_err(|err| db_error(&err))?
            .ok_or_else(|| McpStoreError::SecretNotFound(name.to_owned()))?;
        Ok(row.into_secret())
    }

    async fn list_user_secrets(
        &self,
        user_id: &str,
    ) -> Result<Vec<UserVaultSecret>, McpStoreError> {
        let sql = format!(
            "select {} from user_vault_secrets where user_id = $1 order by name",
            user_secret_columns()
        );
        let rows = sqlx::query_as::<_, UserSecretRow>(&sql)
            .bind(user_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(rows.into_iter().map(UserSecretRow::into_secret).collect())
    }

    async fn delete_user_secret(&self, user_id: &str, name: &str) -> Result<(), McpStoreError> {
        let affected =
            sqlx::query("delete from user_vault_secrets where user_id = $1 and name = $2")
                .bind(user_id)
                .bind(name)
                .execute(&self.pool)
                .await
                .map_err(|err| db_error(&err))?
                .rows_affected();
        if affected == 0 {
            return Err(McpStoreError::SecretNotFound(name.to_owned()));
        }
        Ok(())
    }

    async fn user_secret_exists(&self, user_id: &str, name: &str) -> Result<bool, McpStoreError> {
        let exists: bool = sqlx::query_scalar(
            "select exists(select 1 from user_vault_secrets where user_id = $1 and name = $2)",
        )
        .bind(user_id)
        .bind(name)
        .fetch_one(&self.pool)
        .await
        .map_err(|err| db_error(&err))?;
        Ok(exists)
    }

    async fn user_vault_snapshot(&self, user_id: &str) -> Result<VaultSnapshot, McpStoreError> {
        // 一条语句同时取指纹与密文：两列描述同一个已提交状态，发布方据此收敛。
        let sql = format!(
            "select fp.fingerprint as fingerprint, v.name as name, v.value as value \
             from (select {USER_VAULT_FINGERPRINT_SQL} as fingerprint \
                   from user_vault_secrets where user_id = $1) fp \
             left join user_vault_secrets v on v.user_id = $1"
        );
        let rows = sqlx::query_as::<_, VaultSnapshotRow>(&sql)
            .bind(user_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|err| db_error(&err))?;
        let fingerprint = rows
            .first()
            .map(|row| row.fingerprint.clone())
            .unwrap_or_default();
        let ciphertexts = rows
            .into_iter()
            .filter_map(|row| row.name.zip(row.value))
            .collect::<BTreeMap<_, _>>();
        Ok(VaultSnapshot {
            ciphertexts,
            fingerprint,
        })
    }

    async fn user_vault_fingerprint(&self, user_id: &str) -> Result<String, McpStoreError> {
        let sql = format!(
            "select {USER_VAULT_FINGERPRINT_SQL} from user_vault_secrets where user_id = $1"
        );
        sqlx::query_scalar::<_, String>(&sql)
            .bind(user_id)
            .fetch_one(&self.pool)
            .await
            .map_err(|err| db_error(&err))
    }
}
