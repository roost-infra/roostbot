//! Workflow HTTP 面（issue #180，8 条路由）。
//!
//! 定义 CRUD + 运行账本 + SSE。保存前与 run 前都走 `roostbot-workflow`
//! 的同一套校验；运行只入队 `workflow_run` job，不在请求线程里跑 DAG。

use std::convert::Infallible;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use roostbot_core::RunId;
use roostbot_protocol::{Frame, Notification, frame_id};
use roostbot_store::{WorkflowRun, WorkflowRunStatus};
use roostbot_workflow::{RunRequest, WorkflowDefinition, WorkflowError, validate_name};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;
use crate::workflow_service::{
    create_run, delete_definition, get_definition, list_summaries, params_or_empty, save_definition,
};

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/workflows", || get(list_workflows)),
    // 静态段放在 `{name}` 之前：axum 静态优先，但把顺序写清楚避免读错。
    route(Method::GET, "/api/v1/workflows/runs/{run_id}", || {
        get(get_run)
    }),
    route(
        Method::POST,
        "/api/v1/workflows/runs/{run_id}/cancel",
        || post(cancel_run),
    ),
    route(
        Method::GET,
        "/api/v1/workflows/runs/{run_id}/events",
        || get(stream_events),
    ),
    route(Method::GET, "/api/v1/workflows/{name}", || {
        get(get_workflow)
    }),
    route(Method::PUT, "/api/v1/workflows/{name}", || {
        put(put_workflow)
    }),
    route(Method::DELETE, "/api/v1/workflows/{name}", || {
        delete(delete_workflow)
    }),
    route(Method::POST, "/api/v1/workflows/{name}/run", || {
        post(run_workflow)
    }),
];

/// 本模块的路由集合。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

fn workflow_not_found() -> ApiError {
    ApiError::not_found_with(json!({ "code": "workflow_not_found" }))
}

fn run_not_found() -> ApiError {
    ApiError::not_found_with(json!({ "code": "workflow_run_not_found" }))
}

fn invalid_run_id(raw: &str) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_run_id",
        "run_id": raw,
        "message": "run_id 不是合法 UUID",
    }))
}

fn map_workflow_error(err: WorkflowError) -> ApiError {
    let code = err.code();
    let message = err.to_string();
    match err {
        WorkflowError::NotFound(_) => workflow_not_found(),
        WorkflowError::AlreadyExists(_) => ApiError::conflict_with(json!({
            "code": "workflow_exists",
            "message": message,
            "hint": "同名 workflow 已存在；用 PUT 更新或先删除",
        })),
        WorkflowError::VersionConflict => ApiError::conflict_with(json!({
            "code": "version_conflict",
            "message": "expected_version 与当前版本不一致",
        })),
        WorkflowError::Validation { message, .. } => ApiError::bad_request_with(json!({
            "code": code,
            "message": message,
        })),
        WorkflowError::InvalidParams(_) => ApiError::bad_request_with(json!({
            "code": "invalid_params",
            "message": message,
        })),
        WorkflowError::Store(_) => ApiError::service_unavailable_with(json!({
            "code": "workflow_store_unavailable",
            "message": message,
        })),
        other => {
            tracing::error!(code = other.code(), error = %other, "workflow 请求失败");
            ApiError::Internal("workflow 内部错误".to_owned())
        }
    }
}

fn run_json(run: &WorkflowRun, steps: Vec<Value>) -> Value {
    json!({
        "run_id": run.id,
        "workflow_id": run.workflow_id,
        "name": run.name,
        "thread_id": run.thread_id,
        "parent_run_id": run.parent_run_id,
        "status": run.status.as_str(),
        "params": run.params,
        "result_ref": run.result_ref,
        "error": run.error,
        "tokens": run.tokens,
        "current_step": run.current_step,
        "started_at": run.started_at,
        "ended_at": run.ended_at,
        "created_at": run.created_at,
        "steps": steps,
    })
}

/// `GET /api/v1/workflows`
pub async fn list_workflows(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let workflows = list_summaries(&state, &principal.user_id)
        .await
        .map_err(map_workflow_error)?;
    Ok(Json(json!({
        "workflows": workflows,
        "total": workflows.len(),
    })))
}

/// `GET /api/v1/workflows/{name}`
pub async fn get_workflow(
    State(state): State<AppState>,
    principal: Principal,
    Path(name): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let (definition, source, version) = get_definition(&state, &principal.user_id, &name)
        .await
        .map_err(map_workflow_error)?;
    Ok(Json(json!({
        "name": name,
        "description": definition.description,
        "source": source,
        "version": version,
        "valid": true,
        "definition": definition,
    })))
}

#[derive(Debug, Deserialize)]
pub struct PutBody {
    /// 定义本身。允许客户端把定义包在 `{"definition": {...}}` 里。
    pub definition: Value,
    #[serde(default)]
    pub description: Option<String>,
    /// 乐观并发：与当前 version 不一致 → 409。
    #[serde(default)]
    pub expected_version: Option<i64>,
}

/// `PUT /api/v1/workflows/{name}`
pub async fn put_workflow(
    State(state): State<AppState>,
    principal: Principal,
    Path(name): Path<String>,
    body: Option<Json<PutBody>>,
) -> Result<Json<Value>, ApiError> {
    let Json(body) = body.ok_or_else(|| {
        ApiError::bad_request_with(json!({
            "code": "definition_required",
            "message": "请求体必须包含 definition",
        }))
    })?;
    let definition = WorkflowDefinition::from_value(body.definition)
        .map_err(|err| map_workflow_error(WorkflowError::from(err)))?;
    let summary = save_definition(
        &state,
        &principal.user_id,
        &name,
        body.description,
        definition,
        body.expected_version,
    )
    .await
    .map_err(map_workflow_error)?;
    Ok(Json(json!({
        "name": summary.name,
        "description": summary.description,
        "source": summary.source,
        "valid": summary.valid,
        "version": summary.version,
    })))
}

/// `DELETE /api/v1/workflows/{name}`
pub async fn delete_workflow(
    State(state): State<AppState>,
    principal: Principal,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    if let Err(err) = validate_name(&name) {
        return Err(map_workflow_error(err));
    }
    let deleted = delete_definition(&state, &principal.user_id, &name)
        .await
        .map_err(map_workflow_error)?;
    if deleted {
        Ok(StatusCode::NO_CONTENT.into_response())
    } else {
        Err(workflow_not_found())
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct RunBody {
    #[serde(default)]
    pub params: Option<Value>,
    /// 子 agent 的父线程。缺失 → 400（automation / 前端都已有线程）。
    #[serde(default)]
    pub thread_id: Option<String>,
}

/// `POST /api/v1/workflows/{name}/run`
pub async fn run_workflow(
    State(state): State<AppState>,
    principal: Principal,
    Path(name): Path<String>,
    body: Option<Json<RunBody>>,
) -> Result<Response, ApiError> {
    let Json(body) = body.unwrap_or_else(|| Json(RunBody::default()));
    let raw_thread = body
        .thread_id
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .ok_or_else(|| {
            ApiError::bad_request_with(json!({
                "code": "thread_id_required",
                "message": "运行 workflow 需要 thread_id（子 agent 的父线程）",
            }))
        })?;
    let thread_id: roostbot_core::ThreadId = raw_thread.parse().map_err(|_| {
        ApiError::bad_request_with(json!({
            "code": "invalid_thread_id",
            "thread_id": raw_thread,
        }))
    })?;
    let owner = state.stores.thread.owner(thread_id).await?;
    if owner.as_deref() != Some(principal.user_id.as_str()) {
        return Err(ApiError::NotFound("线程不存在".to_owned()));
    }

    let created = create_run(
        &state,
        &principal.user_id,
        RunRequest {
            workflow: name,
            params: params_or_empty(body.params),
            thread_id: thread_id.as_uuid(),
            parent_run_id: None,
            description: None,
        },
    )
    .await
    .map_err(map_workflow_error)?;

    // 打开事件通道（单进程 / 配置了 Redis·NATS 总线时 worker 的帧能到这里）。
    state.runs.open(thread_id, RunId::from_uuid(created.run_id));
    let location = format!("/api/v1/workflows/runs/{}", created.run_id);
    let mut response = (
        StatusCode::ACCEPTED,
        Json(json!({
            "run_id": created.run_id,
            "thread_id": created.thread_id,
            "status": created.status,
        })),
    )
        .into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(&location).expect("location 是合法头值"),
    );
    Ok(response)
}

/// `GET /api/v1/workflows/runs/{run_id}`
pub async fn get_run(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let run_id = parse_run_id(&raw)?;
    let run = load_owned_run(&state, &principal, run_id).await?;
    let steps = state
        .stores
        .workflow
        .list_steps(run_id)
        .await
        .map_err(|err| map_workflow_error(WorkflowError::Store(err.to_string())))?
        .into_iter()
        .map(|step| {
            json!({
                "step_id": step.step_id,
                "attempt": step.attempt,
                "status": step.status,
                "output_ref": step.output_ref,
                "error": step.error,
                "started_at": step.started_at,
                "ended_at": step.ended_at,
            })
        })
        .collect();
    Ok(Json(run_json(&run, steps)))
}

/// `POST /api/v1/workflows/runs/{run_id}/cancel`
pub async fn cancel_run(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let run_id = parse_run_id(&raw)?;
    let run = load_owned_run(&state, &principal, run_id).await?;
    if run.status.is_terminal() {
        return Ok(Json(json!({
            "run_id": run_id,
            "status": run.status.as_str(),
            "cancelled": false,
        })));
    }
    let cancelled = state
        .stores
        .workflow
        .cancel_run(run_id, &principal.user_id)
        .await
        .map_err(|err| map_workflow_error(WorkflowError::Store(err.to_string())))?;
    let status = if cancelled || run.status == WorkflowRunStatus::Cancelled {
        WorkflowRunStatus::Cancelled
    } else {
        run.status
    };
    Ok(Json(json!({
        "run_id": run_id,
        "status": status.as_str(),
        "cancelled": cancelled,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct EventsQuery {
    #[serde(default)]
    pub after: Option<u64>,
}

/// `GET /api/v1/workflows/runs/{run_id}/events`
pub async fn stream_events(
    State(state): State<AppState>,
    principal: Principal,
    Path(raw): Path<String>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let run_id = parse_run_id(&raw)?;
    load_owned_run(&state, &principal, run_id).await?;
    let after = query.after.or_else(|| last_event_seq(&headers));
    let subscription = state
        .runs
        .subscribe(RunId::from_uuid(run_id), after)
        .ok_or_else(|| {
            ApiError::not_found_with(json!({
                "code": "workflow_events_unavailable",
                "message": "run 事件流不在本进程（或已过期）；用 GET /runs/{id} 读账本",
            }))
        })?;

    let stream = async_stream::stream! {
        let crate::frame_bus::FrameSubscription { replay, live } = subscription;
        let mut rx = live;
        for frame in replay {
            let terminal = is_terminal(&frame);
            yield Ok::<_, Infallible>(sse_event(&frame));
            if terminal {
                return;
            }
        }
        loop {
            match rx.recv().await {
                Ok(frame) => {
                    let terminal = is_terminal(&frame);
                    yield Ok::<_, Infallible>(sse_event(&frame));
                    if terminal {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(%run_id, skipped, "workflow SSE 订阅者落后");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    };

    let mut response = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keepalive"),
        )
        .into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    Ok(response)
}

fn parse_run_id(raw: &str) -> Result<Uuid, ApiError> {
    raw.parse().map_err(|_| invalid_run_id(raw))
}

async fn load_owned_run(
    state: &AppState,
    principal: &Principal,
    run_id: Uuid,
) -> Result<WorkflowRun, ApiError> {
    let run = state
        .stores
        .workflow
        .get_run(run_id)
        .await
        .map_err(|err| map_workflow_error(WorkflowError::Store(err.to_string())))?
        .ok_or_else(run_not_found)?;
    if run.owner_id != principal.user_id {
        return Err(run_not_found());
    }
    Ok(run)
}

fn last_event_seq(headers: &HeaderMap) -> Option<u64> {
    headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.rsplit('#').next())
        .and_then(|seq| seq.parse().ok())
}

fn is_terminal(frame: &Frame) -> bool {
    matches!(
        frame.notification,
        Notification::WorkflowCompleted { .. }
            | Notification::WorkflowFailed { .. }
            | Notification::WorkflowCancelled { .. }
    )
}

fn sse_event(frame: &Frame) -> SseEvent {
    let data = serde_json::to_string(frame).unwrap_or_else(|_| "{}".to_owned());
    SseEvent::default()
        .id(frame_id(frame))
        .event(frame.notification.type_name())
        .data(data)
}
