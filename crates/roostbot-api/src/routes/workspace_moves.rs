//! 工作区跨电脑迁移的 HTTP 形状（P2.2 阶段 2）。
//!
//! 契约：
//! - `POST /api/v1/workspaces/{id}/move` → 202 + move 行（**接单**，真正搬运由
//!   worker 消费 `jobs` 里的 `workspace_move` 完成）；
//! - `GET  /api/v1/workspaces/{id}/move` → 最新一次，没有则 `null`；
//! - `POST /api/v1/workspaces/{id}/move/cancel` → `committing` 之前可取消；已结束
//!   原样返回；否则 409 `not_cancellable`。
//!
//! 拒绝的形状统一是 `{"detail": {"code", "message"}}`：
//! `computer_not_found`(404)、`same_computer`、`workspace_not_bound`、
//! `workspace_busy`、`move_in_progress`、`not_cancellable`、`not_found`(404)。
//!
//! 归属：不是自己的工作区 → 404（不泄露存在性）；不是自己的电脑 → 404
//! `computer_not_found`（与 `pin_computer` 同一口径）。

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{Method, StatusCode};
use axum::routing::{get, post};
use roostbot_core::ComputerId;
use roostbot_store::{NewWorkspaceMove, WorkspaceMove, WorkspaceMovePhase};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::workspaces::workspace_for;
use crate::routes::{Module, Route, route};
use crate::state::AppState;
use crate::workspace_move::JOB_KIND;

pub const ROUTES: &[Route] = &[
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/move",
        || post(start_move),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/move",
        || get(latest_move),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/move/cancel",
        || post(cancel_move),
    ),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

#[derive(Debug, Deserialize)]
pub struct MoveBody {
    /// 目标电脑；必须是该用户的（否则 404，不泄露存在性）。
    pub computer_id: String,
}

fn move_error(status: StatusCode, code: &str, message: &str) -> ApiError {
    ApiError::Structured {
        status,
        message: message.to_owned(),
        detail: json!({ "code": code }),
    }
}

fn conflict(code: &str, message: &str) -> ApiError {
    move_error(StatusCode::CONFLICT, code, message)
}

fn not_found(code: &str, message: &str) -> ApiError {
    move_error(StatusCode::NOT_FOUND, code, message)
}

fn move_json(item: &WorkspaceMove) -> Value {
    crate::workspace_move::view(item)
}

/// `POST /api/v1/workspaces/{workspace_id}/move`
///
/// 同步做**可当场拒绝**的检查（目标归属、源≠目标、running 回合、重复接单），
/// 其余不可预判的失败（目标起不来、复制失败）由 worker 落到 move 行的
/// `failed + error_code`，客户端从 `GET .../move` 读回。
pub async fn start_move(
    State(state): State<AppState>,
    principal: Principal,
    Path(workspace_id): Path<String>,
    Json(body): Json<MoveBody>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let target: ComputerId = body
        .computer_id
        .parse()
        .map_err(|_| not_found("computer_not_found", "电脑不存在"))?;
    let Some(target_computer) = state
        .stores
        .computers
        .get(&principal.user_id, target)
        .await
        .map_err(computer_store_error)?
    else {
        return Err(not_found("computer_not_found", "电脑不存在"));
    };
    let Some(source) = workspace.computer_id else {
        return Err(conflict(
            "workspace_not_bound",
            "工作区没有绑定电脑，不能跨电脑迁移",
        ));
    };
    if source == target_computer.id {
        return Err(conflict("same_computer", "工作区已经在这台电脑上"));
    }
    if state
        .stores
        .thread
        .workspace_has_running_run(workspace.id)
        .await?
    {
        return Err(conflict("workspace_busy", "工作区有在跑的回合"));
    }
    if state
        .stores
        .workspace
        .active_move(workspace.id)
        .await?
        .is_some()
    {
        return Err(conflict("move_in_progress", "该工作区已有进行中的迁移"));
    }

    let new = NewWorkspaceMove {
        id: uuid::Uuid::now_v7(),
        workspace_id: workspace.id,
        user_id: principal.user_id.clone(),
        source_computer_id: Some(source),
        target_computer_id: target_computer.id,
    };
    let created = match state.stores.workspace.create_move(new).await {
        Ok(created) => created,
        Err(roostbot_store::StoreError::Conflict(_)) => {
            // 并发下两个 POST 同时通过预检：部分唯一索引只让一个赢。
            return Err(conflict("move_in_progress", "该工作区已有进行中的迁移"));
        }
        Err(err) => return Err(err.into()),
    };

    // 有数据库才排队（内存模式没有 worker；测试直接调执行器）。
    if let Some(pool) = state.db.as_ref() {
        let payload = json!({ "move_id": created.id });
        if let Err(err) = roostbot_db::JobRepo::enqueue(pool, JOB_KIND, &payload, None).await {
            tracing::error!(move_id = %created.id, error = %err, "迁移任务入队失败");
            let _ = state
                .stores
                .workspace
                .finish_move(
                    created.id,
                    WorkspaceMovePhase::Failed,
                    Some("enqueue_failed"),
                )
                .await;
            return Err(ApiError::service_unavailable_with(
                json!({ "code": "move_enqueue_failed" }),
            ));
        }
    }

    tracing::info!(
        move_id = %created.id,
        workspace = %workspace.id,
        target = %target_computer.id,
        "已接受工作区迁移"
    );
    Ok((StatusCode::ACCEPTED, Json(move_json(&created))))
}

/// `GET /api/v1/workspaces/{workspace_id}/move`
pub async fn latest_move(
    State(state): State<AppState>,
    principal: Principal,
    Path(workspace_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let latest = state.stores.workspace.latest_move(workspace.id).await?;
    Ok(Json(latest.as_ref().map_or(Value::Null, move_json)))
}

/// `POST /api/v1/workspaces/{workspace_id}/move/cancel`
pub async fn cancel_move(
    State(state): State<AppState>,
    principal: Principal,
    Path(workspace_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    if let Some(cancelled) = state.stores.workspace.cancel_move(workspace.id).await? {
        tracing::info!(move_id = %cancelled.id, "已取消工作区迁移");
        return Ok(Json(move_json(&cancelled)));
    }
    // 没取消到：按最新一次解释（已结束原样返回；committing → 409）。
    match state.stores.workspace.latest_move(workspace.id).await? {
        None => Err(not_found("not_found", "该工作区没有迁移记录")),
        Some(item) if item.phase.is_terminal() => Ok(Json(move_json(&item))),
        Some(_) => Err(conflict("not_cancellable", "迁移已进入提交阶段，不能取消")),
    }
}

fn computer_store_error(err: roostbot_store::ComputerStoreError) -> ApiError {
    use roostbot_store::ComputerStoreError;
    match err {
        ComputerStoreError::NotFound(_) => not_found("computer_not_found", "电脑不存在"),
        ComputerStoreError::Conflict(message) => conflict("conflict", &message),
        other => {
            tracing::error!(error = %other, "读取电脑失败");
            ApiError::ServiceUnavailable("电脑存储不可用".to_owned())
        }
    }
}
