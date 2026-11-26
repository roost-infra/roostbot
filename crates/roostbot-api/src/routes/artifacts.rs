//! 制品 HTTP 面：详情、版本、绑定、分享与评论。
//!
//! 形状对齐 `docs/contracts/artifacts.md`：
//! - `ArtifactResponse`：`code / url / shared / keep_updated / latest_seq /
//!   bound_thread_id / open_comments / unread / legacy_refused`；
//! - `ArtifactVersionResponse`：`seq / entry_path / origin / byte_len / published_at`。
//!
//! 权限：
//! - 制品不存在一律 404 `artifact_not_found`（不泄露存在性）；
//! - 评论只有作者能改/删，否则 403 `artifact_forbidden`；
//! - 发布不额外审批（契约 §5：制品是 agent 的产品，不是危险动作）。

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use roostbot_core::ThreadId;
use roostbot_store::{
    Artifact, ArtifactComment, ArtifactOrigin, ArtifactPatch, ArtifactVersion, NewArtifact,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::artifacts::source::ArtifactSourceError;
use crate::artifacts::{SnapshotError, collect_snapshot, generate_share_code};
use crate::auth::Principal;
use crate::error::artifact::ArtifactError;
use crate::routes::files::normalize_relative;
use crate::routes::workspaces::workspace_for;
use crate::state::AppState;
use axum::http::Method;
use axum::routing::{delete, get, patch, post, put};

use crate::routes::{Module, Route, route};

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/artifacts/{artifact_id}", || {
        get(get_artifact)
    }),
    route(Method::PATCH, "/api/v1/artifacts/{artifact_id}", || {
        patch(patch_artifact)
    }),
    route(
        Method::GET,
        "/api/v1/artifacts/{artifact_id}/versions",
        || get(list_versions),
    ),
    route(
        Method::PUT,
        "/api/v1/artifacts/{artifact_id}/binding",
        || put(put_binding),
    ),
    route(
        Method::DELETE,
        "/api/v1/artifacts/{artifact_id}/binding",
        || delete(delete_binding),
    ),
    route(
        Method::POST,
        "/api/v1/artifacts/{artifact_id}/publish",
        || post(publish),
    ),
    route(
        Method::POST,
        "/api/v1/artifacts/{artifact_id}/unshare",
        || post(unshare),
    ),
    route(
        Method::GET,
        "/api/v1/artifacts/{artifact_id}/comments",
        || get(list_comments),
    ),
    route(
        Method::POST,
        "/api/v1/artifacts/{artifact_id}/comments",
        || post(create_comment),
    ),
    route(
        Method::PATCH,
        "/api/v1/artifacts/{artifact_id}/comments/{comment_id}",
        || patch(update_comment),
    ),
    route(
        Method::DELETE,
        "/api/v1/artifacts/{artifact_id}/comments/{comment_id}",
        || delete(delete_comment),
    ),
    route(
        Method::POST,
        "/api/v1/artifacts/{artifact_id}/comments/read",
        || post(mark_comments_read),
    ),
    // 批次 1b：工作区级制品（列表 + 从工作区路径发布）。
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/artifacts",
        || get(list_workspace_artifacts),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/artifacts",
        || post(publish_workspace_artifact),
    ),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 评论正文上限（防呆，不是业务规则）。
const MAX_COMMENT_CHARS: usize = 10_000;

#[derive(Debug, Clone, Serialize)]
pub struct ArtifactView {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub path: String,
    pub name: String,
    pub title: Option<String>,
    pub label: Option<String>,
    pub code: Option<String>,
    /// 分享链接（契约 §1）：`/public/artifacts/<code>`；未分享为 null。
    pub url: Option<String>,
    pub shared: bool,
    pub shared_at: Option<String>,
    pub keep_updated: bool,
    pub latest_seq: i32,
    pub bound_thread_id: Option<Uuid>,
    pub open_comments: u32,
    pub unread: u32,
    /// 永远 null：`legacy` 只给迁移脚本，v1 不产生。
    pub legacy_refused: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl ArtifactView {
    fn of(artifact: &Artifact, open_comments: u32, unread: u32) -> Self {
        Self {
            id: artifact.id,
            workspace_id: artifact.workspace_id,
            path: artifact.path.clone(),
            name: artifact.name.clone(),
            title: artifact.title.clone(),
            label: artifact.label.clone(),
            code: artifact.code.clone(),
            url: artifact
                .code
                .as_ref()
                .map(|code| format!("/public/artifacts/{code}")),
            shared: artifact.code.is_some(),
            shared_at: artifact.shared_at.clone(),
            keep_updated: artifact.keep_updated,
            latest_seq: artifact.latest_seq,
            bound_thread_id: artifact.bound_thread_id,
            open_comments,
            unread,
            legacy_refused: None,
            created_at: artifact.created_at.clone(),
            updated_at: artifact.updated_at.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct VersionView {
    pub artifact_id: Uuid,
    pub seq: i32,
    pub entry_path: String,
    pub origin: &'static str,
    pub byte_len: i64,
    pub sha256: String,
    pub title: Option<String>,
    pub label: Option<String>,
    pub published_at: String,
}

impl VersionView {
    fn of(version: &ArtifactVersion) -> Self {
        Self {
            artifact_id: version.artifact_id,
            seq: version.seq,
            entry_path: version.entry_path.clone(),
            origin: version.origin.as_str(),
            byte_len: version.byte_len,
            sha256: version.sha256.clone(),
            title: version.title.clone(),
            label: version.label.clone(),
            published_at: version.published_at.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CommentView {
    pub id: Uuid,
    pub artifact_id: Uuid,
    pub version_seq: Option<i32>,
    pub author: String,
    pub body: String,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
}

impl CommentView {
    fn of(comment: &ArtifactComment) -> Self {
        Self {
            id: comment.id,
            artifact_id: comment.artifact_id,
            version_seq: comment.version_seq,
            author: comment.author.clone(),
            body: comment.body.clone(),
            created_at: comment.created_at.clone(),
            updated_at: comment.updated_at.clone(),
            deleted_at: comment.deleted_at.clone(),
        }
    }
}

fn parse_uuid(raw: &str, field: &str) -> Result<Uuid, ArtifactError> {
    raw.parse::<Uuid>()
        .map_err(|_| ArtifactError::BadRequest(format!("{field} 不是合法 UUID")))
}

async fn load_artifact(state: &AppState, artifact_id: Uuid) -> Result<Artifact, ArtifactError> {
    Ok(state.stores.artifact.get(artifact_id).await?)
}

async fn view(
    state: &AppState,
    principal: &Principal,
    artifact: Artifact,
) -> Result<ArtifactView, ArtifactError> {
    let open_comments = state
        .stores
        .artifact
        .open_comment_count(artifact.id)
        .await?;
    let unread = state
        .stores
        .artifact
        .unread_count(artifact.id, &principal.user_id)
        .await?;
    Ok(ArtifactView::of(&artifact, open_comments, unread))
}

// ---------------------------------------------------------------- 请求体

/// `PATCH` 的字段语义：省略 = 不改；`null` = 清空。
///
/// 三层状态必须用 `Option<Option<T>>` 表达，`Option<T>` 区分不了
/// "字段缺失" 与 "显式 null"。
#[allow(clippy::option_option)]
fn double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Deserialize, Default)]
pub struct PatchBody {
    #[serde(default, deserialize_with = "double_option")]
    pub title: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub label: Option<Option<String>>,
    #[serde(default)]
    pub keep_updated: Option<bool>,
}

#[derive(Debug, Deserialize, Default)]
pub struct BindingBody {
    #[serde(default)]
    pub thread_id: Option<String>,
}

/// 从工作区路径发布：`path` 相对工作区根（文件或目录）。
#[derive(Debug, Deserialize, Default)]
pub struct WorkspacePublishBody {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct CommentBody {
    /// 兼容两种字段名：契约没写死，前端用的是 `body`。
    #[serde(default, alias = "content")]
    pub body: Option<String>,
    #[serde(default)]
    pub version_seq: Option<i32>,
}

#[derive(Debug, Deserialize, Default)]
pub struct UpdateCommentBody {
    #[serde(default, alias = "content")]
    pub body: Option<String>,
}

// ---------------------------------------------------------------- 详情 / 修改

pub async fn get_artifact(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw): AxumPath<String>,
) -> Result<Json<ArtifactView>, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    let artifact = load_artifact(&state, artifact_id).await?;
    Ok(Json(view(&state, &principal, artifact).await?))
}

pub async fn patch_artifact(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw): AxumPath<String>,
    Json(body): Json<PatchBody>,
) -> Result<Json<ArtifactView>, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    load_artifact(&state, artifact_id).await?;
    let patch = ArtifactPatch {
        title: body.title,
        label: body.label,
        keep_updated: body.keep_updated,
    };
    let artifact = state.stores.artifact.update(artifact_id, patch).await?;
    Ok(Json(view(&state, &principal, artifact).await?))
}

pub async fn list_versions(
    State(state): State<AppState>,
    _principal: Principal,
    AxumPath(raw): AxumPath<String>,
) -> Result<Json<Vec<VersionView>>, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    load_artifact(&state, artifact_id).await?;
    let versions = state.stores.artifact.versions(artifact_id).await?;
    Ok(Json(versions.iter().map(VersionView::of).collect()))
}

// ---------------------------------------------------------------- 绑定

pub async fn put_binding(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw): AxumPath<String>,
    Json(body): Json<BindingBody>,
) -> Result<Json<ArtifactView>, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    let raw_thread = body
        .thread_id
        .ok_or_else(|| ArtifactError::BadRequest("缺少 thread_id".to_owned()))?;
    let thread_id = raw_thread
        .parse::<ThreadId>()
        .map_err(|_| ArtifactError::BadRequest("thread_id 不是合法 UUID".to_owned()))?;
    load_artifact(&state, artifact_id).await?;
    let artifact = state
        .stores
        .artifact
        .set_binding(artifact_id, Some(thread_id))
        .await?;
    Ok(Json(view(&state, &principal, artifact).await?))
}

pub async fn delete_binding(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw): AxumPath<String>,
) -> Result<Json<ArtifactView>, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    load_artifact(&state, artifact_id).await?;
    let artifact = state.stores.artifact.set_binding(artifact_id, None).await?;
    Ok(Json(view(&state, &principal, artifact).await?))
}

// ---------------------------------------------------------------- 发布 / 撤销分享

pub async fn publish(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw): AxumPath<String>,
) -> Result<Json<ArtifactView>, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    let artifact = load_artifact(&state, artifact_id).await?;
    Ok(Json(publish_artifact(&state, &principal, artifact).await?))
}

/// 发布的服务函数：**工作区级发布直接调用它**，不复制发布逻辑。
///
/// 幂等规则与批次 4 一致：内容（`sha256` + `entry_path`）没变就不出新版本；
/// 已分享则原样返回，未分享则补一个分享码（撤销后重新发布）。
pub(crate) async fn publish_artifact(
    state: &AppState,
    principal: &Principal,
    artifact: Artifact,
) -> Result<ArtifactView, ArtifactError> {
    let artifact_id = artifact.id;
    let snapshot = collect_snapshot(
        state.artifact_source.as_ref(),
        artifact.workspace_id,
        &artifact.path,
    )
    .await
    .map_err(|err| snapshot_error(err, &artifact.path))?;

    // 内容没变：不出新版本。已分享则原样返回；未分享则补一个新码（撤销后重新发布）。
    if let Some(latest) = state.stores.artifact.latest_version(artifact_id).await?
        && latest.sha256 == snapshot.sha256
        && latest.entry_path == snapshot.entry_path
    {
        let artifact = if artifact.code.is_some() {
            artifact
        } else {
            state
                .stores
                .artifact
                .set_share(artifact_id, Some(generate_share_code()))
                .await?
        };
        return view(state, principal, artifact).await;
    }

    let seq = artifact
        .latest_seq
        .checked_add(1)
        .ok_or_else(|| ArtifactError::Internal("版本号溢出".to_owned()))?;
    state
        .artifact_blobs
        .write_version(artifact_id, seq, &snapshot.files)
        .await
        .map_err(|err| ArtifactError::Internal(err.to_string()))?;

    let version = ArtifactVersion {
        artifact_id,
        seq,
        entry_path: snapshot.entry_path,
        byte_len: snapshot.byte_len,
        sha256: snapshot.sha256,
        origin: ArtifactOrigin::Owner,
        title: artifact.title.clone(),
        label: artifact.label.clone(),
        published_at: String::new(),
    };
    let artifact = state
        .stores
        .artifact
        .append_version(version, generate_share_code())
        .await?;
    view(state, principal, artifact).await
}

pub async fn unshare(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw): AxumPath<String>,
) -> Result<Json<ArtifactView>, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    load_artifact(&state, artifact_id).await?;
    let artifact = state.stores.artifact.set_share(artifact_id, None).await?;
    Ok(Json(view(&state, &principal, artifact).await?))
}

fn snapshot_error(err: SnapshotError, path: &str) -> ArtifactError {
    match err {
        SnapshotError::TooManyFiles | SnapshotError::TooManyBytes => ArtifactError::TooLarge {
            reason: err.reason(),
        },
        SnapshotError::EmptyDirectory => ArtifactError::InvalidPath(path.to_owned()),
        SnapshotError::Source(
            ArtifactSourceError::InvalidPath(path)
            | ArtifactSourceError::NotFound(path)
            | ArtifactSourceError::IsDirectory(path),
        ) => ArtifactError::InvalidPath(path),
        SnapshotError::Source(ArtifactSourceError::Io(message)) => ArtifactError::Internal(message),
    }
}

// ---------------------------------------------------------------- 评论

pub async fn list_comments(
    State(state): State<AppState>,
    _principal: Principal,
    AxumPath(raw): AxumPath<String>,
) -> Result<Json<Vec<CommentView>>, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    load_artifact(&state, artifact_id).await?;
    let comments = state.stores.artifact.comments(artifact_id).await?;
    Ok(Json(comments.iter().map(CommentView::of).collect()))
}

pub async fn create_comment(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw): AxumPath<String>,
    Json(body): Json<CommentBody>,
) -> Result<Response, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    let artifact = load_artifact(&state, artifact_id).await?;
    let text = comment_text(body.body.as_deref())?;
    if let Some(seq) = body.version_seq
        && (seq < 1 || seq > artifact.latest_seq)
    {
        return Err(ArtifactError::BadRequest(format!(
            "version_seq 超出范围（当前最新版本 {}）",
            artifact.latest_seq
        )));
    }

    let comment = state
        .stores
        .artifact
        .add_comment(
            artifact_id,
            Uuid::now_v7(),
            body.version_seq,
            &principal.user_id,
            &text,
        )
        .await?;
    let location = format!("/api/v1/artifacts/{artifact_id}/comments/{}", comment.id);
    let location = HeaderValue::from_str(&location)
        .map_err(|_| ArtifactError::Internal("Content-Location 头非法".to_owned()))?;
    Ok((
        StatusCode::CREATED,
        [(header::CONTENT_LOCATION, location)],
        Json(CommentView::of(&comment)),
    )
        .into_response())
}

pub async fn update_comment(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw, raw_comment)): AxumPath<(String, String)>,
    Json(body): Json<UpdateCommentBody>,
) -> Result<Json<CommentView>, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    let comment_id = parse_uuid(&raw_comment, "comment_id")?;
    let comment = owned_open_comment(&state, &principal, artifact_id, comment_id).await?;
    let text = comment_text(body.body.as_deref())?;
    let updated = state
        .stores
        .artifact
        .update_comment(comment.artifact_id, comment_id, &text)
        .await?
        .ok_or(ArtifactError::CommentNotFound)?;
    Ok(Json(CommentView::of(&updated)))
}

pub async fn delete_comment(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw, raw_comment)): AxumPath<(String, String)>,
) -> Result<Json<CommentView>, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    let comment_id = parse_uuid(&raw_comment, "comment_id")?;
    let comment = owned_open_comment(&state, &principal, artifact_id, comment_id).await?;
    let deleted = state
        .stores
        .artifact
        .delete_comment(comment.artifact_id, comment_id)
        .await?
        .ok_or(ArtifactError::CommentNotFound)?;
    Ok(Json(CommentView::of(&deleted)))
}

/// 批量已读：返回新未读数（刚刚读过，所以恒为 0）。
pub async fn mark_comments_read(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw): AxumPath<String>,
) -> Result<Json<serde_json::Value>, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    load_artifact(&state, artifact_id).await?;
    state
        .stores
        .artifact
        .mark_read(artifact_id, &principal.user_id)
        .await?;
    Ok(Json(json!({ "unread": 0 })))
}

async fn owned_open_comment(
    state: &AppState,
    principal: &Principal,
    artifact_id: Uuid,
    comment_id: Uuid,
) -> Result<ArtifactComment, ArtifactError> {
    load_artifact(state, artifact_id).await?;
    let comment = state
        .stores
        .artifact
        .comment(artifact_id, comment_id)
        .await?
        .filter(|comment| comment.deleted_at.is_none())
        .ok_or(ArtifactError::CommentNotFound)?;
    if comment.author != principal.user_id {
        return Err(ArtifactError::Forbidden);
    }
    Ok(comment)
}

fn comment_text(raw: Option<&str>) -> Result<String, ArtifactError> {
    let text = raw.unwrap_or_default().trim();
    if text.is_empty() {
        return Err(ArtifactError::BadRequest("评论正文不能为空".to_owned()));
    }
    if text.chars().count() > MAX_COMMENT_CHARS {
        return Err(ArtifactError::BadRequest(format!(
            "评论正文超过 {MAX_COMMENT_CHARS} 字符"
        )));
    }
    Ok(text.to_owned())
}

// ---------------------------------------------------------------- 工作区级制品（批次 1b）

/// `GET /api/v1/workspaces/{workspace_id}/artifacts`
///
/// 该工作区下的全部制品（含未发布版本的），按最近修改排序。
/// 归属校验走 `workspace_for`：别人的工作区一律 404。
pub async fn list_workspace_artifacts(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw): AxumPath<String>,
) -> Result<Json<Vec<ArtifactView>>, ArtifactError> {
    let workspace = workspace_for(&state, &principal, &raw).await?;
    let artifacts = state
        .stores
        .artifact
        .list_by_workspace(workspace.id.as_uuid())
        .await?;
    let mut views = Vec::with_capacity(artifacts.len());
    for artifact in artifacts {
        views.push(view(&state, &principal, artifact).await?);
    }
    Ok(Json(views))
}

/// `POST /api/v1/workspaces/{workspace_id}/artifacts`
///
/// 从工作区路径发布：同一 `(workspace, path)` 已有制品就复用它，否则新建一个，
/// 然后调用 [`publish_artifact`]（批次 4 的发布服务函数）——版本、快照、分享码
/// 的逻辑**只有一份**。
pub async fn publish_workspace_artifact(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw): AxumPath<String>,
    Json(body): Json<WorkspacePublishBody>,
) -> Result<Response, ArtifactError> {
    let workspace = workspace_for(&state, &principal, &raw).await?;
    let path = normalize_relative(&body.path)?;

    let existing = state
        .stores
        .artifact
        .list_by_workspace(workspace.id.as_uuid())
        .await?
        .into_iter()
        .find(|artifact| artifact.path == path);
    let artifact = if let Some(artifact) = existing {
        artifact
    } else {
        let name = path.rsplit('/').next().unwrap_or(path.as_str()).to_owned();
        let artifact = NewArtifact {
            id: Uuid::now_v7(),
            workspace_id: workspace.id.as_uuid(),
            path,
            name,
            title: body.title,
            label: body.label,
            keep_updated: true,
        };
        state.stores.artifact.create(artifact).await?
    };

    let view = publish_artifact(&state, &principal, artifact).await?;
    let location = format!("/api/v1/artifacts/{}", view.id);
    let mut response = (StatusCode::CREATED, Json(view)).into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(&location)
            .map_err(|_| ArtifactError::Internal("Content-Location 头非法".to_owned()))?,
    );
    Ok(response)
}
