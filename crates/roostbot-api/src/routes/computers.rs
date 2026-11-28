//! 电脑（Computer）：契约路由 + 桌面 6 条真实现（5 条 REST + 1 条 WS）。
//!
//! 契约 `docs/contracts/computers.md` §3。这里只做 HTTP 形状：
//! - 取 `Principal` → 调 [`ComputerService`] / [`DesktopService`]；
//! - 新建类接口回 `Content-Location`；
//! - SSE 帧用 `axum::response::sse`，形状照 `routes/threads.rs`。
//!
//! 桌面：`{role}` 会话、takeover、释放、历史与截图都是真实现；
//! **没有桌面能力**时回 501 `desktop_unavailable`（不伪造 URL / 不返回空 base64）。
//! `browser-quality` 仍属浏览器批次，继续 501 `desktop_unsupported`。

use std::time::Duration;

use axum::Json;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::sse::{KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::computers::{
    AlwaysOnBody, ComputerService, ComputerView, CreateComputer, CreatePairing, PatchComputer,
    ProbeHost, SpecBody, event_stream, subscribe_events,
};
use crate::desktop::{
    CreateSessionBody, DESKTOP_PROTOCOL, DESKTOP_WS_PATH, DesktopService, DesktopSessionSummary,
    DesktopSessionView, ticket_from_protocol_header,
};
use crate::error::ComputerError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/computers", || get(list_computers)),
    route(Method::POST, "/api/v1/computers", || post(create_computer)),
    // 静态段先于 `{computer_id}`（matchit 静态优先，但顺序更易读）。
    route(Method::GET, "/api/v1/computers/providers", || {
        get(list_providers)
    }),
    route(Method::GET, "/api/v1/computers/ssh/key", || get(ssh_key)),
    route(Method::POST, "/api/v1/computers/ssh/pairings", || {
        post(create_pairing)
    }),
    route(
        Method::GET,
        "/api/v1/computers/ssh/pairings/{token}",
        || get(get_pairing),
    ),
    route(
        Method::POST,
        "/api/v1/computers/ssh/pairings/{token}/connect",
        || post(connect_pairing),
    ),
    route(Method::POST, "/api/v1/computers/ssh/probe", || {
        post(probe_host)
    }),
    route(Method::GET, "/api/v1/computers/{computer_id}", || {
        get(get_computer)
    }),
    route(Method::PATCH, "/api/v1/computers/{computer_id}", || {
        patch(patch_computer)
    }),
    route(Method::DELETE, "/api/v1/computers/{computer_id}", || {
        delete(delete_computer)
    }),
    route(
        Method::POST,
        "/api/v1/computers/{computer_id}/start",
        || post(start_computer),
    ),
    route(Method::POST, "/api/v1/computers/{computer_id}/stop", || {
        post(stop_computer)
    }),
    route(
        Method::POST,
        "/api/v1/computers/{computer_id}/reconnect",
        || post(reconnect_computer),
    ),
    route(
        Method::POST,
        "/api/v1/computers/{computer_id}/reinstall",
        || post(reinstall_computer),
    ),
    route(Method::POST, "/api/v1/computers/{computer_id}/spec", || {
        post(set_spec)
    }),
    route(
        Method::POST,
        "/api/v1/computers/{computer_id}/always-on",
        || post(set_always_on),
    ),
    route(
        Method::POST,
        "/api/v1/computers/{computer_id}/make-primary",
        || post(make_primary),
    ),
    route(
        Method::GET,
        "/api/v1/computers/{computer_id}/events",
        || get(stream_events),
    ),
    route(
        Method::GET,
        "/api/v1/computers/{computer_id}/storage",
        || get(get_storage),
    ),
    route(
        Method::POST,
        "/api/v1/computers/{computer_id}/files-backup",
        || post(files_backup),
    ),
    route(Method::GET, "/api/v1/computers/{computer_id}/ssh", || {
        get(computer_ssh)
    }),
    // ---------------------------------------------------------- 桌面（会话 / 截图 / WS 帧流）
    route(Method::GET, DESKTOP_WS_PATH, || get(desktop_socket)),
    route(
        Method::GET,
        "/api/v1/computers/{computer_id}/desktop/sessions",
        || get(list_desktop_sessions),
    ),
    route(
        Method::POST,
        "/api/v1/computers/{computer_id}/desktop/session",
        || post(create_desktop_session),
    ),
    route(
        Method::DELETE,
        "/api/v1/computers/{computer_id}/desktop/session/{session_id}",
        || delete(release_desktop_session),
    ),
    route(
        Method::POST,
        "/api/v1/computers/{computer_id}/desktop/takeover",
        || post(takeover_desktop),
    ),
    route(
        Method::POST,
        "/api/v1/computers/{computer_id}/desktop/screenshot",
        || post(desktop_screenshot),
    ),
    // 浏览器画质档位属于浏览器批次，仍然 501（不要因为桌面通了就假装它通了）。
    route(
        Method::POST,
        "/api/v1/computers/{computer_id}/browser-quality",
        || post(desktop_unsupported),
    ),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// `GET /api/v1/computers`：自己的全部机器，`updated_at` 倒序。
pub async fn list_computers(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ComputerError> {
    let computers = ComputerService::new(&state)
        .list(&principal.user_id)
        .await?;
    Ok(Json(json!({
        "computers": computers,
        "next_cursor": null,
    })))
}

/// `POST /api/v1/computers`：201 + `Content-Location`。
pub async fn create_computer(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<CreateComputer>,
) -> Result<Response, ComputerError> {
    let computer = ComputerService::new(&state)
        .create(&principal.user_id, body)
        .await?;
    Ok(created(&computer))
}

/// 取一台：不存在与不是本人都是 404（不泄露存在性）。
pub async fn get_computer(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
) -> Result<Json<ComputerView>, ComputerError> {
    let computer = ComputerService::new(&state)
        .get(&principal.user_id, &computer_id)
        .await?;
    Ok(Json(computer))
}

/// `PATCH`：只改 `name` / `description`（`kind`、`resource_tier` 不可改）。
pub async fn patch_computer(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
    Json(body): Json<PatchComputer>,
) -> Result<Json<ComputerView>, ComputerError> {
    let computer = ComputerService::new(&state)
        .patch(&principal.user_id, &computer_id, body)
        .await?;
    Ok(Json(computer))
}

/// `DELETE`：有绑定工作区 → 409（带 `workspace_ids`）；否则软删 + 异步销毁。
pub async fn delete_computer(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
) -> Result<StatusCode, ComputerError> {
    ComputerService::new(&state)
        .delete(&principal.user_id, &computer_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn start_computer(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
) -> Result<Json<ComputerView>, ComputerError> {
    let computer = ComputerService::new(&state)
        .start(&principal.user_id, &computer_id)
        .await?;
    Ok(Json(computer))
}

pub async fn stop_computer(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
) -> Result<Json<ComputerView>, ComputerError> {
    let computer = ComputerService::new(&state)
        .stop(&principal.user_id, &computer_id)
        .await?;
    Ok(Json(computer))
}

pub async fn reconnect_computer(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
) -> Result<Json<ComputerView>, ComputerError> {
    let computer = ComputerService::new(&state)
        .reconnect(&principal.user_id, &computer_id)
        .await?;
    Ok(Json(computer))
}

pub async fn reinstall_computer(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
) -> Result<Json<ComputerView>, ComputerError> {
    let computer = ComputerService::new(&state)
        .reinstall(&principal.user_id, &computer_id)
        .await?;
    Ok(Json(computer))
}

/// `POST .../spec`：改档位，停机后生效，返回 `{resource_tier, applies_at}`。
pub async fn set_spec(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
    Json(body): Json<SpecBody>,
) -> Result<Json<Value>, ComputerError> {
    let result = ComputerService::new(&state)
        .spec(&principal.user_id, &computer_id, body)
        .await?;
    Ok(Json(result))
}

/// `POST .../always-on`：受套餐配额限制（超限 409 `always_on_quota`）。
pub async fn set_always_on(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
    Json(body): Json<AlwaysOnBody>,
) -> Result<Json<ComputerView>, ComputerError> {
    let computer = ComputerService::new(&state)
        .always_on(&principal.user_id, &computer_id, body)
        .await?;
    Ok(Json(computer))
}

/// `POST .../make-primary`：CAS 切换；输家 409 `primary_conflict`。
pub async fn make_primary(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
) -> Result<Json<ComputerView>, ComputerError> {
    let computer = ComputerService::new(&state)
        .make_primary(&principal.user_id, &computer_id)
        .await?;
    Ok(Json(computer))
}

/// `GET .../events`：SSE，状态迁移帧 `{computer_id, from, to, at}`。
pub async fn stream_events(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
) -> Result<
    Sse<
        impl futures_util::Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>>,
    >,
    ComputerError,
> {
    // 先校验归属：别人的机器不能订阅（也会泄露迁移时间）。
    let computer = ComputerService::new(&state)
        .get(&principal.user_id, &computer_id)
        .await?;
    let receiver = subscribe_events(computer.id);
    Ok(
        Sse::new(event_stream(receiver, state.telemetry.clone())).keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keepalive"),
        ),
    )
}

/// `GET .../storage`：`{used_bytes, quota_bytes}`（拿不到就 null）。
pub async fn get_storage(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
) -> Result<Json<Value>, ComputerError> {
    let result = ComputerService::new(&state)
        .storage(&principal.user_id, &computer_id)
        .await?;
    Ok(Json(result))
}

/// `POST .../files-backup`：`{backup_id, path, bytes}`。
pub async fn files_backup(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
) -> Result<Json<Value>, ComputerError> {
    let result = ComputerService::new(&state)
        .files_backup(&principal.user_id, &computer_id)
        .await?;
    Ok(Json(result))
}

/// `GET /computers/providers`：本部署可用的 kind 与能力位。
pub async fn list_providers(
    State(state): State<AppState>,
    _principal: Principal,
) -> Result<Json<Value>, ComputerError> {
    Ok(Json(ComputerService::new(&state).providers()))
}

/// `GET /computers/ssh/key`：公钥 + 指纹 + authorized_keys 命令（私钥永不回显）。
pub async fn ssh_key(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ComputerError> {
    let result = ComputerService::new(&state)
        .ssh_key(&principal.user_id)
        .await?;
    Ok(Json(result))
}

/// `POST /computers/ssh/pairings`：发起配对（一次性 token）。
pub async fn create_pairing(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<CreatePairing>,
) -> Result<Json<Value>, ComputerError> {
    let result = ComputerService::new(&state)
        .create_pairing(&principal.user_id, body)
        .await?;
    Ok(Json(result))
}

/// `GET /computers/ssh/pairings/{token}`：查询配对状态。
pub async fn get_pairing(
    State(state): State<AppState>,
    principal: Principal,
    Path(token): Path<String>,
) -> Result<Json<Value>, ComputerError> {
    let result = ComputerService::new(&state)
        .get_pairing(&principal.user_id, &token)
        .await?;
    Ok(Json(result))
}

/// `POST /computers/ssh/pairings/{token}/connect`：确认连接（服务端探活）。
pub async fn connect_pairing(
    State(state): State<AppState>,
    principal: Principal,
    Path(token): Path<String>,
    Json(body): Json<ProbeHost>,
) -> Result<Json<Value>, ComputerError> {
    let result = ComputerService::new(&state)
        .connect_pairing(&principal.user_id, &token, body)
        .await?;
    Ok(Json(result))
}

/// `POST /computers/ssh/probe`：只探活，不建机器、不执行命令。
pub async fn probe_host(
    State(state): State<AppState>,
    _principal: Principal,
    Json(body): Json<ProbeHost>,
) -> Result<Json<Value>, ComputerError> {
    let result = ComputerService::new(&state).probe(body).await?;
    Ok(Json(result))
}

/// `GET /computers/{id}/ssh`：连接信息（不含私钥、不含 host_key 原文）。
pub async fn computer_ssh(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
) -> Result<Json<Value>, ComputerError> {
    let result = ComputerService::new(&state)
        .computer_ssh(&principal.user_id, &computer_id)
        .await?;
    Ok(Json(result))
}

/// `GET /ws/v1/computers/{computer_id}/desktop`：桌面帧流 + 键鼠回传。
///
/// 握手凭据是 REST `POST .../desktop/session` 发的 ticket，放在
/// `Sec-WebSocket-Protocol` 的第二个值（浏览器 WebSocket 不能设置
/// `Authorization`；query token 会进代理日志，所以不支持）。升级成功后服务端
/// 回选 `dsalpha.desktop`，下行 `ready` / `frame` / `ping`，上行
/// `mouse` / `keyboard` / `pong`。
pub async fn desktop_socket(
    State(state): State<AppState>,
    Path(computer_id): Path<String>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Result<Response, ComputerError> {
    let header = headers
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|value| value.to_str().ok());
    let ticket = ticket_from_protocol_header(header).ok_or(ComputerError::DesktopTicketInvalid)?;
    let session = DesktopService::new(&state)
        .authorize_socket(&computer_id, &ticket)
        .await?;
    let upgrade = ws
        .protocols([DESKTOP_PROTOCOL])
        .on_upgrade(move |socket| async move {
            DesktopService::new(&state)
                .serve_socket(session, socket)
                .await;
        });
    Ok(upgrade.into_response())
}

/// `GET .../desktop/sessions`：最近 50 条会话（含已结束），对齐前端
/// `DesktopSessionSummary[]`。
pub async fn list_desktop_sessions(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
) -> Result<Json<Vec<DesktopSessionSummary>>, ComputerError> {
    let sessions = DesktopService::new(&state)
        .list_sessions(&principal.user_id, &computer_id)
        .await?;
    Ok(Json(sessions))
}

/// `POST .../desktop/session` `{role}`：view 可多条，control 独占。
pub async fn create_desktop_session(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
    Json(body): Json<CreateSessionBody>,
) -> Result<Json<DesktopSessionView>, ComputerError> {
    let role = body
        .role
        .as_deref()
        .map(str::trim)
        .and_then(roostbot_store::DesktopRole::parse)
        .ok_or_else(|| ComputerError::BadRequest("role 必须是 view 或 control".to_owned()))?;
    let session = DesktopService::new(&state)
        .request_session(&principal.user_id, &computer_id, role)
        .await?;
    Ok(Json(session))
}

/// `POST .../desktop/takeover`：结束旧 control 并拿一个新的 control。
pub async fn takeover_desktop(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
) -> Result<Json<DesktopSessionView>, ComputerError> {
    let session = DesktopService::new(&state)
        .takeover(&principal.user_id, &computer_id)
        .await?;
    Ok(Json(session))
}

/// `DELETE .../desktop/session/{session_id}`：结束会话（幂等；不存在 404）。
pub async fn release_desktop_session(
    State(state): State<AppState>,
    principal: Principal,
    Path((computer_id, session_id)): Path<(String, String)>,
) -> Result<StatusCode, ComputerError> {
    DesktopService::new(&state)
        .release(&principal.user_id, &computer_id, &session_id)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST .../desktop/screenshot`：`image/png`（服务端 ≤2fps 缓存）。
pub async fn desktop_screenshot(
    State(state): State<AppState>,
    principal: Principal,
    Path(computer_id): Path<String>,
) -> Result<Response, ComputerError> {
    let png = DesktopService::new(&state)
        .screenshot(&principal.user_id, &computer_id)
        .await?;
    let mut response = png.into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("image/png"),
    );
    // 截图是实时画面：客户端不要缓存（服务端的 2fps 缓存只解决上游压力）。
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

/// 桌面占位（仍是 501 的 `browser-quality`）：不伪造任何 URL / 截图。
///
/// 为什么不做伪实现：前端按错误码隐藏入口，任何"看起来成功"的假响应都会让前端
/// 画出空白的远程桌面（契约 §3.3）。
pub async fn desktop_unsupported() -> ComputerError {
    ComputerError::DesktopUnsupported
}

/// 201 + `Content-Location`（新建类接口的契约要求）。
fn created(computer: &ComputerView) -> Response {
    let location = format!("/api/v1/computers/{}", computer.id);
    let mut response = (StatusCode::CREATED, Json(computer)).into_response();
    match location.parse() {
        Ok(value) => {
            response
                .headers_mut()
                .insert(header::CONTENT_LOCATION, value);
        }
        Err(error) => tracing::warn!(%error, "Content-Location 头不合法"),
    }
    response
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::body::Body;
    use axum::http::{HeaderMap, Method, Request, StatusCode, header};
    use base64::Engine as _;
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::desktop::test_support::{FakeDesktopRuntime, fixture};

    /// 一次 oneshot 请求的结果（body 原样保留，截图要按字节断言）。
    struct Reply {
        status: StatusCode,
        headers: HeaderMap,
        body: Vec<u8>,
    }

    impl Reply {
        fn json(&self) -> Value {
            serde_json::from_slice(&self.body).unwrap_or(Value::Null)
        }
    }

    async fn call(
        app: axum::Router,
        token: &str,
        method: Method,
        uri: &str,
        body: Option<Value>,
    ) -> Reply {
        let mut request = Request::builder()
            .method(method)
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
        let headers = response.headers().clone();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("读体")
            .to_bytes()
            .to_vec();
        Reply {
            status,
            headers,
            body,
        }
    }

    fn desktop_uri(computer_id: &str, suffix: &str) -> String {
        format!("/api/v1/computers/{computer_id}/desktop/{suffix}")
    }

    /// `{:?}` 形式的键集合：断言响应字段与 `desktopApi.ts` 完全一致（不多不少）。
    fn keys(value: &Value) -> Vec<String> {
        let mut keys: Vec<String> = value
            .as_object()
            .map(|object| object.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        keys
    }

    /// 1) `GET .../desktop/sessions`：还没有会话时回空数组（不是 501）。
    #[tokio::test]
    async fn desktop_history_starts_empty() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let app = crate::router::router(state);
        let reply = call(
            app,
            "alice",
            Method::GET,
            &desktop_uri(&computer_id.to_string(), "sessions"),
            None,
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.json(), json!([]));
    }

    /// 2) `POST .../desktop/session`：响应字段与 `desktopApi.ts` 的 `DesktopSession` 一致。
    #[tokio::test]
    async fn create_session_matches_the_frontend_contract() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let app = crate::router::router(state);
        let uri = desktop_uri(&computer_id.to_string(), "session");

        let reply = call(
            app.clone(),
            "alice",
            Method::POST,
            &uri,
            Some(json!({ "role": "view" })),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        let body = reply.json();
        assert_eq!(
            keys(&body),
            vec!["role", "session_id", "ticket", "transport", "ws_url"],
            "字段必须与 desktopApi.ts 的 DesktopSession 一一对应"
        );
        assert_eq!(body["role"], json!("view"));
        assert_eq!(body["transport"], json!("screenshot"), "本批只有截图");
        assert_eq!(
            body["ws_url"],
            json!(format!("/ws/v1/computers/{computer_id}/desktop")),
            "WS 地址是相对路径"
        );
        assert!(
            body["session_id"]
                .as_str()
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok()),
            "session_id 必须是 UUID: {body}"
        );
        let ticket = body["ticket"].as_str().unwrap();
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(ticket)
            .expect("ticket 是 base64url");
        assert_eq!(raw.len(), 32, "ticket 32 字节");

        // 历史：DesktopSessionSummary 的字段。
        let history = call(
            app,
            "alice",
            Method::GET,
            &desktop_uri(&computer_id.to_string(), "sessions"),
            None,
        )
        .await;
        assert_eq!(history.status, StatusCode::OK);
        let sessions = history.json();
        assert_eq!(sessions.as_array().map(Vec::len), Some(1));
        assert_eq!(
            keys(&sessions[0]),
            vec!["end_reason", "ended_at", "role", "session_id", "started_at"],
            "历史条目必须与 DesktopSessionSummary 一一对应"
        );
        assert_eq!(sessions[0]["ended_at"], Value::Null);
    }

    /// 3) control 独占：第二条 control 409 `desktop_control_busy`。
    #[tokio::test]
    async fn a_second_control_is_a_409() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let app = crate::router::router(state);
        let uri = desktop_uri(&computer_id.to_string(), "session");

        let first = call(
            app.clone(),
            "alice",
            Method::POST,
            &uri,
            Some(json!({ "role": "control" })),
        )
        .await;
        assert_eq!(first.status, StatusCode::OK);

        let second = call(
            app,
            "alice",
            Method::POST,
            &uri,
            Some(json!({ "role": "control" })),
        )
        .await;
        assert_eq!(
            second.status,
            StatusCode::CONFLICT,
            "body = {}",
            second.json()
        );
        assert_eq!(
            second.json()["detail"]["code"],
            json!("desktop_control_busy")
        );
    }

    /// 4) `DELETE .../desktop/session/{sid}`：204，历史上看得到结束原因。
    #[tokio::test]
    async fn releasing_a_session_is_204() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let app = crate::router::router(state);
        let id = computer_id.to_string();
        let created = call(
            app.clone(),
            "alice",
            Method::POST,
            &desktop_uri(&id, "session"),
            Some(json!({ "role": "view" })),
        )
        .await;
        let session_id = created.json()["session_id"].as_str().unwrap().to_owned();

        let released = call(
            app.clone(),
            "alice",
            Method::DELETE,
            &desktop_uri(&id, &format!("session/{session_id}")),
            None,
        )
        .await;
        assert_eq!(released.status, StatusCode::NO_CONTENT);
        assert!(released.body.is_empty());

        let history = call(
            app,
            "alice",
            Method::GET,
            &desktop_uri(&id, "sessions"),
            None,
        )
        .await;
        let sessions = history.json();
        assert_eq!(sessions[0]["end_reason"], json!("released"));
        assert!(sessions[0]["ended_at"].is_string());
    }

    /// 5) `POST .../desktop/takeover`：拿新 control，旧 control 记 taken_over。
    #[tokio::test]
    async fn takeover_replaces_the_control_session() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let app = crate::router::router(state);
        let id = computer_id.to_string();
        let old = call(
            app.clone(),
            "alice",
            Method::POST,
            &desktop_uri(&id, "session"),
            Some(json!({ "role": "control" })),
        )
        .await;
        let old_id = old.json()["session_id"].as_str().unwrap().to_owned();

        let takeover = call(
            app.clone(),
            "alice",
            Method::POST,
            &desktop_uri(&id, "takeover"),
            None,
        )
        .await;
        assert_eq!(takeover.status, StatusCode::OK);
        let body = takeover.json();
        assert_eq!(body["role"], json!("control"));
        assert_ne!(body["session_id"], json!(old_id));

        let history = call(
            app,
            "alice",
            Method::GET,
            &desktop_uri(&id, "sessions"),
            None,
        )
        .await;
        let sessions = history.json();
        let old_summary = sessions
            .as_array()
            .unwrap()
            .iter()
            .find(|session| session["session_id"] == json!(old_id))
            .expect("旧 control 在历史里");
        assert_eq!(old_summary["end_reason"], json!("taken_over"));
        let active = sessions
            .as_array()
            .unwrap()
            .iter()
            .filter(|session| session["ended_at"].is_null())
            .count();
        assert_eq!(active, 1);
    }

    /// 6) `POST .../desktop/screenshot`：`image/png`，500ms 内命中服务端缓存。
    #[tokio::test]
    async fn screenshot_is_png_and_rate_limited() {
        let runtime = FakeDesktopRuntime::new();
        let (state, computer_id) = fixture(Some(runtime.clone())).await;
        let app = crate::router::router(state);
        let uri = desktop_uri(&computer_id.to_string(), "screenshot");

        let first = call(app.clone(), "alice", Method::POST, &uri, None).await;
        assert_eq!(first.status, StatusCode::OK);
        assert_eq!(
            first.headers.get(header::CONTENT_TYPE).unwrap(),
            "image/png"
        );
        assert!(first.body.starts_with(b"\x89PNG\r\n\x1a\n"), "必须是 PNG");

        let second = call(app, "alice", Method::POST, &uri, None).await;
        assert_eq!(second.status, StatusCode::OK);
        assert_eq!(second.body, first.body);
        assert_eq!(
            runtime.screenshot_calls(),
            1,
            "第二次截图必须命中 ≤2fps 缓存，不再打 provider"
        );
    }

    /// 7) 没有桌面运行时：501 `desktop_unavailable`（截图 / 会话都一样）。
    #[tokio::test]
    async fn without_a_desktop_runtime_everything_is_501() {
        let (state, computer_id) = fixture(None).await;
        let app = crate::router::router(state);
        let id = computer_id.to_string();

        for (method, uri, body) in [
            (
                Method::POST,
                desktop_uri(&id, "session"),
                Some(json!({ "role": "view" })),
            ),
            (Method::POST, desktop_uri(&id, "takeover"), None),
            (Method::POST, desktop_uri(&id, "screenshot"), None),
        ] {
            let reply = call(app.clone(), "alice", method, &uri, body).await;
            assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED, "{uri}");
            assert_eq!(
                reply.json()["detail"]["code"],
                json!("desktop_unavailable"),
                "{uri}"
            );
        }
    }

    /// 8) 别人的机器：404 `computer_not_found`（不泄露存在性）。
    #[tokio::test]
    async fn another_users_computer_is_404_on_every_desktop_route() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let app = crate::router::router(state);
        let id = computer_id.to_string();
        let session_id = uuid::Uuid::now_v7().to_string();

        for (method, uri, body) in [
            (Method::GET, desktop_uri(&id, "sessions"), None),
            (
                Method::POST,
                desktop_uri(&id, "session"),
                Some(json!({ "role": "view" })),
            ),
            (
                Method::DELETE,
                desktop_uri(&id, &format!("session/{session_id}")),
                None,
            ),
            (Method::POST, desktop_uri(&id, "takeover"), None),
            (Method::POST, desktop_uri(&id, "screenshot"), None),
        ] {
            let reply = call(app.clone(), "bob", method, &uri, body).await;
            assert_eq!(reply.status, StatusCode::NOT_FOUND, "{uri}");
            assert_eq!(
                reply.json()["detail"]["code"],
                json!("computer_not_found"),
                "{uri}"
            );
        }
    }

    /// 9) 非法 role：400，而不是静默当 view。
    #[tokio::test]
    async fn an_unknown_role_is_a_400() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let app = crate::router::router(state);
        let reply = call(
            app,
            "alice",
            Method::POST,
            &desktop_uri(&computer_id.to_string(), "session"),
            Some(json!({ "role": "admin" })),
        )
        .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.json()["detail"]["code"], json!("invalid_request"));
    }

    /// 10) `browser-quality` 仍属浏览器批次：保持 501 `desktop_unsupported`。
    #[tokio::test]
    async fn browser_quality_is_still_unsupported() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let app = crate::router::router(state);
        let reply = call(
            app,
            "alice",
            Method::POST,
            &format!("/api/v1/computers/{computer_id}/browser-quality"),
            None,
        )
        .await;
        assert_eq!(reply.status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(reply.json()["detail"]["code"], json!("desktop_unsupported"));
    }

    // ---------------------------------------------------------- WS 集成

    type ClientSocket = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn ws_server(state: crate::state::AppState) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定随机端口");
        let addr = listener.local_addr().expect("取端口");
        let app = crate::router::router(state);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("ws://{addr}"), server)
    }

    async fn ws_connect(
        base: &str,
        computer_id: &str,
        ticket: &str,
    ) -> Result<ClientSocket, tokio_tungstenite::tungstenite::Error> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let url = format!("{base}/ws/v1/computers/{computer_id}/desktop");
        let mut request = url.into_client_request().expect("WS URL");
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            format!("dsalpha.desktop, {ticket}")
                .parse()
                .expect("协议头"),
        );
        let (socket, response) = tokio_tungstenite::connect_async(request).await?;
        assert_eq!(
            response
                .headers()
                .get("sec-websocket-protocol")
                .and_then(|value| value.to_str().ok()),
            Some("dsalpha.desktop"),
            "服务端必须回选协议名，而不是回显 ticket"
        );
        Ok(socket)
    }

    async fn next_json(socket: &mut ClientSocket) -> Option<Value> {
        use futures_util::StreamExt;
        let message = tokio::time::timeout(Duration::from_secs(3), socket.next())
            .await
            .ok()??
            .ok()?;
        if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
            serde_json::from_str(text.as_str()).ok()
        } else {
            None
        }
    }

    async fn next_type(socket: &mut ClientSocket, expected: &str) -> Value {
        for _ in 0..20 {
            let value = next_json(socket).await.expect("WS 消息");
            if value["type"] == json!(expected) {
                return value;
            }
        }
        panic!("没有等到 {expected} 帧");
    }

    async fn send_json(socket: &mut ClientSocket, value: Value) {
        use futures_util::SinkExt;
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                value.to_string().into(),
            ))
            .await
            .expect("发送 WS 帧");
    }

    /// WS 集成 1：握手 → ready → 首帧 PNG；与 REST 截图共享 2fps 缓存。
    #[tokio::test]
    async fn ws_streams_png_frames_from_the_shared_screenshot_cache() {
        let runtime = FakeDesktopRuntime::new();
        let (state, computer_id) = fixture(Some(runtime.clone())).await;
        let session = crate::desktop::DesktopService::new(&state)
            .request_session(
                "user-alice",
                &computer_id.to_string(),
                roostbot_store::DesktopRole::View,
            )
            .await
            .unwrap();
        let (base, server) = ws_server(state.clone()).await;
        let mut socket = ws_connect(&base, &computer_id.to_string(), &session.ticket)
            .await
            .expect("握手");

        let ready = next_type(&mut socket, "ready").await;
        assert_eq!(ready["role"], json!("view"));
        assert_eq!(ready["fps"], json!(2));

        let frame = next_type(&mut socket, "frame").await;
        let png = base64::engine::general_purpose::STANDARD
            .decode(frame["png_b64"].as_str().expect("png_b64"))
            .expect("base64");
        assert_eq!(png, crate::desktop::test_support::TINY_PNG);
        assert_eq!(frame["width"], json!(1));
        assert_eq!(frame["height"], json!(1));
        assert_eq!(runtime.screenshot_calls(), 1, "首帧只打一次 provider");

        // REST 截图立刻命中同一份进程内缓存。
        let rest = crate::desktop::DesktopService::new(&state)
            .screenshot("user-alice", &computer_id.to_string())
            .await
            .unwrap();
        assert_eq!(rest, crate::desktop::test_support::TINY_PNG);
        assert_eq!(
            runtime.screenshot_calls(),
            1,
            "WS 与 REST 必须共享截图缓存（500ms 内）"
        );

        drop(socket);
        server.abort();
    }

    /// WS 集成 2：view 的 ticket 只能看；输入回 `desktop_read_only`，provider 不被调用。
    #[tokio::test]
    async fn a_view_ticket_cannot_inject_input() {
        let runtime = FakeDesktopRuntime::new();
        let (state, computer_id) = fixture(Some(runtime.clone())).await;
        let view = crate::desktop::DesktopService::new(&state)
            .request_session(
                "user-alice",
                &computer_id.to_string(),
                roostbot_store::DesktopRole::View,
            )
            .await
            .unwrap();
        let (base, server) = ws_server(state).await;
        let mut socket = ws_connect(&base, &computer_id.to_string(), &view.ticket)
            .await
            .expect("握手");
        let _ = next_type(&mut socket, "ready").await;
        let _ = next_type(&mut socket, "frame").await;

        send_json(
            &mut socket,
            json!({ "type": "mouse", "action": "move", "x": 12, "y": 34 }),
        )
        .await;
        let error = next_type(&mut socket, "error").await;
        assert_eq!(error["code"], json!("desktop_read_only"));
        assert_eq!(runtime.input_calls(), 0, "view 不能碰 provider");

        drop(socket);
        server.abort();
    }

    /// WS 集成 3：control ticket 能注入键鼠；断开后会话结束、控制权恢复。
    #[tokio::test]
    async fn a_control_ticket_injects_input_and_releases_on_disconnect() {
        let runtime = FakeDesktopRuntime::new();
        let (state, computer_id) = fixture(Some(runtime.clone())).await;
        let control = crate::desktop::DesktopService::new(&state)
            .request_session(
                "user-alice",
                &computer_id.to_string(),
                roostbot_store::DesktopRole::Control,
            )
            .await
            .unwrap();
        let (base, server) = ws_server(state.clone()).await;
        let mut socket = ws_connect(&base, &computer_id.to_string(), &control.ticket)
            .await
            .expect("握手");
        let _ = next_type(&mut socket, "ready").await;
        let _ = next_type(&mut socket, "frame").await;

        send_json(
            &mut socket,
            json!({ "type": "mouse", "action": "click", "x": 5, "y": 6, "button": "right", "double": true }),
        )
        .await;
        send_json(&mut socket, json!({ "type": "ping" })).await;
        let _ = next_type(&mut socket, "pong").await;
        assert_eq!(runtime.input_calls(), 1);
        assert_eq!(
            runtime.inputs(),
            vec![roostbot_sandbox::DesktopInput::MouseClick {
                x: 5,
                y: 6,
                button: roostbot_sandbox::MouseButton::Right,
                double: true,
            }]
        );

        drop(socket);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let active = state.stores.desktop.active(computer_id).await.unwrap();
            if active.is_empty() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "断开后 WS 必须结束会话: {active:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        server.abort();
    }

    /// WS 集成 5：每条连接每秒最多 [`crate::desktop::DESKTOP_INPUT_PER_SECOND`]
    /// 条输入；超出的被**丢弃**并回错误码，不会打到 provider。
    ///
    /// 这一条锁住门禁方向：曾经把 `if !rate_limited() { return }` 写反，
    /// 结果放行的输入全被丢掉、被限流的输入反而注入了。
    #[tokio::test]
    async fn inputs_are_rate_limited_per_connection() {
        let runtime = FakeDesktopRuntime::new();
        let (state, computer_id) = fixture(Some(runtime.clone())).await;
        let control = crate::desktop::DesktopService::new(&state)
            .request_session(
                "user-alice",
                &computer_id.to_string(),
                roostbot_store::DesktopRole::Control,
            )
            .await
            .unwrap();
        let (base, server) = ws_server(state).await;
        let mut socket = ws_connect(&base, &computer_id.to_string(), &control.ticket)
            .await
            .expect("握手");
        let _ = next_type(&mut socket, "ready").await;
        let _ = next_type(&mut socket, "frame").await;

        let limit = crate::desktop::DESKTOP_INPUT_PER_SECOND;
        for index in 0..limit + 3 {
            send_json(
                &mut socket,
                json!({ "type": "mouse", "action": "move", "x": index, "y": index }),
            )
            .await;
        }
        send_json(&mut socket, json!({ "type": "ping" })).await;

        // 读消息直到 pong；把中间的限流错误收集起来（顺序与 frame 交错）。
        let mut rate_limited = 0;
        loop {
            let value = next_json(&mut socket).await.expect("WS 消息");
            match value["type"].as_str() {
                Some("pong") => break,
                Some("error") if value["code"] == json!("desktop_input_rate_limited") => {
                    rate_limited += 1;
                }
                _ => {}
            }
        }

        assert_eq!(
            runtime.input_calls(),
            limit as usize,
            "窗口内只放行 {limit} 条"
        );
        assert_eq!(rate_limited, 3, "超出的 3 条各回一次错误帧");

        drop(socket);
        server.abort();
    }

    /// WS 集成 4：没有 / 错误 ticket 的握手在升级前就 401，不建连接。
    #[tokio::test]
    async fn a_bad_ticket_is_rejected_before_upgrade() {
        let (state, computer_id) = fixture(Some(FakeDesktopRuntime::new())).await;
        let (base, server) = ws_server(state).await;
        let error = ws_connect(&base, &computer_id.to_string(), &"A".repeat(43))
            .await
            .unwrap_err();
        match error {
            tokio_tungstenite::tungstenite::Error::Http(response) => {
                assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            }
            other => panic!("必须是 401，实际 {other:?}"),
        }
        server.abort();
    }
}
