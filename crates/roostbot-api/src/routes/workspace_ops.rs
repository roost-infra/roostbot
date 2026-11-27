//! 工作区管理：复制、刷新体积、变更流、只读文件授权、图表批注。
//!
//! 这些接口都挂在 `workspaces/{id}` 下，但生命周期与文件元数据一致：
//! 事件、授权、批注都跟着工作区走，存储统一在 [`crate::state::Stores::files_meta`]。
//!
//! 两条边界：
//! 1. `duplicate` 复制的是**工作区目录树**，不复制 `.agents/`（记忆是用户的，
//!    不是工作区的）与 `.git/`；上限 5 000 文件 / 200 MiB，超限整棵回滚；
//! 2. `file-grant` 只授予**单个已存在的文件**，只读、带过期（上限 1 小时）。
//!
//! `POST /workspaces/reorder` 不在这里：它改的是工作区元数据，
//! 路由与 handler 都在 [`crate::routes::workspaces`]。

use std::path::Path;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use roostbot_core::WorkspaceId;
use roostbot_store::{FileGrant, NewWorkspaceEvent};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::files::normalize_relative;
use crate::routes::workspaces::{
    canonical_root, ensure_dir, ensure_dir_name_free, name_error, new_workspace, view,
    workspace_backend, workspace_for,
};
use crate::signing::{now_unix, rfc3339_of};
use crate::state::AppState;
use crate::workspace_copy::{CopyError, MAX_COPY_BYTES, MAX_COPY_FILES, copy_workspace_tree};
use crate::workspace_names::{checked_workspace_name, workspace_folder_name};
use axum::http::Method;
use axum::routing::{get, post};

use crate::routes::{Module, Route, route};

pub const ROUTES: &[Route] = &[
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/duplicate",
        || post(duplicate_workspace),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/refresh",
        || post(refresh_workspace),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/events",
        || get(list_events),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/file-grant",
        || post(create_file_grant),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/chart-annotations",
        || get(list_chart_annotations),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/chart-annotations",
        || post(upsert_chart_annotation),
    ),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 文件授权默认有效期（15 分钟）与上限（1 小时）。
pub const DEFAULT_GRANT_TTL_SECS: u64 = 900;
pub const MAX_GRANT_TTL_SECS: u64 = 3_600;

const DEFAULT_EVENTS_LIMIT: usize = 50;
const MAX_EVENTS_LIMIT: usize = 200;
const MAX_CHART_ID_CHARS: usize = 200;

#[derive(Debug, Deserialize)]
pub struct DuplicateBody {
    pub name: String,
}

#[derive(Debug, Deserialize, Default)]
pub struct EventsQuery {
    /// 上一次拿到的最大事件 id（0/缺省 = 从头）。
    #[serde(default)]
    pub after: Option<i64>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct FileGrantBody {
    pub path: String,
    /// 有效期（秒）。默认 900，上限 3600。
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct ChartAnnotationBody {
    pub chart_id: String,
    /// 整条替换的 JSON。兼容 `annotation` 字段名（前端历史命名）。
    #[serde(default, alias = "annotation")]
    pub payload: Option<Value>,
}

/// 写一条工作区变更事件；失败只记日志，**不让主操作跟着失败**。
///
/// 事件流是旁路可观测性：文件已经写成功却因为事件表抖动回 500，
/// 会让客户端以为写入失败而重试（可能覆盖别的写入）。
pub(crate) async fn record_event(
    state: &AppState,
    workspace_id: WorkspaceId,
    kind: &str,
    payload: Value,
) {
    let event = NewWorkspaceEvent {
        workspace_id,
        kind: kind.to_owned(),
        payload,
    };
    if let Err(err) = state.stores.files_meta.append_event(event).await {
        tracing::warn!(workspace = %workspace_id, kind, error = %err, "工作区事件写入失败");
    }
}

// ---------------------------------------------------------------- duplicate

/// `POST /api/v1/workspaces/{workspace_id}/duplicate`
///
/// 新建工作区并递归复制目录树；超限（5 000 文件 / 200 MiB）→ 409 `copy_too_large`，
/// 并把刚建的工作区与目录回滚掉，不留半个副本。
pub async fn duplicate_workspace(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<DuplicateBody>,
) -> Result<Response, ApiError> {
    let source = workspace_for(&state, &principal, &workspace_id).await?;
    let name = checked_workspace_name(&body.name).map_err(|error| name_error(&error))?;
    let dir_name = workspace_folder_name(&name).map_err(|error| name_error(&error))?;
    ensure_dir_name_free(&state, &principal.user_id, &dir_name, None).await?;
    let source_root = canonical_root(&state, &source)?;

    // 副本放在**源工作区的那台电脑**上：复制是目录树复制，换机器没有意义。
    let candidate = new_workspace(
        &state,
        &principal.user_id,
        &name,
        source.description.clone(),
        source.access,
        dir_name,
        source.computer_id,
    );
    let root = state.workspace_root(&candidate);
    ensure_dir(&root)?;
    let stored = state.stores.workspace.create(candidate).await?;

    let copy_result = copy_workspace_tree(&source_root, &root, MAX_COPY_FILES, MAX_COPY_BYTES);
    match copy_result {
        Ok(copied) => {
            record_event(
                &state,
                stored.id,
                "duplicate",
                json!({
                    "source_workspace_id": source.id,
                    "files": copied.files,
                    "bytes": copied.bytes,
                }),
            )
            .await;
            let location = format!("/api/v1/workspaces/{}", stored.id);
            let mut response = (StatusCode::CREATED, Json(view(&state, &stored))).into_response();
            response.headers_mut().insert(
                header::CONTENT_LOCATION,
                HeaderValue::from_str(&location)
                    .map_err(|_| ApiError::Internal("Content-Location 头非法".to_owned()))?,
            );
            Ok(response)
        }
        Err(err) => {
            // 回滚：先删目录再删元数据（顺序反了会留下没有归属的目录）。
            let _ = std::fs::remove_dir_all(&root);
            if let Err(cleanup) = state
                .stores
                .workspace
                .delete(stored.id, &principal.user_id)
                .await
            {
                tracing::warn!(workspace = %stored.id, error = %cleanup, "回滚复制出的工作区失败");
            }
            match err {
                CopyError::TooLarge { files, bytes } => Err(ApiError::conflict_with(json!({
                    "code": "copy_too_large",
                    "files": files,
                    "bytes": bytes,
                    "max_files": MAX_COPY_FILES,
                    "max_bytes": MAX_COPY_BYTES,
                }))),
                CopyError::Io(kind) => {
                    tracing::error!(workspace = %source.id, error = %kind, "复制工作区失败");
                    Err(ApiError::Internal("复制工作区失败".to_owned()))
                }
            }
        }
    }
}

// ---------------------------------------------------------------- refresh

/// `POST /api/v1/workspaces/{workspace_id}/refresh`
///
/// 只重算文件数与体积，不重建目录。`.agents/` 是记忆挂载点，不算进工作区体积。
pub async fn refresh_workspace(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let root = canonical_root(&state, &workspace)?;
    let (files, bytes) = tree_stats(&root);
    Ok(Json(json!({ "files": files, "bytes": bytes })))
}

fn tree_stats(root: &Path) -> (u64, u64) {
    let mut files = 0_u64;
    let mut bytes = 0_u64;
    walk_stats(root, &mut files, &mut bytes);
    (files, bytes)
}

fn walk_stats(dir: &Path, files: &mut u64, bytes: &mut u64) {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in read_dir.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        if file_type.is_dir() {
            if name == ".agents" {
                continue;
            }
            walk_stats(&entry.path(), files, bytes);
        } else if file_type.is_file() {
            *files = files.saturating_add(1);
            *bytes = bytes.saturating_add(entry.metadata().map_or(0, |meta| meta.len()));
        }
    }
}

// ---------------------------------------------------------------- events

/// `GET /api/v1/workspaces/{workspace_id}/events?after=&limit=`
///
/// 轮询式变更流（不做 SSE）：`after` 是上一次的最大 id，返回按 id 升序的事件。
pub async fn list_events(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Query(query): Query<EventsQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let after = query.after.unwrap_or(0).max(0);
    let limit = query
        .limit
        .unwrap_or(DEFAULT_EVENTS_LIMIT)
        .clamp(1, MAX_EVENTS_LIMIT);
    let events = state
        .stores
        .files_meta
        .list_events(workspace.id, after, limit)
        .await?;
    let next_after = events.last().map_or(after, |event| event.id);
    let items: Vec<Value> = events
        .iter()
        .map(|event| {
            json!({
                "id": event.id,
                "kind": event.kind,
                "payload": event.payload,
                "created_at": event.created_at,
            })
        })
        .collect();
    Ok(Json(json!({
        "items": items,
        "next_after": next_after,
    })))
}

// ---------------------------------------------------------------- file-grant

/// `POST /api/v1/workspaces/{workspace_id}/file-grant`
///
/// 只读、单文件、带过期。目录 → 400 `grant_target_invalid`；不存在 → 404。
pub async fn create_file_grant(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<FileGrantBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let backend = workspace_backend(&state, &workspace)?;
    let path = normalize_relative(&body.path)?;
    let target = backend
        .resolve_for_read(&path)
        .map_err(crate::routes::files::map_file_error)?;

    let metadata = tokio::fs::metadata(&target).await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            ApiError::NotFound("文件不存在".to_owned())
        } else {
            ApiError::Internal("读取文件元数据失败".to_owned())
        }
    })?;
    if metadata.is_dir() {
        return Err(ApiError::bad_request_with(json!({
            "code": "grant_target_invalid",
            "reason": "只能授权单个文件，不能授权目录",
        })));
    }

    let ttl = body
        .ttl_seconds
        .unwrap_or(DEFAULT_GRANT_TTL_SECS)
        .clamp(1, MAX_GRANT_TTL_SECS);
    let expires_at = now_unix() + i64::try_from(ttl).unwrap_or(i64::MAX);
    let expires_at = rfc3339_of(expires_at);
    // 令牌不可枚举：两个 UUIDv7 拼起来（64 hex 字符）。
    let token = format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple());

    let grant = FileGrant {
        token: token.clone(),
        workspace_id: workspace.id,
        path,
        expires_at: expires_at.clone(),
        created_at: String::new(),
    };
    state.stores.files_meta.create_grant(grant).await?;
    Ok(Json(json!({
        "token": token,
        "expires_at": expires_at,
    })))
}

// ---------------------------------------------------------------- chart annotations

/// `GET /api/v1/workspaces/{workspace_id}/chart-annotations`
///
/// `items` 是扁平列表；`by_chart_id` 是按 `chart_id` 分组的视图（前端两处都在用）。
pub async fn list_chart_annotations(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let annotations = state
        .stores
        .files_meta
        .list_annotations(workspace.id)
        .await?;

    let items: Vec<Value> = annotations
        .iter()
        .map(|annotation| {
            json!({
                "id": annotation.id,
                "chart_id": annotation.chart_id,
                "payload": annotation.payload,
                "created_at": annotation.created_at,
                "updated_at": annotation.updated_at,
            })
        })
        .collect();
    let by_chart: Map<String, Value> = annotations
        .iter()
        .map(|annotation| (annotation.chart_id.clone(), annotation.payload.clone()))
        .collect();
    Ok(Json(json!({
        "items": items,
        "by_chart_id": by_chart,
    })))
}

/// `POST /api/v1/workspaces/{workspace_id}/chart-annotations`
///
/// 整条替换（PATCH 语义）：同一 `chart_id` 只有一条，后写覆盖前写。
pub async fn upsert_chart_annotation(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<ChartAnnotationBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let chart_id = body.chart_id.trim();
    if chart_id.is_empty() || chart_id.chars().count() > MAX_CHART_ID_CHARS {
        return Err(ApiError::bad_request_with(json!({
            "code": "chart_id_invalid",
            "max_chars": MAX_CHART_ID_CHARS,
        })));
    }
    let payload = body.payload.unwrap_or(Value::Null);
    let annotation = state
        .stores
        .files_meta
        .upsert_annotation(Uuid::now_v7(), workspace.id, chart_id, payload)
        .await?;
    Ok(Json(json!({
        "id": annotation.id,
        "chart_id": annotation.chart_id,
        "payload": annotation.payload,
        "created_at": annotation.created_at,
        "updated_at": annotation.updated_at,
    })))
}
