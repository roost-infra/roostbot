//! Git review HTTP 面（ADR 0018）。所有路径挂在 workspace 下，workspace 是授权边界。
use std::path::{Path as StdPath, PathBuf};

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::Method;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use roostbot_core::{ThreadId, WorkspaceId};
use roostbot_protocol::Workspace;
use roostbot_store::{
    CodeReview, CodeReviewComment, CodeReviewCommentMessage, CommentSide, NewCodeReview,
    NewCodeReviewComment, ReviewStatus,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::git::{DiffFile, GitRepo, checked_repo, resolve_repo, truncate};
use crate::routes::workspaces::workspace_for;
use crate::routes::{Module, Route, route};
use crate::state::AppState;
use crate::turn::{StartTurn, start_turn};

pub const ROUTES: &[Route] = &[
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/code-reviews",
        || post(create_review),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/code-reviews",
        || get(list_reviews),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/code-reviews/{review_id}",
        || get(get_review),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/code-reviews/{review_id}/diff",
        || get(get_diff),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/code-reviews/{review_id}/comments",
        || get(list_comments),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/code-reviews/{review_id}/comments",
        || post(create_comment),
    ),
    route(
        Method::PATCH,
        "/api/v1/workspaces/{workspace_id}/code-reviews/{review_id}/comments/{comment_id}",
        || patch(update_comment),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/code-reviews/{review_id}/comments/{comment_id}/messages",
        || post(add_message),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/code-reviews/{review_id}/comments/{comment_id}/read",
        || post(mark_read),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/code-reviews/{review_id}/send",
        || post(send_review),
    ),
];

#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

fn uuid(raw: &str, field: &str) -> Result<Uuid, ApiError> {
    raw.parse()
        .map_err(|_| ApiError::BadRequest(format!("{field} 不是合法 UUID")))
}
fn thread(raw: &str) -> Result<ThreadId, ApiError> {
    raw.parse()
        .map_err(|_| ApiError::BadRequest("thread_id 不是合法 UUID".to_owned()))
}
async fn workspace(
    state: &AppState,
    principal: &Principal,
    raw: &str,
) -> Result<(Workspace, PathBuf), ApiError> {
    let ws = workspace_for(state, principal, raw).await?;
    Ok((ws.clone(), PathBuf::from(&ws.root_path)))
}
async fn load(
    state: &AppState,
    principal: &Principal,
    ws: WorkspaceId,
    id: Uuid,
) -> Result<CodeReview, ApiError> {
    state
        .stores
        .review
        .get(id, ws)
        .await?
        .filter(|r| r.created_by == principal.user_id)
        .ok_or_else(|| ApiError::NotFound("review 不存在".to_owned()))
}
#[derive(Debug, Deserialize)]
pub struct CreateBody {
    pub thread_id: String,
    #[serde(default)]
    pub bot_id: Option<String>,
    pub base_ref: String,
    #[serde(default)]
    pub head_sha: Option<String>,
    /// 必填：workspace 内 git 仓库的相对路径（根仓库显式传 `.`）。
    #[serde(default)]
    pub repo_path: Option<String>,
}
#[derive(Debug, Deserialize, Default)]
pub struct ListQuery {
    #[serde(default)]
    pub thread_id: Option<String>,
}
#[derive(Debug, Deserialize, Default)]
pub struct DiffQuery {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub unified: Option<u32>,
}
#[derive(Debug, Deserialize)]
pub struct CommentBody {
    pub path: String,
    #[serde(default)]
    pub side: Option<String>,
    #[serde(default)]
    pub line: Option<i32>,
    #[serde(default)]
    pub blob_sha: Option<String>,
    pub body: String,
}
#[derive(Debug, Deserialize)]
pub struct UpdateBody {
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub resolved: Option<bool>,
}
#[derive(Debug, Deserialize)]
pub struct MessageBody {
    pub body: String,
}

#[derive(Debug, Serialize)]
pub struct ReviewView {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub thread_id: Uuid,
    pub bot_id: Option<Uuid>,
    pub repo_path: String,
    pub base_ref: String,
    pub base_sha: String,
    pub head_sha: String,
    pub status: String,
    pub created_by: String,
    pub created_at: String,
    pub sent_at: Option<String>,
    pub closed_at: Option<String>,
    pub comment_count: u32,
    pub unread: u32,
}
fn view(r: &CodeReview, comments: u32, unread: u32) -> ReviewView {
    ReviewView {
        id: r.id,
        workspace_id: r.workspace_id.as_uuid(),
        thread_id: r.thread_id.as_uuid(),
        bot_id: r.bot_id,
        repo_path: r.repo_path.clone(),
        base_ref: r.base_ref.clone(),
        base_sha: r.base_sha.clone(),
        head_sha: r.head_sha.clone(),
        status: r.status.as_str().to_owned(),
        created_by: r.created_by.clone(),
        created_at: r.created_at.clone(),
        sent_at: r.sent_at.clone(),
        closed_at: r.closed_at.clone(),
        comment_count: comments,
        unread,
    }
}
#[derive(Debug, Serialize)]
pub struct DiffView {
    pub review_id: Uuid,
    pub base_sha: String,
    pub head_sha: String,
    pub files: Vec<DiffFile>,
    pub truncated: bool,
}
#[derive(Debug, Serialize)]
pub struct MessageView {
    pub id: Uuid,
    pub seq: i32,
    pub author: String,
    pub body: String,
    pub created_at: String,
}
#[derive(Debug, Serialize)]
pub struct CommentView {
    pub id: Uuid,
    pub review_id: Uuid,
    pub path: String,
    pub side: Option<String>,
    pub line: Option<i32>,
    pub blob_sha: Option<String>,
    pub body: String,
    pub author: String,
    pub resolved_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub unread: bool,
    pub messages: Vec<MessageView>,
}
fn comment_view(
    c: &CodeReviewComment,
    messages: &[CodeReviewCommentMessage],
    unread: bool,
) -> CommentView {
    CommentView {
        id: c.id,
        review_id: c.review_id,
        path: c.path.clone(),
        side: c.side.map(|s| s.as_str().to_owned()),
        line: c.line,
        blob_sha: c.blob_sha.clone(),
        body: c.body.clone(),
        author: c.author.clone(),
        resolved_at: c.resolved_at.clone(),
        created_at: c.created_at.clone(),
        updated_at: c.updated_at.clone(),
        unread,
        messages: messages
            .iter()
            .filter(|m| m.comment_id == c.id)
            .map(|m| MessageView {
                id: m.id,
                seq: m.seq,
                author: m.author.clone(),
                body: m.body.clone(),
                created_at: m.created_at.clone(),
            })
            .collect(),
    }
}
async fn comment_views(
    state: &AppState,
    principal: &Principal,
    review_id: Uuid,
) -> Result<Vec<CommentView>, ApiError> {
    let comments = state.stores.review.comments(review_id).await?;
    let messages = state.stores.review.messages(review_id).await?;
    let read = state
        .stores
        .review
        .read_comment_ids(review_id, &principal.user_id)
        .await?;
    Ok(comments
        .iter()
        .map(|c| comment_view(c, &messages, !read.contains(&c.id)))
        .collect())
}

/// POST create
pub async fn create_review(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw_ws): AxumPath<String>,
    Json(body): Json<CreateBody>,
) -> Result<Response, ApiError> {
    let (ws, root) = workspace(&state, &principal, &raw_ws).await?;
    let tid = thread(&body.thread_id)?;
    if state.stores.thread.owner(tid).await?.as_deref() != Some(principal.user_id.as_str()) {
        return Err(ApiError::NotFound("线程不存在".to_owned()));
    }
    let bot_id = body
        .bot_id
        .as_deref()
        .map(|raw| uuid(raw, "bot_id"))
        .transpose()?;
    let raw_repo = body
        .repo_path
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .ok_or_else(|| ApiError::BadRequest("repo_path 必填".to_owned()))?;
    let resolved = resolve_repo(&root, raw_repo).await?;
    let repo_path = resolved.rel_path;
    let repo = resolved.repo;
    if repo.dirty().await? {
        return Err(ApiError::conflict_with(
            json!({"code":"worktree_dirty","message":"工作区有未提交改动；先提交或生成检查点再 review"}),
        ));
    }
    let base_sha = repo.resolve(&body.base_ref).await?;
    let head_sha = repo
        .resolve(body.head_sha.as_deref().unwrap_or("HEAD"))
        .await?;
    if base_sha == head_sha {
        return Err(ApiError::BadRequest("base 和 head 是同一个提交".to_owned()));
    }
    let review = state
        .stores
        .review
        .create(NewCodeReview {
            id: Uuid::now_v7(),
            workspace_id: ws.id,
            thread_id: tid,
            bot_id,
            repo_path,
            base_ref: body.base_ref,
            base_sha,
            head_sha,
            created_by: principal.user_id.clone(),
        })
        .await?;
    let location = HeaderValue::from_str(&format!(
        "/api/v1/workspaces/{}/code-reviews/{}",
        ws.id, review.id
    ))
    .map_err(|_| ApiError::Internal("Content-Location 非法".to_owned()))?;
    Ok((
        StatusCode::CREATED,
        [(header::CONTENT_LOCATION, location)],
        Json(view(&review, 0, 0)),
    )
        .into_response())
}

/// GET list
pub async fn list_reviews(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw_ws): AxumPath<String>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<ReviewView>>, ApiError> {
    let (ws, _) = workspace(&state, &principal, &raw_ws).await?;
    let tid = thread(
        query
            .thread_id
            .as_deref()
            .ok_or_else(|| ApiError::BadRequest("缺少 thread_id".to_owned()))?,
    )?;
    if state.stores.thread.owner(tid).await?.as_deref() != Some(principal.user_id.as_str()) {
        return Err(ApiError::NotFound("线程不存在".to_owned()));
    }
    let mut out = Vec::new();
    for review in state.stores.review.list_for_thread(tid).await? {
        if review.workspace_id != ws.id {
            continue;
        }
        let comments = state.stores.review.comments(review.id).await?;
        let read = state
            .stores
            .review
            .read_comment_ids(review.id, &principal.user_id)
            .await?;
        let unread = comments.iter().filter(|c| !read.contains(&c.id)).count();
        out.push(view(&review, comments.len() as u32, unread as u32));
    }
    Ok(Json(out))
}

/// GET detail
pub async fn get_review(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, raw_review)): AxumPath<(String, String)>,
) -> Result<Json<ReviewView>, ApiError> {
    let (ws, _) = workspace(&state, &principal, &raw_ws).await?;
    let review = load(&state, &principal, ws.id, uuid(&raw_review, "review_id")?).await?;
    let comments = state.stores.review.comments(review.id).await?;
    let read = state
        .stores
        .review
        .read_comment_ids(review.id, &principal.user_id)
        .await?;
    let unread = comments.iter().filter(|c| !read.contains(&c.id)).count();
    Ok(Json(view(&review, comments.len() as u32, unread as u32)))
}

/// GET diff
pub async fn get_diff(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, raw_review)): AxumPath<(String, String)>,
    Query(query): Query<DiffQuery>,
) -> Result<Json<DiffView>, ApiError> {
    let (ws, root) = workspace(&state, &principal, &raw_ws).await?;
    let review = load(&state, &principal, ws.id, uuid(&raw_review, "review_id")?).await?;
    let repo = GitRepo::new(checked_repo(&root, &review.repo_path)?);
    let (files, truncated) = repo
        .diff(
            &review.base_sha,
            &review.head_sha,
            query.path.as_deref(),
            query.unified.unwrap_or(3).clamp(0, 20),
        )
        .await?;
    Ok(Json(DiffView {
        review_id: review.id,
        base_sha: review.base_sha,
        head_sha: review.head_sha,
        files,
        truncated,
    }))
}

/// GET comments
pub async fn list_comments(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, raw_review)): AxumPath<(String, String)>,
) -> Result<Json<Vec<CommentView>>, ApiError> {
    let (ws, _) = workspace(&state, &principal, &raw_ws).await?;
    let review = load(&state, &principal, ws.id, uuid(&raw_review, "review_id")?).await?;
    Ok(Json(comment_views(&state, &principal, review.id).await?))
}

/// POST comment
pub async fn create_comment(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, raw_review)): AxumPath<(String, String)>,
    Json(body): Json<CommentBody>,
) -> Result<Response, ApiError> {
    let (ws, _) = workspace(&state, &principal, &raw_ws).await?;
    let review = load(&state, &principal, ws.id, uuid(&raw_review, "review_id")?).await?;
    if review.status == ReviewStatus::Sent {
        return Err(ApiError::conflict_with(
            json!({"code":"review_already_sent","message":"review 已发送，评论只读"}),
        ));
    }
    let text = body.body.trim();
    if text.is_empty() || text.len() > 10_000 {
        return Err(ApiError::BadRequest("评论为空或过长".to_owned()));
    }
    if body.path.contains("..") || StdPath::new(&body.path).is_absolute() {
        return Err(ApiError::BadRequest("path 非法".to_owned()));
    }
    let side = body
        .side
        .as_deref()
        .map(|raw| {
            CommentSide::parse(raw)
                .ok_or_else(|| ApiError::BadRequest("side 只能是 old/new".to_owned()))
        })
        .transpose()?;
    if body.line.is_some_and(|line| line <= 0) {
        return Err(ApiError::BadRequest("line 必须大于 0".to_owned()));
    }
    let comment = state
        .stores
        .review
        .add_comment(NewCodeReviewComment {
            id: Uuid::now_v7(),
            review_id: review.id,
            path: body.path,
            side,
            line: body.line,
            blob_sha: body.blob_sha,
            body: text.to_owned(),
            author: principal.user_id.clone(),
        })
        .await?;
    let location = HeaderValue::from_str(&format!(
        "/api/v1/workspaces/{}/code-reviews/{}/comments/{}",
        ws.id, review.id, comment.id
    ))
    .map_err(|_| ApiError::Internal("Content-Location 非法".to_owned()))?;
    Ok((
        StatusCode::CREATED,
        [(header::CONTENT_LOCATION, location)],
        Json(comment_view(&comment, &[], false)),
    )
        .into_response())
}

/// PATCH comment (edit or resolve)
pub async fn update_comment(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, raw_review, raw_comment)): AxumPath<(String, String, String)>,
    Json(body): Json<UpdateBody>,
) -> Result<Json<CommentView>, ApiError> {
    let (ws, _) = workspace(&state, &principal, &raw_ws).await?;
    let review = load(&state, &principal, ws.id, uuid(&raw_review, "review_id")?).await?;
    if review.status == ReviewStatus::Sent {
        return Err(ApiError::conflict_with(
            json!({"code":"review_already_sent","message":"review 已发送，评论只读"}),
        ));
    }
    let cid = uuid(&raw_comment, "comment_id")?;
    let updated = if let Some(resolved) = body.resolved {
        state
            .stores
            .review
            .set_comment_resolved(review.id, cid, &principal.user_id, resolved)
            .await?
    } else if let Some(text) = body.body.as_deref() {
        state
            .stores
            .review
            .update_comment(review.id, cid, &principal.user_id, text.trim())
            .await?
    } else {
        return Err(ApiError::BadRequest("没有要更新的字段".to_owned()));
    }
    .ok_or_else(|| ApiError::NotFound("评论不存在".to_owned()))?;
    let messages = state.stores.review.messages(review.id).await?;
    Ok(Json(comment_view(&updated, &messages, false)))
}

/// POST reply
pub async fn add_message(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, raw_review, raw_comment)): AxumPath<(String, String, String)>,
    Json(body): Json<MessageBody>,
) -> Result<Json<CommentView>, ApiError> {
    let (ws, _) = workspace(&state, &principal, &raw_ws).await?;
    let review = load(&state, &principal, ws.id, uuid(&raw_review, "review_id")?).await?;
    if review.status == ReviewStatus::Sent {
        return Err(ApiError::conflict_with(
            json!({"code":"review_already_sent","message":"review 已发送，评论只读"}),
        ));
    }
    let cid = uuid(&raw_comment, "comment_id")?;
    let text = body.body.trim();
    if text.is_empty() {
        return Err(ApiError::BadRequest("回复不能为空".to_owned()));
    }
    state
        .stores
        .review
        .add_message(review.id, cid, Uuid::now_v7(), &principal.user_id, text)
        .await?
        .ok_or_else(|| ApiError::NotFound("评论不存在".to_owned()))?;
    let comments = comment_views(&state, &principal, review.id).await?;
    comments
        .into_iter()
        .find(|c| c.id == cid)
        .map(Json)
        .ok_or_else(|| ApiError::NotFound("评论不存在".to_owned()))
}

/// POST read
pub async fn mark_read(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, raw_review, raw_comment)): AxumPath<(String, String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (ws, _) = workspace(&state, &principal, &raw_ws).await?;
    let review = load(&state, &principal, ws.id, uuid(&raw_review, "review_id")?).await?;
    let cid = uuid(&raw_comment, "comment_id")?;
    if !state
        .stores
        .review
        .mark_read(review.id, cid, &principal.user_id)
        .await?
    {
        return Err(ApiError::NotFound("评论不存在".to_owned()));
    }
    Ok(Json(json!({"comment_id": cid, "unread": false})))
}

/// POST send
pub async fn send_review(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, raw_review)): AxumPath<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let (ws, _) = workspace(&state, &principal, &raw_ws).await?;
    let review = load(&state, &principal, ws.id, uuid(&raw_review, "review_id")?).await?;
    if review.status == ReviewStatus::Sent {
        return Ok(Json(
            json!({"review_id": review.id, "status":"sent", "idempotent": true}),
        ));
    }
    if review.status != ReviewStatus::Open {
        return Err(ApiError::conflict_with(
            json!({"code":"review_not_open","message":"review 已关闭"}),
        ));
    }
    let comments = state.stores.review.comments(review.id).await?;
    let open: Vec<&CodeReviewComment> = comments
        .iter()
        .filter(|c| c.resolved_at.is_none())
        .collect();
    if open.is_empty() {
        return Err(ApiError::BadRequest("没有未解决的评论可发送".to_owned()));
    }
    let mut prompt = format!(
        "请处理这次代码 review 的评论。\nbase: {} ({})\nhead: {}\n\n",
        review.base_ref, review.base_sha, review.head_sha
    );
    for c in open {
        prompt.push_str(&format!("- {}", c.path));
        if let Some(side) = c.side {
            prompt.push_str(&format!(" ({})", side.as_str()));
        }
        if let Some(line) = c.line {
            prompt.push_str(&format!(":{line}"));
        }
        if let Some(blob) = &c.blob_sha {
            prompt.push_str(&format!(" [blob {}]", truncate(blob, 12)));
        }
        prompt.push_str(": ");
        prompt.push_str(&c.body);
        prompt.push('\n');
    }
    let started = start_turn(
        &state,
        StartTurn::user(review.thread_id, principal.user_id.clone(), prompt),
    )
    .await?;
    state.stores.review.mark_sent(review.id, ws.id).await?;
    Ok(Json(
        json!({"review_id": review.id, "status":"sent", "run_id": started.run_id, "turn_id": started.turn_id}),
    ))
}
