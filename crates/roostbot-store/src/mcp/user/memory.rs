//! 用户级 MCP 与内置开关的内存实现（契约测试 / 无数据库开发）。
//!
//! 语义与 Postgres 实现一致：
//! - `create_servers` 整体原子，单用户上限 [`MAX_USER_SERVERS`]；
//! - 配置变更清空工具缓存，只改 `enabled` / `new_workspaces` 不清；
//! - 内置开关按 `(user_id, name)` 幂等覆盖。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;

use serde_json::Value;

use super::{
    MAX_USER_SERVERS, PendingOAuthState, UserMcpBinding, UserMcpServer, UserMcpServerDraft,
    UserMcpStore, user_config_changed,
};
use crate::mcp::{McpServerKey, McpStoreError, McpTool, MemoryMcpSnapshotHandle, now_rfc3339};

#[derive(Debug, Default)]
pub struct MemoryUserMcpStore {
    inner: Mutex<Inner>,
    /// 配置变更时用来失效工具快照 + 发现缓存（issue #256）；`None` = 独立存储。
    snapshots: Option<MemoryMcpSnapshotHandle>,
}

#[derive(Debug, Default)]
struct Inner {
    servers: HashMap<(String, String), UserMcpServer>,
    builtins: HashMap<(String, String), bool>,
    /// `state -> (pending, consumed_at)`；未消费且未过期才能被认领。
    pending_oauth: HashMap<String, (PendingOAuthState, Option<String>)>,
}

impl MemoryUserMcpStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 与快照存储共享失效（issue #256）：配置变更时清掉该 server 的工具快照与
    /// 发现缓存。用法：`MemoryUserMcpStore::new().with_snapshots(snapshots.handle())`。
    #[must_use]
    pub fn with_snapshots(mut self, snapshots: MemoryMcpSnapshotHandle) -> Self {
        self.snapshots = Some(snapshots);
        self
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("用户级 MCP 存储锁未被毒化")
    }

    fn server_mut<'a>(
        inner: &'a mut Inner,
        user_id: &str,
        name: &str,
    ) -> Result<&'a mut UserMcpServer, McpStoreError> {
        inner
            .servers
            .get_mut(&(user_id.to_owned(), name.to_owned()))
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))
    }
}

#[async_trait]
impl UserMcpStore for MemoryUserMcpStore {
    async fn create_servers(
        &self,
        user_id: &str,
        drafts: Vec<UserMcpServerDraft>,
    ) -> Result<Vec<UserMcpServer>, McpStoreError> {
        if drafts.is_empty() {
            return Ok(Vec::new());
        }
        let mut inner = self.lock();

        let existing = inner
            .servers
            .keys()
            .filter(|(candidate, _)| candidate == user_id)
            .count();
        if existing.saturating_add(drafts.len()) > MAX_USER_SERVERS {
            return Err(McpStoreError::TooManyServers {
                limit: MAX_USER_SERVERS,
            });
        }

        // 先整批检查（含批次内重名），再写入。
        let mut seen = HashSet::with_capacity(drafts.len());
        for draft in &drafts {
            if !seen.insert(draft.name.as_str())
                || inner
                    .servers
                    .contains_key(&(user_id.to_owned(), draft.name.clone()))
            {
                return Err(McpStoreError::ServerExists(draft.name.clone()));
            }
        }

        let now = now_rfc3339();
        let mut created = Vec::with_capacity(drafts.len());
        for draft in drafts {
            let server = UserMcpServer {
                user_id: user_id.to_owned(),
                name: draft.name,
                transport: draft.transport,
                command: draft.command,
                args: draft.args,
                env_refs: draft.env_refs,
                url: draft.url,
                header_refs: draft.header_refs,
                enabled: draft.enabled,
                new_workspaces: draft.new_workspaces,
                placement: draft.placement,
                discovery_uses_secrets: draft.discovery_uses_secrets,
                description: draft.description,
                instruction: draft.instruction,
                tool_exposure_mode: draft.tool_exposure_mode,
                version: 1,
                tools: Vec::new(),
                tools_synced_at: None,
                provider_config: Value::Object(serde_json::Map::new()),
                created_at: now.clone(),
                updated_at: now.clone(),
            };
            inner
                .servers
                .insert((user_id.to_owned(), server.name.clone()), server.clone());
            created.push(server);
        }
        Ok(created)
    }

    async fn list_servers(&self, user_id: &str) -> Result<Vec<UserMcpServer>, McpStoreError> {
        let inner = self.lock();
        let mut servers: Vec<UserMcpServer> = inner
            .servers
            .values()
            .filter(|server| server.user_id == user_id)
            .cloned()
            .collect();
        servers.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(servers)
    }

    async fn list_inherited_servers(
        &self,
        user_id: &str,
    ) -> Result<Vec<UserMcpServer>, McpStoreError> {
        let mut servers: Vec<UserMcpServer> = self
            .list_servers(user_id)
            .await?
            .into_iter()
            .filter(|server| server.new_workspaces)
            .collect();
        servers.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(servers)
    }

    async fn get_server(&self, user_id: &str, name: &str) -> Result<UserMcpServer, McpStoreError> {
        let inner = self.lock();
        inner
            .servers
            .get(&(user_id.to_owned(), name.to_owned()))
            .cloned()
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))
    }

    async fn update_server(
        &self,
        user_id: &str,
        name: &str,
        draft: UserMcpServerDraft,
    ) -> Result<UserMcpServer, McpStoreError> {
        let mut inner = self.lock();
        let server = inner
            .servers
            .get(&(user_id.to_owned(), name.to_owned()))
            .cloned()
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))?;

        let invalidate = user_config_changed(&server, &draft);
        // 行版本口径与 0073 触发器一致：配置列（含 description/instruction/
        // 暴露形态/enabled/new_workspaces/placement/discovery_uses_secrets）变化都 +1。
        let config_changed = invalidate
            || server.enabled != draft.enabled
            || server.new_workspaces != draft.new_workspaces
            || server.discovery_uses_secrets != draft.discovery_uses_secrets
            || server.description != draft.description
            || server.instruction != draft.instruction
            || server.tool_exposure_mode != draft.tool_exposure_mode;
        let updated = UserMcpServer {
            user_id: user_id.to_owned(),
            // 名字来自路径，PUT 不接受改名。
            name: name.to_owned(),
            transport: draft.transport,
            command: draft.command,
            args: draft.args,
            env_refs: draft.env_refs,
            url: draft.url,
            header_refs: draft.header_refs,
            enabled: draft.enabled,
            new_workspaces: draft.new_workspaces,
            placement: draft.placement,
            discovery_uses_secrets: draft.discovery_uses_secrets,
            description: draft.description,
            instruction: draft.instruction,
            tool_exposure_mode: draft.tool_exposure_mode,
            version: server.version.saturating_add(u64::from(config_changed)),
            tools: if invalidate { Vec::new() } else { server.tools },
            tools_synced_at: if invalidate {
                None
            } else {
                server.tools_synced_at
            },
            // 换 transport/url 不清 OAuth：连接仍指向同一账号；transport 变了由
            // refresh-schemas 重新发现。token 的密文不动。
            provider_config: server.provider_config,
            created_at: server.created_at,
            updated_at: now_rfc3339(),
        };
        inner
            .servers
            .insert((user_id.to_owned(), name.to_owned()), updated.clone());
        // 配置变更后旧工具面立即失效（issue #256）；与工区级同一语义。
        if config_changed && let Some(snapshots) = &self.snapshots {
            snapshots.clear(&McpServerKey::user(user_id, name.to_owned()));
        }
        Ok(updated)
    }

    async fn delete_server(&self, user_id: &str, name: &str) -> Result<(), McpStoreError> {
        let mut inner = self.lock();
        inner
            .servers
            .remove(&(user_id.to_owned(), name.to_owned()))
            .map(|_| ())
            .ok_or_else(|| McpStoreError::ServerNotFound(name.to_owned()))
    }

    async fn set_enabled(
        &self,
        user_id: &str,
        name: &str,
        enabled: bool,
    ) -> Result<UserMcpServer, McpStoreError> {
        let mut inner = self.lock();
        let server = Self::server_mut(&mut inner, user_id, name)?;
        if server.enabled != enabled {
            server.enabled = enabled;
            server.version = server.version.saturating_add(1);
            server.updated_at = now_rfc3339();
        }
        Ok(server.clone())
    }

    async fn set_new_workspaces(
        &self,
        user_id: &str,
        name: &str,
        new_workspaces: bool,
    ) -> Result<UserMcpServer, McpStoreError> {
        let mut inner = self.lock();
        let server = Self::server_mut(&mut inner, user_id, name)?;
        if server.new_workspaces != new_workspaces {
            server.new_workspaces = new_workspaces;
            server.version = server.version.saturating_add(1);
            server.updated_at = now_rfc3339();
        }
        Ok(server.clone())
    }

    async fn set_binding(
        &self,
        user_id: &str,
        name: &str,
        binding: UserMcpBinding,
    ) -> Result<UserMcpServer, McpStoreError> {
        let mut inner = self.lock();
        let server = Self::server_mut(&mut inner, user_id, name)?;
        let mut changed = false;
        if let Some(env_refs) = binding.env_refs
            && server.env_refs != env_refs
        {
            server.env_refs = env_refs;
            changed = true;
        }
        if let Some(header_refs) = binding.header_refs
            && server.header_refs != header_refs
        {
            server.header_refs = header_refs;
            changed = true;
        }
        if changed {
            server.version = server.version.saturating_add(1);
            server.updated_at = now_rfc3339();
        }
        Ok(server.clone())
    }

    async fn set_tools(
        &self,
        user_id: &str,
        name: &str,
        tools: Vec<McpTool>,
        synced_at: &str,
    ) -> Result<UserMcpServer, McpStoreError> {
        let mut inner = self.lock();
        let server = Self::server_mut(&mut inner, user_id, name)?;
        server.tools = tools;
        server.tools_synced_at = Some(synced_at.to_owned());
        server.updated_at = now_rfc3339();
        Ok(server.clone())
    }

    async fn builtin_enabled(
        &self,
        user_id: &str,
    ) -> Result<BTreeMap<String, bool>, McpStoreError> {
        let inner = self.lock();
        Ok(inner
            .builtins
            .iter()
            .filter(|((candidate, _), _)| candidate == user_id)
            .map(|((_, name), enabled)| (name.clone(), *enabled))
            .collect())
    }

    async fn set_builtin_enabled(
        &self,
        user_id: &str,
        name: &str,
        enabled: bool,
    ) -> Result<(), McpStoreError> {
        let mut inner = self.lock();
        inner
            .builtins
            .insert((user_id.to_owned(), name.to_owned()), enabled);
        Ok(())
    }

    async fn set_provider_config(
        &self,
        user_id: &str,
        name: &str,
        provider_config: Value,
    ) -> Result<UserMcpServer, McpStoreError> {
        let mut inner = self.lock();
        let server = Self::server_mut(&mut inner, user_id, name)?;
        server.provider_config = provider_config;
        server.updated_at = now_rfc3339();
        Ok(server.clone())
    }

    async fn create_pending_oauth(&self, pending: PendingOAuthState) -> Result<(), McpStoreError> {
        let mut inner = self.lock();
        if inner.pending_oauth.contains_key(&pending.state) {
            return Err(McpStoreError::Unavailable(
                "OAuth state 冲突（几乎不可能：32 字节随机）".to_owned(),
            ));
        }
        inner
            .pending_oauth
            .insert(pending.state.clone(), (pending, None));
        Ok(())
    }

    async fn claim_pending_oauth(
        &self,
        state: &str,
    ) -> Result<Option<PendingOAuthState>, McpStoreError> {
        let mut inner = self.lock();
        let now = now_rfc3339();
        let Some((pending, consumed)) = inner.pending_oauth.get_mut(state) else {
            return Ok(None);
        };
        // 单次认领：过期 / 已消费都不再返回（与 PG 的 `consumed_at is null and
        // expires_at > now()` 同一判定，只是这里用同一格式的 RFC 3339 串比较）。
        if consumed.is_some() || pending.expires_at <= now {
            return Ok(None);
        }
        *consumed = Some(now);
        Ok(Some(pending.clone()))
    }

    async fn delete_pending_oauth(&self, state: &str) -> Result<(), McpStoreError> {
        self.lock().pending_oauth.remove(state);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{
        DiscoveryRecord, McpPlacement, McpServerKey, McpSnapshotStore as _, McpToolExposureMode,
        McpTransport, MemoryMcpSnapshotStore, SnapshotToolDraft,
    };

    fn draft(name: &str) -> UserMcpServerDraft {
        UserMcpServerDraft {
            name: name.to_owned(),
            transport: McpTransport::Stdio,
            command: Some("npx".to_owned()),
            args: Vec::new(),
            env_refs: Vec::new(),
            url: None,
            header_refs: Vec::new(),
            enabled: true,
            new_workspaces: false,
            placement: McpPlacement::Sandbox,
            discovery_uses_secrets: false,
            description: String::new(),
            instruction: String::new(),
            tool_exposure_mode: McpToolExposureMode::Summary,
        }
    }

    #[tokio::test]
    async fn create_is_atomic_and_names_are_per_user() {
        let store = MemoryUserMcpStore::new();
        let err = store
            .create_servers("alice", vec![draft("one"), draft("two"), draft("one")])
            .await
            .unwrap_err();
        assert!(matches!(err, McpStoreError::ServerExists(name) if name == "one"));
        assert!(store.list_servers("alice").await.unwrap().is_empty());

        // 同名可以存在于不同用户下。
        store
            .create_servers("bob", vec![draft("one")])
            .await
            .unwrap();
        store
            .create_servers("alice", vec![draft("one")])
            .await
            .unwrap();
        assert_eq!(store.list_servers("alice").await.unwrap().len(), 1);
        assert_eq!(store.list_servers("bob").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn inherited_only_when_new_workspaces_is_true() {
        let store = MemoryUserMcpStore::new();
        let mut inherits = draft("inherits");
        inherits.new_workspaces = true;
        store
            .create_servers("alice", vec![inherits, draft("private")])
            .await
            .unwrap();
        let inherited = store.list_inherited_servers("alice").await.unwrap();
        assert_eq!(inherited.len(), 1);
        assert_eq!(inherited[0].name, "inherits");

        let server = store
            .set_new_workspaces("alice", "private", true)
            .await
            .unwrap();
        assert!(server.new_workspaces);
        assert_eq!(
            store.list_inherited_servers("alice").await.unwrap().len(),
            2
        );
    }

    #[tokio::test]
    async fn config_change_clears_tools_but_enable_and_binding_do_not() {
        let store = MemoryUserMcpStore::new();
        store
            .create_servers("alice", vec![draft("github")])
            .await
            .unwrap();
        let tool = McpTool {
            name: "read_csv".to_owned(),
            description: None,
            input_schema: serde_json::json!({ "type": "object" }),
        };
        store
            .set_tools("alice", "github", vec![tool], "2026-11-27T00:00:00.000Z")
            .await
            .unwrap();

        let server = store.set_enabled("alice", "github", false).await.unwrap();
        assert_eq!(server.tools.len(), 1);

        let server = store
            .set_binding(
                "alice",
                "github",
                UserMcpBinding {
                    env_refs: Some(vec!["GH_TOKEN".to_owned()]),
                    header_refs: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(server.env_refs, vec!["GH_TOKEN".to_owned()]);
        assert_eq!(server.tools.len(), 1, "只换引用不清工具缓存");

        let mut changed = draft("github");
        changed.command = Some("uvx".to_owned());
        let server = store
            .update_server("alice", "github", changed)
            .await
            .unwrap();
        assert!(server.tools.is_empty());
        assert!(server.tools_synced_at.is_none());
    }

    #[tokio::test]
    async fn placement_bumps_version_and_clears_tools_but_discovery_flag_does_not() {
        let store = MemoryUserMcpStore::new();
        let tool = McpTool {
            name: "read_csv".to_owned(),
            description: None,
            input_schema: serde_json::json!({ "type": "object" }),
        };
        let mut http = draft("github");
        http.transport = McpTransport::Http;
        http.command = None;
        http.url = Some("https://example.com/mcp".to_owned());
        http.placement = McpPlacement::Host;
        let created = store.create_servers("alice", vec![http]).await.unwrap();
        assert_eq!(created[0].placement, McpPlacement::Host);
        assert_eq!(created[0].version, 1);

        store
            .set_tools(
                "alice",
                "github",
                vec![tool.clone()],
                "2026-11-30T00:00:00.000Z",
            )
            .await
            .unwrap();

        // 换执行位置 = 换能力：版本 +1，工具缓存失效。
        let mut moved = draft("github");
        moved.transport = McpTransport::Http;
        moved.command = None;
        moved.url = Some("https://example.com/mcp".to_owned());
        moved.placement = McpPlacement::Sandbox;
        let updated = store.update_server("alice", "github", moved).await.unwrap();
        assert_eq!(updated.version, 2);
        assert!(updated.tools.is_empty(), "换执行位置要清工具缓存");

        store
            .set_tools(
                "alice",
                "github",
                vec![tool.clone()],
                "2026-11-30T00:00:00.000Z",
            )
            .await
            .unwrap();

        // 只改探测是否带密钥：版本 +1，工具缓存保留。
        let mut probe = draft("github");
        probe.transport = McpTransport::Http;
        probe.command = None;
        probe.url = Some("https://example.com/mcp".to_owned());
        probe.placement = McpPlacement::Sandbox;
        probe.discovery_uses_secrets = true;
        let updated = store.update_server("alice", "github", probe).await.unwrap();
        assert_eq!(updated.version, 3);
        assert_eq!(updated.tools.len(), 1, "只改探测行为不清工具缓存");
    }

    /// Lead addendum（issue #256）：用户级行的配置变更同样要清工具快照 + 发现缓存。
    #[tokio::test]
    async fn config_change_clears_user_snapshot_and_discovery_cache() {
        let snapshots = MemoryMcpSnapshotStore::new();
        let store = MemoryUserMcpStore::new().with_snapshots(snapshots.handle());
        let mut http = draft("github");
        http.transport = McpTransport::Http;
        http.command = None;
        http.url = Some("https://example.com/mcp".to_owned());
        http.placement = McpPlacement::Host;
        store.create_servers("alice", vec![http]).await.unwrap();
        let key = McpServerKey::user("alice", "github");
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

        let mut moved = draft("github");
        moved.transport = McpTransport::Http;
        moved.command = None;
        moved.url = Some("https://example.com/mcp".to_owned());
        moved.placement = McpPlacement::Sandbox;
        let updated = store.update_server("alice", "github", moved).await.unwrap();
        assert_eq!(updated.version, 2);
        assert!(!snapshots.snapshot(&key).await.unwrap().is_synced());
        assert_eq!(snapshots.discovery(&key).await.unwrap(), None);
    }

    #[tokio::test]
    async fn builtin_toggle_is_idempotent() {
        let store = MemoryUserMcpStore::new();
        store
            .set_builtin_enabled("alice", "browser", false)
            .await
            .unwrap();
        store
            .set_builtin_enabled("alice", "browser", false)
            .await
            .unwrap();
        assert_eq!(
            store.builtin_enabled("alice").await.unwrap().get("browser"),
            Some(&false)
        );
        store
            .set_builtin_enabled("alice", "browser", true)
            .await
            .unwrap();
        assert_eq!(
            store.builtin_enabled("alice").await.unwrap().get("browser"),
            Some(&true)
        );
    }
}
