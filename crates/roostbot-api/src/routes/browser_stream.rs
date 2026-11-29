//! 浏览器**帧流**：`GET /ws/v1/sandbox/{workspace_id}/browser` 与截图兜底。
//!
//! 设计见 `docs/design/browser.md` §7.1。两条通道看同一台浏览器、共用
//! [`crate::browser_frames::FrameSource`] 的缓存：
//!
//! ```text
//! WS  浏览器 --frame(--> 前端画布；前端 ack 之后才发下一帧（pacing=ack）
//!     前端 --input--> 校验 → ControlLease(必须持票) → MCP tools/call
//! REST POST .../sandbox/browser-screenshot --> 同一缓存的一帧（轮询兜底）
//! ```
//!
//! # 鉴权
//!
//! 浏览器 JS 不能给 WebSocket 设 `Authorization` 头，所以连接用**短期票据**
//! （`browser-view` 签发，5 分钟，绑 workspace + user，见
//! [`crate::browser_stream`]）。票据只授权**观看**；输入还要求 `holder` 是当前
//! `ControlLease` 的持有者——观看与动手是两条轴（文档 §3）。
//!
//! # 帧率与慢客户端
//!
//! 抓帧任务按 ≤2fps 往 [`LatestFrame`] 里放；发送任务按自己的速度取。发送被
//! 客户端背压拖慢时，槽里只留最新一帧（旧帧被覆盖并记 `skipped`）——宁可丢中间
//! 帧，也不积压内存、也不让画面越跑越旧。`pacing=ack` 时发送端等上一帧被确认
//! （最多 [`ACK_TIMEOUT`]），客户端**画完才要下一帧**。
//!
//! # 关闭清理
//!
//! 连接结束（正常关闭 / 网络断开 / 流错误）时：停抓帧与发送任务；如果这个连接的
//! `holder` 还持着租约就释放它——一个已经断开的观看页不该继续把 agent 挡在外面
//! （租约本身也会在 60 秒后过期，这里只是不等它）。缓存**不清**：REST 兜底与
//! 下一个观众还可以用最近一帧。

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use axum::Json;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, RawQuery, State};
use axum::http::Method;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use roostbot_core::WorkspaceId;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{Notify, mpsc, watch};

use crate::auth::Principal;
use crate::browser::{BrowserCtx, BrowserError, BrowserRuntime};
use crate::browser_egress::EgressSource;
use crate::browser_frames::{FRAME_CACHE_TTL, LatestFrame};
use crate::browser_history::HistoryAction;
use crate::browser_input::{
    BrowserInput, ClientMessage, InputLimiter, PageAction, parse_client_message,
};
use crate::browser_stream::{
    ACK_TIMEOUT, HEARTBEAT_INTERVAL, Pacing, StreamParams, decode_ticket, error_message,
    frame_message, tabs_message,
};
use crate::error::ApiError;
use crate::routes::browser::api_error;
use crate::routes::workspaces::workspace_for;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/ws/v1/sandbox/{workspace_id}/browser", || {
        get(browser_stream)
    }),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/sandbox/browser-screenshot",
        || post(browser_screenshot),
    ),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// WS 查询参数：票据 + 持有者（其余交给 [`StreamParams::parse`]）。
///
/// 手写解析而不是 `axum::extract::Query`：后者的拒绝是纯文本 400，会破
/// "错误体必须是 `{detail}`" 的契约；这里解析失败只会得到空票据 → 401。
#[derive(Debug, Default)]
pub struct StreamQuery {
    /// `browser-view` 签发的短期票据。
    pub ticket: String,
    /// 前端会话 id；输入必须由它持着租约。
    pub holder: Option<String>,
}

impl StreamQuery {
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        let mut query = Self::default();
        for (key, value) in url::form_urlencoded::parse(raw.as_bytes()) {
            match key.as_ref() {
                "ticket" => query.ticket = value.into_owned(),
                "holder" => {
                    query.holder =
                        Some(value.into_owned()).filter(|value| !value.trim().is_empty());
                }
                _ => {}
            }
        }
        query
    }
}

/// `POST .../sandbox/browser-screenshot` 的请求体。
#[derive(Debug, Default, Deserialize)]
pub struct ScreenshotBody {
    /// 允许顺手把浏览器拉起来（轮询默认不带）。
    #[serde(default)]
    pub start: bool,
}

// ------------------------------------------------------------------ WS

/// `GET /ws/v1/sandbox/{workspace_id}/browser`
///
/// 升级前把能拒绝的都拒绝掉（HTTP 401/404/501），**不在 WS 打开后才说不让看**：
/// 前端把失败的握手当作一次普通失败，`onclose` 不用区分原因。
pub async fn browser_stream(
    State(state): State<AppState>,
    AxumPath(raw_workspace_id): AxumPath<String>,
    RawQuery(raw_query): RawQuery,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let raw_query = raw_query.unwrap_or_default();
    let query = StreamQuery::parse(&raw_query);
    let workspace_id = raw_workspace_id
        .parse::<WorkspaceId>()
        .map_err(|_| ApiError::NotFound("工作区不存在".to_owned()))?;
    let claims = decode_ticket(state.secrets.as_ref(), &query.ticket)
        .map_err(|err| ApiError::Unauthorized(format!("{}: {}", err.code(), err)))?;
    if claims.workspace_id != workspace_id {
        return Err(ApiError::NotFound("工作区不存在".to_owned()));
    }
    let Some(workspace) = state.stores.workspace.get(workspace_id).await? else {
        return Err(ApiError::NotFound("工作区不存在".to_owned()));
    };
    // 票据里的用户必须仍是工作区主人（工作区可以转手；票据是短期的，但不赌）。
    if workspace.owner_id != claims.user_id {
        return Err(ApiError::NotFound("工作区不存在".to_owned()));
    }
    if state.browser_frames.is_none() {
        return Err(ApiError::not_implemented_with(json!({
            "code": "browser_unavailable",
            "message": "这个部署没有浏览器能力",
        })));
    }
    let params = StreamParams::parse(&raw_query);
    let holder = query
        .holder
        .as_deref()
        .map(str::trim)
        .filter(|holder| !holder.is_empty())
        .map(str::to_owned);
    let user_id = claims.user_id;
    Ok(ws
        .max_message_size(256 * 1024)
        .max_frame_size(128 * 1024)
        .on_upgrade(move |socket| async move {
            run_stream(state, workspace_id, user_id, holder, params, socket).await;
        })
        .into_response())
}

/// 一台连接的完整生命周期：抓帧 / 发送 / 收输入三个任务。
async fn run_stream(
    state: AppState,
    workspace_id: WorkspaceId,
    user_id: String,
    holder: Option<String>,
    params: StreamParams,
    socket: WebSocket,
) {
    let Some(frames) = state.browser_frames.clone() else {
        return;
    };
    let Some(runtime) = state.browser.clone() else {
        return;
    };
    let ctx = BrowserCtx::new(workspace_id, &user_id, false);
    let (mut sink, mut incoming) = socket.split();
    let (stop_tx, stop_rx) = watch::channel(false);
    let (out_tx, mut out_rx) = mpsc::channel::<String>(16);
    let latest = Arc::new(LatestFrame::new());
    let acked = Arc::new(AtomicU64::new(0));
    let ack_notify = Arc::new(Notify::new());

    // 抓帧任务：≤2fps 往合流槽里放；慢客户端由槽覆盖（latest-wins）。
    let capture = {
        let frames = Arc::clone(&frames);
        let latest = Arc::clone(&latest);
        let out = out_tx.clone();
        let mut stop = stop_rx.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(params.frame_interval());
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = ticker.tick() => {
                        match frames.capture(&ctx, FRAME_CACHE_TTL).await {
                            Ok(frame) => latest.publish(frame),
                            Err(err) => {
                                let _ = out
                                    .send(error_message(err.code(), &err.to_string()))
                                    .await;
                                break;
                            }
                        }
                    }
                }
            }
        })
    };

    // 发送任务：自己的节奏；`pacing=ack` 时等上一帧确认。
    let sender = {
        let latest = Arc::clone(&latest);
        let acked = Arc::clone(&acked);
        let notify = Arc::clone(&ack_notify);
        let mut stop = stop_rx.clone();
        let pacing = params.pacing;
        tokio::spawn(async move {
            let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
            heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    Some(text) = out_rx.recv() => {
                        if sink.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    _ = heartbeat.tick() => {
                        if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                            break;
                        }
                    }
                    frame = latest.next() => {
                        let seq = frame.seq;
                        if sink.send(Message::Text(frame_message(&frame).into())).await.is_err() {
                            break;
                        }
                        if pacing == Pacing::Ack {
                            // 槽里可能已经有更新的帧；这里只等确认，不消费。
                            let _ = tokio::time::timeout(ACK_TIMEOUT, async {
                                while acked.load(Ordering::SeqCst) < seq {
                                    notify.notified().await;
                                }
                            })
                            .await;
                        }
                    }
                }
            }
        })
    };

    // 接收：ack / 输入。输入是**串行**执行的（一次一条 tools/call）。
    let mut limiter = InputLimiter::default();
    let mut dropped = 0_u64;
    loop {
        let Some(Ok(message)) = incoming.next().await else {
            break;
        };
        match message {
            Message::Text(raw) => {
                handle_client_message(
                    &state,
                    &workspace_id,
                    &runtime,
                    &ctx,
                    holder.as_deref(),
                    &mut limiter,
                    &mut dropped,
                    &out_tx,
                    &acked,
                    &ack_notify,
                    raw.as_str(),
                )
                .await;
            }
            Message::Close(_) => break,
            // 二进制帧不是我们的协议；不猜，忽略。
            Message::Binary(_) | Message::Ping(_) | Message::Pong(_) => {}
        }
    }

    // 关闭清理：停任务、释放这条连接持有的租约。
    let _ = stop_tx.send(true);
    capture.abort();
    sender.abort();
    if let Some(holder) = holder.as_deref()
        && state.browser_lease.is_holder(workspace_id, holder)
    {
        state.browser_lease.release(workspace_id, holder);
    }
    tracing::debug!(%workspace_id, dropped, "浏览器帧流结束");
}

/// 一条上行消息：先限流，再判租约，最后才碰运行时。
#[allow(clippy::too_many_arguments)]
async fn handle_client_message(
    state: &AppState,
    workspace_id: &WorkspaceId,
    runtime: &Arc<dyn BrowserRuntime>,
    ctx: &BrowserCtx,
    holder: Option<&str>,
    limiter: &mut InputLimiter,
    dropped: &mut u64,
    out: &mpsc::Sender<String>,
    acked: &AtomicU64,
    ack_notify: &Notify,
    raw: &str,
) {
    let message = match parse_client_message(raw) {
        Ok(message) => message,
        Err(err) => {
            let _ = out.send(error_message(err.code(), &err.to_string())).await;
            return;
        }
    };
    let input = match message {
        ClientMessage::Ack { seq } => {
            acked.store(seq, Ordering::SeqCst);
            ack_notify.notify_waiters();
            return;
        }
        ClientMessage::Input(input) => input,
    };
    // 限流：超限的输入直接丢，但只在第一次 / 每 100 条时记一条日志。
    if !limiter.allow(Instant::now()) {
        *dropped += 1;
        if *dropped == 1 || dropped.is_multiple_of(100) {
            tracing::warn!(
                %workspace_id,
                dropped = *dropped,
                "浏览器输入超过限流；丢弃（客户端应减速）"
            );
        }
        return;
    }
    // 租约：输入只接受当前 holder。观看不需要租约，动手需要。
    let Some(holder) = holder else {
        let _ = out
            .send(error_message(
                "browser_input_not_held",
                "输入必须带 holder（观看不需要）",
            ))
            .await;
        return;
    };
    if !state.browser_lease.is_holder(*workspace_id, holder) {
        let _ = out
            .send(error_message(
                "browser_input_not_held",
                "没有控制权（或已被别人接管）",
            ))
            .await;
        return;
    }
    match input {
        BrowserInput::Navigate { action, url } => {
            // back / forward / reload 没有独立的 MCP 动作：目标地址来自控制面的
            // 导航历史（与 REST `browser-navigate` 同一份栈，见 `browser_history`）。
            let step = match history_action(action) {
                None => None,
                Some(history_action) => {
                    match state.browser_history.begin(*workspace_id, history_action) {
                        Ok(target) => Some((history_action, target)),
                        Err(err) => {
                            let _ = out
                                .send(error_message(err.code(), err.message(history_action)))
                                .await;
                            return;
                        }
                    }
                }
            };
            let raw_url = match (step.as_ref(), url) {
                (Some((_, target)), _) => target.url.clone(),
                (None, Some(raw)) => raw,
                (None, None) => {
                    let _ = out
                        .send(error_message("browser_bad_address", "open 必须带 url"))
                        .await;
                    return;
                }
            };
            match validate_url(state, &raw_url) {
                Ok(url) => match runtime.navigate(ctx, &url).await {
                    Ok(()) => {
                        match step {
                            Some((_, target)) => {
                                state.browser_history.commit(*workspace_id, &target);
                            }
                            None => state.browser_history.record_open(*workspace_id, &url),
                        }
                        let _ = out.send(tabs_message(&url)).await;
                    }
                    Err(err) => {
                        let _ = out.send(error_message(err.code(), &err.to_string())).await;
                    }
                },
                Err(reason) => {
                    let _ = out
                        .send(error_message("browser_egress_denied", reason))
                        .await;
                }
            }
        }
        other => {
            let calls = other.mcp_calls();
            if let Err(err) = runtime.send_input(ctx, &calls).await {
                let _ = out.send(error_message(err.code(), &err.to_string())).await;
            }
        }
    }
}

/// `open` 不是历史动作；其余三个映射到历史栈上的移动。
fn history_action(action: PageAction) -> Option<HistoryAction> {
    match action {
        PageAction::Open => None,
        PageAction::Back => Some(HistoryAction::Back),
        PageAction::Forward => Some(HistoryAction::Forward),
        PageAction::Reload => Some(HistoryAction::Reload),
    }
}

/// 导航目标的校验：scheme / 凭据 / 端口，再过出口策略（拒绝进审计）。
fn validate_url(state: &AppState, raw: &str) -> Result<String, &'static str> {
    let parsed = url::Url::parse(raw.trim()).map_err(|_| "bad_url")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("bad_scheme");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("credentials_in_url");
    }
    let host = parsed.host_str().ok_or("bad_url")?;
    let port = parsed.port_or_known_default().ok_or("bad_url")?;
    // 先判策略（写审计），再返回规范化地址。
    if let Some(reason) = state
        .browser_egress
        .deny_navigation(EgressSource::Stream, host, port)
    {
        return Err(reason);
    }
    Ok(parsed.to_string())
}

// ------------------------------------------------------------------ REST 兜底

/// `POST .../sandbox/browser-screenshot`
///
/// 没有 WS 的客户端（或首帧超时）用它轮询。**不启动浏览器**（`start` 默认
/// false）：轮询不该有副作用。返回与 WS 帧同形的对象，前端可以直接复用
/// `readStreamMessage`；浏览器没开时回 `{"state":"idle"}`。
pub async fn browser_screenshot(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw_workspace_id): AxumPath<String>,
    body: Option<Json<ScreenshotBody>>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &raw_workspace_id).await?;
    let Some(frames) = state.browser_frames.clone() else {
        return Err(ApiError::not_implemented_with(json!({
            "code": "browser_unavailable",
            "message": "这个部署没有浏览器能力",
        })));
    };
    let start = body.is_some_and(|Json(body)| body.start);
    let ctx = BrowserCtx::new(workspace.id, &principal.user_id, start);
    match frames.latest_or_capture(&ctx, FRAME_CACHE_TTL).await {
        Ok(frame) => Ok(Json(json!({
            "type": "frame",
            "seq": frame.seq,
            "data": base64::engine::general_purpose::STANDARD.encode(frame.bytes.as_ref()),
            "mime": frame.mime,
            "metadata": frame.metadata(),
        }))),
        // 没开是**确定性回答**，不是失败：轮询方据此停止 / 显示"打开"。
        Err(BrowserError::NotRunning) => Ok(Json(json!({ "state": "idle" }))),
        Err(err) => Err(api_error(&err)),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;

    use roostbot_core::{Env, Settings, WorkspaceId};
    use serde_json::{Value, json};
    use tokio::sync::{Notify, mpsc};
    use uuid::Uuid;

    use super::*;
    use crate::browser::test_support::FakeBrowserRuntime;
    use crate::browser_lease::ControlKind;

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir()
                .join(format!("roostbot-browser-stream-{}", Uuid::now_v7())),
            market_base_url: None,
            market_disabled: true,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    struct Fixture {
        state: AppState,
        workspace: WorkspaceId,
        fake: Arc<FakeBrowserRuntime>,
    }

    fn fixture() -> Fixture {
        let fake = FakeBrowserRuntime::running("/ws/ignored");
        let state = AppState::builder(settings(), None)
            .with_browser_runtime(Arc::clone(&fake) as Arc<dyn BrowserRuntime>)
            .build();
        Fixture {
            state,
            workspace: WorkspaceId::now(),
            fake,
        }
    }

    /// 把一条上行消息喂给路由层，收下它回给客户端的所有错误 / 地址消息。
    async fn feed(fixture: &Fixture, holder: Option<&str>, raw: &str) -> Vec<Value> {
        let runtime = fixture.state.browser.clone().expect("测试注入了运行时");
        let ctx = BrowserCtx::new(fixture.workspace, "user-alice", false);
        let (out_tx, mut out_rx) = mpsc::channel::<String>(8);
        let acked = AtomicU64::new(0);
        let ack_notify = Notify::new();
        let mut limiter = InputLimiter::default();
        let mut dropped = 0_u64;
        handle_client_message(
            &fixture.state,
            &fixture.workspace,
            &runtime,
            &ctx,
            holder,
            &mut limiter,
            &mut dropped,
            &out_tx,
            &acked,
            &ack_notify,
            raw,
        )
        .await;
        drop(out_tx);
        let mut messages = Vec::new();
        while let Ok(text) = out_rx.try_recv() {
            messages.push(serde_json::from_str(&text).expect("下行是 JSON"));
        }
        messages
    }

    const MOUSE_DOWN: &str = r#"{"type":"input_mouse","eventType":"mousePressed","x":12,"y":34,
        "button":"right","clickCount":1,"modifiers":0}"#;

    /// 输入要过租约：没有 holder / 别人持票都拒，自己持票才到运行时。
    #[tokio::test]
    async fn input_is_gated_by_the_control_lease() {
        let fixture = fixture();
        let messages = feed(&fixture, None, MOUSE_DOWN).await;
        assert_eq!(messages[0]["code"], json!("browser_input_not_held"));
        assert!(fixture.fake.inputs().is_empty());

        fixture
            .state
            .browser_lease
            .take(fixture.workspace, "h2", ControlKind::Human);
        let messages = feed(&fixture, Some("h1"), MOUSE_DOWN).await;
        assert_eq!(messages[0]["code"], json!("browser_input_not_held"));
        assert!(fixture.fake.inputs().is_empty(), "别人持票不该碰页面");

        fixture
            .state
            .browser_lease
            .take(fixture.workspace, "h1", ControlKind::Human);
        let messages = feed(&fixture, Some("h1"), MOUSE_DOWN).await;
        assert!(messages.is_empty(), "成功的输入不回错误: {messages:?}");
        assert_eq!(
            fixture.fake.inputs(),
            vec![(
                "browser_mouse_down".to_owned(),
                json!({ "button": "right" })
            )]
        );
    }

    /// 帧流里的 `navigate`：拒绝进审计（`source=stream`），允许的发回页面地址。
    #[tokio::test]
    async fn stream_navigation_is_audited_and_then_announced() {
        let fixture = fixture();
        fixture
            .state
            .browser_lease
            .take(fixture.workspace, "h1", ControlKind::Human);

        let denied = r#"{"type":"input","kind":"navigate","action":"open",
            "url":"http://169.254.169.254/latest/meta-data"}"#;
        let messages = feed(&fixture, Some("h1"), denied).await;
        assert_eq!(messages[0]["code"], json!("browser_egress_denied"));
        assert_eq!(fixture.state.browser_egress.audit().total(), 1);
        assert_eq!(
            fixture.state.browser_egress.audit().recent(1)[0].source,
            EgressSource::Stream
        );
        assert!(fixture.fake.navigations().is_empty());

        let open = r#"{"type":"input","kind":"navigate","action":"open",
            "url":"https://example.com/x"}"#;
        let messages = feed(&fixture, Some("h1"), open).await;
        assert_eq!(messages[0]["type"], json!("tabs"));
        assert_eq!(
            messages[0]["tabs"][0]["url"],
            json!("https://example.com/x")
        );
        assert_eq!(fixture.fake.navigations(), vec!["https://example.com/x"]);

        // 第一页上 back 是边界：稳定 409 码，不假装做过。
        let back = r#"{"type":"input","kind":"navigate","action":"back"}"#;
        let messages = feed(&fixture, Some("h1"), back).await;
        assert_eq!(
            messages[0]["code"],
            json!("browser_history_boundary"),
            "{messages:?}"
        );

        // 再开一页，back / forward 用同一个 `browser_navigate` 在历史栈上走。
        let open_y = r#"{"type":"input","kind":"navigate","action":"open",
            "url":"https://example.com/y"}"#;
        let messages = feed(&fixture, Some("h1"), open_y).await;
        assert_eq!(messages[0]["type"], json!("tabs"));

        let messages = feed(&fixture, Some("h1"), back).await;
        assert_eq!(messages[0]["type"], json!("tabs"), "{messages:?}");
        assert_eq!(
            messages[0]["tabs"][0]["url"],
            json!("https://example.com/x")
        );

        let forward = r#"{"type":"input","kind":"navigate","action":"forward"}"#;
        let messages = feed(&fixture, Some("h1"), forward).await;
        assert_eq!(messages[0]["type"], json!("tabs"), "{messages:?}");
        assert_eq!(
            messages[0]["tabs"][0]["url"],
            json!("https://example.com/y")
        );
        assert_eq!(
            fixture.fake.navigations(),
            vec![
                "https://example.com/x",
                "https://example.com/y",
                "https://example.com/x",
                "https://example.com/y",
            ]
        );
    }

    /// `ack` 只动节流标记；坏输入回稳定码，且不碰运行时。
    #[tokio::test]
    async fn an_ack_is_answered_by_nothing_and_bad_input_is_refused() {
        let fixture = fixture();
        let messages = feed(&fixture, Some("h1"), r#"{"type":"ack","seq":9}"#).await;
        assert!(messages.is_empty(), "ack 不该有回复: {messages:?}");

        let messages = feed(&fixture, Some("h1"), r#"{"type":"exec","cmd":"x"}"#).await;
        assert_eq!(messages[0]["code"], json!("unknown_type"));
        assert!(fixture.fake.inputs().is_empty());
    }
}
