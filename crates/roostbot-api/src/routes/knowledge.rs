//! 知识库（workspace notes）：`/api/v1/knowledge/*`。
//!
//! 归属：**home 工作区**。这四条接口的契约里没有 `workspace_id`（前端 Dashboard 的
//! Knowledge 小组件直接调用），语义是"我的知识库"，所以挂在
//! `GET /workspaces/home` 那间工作区上（幂等，见 `ensure_home_workspace`）。
//!
//! 形态：工作区根目录下的 `knowledge/` 目录，note 就是一篇文章（通常 `.md`）。
//! 没有新表：文件是真相，和批次 1 的文件接口共用 `LocalFs` 的路径校验。
//! 写 note 走 `PUT /workspaces/{id}/files/write`（路径 `knowledge/...`），这里只读。

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::Method;
use axum::routing::get;
use chrono::{SecondsFormat, Utc};
use roostbot_tools::{EntryKind, FileSystem};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::files::{map_file_error, normalize_rel};
use crate::routes::workspaces::{ensure_home_workspace, workspace_backend};
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/knowledge/notes", || get(list_notes)),
    // `{path:path}`（FastAPI 风格）在 axum 里是 `{*path}`；两边 dump 成 `{}` 后一致。
    route(Method::GET, "/api/v1/knowledge/notes/{*path}", || {
        get(get_note)
    }),
    route(Method::GET, "/api/v1/knowledge/search", || get(search)),
    route(Method::GET, "/api/v1/knowledge/summary", || get(summary)),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 知识库在**工作区根目录**下的位置。
const KNOWLEDGE_DIR: &str = "knowledge";
/// 列目录深度上限：知识库只有很浅的目录树。
const MAX_DEPTH: u32 = 5;
/// 搜索默认 / 最多返回条数。
const DEFAULT_SEARCH_LIMIT: usize = 20;
const MAX_SEARCH_LIMIT: usize = 100;
/// 搜索最多扫描的文件数：防止一次搜索把整个大工作区读一遍。
const MAX_SEARCH_FILES: usize = 200;
/// 摘要里展示的单条 snippet 上限（字符）。
const MAX_SNIPPET_CHARS: usize = 200;

#[derive(Debug, Deserialize, Default)]
pub struct ListQuery {
    /// 相对知识库根目录的路径；不传就是根本身。
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub depth: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    /// 关键词（大小写不敏感）。
    pub q: String,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// 把相对知识库的路径拼成工作区内的路径，并拦掉空段 / 前缀重复。
pub(crate) fn knowledge_path(rel: &str) -> String {
    let rel = rel.trim().trim_matches('/');
    let rel = rel.strip_prefix(KNOWLEDGE_DIR).unwrap_or(rel);
    let rel = rel.trim_matches('/');
    if rel.is_empty() || rel == "." {
        KNOWLEDGE_DIR.to_owned()
    } else {
        format!("{KNOWLEDGE_DIR}/{rel}")
    }
}

/// 列表条目里的路径统一回**相对知识库根**（`notes/{path}` 可以直接用）。
fn shown_path(prefix: &str, entry_path: &str) -> String {
    if prefix.is_empty() {
        entry_path.to_owned()
    } else {
        format!("{prefix}/{entry_path}")
    }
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

/// `GET /api/v1/knowledge/notes?path=&depth=`
pub async fn list_notes(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = ensure_home_workspace(&state, &principal).await?;
    let fs = workspace_backend(&state, &workspace)?;

    let rel = normalize_rel(query.path.as_deref());
    let depth = query.depth.unwrap_or(2).clamp(1, MAX_DEPTH);
    let listing = match fs.list_dir(&knowledge_path(&rel), depth).await {
        Ok(listing) => listing,
        // 还没建知识库 = 空列表，不是 404。
        Err(roostbot_agent::tool::ToolError::NotFound(_)) => roostbot_tools::ListDirResult {
            entries: Vec::new(),
            truncated: false,
        },
        Err(err) => return Err(map_file_error(err)),
    };

    // 根目录（`.`）本身不算前缀，否则会拼出 `./guide.md` 这种路径。
    let prefix = if rel.is_empty() || rel == "." {
        ""
    } else {
        rel.as_str()
    };
    let entries: Vec<Value> = listing
        .entries
        .iter()
        .map(|entry| {
            let mut json = entry_json(entry);
            json["path"] = json!(shown_path(prefix, &entry.path));
            json
        })
        .collect();
    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "path": rel,
        "entries": entries,
        "truncated": listing.truncated,
    })))
}

/// `GET /api/v1/knowledge/notes/{path}`
///
/// `path` 是**相对知识库根**的路径（`notes/` 前缀已经由路由承担）。
pub async fn get_note(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(path): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let workspace = ensure_home_workspace(&state, &principal).await?;
    let fs = workspace_backend(&state, &workspace)?;

    // axum 的 `{*path}` 在不同版本里可能带前导 `/`：统一去掉再校验。
    let rel = normalize_rel(Some(path.trim_start_matches('/')));
    if rel.is_empty() {
        return Err(ApiError::PathInvalid {
            reason: "缺少 note 路径".to_owned(),
        });
    }
    let result = fs
        .read_file(&knowledge_path(&rel), 1, None)
        .await
        .map_err(map_file_error)?;
    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "path": rel,
        "content": result.content,
        "size_bytes": result.content.len(),
        "truncated": result.truncated,
        "total_lines": result.total_lines,
    })))
}

/// 在某一行里截一段（字符安全），给搜索结果显示上下文。
fn snippet_for(line: &str) -> String {
    let trimmed = line.trim();
    let chars: Vec<char> = trimmed.chars().take(MAX_SNIPPET_CHARS).collect();
    chars.into_iter().collect()
}

/// `GET /api/v1/knowledge/search?q=&limit=`
///
/// v1 是**子串扫描**（文件 + 关键词足够，不做 embedding，见 `docs/design/memory.md` §4）。
/// 扫描顺序稳定（按路径排序），同一篇 note 只回第一条命中。
pub async fn search(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<SearchQuery>,
) -> Result<Json<Value>, ApiError> {
    let needle = query.q.trim().to_lowercase();
    if needle.is_empty() {
        return Err(ApiError::BadRequest("q 不能为空".to_owned()));
    }
    let limit = query
        .limit
        .unwrap_or(DEFAULT_SEARCH_LIMIT)
        .clamp(1, MAX_SEARCH_LIMIT);

    let workspace = ensure_home_workspace(&state, &principal).await?;
    let fs = workspace_backend(&state, &workspace)?;

    let listing = match fs.list_dir(KNOWLEDGE_DIR, MAX_DEPTH).await {
        Ok(listing) => listing,
        Err(roostbot_agent::tool::ToolError::NotFound(_)) => roostbot_tools::ListDirResult {
            entries: Vec::new(),
            truncated: false,
        },
        Err(err) => return Err(map_file_error(err)),
    };

    let mut items = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = listing.truncated;
    for entry in listing
        .entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::File)
        // 只搜文本 note，避免把图片/二进制当文本读。
        .filter(|entry| entry.path.to_lowercase().ends_with(".md"))
    {
        if items.len() >= limit || scanned >= MAX_SEARCH_FILES {
            truncated = true;
            break;
        }
        scanned += 1;
        let path = &entry.path;
        let Ok(result) = fs.read_file(&knowledge_path(path), 1, None).await else {
            continue;
        };
        if let Some(line) = result
            .content
            .lines()
            .find(|line| line.to_lowercase().contains(&needle))
        {
            items.push(json!({
                "path": path,
                "snippet": snippet_for(line),
            }));
        }
    }

    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "query": query.q,
        "items": items,
        "total": items.len(),
        "scanned": scanned,
        "truncated": truncated,
    })))
}

/// `GET /api/v1/knowledge/summary`
pub async fn summary(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let workspace = ensure_home_workspace(&state, &principal).await?;
    let fs = workspace_backend(&state, &workspace)?;

    let listing = match fs.list_dir(KNOWLEDGE_DIR, MAX_DEPTH).await {
        Ok(listing) => listing,
        Err(roostbot_agent::tool::ToolError::NotFound(_)) => roostbot_tools::ListDirResult {
            entries: Vec::new(),
            truncated: false,
        },
        Err(err) => return Err(map_file_error(err)),
    };

    let files: Vec<&roostbot_tools::DirEntry> = listing
        .entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::File)
        .collect();
    let note_count = files.len();
    let markdown_count = files
        .iter()
        .filter(|entry| entry.path.to_lowercase().ends_with(".md"))
        .count();
    let total_bytes: u64 = files.iter().map(|entry| entry.size).sum();

    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "note_count": note_count,
        "markdown_count": markdown_count,
        "total_bytes": total_bytes,
        "truncated": listing.truncated,
        "generated_at": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    })))
}
