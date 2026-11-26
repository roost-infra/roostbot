//! 分享链接（批次 9a）：建 / 列 / 撤销 / 查，按工作区归属。
//!
//! 形状与语义见 `docs/contracts/integrations.md`：
//! - 分享码**复用批次 4 的实现**（[`crate::artifacts::share`]）：8 位 base32、
//!   40 bit 随机源、不可枚举；这里只决定"什么时候生成"，不重新发明编码；
//! - 写路径（建 / 改 / 撤销）必须带 Bearer，且只能动自己的工作区；
//! - 公开读路径在 [`crate::routes::public`]，**匿名**、只读、按 IP 限流。
//!
//! 撤销 = `PATCH {revoked: true}`：`revoked_at` 写库，公开访问每次都读库判定，
//! 所以撤销后**下一次请求就是 404**，不依赖任何缓存过期。

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::Method;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use roostbot_core::ThreadId;
use roostbot_store::{NewShareLink, ShareLink, ShareLinkPatch};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::artifacts::{generate_share_code, is_share_code};
use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::workspaces::workspace_for;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/share-links",
        || post(create_share_link),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/share-links",
        || get(list_share_links),
    ),
    route(
        Method::PATCH,
        "/api/v1/workspaces/{workspace_id}/share-links/{code}",
        || patch(patch_share_link),
    ),
    route(Method::GET, "/api/v1/share-links/{code}", || {
        get(get_share_link)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 单页上限（与 `docs/contracts/api-v1.md` §1 的分页约定一致）。
const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
/// 分享码碰撞重试次数。碰撞概率 2^-40，3 次已经不可能失败。
const CODE_ATTEMPTS: usize = 3;

/// 管理面（带 Bearer）的链接形状。**公开面不吃这个结构**——
/// 公开响应里没有 `workspace_id` / `created_by` 这些内部标识。
#[derive(Debug, Clone, Serialize)]
pub struct ShareLinkView {
    pub code: String,
    /// 匿名访问入口（可直接给前端拼分享页链接）。
    pub url: String,
    pub workspace_id: Uuid,
    pub thread_id: Option<Uuid>,
    pub title: Option<String>,
    pub permissions: [&'static str; 1],
    pub shared_at: String,
    pub revoked: bool,
    pub revoked_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl ShareLinkView {
    fn of(link: &ShareLink) -> Self {
        Self {
            code: link.code.clone(),
            url: format!("/api/v1/public/shared/{}", link.code),
            workspace_id: link.workspace_id,
            thread_id: link.thread_id,
            title: link.title.clone(),
            permissions: link.permissions(),
            shared_at: link.shared_at.clone(),
            revoked: !link.is_active(),
            revoked_at: link.revoked_at.clone(),
            created_at: link.created_at.clone(),
            updated_at: link.updated_at.clone(),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct CreateShareLinkBody {
    /// 分享的对象。省略 = 整个工作区；传了就必须是自己工作区里的线程。
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    /// v1 只允许读：不传 = `["read"]`；传了别的值直接 400。
    #[serde(default)]
    pub permissions: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
pub struct PatchShareLinkBody {
    /// 省略 = 不改；空字符串 = 清空标题。
    #[serde(default)]
    pub title: Option<String>,
    /// `true` = 撤销（立即失效）；`false` = 恢复。
    #[serde(default)]
    pub revoked: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    pub limit: Option<u32>,
}

fn normalize_limit(raw: Option<u32>) -> usize {
    let limit = raw
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(DEFAULT_LIMIT);
    limit.clamp(1, MAX_LIMIT)
}

/// 校验分享码格式：格式不对直接 404，不查库（避免被拿来当存在性探针）。
fn require_share_code(raw: &str) -> Result<(), ApiError> {
    if is_share_code(raw) {
        Ok(())
    } else {
        Err(ApiError::NotFound("分享链接不存在".to_owned()))
    }
}

fn parse_thread_id(raw: &str) -> Result<Uuid, ApiError> {
    let thread_id = raw
        .parse::<ThreadId>()
        .map_err(|_| ApiError::BadRequest("thread_id 不是合法 UUID".to_owned()))?;
    Ok(thread_id.as_uuid())
}

async fn owned_link(
    state: &AppState,
    principal: &Principal,
    workspace_id_raw: &str,
    code: &str,
) -> Result<ShareLink, ApiError> {
    let workspace = workspace_for(state, principal, workspace_id_raw).await?;
    require_share_code(code)?;
    let Some(link) = state.stores.share_links.get(code).await? else {
        return Err(ApiError::NotFound("分享链接不存在".to_owned()));
    };
    // 链接挂在别的工作区：对当前用户一律 404（不泄露存在性）。
    if link.workspace_id != workspace.id.as_uuid() {
        return Err(ApiError::NotFound("分享链接不存在".to_owned()));
    }
    Ok(link)
}

// ---------------------------------------------------------------- 建

pub async fn create_share_link(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw_workspace): AxumPath<String>,
    Json(body): Json<CreateShareLinkBody>,
) -> Result<Response, ApiError> {
    let workspace = workspace_for(&state, &principal, &raw_workspace).await?;

    if let Some(permissions) = body.permissions.as_deref() {
        let read_only = permissions.len() == 1 && permissions[0].eq_ignore_ascii_case("read");
        if !read_only {
            return Err(ApiError::BadRequest(
                "permissions 只允许 [\"read\"]：匿名分享不开放写操作".to_owned(),
            ));
        }
    }

    let thread_id = match body.thread_id.as_deref() {
        Some(raw) => {
            let thread_uuid = parse_thread_id(raw)?;
            let thread_id = ThreadId::from_uuid(thread_uuid);
            let thread = state
                .stores
                .thread
                .load(thread_id)
                .await?
                .thread
                .ok_or_else(|| ApiError::NotFound("线程不存在".to_owned()))?;
            // 只能分享自己工作区里的线程：否则等于把别人的对话挂成自己的分享。
            if thread.workspace_id.as_uuid() != workspace.id.as_uuid() {
                return Err(ApiError::NotFound("线程不存在".to_owned()));
            }
            if state.stores.thread.owner(thread_id).await?.as_deref() != Some(&principal.user_id) {
                return Err(ApiError::NotFound("线程不存在".to_owned()));
            }
            Some(thread_uuid)
        }
        None => None,
    };

    let title = body.title.map(|value| value.trim().to_owned());
    let title = title.filter(|value| !value.is_empty());

    for _ in 0..CODE_ATTEMPTS {
        let code = generate_share_code();
        let new = NewShareLink {
            code,
            workspace_id: workspace.id.as_uuid(),
            thread_id,
            created_by: principal.user_id.clone(),
            title: title.clone(),
        };
        match state.stores.share_links.create(new).await {
            Ok(link) => {
                let location = format!("/api/v1/share-links/{}", link.code);
                let location = HeaderValue::from_str(&location)
                    .map_err(|_| ApiError::Internal("Content-Location 头非法".to_owned()))?;
                return Ok((
                    StatusCode::CREATED,
                    [(header::CONTENT_LOCATION, location)],
                    Json(ShareLinkView::of(&link)),
                )
                    .into_response());
            }
            // 唯一约束冲突（2^-40）：换一个码重试。
            Err(roostbot_store::StoreError::Conflict(_)) => {}
            Err(err) => return Err(err.into()),
        }
    }
    Err(ApiError::Conflict("分享码连续冲突，请稍后重试".to_owned()))
}

// ---------------------------------------------------------------- 列 / 查

pub async fn list_share_links(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw_workspace): AxumPath<String>,
    Query(query): Query<ListQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &raw_workspace).await?;
    let links = state
        .stores
        .share_links
        .list(workspace.id.as_uuid(), normalize_limit(query.limit))
        .await?;
    let views: Vec<ShareLinkView> = links.iter().map(ShareLinkView::of).collect();
    Ok(Json(json!({
        "share_links": views,
        "next_cursor": serde_json::Value::Null,
    })))
}

pub async fn get_share_link(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(code): AxumPath<String>,
) -> Result<Json<ShareLinkView>, ApiError> {
    require_share_code(&code)?;
    let Some(link) = state.stores.share_links.get(&code).await? else {
        return Err(ApiError::NotFound("分享链接不存在".to_owned()));
    };
    // 归属由工作区判定：能被工作区属主看到，才算他的链接。
    workspace_for(&state, &principal, &link.workspace_id.to_string()).await?;
    Ok(Json(ShareLinkView::of(&link)))
}

// ---------------------------------------------------------------- 撤销 / 改名

pub async fn patch_share_link(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_workspace, code)): AxumPath<(String, String)>,
    Json(body): Json<PatchShareLinkBody>,
) -> Result<Json<ShareLinkView>, ApiError> {
    owned_link(&state, &principal, &raw_workspace, &code).await?;
    let title = body.title.map(|value| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    });
    let patch = ShareLinkPatch {
        title,
        revoked: body.revoked,
    };
    let updated = state
        .stores
        .share_links
        .update(&code, patch)
        .await?
        .ok_or_else(|| ApiError::NotFound("分享链接不存在".to_owned()))?;
    Ok(Json(ShareLinkView::of(&updated)))
}
