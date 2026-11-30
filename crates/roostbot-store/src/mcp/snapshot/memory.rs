//! 内存实现：契约测试与无数据库开发用。
//!
//! 与 Postgres 实现语义一致：
//! - 快照整批替换（先清后写）；
//! - 折叠后同名收敛成一条、空折叠名丢弃；
//! - 改绑定设置会重算每条快照行的物化 `binding`。
//!
//! 差异：内存实现没有 `mcp_servers` 表可查，**不校验 server 是否存在**——调用方
//! 先 `get_server` 再进来（API 层就是这么做的）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;

use super::super::McpStoreError;
use super::super::binding::BindingSettings;
use super::super::now_rfc3339;
use super::{
    DiscoveryRecord, DiscoverySnapshot, DiscoveryStatus, McpServerKey, McpSnapshotStore,
    SnapshotTool, SnapshotToolDraft, ToolSnapshot, materialized_binding, normalize_drafts,
};

#[derive(Debug, Default)]
pub struct MemoryMcpSnapshotStore {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Debug, Default)]
struct Inner {
    snapshots: HashMap<McpServerKey, ToolSnapshot>,
    settings: HashMap<McpServerKey, BindingSettings>,
    /// 每个 server 一条发现缓存（与 Postgres 的 `mcp_discovery_snapshots` 同语义）。
    discoveries: HashMap<McpServerKey, DiscoverySnapshot>,
}

/// 配置写入方与快照存储之间的共享句柄：配置变更时清掉某个 server 的工具快照 +
/// 发现缓存（issue #256）。
///
/// 只暴露"失效"这一件事，配置写入方（[`super::super::MemoryMcpStore`] /
/// [`super::super::MemoryUserMcpStore`]）拿不到快照内容，也不会把两套锁的顺序写反。
#[derive(Debug, Clone, Default)]
pub struct MemoryMcpSnapshotHandle {
    inner: Arc<Mutex<Inner>>,
}

impl MemoryMcpSnapshotHandle {
    /// 配置变更：工具行与发现缓存一起清（Postgres 里是同一个事务，这里是同一把锁）。
    pub fn clear(&self, key: &McpServerKey) {
        let mut inner = self.lock();
        inner.snapshots.remove(key);
        inner.discoveries.remove(key);
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("MCP 快照存储锁未被毒化")
    }
}

impl MemoryMcpSnapshotStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 共享句柄：交给配置写入方，让 `update_server` 在配置变更时失效快照 + 发现缓存。
    #[must_use]
    pub fn handle(&self) -> MemoryMcpSnapshotHandle {
        MemoryMcpSnapshotHandle {
            inner: Arc::clone(&self.inner),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("MCP 快照存储锁未被毒化")
    }
}

impl Inner {
    fn materialize(&mut self, key: &McpServerKey) {
        let settings = self.settings.get(key).cloned().unwrap_or_default();
        if let Some(snapshot) = self.snapshots.get_mut(key) {
            for tool in &mut snapshot.tools {
                tool.binding = materialized_binding(&tool.name, &settings);
            }
        }
    }
}

#[async_trait]
impl McpSnapshotStore for MemoryMcpSnapshotStore {
    async fn replace_snapshot(
        &self,
        key: &McpServerKey,
        tools: Vec<SnapshotToolDraft>,
        synced_at: &str,
    ) -> Result<ToolSnapshot, McpStoreError> {
        let mut inner = self.lock();
        let settings = inner.settings.get(key).cloned().unwrap_or_default();
        let tools: Vec<SnapshotTool> = normalize_drafts(tools)
            .into_iter()
            .map(|(folded_name, draft)| SnapshotTool {
                binding: materialized_binding(&draft.name, &settings),
                read_only: draft.read_only,
                folded_name,
                name: draft.name,
                description: draft.description,
                schema: draft.schema,
            })
            .collect();
        let snapshot = ToolSnapshot {
            tools,
            synced_at: Some(synced_at.to_owned()),
        };
        inner.snapshots.insert(key.clone(), snapshot.clone());
        Ok(snapshot)
    }

    async fn snapshot(&self, key: &McpServerKey) -> Result<ToolSnapshot, McpStoreError> {
        Ok(self.lock().snapshots.get(key).cloned().unwrap_or_default())
    }

    async fn discovery(
        &self,
        key: &McpServerKey,
    ) -> Result<Option<DiscoverySnapshot>, McpStoreError> {
        Ok(self.lock().discoveries.get(key).cloned())
    }

    async fn record_discovery(
        &self,
        key: &McpServerKey,
        record: DiscoveryRecord,
    ) -> Result<DiscoverySnapshot, McpStoreError> {
        let mut inner = self.lock();
        // 一次发现只有一个时间戳：工具行的 `synced_at` 与缓存行的 `discovered_at`
        // 必须相等（Postgres 里由同一事务的 now() 保证）。
        let discovered_at = now_rfc3339();
        let snapshot = match record {
            DiscoveryRecord::Ok {
                fingerprint,
                server_name,
                server_version,
                tools,
            } => {
                let settings = inner.settings.get(key).cloned().unwrap_or_default();
                let tools: Vec<SnapshotTool> = normalize_drafts(tools)
                    .into_iter()
                    .map(|(folded_name, draft)| SnapshotTool {
                        binding: materialized_binding(&draft.name, &settings),
                        read_only: draft.read_only,
                        folded_name,
                        name: draft.name,
                        description: draft.description,
                        schema: draft.schema,
                    })
                    .collect();
                let tool_count = u32::try_from(tools.len()).unwrap_or(u32::MAX);
                inner.snapshots.insert(
                    key.clone(),
                    ToolSnapshot {
                        tools,
                        synced_at: Some(discovered_at.clone()),
                    },
                );
                DiscoverySnapshot {
                    fingerprint,
                    status: DiscoveryStatus::Ok,
                    error_kind: None,
                    error_message: String::new(),
                    server_name,
                    server_version,
                    tool_count,
                    discovered_at,
                }
            }
            DiscoveryRecord::Error {
                fingerprint,
                kind,
                message,
            } => {
                // 失败不暴露上一轮的半套工具：工具行整批清掉，只留错误。
                inner.snapshots.remove(key);
                DiscoverySnapshot {
                    fingerprint,
                    status: DiscoveryStatus::Error,
                    error_kind: Some(kind),
                    error_message: message,
                    server_name: String::new(),
                    server_version: String::new(),
                    tool_count: 0,
                    discovered_at,
                }
            }
        };
        inner.discoveries.insert(key.clone(), snapshot.clone());
        Ok(snapshot)
    }

    async fn binding_settings(&self, key: &McpServerKey) -> Result<BindingSettings, McpStoreError> {
        Ok(self.lock().settings.get(key).cloned().unwrap_or_default())
    }

    async fn set_binding_settings(
        &self,
        key: &McpServerKey,
        settings: BindingSettings,
    ) -> Result<BindingSettings, McpStoreError> {
        let mut inner = self.lock();
        inner.settings.insert(key.clone(), settings.clone());
        inner.materialize(key);
        Ok(settings)
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::binding::{BindingPreset, ToolBinding};
    use super::*;
    use crate::mcp::{DiscoveryErrorKind, DiscoveryRecord, DiscoveryStatus};
    use roostbot_core::WorkspaceId;

    fn key() -> McpServerKey {
        McpServerKey::workspace(WorkspaceId::now(), "github")
    }

    fn tool(name: &str) -> SnapshotToolDraft {
        SnapshotToolDraft::new(name, "desc", serde_json::json!({"type": "object"}))
    }

    fn store() -> MemoryMcpSnapshotStore {
        MemoryMcpSnapshotStore::new()
    }

    #[tokio::test]
    async fn snapshot_round_trips_and_defaults_to_never_synced() {
        let store = store();
        let key = key();
        assert_eq!(store.snapshot(&key).await.unwrap(), ToolSnapshot::default());

        store
            .replace_snapshot(
                &key,
                vec![tool("read_file"), tool("Write-File")],
                "2026-11-27T00:00:00.000Z",
            )
            .await
            .unwrap();
        let snapshot = store.snapshot(&key).await.unwrap();
        assert!(snapshot.is_synced());
        assert_eq!(snapshot.tools.len(), 2);
        assert_eq!(snapshot.tools[0].folded_name, "read_file");
        assert_eq!(snapshot.tools[0].binding, ToolBinding::Ptc);
        assert_eq!(
            snapshot.synced_at.as_deref(),
            Some("2026-11-27T00:00:00.000Z")
        );
    }

    #[tokio::test]
    async fn folded_duplicates_collapse_to_one_row() {
        let store = store();
        let key = key();
        let snapshot = store
            .replace_snapshot(
                &key,
                vec![
                    tool("Get-Stock-Data"),
                    tool("get-stock-data"),
                    tool("GET-STOCK-DATA"),
                ],
                "2026-11-27T00:00:00.000Z",
            )
            .await
            .unwrap();
        assert_eq!(snapshot.tools.len(), 1);
        // 输入顺序后到的赢（与 override 旧行取舍一致）。
        assert_eq!(snapshot.tools[0].name, "GET-STOCK-DATA");
    }

    #[tokio::test]
    async fn empty_folding_names_are_dropped() {
        let store = store();
        let key = key();
        let snapshot = store
            .replace_snapshot(&key, vec![tool("   "), tool("read")], "t")
            .await
            .unwrap();
        assert_eq!(snapshot.tools.len(), 1);
        assert_eq!(snapshot.tools[0].name, "read");
    }

    #[tokio::test]
    async fn binding_settings_rematerialize_snapshot_rows() {
        let store = store();
        let key = key();
        store
            .replace_snapshot(
                &key,
                vec![tool("read_file"), tool("write_file")],
                "2026-11-27T00:00:00.000Z",
            )
            .await
            .unwrap();

        let mut settings = BindingSettings::new();
        settings.set_override("READ_FILE", ToolBinding::Direct);
        settings.preset = Some(BindingPreset::PtcOnly);
        store
            .set_binding_settings(&key, settings.clone())
            .await
            .unwrap();

        assert_eq!(store.binding_settings(&key).await.unwrap(), settings);
        let snapshot = store.snapshot(&key).await.unwrap();
        // preset=ptc_only 让没有 override 的 write_file 留在 ptc，override 仍在 direct。
        let read = snapshot
            .tools
            .iter()
            .find(|t| t.name == "read_file")
            .unwrap();
        let write = snapshot
            .tools
            .iter()
            .find(|t| t.name == "write_file")
            .unwrap();
        assert_eq!(read.binding, ToolBinding::Direct);
        assert_eq!(write.binding, ToolBinding::Ptc);
    }

    // ------------------------------------------------------------ P3：发现缓存

    #[tokio::test]
    async fn discovery_is_none_before_first_record() {
        let store = store();
        let key = key();
        assert_eq!(store.discovery(&key).await.unwrap(), None);
        assert!(
            !store.snapshot(&key).await.unwrap().is_synced(),
            "没有发现缓存时快照仍是未同步"
        );
    }

    #[tokio::test]
    async fn record_discovery_ok_writes_tools_with_read_only_and_cache_row() {
        let store = store();
        let key = key();
        let snapshot = store
            .record_discovery(
                &key,
                DiscoveryRecord::Ok {
                    fingerprint: "sha256:abc".to_owned(),
                    server_name: "github-mcp".to_owned(),
                    server_version: "1.2.3".to_owned(),
                    tools: vec![tool("read_file").with_read_only(true), tool("write_file")],
                },
            )
            .await
            .unwrap();
        assert_eq!(snapshot.status, DiscoveryStatus::Ok);
        assert_eq!(snapshot.fingerprint, "sha256:abc");
        assert_eq!(snapshot.server_name, "github-mcp");
        assert_eq!(snapshot.server_version, "1.2.3");
        assert_eq!(snapshot.tool_count, 2);
        assert!(snapshot.error_kind.is_none());
        assert!(snapshot.error_message.is_empty());
        assert!(!snapshot.discovered_at.is_empty());

        let tools = store.snapshot(&key).await.unwrap();
        assert_eq!(
            tools.synced_at.as_deref(),
            Some(snapshot.discovered_at.as_str()),
            "工具行与缓存行共享同一个发现时间"
        );
        let read = tools.tools.iter().find(|t| t.name == "read_file").unwrap();
        let write = tools.tools.iter().find(|t| t.name == "write_file").unwrap();
        assert!(read.read_only);
        assert!(!write.read_only, "没有 readOnlyHint 的工具默认不是只读");
        assert_eq!(read.binding, ToolBinding::Ptc);
        assert_eq!(store.discovery(&key).await.unwrap(), Some(snapshot));
    }

    #[tokio::test]
    async fn record_discovery_error_clears_previous_tools_and_records_kind() {
        let store = store();
        let key = key();
        store
            .record_discovery(
                &key,
                DiscoveryRecord::Ok {
                    fingerprint: "sha256:ok".to_owned(),
                    server_name: "github-mcp".to_owned(),
                    server_version: "1.2.3".to_owned(),
                    tools: vec![tool("read_file")],
                },
            )
            .await
            .unwrap();
        assert!(store.snapshot(&key).await.unwrap().is_synced());

        let snapshot = store
            .record_discovery(
                &key,
                DiscoveryRecord::Error {
                    fingerprint: "sha256:def".to_owned(),
                    kind: DiscoveryErrorKind::MissingDependency,
                    message: "npx: command not found".to_owned(),
                },
            )
            .await
            .unwrap();
        assert_eq!(snapshot.status, DiscoveryStatus::Error);
        assert_eq!(
            snapshot.error_kind,
            Some(DiscoveryErrorKind::MissingDependency)
        );
        assert_eq!(snapshot.error_message, "npx: command not found");
        assert_eq!(snapshot.fingerprint, "sha256:def");
        assert_eq!(snapshot.tool_count, 0);
        assert!(
            snapshot.server_name.is_empty() && snapshot.server_version.is_empty(),
            "失败时没有握手元信息，不能留着上一轮的值"
        );

        let tools = store.snapshot(&key).await.unwrap();
        assert!(tools.tools.is_empty(), "失败必须清掉上一轮工具");
        assert!(!tools.is_synced());
    }
}
