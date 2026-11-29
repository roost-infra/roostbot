//! 工作区文件接口：列目录、读、写、删、单次上传，以及批次 1b 的进阶能力：
//! 分片上传、流式下载、签名下载链接、路径解析、只读文件授权。
//!
//! **全部复用 `roostbot_tools::FileSystem` / `LocalFs`**：路径越界防护（先拒绝、
//! 再拼接、最后 canonicalize 校验前缀）与写策略只有一套实现，这里只负责：
//! 1. 组装每请求的文件系统（`workspaces::workspace_composite_fs_full`：默认后端
//!    按 provider 选——远端 provider（daytona）是沙箱 `SandboxFs`，local / docker
//!    是工作区宿主目录；`.agents/user` / `.agents/workspace` / `.agents/skills`
//!    永远是宿主挂载点）。见 `docs/design/sandbox-providers.md` §15。
//!    用户面**全量挂载**：bot 的 `memory_scopes` 是 agent 面的行为边界，不限制
//!    用户自己管理记忆（见 `workspaces::workspace_composite_fs` 的文档）；
//! 2. 把 `ToolError` 映射成契约里的状态码与 `code`（[`map_file_error`]）；
//! 3. HTTP 形状（JSON / 字节流）。
//!
//! **大文件不整块进内存**：下载走 `tokio::fs::File` + `ReaderStream`；分片上传的
//! 合并逐片流式读写并边算 sha256，全部校验通过后 rename 到目标路径。
//!
//! 注意：下载 / 签名下载 / 路径解析 / 分片上传**仍直接操作宿主目录**
//! （[`workspace_backend`]）。`ExecServer` 还没有二进制流式接口，这些端点在
//! 远端 provider 下看不到沙箱独有/更新过的文件，见 `sandbox-providers.md` §15
//! 的已知限制；迁移它们不在 issue #174 的范围。备份 / 恢复同理，但为了不返回
//! 漏文件的"假备份"，远端 provider 下明确 501 `workspace_backup_unsupported`。
//!
//! 分片上传的临时片在 `<data_dir>/uploads/<upload_id>/`（[`AppState::uploads_root`]），
//! 与工作区目录分开：未完成的上传不是工作区文件，取消时整目录删掉即可。

use std::collections::BTreeMap;
use std::path::{Component, Path as StdPath, PathBuf};

use axum::Json;
use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use roostbot_agent::tool::ToolError;
use roostbot_core::WorkspaceId;
use roostbot_core::hash::sha256_hex;
use roostbot_store::{FileUpload, UploadStatus};
use roostbot_tools::RemoveOutcome;
use roostbot_tools::fs::MAX_WRITE_BYTES;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use crate::auth::{OptionalPrincipal, Principal};
use crate::error::ApiError;
use crate::routes::workspace_ops::record_event;
use crate::routes::workspaces::{
    workspace_backend, workspace_by_id, workspace_composite_fs_full, workspace_for,
};
use crate::signing;
use crate::state::AppState;
use crate::workspace_backup::{
    self, BackupLimits, BackupResponse, BackupStatusResponse, RestoreChoice, RestoreChoiceBody,
    RestoreChoiceResponse, RestoreOutcome,
};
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
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/files/download",
        || get(download_file),
    ),
    // 签名链接的落地端：不带 Bearer，令牌本身就是授权（见 `download_url`）。
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/files/by-token",
        || get(download_by_token),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/files/download-url",
        || get(download_url),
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
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/files/uploads",
        || post(init_upload),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}",
        || get(get_upload),
    ),
    route(
        Method::DELETE,
        "/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}",
        || delete(cancel_upload),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}/parts",
        || post(upload_part),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}/complete",
        || post(complete_upload),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/files/resolve",
        || post(resolve_path),
    ),
    // 备份 / 状态 / 恢复选择（issue #20）：manifest + 内容寻址 blob。
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/files/backup",
        || post(backup_files),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/files/backup-status",
        || get(backup_status),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/files/restore-choice",
        || post(restore_choice),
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

/// 分片大小默认值（8 MiB）与上限（16 MiB）。
pub const DEFAULT_PART_SIZE: u64 = 8 * 1024 * 1024;
pub const MAX_PART_SIZE: u64 = 16 * 1024 * 1024;

/// 单次分片上传的总量上限（1 GiB）：只是防呆，不是配额。
const MAX_UPLOAD_BYTES: u64 = 1024 * 1024 * 1024;

/// 分片数上限：防止用极小 `part_size` 把 parts map 撑爆。
const MAX_PARTS: u64 = 10_000;

/// 流式合并的缓冲区大小（64 KiB）。
const MERGE_BUFFER: usize = 64 * 1024;

// ---------------------------------------------------------------- 请求 / 响应

#[derive(Debug, Deserialize, Default)]
pub struct ListFilesQuery {
    /// 相对工作区根目录；不传就是根目录。
    #[serde(default)]
    pub path: Option<String>,
    /// 递归深度，默认 `MAX_DEPTH`：前端文件树只读 `files` 的扁平路径，
    /// 浅层列举会让嵌套文件（以及只有目录的根）在面板里消失。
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
    /// 只读文件授权令牌（给了就不需要 Bearer）。
    #[serde(default)]
    pub token: Option<String>,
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

#[derive(Debug, Deserialize)]
pub struct DownloadQuery {
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct DownloadUrlQuery {
    pub path: String,
    /// 有效期（秒）。默认与上限都是 300；只允许缩短。
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct ByTokenQuery {
    pub token: String,
}

#[derive(Debug, Deserialize)]
pub struct ResolveBody {
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct UploadInitBody {
    /// 目标路径（相对工作区根目录）。
    pub path: String,
    pub size_bytes: u64,
    /// 分片大小，默认 8 MiB，上限 16 MiB。
    #[serde(default)]
    pub part_size: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct UploadPartBody {
    /// part 号，从 1 开始。
    pub part_number: i32,
    /// 该分片的字节（base64，标准字母表）。
    pub content_base64: String,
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
        // 身份未授权的记忆层：403 但要与"工作区只读"区分开（`memory_scope_denied`），
        // 前端据此提示"这个 bot 没有被授权这一层"，而不是"这里不能写"。
        ToolError::MemoryScopeDenied(scope) => ApiError::forbidden_with(json!({
            "code": "memory_scope_denied",
            "scope": scope,
        })),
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
        // 文件工具不会返回它（带稳定 code 的失败来自 MCP 直接工具）；
        // 映射必须穷尽，按客户端可纠正的 400 处理并保留 code 前缀。
        ToolError::Coded { code, message } => ApiError::BadRequest(format!("{code}: {message}")),
    }
}

pub(crate) fn normalize_rel(raw: Option<&str>) -> String {
    raw.map(str::trim)
        .filter(|path| !path.is_empty())
        .unwrap_or(ROOT_PATH)
        .to_owned()
}

/// 把用户输入的路径规范化成**相对工作区根**的形态（分隔符 `/`，无 `.`/`..`）。
///
/// 这是 `resolve` / `download` / `file-grant` 共用的第一步；真正的越界判定
/// （含符号链接逃逸）仍由 `LocalFs::resolve_for_read` 的五步完成。
/// 错误里只回显用户给的相对路径，绝不带宿主绝对路径。
pub(crate) fn normalize_relative(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::PathInvalid {
            reason: "路径不能为空".to_owned(),
        });
    }
    let bytes = trimmed.as_bytes();
    // Windows 盘符（`C:`）与 UNC 前缀（`\\`）也算绝对路径：契约只接受相对形态。
    let looks_absolute = trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || (bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic());
    if looks_absolute || trimmed.contains('\0') {
        return Err(ApiError::PathInvalid {
            reason: format!("路径必须是工作区内的相对路径: {trimmed}"),
        });
    }

    let mut parts = Vec::new();
    for component in StdPath::new(trimmed).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(ApiError::PathInvalid {
                    reason: format!("路径越界: {trimmed}"),
                });
            }
        }
    }
    if parts.is_empty() {
        return Ok(ROOT_PATH.to_owned());
    }
    Ok(parts.join("/"))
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

fn upload_exists_error() -> ApiError {
    ApiError::not_found_with(json!({ "code": "upload_not_found" }))
}

fn upload_state_error(code: &str) -> ApiError {
    ApiError::conflict_with(json!({ "code": code }))
}

fn io_error(action: &str) -> ApiError {
    tracing::error!(action, "文件 I/O 失败");
    ApiError::Internal(format!("{action}失败"))
}

fn expired(expires_at: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(expires_at).map_or(true, |time| time <= chrono::Utc::now())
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
    let fs = workspace_composite_fs_full(&state, &principal, &workspace)?;

    let path = normalize_rel(query.path.as_deref());
    let depth = query.depth.unwrap_or(MAX_DEPTH).clamp(1, MAX_DEPTH);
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
    // 前端（`useWorkspaceFiles` → `buildFileTree`）读 `files: string[]`，且要的是
    // **工作区相对**的扁平文件路径（`entries[].path` 相对被列举目录）。
    // 目录不进这个列表：`buildFileTree` 只接受文件路径。
    let files: Vec<String> = listing
        .entries
        .iter()
        .filter(|entry| entry.kind == roostbot_tools::fs::EntryKind::File)
        .map(|entry| workspace_relative_path(&path, &entry.path))
        .collect();

    Ok(Json(json!({
        "workspace_id": workspace.id.to_string(),
        "path": path,
        "entries": entries,
        "files": files,
        "truncated": listing.truncated,
    })))
}

/// 把"相对被列举目录"的 entry 路径拼成**相对工作区根**的路径。
///
/// 前端文件树以工作区根为根（`listWorkspaceFiles(ws, '.')`）；列子目录时
/// `entries[].path` 不带列目录前缀，`files` 必须带上，否则点开的是别的路径。
fn workspace_relative_path(base: &str, entry_path: &str) -> String {
    let base = base.trim().trim_matches('/');
    if base.is_empty() || base == "." {
        entry_path.to_owned()
    } else {
        format!("{base}/{entry_path}")
    }
}

/// 按扩展名推导 MIME（`GET .../files/read` 的 `mime` 字段，前端据此选查看器）。
///
/// 只做扩展名映射，**不嗅探内容**；不认识的扩展名一律
/// `application/octet-stream`（诚实：不猜它是文本）。
fn mime_for_path(path: &str) -> &'static str {
    let Some((_, extension)) = path.rsplit_once('.') else {
        return "application/octet-stream";
    };
    // `a.b/file` 的扩展名是整段路径 → 不认；真正的扩展名不会带分隔符。
    if extension.contains('/') || extension.contains('\\') {
        return "application/octet-stream";
    }
    match extension.to_ascii_lowercase().as_str() {
        "md" | "markdown" => "text/markdown; charset=utf-8",
        "txt" | "log" => "text/plain; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "xml" => "application/xml; charset=utf-8",
        "yml" | "yaml" => "application/yaml; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

/// `GET /api/v1/workspaces/{workspace_id}/files/read?path=&offset=&limit=`
///
/// 两种凭据：Bearer（工作区主人）或 `?token=`（file-grant，只读单文件）。
pub async fn read_file(
    State(state): State<AppState>,
    auth: OptionalPrincipal,
    AxumPath(workspace_id): AxumPath<String>,
    Query(query): Query<ReadFileQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (workspace, principal) = read_context(
        &state,
        &auth,
        &workspace_id,
        query.token.as_deref(),
        &query.path,
    )
    .await?;
    let fs = workspace_composite_fs_full(&state, &principal, &workspace)?;
    let path = normalize_relative(&query.path)?;

    let result = fs
        .read_file(&path, query.offset.unwrap_or(1), query.limit)
        .await
        .map_err(map_file_error)?;

    let mime = mime_for_path(&path);
    Ok(Json(json!({
        // 前端 `readWorkspaceFile` 的注释形状：{ workspace_id, path, content, mime, truncated }。
        "workspace_id": workspace.id.to_string(),
        "path": path,
        "content": result.content,
        "mime": mime,
        "truncated": result.truncated,
        "total_lines": result.total_lines,
    })))
}

/// 解析"这次读是谁在读"：Bearer 或 file-grant token。
///
/// 令牌分支的判序固定：**先验归属（工作区与令牌一致），再验过期，最后比路径**。
/// 不给令牌的持有者任何"路径对不对"的探测信号：越权一律 403。
async fn read_context(
    state: &AppState,
    auth: &OptionalPrincipal,
    raw_workspace_id: &str,
    token: Option<&str>,
    raw_path: &str,
) -> Result<(roostbot_protocol::Workspace, Principal), ApiError> {
    let path = normalize_relative(raw_path)?;
    if let Some(token) = token.map(str::trim).filter(|token| !token.is_empty()) {
        let grant = state
            .stores
            .files_meta
            .get_grant(token)
            .await?
            .ok_or_else(|| ApiError::forbidden_with(json!({ "code": "grant_invalid" })))?;
        if grant.path != path {
            return Err(ApiError::forbidden_with(
                json!({ "code": "grant_scope_mismatch" }),
            ));
        }
        if expired(&grant.expires_at) {
            return Err(ApiError::forbidden_with(json!({ "code": "grant_expired" })));
        }
        let workspace = workspace_by_id(state, raw_workspace_id).await?;
        if grant.workspace_id != workspace.id {
            return Err(ApiError::forbidden_with(json!({ "code": "grant_invalid" })));
        }
        // 授权由主人签发：读写文件系统时用主人身份组挂载点（只读接口，不会写）。
        let principal = Principal {
            user_id: workspace.owner_id.clone(),
        };
        return Ok((workspace, principal));
    }

    let principal = auth
        .0
        .clone()
        .ok_or_else(|| ApiError::Unauthorized("缺少 Bearer 凭据".to_owned()))?;
    let workspace = workspace_for(state, &principal, raw_workspace_id).await?;
    Ok((workspace, principal))
}

/// `PUT /api/v1/workspaces/{workspace_id}/files/write`
pub async fn write_file(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<WriteBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let fs = workspace_composite_fs_full(&state, &principal, &workspace)?;
    let path = normalize_relative(&body.path)?;

    fs.write_file(&path, &body.content, body.create_dirs)
        .await
        .map_err(map_file_error)?;

    record_event(
        &state,
        workspace.id,
        "write",
        json!({ "path": path, "size_bytes": body.content.len() }),
    )
    .await;

    Ok(Json(json!({
        "path": path,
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
    let path = normalize_relative(&query.path)?;
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let fs = workspace_composite_fs_full(&state, &principal, &workspace)?;

    let outcome = fs.remove(&path).await.map_err(map_file_error)?;
    let kind = match outcome {
        RemoveOutcome::File => "file",
        RemoveOutcome::Dir => "dir",
    };
    tracing::debug!(workspace = %workspace.id, path = %path, kind, "已删除工作区文件");
    record_event(
        &state,
        workspace.id,
        "delete",
        json!({ "path": path, "kind": kind }),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/workspaces/{workspace_id}/files/upload`
///
/// **单次**上传：JSON `{path, content_base64}`，≤1 MiB。大文件走 `files/uploads/*`。
pub async fn upload_file(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<UploadBody>,
) -> Result<impl IntoResponse, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let fs = workspace_composite_fs_full(&state, &principal, &workspace)?;
    let path = normalize_relative(&body.path)?;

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

    fs.write_file(&path, &content, body.create_dirs)
        .await
        .map_err(map_file_error)?;

    tracing::info!(
        workspace = %workspace.id,
        path = %path,
        size = content.len(),
        "单次上传完成"
    );
    record_event(
        &state,
        workspace.id,
        "upload",
        json!({ "path": path, "size_bytes": content.len() }),
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "path": path,
            "size_bytes": content.len(),
        })),
    ))
}

// ---------------------------------------------------------------- 分片上传

/// `POST /api/v1/workspaces/{workspace_id}/files/uploads`
///
/// init 就把目标路径与写权限判掉：分片收完才发现写不进去，用户已经白传了。
pub async fn init_upload(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<UploadInitBody>,
) -> Result<impl IntoResponse, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let backend = workspace_backend(&state, &workspace)?;
    let path = normalize_relative(&body.path)?;
    if path == ROOT_PATH {
        return Err(ApiError::PathInvalid {
            reason: "上传目标是文件，不是工作区根目录".to_owned(),
        });
    }
    // 先判路径与写权限：目标已存在且是目录 → 400。
    let target = backend.resolve_for_write(&path).map_err(map_file_error)?;
    if target.is_dir() {
        return Err(ApiError::PathInvalid {
            reason: format!("上传目标是目录: {path}"),
        });
    }
    if body.size_bytes > MAX_UPLOAD_BYTES {
        return Err(ApiError::payload_too_large_with(json!({
            "code": "upload_too_large",
            "max_bytes": MAX_UPLOAD_BYTES,
        })));
    }

    let part_size = body.part_size.unwrap_or(DEFAULT_PART_SIZE);
    if part_size == 0 || part_size > MAX_PART_SIZE {
        return Err(ApiError::bad_request_with(json!({
            "code": "part_size_invalid",
            "max_bytes": MAX_PART_SIZE,
        })));
    }
    let parts_expected = if body.size_bytes == 0 {
        0
    } else {
        body.size_bytes.div_ceil(part_size)
    };
    if parts_expected > MAX_PARTS {
        return Err(ApiError::bad_request_with(json!({
            "code": "too_many_parts",
            "max_parts": MAX_PARTS,
        })));
    }

    let upload_id = Uuid::now_v7();
    let dir = upload_dir(&state, upload_id);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|_| io_error("创建分片临时目录"))?;
    let upload = FileUpload {
        id: upload_id,
        workspace_id: workspace.id,
        path,
        size_bytes: body.size_bytes,
        part_size,
        parts: BTreeMap::new(),
        status: UploadStatus::Receiving,
        sha256: None,
        completed_bytes: None,
        created_at: String::new(),
        updated_at: String::new(),
    };
    if let Err(err) = state.stores.files_meta.create_upload(upload).await {
        // 元数据没写成：把刚建的空临时目录清掉（不留孤儿目录）。
        let _ = tokio::fs::remove_dir_all(&dir).await;
        return Err(err.into());
    }

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "upload_id": upload_id,
            "part_size": part_size,
            "parts_expected": parts_expected,
        })),
    ))
}

/// `POST /api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}/parts`
///
/// **按 part 号幂等**：重传同号覆盖，计数不翻倍（`parts` 是一次原子 map 写）。
pub async fn upload_part(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((workspace_id, upload_id)): AxumPath<(String, String)>,
    Json(body): Json<UploadPartBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let upload = load_upload(&state, workspace.id, &upload_id).await?;
    if upload.status != UploadStatus::Receiving {
        return Err(upload_state_error("upload_not_receiving"));
    }

    let expected = upload.parts_expected();
    if body.part_number < 1 || body.part_number > expected {
        return Err(ApiError::bad_request_with(json!({
            "code": "part_number_invalid",
            "parts_expected": expected,
        })));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(body.content_base64.trim())
        .map_err(|err| ApiError::BadRequest(format!("content_base64 不是合法 base64: {err}")))?;
    let expected_len = expected_part_len(&upload, body.part_number);
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) != expected_len {
        return Err(ApiError::bad_request_with(json!({
            "code": "part_size_mismatch",
            "part_number": body.part_number,
            "expected_bytes": expected_len,
            "actual_bytes": bytes.len(),
        })));
    }

    let sha256 = sha256_hex(&bytes);
    let dir = upload_dir(&state, upload.id);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|_| io_error("创建分片临时目录"))?;
    tokio::fs::write(dir.join(part_file_name(body.part_number)), &bytes)
        .await
        .map_err(|_| io_error("写入分片"))?;

    let Some(stored) = state
        .stores
        .files_meta
        .set_upload_part(workspace.id, upload.id, body.part_number, &sha256)
        .await?
    else {
        // 状态在写完盘之后被改（取消 / 另一个 complete 抢到 CAS）：按 409 报。
        return Err(upload_state_error("upload_not_receiving"));
    };

    Ok(Json(json!({
        "part_number": body.part_number,
        "sha256": sha256,
        "received": stored.received_parts().len(),
    })))
}

/// `GET /api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}`
pub async fn get_upload(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((workspace_id, upload_id)): AxumPath<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let upload = load_upload(&state, workspace.id, &upload_id).await?;
    // 已完成的上传临时目录已经清掉；此时"缺片"没有意义，返回空列表。
    let missing = if upload.status == UploadStatus::Completed {
        Vec::new()
    } else {
        missing_parts_in(&upload, &upload_dir(&state, upload.id))
    };
    Ok(Json(json!({
        "status": upload.status.as_str(),
        "received_parts": upload.received_parts(),
        "missing_parts": missing,
        "part_size": upload.part_size,
        "size_bytes": upload.size_bytes,
        "parts_expected": upload.parts_expected(),
    })))
}

/// `DELETE /api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}`
pub async fn cancel_upload(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((workspace_id, upload_id)): AxumPath<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let upload = load_upload(&state, workspace.id, &upload_id).await?;

    if state
        .stores
        .files_meta
        .delete_upload(workspace.id, upload.id)
        .await?
        .is_none()
    {
        return Err(upload_exists_error());
    }
    // 临时片清理失败不该让"取消"变成 500：行已经删了，重试也拿不到 upload_id。
    if let Err(err) = tokio::fs::remove_dir_all(upload_dir(&state, upload.id)).await
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(upload = %upload.id, error = %err, "清理分片临时目录失败");
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /api/v1/workspaces/{workspace_id}/files/uploads/{upload_id}/complete`
///
/// 校验顺序（固定）：
/// 1. 状态：completed → 幂等返回记录的 sha256/bytes；canceled → 409；completing → 409；
/// 2. CAS `receiving → completing`（并发 complete 只有一个赢家）；
/// 3. 全部 part 到齐（元数据 + 磁盘）；
/// 4. 逐片 sha256 与上传时记录一致；
/// 5. 总字节数 == `size_bytes`；
/// 6. 流式合并 + 整体 sha256，最后 rename 到目标路径。
///
/// 3–5 任一失败都把 CAS 放回 `receiving`：客户端补齐分片后可以重试 complete。
pub async fn complete_upload(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((workspace_id, upload_id)): AxumPath<(String, String)>,
) -> Result<impl IntoResponse, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let upload = load_upload(&state, workspace.id, &upload_id).await?;

    match upload.status {
        UploadStatus::Completed => return Ok(completed_response(&upload)),
        UploadStatus::Canceled => return Err(upload_state_error("upload_canceled")),
        UploadStatus::Completing => return Err(upload_state_error("upload_in_progress")),
        UploadStatus::Receiving => {}
    }

    // CAS：并发 complete 里只有一个能拿到行，其余一律 409 `upload_in_progress`。
    let Some(upload) = state
        .stores
        .files_meta
        .claim_upload_complete(workspace.id, upload.id)
        .await?
    else {
        return Err(upload_state_error("upload_in_progress"));
    };

    let dir = upload_dir(&state, upload.id);
    let missing = missing_parts_in(&upload, &dir);
    if !missing.is_empty() {
        state
            .stores
            .files_meta
            .reopen_upload(workspace.id, upload.id)
            .await?;
        return Err(ApiError::conflict_with(json!({
            "code": "upload_incomplete",
            "missing_parts": missing,
        })));
    }

    let backend = workspace_backend(&state, &workspace)?;
    let target = backend
        .resolve_for_write(&upload.path)
        .map_err(map_file_error)?;
    let merged = merge_parts(&upload, &target, &dir).await;
    let sha256 = match merged {
        Ok(sha256) => sha256,
        Err(err) => {
            // 校验失败一律把 CAS 放回去，否则这个 upload 永远卡在 completing。
            state
                .stores
                .files_meta
                .reopen_upload(workspace.id, upload.id)
                .await?;
            return Err(match err {
                MergeError::MissingPart(part) => ApiError::conflict_with(json!({
                    "code": "upload_incomplete",
                    "missing_parts": [part],
                })),
                MergeError::PartMismatch(part) => ApiError::conflict_with(json!({
                    "code": "part_checksum_mismatch",
                    "part_number": part,
                })),
                MergeError::SizeMismatch { expected, actual } => ApiError::conflict_with(json!({
                    "code": "upload_size_mismatch",
                    "expected_bytes": expected,
                    "actual_bytes": actual,
                })),
                MergeError::Io(message) => {
                    tracing::error!(upload = %upload.id, error = %message, "合并分片失败");
                    ApiError::Internal("合并分片失败".to_owned())
                }
            });
        }
    };

    let bytes = upload.size_bytes;
    let Some(finished) = state
        .stores
        .files_meta
        .finish_upload(workspace.id, upload.id, &sha256, bytes)
        .await?
    else {
        // 极罕见的竞态：CAS 放回后又被人完成。按"已完成"幂等返回。
        let latest = load_upload(&state, workspace.id, &upload_id).await?;
        return Ok(completed_response(&latest));
    };
    // 分片目录已无用；清理失败只记日志（文件已经落盘）。
    if let Err(err) = tokio::fs::remove_dir_all(&dir).await
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(upload = %finished.id, error = %err, "清理分片临时目录失败");
    }
    record_event(
        &state,
        workspace.id,
        "upload",
        json!({
            "path": finished.path,
            "bytes": finished.completed_bytes.unwrap_or(bytes),
            "sha256": finished.sha256,
            "upload_id": finished.id,
        }),
    )
    .await;

    Ok(completed_response(&finished))
}

fn completed_response(upload: &FileUpload) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::CREATED,
        Json(json!({
            "path": upload.path,
            "bytes": upload.completed_bytes.unwrap_or(upload.size_bytes),
            "sha256": upload.sha256,
        })),
    )
}

async fn load_upload(
    state: &AppState,
    workspace_id: WorkspaceId,
    raw_upload_id: &str,
) -> Result<FileUpload, ApiError> {
    let upload_id = raw_upload_id
        .parse::<Uuid>()
        .map_err(|_| upload_exists_error())?;
    state
        .stores
        .files_meta
        .get_upload(workspace_id, upload_id)
        .await?
        .ok_or_else(upload_exists_error)
}

fn upload_dir(state: &AppState, upload_id: Uuid) -> PathBuf {
    state.uploads_root().join(upload_id.to_string())
}

fn part_file_name(part_number: i32) -> String {
    format!("{part_number}.part")
}

fn expected_part_len(upload: &FileUpload, part_number: i32) -> u64 {
    let expected = upload.parts_expected();
    if part_number < expected {
        return upload.part_size;
    }
    let consumed = upload
        .part_size
        .saturating_mul(u64::try_from(part_number - 1).unwrap_or(u64::MAX));
    upload.size_bytes.saturating_sub(consumed)
}

/// 带临时目录的缺片判定（`complete` 用）：元数据有但磁盘没有也算缺。
fn missing_parts_in(upload: &FileUpload, dir: &StdPath) -> Vec<i32> {
    let expected = upload.parts_expected();
    (1..=expected)
        .filter(|part| {
            !upload.parts.contains_key(part) || !dir.join(part_file_name(*part)).is_file()
        })
        .collect()
}

// ---------------------------------------------------------------- 流式下载

/// `GET /api/v1/workspaces/{workspace_id}/files/download?path=`
///
/// **流式**：不把整个文件读进内存；`Content-Length` 来自 metadata，
/// `Content-Disposition` 给浏览器一个安全的文件名。
pub async fn download_file(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Query(query): Query<DownloadQuery>,
) -> Result<Response, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let backend = workspace_backend(&state, &workspace)?;
    let path = normalize_relative(&query.path)?;
    let target = backend.resolve_for_read(&path).map_err(map_file_error)?;
    stream_file(&target, &path).await
}

/// `GET /api/v1/workspaces/{workspace_id}/files/download-url?path=&ttl_seconds=`
///
/// 返回**带签名**的临时 URL（≤5 分钟）。URL 里只有令牌，没有宿主路径，
/// 也没有工作区相对路径明文（路径在签名载荷里，base64 只是一层编码，
/// 不是机密性——所以要缩短有效期，见 `signing` 模块注释）。
pub async fn download_url(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Query(query): Query<DownloadUrlQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let backend = workspace_backend(&state, &workspace)?;
    let path = normalize_relative(&query.path)?;
    let target = backend.resolve_for_read(&path).map_err(map_file_error)?;
    let metadata = tokio::fs::metadata(&target)
        .await
        .map_err(|_| ApiError::NotFound("文件不存在".to_owned()))?;
    if metadata.is_dir() {
        return Err(ApiError::bad_request_with(json!({
            "code": "download_target_is_directory",
        })));
    }

    // 只允许缩短：超过上限按上限截断（不放宽契约）。
    let ttl = signing::clamp_ttl(query.ttl_seconds);
    let expires_at = signing::now_unix() + i64::try_from(ttl).unwrap_or(i64::MAX);
    let token = signing::encode_token(state.secrets.as_ref(), workspace.id, &path, expires_at);
    Ok(Json(json!({
        "url": format!(
            "/api/v1/workspaces/{}/files/by-token?token={token}",
            workspace.id
        ),
        "expires_at": signing::rfc3339_of(expires_at),
    })))
}

/// `GET /api/v1/workspaces/{workspace_id}/files/by-token?token=`
///
/// **不需要 Bearer**：令牌本身就是授权。只认签名里的 workspace/path，
/// 路由里的 workspace_id 只用于一致性校验。
pub async fn download_by_token(
    State(state): State<AppState>,
    AxumPath(workspace_id): AxumPath<String>,
    Query(query): Query<ByTokenQuery>,
) -> Result<Response, ApiError> {
    let claims = signing::decode_token(state.secrets.as_ref(), &query.token).map_err(|err| {
        let code = match err {
            signing::DownloadUrlError::Expired => "url_expired",
            signing::DownloadUrlError::Invalid => "url_invalid",
        };
        ApiError::forbidden_with(json!({ "code": code }))
    })?;
    let workspace = workspace_by_id(&state, &workspace_id).await?;
    if claims.workspace_id != workspace.id {
        return Err(ApiError::forbidden_with(json!({ "code": "url_invalid" })));
    }
    let backend = workspace_backend(&state, &workspace)?;
    let target = backend
        .resolve_for_read(&claims.path)
        .map_err(map_file_error)?;
    stream_file(&target, &claims.path).await
}

async fn stream_file(target: &StdPath, rel_path: &str) -> Result<Response, ApiError> {
    let metadata = tokio::fs::metadata(target).await.map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            ApiError::NotFound("文件不存在".to_owned())
        } else {
            ApiError::Internal("读取文件失败".to_owned())
        }
    })?;
    if metadata.is_dir() {
        return Err(ApiError::bad_request_with(json!({
            "code": "download_target_is_directory",
        })));
    }
    let file = tokio::fs::File::open(target)
        .await
        .map_err(|_| ApiError::Internal("打开文件失败".to_owned()))?;
    let length = metadata.len();
    let filename = rel_path.rsplit('/').next().unwrap_or("download");
    let disposition = format!("attachment; filename=\"{}\"", sanitize_filename(filename));

    // `ReaderStream` 按块读：8 MiB 的文件在内存里始终只有一个块。
    let mut response = Response::new(Body::from_stream(ReaderStream::new(file)));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&length.to_string())
            .map_err(|_| ApiError::Internal("Content-Length 头非法".to_owned()))?,
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition)
            .map_err(|_| ApiError::Internal("Content-Disposition 头非法".to_owned()))?,
    );
    Ok(response)
}

/// 头值里只允许安全的文件名字符；非 ASCII 与引号/控制字符替换成 `_`。
fn sanitize_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | ' ' | '~') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.trim().is_empty() {
        "download".to_owned()
    } else {
        cleaned
    }
}

// ---------------------------------------------------------------- 路径解析

/// `POST /api/v1/workspaces/{workspace_id}/files/resolve`
///
/// 把用户输入的路径规范化成相对工作区根的形态；越界/非法 → 400 `path_invalid`。
/// 不存在的合法路径返回 `{exists:false}`，不报 404（前端用它做"文件是否存在"探测）。
/// 响应只给相对路径，**没有任何宿主绝对路径**。
pub async fn resolve_path(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<ResolveBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let backend = workspace_backend(&state, &workspace)?;
    let path = normalize_relative(&body.path)?;
    let target = backend.resolve_for_read(&path).map_err(map_file_error)?;

    let (exists, is_dir, size_bytes) = match tokio::fs::metadata(&target).await {
        Ok(metadata) => (true, metadata.is_dir(), metadata.len()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (false, false, 0),
        Err(_) => {
            return Err(ApiError::Internal("读取路径元数据失败".to_owned()));
        }
    };
    Ok(Json(json!({
        "path": path,
        "exists": exists,
        "is_dir": is_dir,
        "size_bytes": size_bytes,
    })))
}

// ---------------------------------------------------------------- 备份 / 恢复（#20）

/// 备份/恢复只认宿主目录；远端 provider 下宿主**不是**工作区权威。
///
/// 与其返回"成功但漏掉沙箱文件"的假备份（会让人以为数据有备份，恢复时才发现
/// 丢了），不如明确 501。迁移到沙箱需要先给 `ExecServer` 加二进制 / mtime 接口，
/// 见 `docs/design/sandbox-providers.md` §15。
fn host_backup_supported(state: &AppState) -> Result<(), ApiError> {
    if crate::sandbox::remote_workspace_authority(state).is_some() {
        return Err(ApiError::not_implemented_with(json!({
            "code": "workspace_backup_unsupported",
            "message": "远端 provider 的工作区以沙箱为权威；备份/恢复仍只扫描宿主目录，\
                        为避免返回不完整的成功结果，本接口暂不支持。",
        })));
    }
    Ok(())
}

/// `POST /api/v1/workspaces/{workspace_id}/files/backup`
///
/// 增量扫描工作区目录，把变化过的文件写进 manifest 与内容寻址 blob。
/// 同工作区并发扫描返回 409 `backup_in_progress`。远端 provider → 501
/// `workspace_backup_unsupported`（见 [`host_backup_supported`]）。
pub async fn backup_files(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
) -> Result<Json<BackupResponse>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    host_backup_supported(&state)?;
    let root = state.workspace_root(&workspace);
    let outcome = workspace_backup::sync(
        workspace.id,
        &root,
        state.stores.files_meta.as_ref(),
        state.workspace_blobs.as_ref(),
        BackupLimits::from_env(),
    )
    .await?;
    Ok(Json(BackupResponse::new(workspace.id, outcome)))
}

/// `GET /api/v1/workspaces/{workspace_id}/files/backup-status`
///
/// 目录文件 vs manifest → `backed_up` / `modified` / `untracked`。
/// 只比 size + mtime（不读字节）；目录整块不见时按清单回。远端 provider → 501
/// `workspace_backup_unsupported`。
pub async fn backup_status(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
) -> Result<Json<BackupStatusResponse>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    host_backup_supported(&state)?;
    let root = state.workspace_root(&workspace);
    let outcome =
        workspace_backup::status(workspace.id, &root, state.stores.files_meta.as_ref()).await?;
    Ok(Json(BackupStatusResponse::new(workspace.id, outcome)))
}

/// `POST /api/v1/workspaces/{workspace_id}/files/restore-choice`
///
/// body `{"choice": "snapshot" | "empty_folder"}`。没有待选择的恢复 → 409
/// `no_restore_offer`：目录已经回来了，或另一个标签页已经选过。远端 provider →
/// 501 `workspace_backup_unsupported`（恢复写宿主，沙箱看不到）。
pub async fn restore_choice(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    body: Result<Json<RestoreChoiceBody>, JsonRejection>,
) -> Result<Json<RestoreChoiceResponse>, ApiError> {
    // 非法 body 也走统一错误体 `{"detail": {"code", "message"}}`：axum 默认的
    // 纯文本 422 前端解析不了（dsalpha 的 transport 只读 `body.detail.message`）。
    let Json(body) = body.map_err(|err| {
        ApiError::bad_request_with(json!({
            "code": "invalid_body",
            "message": err.body_text(),
        }))
    })?;
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    host_backup_supported(&state)?;
    // 先消费标记：两个标签页同时点，只有一个能继续（另一个 409）。
    if !workspace_backup::take_restore_offer(workspace.id, state.stores.files_meta.as_ref()).await?
    {
        return Err(ApiError::conflict_with(json!({
            "code": "no_restore_offer",
            "message": "这个工作区没有等待选择的恢复",
        })));
    }
    let root = state.workspace_root(&workspace);
    let store = state.stores.files_meta.as_ref();
    let attempt = match body.choice {
        RestoreChoice::EmptyFolder => {
            workspace_backup::keep_empty_folder(workspace.id, &root, store)
                .await
                .map(|()| RestoreOutcome::default())
        }
        RestoreChoice::Snapshot => {
            workspace_backup::restore_snapshot(
                workspace.id,
                &root,
                store,
                state.workspace_blobs.as_ref(),
            )
            .await
        }
    };
    let outcome = match attempt {
        Ok(outcome) => outcome,
        Err(err) => {
            // 标记已经消费：失败要把选择放回去，否则重试永远 409。
            if let Err(mark) = workspace_backup::restore_failed(workspace.id, store).await {
                tracing::warn!(workspace = %workspace.id, error = %mark, "恢复失败后放回标记失败");
            }
            return Err(err);
        }
    };
    Ok(Json(RestoreChoiceResponse::new(
        workspace.id,
        body.choice,
        outcome,
    )))
}

// ---------------------------------------------------------------- 分片合并

#[derive(Debug)]
enum MergeError {
    MissingPart(i32),
    PartMismatch(i32),
    SizeMismatch { expected: u64, actual: u64 },
    Io(String),
}

/// 逐片流式读、边算 sha256、边写临时文件；全部校验通过后 rename 到目标路径。
///
/// 失败时删临时文件；**不**动目标文件（合并完成前它不可见）。
/// rename 在同一个父目录里做，所以是原子的：读者要么看到旧文件，要么看到新文件。
async fn merge_parts(
    upload: &FileUpload,
    target: &StdPath,
    dir: &StdPath,
) -> Result<String, MergeError> {
    let parent = target
        .parent()
        .ok_or_else(|| MergeError::Io("目标路径没有父目录".to_owned()))?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|err| MergeError::Io(err.to_string()))?;
    let tmp = parent.join(format!(
        ".roostbot-upload-{}-{}.tmp",
        upload.id,
        Uuid::now_v7().simple()
    ));

    let result = merge_into(upload, dir, &tmp).await;
    match result {
        Ok(sha256) => {
            tokio::fs::rename(&tmp, target)
                .await
                .map_err(|err| MergeError::Io(err.to_string()))?;
            Ok(sha256)
        }
        Err(err) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            Err(err)
        }
    }
}

async fn merge_into(
    upload: &FileUpload,
    dir: &StdPath,
    tmp: &StdPath,
) -> Result<String, MergeError> {
    let mut output = tokio::fs::File::create(tmp)
        .await
        .map_err(|err| MergeError::Io(err.to_string()))?;
    let mut whole = Sha256::new();
    let mut total = 0_u64;
    let expected = upload.parts_expected();

    for part_number in 1..=expected {
        let recorded = upload
            .parts
            .get(&part_number)
            .ok_or(MergeError::MissingPart(part_number))?;
        let part_path = dir.join(part_file_name(part_number));
        let mut file = tokio::fs::File::open(&part_path)
            .await
            .map_err(|_| MergeError::MissingPart(part_number))?;
        let mut part_hasher = Sha256::new();
        let mut buffer = vec![0_u8; MERGE_BUFFER];
        loop {
            let read = file
                .read(&mut buffer)
                .await
                .map_err(|err| MergeError::Io(err.to_string()))?;
            if read == 0 {
                break;
            }
            part_hasher.update(&buffer[..read]);
            whole.update(&buffer[..read]);
            output
                .write_all(&buffer[..read])
                .await
                .map_err(|err| MergeError::Io(err.to_string()))?;
            total = total.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        }
        if &hex_bytes(&part_hasher.finalize()) != recorded {
            return Err(MergeError::PartMismatch(part_number));
        }
    }

    output
        .flush()
        .await
        .map_err(|err| MergeError::Io(err.to_string()))?;
    drop(output);
    if total != upload.size_bytes {
        return Err(MergeError::SizeMismatch {
            expected: upload.size_bytes,
            actual: total,
        });
    }
    Ok(hex_bytes(&whole.finalize()))
}

fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_relative_rejects_escapes_and_absolute_paths() {
        for bad in [
            "../etc/passwd",
            "docs/../../etc/passwd",
            "/etc/passwd",
            "\\windows\\system32",
            "C:/windows",
            "a\0b",
            "",
            "   ",
        ] {
            assert!(
                matches!(normalize_relative(bad), Err(ApiError::PathInvalid { .. })),
                "应拒绝 {bad:?}"
            );
        }
    }

    #[test]
    fn normalize_relative_collapses_dot_segments() {
        assert_eq!(normalize_relative("./docs//a.txt").unwrap(), "docs/a.txt");
        assert_eq!(normalize_relative(".").unwrap(), ROOT_PATH);
        assert_eq!(normalize_relative("./").unwrap(), ROOT_PATH);
        assert_eq!(normalize_relative(" a.txt ").unwrap(), "a.txt");
    }

    #[test]
    fn sanitize_filename_strips_header_unsafe_chars() {
        assert_eq!(sanitize_filename("a\"b\nc.txt"), "a_b_c.txt");
        assert_eq!(sanitize_filename("报告.md"), "__.md");
        assert_eq!(sanitize_filename(""), "download");
    }

    #[test]
    fn part_file_name_is_stable() {
        assert_eq!(part_file_name(1), "1.part");
        assert_eq!(part_file_name(42), "42.part");
    }

    #[test]
    fn reject_root_delete_only_rejects_root_forms() {
        for root in [".", "./", "/", "", "  "] {
            assert!(reject_root_delete(root).is_err(), "应拒绝删除 {root:?}");
        }
        assert!(reject_root_delete("a.txt").is_ok());
        assert!(reject_root_delete("docs").is_ok());
    }
}
