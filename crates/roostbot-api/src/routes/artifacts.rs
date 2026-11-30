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
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use roostbot_core::ThreadId;
use roostbot_protocol::{Thread, Workspace};
use roostbot_store::{
    Artifact, ArtifactComment, ArtifactCommentMessage, ArtifactGrant, ArtifactOrigin,
    ArtifactPatch, ArtifactVersion, CommentAnchor, CommentDelivery, LeftOutFile, NewArtifact,
    NewArtifactComment,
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
    // 批次 4b：评论线程、单条已读、目标列表、授权、排除清单、状态、待处理评论。
    route(
        Method::POST,
        "/api/v1/artifacts/{artifact_id}/comments/{comment_id}/messages",
        || post(add_comment_message),
    ),
    route(
        Method::POST,
        "/api/v1/artifacts/{artifact_id}/comments/{comment_id}/read",
        || post(mark_comment_read),
    ),
    route(
        Method::GET,
        "/api/v1/artifacts/{artifact_id}/destinations",
        || get(list_destinations),
    ),
    route(
        Method::POST,
        "/api/v1/artifacts/{artifact_id}/grant",
        || post(create_grant),
    ),
    route(
        Method::POST,
        "/api/v1/artifacts/{artifact_id}/left-out",
        || post(list_left_out),
    ),
    route(
        Method::POST,
        "/api/v1/artifacts/{artifact_id}/status",
        || post(get_status),
    ),
    route(
        Method::GET,
        "/api/v1/artifacts/threads/{thread_id}/queued-comments",
        || get(list_queued_comments),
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
    /// 前端 `Artifact.artifact_id`（dsalpha `types/artifacts.ts`）。
    /// [`Self::id`] 是既有键，保留给旧调用方；两个键同值。
    pub artifact_id: Uuid,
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
            artifact_id: artifact.id,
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
pub struct CommentMessageView {
    pub id: Uuid,
    pub artifact_id: Uuid,
    pub comment_id: Uuid,
    pub seq: i32,
    pub author: String,
    pub body: String,
    pub created_at: String,
}

impl CommentMessageView {
    fn of(message: &ArtifactCommentMessage) -> Self {
        Self {
            id: message.id,
            artifact_id: message.artifact_id,
            comment_id: message.comment_id,
            seq: message.seq,
            author: message.author.clone(),
            body: message.body.clone(),
            created_at: message.created_at.clone(),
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
    /// 钉在文件哪儿（issue #198）；`null` = 迁移前的评论没有位置。
    /// 原样回给前端（根评论是 `anchor` 这个键），不做二次解释。
    pub anchor: Option<serde_json::Value>,
    /// `note` / `queued` / `sent`（前端 `ArtifactCommentDelivery`）。
    pub delivery: &'static str,
    /// 排队的目标线程；只有 `queued` 时有值。
    pub thread_id: Option<Uuid>,
    /// 评论时那版文件的内容地址。
    pub file_sha256: Option<String>,
    /// 评论时文件的标题。
    pub title: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
    /// 评论线程里的回复（批次 4b）；根评论正文在 `body`，这里按 `seq` 升序。
    pub messages: Vec<CommentMessageView>,
}

impl CommentView {
    fn of(comment: &ArtifactComment) -> Self {
        Self::with_messages(comment, std::iter::empty())
    }

    fn with_messages<'a>(
        comment: &ArtifactComment,
        messages: impl Iterator<Item = &'a ArtifactCommentMessage>,
    ) -> Self {
        Self {
            id: comment.id,
            artifact_id: comment.artifact_id,
            version_seq: comment.version_seq,
            author: comment.author.clone(),
            body: comment.body.clone(),
            anchor: comment.anchor.as_ref().map(CommentAnchor::to_json),
            delivery: comment.delivery.as_str(),
            thread_id: comment.thread_id.map(|thread_id| thread_id.as_uuid()),
            file_sha256: comment.file_sha256.clone(),
            title: comment.title.clone(),
            created_at: comment.created_at.clone(),
            updated_at: comment.updated_at.clone(),
            deleted_at: comment.deleted_at.clone(),
            messages: messages.map(CommentMessageView::of).collect(),
        }
    }
}

/// 一个可以作为评论目标的线程（前端 `ArtifactThread`）。
///
/// `usable` = 属于调用方、未软删、且在该制品的工作区或调用方 Home；
/// `home` = 这条线程在调用方的 Home（Chief of Staff）工作区里。
#[derive(Debug, Clone, Serialize)]
pub struct DestinationThreadView {
    pub thread_id: Uuid,
    pub title: Option<String>,
    pub workspace_id: Uuid,
    pub usable: bool,
    pub home: bool,
}

/// 评论的默认目标（前端 `ArtifactDestinations.default`）。
///
/// `rule` 是选中的规则：`bound`（制品绑定的线程）/ `beside`（文件旁边那条
/// 对话）/ `creator`（生成该制品的 agent 线程）/ `new`（新建线程，`thread` 为
/// null，`workspace_id` 是新建的位置）。
#[derive(Debug, Clone, Serialize)]
pub struct DefaultDestinationView {
    pub rule: &'static str,
    pub thread: Option<DestinationThreadView>,
    pub workspace_id: Uuid,
}

/// `GET /artifacts/{id}/destinations`（issue #239）。
///
/// 返回前端 `ArtifactDestinations` 的完整形状：`default` + 三个候选
/// （`bound` / `beside` / `creator`），并保留旧契约的 `configured` /
/// `destinations` 两个键（`destinations` 是可用候选的去重列表）。
///
/// `configured = false` 表示这个制品**没有任何**可用目标线程，默认只能新建；
/// 不是"接口还没配置"。
#[derive(Debug, Clone, Serialize)]
pub struct DestinationsView {
    pub artifact_id: Uuid,
    pub configured: bool,
    pub destinations: Vec<DestinationThreadView>,
    pub default: DefaultDestinationView,
    pub bound: Option<DestinationThreadView>,
    pub beside: Option<DestinationThreadView>,
    pub creator: Option<DestinationThreadView>,
}

/// `GET /artifacts/{id}/destinations` 的查询：`beside` 是文件面板旁边那条对话。
#[derive(Debug, Deserialize, Default)]
pub struct DestinationsQuery {
    #[serde(default)]
    pub beside: Option<String>,
}

/// `POST /artifacts/{id}/status`（批次 4b）。
///
/// v1 发布是同步的：有版本就是 `ready`，没有版本就是 `failed`
/// （`version_missing`）；`building` 保留给将来异步发布，永不出现。
#[derive(Debug, Clone, Serialize)]
pub struct ArtifactStatusView {
    pub state: &'static str,
    pub version: Option<VersionView>,
    pub error: Option<&'static str>,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LeftOutFileView {
    pub path: String,
    pub reason: &'static str,
}

impl LeftOutFileView {
    fn of(file: &LeftOutFile) -> Self {
        Self {
            path: file.path.clone(),
            reason: file.reason.as_str(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LeftOutView {
    pub artifact_id: Uuid,
    /// 这些排除项属于哪个版本；从未发布过时为 null。
    pub version_seq: Option<i32>,
    pub left_out: Vec<LeftOutFileView>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GrantView {
    pub grant_id: Uuid,
    pub artifact_id: Uuid,
    pub user_id: Option<String>,
    pub code: String,
    pub permission: &'static str,
    pub expires_at: String,
    pub expires_in: i64,
    pub created_at: String,
}

impl GrantView {
    fn of(grant: &ArtifactGrant) -> Self {
        let expires_in = parse_timestamp(&grant.expires_at)
            .map_or(0, |expires_at| (expires_at - Utc::now()).num_seconds())
            .max(0);
        Self {
            grant_id: grant.id,
            artifact_id: grant.artifact_id,
            user_id: grant.user_id.clone(),
            code: grant.code.clone(),
            permission: grant.permission,
            expires_at: grant.expires_at.clone(),
            expires_in,
            created_at: grant.created_at.clone(),
        }
    }
}

/// 解析时间戳：内存实现写 RFC 3339；PG 的 `::text` 是
/// `2026-11-27 11:32:41.123456+00`（空格分隔、两位时区），两种都认。
fn parse_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .or_else(|_| DateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S%.f%#z"))
        .map(|parsed| parsed.with_timezone(&Utc))
        .ok()
}

/// 队列里的评论：评论本身 + 它属于哪个制品/工作区（轮询侧不用再查一次）。
#[derive(Debug, Clone, Serialize)]
pub struct QueuedCommentView {
    #[serde(flatten)]
    pub comment: CommentView,
    pub workspace_id: Uuid,
    pub artifact_path: String,
    pub artifact_name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct QueuedCommentsView {
    pub comments: Vec<QueuedCommentView>,
    /// 下一页游标（`?after=` 直接回传）；本页没取满时为 null。
    pub next_after: Option<String>,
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

/// `GET /workspaces/{id}/artifacts` 的查询：带 `path` = 按工作区相对路径查找
/// 单个制品（前端 `findArtifact` 的 `{artifact}` 信封）；不带 = 旧的全量列表。
#[derive(Debug, Deserialize, Default)]
pub struct WorkspaceArtifactsQuery {
    #[serde(default)]
    pub path: Option<String>,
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

/// `POST /artifacts/{id}/comments`（issue #198）。
///
/// 前端的 `CreateArtifactCommentRequest`：`anchor` 是必填的，但老调用方只有
/// `body`，所以这里仍然是 `Option`——缺省 = 一条没有位置的评论（`anchor: null`），
/// 与迁移前的行同形。
#[derive(Debug, Deserialize, Default)]
pub struct CommentBody {
    /// 兼容两种字段名：契约没写死，前端用的是 `body`。
    #[serde(default, alias = "content")]
    pub body: Option<String>,
    #[serde(default)]
    pub version_seq: Option<i32>,
    /// 钉在文件哪儿（7 种 kind，见 [`crate::routes::artifacts::parse_anchor`]）。
    #[serde(default)]
    pub anchor: Option<serde_json::Value>,
    /// `note`（留在文件）/ `queued`（等 `thread_id` 的下一次 send）；缺省 `queued`，
    /// 与迁移前的行为一致（未读评论都在队列里）。
    #[serde(default)]
    pub delivery: Option<String>,
    /// 排队的目标线程；`delivery = queued` 时可以不给（沿用"绑在这个线程上的
    /// 制品"这一旧口径），给了就必须是调用方自己的线程。
    #[serde(default)]
    pub thread_id: Option<String>,
    /// 评论时那版文件的内容地址（前端 `ArtifactStatus.live_sha256`）。
    #[serde(default)]
    pub file_sha256: Option<String>,
    /// 评论时文件的标题。
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct UpdateCommentBody {
    #[serde(default, alias = "content")]
    pub body: Option<String>,
    /// 改投递去向：`note` / `queued`。省略 = 不动。
    #[serde(default)]
    pub delivery: Option<String>,
    /// 与 `delivery` 一起给：排到哪个线程。
    #[serde(default)]
    pub thread_id: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct CommentMessageBody {
    /// 与评论正文同一套字段名：`body`，兼容 `content`。
    #[serde(default, alias = "content")]
    pub body: Option<String>,
    /// 回复时改整条评论的投递去向（前端 `AddArtifactCommentMessageRequest`）。
    #[serde(default)]
    pub delivery: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
}

/// 授权请求（批次 4b）。
///
/// `user_id` 省略 = 匿名授权（只发只读码）；`permission` 省略 = `read`，
/// 显式给别的值一律 400——v1 只允许只读。
#[derive(Debug, Deserialize, Default)]
pub struct GrantBody {
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub expires_in: Option<i64>,
    #[serde(default)]
    pub permission: Option<String>,
}

/// `?after=&limit=`：`after` 是 RFC 3339 时间游标（严格大于）。
#[derive(Debug, Deserialize, Default)]
pub struct QueuedCommentsQuery {
    #[serde(default)]
    pub after: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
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

/// 前端 `listArtifactVersions` 读 `data.versions`（对象信封），不是裸数组。
pub async fn list_versions(
    State(state): State<AppState>,
    _principal: Principal,
    AxumPath(raw): AxumPath<String>,
) -> Result<Json<serde_json::Value>, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    load_artifact(&state, artifact_id).await?;
    let versions = state.stores.artifact.versions(artifact_id).await?;
    let versions: Vec<VersionView> = versions.iter().map(VersionView::of).collect();
    Ok(Json(json!({ "versions": versions })))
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
    let artifact = load_artifact(&state, artifact_id).await?;
    ensure_artifact_writer(&state, &principal, &artifact).await?;
    // binding 决定评论默认去哪：先确认这条线程真的能收评论（否则 409
    // `destination_unavailable`），不能把不可用线程写进去。
    ensure_destination_thread(&state, &principal, &artifact, thread_id).await?;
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
    let artifact = load_artifact(&state, artifact_id).await?;
    ensure_artifact_writer(&state, &principal, &artifact).await?;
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
    // 排除清单属于这个版本：publish 同步写完，left-out 直接读它，不重扫文件系统。
    state
        .stores
        .artifact
        .record_left_out(artifact_id, seq, &snapshot.left_out)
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

/// 前端 `listArtifactComments` 读 `data.comments`（对象信封），不是裸数组。
pub async fn list_comments(
    State(state): State<AppState>,
    _principal: Principal,
    AxumPath(raw): AxumPath<String>,
) -> Result<Json<serde_json::Value>, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    load_artifact(&state, artifact_id).await?;
    let comments = state.stores.artifact.comments(artifact_id).await?;
    let messages = state.stores.artifact.comment_messages(artifact_id).await?;
    let comments: Vec<CommentView> = comments
        .iter()
        .map(|comment| {
            CommentView::with_messages(
                comment,
                messages
                    .iter()
                    .filter(|message| message.comment_id == comment.id),
            )
        })
        .collect();
    Ok(Json(json!({ "comments": comments })))
}

pub async fn create_comment(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw): AxumPath<String>,
    Json(body): Json<CommentBody>,
) -> Result<Response, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    let artifact = load_artifact(&state, artifact_id).await?;
    ensure_artifact_writer(&state, &principal, &artifact).await?;
    let text = comment_text(body.body.as_deref())?;
    if let Some(seq) = body.version_seq
        && (seq < 1 || seq > artifact.latest_seq)
    {
        return Err(ArtifactError::BadRequest(format!(
            "version_seq 超出范围（当前最新版本 {}）",
            artifact.latest_seq
        )));
    }
    // 锚点在**落库之前**校验：坏锚点不能留下半条评论（400 `invalid_anchor`）。
    let anchor = parse_anchor(body.anchor.as_ref())?;
    // 两个投递字段都没给 = "用默认目标"（issue #239）：binding，按偏好
    // `creator` 的那条线程，或旧口径（不指定线程）。显式给任何一个就按显式
    // 解析——单条评论覆盖默认目标。
    let (delivery, thread_id) = if body.delivery.is_none() && body.thread_id.is_none() {
        default_comment_delivery(&state, &principal, &artifact).await?
    } else {
        parse_delivery(
            &state,
            &principal,
            body.delivery.as_deref(),
            body.thread_id.as_deref(),
        )
        .await?
    };

    let comment = state
        .stores
        .artifact
        .add_comment(
            artifact_id,
            NewArtifactComment {
                id: Uuid::now_v7(),
                version_seq: body.version_seq,
                author: principal.user_id.clone(),
                body: text,
                anchor,
                delivery,
                thread_id,
                file_sha256: body.file_sha256.filter(|sha| !sha.trim().is_empty()),
                title: body.title.filter(|title| !title.trim().is_empty()),
            },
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
    // **先校验、再写**：被拒的请求（坏 delivery、别人的线程）不能留下已经改过的
    // 正文——两个字段是一个请求，要么都生效，要么都不生效。
    let text = match body.body {
        Some(_) => Some(comment_text(body.body.as_deref())?),
        None => None,
    };
    let delivery = if body.delivery.is_some() || body.thread_id.is_some() {
        Some(
            parse_delivery(
                &state,
                &principal,
                body.delivery.as_deref(),
                body.thread_id.as_deref(),
            )
            .await?,
        )
    } else {
        None
    };
    let mut updated = comment.clone();
    if let Some(text) = text {
        updated = state
            .stores
            .artifact
            .update_comment(comment.artifact_id, comment_id, &text)
            .await?
            .ok_or(ArtifactError::CommentNotFound)?;
    }
    if let Some((delivery, thread_id)) = delivery {
        updated = state
            .stores
            .artifact
            .set_comment_delivery(comment.artifact_id, comment_id, delivery, thread_id)
            .await?
            .ok_or(ArtifactError::CommentNotFound)?;
    }
    Ok(Json(comment_view(&state, &updated).await?))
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
    Ok(Json(comment_view(&state, &deleted).await?))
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

// ---------------------------------------------------------------- 批次 4b：评论线程

/// `POST /artifacts/{id}/comments/{comment_id}/messages`
///
/// 往评论线程追加一条回复（根评论正文不动），返回**整条评论**（带全部消息），
/// 与 dsalpha 的 `CommentResponse` 一致。只有评论作者能回复，其余 403。
pub async fn add_comment_message(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw, raw_comment)): AxumPath<(String, String)>,
    Json(body): Json<CommentMessageBody>,
) -> Result<Response, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    let comment_id = parse_uuid(&raw_comment, "comment_id")?;
    let comment = owned_open_comment(&state, &principal, artifact_id, comment_id).await?;
    let text = comment_text(body.body.as_deref())?;
    // 投递字段先校验：被拒的回复不能在评论线程里留下一条消息。
    let delivery = if body.delivery.is_some() || body.thread_id.is_some() {
        Some(
            parse_delivery(
                &state,
                &principal,
                body.delivery.as_deref(),
                body.thread_id.as_deref(),
            )
            .await?,
        )
    } else {
        None
    };
    let message_id = Uuid::now_v7();
    let message = state
        .stores
        .artifact
        .add_comment_message(
            artifact_id,
            comment_id,
            message_id,
            &principal.user_id,
            &text,
        )
        .await?
        .ok_or(ArtifactError::CommentNotFound)?;
    // 回复也可以把整条评论换个去向（前端 `AddArtifactCommentMessageRequest`）：
    // 只给 `thread_id` 等于"排到这个线程"，只给 `delivery` 就是留在文件上。
    let comment = match delivery {
        Some((delivery, thread_id)) => state
            .stores
            .artifact
            .set_comment_delivery(artifact_id, comment_id, delivery, thread_id)
            .await?
            .ok_or(ArtifactError::CommentNotFound)?,
        None => comment,
    };
    let view = comment_view(&state, &comment).await?;
    let location = format!(
        "/api/v1/artifacts/{artifact_id}/comments/{comment_id}/messages/{}",
        message.id
    );
    let location = HeaderValue::from_str(&location)
        .map_err(|_| ArtifactError::Internal("Content-Location 头非法".to_owned()))?;
    Ok((
        StatusCode::CREATED,
        [(header::CONTENT_LOCATION, location)],
        Json(view),
    )
        .into_response())
}

/// `POST /artifacts/{id}/comments/{comment_id}/read`
///
/// 只把这一条标记为已读（不动同制品的其他评论）；重复调用幂等。
/// 返回该评论标记后制品的未读数，方便调用方直接更新角标。
pub async fn mark_comment_read(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw, raw_comment)): AxumPath<(String, String)>,
) -> Result<Json<serde_json::Value>, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    let comment_id = parse_uuid(&raw_comment, "comment_id")?;
    load_artifact(&state, artifact_id).await?;
    if !state
        .stores
        .artifact
        .mark_comment_read(artifact_id, comment_id, &principal.user_id)
        .await?
    {
        return Err(ArtifactError::CommentNotFound);
    }
    let unread = state
        .stores
        .artifact
        .unread_count(artifact_id, &principal.user_id)
        .await?;
    Ok(Json(json!({
        "comment_id": comment_id,
        "unread": unread,
    })))
}

/// `GET /artifacts/{id}/destinations?beside=<thread_id>`（issue #239）。
///
/// 默认目标按以下顺序解析：
/// 1. 制品绑定的线程（binding）可用 → `bound`；
/// 2. 否则读调用方的 `other_preference.artifact_comment_destination`：
///    - `creator` → 生成该制品的 agent 线程可用 → `creator`；
///    - `beside` → `?beside=` 那条对话可用 → `beside`；
///    - `new` / 偏好对不上 / 目标不可用 → `new`（在该制品工作区新建）。
///
/// 线程"可用"= 属于调用方、未软删、且在该制品工作区或调用方 Home；不可用的
/// 线程不泄露（`bound` / `beside` / `creator` 返回 null），也不参与默认。
pub async fn list_destinations(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw): AxumPath<String>,
    Query(query): Query<DestinationsQuery>,
) -> Result<Json<DestinationsView>, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    let artifact = load_artifact(&state, artifact_id).await?;

    let bound = match artifact.bound_thread_id {
        Some(thread_id) => destination_thread(
            &state,
            &principal,
            &artifact,
            ThreadId::from_uuid(thread_id),
        )
        .await?
        .filter(|thread| thread.usable),
        None => None,
    };
    let beside = match query.beside.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => {
            let thread_id = raw
                .parse::<ThreadId>()
                .map_err(|_| ArtifactError::BadRequest("beside 不是合法 UUID".to_owned()))?;
            destination_thread(&state, &principal, &artifact, thread_id)
                .await?
                .filter(|thread| thread.usable)
        }
        _ => None,
    };
    let creator = match artifact.origin_thread_id {
        Some(thread_id) => destination_thread(
            &state,
            &principal,
            &artifact,
            ThreadId::from_uuid(thread_id),
        )
        .await?
        .filter(|thread| thread.usable),
        None => None,
    };

    let preference = destination_preference(&state, &principal.user_id).await?;
    let (rule, default_thread): (&'static str, Option<DestinationThreadView>) =
        if let Some(thread) = bound.clone() {
            ("bound", Some(thread))
        } else {
            match preference {
                DestinationPreference::Creator => match (creator.clone(), beside.clone()) {
                    (Some(thread), _) => ("creator", Some(thread)),
                    (None, Some(thread)) => ("beside", Some(thread)),
                    (None, None) => ("new", None),
                },
                DestinationPreference::Beside => match beside.clone() {
                    Some(thread) => ("beside", Some(thread)),
                    None => ("new", None),
                },
                DestinationPreference::New => ("new", None),
            }
        };

    // 候选列表：默认目标在前，其余可用目标去重（旧契约的 `destinations` 键）。
    let mut destinations: Vec<DestinationThreadView> = Vec::new();
    for thread in [
        default_thread.clone(),
        bound.clone(),
        beside.clone(),
        creator.clone(),
    ]
    .into_iter()
    .flatten()
    {
        if !destinations
            .iter()
            .any(|existing| existing.thread_id == thread.thread_id)
        {
            destinations.push(thread);
        }
    }
    let configured = !destinations.is_empty();
    let workspace_id = default_thread
        .as_ref()
        .map_or(artifact.workspace_id, |thread| thread.workspace_id);
    let default = DefaultDestinationView {
        rule: if default_thread.is_some() {
            rule
        } else {
            "new"
        },
        thread: default_thread,
        workspace_id,
    };

    Ok(Json(DestinationsView {
        artifact_id,
        configured,
        destinations,
        default,
        bound,
        beside,
        creator,
    }))
}

/// `artifact_comment_destination` 的三个取值（前端 `CommentDestination`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DestinationPreference {
    Beside,
    Creator,
    New,
}

/// 读调用方的评论目标偏好。缺省 / 非法值一律按 `beside`（与前端
/// `readCommentDestination` 同一口径）；偏好读失败不拦目的地接口，降级为
/// `beside` 并记一条 warn——设置是"锦上添花"，不该让文件面板打不开。
async fn destination_preference(
    state: &AppState,
    user_id: &str,
) -> Result<DestinationPreference, ArtifactError> {
    let preferences = match state.stores.user.get_preferences(user_id).await {
        Ok(preferences) => preferences,
        Err(err) => {
            tracing::warn!(%user_id, error = %err, "读取评论目标偏好失败，按 beside 处理");
            serde_json::Value::Null
        }
    };
    let raw = preferences
        .pointer("/other_preference/artifact_comment_destination")
        .and_then(serde_json::Value::as_str);
    Ok(match raw {
        Some("creator") => DestinationPreference::Creator,
        Some("new") => DestinationPreference::New,
        _ => DestinationPreference::Beside,
    })
}

/// 解析一条线程作为评论目标。
///
/// 返回 `None` = 不存在 / 已软删 / 不是调用方的（不泄露存在性）。
async fn destination_thread(
    state: &AppState,
    principal: &Principal,
    artifact: &Artifact,
    thread_id: ThreadId,
) -> Result<Option<DestinationThreadView>, ArtifactError> {
    let Some(thread) = state.stores.thread.load_thread(thread_id).await? else {
        return Ok(None);
    };
    if state.stores.thread.deleted(thread_id).await? {
        return Ok(None);
    }
    if state.stores.thread.owner(thread_id).await?.as_deref() != Some(principal.user_id.as_str()) {
        return Ok(None);
    }
    Ok(Some(
        destination_thread_view(state, principal, artifact, &thread).await?,
    ))
}

/// 线程视图：`usable` / `home` 的判定在这里（不查归属——调用方负责）。
async fn destination_thread_view(
    state: &AppState,
    principal: &Principal,
    artifact: &Artifact,
    thread: &Thread,
) -> Result<DestinationThreadView, ArtifactError> {
    let workspace = state.stores.workspace.get(thread.workspace_id).await?;
    let home = workspace.is_some_and(|workspace| {
        workspace.owner_id == principal.user_id
            && crate::bot_resolver::is_home_workspace(&workspace)
    });
    let usable = thread.workspace_id.as_uuid() == artifact.workspace_id || home;
    Ok(DestinationThreadView {
        thread_id: thread.id.as_uuid(),
        title: thread.title.clone(),
        workspace_id: thread.workspace_id.as_uuid(),
        usable,
        home,
    })
}

/// 授权有效期：默认 1 小时，最小 1 分钟、最大 30 天。
const DEFAULT_GRANT_SECONDS: i64 = 60 * 60;
const MIN_GRANT_SECONDS: i64 = 60;
const MAX_GRANT_SECONDS: i64 = 30 * 24 * 60 * 60;

/// `POST /artifacts/{id}/grant`
///
/// 发一个**只读、带过期**的访问码；`user_id` 可选（给了就绑到该用户，
/// 用户不存在 404）。同一目标重复授权幂等：返回第一次那把码（200 而不是 201）。
pub async fn create_grant(
    State(state): State<AppState>,
    _principal: Principal,
    AxumPath(raw): AxumPath<String>,
    body: Option<Json<GrantBody>>,
) -> Result<Response, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    load_artifact(&state, artifact_id).await?;
    let body = body.map(|Json(body)| body).unwrap_or_default();

    if let Some(permission) = body.permission.as_deref()
        && permission != "read"
    {
        return Err(ArtifactError::GrantReadOnly);
    }
    let expires_in = body.expires_in.unwrap_or(DEFAULT_GRANT_SECONDS);
    if !(MIN_GRANT_SECONDS..=MAX_GRANT_SECONDS).contains(&expires_in) {
        return Err(ArtifactError::GrantExpiry);
    }
    if let Some(user_id) = body.user_id.as_deref()
        && state.stores.user.get(user_id).await?.is_none()
    {
        return Err(ArtifactError::UserNotFound(user_id.to_owned()));
    }

    let expires_at =
        (Utc::now() + Duration::seconds(expires_in)).to_rfc3339_opts(SecondsFormat::Micros, true);
    let (grant, created) = state
        .stores
        .artifact
        .grant(
            artifact_id,
            body.user_id.as_deref(),
            generate_share_code(),
            expires_at,
        )
        .await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(GrantView::of(&grant))).into_response())
}

/// `POST /artifacts/{id}/left-out`
///
/// 最近一次发布**排除**了哪些文件、为什么（`.agents/`、单文件超限、二进制）。
/// 从未发布过时 `version_seq` 为 null、列表为空——不猜当前目录。
pub async fn list_left_out(
    State(state): State<AppState>,
    _principal: Principal,
    AxumPath(raw): AxumPath<String>,
) -> Result<Json<LeftOutView>, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    let artifact = load_artifact(&state, artifact_id).await?;
    let (version_seq, left_out) = if artifact.latest_seq > 0 {
        let files = state
            .stores
            .artifact
            .left_out(artifact_id, artifact.latest_seq)
            .await?;
        (Some(artifact.latest_seq), files)
    } else {
        (None, Vec::new())
    };
    Ok(Json(LeftOutView {
        artifact_id,
        version_seq,
        left_out: left_out.iter().map(LeftOutFileView::of).collect(),
    }))
}

/// `POST /artifacts/{id}/status`
///
/// v1 发布是同步的：版本在 = `ready`，版本缺失 = `failed`（`version_missing`）；
/// `building` 只为将来的异步发布保留，v1 永不返回。
pub async fn get_status(
    State(state): State<AppState>,
    _principal: Principal,
    AxumPath(raw): AxumPath<String>,
) -> Result<Json<ArtifactStatusView>, ArtifactError> {
    let artifact_id = parse_uuid(&raw, "artifact_id")?;
    let artifact = load_artifact(&state, artifact_id).await?;
    let version = state.stores.artifact.latest_version(artifact_id).await?;
    Ok(Json(match version {
        Some(version) => ArtifactStatusView {
            state: "ready",
            updated_at: version.published_at.clone(),
            version: Some(VersionView::of(&version)),
            error: None,
        },
        None => ArtifactStatusView {
            state: "failed",
            version: None,
            error: Some("version_missing"),
            updated_at: artifact.updated_at,
        },
    }))
}

/// `GET /artifacts/threads/{thread_id}/queued-comments?after=&limit=`
///
/// 该线程绑定的制品上、当前用户还没读的评论，按创建时间升序。`after` 是上一页
/// 返回的 `next_after`（RFC 3339）；线程不存在或不属于调用方一律 404。
pub async fn list_queued_comments(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw_thread): AxumPath<String>,
    Query(query): Query<QueuedCommentsQuery>,
) -> Result<Json<QueuedCommentsView>, ArtifactError> {
    let thread_id = raw_thread
        .parse::<ThreadId>()
        .map_err(|_| ArtifactError::ThreadNotFound)?;
    if state.stores.thread.owner(thread_id).await?.as_deref() != Some(&principal.user_id) {
        return Err(ArtifactError::ThreadNotFound);
    }

    let limit = query.limit.unwrap_or(20).clamp(1, 200);
    let after = match query.after.as_deref() {
        Some(raw) if !raw.is_empty() => {
            DateTime::parse_from_rfc3339(raw).map_err(|_| ArtifactError::InvalidAfter)?;
            Some(raw.to_owned())
        }
        _ => None,
    };

    // 队列口径只有一个：`delivery = queued` 且没读过（见 `ArtifactStore::queued_comments`）。
    // 起跑时领评论走的是同一个口径（`deliver_queued_comments`），所以"这里看到的"
    // 与"下一次 send 真带走的"是同一批。
    let comments = state
        .stores
        .artifact
        .queued_comments(thread_id, &principal.user_id, after.as_deref(), limit)
        .await?;
    let mut items: Vec<(ArtifactComment, Artifact)> = Vec::with_capacity(comments.len());
    let mut seen: std::collections::HashMap<Uuid, Artifact> = std::collections::HashMap::new();
    for comment in comments {
        let artifact = if let Some(artifact) = seen.get(&comment.artifact_id) {
            artifact.clone()
        } else {
            // 制品可能已删除：那条评论不出现（不编造路径）。
            let Ok(artifact) = state.stores.artifact.get(comment.artifact_id).await else {
                continue;
            };
            seen.insert(comment.artifact_id, artifact.clone());
            artifact
        };
        items.push((comment, artifact));
    }
    let messages: Vec<ArtifactCommentMessage> = if items.is_empty() {
        Vec::new()
    } else {
        let mut messages = Vec::new();
        for artifact_id in seen.keys() {
            messages.extend(state.stores.artifact.comment_messages(*artifact_id).await?);
        }
        messages
    };
    items.sort_by(|(left, _), (right, _)| {
        left.created_at
            .cmp(&right.created_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    items.truncate(limit);

    let next_after = if items.len() == limit {
        items.last().map(|(comment, _)| comment.created_at.clone())
    } else {
        None
    };
    let comments = items
        .iter()
        .map(|(comment, artifact)| QueuedCommentView {
            comment: CommentView::with_messages(
                comment,
                messages
                    .iter()
                    .filter(|message| message.comment_id == comment.id),
            ),
            workspace_id: artifact.workspace_id,
            artifact_path: artifact.path.clone(),
            artifact_name: artifact.name.clone(),
        })
        .collect();
    Ok(Json(QueuedCommentsView {
        comments,
        next_after,
    }))
}

/// 写 binding 前的校验：线程必须存在、属于调用方、未软删，并且可用作评论目标。
///
/// 不存在 / 别人的 / 已删 → 404 `thread_not_found`（不泄露存在性）；存在但不在
/// 该制品工作区、也不在调用方 Home → 409 `destination_unavailable`。
async fn ensure_destination_thread(
    state: &AppState,
    principal: &Principal,
    artifact: &Artifact,
    thread_id: ThreadId,
) -> Result<(), ArtifactError> {
    let view = destination_thread(state, principal, artifact, thread_id)
        .await?
        .ok_or(ArtifactError::ThreadNotFound)?;
    if !view.usable {
        return Err(ArtifactError::DestinationUnavailable);
    }
    Ok(())
}

/// `POST /comments` 省略 `delivery` / `thread_id` 时的默认目标（issue #239）。
///
/// 优先 binding；否则按调用方偏好 `creator`（生成该制品的线程）排队。`beside`
/// 无法在 create 请求里表达（前端把选中线程放在显式的 `thread_id` 里），所以
/// 这一支落到旧口径（不写线程，发送时按 binding 领取）。偏好 `new` 同理。
async fn default_comment_delivery(
    state: &AppState,
    principal: &Principal,
    artifact: &Artifact,
) -> Result<(CommentDelivery, Option<ThreadId>), ArtifactError> {
    if let Some(thread_id) = artifact.bound_thread_id {
        let thread_id = ThreadId::from_uuid(thread_id);
        if destination_thread(state, principal, artifact, thread_id)
            .await?
            .is_some_and(|thread| thread.usable)
        {
            return Ok((CommentDelivery::Queued, Some(thread_id)));
        }
    }
    if destination_preference(state, &principal.user_id).await? == DestinationPreference::Creator
        && let Some(thread_id) = artifact.origin_thread_id
    {
        let thread_id = ThreadId::from_uuid(thread_id);
        if destination_thread(state, principal, artifact, thread_id)
            .await?
            .is_some_and(|thread| thread.usable)
        {
            return Ok((CommentDelivery::Queued, Some(thread_id)));
        }
    }
    Ok((CommentDelivery::Queued, None))
}

/// 写评论前的归属校验：这条评论要落在**调用方自己的工作区**的制品上。
///
/// 为什么放在评论写侧而不是锚点校验里：评论正文会进模型上下文（排队投递），
/// 谁能写评论就等于谁能往那个工作区的对话里塞话。读侧一直是"知道 id 就能读"
/// （分享码/授权链另算），写侧没有理由更宽。
///
/// 工作区行不存在时**只在 dev** 放行：测试与迁移脚本会直接 `artifact.create`
/// 造种子行（没有 workspace 行）；生产里工作区行缺失说明制品是孤儿数据，
/// 这时没有可判定的归属方，一律按不存在处理（不给"孤儿制品谁都能写"开后门）。
async fn ensure_artifact_writer(
    state: &AppState,
    principal: &Principal,
    artifact: &Artifact,
) -> Result<(), ArtifactError> {
    let workspace_id = roostbot_core::WorkspaceId::from_uuid(artifact.workspace_id);
    let Some(workspace) = state.stores.workspace.get(workspace_id).await? else {
        if state.settings.env == roostbot_core::Env::Dev {
            return Ok(());
        }
        return Err(ArtifactError::NotFound(artifact.id.to_string()));
    };
    if workspace.owner_id == principal.user_id {
        return Ok(());
    }
    // 不区分"不存在"与"不属于你"：与读侧一致，不泄露存在性。
    Err(ArtifactError::NotFound(artifact.id.to_string()))
}

/// 解析请求里的 `anchor`：7 种 kind 的形状 + 校验都在
/// [`roostbot_store::CommentAnchor`]，这里只负责把失败转成 400 `invalid_anchor`。
fn parse_anchor(raw: Option<&serde_json::Value>) -> Result<Option<CommentAnchor>, ArtifactError> {
    raw.map(|value| CommentAnchor::from_json(value).map_err(ArtifactError::InvalidAnchor))
        .transpose()
}

/// 解析 `delivery` / `thread_id`（issue #198 的投递去向）。
///
/// 规则（对齐前端 `holdFields` 与 `UpdateArtifactCommentRequest`）：
/// - 省略 `delivery` 且省略 `thread_id` = `queued`（**旧行为**：未读评论都在队列里，
///   具体线程沿用制品的绑定）；
/// - 给了 `thread_id` = 排到那个线程（`queued`），线程必须是调用方自己的，
///   否则 404 `thread_not_found`（不泄露存在性）；
/// - `delivery = note` = 留在文件上，`thread_id` 一并清空；
/// - `delivery = sent` 只有服务端能置，客户端给了就是 400 `invalid_delivery`。
async fn parse_delivery(
    state: &AppState,
    principal: &Principal,
    delivery: Option<&str>,
    thread_id: Option<&str>,
) -> Result<(CommentDelivery, Option<ThreadId>), ArtifactError> {
    let delivery = match delivery.map(str::trim).filter(|raw| !raw.is_empty()) {
        Some("note") => CommentDelivery::Note,
        // `sent` 是服务端注入后置的状态，客户端不能自己宣布"已经送过了"。
        Some("sent") => return Err(ArtifactError::InvalidDelivery),
        Some("queued") | None => CommentDelivery::Queued,
        Some(_) => return Err(ArtifactError::InvalidDelivery),
    };
    let thread_id = match thread_id.map(str::trim).filter(|raw| !raw.is_empty()) {
        Some(raw) => Some(
            raw.parse::<ThreadId>()
                .map_err(|_| ArtifactError::ThreadNotFound)?,
        ),
        None => None,
    };
    if delivery == CommentDelivery::Note {
        if thread_id.is_some() {
            return Err(ArtifactError::InvalidDelivery);
        }
        return Ok((delivery, None));
    }
    let Some(thread_id) = thread_id else {
        return Ok((delivery, None));
    };
    if state.stores.thread.owner(thread_id).await?.as_deref() != Some(principal.user_id.as_str()) {
        return Err(ArtifactError::ThreadNotFound);
    }
    Ok((delivery, Some(thread_id)))
}

/// 读一条评论的全部消息（更新/删除/回复都返回"整条评论"）。
async fn comment_view(
    state: &AppState,
    comment: &ArtifactComment,
) -> Result<CommentView, ArtifactError> {
    let messages = state
        .stores
        .artifact
        .comment_messages(comment.artifact_id)
        .await?;
    Ok(CommentView::with_messages(
        comment,
        messages
            .iter()
            .filter(|message| message.comment_id == comment.id),
    ))
}

async fn owned_open_comment(
    state: &AppState,
    principal: &Principal,
    artifact_id: Uuid,
    comment_id: Uuid,
) -> Result<ArtifactComment, ArtifactError> {
    let artifact = load_artifact(state, artifact_id).await?;
    ensure_artifact_writer(state, principal, &artifact).await?;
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

/// `GET /api/v1/workspaces/{workspace_id}/artifacts[?path=]`
///
/// 前端 `findArtifact` 读 `{artifact}`（没有记录时 `artifact: null`），所以
/// 带 `?path=` 时返回这个信封；不带 `?path=` 时保留旧的全量列表（数组），
/// 供已有的工作区面板 / 测试继续使用。两条分支的归属校验都走 `workspace_for`：
/// 别人的工作区一律 404。
pub async fn list_workspace_artifacts(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw): AxumPath<String>,
    Query(query): Query<WorkspaceArtifactsQuery>,
) -> Result<Json<serde_json::Value>, ArtifactError> {
    let workspace = workspace_for(&state, &principal, &raw).await?;
    let artifacts = state
        .stores
        .artifact
        .list_by_workspace(workspace.id.as_uuid())
        .await?;
    if let Some(raw_path) = query.path {
        let path = normalize_relative(&raw_path)?;
        let found = artifacts
            .iter()
            .find(|artifact| artifact.path == path)
            .cloned();
        let artifact = match found {
            Some(artifact) => serde_json::to_value(view(&state, &principal, artifact).await?)
                .map_err(|err| ArtifactError::Internal(err.to_string()))?,
            None => serde_json::Value::Null,
        };
        return Ok(Json(json!({ "artifact": artifact })));
    }
    let mut views = Vec::with_capacity(artifacts.len());
    for artifact in artifacts {
        views.push(view(&state, &principal, artifact).await?);
    }
    Ok(Json(json!(views)))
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
    let view = publish_workspace_path(
        &state, &principal, &workspace, &body.path, body.title, body.label, None, None,
    )
    .await?;
    let location = format!("/api/v1/artifacts/{}", view.id);
    let mut response = (StatusCode::CREATED, Json(view)).into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(&location)
            .map_err(|_| ArtifactError::Internal("Content-Location 头非法".to_owned()))?,
    );
    Ok(response)
}

/// 从工作区路径发布的服务函数：**HTTP 面与 agent 工具共用这一份**。
///
/// 同一 `(workspace, path)` 已有制品就复用（版本历史连续），否则新建；
/// 之后统一走 [`publish_artifact`]（快照 / 版本 / 分享码只有一份实现）。
///
/// `name` 只在新建制品时使用（省略 = 路径最后一段）；已有制品保留原名，
/// 与"发布不重命名"的语义一致。`origin_thread_id` 是 "生成该制品的 agent 线程"
/// （issue #239 的 `creator` 目的地）：HTTP 工作区发布没有线程上下文传 `None`；
/// 已有记录没有来源时补写一次，**不改写**更早的来源。
pub(crate) async fn publish_workspace_path(
    state: &AppState,
    principal: &Principal,
    workspace: &Workspace,
    raw_path: &str,
    title: Option<String>,
    label: Option<String>,
    name: Option<&str>,
    origin_thread_id: Option<ThreadId>,
) -> Result<ArtifactView, ArtifactError> {
    let path = normalize_relative(raw_path)?;

    let existing = state
        .stores
        .artifact
        .list_by_workspace(workspace.id.as_uuid())
        .await?
        .into_iter()
        .find(|artifact| artifact.path == path);
    let artifact = if let Some(artifact) = existing {
        match origin_thread_id {
            Some(thread_id) if artifact.origin_thread_id.is_none() => {
                state
                    .stores
                    .artifact
                    .set_origin_thread(artifact.id, thread_id)
                    .await?
            }
            _ => artifact,
        }
    } else {
        let name = name
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map_or_else(
                || path.rsplit('/').next().unwrap_or(path.as_str()).to_owned(),
                str::to_owned,
            );
        let artifact = NewArtifact {
            id: Uuid::now_v7(),
            workspace_id: workspace.id.as_uuid(),
            path,
            name,
            title,
            label,
            keep_updated: true,
            origin_thread_id: origin_thread_id.map(|thread_id| thread_id.as_uuid()),
        };
        state.stores.artifact.create(artifact).await?
    };

    publish_artifact(state, principal, artifact).await
}

#[cfg(test)]
mod tests {
    use super::parse_timestamp;

    #[test]
    fn parses_both_rfc3339_and_postgres_text_timestamps() {
        // 内存实现（UTC，RFC 3339）。
        assert!(parse_timestamp("2026-11-27T03:32:41.123456Z").is_some());
        // PG 的 `timestamptz::text`：空格分隔、两位时区。
        assert!(parse_timestamp("2026-11-27 03:32:41.123456+00").is_some());
        assert!(parse_timestamp("2026-11-27 03:32:41+08").is_some());
        assert!(parse_timestamp("not-a-time").is_none());
    }
}
