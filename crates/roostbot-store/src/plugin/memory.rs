//! 插件存储的内存实现：契约测试与无数据库模式。
//!
//! 语义与 Postgres 实现逐条对齐：
//! - 同名插件 → [`PluginStoreError::Exists`]；超过上限 → `TooManyPlugins`；
//! - `update_plugin` 保留 `enabled` / `installed_at` / components；
//! - 页面插件 PATCH 是 upsert：省略的字段保持原值；
//! - 内容台状态**每用户一行**，`content_desk_state` 重复调用不改 `updated_at`。

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::plugin::{
    ContentDeskState, MAX_PLUGINS_PER_USER, NewPlugin, NewPluginSubagent, PagePlugin,
    PagePluginPatch, Plugin, PluginComponent, PluginStore, PluginStoreError, PluginSubagent,
};

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

#[derive(Debug, Default)]
struct Data {
    /// user_id → 插件名 → 插件。
    plugins: BTreeMap<String, BTreeMap<String, Plugin>>,
    /// user_id → plugin_id → 页面插件。
    page_plugins: BTreeMap<String, BTreeMap<String, PagePlugin>>,
    /// user_id → 内容台状态（单行）。
    content_desk: BTreeMap<String, ContentDeskState>,
    /// user_id → subagent 小写名 → 行。
    subagents: BTreeMap<String, BTreeMap<String, PluginSubagent>>,
}

#[derive(Debug, Default)]
pub struct MemoryPluginStore {
    data: Mutex<Data>,
}

impl MemoryPluginStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Data> {
        self.data.lock().expect("插件存储锁未被毒化")
    }
}

fn from_new(id: Uuid, new: NewPlugin, timestamp: &str) -> Plugin {
    Plugin {
        id,
        user_id: new.user_id,
        workspace_id: new.workspace_id,
        name: new.manifest.name.clone(),
        version: new.manifest.version.clone(),
        description: new.manifest.description.clone(),
        manifest: new.manifest,
        mcp_document: new.mcp_document,
        readme: new.readme,
        components: new.components,
        source_ref: new.source_ref,
        content_hash: new.content_hash,
        package_manifest: new.package_manifest,
        provisioning: new.provisioning,
        enabled: new.enabled,
        installed_at: timestamp.to_owned(),
        updated_at: timestamp.to_owned(),
    }
}

/// 换安装事实：名字不可改，`enabled` / `installed_at` / components 保留。
///
/// `provisioning` 也保留：报告里自带 `content_hash`，旧报告能自己说明"它属于
/// 哪一版"；清空它反而会让 `GET` 在重装失败后永远声称"从没落地过"。包树清单
/// 则跟着新包走——它描述的就是"当前这一版包含哪些文件"。
fn apply_facts(plugin: &mut Plugin, new: NewPlugin) {
    plugin.version.clone_from(&new.manifest.version);
    plugin.description.clone_from(&new.manifest.description);
    plugin.manifest = new.manifest;
    plugin.mcp_document = new.mcp_document;
    plugin.readme = new.readme;
    plugin.source_ref = new.source_ref;
    plugin.content_hash = new.content_hash;
    plugin.package_manifest = new.package_manifest;
    plugin.updated_at = now();
}

#[async_trait]
impl PluginStore for MemoryPluginStore {
    async fn list_plugins(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<Plugin>, PluginStoreError> {
        let data = self.lock();
        let mut found: Vec<Plugin> = data
            .plugins
            .get(user_id)
            .map(|plugins| plugins.values().cloned().collect())
            .unwrap_or_default();
        // 与 PG 的 `order by installed_at desc, name asc` 一致。
        found.sort_by(|left, right| {
            right
                .installed_at
                .cmp(&left.installed_at)
                .then_with(|| left.name.cmp(&right.name))
        });
        found.truncate(limit);
        Ok(found)
    }

    async fn get_plugin(
        &self,
        user_id: &str,
        name: &str,
    ) -> Result<Option<Plugin>, PluginStoreError> {
        Ok(self
            .lock()
            .plugins
            .get(user_id)
            .and_then(|plugins| plugins.get(name))
            .cloned())
    }

    async fn create_plugin(&self, plugin: NewPlugin) -> Result<Plugin, PluginStoreError> {
        let mut data = self.lock();
        let plugins = data.plugins.entry(plugin.user_id.clone()).or_default();
        if plugins.contains_key(&plugin.manifest.name) {
            return Err(PluginStoreError::Exists(plugin.manifest.name));
        }
        if plugins.len() >= MAX_PLUGINS_PER_USER {
            return Err(PluginStoreError::TooManyPlugins {
                limit: MAX_PLUGINS_PER_USER,
            });
        }
        let timestamp = now();
        let stored = from_new(Uuid::now_v7(), plugin, &timestamp);
        plugins.insert(stored.name.clone(), stored.clone());
        Ok(stored)
    }

    async fn update_plugin(
        &self,
        user_id: &str,
        name: &str,
        plugin: NewPlugin,
    ) -> Result<Plugin, PluginStoreError> {
        let mut data = self.lock();
        let stored = data
            .plugins
            .get_mut(user_id)
            .and_then(|plugins| plugins.get_mut(name))
            .ok_or_else(|| PluginStoreError::NotFound(name.to_owned()))?;
        apply_facts(stored, plugin);
        Ok(stored.clone())
    }

    async fn set_components(
        &self,
        user_id: &str,
        name: &str,
        components: Vec<PluginComponent>,
    ) -> Result<Plugin, PluginStoreError> {
        let mut data = self.lock();
        let stored = data
            .plugins
            .get_mut(user_id)
            .and_then(|plugins| plugins.get_mut(name))
            .ok_or_else(|| PluginStoreError::NotFound(name.to_owned()))?;
        stored.components = components;
        stored.updated_at = now();
        Ok(stored.clone())
    }

    async fn set_plugin_enabled(
        &self,
        user_id: &str,
        name: &str,
        enabled: bool,
    ) -> Result<Plugin, PluginStoreError> {
        let mut data = self.lock();
        let stored = data
            .plugins
            .get_mut(user_id)
            .and_then(|plugins| plugins.get_mut(name))
            .ok_or_else(|| PluginStoreError::NotFound(name.to_owned()))?;
        stored.enabled = enabled;
        stored.updated_at = now();
        Ok(stored.clone())
    }

    async fn set_plugin_provisioning(
        &self,
        user_id: &str,
        name: &str,
        report: Value,
    ) -> Result<Plugin, PluginStoreError> {
        let mut data = self.lock();
        let stored = data
            .plugins
            .get_mut(user_id)
            .and_then(|plugins| plugins.get_mut(name))
            .ok_or_else(|| PluginStoreError::NotFound(name.to_owned()))?;
        // 与 PG 对齐：只换报告，不动安装事实，也不推进 `updated_at`。
        stored.provisioning = Some(report);
        Ok(stored.clone())
    }

    async fn delete_plugin(&self, user_id: &str, name: &str) -> Result<bool, PluginStoreError> {
        let mut data = self.lock();
        Ok(data
            .plugins
            .get_mut(user_id)
            .and_then(|plugins| plugins.remove(name))
            .is_some())
    }

    async fn create_plugin_subagent(
        &self,
        subagent: NewPluginSubagent,
    ) -> Result<PluginSubagent, PluginStoreError> {
        let mut data = self.lock();
        let rows = data.subagents.entry(subagent.user_id.clone()).or_default();
        let key = subagent.name.to_lowercase();
        if rows.contains_key(&key) {
            return Err(PluginStoreError::Exists(subagent.name));
        }
        let timestamp = now();
        let row = PluginSubagent {
            id: Uuid::now_v7(),
            name: subagent.name,
            display_name: subagent.display_name,
            description: subagent.description,
            instructions: subagent.instructions,
            enabled: true,
            source_plugin: subagent.source_plugin,
            created_at: timestamp.clone(),
            updated_at: timestamp,
        };
        rows.insert(key, row.clone());
        Ok(row)
    }

    async fn list_plugin_subagents(
        &self,
        user_id: &str,
        source_plugin: &str,
    ) -> Result<Vec<PluginSubagent>, PluginStoreError> {
        let data = self.lock();
        let mut found: Vec<PluginSubagent> = data
            .subagents
            .get(user_id)
            .map(|rows| {
                rows.values()
                    .filter(|row| row.source_plugin == source_plugin)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        found.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(found)
    }

    async fn delete_plugin_subagents(
        &self,
        user_id: &str,
        source_plugin: &str,
    ) -> Result<Vec<String>, PluginStoreError> {
        let mut data = self.lock();
        let Some(rows) = data.subagents.get_mut(user_id) else {
            return Ok(Vec::new());
        };
        let doomed: Vec<String> = rows
            .iter()
            .filter(|(_, row)| row.source_plugin == source_plugin)
            .map(|(key, _)| key.clone())
            .collect();
        let mut removed = Vec::with_capacity(doomed.len());
        for key in doomed {
            if let Some(row) = rows.remove(&key) {
                removed.push(row.name);
            }
        }
        removed.sort();
        Ok(removed)
    }

    async fn set_plugin_subagents_enabled(
        &self,
        user_id: &str,
        source_plugin: &str,
        enabled: bool,
    ) -> Result<u64, PluginStoreError> {
        let mut data = self.lock();
        let Some(rows) = data.subagents.get_mut(user_id) else {
            return Ok(0);
        };
        let timestamp = now();
        let mut affected = 0u64;
        for row in rows.values_mut() {
            if row.source_plugin == source_plugin {
                row.enabled = enabled;
                row.updated_at.clone_from(&timestamp);
                affected += 1;
            }
        }
        Ok(affected)
    }

    async fn list_page_plugins(&self, user_id: &str) -> Result<Vec<PagePlugin>, PluginStoreError> {
        let data = self.lock();
        Ok(data
            .page_plugins
            .get(user_id)
            .map(|plugins| plugins.values().cloned().collect())
            .unwrap_or_default())
    }

    async fn upsert_page_plugin(
        &self,
        user_id: &str,
        plugin_id: &str,
        patch: PagePluginPatch,
    ) -> Result<PagePlugin, PluginStoreError> {
        let mut data = self.lock();
        let plugins = data.page_plugins.entry(user_id.to_owned()).or_default();
        let timestamp = now();
        if let Some(page) = plugins.get_mut(plugin_id) {
            if let Some(enabled) = patch.enabled {
                page.enabled = enabled;
            }
            if let Some(config) = patch.config {
                page.config = config;
            }
            page.updated_at = timestamp;
            return Ok(page.clone());
        }
        let page = PagePlugin {
            plugin_id: plugin_id.to_owned(),
            enabled: patch.enabled.unwrap_or(false),
            config: patch.config.unwrap_or_else(|| json!({})),
            created_at: timestamp.clone(),
            updated_at: timestamp,
        };
        plugins.insert(plugin_id.to_owned(), page.clone());
        Ok(page)
    }

    async fn content_desk_state(
        &self,
        user_id: &str,
    ) -> Result<ContentDeskState, PluginStoreError> {
        let mut data = self.lock();
        if let Some(state) = data.content_desk.get(user_id) {
            return Ok(state.clone());
        }
        let timestamp = now();
        let state = ContentDeskState {
            payload: json!({}),
            created_at: timestamp.clone(),
            updated_at: timestamp,
        };
        data.content_desk.insert(user_id.to_owned(), state.clone());
        Ok(state)
    }

    async fn put_content_desk_state(
        &self,
        user_id: &str,
        payload: Value,
    ) -> Result<ContentDeskState, PluginStoreError> {
        let mut data = self.lock();
        let timestamp = now();
        let created_at = data
            .content_desk
            .get(user_id)
            .map_or_else(|| timestamp.clone(), |state| state.created_at.clone());
        let state = ContentDeskState {
            payload,
            created_at,
            updated_at: timestamp,
        };
        data.content_desk.insert(user_id.to_owned(), state.clone());
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::{ComponentKind, PluginManifest, PluginPackageFile};

    fn manifest(name: &str, version: &str) -> PluginManifest {
        PluginManifest::parse(&json!({
            "name": name,
            "version": version,
            "description": "测试插件"
        }))
        .expect("合法清单")
    }

    fn new_plugin(name: &str, version: &str) -> NewPlugin {
        NewPlugin {
            user_id: "user-alice".to_owned(),
            workspace_id: None,
            manifest: manifest(name, version),
            mcp_document: None,
            readme: None,
            components: Vec::new(),
            source_ref: Some(format!("{name}.zip")),
            content_hash: format!("sha256:test-{version}"),
            package_manifest: Vec::new(),
            provisioning: None,
            enabled: true,
        }
    }

    /// 0096 的两列：装的时候写入；更新时**清单**跟着新包走，**报告**保留。
    #[tokio::test]
    async fn package_manifest_and_provisioning_round_trip() {
        let store = MemoryPluginStore::new();
        let files = vec![PluginPackageFile {
            path: "servers/news/server.py".to_owned(),
            size: 12,
            sha256: "0".repeat(64),
        }];
        let mut first = new_plugin("news", "1.0.0");
        first.package_manifest = files.clone();
        let created = store.create_plugin(first).await.expect("安装");
        assert_eq!(created.package_manifest, files);
        assert!(created.provisioning.is_none(), "新装时还没有落地报告");

        let report = json!({"status": "ok", "content_hash": "sha256:test-1.0.0"});
        let with_report = store
            .set_plugin_provisioning("user-alice", "news", report.clone())
            .await
            .expect("写报告");
        assert_eq!(with_report.provisioning, Some(report.clone()));
        assert_eq!(
            with_report.updated_at, created.updated_at,
            "写报告不是安装事实，不该推 updated_at"
        );

        let mut second = new_plugin("news", "2.0.0");
        second.package_manifest = Vec::new();
        let updated = store
            .update_plugin("user-alice", "news", second)
            .await
            .expect("更新");
        assert!(updated.package_manifest.is_empty(), "清单跟着新包走");
        assert_eq!(
            updated.provisioning,
            Some(report),
            "旧报告自带 content_hash，比清空更诚实"
        );

        let missing = store
            .set_plugin_provisioning("user-alice", "absent", json!({}))
            .await;
        assert!(matches!(missing, Err(PluginStoreError::NotFound(_))));
    }

    #[tokio::test]
    async fn duplicate_name_is_conflict_and_update_keeps_enabled() {
        let store = MemoryPluginStore::new();
        let created = store
            .create_plugin(new_plugin("market-brief", "1.0.0"))
            .await
            .expect("安装");
        assert!(created.enabled);

        let duplicate = store
            .create_plugin(new_plugin("market-brief", "1.0.1"))
            .await;
        assert!(matches!(duplicate, Err(PluginStoreError::Exists(_))));

        // 停用后换包：enabled / installed_at / components 必须保留。
        store
            .set_plugin_enabled("user-alice", "market-brief", false)
            .await
            .expect("停用");
        let updated = store
            .update_plugin(
                "user-alice",
                "market-brief",
                new_plugin("market-brief", "2.0.0"),
            )
            .await
            .expect("更新");
        assert_eq!(updated.version, "2.0.0");
        assert!(!updated.enabled);
        assert_eq!(updated.installed_at, created.installed_at);

        let components = vec![PluginComponent::new(
            ComponentKind::Skill,
            "review",
            "created",
        )];
        let with_components = store
            .set_components("user-alice", "market-brief", components.clone())
            .await
            .expect("写组件");
        assert_eq!(with_components.components, components);
    }

    #[tokio::test]
    async fn list_filters_by_user_and_removes_on_delete() {
        let store = MemoryPluginStore::new();
        store
            .create_plugin(new_plugin("one", "1.0.0"))
            .await
            .unwrap();
        let mut other = new_plugin("two", "1.0.0");
        other.user_id = "user-bob".to_owned();
        store.create_plugin(other).await.unwrap();

        let alice = store.list_plugins("user-alice", 10).await.unwrap();
        assert_eq!(alice.len(), 1);
        assert_eq!(alice[0].name, "one");

        assert!(store.delete_plugin("user-alice", "one").await.unwrap());
        assert!(!store.delete_plugin("user-alice", "one").await.unwrap());
        assert!(
            store
                .list_plugins("user-alice", 10)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn page_plugin_patch_merges_and_content_desk_is_idempotent() {
        let store = MemoryPluginStore::new();
        let created = store
            .upsert_page_plugin(
                "user-alice",
                "content-desk",
                PagePluginPatch {
                    enabled: Some(true),
                    config: None,
                },
            )
            .await
            .unwrap();
        assert!(created.enabled);
        assert_eq!(created.config, json!({}));

        let patched = store
            .upsert_page_plugin(
                "user-alice",
                "content-desk",
                PagePluginPatch {
                    enabled: None,
                    config: Some(json!({"layout": "wide"})),
                },
            )
            .await
            .unwrap();
        assert!(patched.enabled, "省略 enabled 不应改动它");
        assert_eq!(patched.config, json!({"layout": "wide"}));

        let first = store.content_desk_state("user-alice").await.unwrap();
        let second = store.content_desk_state("user-alice").await.unwrap();
        assert_eq!(first, second, "重复读取必须幂等");
        assert_eq!(first.payload, json!({}));

        let written = store
            .put_content_desk_state("user-alice", json!({"draft": "x"}))
            .await
            .unwrap();
        assert_eq!(written.payload, json!({"draft": "x"}));
        assert_eq!(written.created_at, first.created_at);
    }
}
