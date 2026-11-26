//! memo（用户上传的资料）：`/api/v1/memo/user/*`。
//!
//! 与记忆的分工（`docs/design/memory.md` §2 的三层）：
//! - 记忆是 agent 自己写的，挂在 `.agents/user/` / `.agents/workspace/`；
//! - memo 是**用户上传**的资料，自己一层目录（`<data_dir>/memo/<user_id>/`），
//!   v1 **不挂载**到工作区，也不做 PDF 抽取 / 索引重建（明确不做，见批次文档 §7）。
//!
//! 因此 `regenerate` 在 v1 是"重新生成清单"而不是"重建索引"：返回当前磁盘上的
//! 文件列表与时间戳，**不解析 PDF、不写索引文件**——避免造出一个没人消费的索引。
//!
//! 容量：与文件接口同一套上限（单文件 1 MiB，`LocalFs` 自己判）。memo 是用户自己的
//! 资料，不占记忆的 8 MiB 配额。

use axum::Json;
use axum::extract::{Query, State};
use axum::http::Method;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use base64::Engine as _;
use chrono::{SecondsFormat, Utc};
use roostbot_policy::SandboxPolicy;
use roostbot_tools::fs::MAX_WRITE_BYTES;
use roostbot_tools::{EntryKind, FileSystem, LocalFs};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::files::{map_file_error, normalize_rel, reject_root_delete};
use crate::routes::workspaces::ensure_dir;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/memo/user", || get(list)),
    route(Method::GET, "/api/v1/memo/user/read", || get(read)),
    route(Method::GET, "/api/v1/memo/user/download", || get(download)),
    route(Method::PUT, "/api/v1/memo/user/write", || put(write)),
    route(Method::POST, "/api/v1/memo/user/upload", || post(upload)),
    route(Method::DELETE, "/api/v1/memo/user", || delete(remove)),
    route(Method::POST, "/api/v1/memo/user/regenerate", || {
        post(regenerate)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

const ROOT_PATH: &str = ".";
const MAX_DEPTH: u32 = 5;

#[derive(Debug, Deserialize, Default)]
pub struct ListQuery {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub depth: Option<u32>,
}

/// 删除用：缺 `path` 时按根目录处理，交给 `reject_root_delete` 给 400 `path_invalid`，
/// 而不是让 axum 的 Query 提取器回一段纯文本（错误体形状必须是 `{"detail":…}`）。
#[derive(Debug, Deserialize, Default)]
pub struct DeleteQuery {
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct DownloadQuery {
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct ReadQuery {
    pub path: String,
    #[serde(default)]
    pub offset: Option<usize>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct WriteBody {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Deserialize)]
pub struct UploadBody {
    pub path: String,
    /// 文件内容（base64，标准字母表，带 `=` 填充）。
    pub content_base64: String,
}

/// memo 根目录的文件系统（服务端自己的目录，写权限不由工作区 `access` 管）。
fn memo_fs(state: &AppState, principal: &Principal) -> Result<LocalFs, ApiError> {
    let root = state.stores.memory.memo_root(&principal.user_id);
    ensure_dir(&root)?;
    Ok(LocalFs::new(root, SandboxPolicy::DangerFullAccess))
}

fn entry_json(entry: &roostbot_tools::DirEntry) -> Value {
    json!({
        "path": entry.path,
        "kind": match entry.kind {
            EntryKind::File => "file",
            EntryKind::Dir => "dir",
        },
        "size": entry.size,
    })
}

/// `GET /api/v1/memo/user?path=&depth=`
pub async fn list(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let fs = memo_fs(&state, &principal)?;
    let path = normalize_rel(query.path.as_deref());
    let depth = query.depth.unwrap_or(1).clamp(1, MAX_DEPTH);
    let listing = fs.list_dir(&path, depth).await.map_err(map_file_error)?;
    let entries: Vec<Value> = listing.entries.iter().map(entry_json).collect();
    Ok(Json(json!({
        "scope": "memo",
        "path": path,
        "entries": entries,
        "truncated": listing.truncated,
    })))
}

/// `GET /api/v1/memo/user/read?path=&offset=&limit=`
pub async fn read(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ReadQuery>,
) -> Result<Json<Value>, ApiError> {
    let fs = memo_fs(&state, &principal)?;
    let result = fs
        .read_file(&query.path, query.offset.unwrap_or(1), query.limit)
        .await
        .map_err(map_file_error)?;
    Ok(Json(json!({
        "scope": "memo",
        "path": query.path,
        "content": result.content,
        "size_bytes": result.content.len(),
        "truncated": result.truncated,
        "total_lines": result.total_lines,
    })))
}

/// 下载文件名：只用于 `Content-Disposition`，去掉会破坏头值的字符。
fn download_filename(path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or("memo.txt");
    let cleaned: String = base
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '"' | '\\' | '/') {
                '_'
            } else {
                ch
            }
        })
        .collect();
    if cleaned.is_empty() {
        "memo.txt".to_owned()
    } else {
        cleaned
    }
}

/// `GET /api/v1/memo/user/download?path=`
///
/// 返回原始文本（`text/plain`）并带 `Content-Disposition: attachment`。
/// 二进制资料（PDF 原文件）v1 只做了 base64 文本上传，下载按 UTF-8 文本处理。
pub async fn download(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<DownloadQuery>,
) -> Result<Response, ApiError> {
    let fs = memo_fs(&state, &principal)?;
    let result = fs
        .read_file(&query.path, 1, None)
        .await
        .map_err(map_file_error)?;
    let disposition = format!(
        "attachment; filename=\"{}\"",
        download_filename(&query.path)
    );
    let mut response = (StatusCode::OK, result.content).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    Ok(response)
}

/// `PUT /api/v1/memo/user/write`
pub async fn write(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<WriteBody>,
) -> Result<Json<Value>, ApiError> {
    let fs = memo_fs(&state, &principal)?;
    fs.write_file(&body.path, &body.content, true)
        .await
        .map_err(map_file_error)?;
    Ok(Json(json!({
        "path": body.path,
        "size_bytes": body.content.len(),
    })))
}

/// `POST /api/v1/memo/user/upload`
///
/// 单次上传，形状与 `files/upload` 一致（`content_base64`），不做分片。
pub async fn upload(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<UploadBody>,
) -> Result<Response, ApiError> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(body.content_base64.trim())
        .map_err(|err| ApiError::BadRequest(format!("content_base64 不是合法 base64: {err}")))?;
    if bytes.len() > MAX_WRITE_BYTES {
        return Err(ApiError::payload_too_large_with(json!({
            "code": "memo_too_large",
            "limit_bytes": MAX_WRITE_BYTES,
            "size_bytes": bytes.len(),
        })));
    }
    let content = String::from_utf8(bytes)
        .map_err(|_| ApiError::BadRequest("content_base64 解码后不是合法 UTF-8".to_owned()))?;

    let fs = memo_fs(&state, &principal)?;
    fs.write_file(&body.path, &content, true)
        .await
        .map_err(map_file_error)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "path": body.path,
            "size_bytes": content.len(),
        })),
    )
        .into_response())
}

/// `DELETE /api/v1/memo/user?path=`
pub async fn remove(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<DeleteQuery>,
) -> Result<StatusCode, ApiError> {
    let path = normalize_rel(query.path.as_deref());
    reject_root_delete(&path)?;
    let fs = memo_fs(&state, &principal)?;
    fs.remove(&path).await.map_err(map_file_error)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/memo/user/regenerate`
///
/// v1 语义：**重新生成清单**（当前磁盘上的文件 + 时间戳），不解析 PDF、不建索引。
/// 批次文档明确把"PDF 抽取与索引重建"划出范围，这里返回 `indexed: false` 说明清楚。
pub async fn regenerate(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let fs = memo_fs(&state, &principal)?;
    let listing = match fs.list_dir(ROOT_PATH, MAX_DEPTH).await {
        Ok(listing) => listing,
        Err(roostbot_agent::tool::ToolError::NotFound(_)) => roostbot_tools::ListDirResult {
            entries: Vec::new(),
            truncated: false,
        },
        Err(err) => return Err(map_file_error(err)),
    };
    let files: Vec<Value> = listing
        .entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::File)
        .map(entry_json)
        .collect();
    Ok(Json(json!({
        "scope": "memo",
        "items": files,
        "truncated": listing.truncated,
        "indexed": false,
        "regenerated_at": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    })))
}
