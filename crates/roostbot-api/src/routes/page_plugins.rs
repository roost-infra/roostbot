//! 页面插件（批次 12b，2 条）：`GET /api/v1/page-plugins`、
//! `PATCH /api/v1/page-plugins/{plugin_id}`。
//!
//! 页面插件是**前端静态目录里的页面级标识**（`plugin_id`，不是 uuid，也不要求
//! 先装过同名插件）：用户能做的只有"启用/停用"和存一份配置，所以没有 POST/DELETE，
//! PATCH 即 upsert（不存在就按给出的字段建一行）。
//!
//! 字段语义（与 `PATCH /plugins/{name}/enabled` 一致）：
//! - `enabled` 必须是布尔；省略 = 不改（新建时默认 `false`——**默认不启用**）；
//! - `config` 必须是 JSON 对象；省略 = 不改（新建时默认 `{}`）；
//! - 两个都省略 → 400（PATCH 空请求没有意义，也不该静默建一行）。
//!
//! 空列表是合法状态（200 + `page_plugins: []`）：那是"用户还没配过"，
//! 不是"服务没配置"。

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::Method;
use axum::routing::{get, patch};
use roostbot_store::{PagePlugin, PagePluginPatch, is_valid_plugin_name};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::plugin::PluginError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/page-plugins", || {
        get(list_page_plugins)
    }),
    route(Method::PATCH, "/api/v1/page-plugins/{plugin_id}", || {
        patch(patch_page_plugin)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

#[derive(Debug, Clone, Serialize)]
pub struct PagePluginView {
    pub plugin_id: String,
    pub enabled: bool,
    pub config: Value,
    pub created_at: String,
    pub updated_at: String,
}

impl PagePluginView {
    fn of(page: &PagePlugin) -> Self {
        Self {
            plugin_id: page.plugin_id.clone(),
            enabled: page.enabled,
            config: page.config.clone(),
            created_at: page.created_at.clone(),
            updated_at: page.updated_at.clone(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct PagePluginBody {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub config: Option<Value>,
}

fn invalid_plugin_id(plugin_id: &str) -> PluginError {
    PluginError::BadRequest(json!({
        "code": "invalid_plugin_id",
        "plugin_id": plugin_id,
        "pattern": "^[a-z0-9-]{1,64}$",
    }))
}

/// `GET /api/v1/page-plugins`
pub async fn list_page_plugins(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, PluginError> {
    let pages = state
        .stores
        .plugins
        .list_page_plugins(&principal.user_id)
        .await?;
    let views: Vec<PagePluginView> = pages.iter().map(PagePluginView::of).collect();
    // 前端读 `{plugins}`（`src/plugins/api.ts:PagePluginList`）；`page_plugins` 是
    // 我们自己的旧键，保留给内部 client 与既有测试。
    Ok(Json(json!({
        "plugins": views,
        "page_plugins": views,
    })))
}

/// `PATCH /api/v1/page-plugins/{plugin_id}`：upsert，返回收敛后的那一行。
pub async fn patch_page_plugin(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(plugin_id): AxumPath<String>,
    Json(body): Json<PagePluginBody>,
) -> Result<Json<PagePluginView>, PluginError> {
    if !is_valid_plugin_name(&plugin_id) {
        return Err(invalid_plugin_id(&plugin_id));
    }
    if body.enabled.is_none() && body.config.is_none() {
        return Err(PluginError::BadRequest(json!({
            "code": "invalid_page_plugin_patch",
            "fields": ["enabled", "config"],
            "reason": "enabled 与 config 至少给一个",
        })));
    }
    if let Some(config) = &body.config
        && !config.is_object()
    {
        return Err(PluginError::BadRequest(json!({
            "code": "invalid_config",
            "field": "config",
            "reason": "config 必须是 JSON 对象",
        })));
    }
    let page = state
        .stores
        .plugins
        .upsert_page_plugin(
            &principal.user_id,
            &plugin_id,
            PagePluginPatch {
                enabled: body.enabled,
                config: body.config,
            },
        )
        .await?;
    Ok(Json(PagePluginView::of(&page)))
}
