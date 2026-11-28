//! 记忆浏览 API（只读）：`/api/v1/memory/*`。
//!
//! 记忆的读写**不经过这些接口**——模型用普通的 `read_file` / `write_file` 访问
//! `.agents/user/` 与 `.agents/workspace/`（见 `CompositeFs`）。这里只做"用户能看见
//! agent 记住了什么"的只读浏览，对应 dsalpha 的 `src/server/app/memory.py`。
//!
//! 两条边界：
//! 1. **只读**：后端用 `SandboxPolicy::ReadOnly`，任何写尝试都会 403；
//! 2. **按 principal 取根**：用户层的根由 `MemoryStore::user_root(user_id)` 决定，
//!    用户 B 读 `a.md` 读的是自己的目录，A 的文件名对他不可见（404）。
//!
//! 容量上限一并回显（`limits` / `used_bytes`），前端不用猜 256 KiB / 8 MiB 这两个数。

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::Method;
use axum::routing::get;
use roostbot_policy::SandboxPolicy;
use roostbot_protocol::workspace::Workspace;
use roostbot_store::MemoryLimits;
use roostbot_tools::{FileSystem, ListDirResult, LocalFs};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::files::{map_file_error, normalize_rel};
use crate::routes::workspaces::{canonical_root, ensure_dir, workspace_for};
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/memory/user", || get(list_user)),
    route(Method::GET, "/api/v1/memory/user/read", || get(read_user)),
    route(
        Method::GET,
        "/api/v1/memory/workspaces/{workspace_id}",
        || get(list_workspace),
    ),
    route(
        Method::GET,
        "/api/v1/memory/workspaces/{workspace_id}/read",
        || get(read_workspace),
    ),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 列目录的递归深度上限（与文件接口一致）。
const MAX_DEPTH: u32 = 5;
/// 列表默认路径：层根目录。
const ROOT_PATH: &str = ".";

#[derive(Debug, Deserialize, Default)]
pub struct ListQuery {
    /// 相对记忆层根目录；不传就是根目录。
    #[serde(default)]
    pub path: Option<String>,
    /// 递归深度，默认 1。
    #[serde(default)]
    pub depth: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct ReadQuery {
    /// 相对记忆层根目录的文件路径。
    pub path: String,
    /// 起始行号（从 1 开始），默认 1。
    #[serde(default)]
    pub offset: Option<usize>,
    /// 最多读取多少行；默认（也是上限）2000。
    #[serde(default)]
    pub limit: Option<usize>,
}

/// 按层构造一个**只读**文件系统。根不存在时先建空目录（浏览空记忆不是 404）。
fn read_only_fs(root: std::path::PathBuf) -> Result<LocalFs, ApiError> {
    ensure_dir(&root)?;
    Ok(LocalFs::new(
        root,
        SandboxPolicy::ReadOnly {
            network_access: false,
        },
    ))
}

/// 解析目标层：`None` = 用户层（跨工作区），`Some` = 该工作区层。
///
/// 工作区层走 `workspace_for`：不存在与不属于自己都 404（不泄露存在性）。
async fn tier_fs(
    state: &AppState,
    principal: &Principal,
    raw_workspace_id: Option<&str>,
) -> Result<(&'static str, LocalFs), ApiError> {
    match raw_workspace_id {
        None => Ok((
            "user",
            read_only_fs(state.stores.memory.user_root(&principal.user_id))?,
        )),
        Some(raw_id) => {
            let workspace: Workspace = workspace_for(state, principal, raw_id).await?;
            let root = state
                .stores
                .memory
                .workspace_root(&canonical_root(state, &workspace)?);
            Ok(("workspace", read_only_fs(root)?))
        }
    }
}

fn limits_json(limits: MemoryLimits) -> Value {
    json!({
        "max_entry_bytes": limits.max_entry_bytes,
        "max_total_bytes": limits.max_total_bytes,
    })
}

/// 当前层已用字节数；计量失败不挡浏览（回 0 只影响展示）。
async fn used_bytes(fs: &LocalFs) -> u64 {
    match fs.usage(ROOT_PATH).await {
        Ok(Some(usage)) => usage.total,
        Ok(None) => 0,
        Err(err) => {
            tracing::warn!(error = %err, "记忆占用计量失败，按 0 处理");
            0
        }
    }
}

async fn list_tier(
    state: &AppState,
    principal: &Principal,
    raw_workspace_id: Option<&str>,
    query: ListQuery,
) -> Result<Json<Value>, ApiError> {
    let (scope, fs) = tier_fs(state, principal, raw_workspace_id).await?;
    let path = normalize_rel(query.path.as_deref());
    let depth = query.depth.unwrap_or(1).clamp(1, MAX_DEPTH);

    let listing = match fs.list_dir(&path, depth).await {
        Ok(listing) => listing,
        // 层根目录已 ensure，这里只是兜底：路径不存在与"空层"对浏览接口等价。
        Err(roostbot_agent::tool::ToolError::NotFound(_)) if path == ROOT_PATH => ListDirResult {
            entries: Vec::new(),
            truncated: false,
        },
        Err(err) => return Err(map_file_error(err)),
    };
    let entries: Vec<Value> = listing
        .entries
        .iter()
        .map(|entry| {
            json!({
                // 前端 `MemoryEntry` 读 `key`（`MemoryPanel` 用它做 key/选中项）；
                // `path` 是既有键，两个键同值。`created_at`/`modified_at` 没有
                // mtime 来源，诚实给 null（前端类型本来可空），不拿当前时间冒充。
                "key": entry.path,
                "path": entry.path,
                "kind": match entry.kind {
                    roostbot_tools::EntryKind::File => "file",
                    roostbot_tools::EntryKind::Dir => "dir",
                },
                "size": entry.size,
                "created_at": Value::Null,
                "modified_at": Value::Null,
            })
        })
        .collect();

    Ok(Json(json!({
        // `tier` 是前端 `MemoryListResponse` 的字段；`scope` 保留兼容。
        "tier": scope,
        "scope": scope,
        "path": path,
        "entries": entries,
        "truncated": listing.truncated,
        "used_bytes": used_bytes(&fs).await,
        "limits": limits_json(state.stores.memory.limits()),
    })))
}

async fn read_tier(
    state: &AppState,
    principal: &Principal,
    raw_workspace_id: Option<&str>,
    query: ReadQuery,
) -> Result<Json<Value>, ApiError> {
    let (scope, fs) = tier_fs(state, principal, raw_workspace_id).await?;
    let result = fs
        .read_file(&query.path, query.offset.unwrap_or(1), query.limit)
        .await
        .map_err(map_file_error)?;
    Ok(Json(json!({
        // 前端 `MemoryReadResponse.tier` 与列表同一个读法；`scope` 保留兼容。
        "tier": scope,
        "scope": scope,
        "path": query.path,
        "content": result.content,
        "size_bytes": result.content.len(),
        "truncated": result.truncated,
        "total_lines": result.total_lines,
    })))
}

/// `GET /api/v1/memory/user?path=&depth=`
pub async fn list_user(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    list_tier(&state, &principal, None, query).await
}

/// `GET /api/v1/memory/user/read?path=&offset=&limit=`
pub async fn read_user(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ReadQuery>,
) -> Result<Json<Value>, ApiError> {
    read_tier(&state, &principal, None, query).await
}

/// `GET /api/v1/memory/workspaces/{workspace_id}?path=&depth=`
pub async fn list_workspace(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    list_tier(&state, &principal, Some(&workspace_id), query).await
}

/// `GET /api/v1/memory/workspaces/{workspace_id}/read?path=&offset=&limit=`
pub async fn read_workspace(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Query(query): Query<ReadQuery>,
) -> Result<Json<Value>, ApiError> {
    read_tier(&state, &principal, Some(&workspace_id), query).await
}
