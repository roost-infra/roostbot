//! 知识库（workspace notes）：`/api/v1/knowledge/*`。
//!
//! 归属：**home 工作区**。这四条接口的契约里没有 `workspace_id`（前端 Dashboard 的
//! Knowledge 小组件直接调用），语义是"我的知识库"，所以挂在
//! `GET /workspaces/home` 那间工作区上（幂等，见 `ensure_home_workspace`）。
//!
//! 形态：工作区根目录下的 `knowledge/` 目录，note 就是一篇文章（通常 `.md`）。
//! **文件是真相**：和批次 1 的文件接口共用 `LocalFs` 的路径校验。
//!
//! - P1 起这里也负责写入 / 改名 / 删除，并同步 `knowledge_notes` 派生索引；
//! - P3 增加基于该索引的（中文）全文搜索、`knowledge_note_versions` 版本历史 /
//!   恢复，以及整库 tar / 单篇 markdown 导出。

use std::collections::{BTreeSet, HashMap};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use axum::routing::{delete, get, post, put};
use chrono::{DateTime, SecondsFormat, Utc};
use roostbot_core::WorkspaceId;
use roostbot_store::{KnowledgeLink, KnowledgeNote, KnowledgeVersion};
use roostbot_tools::{EntryKind, FileSystem};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::knowledge_frontmatter::{self, Frontmatter};
use crate::routes::files::{map_file_error, normalize_rel, normalize_relative};
use crate::routes::workspaces::{ensure_home_workspace, workspace_backend};
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/knowledge/notes", || get(list_notes)),
    // `{path:path}`（FastAPI 风格）在 axum 里是 `{*path}`；两边 dump 成 `{}` 后一致。
    route(Method::GET, "/api/v1/knowledge/notes/{*path}", || {
        get(get_note)
    }),
    // issue 写作 `POST /notes/{path}/rename`，但 axum/matchit 的 wildcard 必须是最后一段，
    // 所以改名走固定路径 + JSON body `{from,to}`（ADR 0051）。
    route(Method::POST, "/api/v1/knowledge/notes/rename", || {
        post(rename_note)
    }),
    route(Method::PUT, "/api/v1/knowledge/notes/{*path}", || {
        put(put_note)
    }),
    route(Method::DELETE, "/api/v1/knowledge/notes/{*path}", || {
        delete(delete_note)
    }),
    route(Method::GET, "/api/v1/knowledge/search", || get(search)),
    route(Method::GET, "/api/v1/knowledge/related", || get(related)),
    route(Method::GET, "/api/v1/knowledge/backlinks", || {
        get(backlinks)
    }),
    route(Method::GET, "/api/v1/knowledge/graph", || get(graph)),
    // P3：版本历史 / 恢复 / 导出。`versions` 用 query 传 path，避开
    // `notes/{*path}` 对 wildcard 必须在最后一段的限制（ADR 0051）。
    route(Method::GET, "/api/v1/knowledge/versions", || {
        get(list_versions)
    }),
    route(Method::GET, "/api/v1/knowledge/versions/{hash}", || {
        get(version_content)
    }),
    route(Method::POST, "/api/v1/knowledge/notes/restore", || {
        post(restore_note)
    }),
    route(Method::GET, "/api/v1/knowledge/export", || get(export)),
    // 显式对账：索引可删可重建（启动任务也可调同一实现，见 ADR 0051）。
    route(Method::POST, "/api/v1/knowledge/reconcile", || {
        post(reconcile)
    }),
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
/// `/related` 默认 / 最多返回条数。
const DEFAULT_RELATED_LIMIT: usize = 50;
const MAX_RELATED_LIMIT: usize = 200;
/// `/related` 最多扫多少个 `.md`。P0 实时扫文件是 O(n)（ADR 0020「代价」），这里给一个
/// 硬上限兜底，命中上限时把 `truncated` 置真，前端看得到"结果被截断"。
const MAX_RELATED_FILES: usize = 2000;
/// 摘要里展示的单条 snippet 上限（字符）。
const MAX_SNIPPET_CHARS: usize = 200;
/// `/graph?depth=` 的默认 / 上限跳数（一跳 = 走过一条 link 边）。
const DEFAULT_GRAPH_DEPTH: u32 = 1;
const MAX_GRAPH_DEPTH: u32 = 4;

/// PUT note 的请求体：完整的 markdown（含 frontmatter）。`text` 是 GET 响应里的别名。
#[derive(Debug, Deserialize)]
pub struct WriteNoteBody {
    #[serde(alias = "text")]
    pub content: String,
}

/// POST `/notes/rename` 的请求体。
#[derive(Debug, Deserialize)]
pub struct RenameNoteBody {
    pub from: String,
    pub to: String,
}

/// `GET /backlinks?path=`。
#[derive(Debug, Deserialize)]
pub struct BacklinksQuery {
    pub path: String,
}

/// `GET /graph?symbol=&sector=&depth=`。
#[derive(Debug, Deserialize, Default)]
pub struct GraphQuery {
    #[serde(default)]
    pub symbol: Option<String>,
    #[serde(default)]
    pub sector: Option<String>,
    #[serde(default)]
    pub depth: Option<u32>,
}

#[derive(Debug, Deserialize, Default)]
pub struct ListQuery {
    /// 相对知识库根目录的路径；不传就是根本身。
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub depth: Option<u32>,
    /// 只看某个子目录（相对知识库根的前缀过滤；前端 Dashboard 的文件夹 chip）。
    #[serde(default)]
    pub folder: Option<String>,
    /// 最多返回多少条（前端默认 60）；不传 = 不截断（保持旧行为）。
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct SearchQuery {
    /// 关键词（大小写不敏感）。
    pub q: String,
    #[serde(default)]
    pub limit: Option<usize>,
    /// 可选的 frontmatter 结构化过滤（与关键词是 AND 关系）。
    #[serde(default)]
    pub symbol: Option<String>,
    #[serde(default)]
    pub sector: Option<String>,
}

/// `/related` 的查询：`symbol` / `sector` 二选一（两个都给或都不给都是 400）。
#[derive(Debug, Deserialize, Default)]
pub struct RelatedQuery {
    #[serde(default)]
    pub symbol: Option<String>,
    #[serde(default)]
    pub sector: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// `GET /versions?path=` / `GET /versions/{hash}?path=` 共用。
#[derive(Debug, Deserialize)]
pub struct VersionsQuery {
    pub path: String,
}

/// `POST /notes/restore`（body `{path, content_hash}`）。
#[derive(Debug, Deserialize)]
pub struct RestoreNoteBody {
    pub path: String,
    pub content_hash: String,
}

/// `GET /export?path=`：不传 path 导出整个 vault（tar）。
#[derive(Debug, Deserialize, Default)]
pub struct ExportQuery {
    #[serde(default)]
    pub path: Option<String>,
}

/// 列表 `limit` 的上限：防呆，不是配额。
const MAX_LIST_LIMIT: usize = 200;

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

/// `base` + `child`（两者都相对知识库根）；`base` 是根时直接返回 child。
fn join_under(base: &str, child: &str) -> String {
    let base = base.trim().trim_matches('/');
    if base.is_empty() || base == "." {
        child.to_owned()
    } else {
        format!("{base}/{child}")
    }
}

/// `folder` 参数 → 相对知识库根的目录前缀。空 / 根 = 不过滤；越界路径 400。
fn normalize_folder(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let rel = normalize_relative(raw)?;
    let rel = rel.strip_prefix(KNOWLEDGE_DIR).unwrap_or(&rel);
    let rel = rel.trim_matches('/');
    if rel.is_empty() || rel == "." {
        Ok(None)
    } else {
        Ok(Some(rel.to_owned()))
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

/// 文件修改时间（RFC 3339）。读不到就是 `None`（**不拿当前时间冒充**）。
async fn file_updated(root: &std::path::Path, workspace_rel: &str) -> Option<String> {
    let modified = tokio::fs::metadata(root.join(workspace_rel))
        .await
        .ok()?
        .modified()
        .ok()?;
    Some(chrono::DateTime::<Utc>::from(modified).to_rfc3339_opts(SecondsFormat::Millis, true))
}

/// 只把 markdown 当 note 处理（图片/二进制不当文本读，也不带 frontmatter）。
pub(crate) fn is_markdown(path: &str) -> bool {
    path.to_lowercase().ends_with(".md")
}

/// 列表行里的 `frontmatter`：没有 → `{}`；解析失败 → `null`；正文读不到 → `{}`。
///
/// 只用调用点已经读到的正文（列表为了标题本来就读了第一篇），不额外读一遍文件。
fn frontmatter_json(content: Option<&str>) -> Value {
    content.map_or_else(
        || Frontmatter::Absent.to_json(),
        |content| knowledge_frontmatter::parse(content).to_json(),
    )
}

/// `GET /api/v1/knowledge/notes?path=&depth=&folder=&limit=`
///
/// 行形状对齐前端 `NoteRow`（`{path, title, updated?}`）：
/// - `title`：第一篇 `# ` 标题，没有就用文件名（与详情接口同一套 [`note_title`]）；
/// - `updated`：文件 mtime；读不到就是 `null`。
///
/// `folder` 是前缀过滤（`research` → `research/…`，主动过滤不算"还有更多"）；
/// `limit` 截断才把 `truncated` 置为 `true`。
pub async fn list_notes(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = ensure_home_workspace(&state, &principal).await?;
    let fs = workspace_backend(&state, &workspace)?;

    let rel = normalize_rel(query.path.as_deref());
    let depth = query.depth.unwrap_or(2).clamp(1, MAX_DEPTH);
    let folder = normalize_folder(query.folder.as_deref())?;
    let limit = query.limit.map(|limit| limit.clamp(1, MAX_LIST_LIMIT));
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

    // folder 过滤与 limit 截断都在读文件**之前**做：没返回的行不花读取成本。
    let folder_prefix = folder.as_ref().map(|folder| format!("{folder}/"));
    let mut candidates = Vec::new();
    for entry in &listing.entries {
        let shown = shown_path(prefix, &entry.path);
        if folder_prefix
            .as_ref()
            .is_some_and(|prefix| !shown.starts_with(prefix.as_str()))
        {
            continue;
        }
        candidates.push((shown, entry));
    }
    let mut truncated = listing.truncated;
    if let Some(limit) = limit
        && candidates.len() > limit
    {
        candidates.truncate(limit);
        truncated = true;
    }

    let mut rows = Vec::with_capacity(candidates.len());
    for (shown, entry) in candidates {
        let mut row = entry_json(entry);
        row["path"] = json!(shown);
        if entry.kind == EntryKind::File {
            let workspace_rel = knowledge_path(&join_under(&rel, &entry.path));
            // 标题要读正文；读失败（编码/临时 I/O）就退回文件名，不整列报错。
            let content = fs
                .read_file(&workspace_rel, 1, None)
                .await
                .ok()
                .map(|result| result.content);
            row["title"] = json!(note_title(content.as_deref().unwrap_or(""), &shown));
            row["updated"] = json!(file_updated(fs.root(), &workspace_rel).await);
            // 目录没有 frontmatter；只有 markdown note 才带这个键（ADR 0020 契约 1）。
            if is_markdown(&entry.path) {
                row["frontmatter"] = frontmatter_json(content.as_deref());
            }
        } else {
            row["title"] = json!(shown.rsplit('/').next().unwrap_or(shown.as_str()));
            row["updated"] = Value::Null;
        }
        rows.push(row);
    }

    let notes = rows.clone();
    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "path": rel,
        "entries": rows,
        // 前端（`Dashboard/widgets/definitions/KnowledgeWidget.tsx`）读 `data.notes`；
        // `entries` 是既有键，保留给旧客户端。两个键同值。
        "notes": notes,
        "truncated": truncated,
    })))
}

/// 把 `{path}` 规范化成**相对知识库根**的相对路径。
///
/// 先过与文件接口同一个 [`normalize_relative`]（拒绝 `..`、绝对路径、盘符、
/// NUL），因此这里不存在第二套"路径是否越界"的判定。结果再让
/// [`knowledge_path`] 拼前缀。
fn note_relative(raw: &str) -> Result<String, ApiError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(ApiError::PathInvalid {
            reason: "缺少 note 路径".to_owned(),
        });
    }
    let rel = normalize_relative(raw)?;
    if rel == "." {
        return Err(ApiError::PathInvalid {
            reason: "note 路径不能是根目录".to_owned(),
        });
    }
    // 与 `knowledge_path` 的兼容：允许调用方带 `knowledge/` 前缀。
    let rel = match rel.strip_prefix(KNOWLEDGE_DIR) {
        Some(rest) if !rest.trim_start_matches('/').is_empty() => {
            rest.trim_start_matches('/').to_owned()
        }
        _ => rel,
    };
    Ok(rel)
}

/// note 的标题：第一条 `#` 标题；没有就用文件名（去掉 `.md`）。
pub(crate) fn note_title(content: &str, rel: &str) -> String {
    let heading = content.lines().find_map(|line| {
        let text = line.trim_start().strip_prefix('#')?;
        let text = text.trim_start_matches('#').trim();
        (!text.is_empty()).then(|| text.to_owned())
    });
    heading.unwrap_or_else(|| {
        rel.rsplit('/')
            .next()
            .unwrap_or(rel)
            .trim_end_matches(".md")
            .to_owned()
    })
}

/// frontmatter 里的 `tags`。只认两种常见写法（`tags: [a, b]` 与 `tags:\n- a`）；
/// 解析不了就是空数组——**不猜**。
fn note_tags(content: &str) -> Vec<String> {
    let mut lines = content.lines();
    if lines.next().map(str::trim) != Some("---") {
        return Vec::new();
    }
    let mut tags = Vec::new();
    let mut in_tags = false;
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("tags:") {
            in_tags = true;
            let rest = rest.trim();
            if rest.starts_with('[') && rest.ends_with(']') {
                for item in rest[1..rest.len() - 1].split(',') {
                    push_tag(&mut tags, item);
                }
                in_tags = false;
            } else if !rest.is_empty() {
                push_tag(&mut tags, rest);
                in_tags = false;
            }
        } else if in_tags && trimmed.starts_with("- ") {
            push_tag(&mut tags, &trimmed[2..]);
        } else if !trimmed.is_empty() {
            in_tags = false;
        }
    }
    tags
}

fn push_tag(tags: &mut Vec<String>, raw: &str) {
    let tag = raw.trim().trim_matches(['"', '\'']).trim();
    if !tag.is_empty() && !tags.iter().any(|existing| existing == tag) {
        tags.push(tag.to_owned());
    }
}

/// `GET /api/v1/knowledge/notes/{path}`
///
/// `path` 是**相对知识库根**的路径（`notes/` 前缀已经由路由承担）。
/// 路径越界（`..` / 绝对路径）在碰文件系统之前就拒绝；不存在 → 404。
///
/// 响应同时给两套字段：`content`（v1 旧形状）与 dsalpha 的
/// `text` / `title` / `tags` / `updated`。`updated` 恒 `null`：文件接口没有
/// mtime 来源，**不拿当前时间冒充**。
pub async fn get_note(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(path): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let workspace = ensure_home_workspace(&state, &principal).await?;
    let fs = workspace_backend(&state, &workspace)?;

    // 不 `trim_start_matches('/')`：axum 0.8 的 `{*path}` 不再带前导 `/`，
    // 保留它才能让 [`normalize_relative`] 把 `//etc/passwd` 这类绝对路径拒掉。
    let rel = note_relative(&path)?;
    let result = fs
        .read_file(&knowledge_path(&rel), 1, None)
        .await
        .map_err(map_file_error)?;
    let title = note_title(&result.content, &rel);
    let tags = note_tags(&result.content);
    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "path": rel,
        "content": result.content,
        "text": result.content,
        "title": title,
        "tags": tags,
        "updated": Value::Null,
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

/// 在一篇索引笔记里找关键词：title / body / tags / symbols / sectors。
///
/// 返回一条能让调用方看到上下文的 snippet（正文命中的那一行优先）。
fn search_snippet(note: &KnowledgeNote, needle: &str) -> Option<String> {
    if note.title.to_lowercase().contains(needle) {
        return Some(snippet_for(&note.title));
    }
    if let Some(line) = note
        .body
        .lines()
        .find(|line| line.to_lowercase().contains(needle))
    {
        return Some(snippet_for(line));
    }
    for value in note
        .tags
        .iter()
        .chain(note.symbols.iter())
        .chain(note.sectors.iter())
    {
        if value.to_lowercase().contains(needle) {
            return Some(snippet_for(value));
        }
    }
    None
}

/// `GET /api/v1/knowledge/search?q=&limit=&symbol=&sector=`
///
/// P3 起从 `knowledge_notes` 派生索引检索：正文 / title / tags / symbols / sectors
/// 都参与大小写不敏感的子串匹配（中文直接按 Unicode 子串，不需要分词）。索引为空
/// 时先按文件重建一次，因此经由文件接口写入、还没走 reconcile 的 note 也能搜到。
///
/// 结构化过滤（`symbol` / `sector`）与关键词是 AND 关系，保持 P1 契约。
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
    let symbol_filter = non_empty(query.symbol.as_deref());
    let sector_filter = non_empty(query.sector.as_deref());

    let workspace = ensure_home_workspace(&state, &principal).await?;
    let fs = workspace_backend(&state, &workspace)?;
    ensure_index(&state, workspace.id, &fs).await?;

    let mut items = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;
    for note in state.stores.knowledge.list_notes(workspace.id).await? {
        if items.len() >= limit || scanned >= MAX_SEARCH_FILES {
            truncated = true;
            break;
        }
        scanned += 1;
        if let Some(symbol) = &symbol_filter
            && !note.symbols.iter().any(|value| value == symbol)
        {
            continue;
        }
        if let Some(sector) = &sector_filter
            && !note.sectors.iter().any(|value| value == sector)
        {
            continue;
        }
        if let Some(snippet) = search_snippet(&note, &needle) {
            items.push(json!({
                "path": note.path,
                "title": note.title,
                "type": note.note_type,
                "snippet": snippet,
                "symbols": note.symbols,
                "sectors": note.sectors,
                "tags": note.tags,
                "updated": note.updated_at.to_rfc3339_opts(SecondsFormat::Millis, true),
            }));
        }
    }

    let total = items.len();
    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "query": query.q,
        "items": items.clone(),
        // 前端（`KnowledgeWidget.tsx` 的搜索）读 `data.hits`；`items` 是既有键，
        // 保留给旧客户端。两个键同值。
        "hits": items,
        "total": total,
        "scanned": scanned,
        "truncated": truncated,
        "filters": { "symbol": symbol_filter, "sector": sector_filter },
    })))
}

/// 去掉首尾空白后为空的参数当"没传"（`?symbol=` 不该被当成查询空字符串）。
fn non_empty(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// `updated` 倒序（RFC 3339 同格式，字典序即时间序）；读不到 mtime 的排最后。
fn newer_first(left: &Value, right: &Value) -> std::cmp::Ordering {
    match (left["updated"].as_str(), right["updated"].as_str()) {
        (Some(left), Some(right)) => right.cmp(left),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

/// `GET /api/v1/knowledge/related?symbol=600519.SH` 或 `?sector=白酒`
///
/// 按 frontmatter 的 `symbols` / `sectors` **精确匹配**（大小写敏感，与文件里写的一致），
/// `updated` 倒序，`limit` 默认 50 / 上限 200。`reason` 目前只会是 `frontmatter`：
/// 正文命中（`body`）留 P1，字段先占位（ADR 0020 契约 2）。
///
/// P0 没有索引表，这里是**实时扫** `knowledge/` 下所有 `.md`（O(n)，ADR 0020 已接受）。
pub async fn related(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<RelatedQuery>,
) -> Result<Json<Value>, ApiError> {
    // 二选一：都给 / 都不给都是调用方的错。
    let (field, needle) = match (
        non_empty(query.symbol.as_deref()),
        non_empty(query.sector.as_deref()),
    ) {
        (Some(symbol), None) => ("symbols", symbol),
        (None, Some(sector)) => ("sectors", sector),
        (Some(_), Some(_)) => {
            return Err(ApiError::BadRequest(
                "symbol 与 sector 只能给一个".to_owned(),
            ));
        }
        (None, None) => {
            return Err(ApiError::BadRequest(
                "需要 symbol 或 sector 之一".to_owned(),
            ));
        }
    };
    let limit = query
        .limit
        .unwrap_or(DEFAULT_RELATED_LIMIT)
        .clamp(1, MAX_RELATED_LIMIT);

    let workspace = ensure_home_workspace(&state, &principal).await?;
    let fs = workspace_backend(&state, &workspace)?;

    let listing = match fs.list_dir(KNOWLEDGE_DIR, MAX_DEPTH).await {
        Ok(listing) => listing,
        // 没有 knowledge/ 就是空结果，不是 404。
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
        .filter(|entry| is_markdown(&entry.path))
    {
        if scanned >= MAX_RELATED_FILES {
            truncated = true;
            break;
        }
        scanned += 1;
        let workspace_rel = knowledge_path(&entry.path);
        // 读不出来（编码/临时 I/O）就跳过这一篇，不整列报错。
        let Ok(result) = fs.read_file(&workspace_rel, 1, None).await else {
            continue;
        };
        let frontmatter = knowledge_frontmatter::parse(&result.content);
        let Some(map) = frontmatter.map() else {
            // 没有 frontmatter 或者脏 YAML：都不参与结构化匹配。
            continue;
        };
        if !knowledge_frontmatter::strings(map, field)
            .iter()
            .any(|value| value == &needle)
        {
            continue;
        }
        items.push(json!({
            "path": entry.path,
            "title": knowledge_frontmatter::text(map, "title")
                .unwrap_or_else(|| note_title(&result.content, &entry.path)),
            "type": knowledge_frontmatter::text(map, "type"),
            "symbols": knowledge_frontmatter::strings(map, "symbols"),
            "sectors": knowledge_frontmatter::strings(map, "sectors"),
            "updated": file_updated(fs.root(), &workspace_rel).await,
            "reason": "frontmatter",
        }));
    }
    items.sort_by(newer_first);

    let total = items.len();
    if total > limit {
        items.truncate(limit);
        truncated = true;
    }

    let echo = match field {
        "symbols" => json!({ "symbol": needle }),
        _ => json!({ "sector": needle }),
    };
    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "query": echo,
        "items": items,
        "total": total,
        "scanned": scanned,
        "truncated": truncated,
    })))
}

/// 顶层文件夹的笔记数（前端 `FolderRow {name, count}`）。
///
/// 根目录笔记记作 `(根目录)`（半角括号）：前端 chip 用它表示"不按文件夹过滤"。
/// 只统计文件；子文件夹归到它的一级目录名下。
fn folder_rows(files: &[&roostbot_tools::DirEntry]) -> Vec<Value> {
    let mut folders: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for entry in files {
        match entry.path.split_once('/') {
            Some((folder, _)) => *folders.entry(folder).or_default() += 1,
            None => *folders.entry(ROOT_FOLDER_LABEL).or_default() += 1,
        }
    }
    let mut rows: Vec<Value> = folders
        .into_iter()
        .map(|(name, count)| json!({ "name": name, "count": count }))
        .collect();
    // 根目录排第一（BTreeMap 已按名字排好），再是各文件夹。
    if let Some(index) = rows.iter().position(|row| row["name"] == ROOT_FOLDER_LABEL) {
        let root = rows.remove(index);
        rows.insert(0, root);
    }
    rows
}

/// 根目录笔记在 `folders` 里的展示名（与前端 `KnowledgeWidget.tsx` 的特判一致）。
const ROOT_FOLDER_LABEL: &str = "(根目录)";

/// `GET /api/v1/knowledge/summary`
///
/// 旧键（note_count / markdown_count / total_bytes）保留；前端 Dashboard 读
/// `{configured, count, folders}`，这里加别名：
/// - `configured`：知识库根目录存在（空目录也算"已配置"，只是没笔记）；
/// - `count`：`note_count` 的同值别名；
/// - `folders`：顶层文件夹与笔记数（根目录笔记记作 `(根目录)`，与前端 chip 的
///   特判字符串一致）。
pub async fn summary(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let workspace = ensure_home_workspace(&state, &principal).await?;
    let fs = workspace_backend(&state, &workspace)?;

    let (entries, truncated, configured) = match fs.list_dir(KNOWLEDGE_DIR, MAX_DEPTH).await {
        Ok(listing) => (listing.entries, listing.truncated, true),
        // 还没建 knowledge/ → 诚实 configured=false，不是 404。
        Err(roostbot_agent::tool::ToolError::NotFound(_)) => (Vec::new(), false, false),
        Err(err) => return Err(map_file_error(err)),
    };

    let files: Vec<&roostbot_tools::DirEntry> = entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::File)
        .collect();
    let note_count = files.len();
    let markdown_count = files
        .iter()
        .filter(|entry| entry.path.to_lowercase().ends_with(".md"))
        .count();
    let total_bytes: u64 = files.iter().map(|entry| entry.size).sum();
    let folders = folder_rows(&files);

    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "configured": configured,
        "count": note_count,
        "folders": folders,
        "note_count": note_count,
        "markdown_count": markdown_count,
        "total_bytes": total_bytes,
        "truncated": truncated,
        "generated_at": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    })))
}

// ---------------------------------------------------------------- P1：写入 + 索引

/// frontmatter 校验失败 → 400，`detail.code = frontmatter_invalid`。
fn frontmatter_error(reason: String) -> ApiError {
    ApiError::Structured {
        status: axum::http::StatusCode::BAD_REQUEST,
        message: format!("frontmatter 校验失败: {reason}"),
        detail: json!({ "code": "frontmatter_invalid", "reason": reason }),
    }
}

/// 可写的 note 路径：仍走 [`note_relative`] 的越界判定，并限制为 markdown。
fn note_write_relative(raw: &str) -> Result<String, ApiError> {
    let rel = note_relative(raw)?;
    if !is_markdown(&rel) {
        return Err(ApiError::PathInvalid {
            reason: "note 路径必须以 .md 结尾".to_owned(),
        });
    }
    Ok(rel)
}

/// 读整篇 note：优先整份读；超过读取上限时退回分页读（索引接受截断正文）。
async fn read_note_content(fs: &roostbot_tools::LocalFs, path: &str) -> Result<String, ApiError> {
    let rel = knowledge_path(path);
    match fs.read_whole_file(&rel).await {
        Ok(content) => Ok(content),
        Err(whole_error) => match fs.read_file(&rel, 1, None).await {
            Ok(result) => Ok(result.content),
            Err(_) => Err(map_file_error(whole_error)),
        },
    }
}

/// 读**整篇** note，供写回路径使用：不返回截断正文，超过整读上限 / 二进制 /
/// 非 UTF-8 一律报错。
///
/// [`read_note_content`] 对索引读取可以退回分页截断；但 rename 与修链会把读到的
/// 正文写回磁盘，拿半篇正文覆盖就是数据丢失，所以写回路径必须整份读取。
async fn read_note_content_full(
    fs: &roostbot_tools::LocalFs,
    path: &str,
) -> Result<String, ApiError> {
    fs.read_whole_file(&knowledge_path(path))
        .await
        .map_err(map_file_error)
}

/// 工作区里所有 markdown note 的相对路径（相对 `knowledge/`，按目录列举顺序）。
async fn list_markdown_paths(fs: &roostbot_tools::LocalFs) -> Result<Vec<String>, ApiError> {
    let listing = match fs.list_dir(KNOWLEDGE_DIR, MAX_DEPTH).await {
        Ok(listing) => listing,
        Err(roostbot_agent::tool::ToolError::NotFound(_)) => {
            return Ok(Vec::new());
        }
        Err(err) => return Err(map_file_error(err)),
    };
    Ok(listing
        .entries
        .into_iter()
        .filter(|entry| entry.kind == EntryKind::File && is_markdown(&entry.path))
        .map(|entry| entry.path)
        .collect())
}

fn content_hash(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 一篇完整正文 → 历史版本。`body` 存整篇（含 frontmatter），恢复时原样写回。
fn knowledge_version(path: &str, content: &str, actor: Option<&str>) -> KnowledgeVersion {
    KnowledgeVersion {
        path: path.to_owned(),
        content_hash: content_hash(content),
        body: content.to_owned(),
        frontmatter: knowledge_frontmatter::parse(content).to_json(),
        created_at: Utc::now(),
        actor: actor.map(str::to_owned),
    }
}

/// 记一个版本。**失败只记日志**：文件已经写成功，版本历史是附加能力，
/// 不能因为它失败把一次成功的保存报成失败。
async fn record_version(
    state: &AppState,
    workspace_id: WorkspaceId,
    path: &str,
    content: &str,
    actor: Option<&str>,
) -> bool {
    match state
        .stores
        .knowledge
        .record_version(workspace_id, knowledge_version(path, content, actor))
        .await
    {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(path, error = %err, "知识库版本记录失败：文件已写入，历史缺少一版");
            false
        }
    }
}

/// 文件 mtime；读不到就退回当前时间（索引只需要一个可排序的时间）。
async fn file_updated_at(root: &std::path::Path, workspace_rel: &str) -> DateTime<Utc> {
    tokio::fs::metadata(root.join(workspace_rel))
        .await
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .map_or_else(Utc::now, DateTime::<Utc>::from)
}

/// 一篇正文 → 索引行。标题 / 类型 / 关联字段都从 frontmatter 取，缺省用文件名/`note`。
fn note_from_content(path: &str, content: &str, updated_at: DateTime<Utc>) -> KnowledgeNote {
    let frontmatter = knowledge_frontmatter::parse(content);
    let map = frontmatter.map();
    let title = map
        .and_then(|map| knowledge_frontmatter::text(map, "title"))
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| note_title(content, path));
    let note_type = map
        .and_then(|map| knowledge_frontmatter::text(map, "type"))
        .unwrap_or_else(|| "note".to_owned());
    let strings = |key: &str| {
        map.map(|map| knowledge_frontmatter::strings(map, key))
            .unwrap_or_default()
    };
    KnowledgeNote {
        path: path.to_owned(),
        title,
        note_type,
        frontmatter: frontmatter.to_json(),
        body: knowledge_frontmatter::body_after_frontmatter(content).to_owned(),
        content_hash: content_hash(content),
        symbols: strings("symbols"),
        sectors: strings("sectors"),
        tags: strings("tags"),
        updated_at,
    }
}

/// 提取 `[[...]]` 的原始目标（含 `#anchor` / `|alias`，由调用方再拆）。
fn raw_wikilinks(content: &str) -> Vec<&str> {
    let bytes = content.as_bytes();
    let mut links = Vec::new();
    let mut index = 0usize;
    while index + 1 < bytes.len() {
        if bytes[index] == b'[' && bytes[index + 1] == b'[' {
            let after = &content[index + 2..];
            if let Some(end) = after.find("]]") {
                let inner = &after[..end];
                links.push(inner.split_once('|').map_or(inner, |(target, _)| target));
                index += 2 + end + 2;
                continue;
            }
        }
        index += 1;
    }
    links
}

/// 把 wikilink 目标解析成 note 路径（带 `.md`）。
///
/// - 带锚点（`#标题`）只取锚点前的部分；
/// - 有扩展名但不是 `.md` → 附件，不是 note（`None`）；
/// - 无扩展名 → 补 `.md`；无目录的短链接按文件名在所有 note 里唯一匹配。
fn resolve_note_target(raw: &str, known: &[String]) -> Option<String> {
    let target = raw
        .split('#')
        .next()
        .unwrap_or(raw)
        .trim()
        .trim_matches('/');
    let target = target.strip_prefix("knowledge/").unwrap_or(target);
    if target.is_empty() {
        return None;
    }
    let file = target.rsplit('/').next().unwrap_or(target);
    if file.contains('.') {
        return target
            .to_ascii_lowercase()
            .ends_with(".md")
            .then(|| target.to_owned());
    }
    let candidate = format!("{target}.md");
    if known.iter().any(|path| path == &candidate) {
        return Some(candidate);
    }
    if !target.contains('/') {
        // `[[贵州茅台]]`：Obsidian 的短链接。唯一命中才采用，避免歧义命中别人。
        let mut matches = known
            .iter()
            .filter(|path| path.rsplit('/').next() == Some(candidate.as_str()));
        if let Some(first) = matches.next()
            && matches.next().is_none()
        {
            return Some(first.clone());
        }
    }
    Some(candidate)
}

/// 一篇 note 的出链：正文 wikilink + frontmatter.symbols + frontmatter.sectors。
fn note_links(path: &str, content: &str, known: &[String]) -> Vec<KnowledgeLink> {
    let mut edges: BTreeSet<(String, &'static str)> = BTreeSet::new();
    for raw in raw_wikilinks(content) {
        if let Some(target) = resolve_note_target(raw, known) {
            edges.insert((target, "wikilink"));
        }
    }
    if let Some(map) = knowledge_frontmatter::parse(content).map() {
        for symbol in knowledge_frontmatter::strings(map, "symbols") {
            if !symbol.trim().is_empty() {
                edges.insert((symbol, "symbol"));
            }
        }
        for sector in knowledge_frontmatter::strings(map, "sectors") {
            if !sector.trim().is_empty() {
                edges.insert((sector, "sector"));
            }
        }
    }
    edges
        .into_iter()
        .map(|(to_path, kind)| KnowledgeLink {
            from_path: path.to_owned(),
            to_path,
            kind: kind.to_owned(),
        })
        .collect()
}

/// 全量扫描 `knowledge/` → 索引行 + 边。读不出来的单篇跳过，不整次失败。
async fn scan_index(
    fs: &roostbot_tools::LocalFs,
) -> Result<(Vec<KnowledgeNote>, Vec<KnowledgeLink>), ApiError> {
    let paths = list_markdown_paths(fs).await?;
    let mut notes = Vec::with_capacity(paths.len());
    let mut links = Vec::new();
    for path in &paths {
        let Ok(content) = read_note_content(fs, path).await else {
            continue;
        };
        let updated_at = file_updated_at(fs.root(), &knowledge_path(path)).await;
        notes.push(note_from_content(path, &content, updated_at));
        links.extend(note_links(path, &content, &paths));
    }
    Ok((notes, links))
}

/// 写一篇后同步索引。**失败只记日志**：文件已经写成功，索引可以 reconcile 重建。
async fn sync_single_note(
    state: &AppState,
    workspace_id: WorkspaceId,
    fs: &roostbot_tools::LocalFs,
    path: &str,
    content: &str,
    updated_at: DateTime<Utc>,
) -> bool {
    let known = match list_markdown_paths(fs).await {
        Ok(known) => known,
        Err(err) => {
            tracing::warn!(path, error = ?err, "知识库索引同步失败：列目录失败");
            return false;
        }
    };
    let note = note_from_content(path, content, updated_at);
    let links = note_links(path, content, &known);
    match state
        .stores
        .knowledge
        .upsert_note(workspace_id, note, links)
        .await
    {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(path, error = %err, "知识库索引同步失败：文件已写入，索引待 reconcile");
            false
        }
    }
}

/// 索引为空但文件存在（例如用户经由文件接口写入）时，先按文件重建一次。
async fn ensure_index(
    state: &AppState,
    workspace_id: WorkspaceId,
    fs: &roostbot_tools::LocalFs,
) -> Result<(), ApiError> {
    if !state
        .stores
        .knowledge
        .list_notes(workspace_id)
        .await?
        .is_empty()
    {
        return Ok(());
    }
    let (notes, links) = scan_index(fs).await?;
    if notes.is_empty() {
        return Ok(());
    }
    state
        .stores
        .knowledge
        .replace_workspace(workspace_id, notes, links)
        .await?;
    Ok(())
}

/// 重写正文里指向 `from` 的 wikilink 目标为 `to`（保留 alias / anchor / 原扩展名风格）。
fn rewrite_wikilinks(content: &str, from: &str, to: &str, known: &[String]) -> (String, usize) {
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    let mut count = 0usize;
    while let Some(start) = rest.find("[[") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("]]") else {
            out.push_str(&rest[start..]);
            return (out, count);
        };
        let inner = &after[..end];
        let (target_part, alias) = match inner.find('|') {
            Some(index) => (&inner[..index], &inner[index..]),
            None => (inner, ""),
        };
        let (target, anchor) = match target_part.split_once('#') {
            Some((target, anchor)) => (target, Some(anchor)),
            None => (target_part, None),
        };
        if resolve_note_target(target, known).as_deref() == Some(from) {
            let mut rewritten = if target.trim().to_ascii_lowercase().ends_with(".md") {
                to.to_owned()
            } else {
                to.strip_suffix(".md").unwrap_or(to).to_owned()
            };
            if let Some(anchor) = anchor {
                rewritten.push('#');
                rewritten.push_str(anchor);
            }
            out.push_str("[[");
            out.push_str(&rewritten);
            out.push_str(alias);
            out.push_str("]]");
            count += 1;
        } else {
            out.push_str(&rest[start..start + 2 + end + 2]);
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    (out, count)
}

/// `PUT /api/v1/knowledge/notes/{path}`：新建 / 覆盖一篇 note。
///
/// 顺序是**先文件、后索引**：文件写失败直接返回错误；索引失败返回
/// `indexed=false`，文件仍然生效（ADR 0051「文件是真相」）。
pub async fn put_note(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(path): AxumPath<String>,
    Json(body): Json<WriteNoteBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = ensure_home_workspace(&state, &principal).await?;
    let fs = workspace_backend(&state, &workspace)?;

    let rel = note_write_relative(&path)?;
    let validated = knowledge_frontmatter::validate(&body.content).map_err(frontmatter_error)?;
    let workspace_rel = knowledge_path(&rel);
    let existed = fs.read_file(&workspace_rel, 1, None).await.is_ok();
    fs.write_file(&workspace_rel, &body.content, true)
        .await
        .map_err(map_file_error)?;

    let updated_at = Utc::now();
    let indexed =
        sync_single_note(&state, workspace.id, &fs, &rel, &body.content, updated_at).await;
    let versioned = record_version(
        &state,
        workspace.id,
        &rel,
        &body.content,
        Some(&principal.user_id),
    )
    .await;
    let title = validated
        .title
        .unwrap_or_else(|| note_title(&body.content, &rel));

    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "path": rel,
        "created": !existed,
        "overwritten": existed,
        "title": title,
        "type": validated.note_type,
        "symbols": validated.symbols,
        "sectors": validated.sectors,
        "tags": validated.tags,
        "updated": updated_at.to_rfc3339_opts(SecondsFormat::Millis, true),
        "indexed": indexed,
        "versioned": versioned,
    })))
}

/// `DELETE /api/v1/knowledge/notes/{path}`：删文件 + 删索引行。
pub async fn delete_note(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(path): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let workspace = ensure_home_workspace(&state, &principal).await?;
    let fs = workspace_backend(&state, &workspace)?;

    let rel = note_relative(&path)?;
    // 删除前留一版完整正文：历史不随文件删除而消失（迁移 0094 没有外键）。
    let previous = if is_markdown(&rel) {
        read_note_content_full(&fs, &rel).await.ok()
    } else {
        None
    };
    fs.remove(&knowledge_path(&rel))
        .await
        .map_err(map_file_error)?;
    let indexed = match state.stores.knowledge.delete_note(workspace.id, &rel).await {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(path = %rel, error = %err, "知识库索引删除失败：文件已删除，索引待 reconcile");
            false
        }
    };
    let versioned = match previous {
        Some(content) => {
            record_version(
                &state,
                workspace.id,
                &rel,
                &content,
                Some(&principal.user_id),
            )
            .await
        }
        None => false,
    };
    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "path": rel,
        "deleted": true,
        "indexed": indexed,
        "versioned": versioned,
    })))
}

/// rename 的文件层写计划：**所有读取都先做完**，之后才允许写。
///
/// 读失败（含超过整读上限）时磁盘还没有任何改动；写阶段失败则按计划回滚。
struct RenamePlan {
    to: String,
    /// 源笔记的完整正文。
    content: String,
    /// 需要改写 wikilink 的引用方。
    rewrites: Vec<LinkRewrite>,
}

/// 一篇引用方 note 的修链结果；`before` 留着失败回滚用。
struct LinkRewrite {
    path: String,
    before: String,
    after: String,
    links: usize,
}

/// 计算 rename 的完整写计划。**任何读取都在写入之前完成**：
/// 读不到完整正文（> 1 MiB / 二进制 / 非 UTF-8 / I/O 失败）时直接失败，
/// 磁盘保持原状，不会被截断正文或半套修链污染。
async fn plan_rename(
    fs: &roostbot_tools::LocalFs,
    from: &str,
    to: &str,
) -> Result<RenamePlan, ApiError> {
    // 写回路径必须整份读取：截断正文写进新文件就是丢内容。
    let content = read_note_content_full(fs, from).await?;
    // 只有 NotFound 才代表"目标不存在"；其它错误（权限 / 目录 / I/O）不能
    // 当成不存在去覆盖——否则会静默踩掉一个无关的文件。
    match fs.read_file(&knowledge_path(to), 1, None).await {
        Ok(_) => return Err(ApiError::Conflict(format!("目标 note 已存在: {to}"))),
        Err(roostbot_agent::tool::ToolError::NotFound(_)) => {}
        Err(err) => return Err(map_file_error(err)),
    }

    // 修链以**旧路径集合**解析目标（此时旧文件还在，短链接仍能唯一命中）。
    let known = list_markdown_paths(fs).await?;
    let mut rewrites = Vec::new();
    for other in known
        .iter()
        .filter(|path| path.as_str() != from && path.as_str() != to)
    {
        // 引用方也要整份读取：读不到完整正文就失败，不拿截断正文覆盖别人。
        let before = read_note_content_full(fs, other).await?;
        let (after, links) = rewrite_wikilinks(&before, from, to, &known);
        if links > 0 && after != before {
            rewrites.push(LinkRewrite {
                path: other.clone(),
                before,
                after,
                links,
            });
        }
    }
    Ok(RenamePlan {
        to: to.to_owned(),
        content,
        rewrites,
    })
}

/// 按计划落盘：先写目标（内容先安全落地），再修链，最后删源文件。
///
/// 任一步失败都回滚已生效的改动，磁盘回到改名前的状态；同一个请求因此可以
/// 安全重试（不会因为目标文件残留而 409）。
async fn apply_rename(
    fs: &roostbot_tools::LocalFs,
    from: &str,
    plan: &RenamePlan,
) -> Result<usize, ApiError> {
    fs.write_file(&knowledge_path(&plan.to), &plan.content, true)
        .await
        .map_err(map_file_error)?;

    let mut applied: Vec<&LinkRewrite> = Vec::with_capacity(plan.rewrites.len());
    for rewrite in &plan.rewrites {
        if let Err(err) = fs
            .write_file(&knowledge_path(&rewrite.path), &rewrite.after, true)
            .await
        {
            return Err(rollback_after_failure(fs, plan, &applied, err).await);
        }
        applied.push(rewrite);
    }
    match fs.remove(&knowledge_path(from)).await {
        Ok(_) => {}
        // 源文件已经被别处删掉（例如同一个改名被并发完成）：目标已持有正文，
        // 按成功处理，避免回滚把唯一一份内容删掉。
        Err(roostbot_agent::tool::ToolError::NotFound(_)) => {
            tracing::debug!(from = %from, "改名时源文件已不存在，按成功处理");
        }
        Err(err) => return Err(rollback_after_failure(fs, plan, &applied, err).await),
    }
    Ok(plan.rewrites.iter().map(|rewrite| rewrite.links).sum())
}

/// 失败后回滚：逆序还原已改写的引用方，再删掉本次新写的目标文件。
///
/// 只覆盖"内容仍是我们写的那一份"的文件：并发修改别人的正文比保留半套状态更糟。
/// 回滚自身失败时返回 500 并在消息里列出未恢复的步骤（此时磁盘需要人工核对）；
/// 回滚成功则原样返回本次失败的 HTTP 映射。
async fn rollback_after_failure(
    fs: &roostbot_tools::LocalFs,
    plan: &RenamePlan,
    applied: &[&LinkRewrite],
    cause: roostbot_agent::tool::ToolError,
) -> ApiError {
    let mut problems = Vec::new();
    for rewrite in applied.iter().rev() {
        let rel = knowledge_path(&rewrite.path);
        let path = rewrite.path.as_str();
        match fs.read_whole_file(&rel).await {
            Ok(current) if current == rewrite.after => {
                if let Err(err) = fs.write_file(&rel, &rewrite.before, true).await {
                    problems.push(format!("恢复 {path} 失败: {err:?}"));
                }
            }
            Ok(_) => problems.push(format!("{path} 已被并发修改，未回滚")),
            Err(err) => problems.push(format!("回滚前读取 {path} 失败: {err:?}")),
        }
    }
    let dest = knowledge_path(&plan.to);
    let to = plan.to.as_str();
    match fs.read_whole_file(&dest).await {
        Ok(current) if current == plan.content => {
            if let Err(err) = fs.remove(&dest).await {
                problems.push(format!("删除目标 {to} 失败: {err:?}"));
            }
        }
        Ok(_) => problems.push(format!("目标 {to} 已被并发修改，未删除")),
        // 没写成就没有可删的；其余错误留给下面的 500。
        Err(roostbot_agent::tool::ToolError::NotFound(_)) => {}
        Err(err) => problems.push(format!("回滚前读取目标 {to} 失败: {err:?}")),
    }

    let error = map_file_error(cause);
    if problems.is_empty() {
        return error;
    }
    tracing::error!(
        to = %plan.to,
        error = %error.detail(),
        problems = ?problems,
        "知识库改名失败且回滚未完成"
    );
    ApiError::Internal(format!(
        "改名失败（{}）；回滚未完成：{}",
        error.detail(),
        problems.join("；")
    ))
}

/// `POST /api/v1/knowledge/notes/rename`（body `{from,to}`）：改名并修所有 `[[...]]`。
///
/// 顺序：**读完整计划**（源笔记 + 所有引用方的完整正文）→ 写新文件 → 重写其它
/// note 的 wikilink → 删旧文件 → 全量重建索引。文件阶段任一步失败都会回滚，
/// 磁盘回到改名前的状态，重试是安全的；写回只用完整正文，绝不写截断内容。
pub async fn rename_note(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<RenameNoteBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = ensure_home_workspace(&state, &principal).await?;
    let fs = workspace_backend(&state, &workspace)?;

    let from = note_relative(&body.from)?;
    let to = note_write_relative(&body.to)?;
    if from == to {
        return Err(ApiError::BadRequest("from 与 to 不能相同".to_owned()));
    }
    let plan = plan_rename(&fs, &from, &to).await?;
    let updated_links = apply_rename(&fs, &from, &plan).await?;

    // 历史跟笔记走：旧路径已有的版本复制到新路径，再把本次内容记一版。
    if let Err(err) = state
        .stores
        .knowledge
        .copy_versions(workspace.id, &from, &to)
        .await
    {
        tracing::warn!(from = %from, to = %to, error = %err, "知识库历史复制失败：文件已改名");
    }
    let versioned = record_version(
        &state,
        workspace.id,
        &to,
        &plan.content,
        Some(&principal.user_id),
    )
    .await;

    // 改名会改动多篇文件，直接全量重建索引（幂等，且不会残留旧路径的边）。
    let (notes, links) = scan_index(&fs).await?;
    let indexed = match state
        .stores
        .knowledge
        .replace_workspace(workspace.id, notes, links)
        .await
    {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(from = %from, to = %to, error = %err, "知识库索引重建失败：文件已改名，索引待 reconcile");
            false
        }
    };

    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "from": from,
        "to": to,
        "updated_links": updated_links,
        "indexed": indexed,
        "versioned": versioned,
    })))
}

/// `GET /api/v1/knowledge/versions?path=`：一篇笔记的历史版本（不返回正文）。
pub async fn list_versions(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<VersionsQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = ensure_home_workspace(&state, &principal).await?;
    let rel = note_relative(&query.path)?;
    let versions = state
        .stores
        .knowledge
        .list_versions(workspace.id, &rel)
        .await?;
    let items: Vec<Value> = versions
        .iter()
        .map(|version| {
            let map = version.frontmatter.as_object();
            let text = |key: &str| {
                map.and_then(|map| map.get(key))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            };
            json!({
                "path": version.path,
                "content_hash": version.content_hash,
                "title": text("title").unwrap_or_else(|| note_title(&version.body, &rel)),
                "type": text("type").unwrap_or_else(|| "note".to_owned()),
                "size_bytes": version.body.len(),
                "created_at": version.created_at.to_rfc3339_opts(SecondsFormat::Millis, true),
                "actor": version.actor,
            })
        })
        .collect();
    let total = items.len();
    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "path": rel,
        "items": items.clone(),
        // 与 notes/hits 同样保留双键：前端可读 `versions`。
        "versions": items,
        "total": total,
    })))
}

/// `GET /api/v1/knowledge/versions/{hash}?path=`：取一版的完整正文。
pub async fn version_content(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(hash): AxumPath<String>,
    Query(query): Query<VersionsQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = ensure_home_workspace(&state, &principal).await?;
    let rel = note_relative(&query.path)?;
    let version = state
        .stores
        .knowledge
        .version(workspace.id, &rel, hash.trim())
        .await?
        .ok_or_else(|| ApiError::NotFound("历史版本不存在".to_owned()))?;
    let map = version.frontmatter.as_object();
    let text = |key: &str| {
        map.and_then(|map| map.get(key))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "path": version.path,
        "content_hash": version.content_hash,
        "title": text("title").unwrap_or_else(|| note_title(&version.body, &rel)),
        "type": text("type").unwrap_or_else(|| "note".to_owned()),
        "content": version.body,
        "text": version.body,
        "created_at": version.created_at.to_rfc3339_opts(SecondsFormat::Millis, true),
        "actor": version.actor,
    })))
}

/// `POST /api/v1/knowledge/notes/restore`（body `{path, content_hash}`）：
/// 把历史版本原样写回文件并同步索引。
///
/// 不再校验 frontmatter：这一版写出时已经准入过，恢复旧内容不应因为规则升级被卡住。
pub async fn restore_note(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<RestoreNoteBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = ensure_home_workspace(&state, &principal).await?;
    let fs = workspace_backend(&state, &workspace)?;
    let rel = note_write_relative(&body.path)?;
    let version = state
        .stores
        .knowledge
        .version(workspace.id, &rel, body.content_hash.trim())
        .await?
        .ok_or_else(|| ApiError::NotFound("历史版本不存在".to_owned()))?;

    fs.write_file(&knowledge_path(&rel), &version.body, true)
        .await
        .map_err(map_file_error)?;

    let updated_at = Utc::now();
    let indexed =
        sync_single_note(&state, workspace.id, &fs, &rel, &version.body, updated_at).await;
    let versioned = record_version(
        &state,
        workspace.id,
        &rel,
        &version.body,
        Some(&principal.user_id),
    )
    .await;
    let meta = note_from_content(&rel, &version.body, updated_at);

    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "path": rel,
        "restored_from": version.content_hash,
        "title": meta.title,
        "type": meta.note_type,
        "symbols": meta.symbols,
        "sectors": meta.sectors,
        "tags": meta.tags,
        "updated": updated_at.to_rfc3339_opts(SecondsFormat::Millis, true),
        "indexed": indexed,
        "versioned": versioned,
    })))
}

/// `GET /api/v1/knowledge/export[?path=]`：
/// - 带 `path`：下载单篇文件（markdown 用 `text/markdown; charset=utf-8`）；
/// - 不带：把整个 `knowledge/` 打成 tar（`application/x-tar`）。
///
/// 导出只读文件，不碰索引；二进制附件按原字节进 tar。
pub async fn export(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ExportQuery>,
) -> Result<Response, ApiError> {
    let workspace = ensure_home_workspace(&state, &principal).await?;
    let fs = workspace_backend(&state, &workspace)?;

    if let Some(raw) = query
        .path
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        let rel = note_relative(raw)?;
        let target = fs.root().join(knowledge_path(&rel));
        let bytes = tokio::fs::read(&target).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                ApiError::NotFound("笔记不存在".to_owned())
            } else {
                ApiError::Internal("读取笔记失败".to_owned())
            }
        })?;
        let filename = rel.rsplit('/').next().unwrap_or("note.md");
        let content_type = if is_markdown(&rel) {
            "text/markdown; charset=utf-8"
        } else {
            "application/octet-stream"
        };
        return Ok(attachment_response(bytes, filename, content_type));
    }

    let listing = match fs.list_dir(KNOWLEDGE_DIR, MAX_DEPTH).await {
        Ok(listing) => listing,
        Err(roostbot_agent::tool::ToolError::NotFound(_)) => roostbot_tools::ListDirResult {
            entries: Vec::new(),
            truncated: false,
        },
        Err(err) => return Err(map_file_error(err)),
    };

    let mut archive = tar::Builder::new(Vec::new());
    let mut files = 0usize;
    for entry in listing
        .entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::File)
    {
        let target = fs.root().join(knowledge_path(&entry.path));
        let Ok(metadata) = tokio::fs::metadata(&target).await else {
            continue;
        };
        let Ok(bytes) = tokio::fs::read(&target).await else {
            continue;
        };
        let mtime = metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_secs());
        append_tar_entry(
            &mut archive,
            &format!("{KNOWLEDGE_DIR}/{}", entry.path),
            &bytes,
            mtime,
        )
        .map_err(|_| ApiError::Internal("生成归档失败".to_owned()))?;
        files += 1;
    }
    // `into_inner` 会补上 tar 结束标记的两个 512 字节零块。
    let archive = archive
        .into_inner()
        .map_err(|_| ApiError::Internal("生成归档失败".to_owned()))?;

    let length = archive.len();
    let mut response = Response::new(Body::from(archive));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-tar"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"knowledge.tar\""),
    );
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&length.to_string())
            .map_err(|_| ApiError::Internal("Content-Length 头非法".to_owned()))?,
    );
    headers.insert(
        HeaderName::from_static("x-knowledge-export-files"),
        HeaderValue::from_str(&files.to_string())
            .map_err(|_| ApiError::Internal("导出文件数头非法".to_owned()))?,
    );
    Ok(response)
}

fn attachment_response(bytes: Vec<u8>, filename: &str, content_type: &'static str) -> Response {
    let length = bytes.len();
    let safe: String = filename
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | ' ' | '~') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let filename = if safe.trim().is_empty() {
        "note.md"
    } else {
        &safe
    };
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        headers.insert(header::CONTENT_DISPOSITION, value);
    }
    if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        headers.insert(header::CONTENT_LENGTH, value);
    }
    response
}

/// 往 tar 归档里追加一个文件。
///
/// 用已声明的 `tar` 依赖写头（`plugins_package.rs` 也在用），不新增依赖。
/// ustar 的 name 字段限 100 字节：超长路径由 `tar` 的 GNU long name 扩展
/// 完整保留，不做截断。无法编码的路径返回错误，不生成有损归档。
fn append_tar_entry(
    archive: &mut tar::Builder<Vec<u8>>,
    name: &str,
    data: &[u8],
    mtime: u64,
) -> std::io::Result<()> {
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_mode(0o644);
    header.set_size(data.len() as u64);
    header.set_mtime(mtime);
    archive.append_data(&mut header, name, data)
}

/// `GET /api/v1/knowledge/backlinks?path=`：谁指向这篇 note。
pub async fn backlinks(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<BacklinksQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = ensure_home_workspace(&state, &principal).await?;
    let fs = workspace_backend(&state, &workspace)?;
    let rel = note_relative(&query.path)?;
    ensure_index(&state, workspace.id, &fs).await?;

    let notes: HashMap<String, KnowledgeNote> = state
        .stores
        .knowledge
        .list_notes(workspace.id)
        .await?
        .into_iter()
        .map(|note| (note.path.clone(), note))
        .collect();
    let links = state.stores.knowledge.backlinks(workspace.id, &rel).await?;
    let items: Vec<Value> = links
        .iter()
        .filter_map(|link| {
            let note = notes.get(&link.from_path)?;
            Some(json!({
                "path": note.path,
                "title": note.title,
                "type": note.note_type,
                "kind": link.kind,
            }))
        })
        .collect();
    let total = items.len();
    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "path": rel,
        "items": items.clone(),
        // 与 `notes`/`hits` 一样保留双键，前端可读 `backlinks`。
        "backlinks": items,
        "total": total,
        "truncated": false,
    })))
}

fn note_node_id(path: &str) -> String {
    format!("note:{path}")
}

fn symbol_node_id(symbol: &str) -> String {
    format!("symbol:{symbol}")
}

fn sector_node_id(sector: &str) -> String {
    format!("sector:{sector}")
}

/// 一条边的两个端点 id（note → note / symbol / sector）。
fn link_endpoints(link: &KnowledgeLink) -> (String, String) {
    let from = note_node_id(&link.from_path);
    let to = match link.kind.as_str() {
        "symbol" => symbol_node_id(&link.to_path),
        "sector" => sector_node_id(&link.to_path),
        _ => note_node_id(&link.to_path),
    };
    (from, to)
}

fn note_label(path: &str) -> String {
    path.rsplit('/')
        .next()
        .unwrap_or(path)
        .trim_end_matches(".md")
        .to_owned()
}

/// `GET /api/v1/knowledge/graph?symbol=&sector=&depth=`。
///
/// 节点 = note / symbol / sector；边 = wikilink / symbol / sector。带 `symbol` 或
/// `sector` 时从命中的 note 出发按 `depth` 跳扩展邻域（默认 1 跳，最多 4 跳）。
pub async fn graph(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<GraphQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = ensure_home_workspace(&state, &principal).await?;
    let fs = workspace_backend(&state, &workspace)?;
    ensure_index(&state, workspace.id, &fs).await?;

    let notes = state.stores.knowledge.list_notes(workspace.id).await?;
    let links = state.stores.knowledge.list_links(workspace.id).await?;
    let symbol_filter = non_empty(query.symbol.as_deref());
    let sector_filter = non_empty(query.sector.as_deref());
    let depth = query
        .depth
        .unwrap_or(DEFAULT_GRAPH_DEPTH)
        .clamp(1, MAX_GRAPH_DEPTH);

    let mut selected: BTreeSet<String> = BTreeSet::new();
    if symbol_filter.is_none() && sector_filter.is_none() {
        for note in &notes {
            selected.insert(note_node_id(&note.path));
        }
        for link in &links {
            let (from, to) = link_endpoints(link);
            selected.insert(from);
            selected.insert(to);
        }
    } else {
        let mut starts: BTreeSet<String> = BTreeSet::new();
        for note in &notes {
            let symbol_hit = symbol_filter
                .as_ref()
                .is_none_or(|symbol| note.symbols.iter().any(|value| value == symbol));
            let sector_hit = sector_filter
                .as_ref()
                .is_none_or(|sector| note.sectors.iter().any(|value| value == sector));
            if symbol_hit && sector_hit {
                starts.insert(note_node_id(&note.path));
            }
        }
        let mut adjacency: HashMap<String, Vec<String>> = HashMap::new();
        for link in &links {
            let (from, to) = link_endpoints(link);
            adjacency.entry(from.clone()).or_default().push(to.clone());
            adjacency.entry(to).or_default().push(from);
        }
        let mut frontier = starts.clone();
        selected.extend(starts);
        for _ in 0..depth {
            let mut next: BTreeSet<String> = BTreeSet::new();
            for id in &frontier {
                if let Some(neighbors) = adjacency.get(id) {
                    for neighbor in neighbors {
                        if selected.insert(neighbor.clone()) {
                            next.insert(neighbor.clone());
                        }
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
    }

    let note_by_path: HashMap<&str, &KnowledgeNote> = notes
        .iter()
        .map(|note| (note.path.as_str(), note))
        .collect();
    let mut nodes = Vec::with_capacity(selected.len());
    for id in &selected {
        if let Some(path) = id.strip_prefix("note:") {
            if let Some(note) = note_by_path.get(path) {
                nodes.push(json!({
                    "id": id,
                    "kind": "note",
                    "label": note.title,
                    "path": note.path,
                    "type": note.note_type,
                    "symbols": note.symbols,
                    "sectors": note.sectors,
                }));
            } else {
                // 指向尚未创建的 note：保留悬空节点，前端可以显示成"待创建"。
                nodes.push(json!({
                    "id": id,
                    "kind": "note",
                    "label": note_label(path),
                    "path": path,
                    "missing": true,
                }));
            }
        } else if let Some(symbol) = id.strip_prefix("symbol:") {
            nodes.push(json!({ "id": id, "kind": "symbol", "label": symbol }));
        } else if let Some(sector) = id.strip_prefix("sector:") {
            nodes.push(json!({ "id": id, "kind": "sector", "label": sector }));
        }
    }

    let mut edges = Vec::new();
    let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();
    for link in &links {
        let (from, to) = link_endpoints(link);
        if selected.contains(&from)
            && selected.contains(&to)
            && seen.insert((from.clone(), to.clone(), link.kind.clone()))
        {
            edges.push(json!({ "source": from, "target": to, "kind": link.kind }));
        }
    }

    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "nodes": nodes,
        "edges": edges,
        "total_nodes": nodes.len(),
        "total_edges": edges.len(),
        "filters": {
            "symbol": symbol_filter,
            "sector": sector_filter,
            "depth": depth,
        },
    })))
}

/// `POST /api/v1/knowledge/reconcile`：按文件全量重建当前工作区索引。
pub async fn reconcile(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let workspace = ensure_home_workspace(&state, &principal).await?;
    let fs = workspace_backend(&state, &workspace)?;
    let (notes, links) = scan_index(&fs).await?;
    let note_count = notes.len();
    let link_count = links.len();
    state
        .stores
        .knowledge
        .replace_workspace(workspace.id, notes, links)
        .await?;
    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "notes": note_count,
        "links": link_count,
        "indexed": true,
        "generated_at": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    })))
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use http_body_util::BodyExt;
    use roostbot_core::{Env, Settings};
    use roostbot_protocol::workspace::Workspace;
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;

    const USER: &str = "user-alice";

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-kb-{}", Uuid::now_v7())),
            market_base_url: None,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            market_disabled: false,
        }
    }

    async fn fixture(note: Option<(&str, &str)>) -> AppState {
        let state = AppState::builder(settings(), None).build();
        let principal = Principal::new(USER);
        let workspace: Workspace = ensure_home_workspace(&state, &principal)
            .await
            .expect("home 工作区");
        if let Some((path, content)) = note {
            let fs = workspace_backend(&state, &workspace).expect("工作区文件系统");
            fs.write_file(path, content, true).await.expect("写 note");
        }
        state
    }

    /// 取 home 工作区的宿主文件系统（测试里直接造磁盘中间态用）。
    async fn home_fs(state: &AppState) -> roostbot_tools::LocalFs {
        let principal = Principal::new(USER);
        let workspace = ensure_home_workspace(state, &principal)
            .await
            .expect("home 工作区");
        workspace_backend(state, &workspace).expect("工作区文件系统")
    }

    async fn get(app: axum::Router, uri: &str, token: Option<&str>) -> (StatusCode, Value) {
        let mut request = Request::builder().method(Method::GET).uri(uri);
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = app
            .oneshot(request.body(Body::empty()).expect("请求"))
            .await
            .expect("响应");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读体")
            .to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// 1) 详情：dsalpha 的 `path/title/text/tags/updated` 与 v1 的 `content` 同时给。
    #[tokio::test]
    async fn note_detail_returns_text_title_and_tags() {
        let state = fixture(Some((
            "knowledge/guide.md",
            "---\ntags: [估值, dcf]\n---\n# 估值指南\n正文\n",
        )))
        .await;
        let app = crate::router::router(state);
        let (status, body) = get(app, "/api/v1/knowledge/notes/guide.md", Some("alice")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["path"], json!("guide.md"));
        assert_eq!(body["title"], json!("估值指南"));
        assert_eq!(
            body["text"],
            json!("---\ntags: [估值, dcf]\n---\n# 估值指南\n正文\n")
        );
        assert_eq!(body["content"], body["text"]);
        assert_eq!(body["tags"], json!(["估值", "dcf"]));
        assert!(body["updated"].is_null(), "没有 mtime 来源就给 null");
    }

    /// 2) 不存在 → 404。
    #[tokio::test]
    async fn missing_note_is_404() {
        let state = fixture(None).await;
        let app = crate::router::router(state);
        let (status, _) = get(app, "/api/v1/knowledge/notes/nope.md", Some("alice")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// 3) 路径穿越 → 400（在碰文件系统之前拒绝）。
    #[tokio::test]
    async fn note_traversal_is_rejected_before_reading() {
        let state = fixture(Some(("knowledge/guide.md", "# 指南\n"))).await;
        let app = crate::router::router(state);
        let (status, _) = get(
            app,
            "/api/v1/knowledge/notes/..%2F..%2Fetc%2Fpasswd",
            Some("alice"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// 4) 绝对路径 → 400（不是相对知识库根的路径）。
    #[tokio::test]
    async fn note_absolute_path_is_rejected() {
        let state = fixture(Some(("knowledge/guide.md", "# 指南\n"))).await;
        let app = crate::router::router(state);
        let (status, _) = get(
            app,
            "/api/v1/knowledge/notes/%2Fetc%2Fpasswd",
            Some("alice"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// 5) 未授权 → 401。
    #[tokio::test]
    async fn note_requires_a_bearer() {
        let state = fixture(Some(("knowledge/guide.md", "# 指南\n"))).await;
        let app = crate::router::router(state);
        let (status, _) = get(app, "/api/v1/knowledge/notes/guide.md", None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    // ------------------------------------------------------------ P1：写 / 索引

    async fn send(
        app: axum::Router,
        method: Method,
        uri: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let bytes = body.map_or_else(Vec::new, |value| value.to_string().into_bytes());
        let response = app
            .oneshot(request.body(Body::from(bytes)).expect("请求"))
            .await
            .expect("响应");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读体")
            .to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    const ENTITY_NOTE: &str = "---\n\
title: 贵州茅台\n\
type: entity\n\
symbols: [600519.SH]\n\
sectors: [白酒]\n\
tags: [消费]\n\
---\n\
# 贵州茅台\n\
alpha 高端白酒龙头。\n";

    const LINKING_NOTE: &str = "---\n\
title: 白酒板块\n\
type: note\n\
---\n\
# 白酒板块\n\
参见 [[entities/a|茅台]]。alpha\n";

    async fn put(app: &axum::Router, path: &str, content: &str) -> (StatusCode, Value) {
        send(
            app.clone(),
            Method::PUT,
            &format!("/api/v1/knowledge/notes/{path}"),
            Some("alice"),
            Some(json!({ "content": content })),
        )
        .await
    }

    /// 6) frontmatter 准入：坏 YAML / 未知 type / entity 缺 symbols / sector 缺 sectors
    ///    都是 400 `frontmatter_invalid`；合法 entity 写文件并同步索引。
    #[tokio::test]
    async fn put_validates_frontmatter_and_indexes() {
        let state = fixture(None).await;
        let app = crate::router::router(state);

        for content in [
            "---\ntype: entity\n没有冒号\n---\n# 坏\n",
            "---\ntype: unknown\n---\n# 未知类型\n",
            "---\ntitle: 无代码\ntype: entity\n---\n# 无代码\n",
            "---\ntitle: 无板块\ntype: sector\n---\n# 无板块\n",
            "---\ntype: entity\nsymbols: [600519.SH]\nconfidence: certain\n---\n# 置信度\n",
        ] {
            let (status, body) = put(&app, "entities/bad.md", content).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["detail"]["code"], "frontmatter_invalid", "{body}");
        }

        let (status, body) = put(&app, "entities/a.md", ENTITY_NOTE).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["created"], true);
        assert_eq!(body["type"], "entity");
        assert_eq!(body["symbols"], json!(["600519.SH"]));
        assert_eq!(body["sectors"], json!(["白酒"]));
        assert_eq!(body["indexed"], true);

        // 覆盖写：created=false / overwritten=true，仍是 200。
        let (status, body) = put(&app, "entities/a.md", ENTITY_NOTE).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["created"], false);
        assert_eq!(body["overwritten"], true);

        // 文件是真相：写进去的内容原样可读。
        let (status, body) = send(
            app,
            Method::GET,
            "/api/v1/knowledge/notes/entities/a.md",
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["content"], ENTITY_NOTE);
    }

    /// 7) PUT 后索引立刻可用：backlinks 命中 wikilink 来源，graph 里有
    ///    note↔symbol / note↔sector 边。
    #[tokio::test]
    async fn index_syncs_on_put_and_feeds_backlinks_and_graph() {
        let state = fixture(None).await;
        let app = crate::router::router(state);
        let (status, body) = put(&app, "entities/a.md", ENTITY_NOTE).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = put(&app, "notes/b.md", LINKING_NOTE).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, body) = send(
            app.clone(),
            Method::GET,
            "/api/v1/knowledge/backlinks?path=entities/a.md",
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 1, "{body}");
        assert_eq!(body["items"][0]["path"], "notes/b.md");
        assert_eq!(body["items"][0]["kind"], "wikilink");
        assert_eq!(body["backlinks"], body["items"]);

        let (status, body) = send(
            app.clone(),
            Method::GET,
            "/api/v1/knowledge/backlinks?path=notes/b.md",
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 0, "没有入链: {body}");

        let (status, body) = send(
            app.clone(),
            Method::GET,
            "/api/v1/knowledge/graph?symbol=600519.SH",
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let nodes = body["nodes"].as_array().expect("nodes");
        assert!(
            nodes.iter().any(|node| node["id"] == "note:entities/a.md"),
            "{body}"
        );
        assert!(
            nodes.iter().any(|node| node["id"] == "symbol:600519.SH"),
            "{body}"
        );
        let edges = body["edges"].as_array().expect("edges");
        assert!(
            edges.iter().any(|edge| {
                edge["source"] == "note:entities/a.md"
                    && edge["target"] == "symbol:600519.SH"
                    && edge["kind"] == "symbol"
            }),
            "{body}"
        );
        assert!(
            edges.iter().any(|edge| {
                edge["source"] == "note:entities/a.md"
                    && edge["target"] == "sector:白酒"
                    && edge["kind"] == "sector"
            }),
            "{body}"
        );
        // depth=1 从命中 note 出发，wikilink 的来源也在邻域里。
        assert!(
            nodes.iter().any(|node| node["id"] == "note:notes/b.md"),
            "{body}"
        );
    }

    /// 8) 改名：写新文件、修所有 `[[...]]`、重建索引。
    #[tokio::test]
    async fn rename_rewrites_links_and_rebuilds_index() {
        let state = fixture(None).await;
        let app = crate::router::router(state);
        let (status, body) = put(&app, "entities/a.md", ENTITY_NOTE).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = put(&app, "notes/b.md", LINKING_NOTE).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, body) = send(
            app.clone(),
            Method::POST,
            "/api/v1/knowledge/notes/rename",
            Some("alice"),
            Some(json!({ "from": "entities/a.md", "to": "entities/c.md" })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["updated_links"], 1, "{body}");
        assert_eq!(body["indexed"], true);

        let (status, _) = send(
            app.clone(),
            Method::GET,
            "/api/v1/knowledge/notes/entities/a.md",
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, body) = send(
            app.clone(),
            Method::GET,
            "/api/v1/knowledge/notes/notes/b.md",
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body["content"]
                .as_str()
                .is_some_and(|content| content.contains("[[entities/c|茅台]]")),
            "改名后应修链: {body}"
        );

        let (status, body) = send(
            app,
            Method::GET,
            "/api/v1/knowledge/backlinks?path=entities/c.md",
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 1, "{body}");
        assert_eq!(body["items"][0]["path"], "notes/b.md");
    }

    /// 9) 删除文件 + 索引行；按 symbol 过滤的图不再返回它。
    #[tokio::test]
    async fn delete_removes_file_and_index_row() {
        let state = fixture(None).await;
        let app = crate::router::router(state);
        let (status, body) = put(&app, "entities/a.md", ENTITY_NOTE).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, body) = send(
            app.clone(),
            Method::DELETE,
            "/api/v1/knowledge/notes/entities/a.md",
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["deleted"], true);
        assert_eq!(body["indexed"], true);

        let (status, _) = send(
            app.clone(),
            Method::GET,
            "/api/v1/knowledge/notes/entities/a.md",
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, body) = send(
            app,
            Method::GET,
            "/api/v1/knowledge/graph?symbol=600519.SH",
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["nodes"], json!([]), "{body}");
    }

    /// 10) 索引可重建：文件接口直接写入（绕过 PUT）时，graph 的懒对账会按文件补索引；
    ///     显式 reconcile 也返回一致的计数。
    #[tokio::test]
    async fn index_rebuilds_from_files_on_demand_and_explicitly() {
        let state = fixture(Some(("knowledge/entities/d.md", ENTITY_NOTE))).await;
        let app = crate::router::router(state);

        let (status, body) = send(
            app.clone(),
            Method::GET,
            "/api/v1/knowledge/graph?symbol=600519.SH",
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body["nodes"]
                .as_array()
                .is_some_and(|nodes| nodes.iter().any(|node| node["id"] == "note:entities/d.md")),
            "索引为空时应先按文件重建: {body}"
        );

        let (status, body) = send(
            app,
            Method::POST,
            "/api/v1/knowledge/reconcile",
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["notes"], 1, "{body}");
        assert_eq!(body["links"], 2, "symbol + sector 两条边: {body}");
        assert_eq!(body["indexed"], true);
    }

    /// 11) search 的 symbol / sector 过滤与关键词是 AND 关系；响应回显 filters。
    #[tokio::test]
    async fn search_filters_by_symbol_and_sector() {
        let state = fixture(None).await;
        let app = crate::router::router(state);
        let (status, body) = put(&app, "entities/a.md", ENTITY_NOTE).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = put(
            &app,
            "notes/plain.md",
            "---\ntitle: 普通\n---\n# 普通\nalpha\n",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, body) = send(
            app.clone(),
            Method::GET,
            "/api/v1/knowledge/search?q=alpha&symbol=600519.SH",
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 1, "{body}");
        assert_eq!(body["items"][0]["path"], "entities/a.md");
        assert_eq!(body["items"][0]["symbols"], json!(["600519.SH"]));
        assert_eq!(body["filters"]["symbol"], "600519.SH");

        let (status, body) = send(
            app.clone(),
            Method::GET,
            "/api/v1/knowledge/search?q=alpha&sector=银行",
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 0, "sector 不匹配: {body}");

        let (status, body) = send(
            app,
            Method::GET,
            "/api/v1/knowledge/search?q=alpha&sector=%E7%99%BD%E9%85%92",
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["total"], 1, "{body}");
        assert_eq!(body["items"][0]["path"], "entities/a.md");
    }

    /// 12) 写回路径必须整份读取：超过 1 MiB 的源笔记在**写入之前**失败，
    ///     不会被截断成 256 KiB 再搬到新路径。
    #[tokio::test]
    async fn rename_rejects_oversized_source_before_writing() {
        let state = fixture(Some(("knowledge/notes/b.md", LINKING_NOTE))).await;
        let fs = home_fs(&state).await;
        let big = format!(
            "# 大笔记\n{}",
            "x".repeat(roostbot_tools::fs::MAX_WRITE_BYTES + 16)
        );
        std::fs::write(fs.root().join("knowledge/big.md"), &big).expect("写超限笔记");

        let app = crate::router::router(state);
        let (status, body) = send(
            app.clone(),
            Method::POST,
            "/api/v1/knowledge/notes/rename",
            Some("alice"),
            Some(json!({ "from": "big.md", "to": "moved.md" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            std::fs::read_to_string(fs.root().join("knowledge/big.md"))
                .expect("源笔记仍在")
                .len(),
            big.len(),
            "源笔记必须原样保留"
        );
        assert!(
            !fs.root().join("knowledge/moved.md").exists(),
            "读取失败时不能留下目标文件"
        );

        let (status, body) = send(
            app,
            Method::GET,
            "/api/v1/knowledge/notes/notes/b.md",
            Some("alice"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["content"], LINKING_NOTE, "引用方不能被部分改写");
    }

    /// 13) 文件阶段失败（删源文件失败）时回滚目标与已改写的引用，
    ///     同一个请求可以安全重试。
    #[cfg(unix)]
    #[tokio::test]
    async fn rename_rolls_back_partial_write_and_can_retry() {
        use std::os::unix::fs::PermissionsExt;

        let state = fixture(None).await;
        let fs = home_fs(&state).await;
        let root = fs.root().to_path_buf();
        let source_dir = root.join("knowledge/from");
        std::fs::create_dir_all(&source_dir).expect("建源目录");
        std::fs::create_dir_all(root.join("knowledge/notes")).expect("建引用方目录");
        std::fs::write(source_dir.join("a.md"), "# 甲\n正文\n").expect("写源笔记");
        std::fs::write(root.join("knowledge/notes/b.md"), "见 [[from/a]]。\n").expect("写引用方");
        std::fs::write(root.join("knowledge/notes/c.md"), "也见 [[from/a]]。\n").expect("写引用方");

        // 源目录不可写：目标文件与引用都能写成功，只有删源文件失败，
        // 正好构造「目标已写、部分引用已改写」的多文件中间态。
        std::fs::set_permissions(&source_dir, std::fs::Permissions::from_mode(0o500))
            .expect("收紧源目录");

        let app = crate::router::router(state);
        let rename = || {
            send(
                app.clone(),
                Method::POST,
                "/api/v1/knowledge/notes/rename",
                Some("alice"),
                Some(json!({ "from": "from/a.md", "to": "to/a.md" })),
            )
        };
        let (status, body) = rename().await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        // 磁盘回到请求前的状态：源还在、目标不存在、引用方正文未变。
        assert_eq!(
            std::fs::read_to_string(source_dir.join("a.md")).expect("源仍在"),
            "# 甲\n正文\n"
        );
        assert!(
            !root.join("knowledge/to/a.md").exists(),
            "回滚后不能留下目标文件"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("knowledge/notes/b.md")).expect("引用方 b"),
            "见 [[from/a]]。\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("knowledge/notes/c.md")).expect("引用方 c"),
            "也见 [[from/a]]。\n"
        );

        // 恢复权限后重试同一个请求：成功改名、修链、重建索引。
        std::fs::set_permissions(&source_dir, std::fs::Permissions::from_mode(0o700))
            .expect("恢复源目录");
        let (status, body) = rename().await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["updated_links"], 2, "{body}");
        assert_eq!(body["indexed"], true);
        assert!(!source_dir.join("a.md").exists(), "源文件应已删除");
        assert_eq!(
            std::fs::read_to_string(root.join("knowledge/to/a.md")).expect("目标文件"),
            "# 甲\n正文\n"
        );
        for path in ["knowledge/notes/b.md", "knowledge/notes/c.md"] {
            let content = std::fs::read_to_string(root.join(path)).expect("引用方");
            assert!(
                content.contains("[[to/a]]"),
                "{path} 的引用应被改写: {content}"
            );
        }
    }

    /// 读回 tar 里每个 entry 的路径，用来断言编码结果。
    fn archive_names(archive: &[u8]) -> Vec<String> {
        let mut reader = tar::Archive::new(archive);
        reader
            .entries()
            .expect("读 tar")
            .map(|entry| {
                entry
                    .expect("读 tar entry")
                    .path()
                    .expect("tar 路径")
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    /// 两个只有末尾不同的超长文件名（100 个 `a` + `-1.md` / `-2.md`）不能被
    /// 折叠成同一条路径：原来的手写 ustar 写法会截断到 100 字节导致同名碰撞。
    #[test]
    fn tar_archive_preserves_long_paths_without_collision() {
        let prefix = "a".repeat(100);
        let first = format!("knowledge/{prefix}-1.md");
        let second = format!("knowledge/{prefix}-2.md");
        let mut archive = tar::Builder::new(Vec::new());
        append_tar_entry(&mut archive, &first, b"first", 1).expect("写第一个 entry");
        append_tar_entry(&mut archive, &second, b"second", 1).expect("写第二个 entry");
        let archive = archive.into_inner().expect("收尾");
        assert_eq!(
            archive_names(&archive),
            vec![first, second],
            "超长文件名必须完整保留且互不覆盖"
        );
    }

    /// 短路径沿用原路径导出，不受长路径扩展影响。
    #[test]
    fn tar_archive_keeps_short_paths_as_is() {
        let mut archive = tar::Builder::new(Vec::new());
        append_tar_entry(&mut archive, "knowledge/entities/a.md", b"short", 1).expect("写 entry");
        let archive = archive.into_inner().expect("收尾");
        assert_eq!(
            archive_names(&archive),
            vec!["knowledge/entities/a.md".to_owned()]
        );
    }
}
