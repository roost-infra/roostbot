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
    let notes = entries.clone();
    Ok(Json(json!({
        "root": KNOWLEDGE_DIR,
        "path": rel,
        "entries": entries,
        // 前端（`Dashboard/widgets/definitions/KnowledgeWidget.tsx`）读 `data.notes`；
        // `entries` 是既有键，保留给旧客户端。两个键同值。
        "notes": notes,
        "truncated": listing.truncated,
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
