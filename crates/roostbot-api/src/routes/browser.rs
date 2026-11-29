//! 浏览器的 3 条 HTTP 路由（前端 `apps/web/.../utils/api/sandbox.ts` 已在调用）。
//!
//! | 路由 | 请求 | 响应 |
//! |---|---|---|
//! | `POST .../sandbox/browser-view` | `{start?}` | `BrowserViewAnswer`：`{state}` / `{state:"running", url}` |
//! | `POST .../sandbox/browser-control` | `{holder, action: take\|renew\|release, releases?}` | `{held}` |
//! | `POST .../sandbox/browser-navigate` | `{holder?, action: open\|back\|forward\|reload, url?}` | `{done, reason?}` |
//!
//! 三条边界：
//! 1. **归属**：工作区必须是当前用户的（`workspace_for`：不存在与无权查看都 404）；
//! 2. **没有浏览器就是 501 `browser_unavailable`**：不伪造观看地址、不假装导航成功；
//! 3. **出口策略在控制面先判一次**（`browser_policy::check_browser_egress`）：拒绝
//!    回 400 `browser_egress_denied`，理由用稳定字符串，不把地址回显给前端。
//!
//! 形状以**前端类型为准**（设计文档 §7）：`browser-control` 不是 `{role}`，
//! `browser-navigate` 也不只是 `{url}`——前端的 `take/renew/release` 与
//! `open/back/forward/reload` 才是这一批要满足的契约。
//!
//! # 导航历史：back / forward / reload
//!
//! Playwright MCP 0.0.86 没有稳定的 `browser_navigate_back` / `..._forward`
//! 动作（`docs/design/browser.md` §10），所以这三个动作由控制面把
//! [`crate::browser_history`] 里的 URL 栈翻成一个普通的 `browser_navigate`：
//!
//! - `open` 成功 → 记入历史（同一地址不重复入栈；前向分支被截断）；
//! - `back` / `forward` → 取相邻项作为目标地址，成功后才移动游标；
//! - `reload` → 重新导航当前项；**表单状态 / POST 重放不被保留**，文档已写明；
//! - 空历史 / 到边界 → **409**（`browser_no_history` / `browser_history_boundary`），
//!   不静默什么都不做；`history` 字段随成功 / 页面层失败一起回给前端，用于按钮状态。
//!
//! 历史是**控制面发起的导航**日志：agent 直接走 MCP `browser_navigate` 的跳转
//! 不在栈里（见 `browser_history` 模块文档的已知限制）。

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::Method;
use axum::routing::post;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::browser::{BrowserCtx, BrowserError, BrowserRuntime, BrowserView, ControlRole};
use crate::browser_egress::EgressSource;
use crate::browser_history::{HistoryAction, HistoryError, HistoryState, NavigationTarget};
use crate::browser_lease::{ControlKind, TakeOutcome};
use crate::error::ApiError;
use crate::routes::workspaces::workspace_for;
use crate::routes::{Module, Route, route};
use crate::state::AppState;
use roostbot_core::WorkspaceId;

pub const ROUTES: &[Route] = &[
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/sandbox/browser-view",
        || post(browser_view),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/sandbox/browser-control",
        || post(browser_control),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/sandbox/browser-navigate",
        || post(browser_navigate),
    ),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// `POST .../sandbox/browser-view` 的请求体；前端只在 `start` 时带这个键。
#[derive(Debug, Default, Deserialize)]
pub struct ViewBody {
    #[serde(default)]
    pub start: bool,
}

/// `POST .../sandbox/browser-control` 的请求体（字段照 `setBrowserControl`）。
#[derive(Debug, Deserialize)]
pub struct ControlBody {
    /// 前端连接 id（一次观看/操作会话）。
    pub holder: String,
    /// `take` | `renew` | `release`。
    pub action: String,
    /// 交还时声明"这些按键/鼠标没送达"（前端 `BrowserRelease`）。本批接住但不用：
    /// 输入回传在帧流批次一起做。
    #[serde(default)]
    pub releases: Vec<Value>,
}

/// `POST .../sandbox/browser-navigate` 的请求体（字段照 `navigateBrowser`）。
#[derive(Debug, Deserialize)]
pub struct NavigateBody {
    /// 持有者；**前端总带**。缺省 = agent 的动手命令（见 handler 的仲裁说明）。
    #[serde(default)]
    pub holder: Option<String>,
    /// `open` | `back` | `forward` | `reload`；缺省时按 `open` 处理（兼容任务书的
    /// `{url}` 形状，不改变前端语义）。
    #[serde(default)]
    pub action: Option<String>,
    /// 只在 `open` 时使用。
    #[serde(default)]
    pub url: Option<String>,
}

// ------------------------------------------------------------------ view

/// `POST .../sandbox/browser-view`
pub async fn browser_view(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw_workspace_id): AxumPath<String>,
    body: Option<Json<ViewBody>>,
) -> Result<Json<BrowserView>, ApiError> {
    let workspace = workspace_for(&state, &principal, &raw_workspace_id).await?;
    state.browser_lease.sweep();
    let runtime = runtime(&state)?;
    let start = body.is_some_and(|Json(body)| body.start);
    let ctx = BrowserCtx::new(workspace.id, &principal.user_id, start);
    runtime
        .view(&ctx)
        .await
        .map(Json)
        .map_err(|err| api_error(&err))
}

// ------------------------------------------------------------------ control

/// `POST .../sandbox/browser-control`
///
/// `take` 会先把浏览器拉起来（人要看页面），再拿租约；拿不到租约的只有 agent
/// （人优先），所以前端这条路由**总是** `held: true`——`renew` / `release` 才
/// 可能回答 `false`（租约过期 / 已经不是你持有）。
pub async fn browser_control(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw_workspace_id): AxumPath<String>,
    Json(body): Json<ControlBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &raw_workspace_id).await?;
    let runtime = runtime(&state)?;
    state.browser_lease.sweep();

    let holder = body.holder.trim();
    if holder.is_empty() {
        return Err(ApiError::bad_request_with(json!({
            "code": "browser_invalid_holder",
            "message": "holder 不能是空串",
        })));
    }
    let action = body.action.trim().to_ascii_lowercase();
    match action.as_str() {
        "take" => {
            let ctx = BrowserCtx::new(workspace.id, &principal.user_id, false);
            runtime
                .control(&ctx, ControlRole::Control)
                .await
                .map_err(|err| api_error(&err))?;
            match state
                .browser_lease
                .take(workspace.id, holder, ControlKind::Human)
            {
                TakeOutcome::Granted | TakeOutcome::TakenOver { .. } => {
                    Ok(Json(json!({ "held": true })))
                }
                TakeOutcome::Refused(reason) => {
                    // 人的 take 不会走到这里（人优先）；保留分支让 agent 侧复用
                    // 同一套状态时行为一致。
                    Err(ApiError::conflict_with(json!({
                        "code": "browser_held_by_human",
                        "message": "页面正被人持有；agent 不能抢",
                        "reason": reason,
                    })))
                }
            }
        }
        "renew" => Ok(Json(json!({
            "held": state.browser_lease.renew(workspace.id, holder),
        }))),
        "release" => {
            // 契约：交还后一律回 `false`（前端据此落到"没持有"）。
            let released = state.browser_lease.release(workspace.id, holder);
            if !released {
                tracing::debug!(
                    workspace_id = %workspace.id,
                    %holder,
                    "release 时租约已不属于这个 holder（过期 / 被抢）"
                );
            }
            if !body.releases.is_empty() {
                tracing::debug!(
                    workspace_id = %workspace.id,
                    keys = body.releases.len(),
                    "releases 本批只接住：输入回传在帧流批次一起做"
                );
            }
            Ok(Json(json!({ "held": false })))
        }
        other => Err(ApiError::bad_request_with(json!({
            "code": "browser_invalid_action",
            "action": other,
            "allowed": ["take", "renew", "release"],
        }))),
    }
}

// ------------------------------------------------------------------ navigate

/// `POST .../sandbox/browser-navigate`
///
/// # 谁能动页面
///
/// - `holder` 是当前持有者 → 放行；
/// - `holder` 不是当前持有者（过期 / 被抢）→ 200 `{done:false, reason:"not_held"}`，
///   前端据此把控制位落回 `none`；
/// - **没有 `holder`** = agent 的动手命令：人持有时 **409 `browser_held_by_human`**，
///   没人持有（或 agent 自己持有）时放行。
///
/// 租约确认之后才解析历史：`back` / `forward` / `reload` 没有目标时回
/// **409**（`browser_no_history` / `browser_history_boundary`），码、动作与当前
/// 历史都在 `detail` 里（前端据此提示并刷新按钮）。导航成功 / 页面层失败用 200
/// 正文回答，并带上最新的 `history`。
pub async fn browser_navigate(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw_workspace_id): AxumPath<String>,
    Json(body): Json<NavigateBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &raw_workspace_id).await?;
    let runtime = runtime(&state)?;
    state.browser_lease.sweep();

    let action = body
        .action
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .filter(|action| !action.is_empty())
        .unwrap_or_else(|| "open".to_owned());
    // `open` 的地址校验仍在租约之前（400 先于 200/409，与旧契约一致）；
    // back / forward / reload 的目标来自控制面历史，在租约确认之后才解析。
    let resolved = match action.as_str() {
        "open" => ResolvedAction::Open(validate_open_url(
            &state,
            body.url.as_deref().unwrap_or_default(),
        )?),
        "back" => ResolvedAction::History(HistoryAction::Back),
        "forward" => ResolvedAction::History(HistoryAction::Forward),
        "reload" => ResolvedAction::History(HistoryAction::Reload),
        other => {
            return Err(ApiError::bad_request_with(json!({
                "code": "browser_invalid_action",
                "action": other,
                "allowed": ["open", "back", "forward", "reload"],
            })));
        }
    };

    let holder = body
        .holder
        .as_deref()
        .map(str::trim)
        .filter(|holder| !holder.is_empty());
    match holder {
        Some(holder) => {
            if !state.browser_lease.is_holder(workspace.id, holder) {
                return Ok(Json(json!({ "done": false, "reason": "not_held" })));
            }
        }
        None => {
            // agent 的动手命令：人正持有页面时什么都不做。
            if state.browser_lease.held_by_human(workspace.id) {
                return Err(ApiError::conflict_with(json!({
                    "code": "browser_held_by_human",
                    "message": "页面正被人持有；agent 不能导航",
                    "hint": "等人交还控制权（或人自己操作页面）",
                })));
            }
        }
    }

    let (url, target): (String, Option<NavigationTarget>) = match resolved {
        ResolvedAction::Open(url) => (url, None),
        ResolvedAction::History(action) => {
            let target = state
                .browser_history
                .begin(workspace.id, action)
                .map_err(|err| {
                    history_error(err, action, &state.browser_history.state(workspace.id))
                })?;
            // 历史里只会有当初通过校验的地址；再判一次（出口策略可能已经变了）。
            let url = validate_open_url(&state, &target.url)?;
            (url, Some(target))
        }
    };

    let ctx = BrowserCtx::new(workspace.id, &principal.user_id, false);
    match runtime.navigate(&ctx, &url).await {
        Ok(()) => {
            match target {
                Some(target) => state.browser_history.commit(workspace.id, &target),
                None => state.browser_history.record_open(workspace.id, &url),
            }
            Ok(Json(json!({
                "done": true,
                "history": state.browser_history.state(workspace.id),
            })))
        }
        // 这三个是**页面层面**的"没做成"，照前端 `BrowserNavigateRefusal` 用 200
        // 正文回答（vs 501/503 的"这个部署没有浏览器 / 传输炸了"）。
        Err(BrowserError::NotRunning) => Ok(page_refusal("not_running", &state, workspace.id)),
        Err(BrowserError::BadAddress(reason)) => {
            tracing::debug!(workspace_id = %workspace.id, %reason, "运行时不接受这个地址");
            Ok(page_refusal("bad_address", &state, workspace.id))
        }
        Err(BrowserError::Failed(reason)) => {
            tracing::debug!(workspace_id = %workspace.id, %reason, "导航失败");
            Ok(page_refusal("failed", &state, workspace.id))
        }
        Err(err) => Err(api_error(&err)),
    }
}

/// `browser-navigate` 解析后的动作：要么是一个已经校验过的 open 地址，要么是一个
/// 需要从历史里取目标的 step。
enum ResolvedAction {
    Open(String),
    History(HistoryAction),
}

/// 页面层面的"没做成"：200 正文 + `done:false`，并带上当前历史（前端据此更新按钮）。
fn page_refusal(reason: &str, state: &AppState, workspace_id: WorkspaceId) -> Json<Value> {
    Json(json!({
        "done": false,
        "reason": reason,
        "history": state.browser_history.state(workspace_id),
    }))
}

/// 空历史 / 边界的 409：码 + 动作 + 当前历史，前端能直接显示并刷新按钮状态。
fn history_error(err: HistoryError, action: HistoryAction, history: &HistoryState) -> ApiError {
    ApiError::conflict_with(json!({
        "code": err.code(),
        "message": err.message(action),
        "action": action.as_str(),
        "history": history,
    }))
}

/// 只接受 `http`/`https`，且先过控制面的出口判定。
///
/// 判定顺序：解析 → scheme → 凭据 → host/port → 出口黑名单。**拒绝理由用稳定
/// 字符串**（`browser_policy::DENY_REASONS`），地址本身不回显（它可能带 token）。
fn validate_open_url(state: &AppState, raw: &str) -> Result<String, ApiError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(ApiError::bad_request_with(json!({
            "code": "browser_bad_address",
            "message": "open 必须带 url",
        })));
    }
    let parsed = url::Url::parse(raw).map_err(|err| {
        ApiError::bad_request_with(json!({
            "code": "browser_bad_address",
            "message": "不是合法 URL",
            "reason": err.to_string(),
        }))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ApiError::bad_request_with(json!({
            "code": "browser_bad_address",
            "message": "只允许 http / https",
            "scheme": parsed.scheme(),
        })));
    }
    // 凭据不进 URL：它会被日志、错误体、MCP 会话带走。
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ApiError::bad_request_with(json!({
            "code": "browser_bad_address",
            "message": "URL 里不允许带凭据",
        })));
    }
    let host = parsed.host_str().ok_or_else(|| {
        ApiError::bad_request_with(json!({
            "code": "browser_bad_address",
            "message": "URL 缺少 host",
        }))
    })?;
    let port = parsed.port_or_known_default().ok_or_else(|| {
        ApiError::bad_request_with(json!({
            "code": "browser_bad_address",
            "message": "URL 缺少端口",
        }))
    })?;
    // 出口判定 + 审计：拒绝记录进同一张表（与 WS 输入、出口代理共用）。
    if let Some(reason) = state
        .browser_egress
        .deny_navigation(EgressSource::Navigate, host, port)
    {
        return Err(ApiError::bad_request_with(json!({
            "code": "browser_egress_denied",
            "message": "浏览器出口策略拒绝了这个地址",
            "reason": reason,
        })));
    }
    Ok(parsed.to_string())
}

/// 运行时的 HTTP 错误映射：没有浏览器 = 501（能力不存在），其余 = 503（这次失败）。
pub(crate) fn api_error(err: &BrowserError) -> ApiError {
    let code = err.code();
    let message = err.to_string();
    if err.is_unavailable() {
        return ApiError::not_implemented_with(json!({
            "code": "browser_unavailable",
            "message": message,
            "hint": "配 ROOSTBOT_BROWSER_MCP_URL 与沙箱执行面后重启（docs/design/browser.md §5）",
        }));
    }
    ApiError::service_unavailable_with(json!({
        "code": code,
        "message": message,
    }))
}

/// 取运行时；没有就 501（**不是** 404：前端把 404 当"服务端还没有这些路由"）。
fn runtime(state: &AppState) -> Result<std::sync::Arc<dyn BrowserRuntime>, ApiError> {
    state.browser.clone().ok_or_else(|| {
        ApiError::not_implemented_with(json!({
            "code": "browser_unavailable",
            "message": "这个部署没有浏览器能力",
            "hint": "配 ROOSTBOT_BROWSER_MCP_URL 与沙箱执行面后重启（docs/design/browser.md §5）",
        }))
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use http_body_util::BodyExt;
    use roostbot_core::{Env, Settings, WorkspaceId};
    use roostbot_protocol::workspace::{Workspace, WorkspaceAccess, WorkspaceStatus};
    use serde_json::{Value, json};
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;
    use crate::browser::test_support::FakeBrowserRuntime;

    struct Reply {
        status: StatusCode,
        body: Vec<u8>,
    }

    impl Reply {
        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).unwrap_or(Value::Null)
        }
    }

    fn test_settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-browser-{}", Uuid::now_v7())),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn workspace(owner: &str) -> Workspace {
        Workspace {
            id: WorkspaceId::now(),
            owner_id: owner.to_owned(),
            name: "浏览器测试".to_owned(),
            description: None,
            access: WorkspaceAccess::WorkspaceWrite,
            computer_id: None,
            root_path: String::new(),
            dir_name: format!("ws-{}", Uuid::now_v7()),
            status: WorkspaceStatus::Ready,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    /// 内存存储 + 指定浏览器运行时 + 一个 `user-alice` 的工作区。
    async fn fixture(runtime: Option<Arc<dyn BrowserRuntime>>) -> (AppState, Workspace) {
        let mut builder = AppState::builder(test_settings(), None);
        builder = match runtime {
            Some(runtime) => builder.with_browser_runtime(runtime),
            None => builder.without_browser_runtime(),
        };
        let state = builder.build();
        let workspace = workspace("user-alice");
        state
            .stores
            .workspace
            .create(workspace.clone())
            .await
            .expect("建工作区");
        (state, workspace)
    }

    fn uri(workspace_id: &str, suffix: &str) -> String {
        format!("/api/v1/workspaces/{workspace_id}/sandbox/{suffix}")
    }

    async fn call(app: axum::Router, token: &str, uri: &str, body: Option<Value>) -> Reply {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"));
        let body = match body {
            Some(value) => {
                request = request.header("content-type", "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        let response = app
            .oneshot(request.body(body).expect("请求"))
            .await
            .expect("响应");
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("读体")
            .to_bytes()
            .to_vec();
        Reply { status, body }
    }

    fn keys(value: &Value) -> Vec<String> {
        let mut keys: Vec<String> = value
            .as_object()
            .map(|object| object.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        keys
    }

    /// `browser-control` take：前端拿租约（人优先，总是 `held:true`）。
    async fn take(app: axum::Router, workspace_id: &str, holder: &str) {
        let reply = call(
            app,
            "alice",
            &uri(workspace_id, "browser-control"),
            Some(json!({ "holder": holder, "action": "take" })),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.json());
        assert_eq!(reply.json(), json!({ "held": true }));
    }

    /// `browser-navigate`（alice 的身份）。
    async fn navigate(app: axum::Router, workspace_id: &str, body: Value) -> Reply {
        call(
            app,
            "alice",
            &uri(workspace_id, "browser-navigate"),
            Some(body),
        )
        .await
    }

    /// view 的响应与前端 `BrowserViewAnswer` 一致：running 恰好 `{state,url}`。
    #[tokio::test]
    async fn browser_view_matches_the_frontend_answer() {
        let fake = FakeBrowserRuntime::running("wss://view.example.com/b/tok");
        let (state, workspace) = fixture(Some(fake)).await;
        let app = crate::router::router(state);
        let reply = call(
            app.clone(),
            "alice",
            &uri(&workspace.id.to_string(), "browser-view"),
            Some(json!({})),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        let body = reply.json();
        assert_eq!(keys(&body), vec!["state", "url"]);
        assert_eq!(body["state"], json!("running"));
        assert_eq!(body["url"], json!("wss://view.example.com/b/tok"));
        // 没有 body 也可以（只看不启动）。
        let reply = call(
            app,
            "alice",
            &uri(&workspace.id.to_string(), "browser-view"),
            None,
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
    }

    /// 一个只有 `{state:"idle"}` 的答案：单位变体不带 `url` 键。
    #[tokio::test]
    async fn a_non_running_view_has_only_the_state() {
        let fake = FakeBrowserRuntime::idle();
        let (state, workspace) = fixture(Some(fake)).await;
        let reply = call(
            crate::router::router(state),
            "alice",
            &uri(&workspace.id.to_string(), "browser-view"),
            Some(json!({ "start": false })),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.json(), json!({ "state": "idle" }));
    }

    /// 没有浏览器运行时 → 501 `browser_unavailable`（三条路由一致）。
    #[tokio::test]
    async fn without_a_runtime_every_route_is_501() {
        let (state, workspace) = fixture(None).await;
        let app = crate::router::router(state);
        let id = workspace.id.to_string();
        for (suffix, body) in [
            ("browser-view", json!({})),
            (
                "browser-control",
                json!({ "holder": "h1", "action": "take" }),
            ),
            (
                "browser-navigate",
                json!({ "holder": "h1", "action": "open", "url": "https://example.com" }),
            ),
        ] {
            let reply = call(app.clone(), "alice", &uri(&id, suffix), Some(body)).await;
            assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED, "{suffix}");
            assert_eq!(reply.json()["detail"]["code"], json!("browser_unavailable"));
        }
    }

    /// 运行时说自己不可用 → 501（与"没有挂运行时"同一个码，不编观看地址）。
    #[tokio::test]
    async fn an_unavailable_runtime_is_501() {
        let (state, workspace) = fixture(Some(FakeBrowserRuntime::unavailable())).await;
        let app = crate::router::router(state);
        let id = workspace.id.to_string();
        for (suffix, body) in [
            ("browser-view", json!({ "start": true })),
            (
                "browser-control",
                json!({ "holder": "h1", "action": "take" }),
            ),
            (
                "browser-navigate",
                json!({ "action": "open", "url": "https://example.com" }),
            ),
        ] {
            let reply = call(app.clone(), "alice", &uri(&id, suffix), Some(body)).await;
            assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED, "{suffix}");
            assert_eq!(reply.json()["detail"]["code"], json!("browser_unavailable"));
        }
    }

    /// 别人的工作区与不存在的 id 都是 404（不泄露存在性）。
    #[tokio::test]
    async fn workspace_ownership_is_404() {
        let (state, _workspace) = fixture(Some(FakeBrowserRuntime::idle())).await;
        let app = crate::router::router(state);
        // 不属于 alice 的工作区。
        let other = workspace("user-bob");
        let reply = call(
            app.clone(),
            "alice",
            &uri(&other.id.to_string(), "browser-view"),
            Some(json!({})),
        )
        .await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        // 完全不存在的 id。
        let reply = call(
            app,
            "alice",
            &uri(&WorkspaceId::now().to_string(), "browser-view"),
            Some(json!({})),
        )
        .await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
    }

    /// take → renew → release 的 `{held}` 语义；take 会把浏览器拉起来。
    #[tokio::test]
    async fn control_takes_renews_and_releases_the_hold() {
        let fake = FakeBrowserRuntime::running("wss://view.example.com/b/tok");
        let (state, workspace) = fixture(Some(fake.clone() as Arc<dyn BrowserRuntime>)).await;
        let lease = Arc::clone(&state.browser_lease);
        let app = crate::router::router(state);
        let id = workspace.id.to_string();

        let taken = call(
            app.clone(),
            "alice",
            &uri(&id, "browser-control"),
            Some(json!({ "holder": "h1", "action": "take" })),
        )
        .await;
        assert_eq!(taken.status, StatusCode::OK);
        assert_eq!(taken.json(), json!({ "held": true }));
        assert_eq!(fake.control_calls(), vec![ControlRole::Control]);
        assert!(lease.is_holder(workspace.id, "h1"));

        let renewed = call(
            app.clone(),
            "alice",
            &uri(&id, "browser-control"),
            Some(json!({ "holder": "h1", "action": "renew" })),
        )
        .await;
        assert_eq!(renewed.json(), json!({ "held": true }));

        let released = call(
            app.clone(),
            "alice",
            &uri(&id, "browser-control"),
            Some(json!({ "holder": "h1", "action": "release", "releases": [{ "key": "Enter" }] })),
        )
        .await;
        assert_eq!(released.json(), json!({ "held": false }));
        assert!(!lease.is_holder(workspace.id, "h1"));
    }

    /// 持有者导航 → `{done:true}`；没有持有 → `{done:false, reason:"not_held"}`。
    #[tokio::test]
    async fn navigating_needs_the_hold() {
        let fake = FakeBrowserRuntime::running("wss://view.example.com/b/tok");
        let (state, workspace) = fixture(Some(fake.clone() as Arc<dyn BrowserRuntime>)).await;
        let app = crate::router::router(state);
        let id = workspace.id.to_string();

        // 先 take。
        call(
            app.clone(),
            "alice",
            &uri(&id, "browser-control"),
            Some(json!({ "holder": "h1", "action": "take" })),
        )
        .await;
        let navigated = call(
            app.clone(),
            "alice",
            &uri(&id, "browser-navigate"),
            Some(json!({ "holder": "h1", "action": "open", "url": "https://example.com/a?b=1#c" })),
        )
        .await;
        assert_eq!(
            navigated.status,
            StatusCode::OK,
            "body = {}",
            navigated.json()
        );
        let body = navigated.json();
        assert_eq!(body["done"], json!(true));
        assert_eq!(
            body["history"],
            json!({
                "index": 0,
                "length": 1,
                "url": "https://example.com/a?b=1#c",
                "can_go_back": false,
                "can_go_forward": false,
            })
        );
        assert_eq!(
            fake.navigations(),
            vec!["https://example.com/a?b=1#c".to_owned()]
        );

        // 换个 holder（或租约已过期）→ not_held，前端据此落回 none。
        let lapsed = call(
            app.clone(),
            "alice",
            &uri(&id, "browser-navigate"),
            Some(json!({ "holder": "h2", "action": "open", "url": "https://example.com" })),
        )
        .await;
        assert_eq!(lapsed.status, StatusCode::OK);
        assert_eq!(
            lapsed.json(),
            json!({ "done": false, "reason": "not_held" })
        );
        assert_eq!(fake.navigations().len(), 1, "not_held 不该调运行时");
    }

    /// 人持有时 agent 的导航（不带 holder）→ 409 `browser_held_by_human`，什么都不做。
    #[tokio::test]
    async fn a_human_hold_refuses_the_agents_navigation() {
        let fake = FakeBrowserRuntime::running("wss://view.example.com/b/tok");
        let (state, workspace) = fixture(Some(fake.clone() as Arc<dyn BrowserRuntime>)).await;
        let app = crate::router::router(state);
        let id = workspace.id.to_string();

        call(
            app.clone(),
            "alice",
            &uri(&id, "browser-control"),
            Some(json!({ "holder": "h1", "action": "take" })),
        )
        .await;
        let refused = call(
            app.clone(),
            "alice",
            &uri(&id, "browser-navigate"),
            Some(json!({ "action": "open", "url": "https://example.com" })),
        )
        .await;
        assert_eq!(refused.status, StatusCode::CONFLICT);
        assert_eq!(
            refused.json()["detail"]["code"],
            json!("browser_held_by_human")
        );
        assert!(fake.navigations().is_empty(), "拒绝的导航不该执行");

        // 交还之后 agent 可以导航。
        call(
            app.clone(),
            "alice",
            &uri(&id, "browser-control"),
            Some(json!({ "holder": "h1", "action": "release" })),
        )
        .await;
        let allowed = call(
            app,
            "alice",
            &uri(&id, "browser-navigate"),
            Some(json!({ "url": "https://example.com" })),
        )
        .await;
        assert_eq!(allowed.status, StatusCode::OK);
        assert_eq!(allowed.json()["done"], json!(true));
    }

    /// 出口策略拒绝 → 400 `browser_egress_denied`（带稳定理由），不调运行时。
    #[tokio::test]
    async fn the_egress_policy_refuses_at_the_route() {
        let fake = FakeBrowserRuntime::running("wss://view.example.com/b/tok");
        let (state, workspace) = fixture(Some(fake.clone() as Arc<dyn BrowserRuntime>)).await;
        let app = crate::router::router(state);
        let id = workspace.id.to_string();
        for (url, reason) in [
            ("http://169.254.169.254/latest/meta-data", "cloud_metadata"),
            (
                "http://metadata.google.internal/computeMetadata/v1",
                "cloud_metadata",
            ),
            ("http://10.0.0.5/admin", "private_network"),
            ("http://127.0.0.1:9225/", "service_port"),
            ("http://localhost:9999/", "loopback_port_not_allowed"),
        ] {
            let reply = call(
                app.clone(),
                "alice",
                &uri(&id, "browser-navigate"),
                Some(json!({ "url": url })),
            )
            .await;
            assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{url}");
            assert_eq!(
                reply.json()["detail"]["code"],
                json!("browser_egress_denied"),
                "{url}"
            );
            assert_eq!(reply.json()["detail"]["reason"], json!(reason), "{url}");
        }
        assert!(fake.navigations().is_empty());
    }

    /// 非 http(s) / 带凭据 / 空地址 → 400 `browser_bad_address`。
    #[tokio::test]
    async fn only_web_addresses_are_opened() {
        let (state, workspace) = fixture(Some(FakeBrowserRuntime::idle())).await;
        let app = crate::router::router(state);
        let id = workspace.id.to_string();
        for url in [
            "",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ftp://example.com/x",
            "http://user:pass@example.com/",
        ] {
            let reply = call(
                app.clone(),
                "alice",
                &uri(&id, "browser-navigate"),
                Some(json!({ "url": url })),
            )
            .await;
            assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{url:?}");
            assert_eq!(
                reply.json()["detail"]["code"],
                json!("browser_bad_address"),
                "{url:?}"
            );
        }
    }

    /// back / forward 在历史栈上来回，每次都用 `browser_navigate` 打到目标地址。
    #[tokio::test]
    async fn back_and_forward_walk_the_recorded_history() {
        let fake = FakeBrowserRuntime::running("wss://view.example.com/b/tok");
        let (state, workspace) = fixture(Some(fake.clone() as Arc<dyn BrowserRuntime>)).await;
        let app = crate::router::router(state);
        let id = workspace.id.to_string();
        take(app.clone(), &id, "h1").await;

        for url in ["https://a.example/", "https://b.example/"] {
            let reply = navigate(
                app.clone(),
                &id,
                json!({ "holder": "h1", "action": "open", "url": url }),
            )
            .await;
            assert_eq!(reply.status, StatusCode::OK, "{}", reply.json());
        }
        assert_eq!(
            fake.navigations(),
            vec![
                "https://a.example/".to_owned(),
                "https://b.example/".to_owned()
            ]
        );

        let back = navigate(
            app.clone(),
            &id,
            json!({ "holder": "h1", "action": "back" }),
        )
        .await;
        assert_eq!(back.status, StatusCode::OK, "{}", back.json());
        let body = back.json();
        assert_eq!(body["done"], json!(true));
        assert_eq!(body["history"]["index"], json!(0));
        assert_eq!(body["history"]["url"], json!("https://a.example/"));
        assert_eq!(body["history"]["can_go_back"], json!(false));
        assert_eq!(body["history"]["can_go_forward"], json!(true));
        assert_eq!(
            fake.navigations(),
            vec![
                "https://a.example/".to_owned(),
                "https://b.example/".to_owned(),
                "https://a.example/".to_owned(),
            ]
        );

        let forward = navigate(
            app.clone(),
            &id,
            json!({ "holder": "h1", "action": "forward" }),
        )
        .await;
        assert_eq!(forward.status, StatusCode::OK, "{}", forward.json());
        let body = forward.json();
        assert_eq!(body["history"]["index"], json!(1));
        assert_eq!(body["history"]["url"], json!("https://b.example/"));
        assert_eq!(body["history"]["can_go_back"], json!(true));
        assert_eq!(body["history"]["can_go_forward"], json!(false));
        assert_eq!(
            fake.navigations(),
            vec![
                "https://a.example/".to_owned(),
                "https://b.example/".to_owned(),
                "https://a.example/".to_owned(),
                "https://b.example/".to_owned(),
            ]
        );
    }

    /// reload 把当前项再导航一次，不移动游标、不新增条目。
    #[tokio::test]
    async fn reload_reopens_the_current_page() {
        let fake = FakeBrowserRuntime::running("wss://view.example.com/b/tok");
        let (state, workspace) = fixture(Some(fake.clone() as Arc<dyn BrowserRuntime>)).await;
        let app = crate::router::router(state);
        let id = workspace.id.to_string();
        take(app.clone(), &id, "h1").await;

        for url in ["https://a.example/", "https://b.example/"] {
            navigate(
                app.clone(),
                &id,
                json!({ "holder": "h1", "action": "open", "url": url }),
            )
            .await;
        }
        let reload = navigate(
            app.clone(),
            &id,
            json!({ "holder": "h1", "action": "reload" }),
        )
        .await;
        assert_eq!(reload.status, StatusCode::OK, "{}", reload.json());
        let body = reload.json();
        assert_eq!(body["done"], json!(true));
        assert_eq!(body["history"]["index"], json!(1));
        assert_eq!(body["history"]["length"], json!(2));
        assert_eq!(body["history"]["url"], json!("https://b.example/"));
        assert_eq!(
            fake.navigations(),
            vec![
                "https://a.example/".to_owned(),
                "https://b.example/".to_owned(),
                "https://b.example/".to_owned(),
            ]
        );
    }

    /// back 之后 open 新地址：前向分支被截断，随后 back 到的是新分支的前一项。
    #[tokio::test]
    async fn an_open_after_back_truncates_the_forward_branch() {
        let fake = FakeBrowserRuntime::running("wss://view.example.com/b/tok");
        let (state, workspace) = fixture(Some(fake.clone() as Arc<dyn BrowserRuntime>)).await;
        let app = crate::router::router(state);
        let id = workspace.id.to_string();
        take(app.clone(), &id, "h1").await;

        for url in ["https://a.example/", "https://b.example/"] {
            navigate(
                app.clone(),
                &id,
                json!({ "holder": "h1", "action": "open", "url": url }),
            )
            .await;
        }
        navigate(
            app.clone(),
            &id,
            json!({ "holder": "h1", "action": "back" }),
        )
        .await;
        let opened = navigate(
            app.clone(),
            &id,
            json!({ "holder": "h1", "action": "open", "url": "https://c.example/" }),
        )
        .await;
        let body = opened.json();
        assert_eq!(body["history"]["length"], json!(2));
        assert_eq!(body["history"]["index"], json!(1));
        assert_eq!(body["history"]["url"], json!("https://c.example/"));
        assert_eq!(body["history"]["can_go_forward"], json!(false));

        let back = navigate(
            app.clone(),
            &id,
            json!({ "holder": "h1", "action": "back" }),
        )
        .await;
        assert_eq!(back.json()["history"]["url"], json!("https://a.example/"));
    }

    /// 空历史：三个动作都是 409 `browser_no_history`，不调运行时、不静默。
    #[tokio::test]
    async fn an_empty_history_is_409() {
        let fake = FakeBrowserRuntime::running("wss://view.example.com/b/tok");
        let (state, workspace) = fixture(Some(fake.clone() as Arc<dyn BrowserRuntime>)).await;
        let app = crate::router::router(state);
        let id = workspace.id.to_string();
        for action in ["back", "forward", "reload"] {
            // agent 身份（不带 holder）：没有人的租约也可以动页面，直接落到历史判定。
            let reply = navigate(app.clone(), &id, json!({ "action": action })).await;
            assert_eq!(reply.status, StatusCode::CONFLICT, "{action}");
            let body = reply.json();
            assert_eq!(
                body["detail"]["code"],
                json!("browser_no_history"),
                "{action}"
            );
            assert_eq!(body["detail"]["action"], json!(action));
            assert_eq!(body["detail"]["history"]["length"], json!(0));
        }
        assert!(fake.navigations().is_empty(), "没有目标就不该调运行时");
    }

    /// 到边界：back 在第一条 / forward 在最后一条 → 409 `browser_history_boundary`。
    #[tokio::test]
    async fn the_ends_of_the_history_are_409() {
        let fake = FakeBrowserRuntime::running("wss://view.example.com/b/tok");
        let (state, workspace) = fixture(Some(fake.clone() as Arc<dyn BrowserRuntime>)).await;
        let app = crate::router::router(state);
        let id = workspace.id.to_string();
        // agent 身份打开一页（没有 holder 也可以动页面）。
        navigate(
            app.clone(),
            &id,
            json!({ "action": "open", "url": "https://a.example/" }),
        )
        .await;
        let back = navigate(app.clone(), &id, json!({ "action": "back" })).await;
        assert_eq!(back.status, StatusCode::CONFLICT, "{}", back.json());
        assert_eq!(
            back.json()["detail"]["code"],
            json!("browser_history_boundary")
        );
        assert_eq!(back.json()["detail"]["action"], json!("back"));

        let forward = navigate(app.clone(), &id, json!({ "action": "forward" })).await;
        assert_eq!(forward.status, StatusCode::CONFLICT, "{}", forward.json());
        assert_eq!(
            forward.json()["detail"]["code"],
            json!("browser_history_boundary")
        );
        assert_eq!(
            forward.json()["detail"]["history"]["can_go_forward"],
            json!(false)
        );
        assert_eq!(
            fake.navigations(),
            vec!["https://a.example/".to_owned()],
            "边界拒绝不该再导航"
        );
    }

    /// 未知 action / 空 holder 是 400，不是 500。
    #[tokio::test]
    async fn bad_inputs_are_400() {
        let (state, workspace) = fixture(Some(FakeBrowserRuntime::idle())).await;
        let app = crate::router::router(state);
        let id = workspace.id.to_string();
        let reply = call(
            app.clone(),
            "alice",
            &uri(&id, "browser-control"),
            Some(json!({ "holder": "h1", "action": "steal" })),
        )
        .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(
            reply.json()["detail"]["code"],
            json!("browser_invalid_action")
        );
        let reply = call(
            app.clone(),
            "alice",
            &uri(&id, "browser-control"),
            Some(json!({ "holder": "  ", "action": "take" })),
        )
        .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(
            reply.json()["detail"]["code"],
            json!("browser_invalid_holder")
        );
    }
}
