//! 插件存储的 Postgres 实现：薄薄一层把 `roostbot-db` 的行映射成领域类型。
//!
//! 并发正确性都在数据库里（迁移 `0018_plugins.sql` + `0023_plugin_provenance.sql`）：
//! - 同名插件的权威是 `unique (user_id, name)`，`on conflict do nothing` 返回 0 行
//!   即"已存在"；
//! - 页面插件 / 内容台的 upsert 各是一条 `insert … on conflict do update`，
//!   并发写收敛到同一行；
//! - 上限 [`MAX_PLUGINS_PER_USER`] 是**软上限**（count → insert 两条语句），
//!   这里只防"无限灌"，不承担并发正确性。

use async_trait::async_trait;
use roostbot_db::{
    ContentDeskRepo, NewPluginRow, NewPluginSubagentRow, PagePluginRepo, PagePluginRow, PluginRepo,
    PluginRow, PluginSubagentRepo, PluginSubagentRow, PluginUpdateRow,
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::plugin::{
    ContentDeskState, MAX_PLUGINS_PER_USER, NewPlugin, NewPluginSubagent, PagePlugin,
    PagePluginPatch, Plugin, PluginComponent, PluginManifest, PluginPackageFile, PluginStore,
    PluginStoreError, PluginSubagent,
};

#[derive(Debug, Clone)]
pub struct PgPluginStore {
    pool: PgPool,
}

impl PgPluginStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_error(err: &sqlx::Error) -> PluginStoreError {
    PluginStoreError::Unavailable(err.to_string())
}

fn components_from_value(value: &Value) -> Result<Vec<PluginComponent>, PluginStoreError> {
    serde_json::from_value(value.clone())
        .map_err(|err| PluginStoreError::Unavailable(format!("组件清单损坏: {err}")))
}

/// 包树清单 → 领域类型，**解码失败时降级成空清单**而不是报错。
///
/// 与 `components` 的处理方向相反，理由是两者的后果不同：`components` 坏了说明
/// 安装事实丢了，装作能用会让 UI 报告一个没发生过的安装；而 `package_manifest`
/// 只是"上次留了什么树"的索引，坏掉的最坏结果是这次重建沙箱时要用户重装一次
/// （报告里会是 `failed`）——不该因为一行 jsonb 被手改过就让整个插件列表 500。
fn package_manifest_from_value(value: &Value, plugin: &str) -> Vec<PluginPackageFile> {
    match serde_json::from_value::<Vec<PluginPackageFile>>(value.clone()) {
        Ok(files) => files,
        Err(err) => {
            tracing::warn!(
                plugin = %plugin,
                error = %err,
                "插件包树清单损坏，按空清单处理（沙箱重建时需要重装）"
            );
            Vec::new()
        }
    }
}

fn package_manifest_value(files: &[PluginPackageFile]) -> Result<Value, PluginStoreError> {
    serde_json::to_value(files).map_err(|err| PluginStoreError::Unavailable(err.to_string()))
}

/// 行 → 领域类型。清单在读回时**再校验一次**：库里出现非法清单说明有人绕过了
/// 写入路径，属于数据完整性问题，按"存储不可用"报（503）而不是假装能用。
fn plugin_from_row(row: PluginRow) -> Result<Plugin, PluginStoreError> {
    let manifest = PluginManifest::parse(&row.manifest).map_err(|err| {
        PluginStoreError::Unavailable(format!("清单损坏（插件 {}）: {err}", row.name))
    })?;
    let components = components_from_value(&row.components)?;
    let package_manifest = package_manifest_from_value(&row.package_manifest, &row.name);
    Ok(Plugin {
        id: row.id,
        user_id: row.user_id,
        workspace_id: row.workspace_id,
        name: row.name,
        version: row.version,
        description: row.description,
        manifest,
        mcp_document: row.mcp_document,
        readme: row.readme,
        components,
        source_ref: row.source_ref,
        content_hash: row.content_hash,
        package_manifest,
        provisioning: row.provisioning,
        enabled: row.enabled,
        installed_at: row.installed_at,
        updated_at: row.updated_at,
    })
}

fn subagent_from_row(row: PluginSubagentRow) -> PluginSubagent {
    PluginSubagent {
        id: row.id,
        name: row.name,
        display_name: row.display_name,
        description: row.description,
        instructions: row.instructions,
        enabled: row.enabled,
        source_plugin: row.source_plugin,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

fn page_plugin_from_row(row: PagePluginRow) -> PagePlugin {
    PagePlugin {
        plugin_id: row.plugin_id,
        enabled: row.enabled,
        config: row.config,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

fn content_desk_from_row(row: roostbot_db::ContentDeskRow) -> ContentDeskState {
    ContentDeskState {
        payload: row.payload,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

fn components_value(components: &[PluginComponent]) -> Result<Value, PluginStoreError> {
    serde_json::to_value(components).map_err(|err| PluginStoreError::Unavailable(err.to_string()))
}

#[async_trait]
impl PluginStore for PgPluginStore {
    async fn list_plugins(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<Plugin>, PluginStoreError> {
        let rows = PluginRepo::list(&self.pool, user_id, limit)
            .await
            .map_err(|err| db_error(&err))?;
        rows.into_iter().map(plugin_from_row).collect()
    }

    async fn get_plugin(
        &self,
        user_id: &str,
        name: &str,
    ) -> Result<Option<Plugin>, PluginStoreError> {
        PluginRepo::get(&self.pool, user_id, name)
            .await
            .map_err(|err| db_error(&err))?
            .map(plugin_from_row)
            .transpose()
    }

    async fn create_plugin(&self, plugin: NewPlugin) -> Result<Plugin, PluginStoreError> {
        let existing = PluginRepo::count(&self.pool, &plugin.user_id)
            .await
            .map_err(|err| db_error(&err))?;
        if usize::try_from(existing).unwrap_or(usize::MAX) >= MAX_PLUGINS_PER_USER {
            return Err(PluginStoreError::TooManyPlugins {
                limit: MAX_PLUGINS_PER_USER,
            });
        }
        let row = NewPluginRow {
            id: Uuid::now_v7(),
            user_id: plugin.user_id,
            workspace_id: plugin.workspace_id,
            name: plugin.manifest.name.clone(),
            version: plugin.manifest.version.clone(),
            description: plugin.manifest.description.clone(),
            manifest: plugin.manifest.to_value(),
            mcp_document: plugin.mcp_document,
            readme: plugin.readme,
            components: components_value(&plugin.components)?,
            source_ref: plugin.source_ref,
            content_hash: plugin.content_hash,
            package_manifest: package_manifest_value(&plugin.package_manifest)?,
            provisioning: plugin.provisioning,
            enabled: plugin.enabled,
        };
        let inserted = PluginRepo::create(&self.pool, &row)
            .await
            .map_err(|err| db_error(&err))?;
        if !inserted {
            return Err(PluginStoreError::Exists(row.name));
        }
        PluginRepo::get(&self.pool, &row.user_id, &row.name)
            .await
            .map_err(|err| db_error(&err))?
            .map(plugin_from_row)
            // 刚插入就读不到只可能是并发删除：按"已存在"让调用方看到冲突。
            .transpose()?
            .ok_or(PluginStoreError::Exists(row.name))
    }

    async fn update_plugin(
        &self,
        user_id: &str,
        name: &str,
        plugin: NewPlugin,
    ) -> Result<Plugin, PluginStoreError> {
        if plugin.manifest.name != name {
            return Err(PluginStoreError::NotFound(name.to_owned()));
        }
        let row = PluginUpdateRow {
            user_id: user_id.to_owned(),
            name: name.to_owned(),
            version: plugin.manifest.version.clone(),
            description: plugin.manifest.description.clone(),
            manifest: plugin.manifest.to_value(),
            mcp_document: plugin.mcp_document,
            readme: plugin.readme,
            source_ref: plugin.source_ref,
            content_hash: plugin.content_hash,
            package_manifest: package_manifest_value(&plugin.package_manifest)?,
        };
        PluginRepo::update(&self.pool, &row)
            .await
            .map_err(|err| db_error(&err))?
            .map(plugin_from_row)
            .transpose()?
            .ok_or_else(|| PluginStoreError::NotFound(name.to_owned()))
    }

    async fn set_components(
        &self,
        user_id: &str,
        name: &str,
        components: Vec<PluginComponent>,
    ) -> Result<Plugin, PluginStoreError> {
        let components = components_value(&components)?;
        PluginRepo::set_components(&self.pool, user_id, name, &components)
            .await
            .map_err(|err| db_error(&err))?
            .map(plugin_from_row)
            .transpose()?
            .ok_or_else(|| PluginStoreError::NotFound(name.to_owned()))
    }

    async fn set_plugin_enabled(
        &self,
        user_id: &str,
        name: &str,
        enabled: bool,
    ) -> Result<Plugin, PluginStoreError> {
        PluginRepo::set_enabled(&self.pool, user_id, name, enabled)
            .await
            .map_err(|err| db_error(&err))?
            .map(plugin_from_row)
            .transpose()?
            .ok_or_else(|| PluginStoreError::NotFound(name.to_owned()))
    }

    async fn set_plugin_provisioning(
        &self,
        user_id: &str,
        name: &str,
        report: Value,
    ) -> Result<Plugin, PluginStoreError> {
        PluginRepo::set_provisioning(&self.pool, user_id, name, &report)
            .await
            .map_err(|err| db_error(&err))?
            .map(plugin_from_row)
            .transpose()?
            .ok_or_else(|| PluginStoreError::NotFound(name.to_owned()))
    }

    async fn delete_plugin(&self, user_id: &str, name: &str) -> Result<bool, PluginStoreError> {
        PluginRepo::delete(&self.pool, user_id, name)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn create_plugin_subagent(
        &self,
        subagent: NewPluginSubagent,
    ) -> Result<PluginSubagent, PluginStoreError> {
        let row = NewPluginSubagentRow {
            id: Uuid::now_v7(),
            user_id: subagent.user_id,
            name: subagent.name.clone(),
            display_name: subagent.display_name,
            description: subagent.description,
            instructions: subagent.instructions,
            source_plugin: subagent.source_plugin,
        };
        PluginSubagentRepo::create(&self.pool, &row)
            .await
            .map_err(|err| db_error(&err))?
            .map(subagent_from_row)
            .ok_or(PluginStoreError::Exists(subagent.name))
    }

    async fn list_plugin_subagents(
        &self,
        user_id: &str,
        source_plugin: &str,
    ) -> Result<Vec<PluginSubagent>, PluginStoreError> {
        let rows = PluginSubagentRepo::list_by_source(&self.pool, user_id, source_plugin)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(rows.into_iter().map(subagent_from_row).collect())
    }

    async fn delete_plugin_subagents(
        &self,
        user_id: &str,
        source_plugin: &str,
    ) -> Result<Vec<String>, PluginStoreError> {
        PluginSubagentRepo::delete_by_source(&self.pool, user_id, source_plugin)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn set_plugin_subagents_enabled(
        &self,
        user_id: &str,
        source_plugin: &str,
        enabled: bool,
    ) -> Result<u64, PluginStoreError> {
        PluginSubagentRepo::set_enabled_by_source(&self.pool, user_id, source_plugin, enabled)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn list_page_plugins(&self, user_id: &str) -> Result<Vec<PagePlugin>, PluginStoreError> {
        let rows = PagePluginRepo::list(&self.pool, user_id)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(rows.into_iter().map(page_plugin_from_row).collect())
    }

    async fn upsert_page_plugin(
        &self,
        user_id: &str,
        plugin_id: &str,
        patch: PagePluginPatch,
    ) -> Result<PagePlugin, PluginStoreError> {
        let config = patch.config;
        let row = PagePluginRepo::upsert(
            &self.pool,
            Uuid::now_v7(),
            user_id,
            plugin_id,
            patch.enabled,
            config.as_ref(),
        )
        .await
        .map_err(|err| db_error(&err))?;
        Ok(page_plugin_from_row(row))
    }

    async fn content_desk_state(
        &self,
        user_id: &str,
    ) -> Result<ContentDeskState, PluginStoreError> {
        ContentDeskRepo::read_or_create(&self.pool, user_id)
            .await
            .map(content_desk_from_row)
            .map_err(|err| db_error(&err))
    }

    async fn put_content_desk_state(
        &self,
        user_id: &str,
        payload: Value,
    ) -> Result<ContentDeskState, PluginStoreError> {
        ContentDeskRepo::put(&self.pool, user_id, &payload)
            .await
            .map(content_desk_from_row)
            .map_err(|err| db_error(&err))
    }
}
