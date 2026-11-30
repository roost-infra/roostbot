//! 内存实现：契约测试与无数据库开发用。
//!
//! 与 Postgres 实现的语义保持一致：
//! - `create_servers` 整体原子（先校验完整批次，再一次性写入）；
//! - 单工作区上限 20，在锁内判断（对应 Postgres 的 advisory lock + count）；
//! - 配置变更清空工具缓存，只改 `enabled` 不清；
//! - 密钥只以 ciphertext + fingerprint 保存，`StoredSecret` 的 `Debug` 手写脱敏。
//!
//! 差异：没有 `workspaces` 表，[`McpStore::list_servers_for_user`] 返回全部 server
//! （跨工作区汇总的归属过滤只有 Postgres 实现有）。

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;
use roostbot_core::WorkspaceId;
use roostbot_core::hash::sha256_hex;

use super::{
    MAX_SECRETS_PER_USER, MAX_SERVERS_PER_WORKSPACE, McpServer, McpServerDraft, McpServerKey,
    McpStore, McpStoreError, McpTool, McpTransport, McpVaultSecret, MemoryMcpSnapshotHandle,
    UserVaultSecret, VaultSnapshot, now_rfc3339, revokes_approval_rules,
};

#[derive(Debug, Default)]
pub struct MemoryMcpStore {
    inner: Mutex<Inner>,
    /// 配置变更时用来失效工具快照 + 发现缓存（issue #256）；`None` = 独立存储，
    /// 行为与 P2 相同（旧语义：只清 `mcp_servers.tools`）。
    snapshots: Option<MemoryMcpSnapshotHandle>,
}

#[derive(Debug, Default)]
struct Inner {
    servers: HashMap<(WorkspaceId, String), McpServer>,
    /// workspace -> `mcp_config_version`（Postgres 的触发器在内存里的等价物）。
    versions: HashMap<WorkspaceId, u64>,
    /// workspace -> 被显式禁用的内置 server 名（`mcp_servers.source='builtin'` 行）。
    builtin_disabled: HashSet<(WorkspaceId, String)>,
    secrets: HashMap<(WorkspaceId, String), StoredSecret>,
    /// 用户级 vault（0030 起的真相）。键是 `(user_id, name)`。
    user_secrets: HashMap<(String, String), StoredUserSecret>,
}

/// 库里的一行密钥。**不在任何对外视图里**；`Debug` 手写脱敏，密文不进日志。
struct StoredSecret {
    ciphertext: Vec<u8>,
    fingerprint: String,
    created_at: String,
}

impl fmt::Debug for StoredSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredSecret")
            .field(
                "ciphertext",
                &format_args!("<redacted {} bytes>", self.ciphertext.len()),
            )
            .field("fingerprint", &self.fingerprint)
            .field("created_at", &self.created_at)
            .finish()
    }
}

impl StoredSecret {
    fn view(&self, workspace_id: WorkspaceId, name: &str) -> McpVaultSecret {
        McpVaultSecret {
            workspace_id,
            name: name.to_owned(),
            fingerprint: self.fingerprint.clone(),
            created_at: self.created_at.clone(),
        }
    }
}

/// 用户级 vault 的一行。`Debug` 手写脱敏，密文不进日志。
struct StoredUserSecret {
    ciphertext: Vec<u8>,
    fingerprint: String,
    description: String,
    created_at: String,
    updated_at: String,
}

impl fmt::Debug for StoredUserSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredUserSecret")
            .field(
                "ciphertext",
                &format_args!("<redacted {} bytes>", self.ciphertext.len()),
            )
            .field("fingerprint", &self.fingerprint)
            .field("description", &self.description)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

impl StoredUserSecret {
    fn view(&self, name: &str) -> UserVaultSecret {
        UserVaultSecret {
            name: name.to_owned(),
            fingerprint: self.fingerprint.clone(),
            description: self.description.clone(),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
        }
    }
}

/// 内存实现的密文聚合指纹：与 Postgres 的 `md5(string_agg(...))` 同构，
/// 只是把 md5 换成 sha256（本 crate 不引 md5）。它只用于**同一实现内**的
/// 前后比较（收敛循环），不跨实现、也不对外暴露。
fn user_fingerprint(inner: &Inner, user_id: &str) -> String {
    let mut names: Vec<&String> = inner
        .user_secrets
        .keys()
        .filter(|(candidate, _)| candidate == user_id)
        .map(|(_, name)| name)
        .collect();
    if names.is_empty() {
        return String::new();
    }
    names.sort();
    let canonical = names
        .iter()
        .map(|name| {
            let record = &inner.user_secrets[&(user_id.to_owned(), (*name).clone())];
            format!("{name}:{}", sha256_hex(&record.ciphertext))
        })
        .collect::<Vec<_>>()
        .join(",");
    sha256_hex(canonical.as_bytes())
}

impl MemoryMcpStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 与快照存储共享失效（issue #256）：配置变更时清掉该 server 的工具快照与
    /// 发现缓存。用法：`MemoryMcpStore::new().with_snapshots(snapshots.handle())`。
    #[must_use]
    pub fn with_snapshots(mut self, snapshots: MemoryMcpSnapshotHandle) -> Self {
        self.snapshots = Some(snapshots);
        self
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("MCP 存储锁未被毒化")
    }
}

impl Inner {
    /// 与 0060 的触发器同语义：一次配置变更 = 版本 +1。
    fn bump_version(&mut self, workspace_id: WorkspaceId) {
        let version = self.versions.entry(workspace_id).or_insert(0);
        *version = version.saturating_add(1);
    }
}

#[async_trait]
impl McpStore for MemoryMcpStore {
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
        let mut inner = self.lock();

        let existing = inner
            .servers
            .keys()
            .filter(|(candidate, _)| *candidate == workspace_id)
            .count();
        if existing.saturating_add(drafts.len()) > MAX_SERVERS_PER_WORKSPACE {
            return Err(McpStoreError::TooManyServers {
                limit: MAX_SERVERS_PER_WORKSPACE,
            });
        }

        // 先整批检查（含批次内重名），再写入——任何一条冲突都不改变存储。
        let mut seen = HashSet::with_capacity(drafts.len());
        for draft in &drafts {
            if !seen.insert(draft.name.as_str())
                || inner
                    .servers
                    .contains_key(&(workspace_id, draft.name.clone()))
                // tombstone 行和用户行共用 `(workspace_id, name)` 唯一性：
                // 一个 workspace 里同名只能有一条，所以被禁用的 builtin 名字
                // 不能再建用户 server（与 Postgres 的唯一索引一致）。
                || inner
                    .builtin_disabled
                    .contains(&(workspace_id, draft.name.clone()))
            {
                return Err(McpStoreError::ServerExists(draft.name.clone()));
            }
        }

        let now = now_rfc3339();
        let mut created = Vec::with_capacity(drafts.len());
        for draft in drafts {
            let server = McpServer {
                workspace_id,
                name: draft.name,
                transport: draft.transport,
                command: draft.command,
                args: draft.args,
                env_refs: draft.env_refs,
                url: draft.url,
                header_refs: draft.header_refs,
                enabled: draft.enabled,
                placement: draft.placement,
                discovery_uses_secrets: draft.discovery_uses_secrets,
                description: draft.description,
                instruction: draft.instruction,
                tool_exposure_mode: draft.tool_exposure_mode,
                version: 1,
                tools: Vec::new(),
                tools_synced_at: None,
                source_plugin: draft.source_plugin,
                created_at: now.clone(),
                updated_at: now.clone(),
            };
            inner
                .servers
                .insert((workspace_id, server.name.clone()), server.clone());
            created.push(server);
        }
        for _ in 0..created.len() {
            inner.bump_version(workspace_id);
        }
        Ok(created)
    }

    async fn list_servers(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<McpServer>, McpStoreError> {
        let inner = self.lock();
        let mut servers: Vec<McpServer> = inner
            .servers
            .values()
            .filter(|server| server.workspace_id == workspace_id)
            .cloned()
            .collect();
        servers.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(servers)
    }

    async fn get_server(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
    ) -> Result<McpServer, McpStoreError> {
        let inner = self.lock();
        inner
            .servers
            .get(&(workspace_id, name.to_owned()))
            .cloned()
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))
    }

    async fn update_server(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        draft: McpServerDraft,
    ) -> Result<McpServer, McpStoreError> {
        let mut inner = self.lock();
        let key = (workspace_id, name.to_owned());
        let old = inner
            .servers
            .get(&key)
            .cloned()
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?;

        // 配置变更 = 换了进程/端点/注入凭据/执行位置：工具缓存与审批规则都失效。
        let invalidate = revokes_approval_rules(&old, &draft);
        // 版本列的口径比"能力变更"宽：description/instruction/暴露形态/enabled/
        // discovery_uses_secrets 也算一次配置变更（与 0073 触发器比较的列集合一致）。
        // `discovery_uses_secrets` 只改探测行为，不换能力，所以不清工具缓存。
        let config_changed = invalidate
            || old.enabled != draft.enabled
            || old.discovery_uses_secrets != draft.discovery_uses_secrets
            || old.description != draft.description
            || old.instruction != draft.instruction
            || old.tool_exposure_mode != draft.tool_exposure_mode;
        let server = McpServer {
            workspace_id,
            // 名字来自路径，PUT 不接受改名。
            name: name.to_owned(),
            transport: draft.transport,
            command: draft.command,
            args: draft.args,
            env_refs: draft.env_refs,
            url: draft.url,
            header_refs: draft.header_refs,
            enabled: draft.enabled,
            placement: draft.placement,
            discovery_uses_secrets: draft.discovery_uses_secrets,
            description: draft.description,
            instruction: draft.instruction,
            tool_exposure_mode: draft.tool_exposure_mode,
            // 配置列有变化时版本 +1（与触发器一致）；只有工具缓存失效时不动。
            version: old.version.saturating_add(u64::from(config_changed)),
            tools: if invalidate { Vec::new() } else { old.tools },
            tools_synced_at: if invalidate {
                None
            } else {
                old.tools_synced_at
            },
            // 用户 PUT 一个插件装的 server 不改变它属于哪个插件。
            source_plugin: old.source_plugin,
            created_at: old.created_at,
            updated_at: now_rfc3339(),
        };
        if config_changed {
            inner.bump_version(workspace_id);
        }
        inner.servers.insert(key, server.clone());
        // 配置变更后旧工具面立即失效（issue #256）：否则 `GET .../tools` 会继续
        // 广告上一轮的快照，直到有人再跑一次 discover。与 Postgres 的同一个事务
        // 等价——这里在同一个存储锁内完成。
        if config_changed && let Some(snapshots) = &self.snapshots {
            snapshots.clear(&McpServerKey::workspace(workspace_id, name.to_owned()));
        }
        Ok(server)
    }

    async fn delete_server(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
    ) -> Result<(), McpStoreError> {
        let mut inner = self.lock();
        inner
            .servers
            .remove(&(workspace_id, name.to_owned()))
            .map(|_| ())
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?;
        inner.bump_version(workspace_id);
        Ok(())
    }

    async fn set_enabled(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        enabled: bool,
    ) -> Result<McpServer, McpStoreError> {
        let mut inner = self.lock();
        let (view, changed) = {
            let server = inner
                .servers
                .get_mut(&(workspace_id, name.to_owned()))
                .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?;
            let changed = server.enabled != enabled;
            server.enabled = enabled;
            if changed {
                // 行级版本与 Postgres 的 BEFORE UPDATE 触发器同口径。
                server.version = server.version.saturating_add(1);
            }
            server.updated_at = now_rfc3339();
            (server.clone(), changed)
        };
        if changed {
            inner.bump_version(workspace_id);
        }
        Ok(view)
    }

    async fn set_tools(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        tools: Vec<McpTool>,
        synced_at: &str,
    ) -> Result<McpServer, McpStoreError> {
        let mut inner = self.lock();
        let server = inner
            .servers
            .get_mut(&(workspace_id, name.to_owned()))
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?;
        server.tools = tools;
        server.tools_synced_at = Some(synced_at.to_owned());
        server.updated_at = now_rfc3339();
        Ok(server.clone())
    }

    async fn list_servers_for_user(&self, _user_id: &str) -> Result<Vec<McpServer>, McpStoreError> {
        // 无 workspaces 表：内存模式不做归属过滤（仅开发/测试）。
        let inner = self.lock();
        let mut servers: Vec<McpServer> = inner.servers.values().cloned().collect();
        servers.sort_by(|left, right| {
            left.workspace_id
                .cmp(&right.workspace_id)
                .then_with(|| left.name.cmp(&right.name))
        });
        Ok(servers)
    }

    async fn list_servers_by_source_plugin(
        &self,
        workspace_id: WorkspaceId,
        source_plugin: &str,
    ) -> Result<Vec<McpServer>, McpStoreError> {
        let inner = self.lock();
        let mut servers: Vec<McpServer> = inner
            .servers
            .values()
            .filter(|server| {
                server.workspace_id == workspace_id
                    && server.source_plugin.as_deref() == Some(source_plugin)
            })
            .cloned()
            .collect();
        servers.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(servers)
    }

    async fn delete_servers_by_source_plugin(
        &self,
        workspace_id: WorkspaceId,
        source_plugin: &str,
    ) -> Result<u64, McpStoreError> {
        let mut inner = self.lock();
        let keys: Vec<(WorkspaceId, String)> = inner
            .servers
            .iter()
            .filter(|((candidate, _), server)| {
                *candidate == workspace_id && server.source_plugin.as_deref() == Some(source_plugin)
            })
            .map(|(key, _)| key.clone())
            .collect();
        let removed = keys.len() as u64;
        for key in keys {
            inner.servers.remove(&key);
        }
        for _ in 0..removed {
            inner.bump_version(workspace_id);
        }
        Ok(removed)
    }

    async fn set_enabled_by_source_plugin(
        &self,
        workspace_id: WorkspaceId,
        source_plugin: &str,
        enabled: bool,
    ) -> Result<u64, McpStoreError> {
        let mut inner = self.lock();
        let mut changed = 0u64;
        for ((candidate, _), server) in &mut inner.servers {
            if *candidate == workspace_id
                && server.source_plugin.as_deref() == Some(source_plugin)
                && server.enabled != enabled
            {
                server.enabled = enabled;
                server.version = server.version.saturating_add(1);
                server.updated_at = now_rfc3339();
                changed += 1;
            }
        }
        for _ in 0..changed {
            inner.bump_version(workspace_id);
        }
        Ok(changed)
    }

    async fn mcp_config_version(&self, workspace_id: WorkspaceId) -> Result<u64, McpStoreError> {
        Ok(self
            .lock()
            .versions
            .get(&workspace_id)
            .copied()
            .unwrap_or(0))
    }

    async fn list_builtin_tombstones(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<String>, McpStoreError> {
        let inner = self.lock();
        let mut names: Vec<String> = inner
            .builtin_disabled
            .iter()
            .filter(|(candidate, _)| *candidate == workspace_id)
            .map(|(_, name)| name.clone())
            .collect();
        names.sort();
        Ok(names)
    }

    async fn set_builtin_disabled(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        _transport: McpTransport,
        disabled: bool,
    ) -> Result<(), McpStoreError> {
        let mut inner = self.lock();
        let key = (workspace_id, name.to_owned());
        // 与 Postgres 的 `on conflict do nothing` 同语义：同名用户行已经占了
        // `(workspace_id, name)`，tombstone 不需要也不能再插。
        if disabled && inner.servers.contains_key(&key) {
            return Ok(());
        }
        let changed = if disabled {
            inner.builtin_disabled.insert(key)
        } else {
            inner.builtin_disabled.remove(&key)
        };
        if changed {
            inner.bump_version(workspace_id);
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
        let mut inner = self.lock();
        let key = (workspace_id, name.to_owned());
        if inner.secrets.contains_key(&key) {
            return Err(McpStoreError::SecretExists(name.to_owned()));
        }
        let record = StoredSecret {
            ciphertext,
            fingerprint,
            created_at: now_rfc3339(),
        };
        let view = record.view(workspace_id, name);
        inner.secrets.insert(key, record);
        Ok(view)
    }

    async fn update_secret(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
        ciphertext: Vec<u8>,
        fingerprint: String,
    ) -> Result<McpVaultSecret, McpStoreError> {
        let mut inner = self.lock();
        let record = inner
            .secrets
            .get_mut(&(workspace_id, name.to_owned()))
            .ok_or_else(|| McpStoreError::SecretNotFound(name.to_owned()))?;
        record.ciphertext = ciphertext;
        record.fingerprint = fingerprint;
        Ok(record.view(workspace_id, name))
    }

    async fn list_secrets(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<McpVaultSecret>, McpStoreError> {
        let inner = self.lock();
        let mut secrets: Vec<McpVaultSecret> = inner
            .secrets
            .iter()
            .filter(|((candidate, _), _)| *candidate == workspace_id)
            .map(|((_, name), record)| record.view(workspace_id, name))
            .collect();
        secrets.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(secrets)
    }

    async fn delete_secret(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
    ) -> Result<(), McpStoreError> {
        let mut inner = self.lock();
        inner
            .secrets
            .remove(&(workspace_id, name.to_owned()))
            .map(|_| ())
            .ok_or_else(|| McpStoreError::SecretNotFound(name.to_owned()))
    }

    async fn secret_exists(
        &self,
        workspace_id: WorkspaceId,
        name: &str,
    ) -> Result<bool, McpStoreError> {
        let inner = self.lock();
        Ok(inner.secrets.contains_key(&(workspace_id, name.to_owned())))
    }

    async fn create_user_secret(
        &self,
        user_id: &str,
        name: &str,
        ciphertext: Vec<u8>,
        fingerprint: String,
        description: &str,
    ) -> Result<UserVaultSecret, McpStoreError> {
        let mut inner = self.lock();
        let key = (user_id.to_owned(), name.to_owned());
        if inner.user_secrets.contains_key(&key) {
            return Err(McpStoreError::SecretExists(name.to_owned()));
        }
        let count = inner
            .user_secrets
            .keys()
            .filter(|(candidate, _)| candidate == user_id)
            .count();
        if count >= MAX_SECRETS_PER_USER {
            return Err(McpStoreError::TooManySecrets {
                limit: MAX_SECRETS_PER_USER,
            });
        }
        let now = now_rfc3339();
        let record = StoredUserSecret {
            ciphertext,
            fingerprint,
            description: description.to_owned(),
            created_at: now.clone(),
            updated_at: now,
        };
        let view = record.view(name);
        inner.user_secrets.insert(key, record);
        Ok(view)
    }

    async fn update_user_secret(
        &self,
        user_id: &str,
        name: &str,
        ciphertext: Vec<u8>,
        fingerprint: String,
    ) -> Result<UserVaultSecret, McpStoreError> {
        let mut inner = self.lock();
        let record = inner
            .user_secrets
            .get_mut(&(user_id.to_owned(), name.to_owned()))
            .ok_or_else(|| McpStoreError::SecretNotFound(name.to_owned()))?;
        record.ciphertext = ciphertext;
        record.fingerprint = fingerprint;
        record.updated_at = now_rfc3339();
        Ok(record.view(name))
    }

    async fn list_user_secrets(
        &self,
        user_id: &str,
    ) -> Result<Vec<UserVaultSecret>, McpStoreError> {
        let inner = self.lock();
        let mut secrets: Vec<UserVaultSecret> = inner
            .user_secrets
            .iter()
            .filter(|((candidate, _), _)| candidate == user_id)
            .map(|((_, name), record)| record.view(name))
            .collect();
        secrets.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(secrets)
    }

    async fn delete_user_secret(&self, user_id: &str, name: &str) -> Result<(), McpStoreError> {
        let mut inner = self.lock();
        inner
            .user_secrets
            .remove(&(user_id.to_owned(), name.to_owned()))
            .map(|_| ())
            .ok_or_else(|| McpStoreError::SecretNotFound(name.to_owned()))
    }

    async fn user_secret_exists(&self, user_id: &str, name: &str) -> Result<bool, McpStoreError> {
        let inner = self.lock();
        Ok(inner
            .user_secrets
            .contains_key(&(user_id.to_owned(), name.to_owned())))
    }

    async fn user_vault_snapshot(&self, user_id: &str) -> Result<VaultSnapshot, McpStoreError> {
        let inner = self.lock();
        let ciphertexts = inner
            .user_secrets
            .iter()
            .filter(|((candidate, _), _)| candidate == user_id)
            .map(|((_, name), record)| (name.clone(), record.ciphertext.clone()))
            .collect();
        Ok(VaultSnapshot {
            ciphertexts,
            fingerprint: user_fingerprint(&inner, user_id),
        })
    }

    async fn user_vault_fingerprint(&self, user_id: &str) -> Result<String, McpStoreError> {
        let inner = self.lock();
        Ok(user_fingerprint(&inner, user_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{
        DiscoveryRecord, McpPlacement, McpServerKey, McpSnapshotStore as _, McpToolExposureMode,
        McpTransport, MemoryMcpSnapshotStore, SnapshotToolDraft,
    };

    fn draft(name: &str) -> McpServerDraft {
        McpServerDraft {
            name: name.to_owned(),
            transport: McpTransport::Stdio,
            command: Some("npx".to_owned()),
            args: Vec::new(),
            env_refs: Vec::new(),
            url: None,
            header_refs: Vec::new(),
            enabled: true,
            placement: McpPlacement::Sandbox,
            discovery_uses_secrets: false,
            description: String::new(),
            instruction: String::new(),
            tool_exposure_mode: McpToolExposureMode::Summary,
            source_plugin: None,
        }
    }

    /// 与迁移 0073 的 check 一致的形态：http 可以 host 也可以 sandbox。
    fn http_draft(name: &str) -> McpServerDraft {
        let mut draft = draft(name);
        draft.transport = McpTransport::Http;
        draft.command = None;
        draft.url = Some("https://example.com/mcp".to_owned());
        draft.placement = McpPlacement::Host;
        draft
    }

    #[tokio::test]
    async fn batch_create_is_all_or_nothing() {
        let store = MemoryMcpStore::new();
        let workspace = WorkspaceId::now();
        let err = store
            .create_servers(workspace, vec![draft("one"), draft("two"), draft("one")])
            .await
            .unwrap_err();
        assert!(matches!(err, McpStoreError::ServerExists(name) if name == "one"));
        assert!(
            store.list_servers(workspace).await.unwrap().is_empty(),
            "批次里有一条重复，整批都不能落库"
        );
    }

    #[tokio::test]
    async fn server_limit_is_twenty() {
        let store = MemoryMcpStore::new();
        let workspace = WorkspaceId::now();
        for index in 0..MAX_SERVERS_PER_WORKSPACE {
            store
                .create_server(workspace, draft(&format!("server{index}")))
                .await
                .unwrap();
        }
        let err = store
            .create_server(workspace, draft("overflow"))
            .await
            .unwrap_err();
        assert!(matches!(err, McpStoreError::TooManyServers { limit: 20 }));
    }

    #[tokio::test]
    async fn config_change_clears_tools_cache_but_enabled_does_not() {
        let store = MemoryMcpStore::new();
        let workspace = WorkspaceId::now();
        store
            .create_server(workspace, draft("github"))
            .await
            .unwrap();
        store
            .set_tools(
                workspace,
                "github",
                vec![McpTool {
                    name: "read_csv".to_owned(),
                    description: None,
                    input_schema: serde_json::json!({ "type": "object" }),
                }],
                "2026-11-26T00:00:00.000Z",
            )
            .await
            .unwrap();

        // 只启停：缓存保留。
        let server = store.set_enabled(workspace, "github", false).await.unwrap();
        assert_eq!(server.tools.len(), 1);
        assert!(server.tools_synced_at.is_some());

        // 换 command：缓存失效。
        let mut changed = draft("github");
        changed.command = Some("uvx".to_owned());
        let server = store
            .update_server(workspace, "github", changed)
            .await
            .unwrap();
        assert!(server.tools.is_empty());
        assert!(server.tools_synced_at.is_none());
    }

    // ------------------------------------------------------------ P3：位置 / 发现开关

    #[tokio::test]
    async fn placement_and_discovery_secrets_round_trip_and_bump_version() {
        let store = MemoryMcpStore::new();
        let workspace = WorkspaceId::now();
        let created = store
            .create_server(workspace, http_draft("github"))
            .await
            .unwrap();
        assert_eq!(created.placement, McpPlacement::Host);
        assert!(!created.discovery_uses_secrets);
        assert_eq!(created.version, 1);
        assert_eq!(store.mcp_config_version(workspace).await.unwrap(), 1);

        store
            .set_tools(
                workspace,
                "github",
                vec![McpTool {
                    name: "read_csv".to_owned(),
                    description: None,
                    input_schema: serde_json::json!({ "type": "object" }),
                }],
                "2026-11-30T00:00:00.000Z",
            )
            .await
            .unwrap();

        // 换执行位置（host → sandbox）= 换能力：版本 +1，工具缓存失效。
        let mut moved = http_draft("github");
        moved.placement = McpPlacement::Sandbox;
        let updated = store
            .update_server(workspace, "github", moved)
            .await
            .unwrap();
        assert_eq!(updated.placement, McpPlacement::Sandbox);
        assert_eq!(updated.version, 2);
        assert!(updated.tools.is_empty(), "换执行位置要清工具缓存");
        assert_eq!(store.mcp_config_version(workspace).await.unwrap(), 2);

        store
            .set_tools(
                workspace,
                "github",
                vec![McpTool {
                    name: "read_csv".to_owned(),
                    description: None,
                    input_schema: serde_json::json!({ "type": "object" }),
                }],
                "2026-11-30T00:00:00.000Z",
            )
            .await
            .unwrap();

        // 只改探测是否带密钥：版本 +1，但不换能力，工具缓存保留。
        let mut probe = http_draft("github");
        probe.placement = McpPlacement::Sandbox;
        probe.discovery_uses_secrets = true;
        let updated = store
            .update_server(workspace, "github", probe)
            .await
            .unwrap();
        assert!(updated.discovery_uses_secrets);
        assert_eq!(updated.version, 3);
        assert_eq!(updated.tools.len(), 1, "只改探测行为不清工具缓存");
        assert_eq!(store.mcp_config_version(workspace).await.unwrap(), 3);

        // 同值写入不是变更（与 0073 触发器的 `is distinct from` 一致）。
        let mut same = http_draft("github");
        same.placement = McpPlacement::Sandbox;
        same.discovery_uses_secrets = true;
        let updated = store
            .update_server(workspace, "github", same)
            .await
            .unwrap();
        assert_eq!(updated.version, 3);
        assert_eq!(store.mcp_config_version(workspace).await.unwrap(), 3);
    }

    /// Lead addendum（issue #256）：配置变更时工具快照 + 发现缓存必须一起失效，
    /// 否则 `GET .../tools` 会继续广告旧工具面直到有人再跑 discover。
    #[tokio::test]
    async fn config_change_clears_snapshot_and_discovery_cache() {
        let snapshots = MemoryMcpSnapshotStore::new();
        let store = MemoryMcpStore::new().with_snapshots(snapshots.handle());
        let workspace = WorkspaceId::now();
        store
            .create_server(workspace, http_draft("github"))
            .await
            .unwrap();
        let key = McpServerKey::workspace(workspace, "github");
        snapshots
            .record_discovery(
                &key,
                DiscoveryRecord::Ok {
                    fingerprint: "sha256:old".to_owned(),
                    server_name: "github-mcp".to_owned(),
                    server_version: "1.0.0".to_owned(),
                    tools: vec![SnapshotToolDraft::new(
                        "read_file",
                        "读文件",
                        serde_json::json!({"type": "object"}),
                    )],
                },
            )
            .await
            .unwrap();
        assert!(snapshots.snapshot(&key).await.unwrap().is_synced());
        assert!(snapshots.discovery(&key).await.unwrap().is_some());

        // 只改 placement 也是配置变更：版本 +1，旧工具面与发现缓存一起失效。
        let mut moved = http_draft("github");
        moved.placement = McpPlacement::Sandbox;
        let updated = store
            .update_server(workspace, "github", moved)
            .await
            .unwrap();
        assert_eq!(updated.version, 2);
        assert_eq!(store.mcp_config_version(workspace).await.unwrap(), 2);
        assert!(
            !snapshots.snapshot(&key).await.unwrap().is_synced(),
            "配置变更后旧工具快照不能再被读到"
        );
        assert_eq!(
            snapshots.discovery(&key).await.unwrap(),
            None,
            "配置变更后发现缓存也要失效"
        );
    }

    #[tokio::test]
    async fn user_vault_uniqueness_limit_and_scope() {
        let store = MemoryMcpStore::new();
        let user = "user-a";
        for index in 0..MAX_SECRETS_PER_USER {
            store
                .create_user_secret(
                    user,
                    &format!("SECRET_{index}"),
                    b"v1:ciphertext".to_vec(),
                    format!("sha256:{index}"),
                    "",
                )
                .await
                .unwrap();
        }
        // 第 51 条 → 上限错误。
        let err = store
            .create_user_secret(
                user,
                "OVERFLOW",
                b"v1:x".to_vec(),
                "sha256:x".to_owned(),
                "",
            )
            .await
            .unwrap_err();
        assert!(matches!(err, McpStoreError::TooManySecrets { limit: 50 }));

        // 同名 → SecretExists（唯一性是存储层权威）。
        let other = MemoryMcpStore::new();
        other
            .create_user_secret(
                user,
                "GH_TOKEN",
                b"v1:a".to_vec(),
                "sha256:a".to_owned(),
                "",
            )
            .await
            .unwrap();
        let err = other
            .create_user_secret(
                user,
                "GH_TOKEN",
                b"v1:b".to_vec(),
                "sha256:b".to_owned(),
                "",
            )
            .await
            .unwrap_err();
        assert!(matches!(err, McpStoreError::SecretExists(name) if name == "GH_TOKEN"));

        // 另一个用户同名可以存在（作用域是用户，不是全局）。
        other
            .create_user_secret(
                "user-b",
                "GH_TOKEN",
                b"v1:c".to_vec(),
                "sha256:c".to_owned(),
                "",
            )
            .await
            .unwrap();
        assert_eq!(other.list_user_secrets(user).await.unwrap().len(), 1);
        assert_eq!(other.list_user_secrets("user-b").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn user_vault_fingerprint_tracks_ciphertext_not_description() {
        let store = MemoryMcpStore::new();
        assert_eq!(
            store.user_vault_fingerprint("user-a").await.unwrap(),
            "",
            "空库指纹为空串（与 SQL 的 coalesce 对齐）"
        );

        // 同样的密文、不同的描述 → 指纹相同（描述不在聚合里）。
        let first = MemoryMcpStore::new();
        first
            .create_user_secret(
                "user-a",
                "A",
                b"v1:same".to_vec(),
                "sha256:a".to_owned(),
                "描述一",
            )
            .await
            .unwrap();
        let second = MemoryMcpStore::new();
        second
            .create_user_secret(
                "user-a",
                "A",
                b"v1:same".to_vec(),
                "sha256:a".to_owned(),
                "描述二",
            )
            .await
            .unwrap();
        assert_eq!(
            first.user_vault_fingerprint("user-a").await.unwrap(),
            second.user_vault_fingerprint("user-a").await.unwrap(),
            "描述变更不该推进指纹"
        );

        // 密文变化 → 指纹变化。
        let before = first.user_vault_fingerprint("user-a").await.unwrap();
        first
            .update_user_secret(
                "user-a",
                "A",
                b"v1:changed".to_vec(),
                "sha256:new".to_owned(),
            )
            .await
            .unwrap();
        let after = first.user_vault_fingerprint("user-a").await.unwrap();
        assert_ne!(before, after);
        let snapshot = first.user_vault_snapshot("user-a").await.unwrap();
        assert_eq!(snapshot.ciphertexts["A"], b"v1:changed");
        assert_eq!(snapshot.fingerprint, after);
        // Debug 不泄漏密文。
        let debug = format!("{snapshot:?}");
        assert!(!debug.contains("v1:changed"), "{debug}");
    }

    #[tokio::test]
    async fn user_vault_reads_v0_and_next_write_is_v1() {
        let store = MemoryMcpStore::new();
        // 迁移期的旧行：v0 前缀（这里不经过真实加密，只验证存储原样保留）。
        store
            .create_user_secret(
                "user-a",
                "LEGACY",
                b"v0:bGVnYWN5LXZhbHVl".to_vec(),
                "sha256:legacy".to_owned(),
                "",
            )
            .await
            .unwrap();
        let snapshot = store.user_vault_snapshot("user-a").await.unwrap();
        assert!(snapshot.ciphertexts["LEGACY"].starts_with(b"v0:"));

        // 写路径（路由 / 服务）下一次写入用 V2 的 seal，落库就是 v1。
        store
            .update_user_secret(
                "user-a",
                "LEGACY",
                b"v1:bmV3LW5vbmNl:bmV3LWN0".to_vec(),
                "sha256:new".to_owned(),
            )
            .await
            .unwrap();
        let snapshot = store.user_vault_snapshot("user-a").await.unwrap();
        assert!(snapshot.ciphertexts["LEGACY"].starts_with(b"v1:"));
    }

    // ------------------------------------------------------------ P1：版本 / tombstone

    #[tokio::test]
    async fn config_version_bumps_only_on_config_changes() {
        let store = MemoryMcpStore::new();
        let workspace = WorkspaceId::now();
        assert_eq!(store.mcp_config_version(workspace).await.unwrap(), 0);

        let created = store.create_server(workspace, draft("one")).await.unwrap();
        assert_eq!(created.version, 1, "行级版本从 1 开始");
        assert_eq!(store.mcp_config_version(workspace).await.unwrap(), 1);

        let toggled = store.set_enabled(workspace, "one", false).await.unwrap();
        assert_eq!(toggled.version, 2);
        assert_eq!(
            store.mcp_config_version(workspace).await.unwrap(),
            2,
            "启停是配置变更"
        );

        // 同值写入不是变更（与 0060 触发器的 `is distinct from` 一致）。
        store.set_enabled(workspace, "one", false).await.unwrap();
        assert_eq!(store.mcp_config_version(workspace).await.unwrap(), 2);

        // 工具缓存写入不算配置变更。
        store
            .set_tools(workspace, "one", Vec::new(), "2026-11-30T00:00:00.000Z")
            .await
            .unwrap();
        assert_eq!(store.mcp_config_version(workspace).await.unwrap(), 2);

        let mut changed = draft("one");
        changed.command = Some("uvx".to_owned());
        let updated = store
            .update_server(workspace, "one", changed)
            .await
            .unwrap();
        assert_eq!(updated.version, 3);
        assert_eq!(store.mcp_config_version(workspace).await.unwrap(), 3);

        store.delete_server(workspace, "one").await.unwrap();
        assert_eq!(store.mcp_config_version(workspace).await.unwrap(), 4);
    }

    #[tokio::test]
    async fn builtin_tombstone_is_per_disabled_workspacend_blocks_same_name() {
        let store = MemoryMcpStore::new();
        let disabled_workspace = WorkspaceId::now();
        let other_workspace = WorkspaceId::now();

        store
            .set_builtin_disabled(disabled_workspace, "browser", McpTransport::Http, true)
            .await
            .unwrap();
        assert_eq!(
            store
                .list_builtin_tombstones(disabled_workspace)
                .await
                .unwrap(),
            vec!["browser".to_owned()]
        );
        assert!(
            store
                .list_builtin_tombstones(other_workspace)
                .await
                .unwrap()
                .is_empty(),
            "tombstone 不能跨 workspace 泄漏"
        );
        assert_eq!(
            store.mcp_config_version(disabled_workspace).await.unwrap(),
            1
        );
        assert_eq!(store.mcp_config_version(other_workspace).await.unwrap(), 0);

        // 同名用户行与 tombstone 共用唯一性：不能再建。
        let err = store
            .create_server(disabled_workspace, draft("browser"))
            .await
            .unwrap_err();
        assert!(matches!(err, McpStoreError::ServerExists(name) if name == "browser"));

        // 删 tombstone 后可以建，且版本继续推进。
        store
            .set_builtin_disabled(disabled_workspace, "browser", McpTransport::Http, false)
            .await
            .unwrap();
        assert!(
            store
                .list_builtin_tombstones(disabled_workspace)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            store.mcp_config_version(disabled_workspace).await.unwrap(),
            2
        );
        assert!(
            store
                .create_server(disabled_workspace, draft("browser"))
                .await
                .is_ok()
        );

        // 重复删同一个 tombstone 不是变更。
        store
            .set_builtin_disabled(disabled_workspace, "browser", McpTransport::Http, false)
            .await
            .unwrap();
        assert_eq!(
            store.mcp_config_version(disabled_workspace).await.unwrap(),
            3
        );
    }

    #[test]
    fn stored_secret_debug_never_contains_ciphertext() {
        let secret = StoredSecret {
            ciphertext: b"not-a-real-ciphertext".to_vec(),
            fingerprint: "sha256:0123456789abcdef".to_owned(),
            created_at: "2026-11-26T00:00:00.000Z".to_owned(),
        };
        let debug = format!("{secret:?}");
        assert!(!debug.contains("not-a-real-ciphertext"));
        assert!(debug.contains("redacted"));
        assert!(debug.contains("sha256:0123456789abcdef"));
    }
}
