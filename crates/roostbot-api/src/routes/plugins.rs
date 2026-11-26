//! 插件（批次 12b，10 条路由）：安装 / 列表 / 查询 / 删除 / 启停 / 导出 / 升级上传。
//!
//! 形状与错误码见 `docs/contracts/plugins.md`。核心约定：
//!
//! - **清单严格 schema**：`{name, version, description?, tools[], commands?, permissions?}`，
//!   未知字段一律拒绝（[`roostbot_store::PluginManifest`]）。所有写路径都
//!   **先全量校验再落库**（仿 `routes/mcp.rs` 的 import）：不存在"落了一半"的插件；
//! - 上传是 **JSON + base64**（v1 不做 multipart）：`{filename, content_base64}`，
//!   解码后 ≤ 2 MiB；清单本身 ≤ 256 KiB；
//! - `GET …/export` 回的是**可直接再导入的清单**（导出 → 上传 round-trip 有测试）；
//! - `POST …/sse-upgrades` 是流式升级日志：v1 没有升级流水线，所以回
//!   **501 `upgrade_stream_unsupported`**（见 [`upgrade_stream_unsupported`]）；
//!   绝不伪造进度事件。

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header;
use axum::http::{HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use roostbot_store::{MAX_UPLOAD_BYTES, NewPlugin, Plugin, PluginManifest, is_valid_plugin_name};
use roostbot_tools::tool_name;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::plugin::PluginError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/plugins", || get(list_plugins)),
    route(Method::POST, "/api/v1/plugins", || post(create_plugin)),
    // 静态段 `upload` 排在动态段前面只是便于阅读：matchit 本身静态优先。
    route(Method::POST, "/api/v1/plugins/upload", || {
        post(upload_plugin)
    }),
    route(Method::GET, "/api/v1/plugins/{name}", || get(get_plugin)),
    route(Method::DELETE, "/api/v1/plugins/{name}", || {
        delete(uninstall_plugin)
    }),
    route(Method::PATCH, "/api/v1/plugins/{name}/enabled", || {
        patch(set_plugin_enabled)
    }),
    route(Method::GET, "/api/v1/plugins/{name}/export", || {
        get(export_plugin)
    }),
    route(Method::POST, "/api/v1/plugins/{name}/update", || {
        post(update_plugin)
    }),
    route(Method::POST, "/api/v1/plugins/{name}/update/upload", || {
        post(update_plugin_upload)
    }),
    route(Method::POST, "/api/v1/plugins/{name}/sse-upgrades", || {
        post(upgrade_stream_unsupported)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
const MAX_FILENAME_CHARS: usize = 255;

// ---------------------------------------------------------------- 视图

/// 清单里的一条工具 + 注入工具面后的名字。
#[derive(Debug, Clone, Serialize)]
pub struct PluginToolView {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    /// `plugin__<插件>__<工具>`：两个插件可以声明同名工具，工具面上靠它区分。
    pub tool_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PluginView {
    pub name: String,
    pub version: String,
    pub description: Option<String>,
    pub enabled: bool,
    /// 清单声明了高危权限 → 该插件的工具调用必须走审批（前端据此展示标记）。
    pub requires_approval: bool,
    pub tools: Vec<PluginToolView>,
    pub commands: Vec<String>,
    pub permissions: Vec<String>,
    pub installed_at: String,
    pub updated_at: String,
}

impl PluginView {
    fn of(plugin: &Plugin) -> Self {
        let tool_views: Vec<PluginToolView> = plugin
            .manifest
            .tools
            .iter()
            .map(|tool| PluginToolView {
                name: tool.name.clone(),
                description: tool.description.clone(),
                parameters: tool.parameters.clone(),
                tool_name: tool_name(&plugin.name, &tool.name),
            })
            .collect();
        Self {
            name: plugin.name.clone(),
            version: plugin.version.clone(),
            description: plugin.description.clone(),
            enabled: plugin.enabled,
            requires_approval: plugin.requires_approval(),
            tools: tool_views,
            commands: plugin.manifest.commands.clone(),
            permissions: plugin.manifest.permissions.clone(),
            installed_at: plugin.installed_at.clone(),
            updated_at: plugin.updated_at.clone(),
        }
    }
}

/// 上传信封：v1 只支持 JSON + base64（不做 multipart）。
#[derive(Debug, Default, Deserialize)]
pub struct UploadBody {
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub content_base64: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct EnabledBody {
    #[serde(default)]
    pub enabled: Option<bool>,
}

// ---------------------------------------------------------------- 校验 / 工具函数

fn normalize_limit(raw: Option<u32>) -> usize {
    raw.and_then(|value| usize::try_from(value).ok())
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, MAX_LIMIT)
}

fn require_name(name: &str) -> Result<(), PluginError> {
    if is_valid_plugin_name(name) {
        Ok(())
    } else {
        Err(PluginError::InvalidName {
            name: name.to_owned(),
        })
    }
}

/// 原始字节 → 已校验清单（超限 → JSON → schema 的顺序在 `parse_bytes` 里）。
fn parse_manifest(body: &[u8]) -> Result<PluginManifest, PluginError> {
    PluginManifest::parse_bytes(body).map_err(|err| PluginError::InvalidManifest {
        field: err.field,
        reason: err.reason,
    })
}

/// 解码上传信封。顺序：文件名 → base64 → 大小上限（先粗判再看解码结果）。
fn decode_upload(body: UploadBody) -> Result<(String, Vec<u8>), PluginError> {
    let filename = body
        .filename
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| PluginError::InvalidUpload {
            field: "filename",
            reason: "filename 必填".to_owned(),
        })?;
    if filename.chars().count() > MAX_FILENAME_CHARS {
        return Err(PluginError::InvalidUpload {
            field: "filename",
            reason: format!("filename 最多 {MAX_FILENAME_CHARS} 个字符"),
        });
    }
    let encoded = body
        .content_base64
        .ok_or_else(|| PluginError::InvalidUpload {
            field: "content_base64",
            reason: "content_base64 必填".to_owned(),
        })?;
    // 填充可省：前端 `btoa` / `Buffer.toString("base64")` 的填充行为不一致，
    // 统一按"去掉尾部 = 后用无填充解码器"处理，两种写法都能收。
    let decoded = STANDARD_NO_PAD
        .decode(encoded.trim().trim_end_matches('='))
        .map_err(|err| PluginError::InvalidUpload {
            field: "content_base64",
            reason: format!("不是合法 base64: {err}"),
        })?;
    if decoded.len() > MAX_UPLOAD_BYTES {
        return Err(PluginError::UploadTooLarge {
            limit: MAX_UPLOAD_BYTES,
        });
    }
    Ok((filename, decoded))
}

async fn owned_plugin(state: &AppState, user_id: &str, name: &str) -> Result<Plugin, PluginError> {
    require_name(name)?;
    state
        .stores
        .plugins
        .get_plugin(user_id, name)
        .await?
        .ok_or_else(|| PluginError::NotFound(name.to_owned()))
}

fn created_response(location: &str, body: impl IntoResponse) -> Result<Response, PluginError> {
    let location = HeaderValue::from_str(location).map_err(|_| {
        PluginError::Internal(json!({
            "code": "invalid_content_location",
        }))
    })?;
    let mut response = (StatusCode::CREATED, body).into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_LOCATION, location);
    Ok(response)
}

// ---------------------------------------------------------------- 列表 / 查询

/// `GET /api/v1/plugins`
pub async fn list_plugins(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, PluginError> {
    let plugins = state
        .stores
        .plugins
        .list_plugins(&principal.user_id, normalize_limit(query.limit))
        .await?;
    let views: Vec<PluginView> = plugins.iter().map(PluginView::of).collect();
    Ok(Json(json!({
        "plugins": views,
        "next_cursor": Value::Null,
    })))
}

/// `GET /api/v1/plugins/{name}`
pub async fn get_plugin(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<PluginView>, PluginError> {
    let plugin = owned_plugin(&state, &principal.user_id, &name).await?;
    Ok(Json(PluginView::of(&plugin)))
}

// ---------------------------------------------------------------- 安装 / 更新

/// `POST /api/v1/plugins`：请求体**就是清单本身**。
pub async fn create_plugin(
    State(state): State<AppState>,
    principal: Principal,
    body: Bytes,
) -> Result<Response, PluginError> {
    let plugin = install(&state, &principal.user_id, parse_manifest(&body)?).await?;
    let location = format!("/api/v1/plugins/{}", plugin.name);
    created_response(&location, Json(PluginView::of(&plugin)))
}

/// `POST /api/v1/plugins/upload`：`{filename, content_base64}` → 201。
pub async fn upload_plugin(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<UploadBody>,
) -> Result<Response, PluginError> {
    let (_filename, content) = decode_upload(body)?;
    let plugin = install(&state, &principal.user_id, parse_manifest(&content)?).await?;
    let location = format!("/api/v1/plugins/{}", plugin.name);
    created_response(&location, Json(PluginView::of(&plugin)))
}

async fn install(
    state: &AppState,
    user_id: &str,
    manifest: PluginManifest,
) -> Result<Plugin, PluginError> {
    Ok(state
        .stores
        .plugins
        .create_plugin(NewPlugin {
            user_id: user_id.to_owned(),
            workspace_id: None,
            manifest,
            enabled: true,
        })
        .await?)
}

/// `POST /api/v1/plugins/{name}/update`：换清单，`enabled` 与安装时间保留。
pub async fn update_plugin(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    body: Bytes,
) -> Result<Json<PluginView>, PluginError> {
    let manifest = parse_manifest(&body)?;
    let plugin = replace(&state, &principal.user_id, &name, manifest).await?;
    Ok(Json(PluginView::of(&plugin)))
}

/// `POST /api/v1/plugins/{name}/update/upload`：同 update，但走 base64 信封。
pub async fn update_plugin_upload(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    Json(body): Json<UploadBody>,
) -> Result<Json<PluginView>, PluginError> {
    let (_filename, content) = decode_upload(body)?;
    let manifest = parse_manifest(&content)?;
    let plugin = replace(&state, &principal.user_id, &name, manifest).await?;
    Ok(Json(PluginView::of(&plugin)))
}

async fn replace(
    state: &AppState,
    user_id: &str,
    name: &str,
    manifest: PluginManifest,
) -> Result<Plugin, PluginError> {
    require_name(name)?;
    // 先确认资源存在（404 优先于清单内容冲突），再判名字是否对得上。
    let _existing = owned_plugin(state, user_id, name).await?;
    if manifest.name != name {
        return Err(PluginError::NameMismatch {
            name: manifest.name,
            path_name: name.to_owned(),
        });
    }
    Ok(state
        .stores
        .plugins
        .update_plugin(
            user_id,
            name,
            NewPlugin {
                user_id: user_id.to_owned(),
                workspace_id: None,
                manifest,
                enabled: true,
            },
        )
        .await?)
}

// ---------------------------------------------------------------- 启停 / 卸载

/// `PATCH /api/v1/plugins/{name}/enabled`
pub async fn set_plugin_enabled(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    Json(body): Json<EnabledBody>,
) -> Result<Json<PluginView>, PluginError> {
    require_name(&name)?;
    let Some(enabled) = body.enabled else {
        return Err(PluginError::InvalidEnabled);
    };
    let plugin = state
        .stores
        .plugins
        .set_plugin_enabled(&principal.user_id, &name, enabled)
        .await?;
    Ok(Json(PluginView::of(&plugin)))
}

/// `DELETE /api/v1/plugins/{name}` → 204。
pub async fn uninstall_plugin(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<StatusCode, PluginError> {
    require_name(&name)?;
    let removed = state
        .stores
        .plugins
        .delete_plugin(&principal.user_id, &name)
        .await?;
    if removed {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(PluginError::NotFound(name))
    }
}

// ---------------------------------------------------------------- 导出

/// `GET /api/v1/plugins/{name}/export`
///
/// 响应体**就是清单本身**，所以"导出的内容可以直接再导入"是结构性的，
/// 不依赖两边各自维护序列化逻辑（round-trip 有契约测试）。
pub async fn export_plugin(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Response, PluginError> {
    let plugin = owned_plugin(&state, &principal.user_id, &name).await?;
    let body = serde_json::to_vec_pretty(&plugin.manifest.to_value()).map_err(|err| {
        PluginError::Internal(json!({
            "code": "manifest_serialize_failed",
            "reason": err.to_string(),
        }))
    })?;
    let disposition = format!(
        "attachment; filename=\"{}-{}.json\"",
        plugin.name, plugin.version
    );
    let disposition = HeaderValue::from_str(&disposition)
        .map_err(|_| PluginError::Internal(json!({ "code": "invalid_content_disposition" })))?;
    let mut response = (StatusCode::OK, body).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
        .headers_mut()
        .insert(header::CONTENT_DISPOSITION, disposition);
    Ok(response)
}

// ---------------------------------------------------------------- 升级（v1 未实现）

/// `POST /api/v1/plugins/{name}/sse-upgrades`
///
/// 规格明确：升级流水线未实现时返回 **501**，不要伪造进度事件。
/// 先确认插件存在（404 优先），再诚实回 501——客户端据此知道"是功能没做",
/// 而不是"我的插件不见了"。
pub async fn upgrade_stream_unsupported(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Response, PluginError> {
    let plugin = owned_plugin(&state, &principal.user_id, &name).await?;
    Err(PluginError::NotImplemented(json!({
        "code": "upgrade_stream_unsupported",
        "name": plugin.name,
        "hint": "v1 没有插件升级流水线；用 POST /plugins/{name}/update 换清单",
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;
    use serde_json::json;

    #[test]
    fn limit_is_clamped() {
        assert_eq!(normalize_limit(None), DEFAULT_LIMIT);
        assert_eq!(normalize_limit(Some(0)), 1);
        assert_eq!(normalize_limit(Some(9999)), MAX_LIMIT);
    }

    #[test]
    fn upload_envelope_rejects_missing_fields_and_bad_base64() {
        let err = decode_upload(UploadBody::default()).expect_err("缺 filename");
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);

        let err = decode_upload(UploadBody {
            filename: Some("a.json".to_owned()),
            content_base64: Some("***".to_owned()),
        })
        .expect_err("坏 base64");
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);

        // 未填充的 base64 也应接受。
        let (name, decoded) = decode_upload(UploadBody {
            filename: Some(" a.json ".to_owned()),
            content_base64: Some(
                STANDARD
                    .encode(b"{\"a\":1}")
                    .trim_end_matches('=')
                    .to_owned(),
            ),
        })
        .expect("未填充 base64");
        assert_eq!(name, "a.json");
        assert_eq!(decoded, b"{\"a\":1}");
    }

    #[test]
    fn oversized_upload_is_413() {
        let content = vec![b'a'; MAX_UPLOAD_BYTES + 1];
        let err = decode_upload(UploadBody {
            filename: Some("big.json".to_owned()),
            content_base64: Some(STANDARD.encode(&content)),
        })
        .expect_err("超限");
        assert_eq!(err.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[test]
    fn manifest_errors_become_invalid_manifest_with_a_field() {
        let err = parse_manifest(b"{\"name\":\"x\"}").expect_err("缺 version");
        let detail = err.detail_json();
        assert_eq!(detail["code"], "invalid_manifest");
        assert_eq!(detail["field"], "version");
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
    }

    #[test]
    fn tool_names_are_prefixed_in_the_view() {
        let manifest = PluginManifest::parse(&json!({
            "name": "market-brief",
            "version": "1.0.0",
            "tools": [{"name": "run", "description": "d", "parameters": {"type": "object"}}]
        }))
        .expect("合法清单");
        let plugin = Plugin {
            id: uuid::Uuid::now_v7(),
            user_id: "user-alice".to_owned(),
            workspace_id: None,
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            description: None,
            manifest,
            enabled: true,
            installed_at: "now".to_owned(),
            updated_at: "now".to_owned(),
        };
        let view = PluginView::of(&plugin);
        assert_eq!(view.tools[0].tool_name, "plugin__market-brief__run");
        assert!(!view.requires_approval);
    }
}
