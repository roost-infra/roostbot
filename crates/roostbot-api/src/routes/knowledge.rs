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
    route(Method::GET, "/api/v1/knowledge/search", || get(search)),
    route(Method::GET, "/api/v1/knowledge/related", || get(related)),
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
fn is_markdown(path: &str) -> bool {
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
fn note_title(content: &str, rel: &str) -> String {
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
        .filter(|entry| is_markdown(&entry.path))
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
        let principal = Principal {
            user_id: USER.to_owned(),
        };
        let workspace: Workspace = ensure_home_workspace(&state, &principal)
            .await
            .expect("home 工作区");
        if let Some((path, content)) = note {
            let fs = workspace_backend(&state, &workspace).expect("工作区文件系统");
            fs.write_file(path, content, true).await.expect("写 note");
        }
        state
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
}
