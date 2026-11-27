//! 电脑（Computer）：27 条契约路由里的 22 条实现 + 6 条桌面入口统一 501。
//!
//! 契约 `docs/contracts/computers.md` §3。这里只做 HTTP 形状：
//! - 取 `Principal` → 调 [`ComputerService`]；
//! - 新建类接口回 `Content-Location`；
//! - SSE 帧用 `axum::response::sse`，形状照 `routes/threads.rs`。
//!
//! 桌面 6 条**不建伪实现**：路由真实存在，但一律 501 `desktop_unsupported`，
//! 前端据此隐藏入口（契约 §3.3：不伪造 URL / 不返回空 base64）。

use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{Method, StatusCode, header};
use axum::response::sse::{KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::computers::{
    AlwaysOnBody, ComputerService, ComputerView, CreateComputer, CreatePairing, PatchComputer,
    ProbeHost, SpecBody, event_stream, subscribe_events,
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
    // ---------------------------------------------------------- 桌面（v1 一律 501）
    route(
        Method::GET,
        "/api/v1/computers/{computer_id}/desktop/sessions",
        || get(desktop_unsupported),
    ),
    route(
        Method::POST,
        "/api/v1/computers/{computer_id}/desktop/session",
        || post(desktop_unsupported),
    ),
    route(
        Method::DELETE,
        "/api/v1/computers/{computer_id}/desktop/session/{session_id}",
        || delete(desktop_unsupported),
    ),
    route(
        Method::POST,
        "/api/v1/computers/{computer_id}/desktop/takeover",
        || post(desktop_unsupported),
    ),
    route(
        Method::POST,
        "/api/v1/computers/{computer_id}/desktop/screenshot",
        || post(desktop_unsupported),
    ),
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

/// 桌面 6 条的统一响应：**501 `desktop_unsupported`**，不伪造任何 URL / 截图。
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
