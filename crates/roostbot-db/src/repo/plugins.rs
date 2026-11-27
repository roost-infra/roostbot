//! 插件 / 页面插件 / 内容台仓储（批次 12b，12c 扩安装事实）。
//!
//! 并发原语（ADR 0003）：
//! - 插件名唯一性：`unique (user_id, name)` 是权威，`create` 用
//!   `on conflict do nothing` 返回 `false` 让调用方翻成 409；
//! - 页面插件：`(user_id, plugin_id)` 唯一，PATCH 走一条 `insert … on conflict
//!   do update`，并发 PATCH 收敛到同一行；
//! - 内容台：`user_id` 主键 + `on conflict`，**单行**且幂等。
//!
//! 时间戳统一 `to_char(… at time zone 'UTC', …)` 成 RFC 3339（毫秒 + `Z`），
//! 与其它仓储的输出形状一致。

use serde_json::Value;
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

/// UTC、毫秒精度、RFC 3339（与 `share_links` / `mcp` 仓储同一份形状）。
const RFC3339_SQL: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'";

fn plugin_columns() -> String {
    format!(
        "id, user_id, workspace_id, name, version, description, manifest, mcp_document, readme, \
         components, source_ref, enabled, \
         to_char(installed_at at time zone 'UTC', {RFC3339_SQL}) as installed_at, \
         to_char(updated_at at time zone 'UTC', {RFC3339_SQL}) as updated_at"
    )
}

fn page_plugin_columns() -> String {
    format!(
        "plugin_id, enabled, config, \
         to_char(created_at at time zone 'UTC', {RFC3339_SQL}) as created_at, \
         to_char(updated_at at time zone 'UTC', {RFC3339_SQL}) as updated_at"
    )
}

fn content_desk_columns() -> String {
    format!(
        "payload, \
         to_char(created_at at time zone 'UTC', {RFC3339_SQL}) as created_at, \
         to_char(updated_at at time zone 'UTC', {RFC3339_SQL}) as updated_at"
    )
}

/// `plugins` 行。
#[derive(Debug, Clone, FromRow)]
pub struct PluginRow {
    pub id: Uuid,
    pub user_id: String,
    pub workspace_id: Option<Uuid>,
    pub name: String,
    pub version: String,
    pub description: Option<String>,
    /// `plugin.json` 原文（已是校验过的 JSON；读回时由 store 再 parse 一次）。
    pub manifest: Value,
    /// `mcp.json` 原文（NULL = 包里没有这个文件）。
    pub mcp_document: Option<Value>,
    /// README 原文（capped）。
    pub readme: Option<String>,
    /// 安装报告里的每组件结果。
    pub components: Value,
    /// 上传文件名。
    pub source_ref: Option<String>,
    pub enabled: bool,
    pub installed_at: String,
    pub updated_at: String,
}

/// 安装插件（`installed_at` / `updated_at` / `enabled` 由数据库或调用方给）。
#[derive(Debug, Clone)]
pub struct NewPluginRow {
    pub id: Uuid,
    pub user_id: String,
    pub workspace_id: Option<Uuid>,
    pub name: String,
    pub version: String,
    pub description: Option<String>,
    pub manifest: Value,
    pub mcp_document: Option<Value>,
    pub readme: Option<String>,
    pub components: Value,
    pub source_ref: Option<String>,
    pub enabled: bool,
}

/// 更新插件：换安装事实（名字是主键的一部分，不可改），
/// 保留 `enabled` / `installed_at` / components（components 由 fan-out 后写）。
#[derive(Debug, Clone)]
pub struct PluginUpdateRow {
    pub user_id: String,
    pub name: String,
    pub version: String,
    pub description: Option<String>,
    pub manifest: Value,
    pub mcp_document: Option<Value>,
    pub readme: Option<String>,
    pub source_ref: Option<String>,
}

/// `page_plugins` 行。
#[derive(Debug, Clone, FromRow)]
pub struct PagePluginRow {
    pub plugin_id: String,
    pub enabled: bool,
    pub config: Value,
    pub created_at: String,
    pub updated_at: String,
}

/// `content_desk_state` 行（每用户一行）。
#[derive(Debug, Clone, FromRow)]
pub struct ContentDeskRow {
    pub payload: Value,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Default)]
pub struct PluginRepo;

impl PluginRepo {
    /// 新建插件。同名（同一用户）已存在时返回 `false`，不抛错。
    pub async fn create(pool: &PgPool, row: &NewPluginRow) -> Result<bool, sqlx::Error> {
        let inserted = sqlx::query(
            "insert into plugins \
             (id, user_id, workspace_id, name, version, description, manifest, mcp_document, \
              readme, components, source_ref, enabled) \
             values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
             on conflict (user_id, name) do nothing",
        )
        .bind(row.id)
        .bind(&row.user_id)
        .bind(row.workspace_id)
        .bind(&row.name)
        .bind(&row.version)
        .bind(&row.description)
        .bind(&row.manifest)
        .bind(&row.mcp_document)
        .bind(&row.readme)
        .bind(&row.components)
        .bind(&row.source_ref)
        .bind(row.enabled)
        .execute(pool)
        .await?
        .rows_affected();
        Ok(inserted > 0)
    }

    /// 某用户的插件数（上限判定用；**软上限**，不与插入在同一原子操作里）。
    pub async fn count(pool: &PgPool, user_id: &str) -> Result<i64, sqlx::Error> {
        sqlx::query_scalar("select count(*) from plugins where user_id = $1")
            .bind(user_id)
            .fetch_one(pool)
            .await
    }

    pub async fn get(
        pool: &PgPool,
        user_id: &str,
        name: &str,
    ) -> Result<Option<PluginRow>, sqlx::Error> {
        sqlx::query_as::<_, PluginRow>(&format!(
            "select {} from plugins where user_id = $1 and name = $2",
            plugin_columns()
        ))
        .bind(user_id)
        .bind(name)
        .fetch_optional(pool)
        .await
    }

    pub async fn list(
        pool: &PgPool,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<PluginRow>, sqlx::Error> {
        sqlx::query_as::<_, PluginRow>(&format!(
            "select {} from plugins where user_id = $1 \
             order by installed_at desc, name asc limit $2",
            plugin_columns()
        ))
        .bind(user_id)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(pool)
        .await
    }

    /// 换安装事实。不存在返回 `None`（API 翻成 404）。
    pub async fn update(
        pool: &PgPool,
        row: &PluginUpdateRow,
    ) -> Result<Option<PluginRow>, sqlx::Error> {
        sqlx::query_as::<_, PluginRow>(&format!(
            "update plugins set version = $3, description = $4, manifest = $5, \
             mcp_document = $6, readme = $7, source_ref = $8, updated_at = now() \
             where user_id = $1 and name = $2 returning {}",
            plugin_columns()
        ))
        .bind(&row.user_id)
        .bind(&row.name)
        .bind(&row.version)
        .bind(&row.description)
        .bind(&row.manifest)
        .bind(&row.mcp_document)
        .bind(&row.readme)
        .bind(&row.source_ref)
        .fetch_optional(pool)
        .await
    }

    /// 写组件安装报告（fan-out 完成后）。
    pub async fn set_components(
        pool: &PgPool,
        user_id: &str,
        name: &str,
        components: &Value,
    ) -> Result<Option<PluginRow>, sqlx::Error> {
        sqlx::query_as::<_, PluginRow>(&format!(
            "update plugins set components = $3, updated_at = now() \
             where user_id = $1 and name = $2 returning {}",
            plugin_columns()
        ))
        .bind(user_id)
        .bind(name)
        .bind(components)
        .fetch_optional(pool)
        .await
    }

    pub async fn set_enabled(
        pool: &PgPool,
        user_id: &str,
        name: &str,
        enabled: bool,
    ) -> Result<Option<PluginRow>, sqlx::Error> {
        sqlx::query_as::<_, PluginRow>(&format!(
            "update plugins set enabled = $3, updated_at = now() \
             where user_id = $1 and name = $2 returning {}",
            plugin_columns()
        ))
        .bind(user_id)
        .bind(name)
        .bind(enabled)
        .fetch_optional(pool)
        .await
    }

    pub async fn delete(pool: &PgPool, user_id: &str, name: &str) -> Result<bool, sqlx::Error> {
        let removed = sqlx::query("delete from plugins where user_id = $1 and name = $2")
            .bind(user_id)
            .bind(name)
            .execute(pool)
            .await?
            .rows_affected();
        Ok(removed > 0)
    }
}

#[derive(Debug, Clone, Default)]
pub struct PagePluginRepo;

impl PagePluginRepo {
    pub async fn list(pool: &PgPool, user_id: &str) -> Result<Vec<PagePluginRow>, sqlx::Error> {
        sqlx::query_as::<_, PagePluginRow>(&format!(
            "select {} from page_plugins where user_id = $1 order by plugin_id asc",
            page_plugin_columns()
        ))
        .bind(user_id)
        .fetch_all(pool)
        .await
    }

    /// PATCH 即 upsert：省略的字段保持原值，新行用给出的默认值。
    pub async fn upsert(
        pool: &PgPool,
        id: Uuid,
        user_id: &str,
        plugin_id: &str,
        enabled: Option<bool>,
        config: Option<&Value>,
    ) -> Result<PagePluginRow, sqlx::Error> {
        sqlx::query_as::<_, PagePluginRow>(&format!(
            "insert into page_plugins (id, user_id, plugin_id, enabled, config) \
             values ($1, $2, $3, coalesce($4, false), coalesce($5, '{{}}'::jsonb)) \
             on conflict (user_id, plugin_id) do update set \
                 enabled = coalesce($4, page_plugins.enabled), \
                 config = coalesce($5, page_plugins.config), \
                 updated_at = now() \
             returning {}",
            page_plugin_columns()
        ))
        .bind(id)
        .bind(user_id)
        .bind(plugin_id)
        .bind(enabled)
        .bind(config)
        .fetch_one(pool)
        .await
    }
}

#[derive(Debug, Clone, Default)]
pub struct ContentDeskRepo;

impl ContentDeskRepo {
    pub async fn read_or_create(
        pool: &PgPool,
        user_id: &str,
    ) -> Result<ContentDeskRow, sqlx::Error> {
        sqlx::query_as::<_, ContentDeskRow>(&format!(
            "insert into content_desk_state (user_id) values ($1) \
             on conflict (user_id) do update set user_id = excluded.user_id \
             returning {}",
            content_desk_columns()
        ))
        .bind(user_id)
        .fetch_one(pool)
        .await
    }

    pub async fn put(
        pool: &PgPool,
        user_id: &str,
        payload: &Value,
    ) -> Result<ContentDeskRow, sqlx::Error> {
        sqlx::query_as::<_, ContentDeskRow>(&format!(
            "insert into content_desk_state (user_id, payload) values ($1, $2) \
             on conflict (user_id) do update set payload = $2, updated_at = now() \
             returning {}",
            content_desk_columns()
        ))
        .bind(user_id)
        .bind(payload)
        .fetch_one(pool)
        .await
    }
}
