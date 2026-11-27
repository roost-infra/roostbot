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
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;

use super::super::McpStoreError;
use super::super::binding::BindingSettings;
use super::{
    McpServerKey, McpSnapshotStore, SnapshotTool, SnapshotToolDraft, ToolSnapshot,
    materialized_binding, normalize_drafts,
};

#[derive(Debug, Default)]
pub struct MemoryMcpSnapshotStore {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    snapshots: HashMap<McpServerKey, ToolSnapshot>,
    settings: HashMap<McpServerKey, BindingSettings>,
}

impl MemoryMcpSnapshotStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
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
}
