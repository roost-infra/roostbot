//! 工作区文件接口：列目录、读、写、删、上传。
//!
//! **全部复用 `roostbot_tools::FileSystem`**：路径越界防护（先拒绝、再拼接、
//! 最后 canonicalize 校验前缀）与写策略只有一套实现，这里只负责：
//! 1. 组装每请求的文件系统（`workspaces::workspace_composite_fs`：默认后端 =
//!    工作区目录，`.agents/user` / `.agents/workspace` / `.agents/skills` 是挂载点）；
//! 2. 把 `ToolError` 映射成契约里的状态码与 `code`（[`map_file_error`]）；
//! 3. HTTP 形状（JSON）。
//!
//! 挂载点是"记忆 = 文件系统"的全部秘密：模型写 `.agents/user/a.md` 与写普通文件
//! 走同一个接口，容量 / 越权 / 只读策略都在组合层判（见 `CompositeFs`）。
//!
//! 上传只有**单次**一种形状（`content_base64`），v1 不做分片/断点续传。

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use base64::Engine as _;
use roostbot_agent::tool::ToolError;
use roostbot_tools::RemoveOutcome;
use roostbot_tools::fs::MAX_WRITE_BYTES;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::workspaces::{workspace_composite_fs, workspace_for};
use crate::state::AppState;
use axum::http::Method;
use axum::routing::{delete, get, post, put};

use crate::routes::{Module, Route, route};

pub const ROUTES: &[Route] = &[
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/files",
        || get(list_files),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/files/read",
        || get(read_file),
    ),
    route(
        Method::PUT,
        "/api/v1/workspaces/{workspace_id}/files/write",
        || put(write_file),
    ),
    route(
        Method::DELETE,
        "/api/v1/workspaces/{workspace_id}/files",
        || delete(delete_entry),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/files/upload",
        || post(upload_file),
    ),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 列目录的递归深度上限：再深就不是"看一眼目录"，该用专门的文件浏览器接口了。
const MAX_DEPTH: u32 = 5;

/// 列目录默认路径：根目录。
const ROOT_PATH: &str = ".";

// ---------------------------------------------------------------- 请求 / 响应

#[derive(Debug, Deserialize, Default)]
pub struct ListFilesQuery {
    /// 相对工作区根目录；不传就是根目录。
    #[serde(default)]
    pub path: Option<String>,
    /// 递归深度，默认 1（只看当前目录）。
    #[serde(default)]
    pub depth: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct ReadFileQuery {
    /// 相对工作区根目录的文件路径。
    pub path: String,
    /// 起始行号（从 1 开始），默认 1。
    #[serde(default)]
    pub offset: Option<usize>,
    /// 最多读取多少行；默认（也是上限）2000。
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct DeleteQuery {
    /// 相对工作区根目录的文件或**空**目录。
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct WriteBody {
    pub path: String,
    pub content: String,
    /// 自动创建缺失的父目录，默认 `true`。
    #[serde(default = "default_create_dirs")]
    pub create_dirs: bool,
}

#[derive(Debug, Deserialize)]
pub struct UploadBody {
    /// 目标路径（相对工作区根目录）。
    pub path: String,
    /// 文件内容（base64，标准字母表，带 `=` 填充）。
    pub content_base64: String,
    #[serde(default = "default_create_dirs")]
    pub create_dirs: bool,
}

const fn default_create_dirs() -> bool {
    true
}

#[derive(Debug, Serialize)]
struct EntryDto {
    /// 相对被列举目录的路径，分隔符统一为 `/`。
    path: String,
    /// `file` | `dir`。
    kind: &'static str,
    size: u64,
}

// ---------------------------------------------------------------- 错误映射

/// `ToolError` → 契约里的状态码 + `code`。
///
/// - 越界/非法路径 → 400 `path_invalid`（`reason` 只含相对路径）
/// - 写被策略禁止 → 403 `write_denied`
/// - 目录非空 → 409 `directory_not_empty`
/// - 不存在 → 404（与"无权查看"同一形状）
/// - 其余 I/O 失败 → 400（客户端给的目标本身不可读写）
pub(crate) fn map_file_error(err: ToolError) -> ApiError {
    match err {
        ToolError::InvalidArgs(reason) => ApiError::PathInvalid { reason },
        ToolError::Refused(_) => ApiError::WriteDenied,
        ToolError::Conflict(_) => ApiError::DirectoryNotEmpty,
        ToolError::NotFound(_) => ApiError::NotFound("文件或目录不存在".to_owned()),
        ToolError::Failed(message) => ApiError::BadRequest(message),
        // 记忆容量超限：413 + `memory_full`（不静默截断，也不当成参数错误）。
        ToolError::QuotaExceeded(message) => ApiError::payload_too_large_with(json!({
            "code": "memory_full",
            "message": message,
        })),
        ToolError::Timeout => ApiError::ServiceUnavailable("文件操作超时".to_owned()),
        // 文件工具不会返回它（审批只挂在 `run_command` 上），但映射必须穷尽：
        // 契约语义是"要人点头"，HTTP 面按 403 处理，不假装成功。
        ToolError::NeedsApproval(reason) => ApiError::Forbidden(reason),
    }
}

pub(crate) fn normalize_rel(raw: Option<&str>) -> String {
    raw.map(str::trim)
        .filter(|path| !path.is_empty())
        .unwrap_or(ROOT_PATH)
        .to_owned()
}

/// 删除工作区根目录是禁止的：`path="."` 会解析到根，空目录下会真把根删掉。
pub(crate) fn reject_root_delete(path: &str) -> Result<(), ApiError> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == ROOT_PATH || trimmed == "./" || trimmed == "/" {
        return Err(ApiError::PathInvalid {
            reason: "不能删除工作区根目录".to_owned(),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------- 处理函数

/// `GET /api/v1/workspaces/{workspace_id}/files?path=&depth=`
pub async fn list_files(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Query(query): Query<ListFilesQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let fs = workspace_composite_fs(&state, &principal, &workspace)?;

    let path = normalize_rel(query.path.as_deref());
    let depth = query.depth.unwrap_or(1).clamp(1, MAX_DEPTH);
    let listing = fs.list_dir(&path, depth).await.map_err(map_file_error)?;

    let entries: Vec<EntryDto> = listing
        .entries
        .iter()
        .map(|entry| EntryDto {
            path: entry.path.clone(),
            kind: match entry.kind {
                roostbot_tools::fs::EntryKind::File => "file",
                roostbot_tools::fs::EntryKind::Dir => "dir",
            },
            size: entry.size,
        })
        .collect();

    Ok(Json(json!({
        "path": path,
        "entries": entries,
        "truncated": listing.truncated,
    })))
}

/// `GET /api/v1/workspaces/{workspace_id}/files/read?path=&offset=&limit=`
pub async fn read_file(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Query(query): Query<ReadFileQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let fs = workspace_composite_fs(&state, &principal, &workspace)?;

    let result = fs
        .read_file(&query.path, query.offset.unwrap_or(1), query.limit)
        .await
        .map_err(map_file_error)?;

    Ok(Json(json!({
        "path": query.path,
        "content": result.content,
        "truncated": result.truncated,
        "total_lines": result.total_lines,
    })))
}

/// `PUT /api/v1/workspaces/{workspace_id}/files/write`
pub async fn write_file(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<WriteBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let fs = workspace_composite_fs(&state, &principal, &workspace)?;

    fs.write_file(&body.path, &body.content, body.create_dirs)
        .await
        .map_err(map_file_error)?;

    Ok(Json(json!({
        "path": body.path,
        "size_bytes": body.content.len(),
    })))
}

/// `DELETE /api/v1/workspaces/{workspace_id}/files?path=`
///
/// 只删文件或**空**目录；非空目录 409（递归删除不在这里做）。
pub async fn delete_entry(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Query(query): Query<DeleteQuery>,
) -> Result<StatusCode, ApiError> {
    reject_root_delete(&query.path)?;
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let fs = workspace_composite_fs(&state, &principal, &workspace)?;

    let outcome = fs.remove(&query.path).await.map_err(map_file_error)?;
    tracing::debug!(
        workspace = %workspace.id,
        path = %query.path,
        kind = match outcome {
            RemoveOutcome::File => "file",
            RemoveOutcome::Dir => "dir",
        },
        "已删除工作区文件"
    );
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/workspaces/{workspace_id}/files/upload`
///
/// v1 只有**单次**上传：JSON `{path, content_base64}`。分片（`files/uploads/*`）
/// 与 `download-url` 留给批次 2（见 `docs/batches/README.md`）。
pub async fn upload_file(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<UploadBody>,
) -> Result<impl IntoResponse, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let fs = workspace_composite_fs(&state, &principal, &workspace)?;

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(body.content_base64.trim())
        .map_err(|err| ApiError::BadRequest(format!("content_base64 不是合法 base64: {err}")))?;
    if bytes.len() > MAX_WRITE_BYTES {
        return Err(ApiError::BadRequest(format!(
            "内容超过 1 MiB 上限（{} 字节）",
            bytes.len()
        )));
    }
    let content = String::from_utf8(bytes)
        .map_err(|_| ApiError::BadRequest("content_base64 解码后不是合法 UTF-8".to_owned()))?;

    fs.write_file(&body.path, &content, body.create_dirs)
        .await
        .map_err(map_file_error)?;

    tracing::info!(
        workspace = %workspace.id,
        path = %body.path,
        size = content.len(),
        "单次上传完成"
    );
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "path": body.path,
            "size_bytes": content.len(),
        })),
    ))
}
