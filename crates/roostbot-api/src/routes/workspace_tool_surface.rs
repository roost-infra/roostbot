//! 工作区级工具面配置的 HTTP 形状（ADR 0032，issue #193）。
//!
//! 两条：
//! - `GET /api/v1/workspaces/{workspace_id}/tool-surface` → 当前配置（没配过 = 默认）；
//! - `PUT /api/v1/workspaces/{workspace_id}/tool-surface` → 整份覆盖，返回写入后的配置。
//!
//! 生效时机：**下一回合**。配置只在回合装配时读一次（`crate::tool_surface`），
//! 所以运行中的回合不受影响，历史 system 提示词也不会被重写（与 skills 的追加
//! 语义一致）。
//!
//! 校验（写入时，全部 400 + 稳定 `detail.code`）：
//! | code | 含义 |
//! |---|---|
//! | `unknown_tool` | `enabled_tools` / `disabled_tools` 里有工作区看不到的名字 |
//! | `unknown_mcp_server` | `enabled_mcp_servers` 里有工作区看不到的 server |
//! | `tool_conflict` | 同一个名字同时在黑白名单里 |
//! | `unknown_exposure_mode` | `tool_exposure_mode` 不是 `detailed` / `compact` |
//! | `name_too_long` / `too_many_names` / `invalid_body` | 形状问题 |
//!
//! 归属：不是自己的工作区 → 404（与所有工作区接口同一口径，不泄露存在性）。
//!
//! **没有 UI**：`apps/web` 不动（前端是契约）。这里是纯后端形状，将来接前端时
//! 直接消费这个响应体即可。

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as AxumPath, State};
use axum::http::Method;
use axum::routing::{get, put};
use roostbot_core::WorkspaceId;
use roostbot_protocol::tool_surface::{ToolExposureMode, WorkspaceToolSettings};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::workspaces::workspace_for;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/tool-surface",
        || get(get_tool_surface),
    ),
    route(
        Method::PUT,
        "/api/v1/workspaces/{workspace_id}/tool-surface",
        || put(set_tool_surface),
    ),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 响应体：配置的字段**平铺**在顶层，外加 `workspace_id`（前端拿它对齐请求）。
///
/// 平铺是刻意的：PUT 的请求体就是这几个字段，GET 回来的形状与它一致，客户端不用
/// 记两套嵌套。
#[derive(Debug, Clone, Serialize)]
pub struct ToolSurfaceView {
    pub workspace_id: WorkspaceId,
    #[serde(flatten)]
    pub settings: WorkspaceToolSettings,
}

impl ToolSurfaceView {
    fn of(workspace_id: WorkspaceId, settings: WorkspaceToolSettings) -> Self {
        Self {
            workspace_id,
            settings,
        }
    }
}

/// PUT 的请求体。
///
/// 全部可选（缺省 = 默认值），因为"只想关一个工具"不该被迫把其他字段抄一遍；
/// `tool_exposure_mode` 收成字符串再由我们自己解析，为的是给未知取值一个
/// **稳定的 400**，而不是 serde 的通用报错。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct SettingsBody {
    enabled_tools: Vec<String>,
    disabled_tools: Vec<String>,
    enabled_mcp_servers: Vec<String>,
    tool_exposure_mode: Option<String>,
}

/// `GET /api/v1/workspaces/{workspace_id}/tool-surface`
pub async fn get_tool_surface(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
) -> Result<Json<ToolSurfaceView>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let settings = state.stores.workspace.tool_settings(workspace.id).await?;
    Ok(Json(ToolSurfaceView::of(workspace.id, settings)))
}

/// `PUT /api/v1/workspaces/{workspace_id}/tool-surface`
pub async fn set_tool_surface(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Json<ToolSurfaceView>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    // 提取失败（截断的 JSON / Content-Type 不对）也走统一错误体：axum 默认回纯文本
    // 400/415，前端只读 `body.detail.message`，会退化成「HTTP error! status: …」。
    let Json(body) = body.map_err(|err| {
        ApiError::bad_request_with(json!({
            "code": "invalid_body",
            "message": format!("工具面配置不是合法 JSON: {}", err.body_text()),
        }))
    })?;
    let body: SettingsBody = serde_json::from_value(body).map_err(|err| {
        ApiError::bad_request_with(json!({
            "code": "invalid_body",
            "message": format!("工具面配置形状不对: {err}"),
        }))
    })?;
    let mut settings = WorkspaceToolSettings {
        enabled_tools: body.enabled_tools,
        disabled_tools: body.disabled_tools,
        enabled_mcp_servers: body.enabled_mcp_servers,
        tool_exposure_mode: match body.tool_exposure_mode.as_deref() {
            None => ToolExposureMode::Detailed,
            Some(raw) => ToolExposureMode::parse(raw).ok_or_else(|| {
                ApiError::bad_request_with(json!({
                    "code": "unknown_exposure_mode",
                    "message": format!("tool_exposure_mode 未知: {raw}（只支持 detailed / compact）"),
                    "value": raw,
                }))
            })?,
        },
    };
    // 未知名 / 冲突在写入时挡住：写错了却表现成"工具面里少了几个工具"，没人能定位。
    let known =
        crate::tool_surface::known_surface(&state, workspace.id, &workspace.owner_id).await?;
    crate::tool_surface::validate(&mut settings, &known)?;
    let stored = state
        .stores
        .workspace
        .set_tool_settings(workspace.id, settings)
        .await?;
    tracing::info!(
        workspace_id = %workspace.id,
        enabled = stored.enabled_tools.len(),
        disabled = stored.disabled_tools.len(),
        servers = stored.enabled_mcp_servers.len(),
        exposure = stored.tool_exposure_mode.as_str(),
        "工作区工具面配置已更新（下一回合生效）"
    );
    Ok(Json(ToolSurfaceView::of(workspace.id, stored)))
}
