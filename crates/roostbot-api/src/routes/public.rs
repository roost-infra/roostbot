//! 匿名公开面（批次 9a）：分享链接的**只读**入口。
//!
//! 三条硬约束（见 `docs/contracts/integrations.md`）：
//! 1. **匿名可读、写操作永不开放**：这里只有 `GET` 与一个只读的 `POST …/files/resolve`
//!    （解析路径，不改任何状态）；没有任何写路由，所以带上 PUT/DELETE 只会拿到 405；
//! 2. **不泄露内部 id**：响应只暴露分享码与内容，`workspace_id` / `thread_id` /
//!    `created_by` / 各类 UUID 一律不出现（回合用 `index`、文件用相对路径定位）；
//! 3. **撤销立即生效**：每个请求都读 `share_links.revoked_at`（见
//!    [`active_link`]），不缓存；响应统一带 `Cache-Control: no-store`
//!    （由 [`crate::ratelimit::guard`] 统一加，避免中间层缓存旧内容）。
//!
//! 限流与 `no-store` 都在 [`crate::ratelimit::guard`] 里做：只按路径前缀
//! `/api/v1/public/` 判定，新加公开接口不需要再记一遍。

use std::convert::Infallible;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::Method;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use roostbot_core::{ThreadId, WorkspaceId};
use roostbot_protocol::item::{Item, ItemKind};
use roostbot_store::{ShareLink, StoreError, StoredThread};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::artifacts::is_share_code;
use crate::artifacts::source::ArtifactSourceError;
use crate::error::ApiError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/public/shared/{share_token}", || {
        get(shared)
    }),
    route(
        Method::GET,
        "/api/v1/public/shared/{share_token}/files",
        || get(list_files),
    ),
    route(
        Method::GET,
        "/api/v1/public/shared/{share_token}/files/download",
        || get(download_file),
    ),
    route(
        Method::GET,
        "/api/v1/public/shared/{share_token}/files/read",
        || get(read_file),
    ),
    route(
        Method::POST,
        "/api/v1/public/shared/{share_token}/files/resolve",
        || post(resolve_file),
    ),
    // 契约里是 `{path:path}`；axum 0.8 的通配是 `{*path}`（多级路径，如
    // `charts/x.png` 的相对子资源要靠它）。`route` 表允许 `{*path}` 形态
    // （见 `contract::tests::every_path_is_absolute`），dump 成 `{}` 后与契约一致。
    route(
        Method::GET,
        "/api/v1/public/shared/{share_token}/files/serve/{*path}",
        || get(serve_file),
    ),
    route(
        Method::GET,
        "/api/v1/public/shared/{share_token}/replay",
        || get(replay),
    ),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 文件列表单页上限（分享页是只读浏览，不做无限翻页）。
const MAX_FILES: usize = 500;

/// 解析分享码 → 仍然有效的链接。**每次请求都读库**，所以撤销立即 404。
async fn active_link(state: &AppState, token: &str) -> Result<ShareLink, ApiError> {
    if !is_share_code(token) {
        return Err(not_found());
    }
    let Some(link) = state.stores.share_links.get(token).await? else {
        return Err(not_found());
    };
    if !link.is_active() {
        return Err(not_found());
    }
    // 权限校验不依赖数据库的 check 约束：这里显式要求 `read`，将来若出现
    // 其它权限位，写权限绝不会因为漏判而被匿名面接受。
    if !link
        .permissions()
        .contains(&roostbot_store::SHARE_PERMISSION_READ)
    {
        return Err(not_found());
    }
    Ok(link)
}

/// 不区分"不存在 / 已撤销 / 格式错"：匿名面不提供存在性探针。
fn not_found() -> ApiError {
    ApiError::NotFound("分享链接不存在或已撤销".to_owned())
}

fn source_error(err: ArtifactSourceError) -> ApiError {
    match err {
        ArtifactSourceError::InvalidPath(_) => ApiError::BadRequest("路径非法".to_owned()),
        ArtifactSourceError::NotFound(_) => ApiError::NotFound("文件不存在".to_owned()),
        ArtifactSourceError::IsDirectory(_) => ApiError::BadRequest("路径是目录".to_owned()),
        ArtifactSourceError::Io(message) => {
            tracing::error!(%message, "匿名读取工作区文件失败");
            ApiError::Internal("读取工作区失败".to_owned())
        }
    }
}

async fn shared_thread(
    state: &AppState,
    link: &ShareLink,
) -> Result<Option<StoredThread>, ApiError> {
    let Some(thread_id) = link.thread_id else {
        return Ok(None);
    };
    match state
        .stores
        .thread
        .load(ThreadId::from_uuid(thread_id))
        .await
    {
        Ok(stored) => Ok(Some(stored)),
        // 线程被删了但链接还在（理论上外键会级联删链接）：按"没有内容"处理。
        Err(StoreError::NotFound(_)) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

/// item → 匿名形状：**丢掉所有 id**，只留 type / status / 内容。
///
/// 审批请求不展示：它带工作区路径与待决动作，属于会话内部状态。
fn anonymous_item(item: &Item) -> Option<Value> {
    let value = match &item.kind {
        ItemKind::UserMessage { text, .. } => json!({ "type": "user_message", "text": text }),
        ItemKind::AgentMessage { text } => json!({ "type": "agent_message", "text": text }),
        ItemKind::Reasoning { text } => json!({ "type": "reasoning", "text": text }),
        ItemKind::ToolCall { name, args, .. } => {
            json!({ "type": "tool_call", "name": name, "args": args })
        }
        ItemKind::ToolResult { ok, preview, .. } => {
            json!({ "type": "tool_result", "ok": ok, "preview": preview })
        }
        ItemKind::Plan { steps } => json!({ "type": "plan", "steps": steps }),
        ItemKind::Error { message } => json!({ "type": "error", "message": message }),
        ItemKind::CommandOutput {
            status,
            exit_code,
            stdout_tail,
            still_running,
            ..
        } => json!({
            "type": "command_output",
            "status": status,
            "exit_code": exit_code,
            "stdout_tail": stdout_tail,
            "still_running": still_running,
        }),
        // 以下都是"内部事实"，匿名面不展示（返回 `None` 而不是空对象）：
        // - 审批请求：带 payload 与工具参数；
        // - 子代理完成通知：带线程 id 与协作细节；
        // - 摘要 / 压缩账本 / series 边界：属于上下文管理，不是用户可见的对话内容；
        // - 会话级 system（T8b）：技能清单等平台提示，匿名分享面同样不展示。
        ItemKind::ApprovalRequest { .. }
        | ItemKind::SystemMessage { .. }
        | ItemKind::SubAgentResult { .. }
        | ItemKind::Summary { .. }
        | ItemKind::Compaction { .. }
        | ItemKind::SeriesMarker { .. }
        | ItemKind::Artifact { .. }
        // provider 不透明内容（thinking 签名）不能出现在匿名分享面。
        | ItemKind::ProviderOpaque { .. } => return None,
    };
    let status = serde_json::to_value(item.status).unwrap_or(Value::Null);
    let mut value = value;
    value["status"] = status;
    Some(value)
}

/// 按 turn 分组（顺序保持 items 的读取顺序），回合用 `index` 定位而不是 id。
fn anonymous_turns(items: &[Item]) -> Vec<Value> {
    let mut turns: Vec<(uuid::Uuid, Vec<Value>)> = Vec::new();
    for item in items {
        let Some(anonymous) = anonymous_item(item) else {
            continue;
        };
        let key = item.turn_id.as_uuid();
        match turns.iter_mut().find(|(turn_id, _)| *turn_id == key) {
            Some((_, grouped)) => grouped.push(anonymous),
            None => turns.push((key, vec![anonymous])),
        }
    }
    turns
        .into_iter()
        .enumerate()
        .map(|(index, (_, items))| {
            let running = items.iter().any(|item| item["status"] == json!("started"));
            json!({
                "index": index + 1,
                "status": if running { "running" } else { "completed" },
                "items": items,
            })
        })
        .collect()
}

// ---------------------------------------------------------------- 分享内容

/// `GET /api/v1/public/shared/{share_token}`
pub async fn shared(
    State(state): State<AppState>,
    AxumPath(token): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let link = active_link(&state, &token).await?;
    let workspace_name = match state
        .stores
        .workspace
        .get(WorkspaceId::from_uuid(link.workspace_id))
        .await?
    {
        Some(workspace) => Value::String(workspace.name),
        None => Value::Null,
    };

    let stored = shared_thread(&state, &link).await?;
    let thread = stored.as_ref().and_then(|stored| {
        let thread = stored.thread.as_ref()?;
        Some(json!({
            "title": thread.title,
            "model": thread.settings.model,
            "updated_at": thread.updated_at,
            "turns": anonymous_turns(&stored.items),
        }))
    });
    let title = link.title.clone().or_else(|| {
        thread
            .as_ref()
            .and_then(|thread| thread["title"].as_str().map(ToOwned::to_owned))
    });

    Ok(Json(json!({
        "share_code": link.code,
        "title": title,
        "workspace": { "name": workspace_name },
        "permissions": link.permissions(),
        "shared_at": link.shared_at,
        "thread": thread,
    })))
}

// ---------------------------------------------------------------- 文件

#[derive(Debug, Default, Deserialize)]
pub struct FilesQuery {
    /// 相对工作区根的目录，省略 = 根目录。
    #[serde(default)]
    pub dir: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct FileQuery {
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ResolveBody {
    #[serde(default)]
    pub path: Option<String>,
}

fn require_path(raw: Option<String>) -> Result<String, ApiError> {
    let path = raw.unwrap_or_default();
    let path = path.trim();
    if path.is_empty() {
        return Err(ApiError::BadRequest("缺少 path".to_owned()));
    }
    Ok(path.to_owned())
}

/// 工作区根的相对路径：`dir` 为空时就是文件自身的相对路径。
fn join_dir(dir: &str, rel: &str) -> String {
    if dir.is_empty() {
        rel.to_owned()
    } else {
        format!("{}/{}", dir.trim_end_matches('/'), rel)
    }
}

/// `GET …/files` —— 列出分享工作区里的文件（相对工作区根）。
pub async fn list_files(
    State(state): State<AppState>,
    AxumPath(token): AxumPath<String>,
    Query(query): Query<FilesQuery>,
) -> Result<Json<Value>, ApiError> {
    let link = active_link(&state, &token).await?;
    let dir = query.dir.unwrap_or_default();
    let dir = dir.trim().trim_end_matches('/').to_owned();

    let entries = match state.artifact_source.list(link.workspace_id, &dir).await {
        Ok(entries) => entries,
        // 空工作区 / 根目录还没建：空列表比 404 更符合"分享页什么都不显示"。
        Err(ArtifactSourceError::NotFound(_)) if dir.is_empty() => Vec::new(),
        Err(err) => return Err(source_error(err)),
    };
    let files: Vec<Value> = entries
        .iter()
        .take(MAX_FILES)
        .map(|rel| json!({ "path": join_dir(&dir, rel), "kind": "file" }))
        .collect();
    Ok(Json(json!({
        "share_code": link.code,
        "dir": dir,
        "files": files,
        "next_cursor": Value::Null,
    })))
}

/// `GET …/files/read?path=` —— 读文本文件（非 UTF-8 一律 400，不做二进制透传）。
pub async fn read_file(
    State(state): State<AppState>,
    AxumPath(token): AxumPath<String>,
    Query(query): Query<FileQuery>,
) -> Result<Json<Value>, ApiError> {
    let link = active_link(&state, &token).await?;
    let path = require_path(query.path)?;
    let bytes = state
        .artifact_source
        .read(link.workspace_id, &path)
        .await
        .map_err(source_error)?;
    let size = bytes.len();
    let content = String::from_utf8(bytes)
        .map_err(|_| ApiError::BadRequest("文件不是 UTF-8 文本".to_owned()))?;
    Ok(Json(json!({
        "share_code": link.code,
        "path": path,
        "encoding": "utf-8",
        "size": size,
        "content": content,
    })))
}

/// `GET …/files/download?path=` —— 以附件下载（内容不变，不做文本校验）。
pub async fn download_file(
    State(state): State<AppState>,
    AxumPath(token): AxumPath<String>,
    Query(query): Query<FileQuery>,
) -> Result<Response, ApiError> {
    let link = active_link(&state, &token).await?;
    let path = require_path(query.path)?;
    let bytes = state
        .artifact_source
        .read(link.workspace_id, &path)
        .await
        .map_err(source_error)?;
    let filename = path.rsplit('/').next().unwrap_or("download");
    let disposition = format!("attachment; filename=\"{}\"", header_safe(filename));
    let disposition = HeaderValue::from_str(&disposition)
        .map_err(|_| ApiError::Internal("Content-Disposition 头非法".to_owned()))?;
    Ok((
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            ),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        bytes,
    )
        .into_response())
}

/// 公开面的路径越界判定：`..` / 绝对路径 / NUL 一律当作"不存在"。
///
/// `ArtifactSource` 自己也会拒绝这些形态，但匿名面要在**碰文件系统之前**
/// 就统一回 404：这是 dsalpha 的做法（`_has_traversal`），也避免 400 与 404
/// 的差别成为"这条路径是否真实存在"的探针。
fn has_traversal(path: &str) -> bool {
    path.starts_with('/')
        || path.starts_with('\\')
        || path.contains('\0')
        || path.split(['/', '\\']).any(|component| component == "..")
}

/// `GET …/files/serve/{path}` —— 内联直链（按扩展名给 content-type）。
///
/// `path` 支持多级（`charts/x.png`）：文档里的相对子资源按同一 token 前缀解析。
/// 读之前先拒 `..` / 绝对路径；任何"读不到"都回 404，不区分越界、不存在与
/// 权限（匿名面不提供存在性探针）。
pub async fn serve_file(
    State(state): State<AppState>,
    AxumPath((token, path)): AxumPath<(String, String)>,
) -> Result<Response, ApiError> {
    if has_traversal(&path) {
        return Err(not_found());
    }
    let link = active_link(&state, &token).await?;
    let path = require_path(Some(path))?;
    let bytes = state
        .artifact_source
        .read(link.workspace_id, &path)
        .await
        .map_err(|err| match err {
            // 越界探测统一 404（不比 `source_error` 的 400 多泄露一个比特）。
            ArtifactSourceError::InvalidPath(_) | ArtifactSourceError::NotFound(_) => not_found(),
            other => source_error(other),
        })?;
    let content_type = HeaderValue::from_static(content_type_for(
        path.rsplit('.').next().unwrap_or_default(),
    ));
    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, content_type)],
        bytes,
    )
        .into_response())
}

/// `POST …/files/resolve` —— 解析路径（只读：回答"是文件还是目录、多大"）。
pub async fn resolve_file(
    State(state): State<AppState>,
    AxumPath(token): AxumPath<String>,
    Json(body): Json<ResolveBody>,
) -> Result<Json<Value>, ApiError> {
    let link = active_link(&state, &token).await?;
    let path = require_path(body.path)?;
    match state.artifact_source.read(link.workspace_id, &path).await {
        Ok(bytes) => Ok(Json(json!({
            "share_code": link.code,
            "path": path,
            "kind": "file",
            "size": bytes.len(),
        }))),
        Err(ArtifactSourceError::IsDirectory(_)) => {
            let entries = state
                .artifact_source
                .list(link.workspace_id, &path)
                .await
                .map_err(source_error)?;
            Ok(Json(json!({
                "share_code": link.code,
                "path": path,
                "kind": "directory",
                "entries": entries.len(),
            })))
        }
        Err(err) => Err(source_error(err)),
    }
}

fn header_safe(raw: &str) -> String {
    raw.chars()
        .filter(|ch| !matches!(ch, '"' | '\\') && !ch.is_control())
        .collect()
}

fn content_type_for(extension: &str) -> &'static str {
    match extension.to_ascii_lowercase().as_str() {
        "md" | "markdown" => "text/markdown; charset=utf-8",
        "txt" | "log" => "text/plain; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

// ---------------------------------------------------------------- 回放

/// `GET …/replay` —— 把分享的回合按顺序回放成 SSE，然后主动收尾。
///
/// 不是实时订阅：分享页只读历史，没有"新帧"可等。帧带 `id`（契约要求），
/// 形状与公开分享体一致（`item_completed` 的 data 是匿名 item）。
pub async fn replay(
    State(state): State<AppState>,
    AxumPath(token): AxumPath<String>,
) -> Result<Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    let link = active_link(&state, &token).await?;
    let stored = shared_thread(&state, &link).await?;
    let items: Vec<Item> = stored.map(|stored| stored.items).unwrap_or_default();
    let frames = anonymous_turns(&items);
    let share_code = link.code;

    let stream = async_stream::stream! {
        let total: usize = frames.iter().map(|turn| {
            turn["items"].as_array().map_or(0, Vec::len)
        }).sum();
        yield Ok::<_, Infallible>(
            SseEvent::default()
                .id("replay:started")
                .event("replay_started")
                .data(json!({ "share_code": share_code, "count": total }).to_string()),
        );
        let mut index = 0_usize;
        for turn in &frames {
            for item in turn["items"].as_array().into_iter().flatten() {
                index += 1;
                yield Ok::<_, Infallible>(
                    SseEvent::default()
                        .id(format!("replay:{index}"))
                        .event("item_completed")
                        .data(json!({
                            "share_code": share_code,
                            "index": index,
                            "turn_index": turn["index"],
                            "item": item,
                        }).to_string()),
                );
            }
        }
        yield Ok::<_, Infallible>(
            SseEvent::default()
                .id("replay:completed")
                .event("replay_completed")
                .data(json!({ "share_code": share_code, "count": index }).to_string()),
        );
    };

    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use http_body_util::BodyExt;
    use roostbot_core::{Env, Settings};
    use roostbot_store::{NewShareLink, ShareLinkPatch};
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
            data_dir: std::env::temp_dir().join(format!("roostbot-pub-{}", Uuid::now_v7())),
            market_base_url: None,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            market_disabled: false,
        }
    }

    /// 一个带 `charts/x.png` 的工作区 + 一条有效分享链接。
    async fn fixture() -> (AppState, Uuid, String) {
        let source = Arc::new(crate::artifacts::source::FakeSource::new());
        let workspace = Uuid::now_v7();
        source.insert(workspace, "charts/x.png", b"PNG".to_vec());
        source.insert(workspace, "README.md", b"# readme".to_vec());
        let state = AppState::builder(settings(), None)
            .with_artifact_source(source)
            .build();
        let code = crate::artifacts::generate_share_code();
        state
            .stores
            .share_links
            .create(NewShareLink {
                code: code.clone(),
                workspace_id: workspace,
                thread_id: None,
                created_by: USER.to_owned(),
                title: None,
            })
            .await
            .expect("建分享链接");
        (state, workspace, code)
    }

    async fn get(app: axum::Router, uri: &str) -> (StatusCode, Vec<u8>, Option<String>) {
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(uri)
                    .body(Body::empty())
                    .expect("请求"),
            )
            .await
            .expect("响应");
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读体")
            .to_bytes()
            .to_vec();
        (status, bytes, content_type)
    }

    /// 1) 有效 token + 多级路径：200，按扩展名给 content-type。
    #[tokio::test]
    async fn serve_reads_a_multi_segment_path() {
        let (state, _workspace, code) = fixture().await;
        let app = crate::router::router(state);
        let (status, body, content_type) = get(
            app,
            &format!("/api/v1/public/shared/{code}/files/serve/charts/x.png"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"PNG");
        assert_eq!(content_type.as_deref(), Some("image/png"));
    }

    /// 2) 不存在 → 404（不区分"没有"与"越界"）。
    #[tokio::test]
    async fn serve_missing_file_is_404() {
        let (state, _workspace, code) = fixture().await;
        let app = crate::router::router(state);
        let (status, _, _) = get(
            app,
            &format!("/api/v1/public/shared/{code}/files/serve/nope.txt"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// 3) 路径穿越 → 404（不是 400：匿名面不给存在性探针）。
    #[tokio::test]
    async fn serve_traversal_is_404() {
        let (state, _workspace, code) = fixture().await;
        let app = crate::router::router(state);
        let (status, _, _) = get(
            app,
            &format!("/api/v1/public/shared/{code}/files/serve/..%2Fsecret.txt"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// 4) 已撤销的 token → 404（撤销立即生效，每次都读库）。
    #[tokio::test]
    async fn serve_revoked_link_is_404() {
        let (state, _workspace, code) = fixture().await;
        state
            .stores
            .share_links
            .update(
                &code,
                ShareLinkPatch {
                    revoked: Some(true),
                    ..ShareLinkPatch::default()
                },
            )
            .await
            .expect("撤销");
        let app = crate::router::router(state);
        let (status, _, _) = get(
            app,
            &format!("/api/v1/public/shared/{code}/files/serve/README.md"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// 5) 分享码格式不对 → 404（不查库，不能当存在性探针）。
    #[tokio::test]
    async fn serve_unknown_token_is_404() {
        let (state, _workspace, _code) = fixture().await;
        let app = crate::router::router(state);
        let (status, _, _) = get(app, "/api/v1/public/shared/AAAAAAAA/files/serve/README.md").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
