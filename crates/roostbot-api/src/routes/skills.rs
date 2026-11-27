//! 技能：`/api/v1/skills/*`（用户级）与 `/api/v1/workspaces/{id}/skills/*`（工作区级）。
//!
//! 两层作用域与记忆一致：用户级跨工作区，工作区级只属于那间工作区；同名时
//! **工作区级覆盖用户级**（挂载点 `.agents/skills/` 的合并规则，见 `SkillFs`）。
//!
//! 边界：
//! - 内容存数据库（`0013_memory_skills.sql`），`.agents/skills` 是只读投影；
//! - 名字在作用域内大小写不敏感唯一（部分唯一索引），重复 409；
//! - 容量：单条 64 KiB、单作用域 100 条 / 总计 1 MiB，超限 413 `skill_limit_exceeded`；
//! - `POST /skills/{name}/move` 按批次 08 的规格**v1 暂缓**，显式 501（不是假装成功）。

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::Method;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use roostbot_core::WorkspaceId;
use roostbot_store::{
    MAX_SKILL_BYTES, MAX_SKILL_DESCRIPTION_CHARS, MAX_SKILL_NAME_CHARS, MAX_SKILLS_PER_SCOPE,
    MAX_SKILLS_TOTAL_BYTES, NewSkill, SkillLimits, SkillPatch, SkillRecord, SkillStoreError,
};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::workspaces::workspace_for;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/skills", || get(list)),
    route(Method::POST, "/api/v1/skills", || post(create)),
    // 静态段写在参数段之前：`limits` 不能被当成一个技能名。
    route(Method::GET, "/api/v1/skills/limits", || get(limits)),
    route(Method::GET, "/api/v1/skills/{name}/content", || {
        get(content)
    }),
    route(Method::PATCH, "/api/v1/skills/{name}", || patch(update)),
    route(Method::DELETE, "/api/v1/skills/{name}", || delete(remove)),
    route(Method::POST, "/api/v1/skills/{name}/move", || {
        post(move_skill)
    }),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/skills",
        || post(create_workspace),
    ),
    route(
        Method::PATCH,
        "/api/v1/workspaces/{workspace_id}/skills/{name}",
        || patch(update_workspace),
    ),
    route(
        Method::DELETE,
        "/api/v1/workspaces/{workspace_id}/skills/{name}",
        || delete(remove_workspace),
    ),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

#[derive(Debug, Deserialize)]
pub struct CreateBody {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub content: String,
}

/// PATCH 的语义：**省略 = 不动**，`null = 清空**（双层 Option 才能区分）。
#[derive(Debug, Default, Deserialize)]
pub struct UpdateBody {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub description: Option<Option<String>>,
    #[serde(default)]
    pub content: Option<String>,
}

/// 把 JSON 里的 `null` 解码成 `Some(None)`（"改成空"），字段缺失才是 `None`（"不动"）。
///
/// 直接用 `Option<Option<T>>` 不行：serde 对最外层 `Option` 的 `null` 一律给 `None`，
/// 分不出"清空"与"没传"。
#[allow(clippy::option_option)] // 三态正是重点：缺失 / null / 有值
fn double_option<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

// ---------------------------------------------------------------- 形状与校验

fn skill_json(record: &SkillRecord, scope: &str) -> Value {
    json!({
        "name": record.name,
        "scope": scope,
        "description": record.description,
        "size_bytes": record.content.len(),
        "created_at": record.created_at,
        "updated_at": record.updated_at,
    })
}

fn scope_name(workspace_id: Option<WorkspaceId>) -> &'static str {
    if workspace_id.is_some() {
        "workspace"
    } else {
        "user"
    }
}

fn map_skill_error(err: SkillStoreError) -> ApiError {
    match err {
        SkillStoreError::NotFound(name) => ApiError::not_found_with(json!({
            "code": "skill_not_found",
            "name": name,
        })),
        SkillStoreError::Conflict(name) => ApiError::conflict_with(json!({
            "code": "skill_exists",
            "name": name,
        })),
        SkillStoreError::Unavailable(message) => {
            tracing::error!(error = %message, "技能存储不可用");
            ApiError::service_unavailable_with(json!({
                "code": "skill_store_unavailable",
                "message": message,
            }))
        }
    }
}

/// 技能名会变成 `.agents/skills/<name>/SKILL.md` 的路径段，所以只允许安全字符。
fn normalize_name(raw: &str) -> Result<String, ApiError> {
    let name = raw.trim();
    let invalid = |reason: &str| {
        ApiError::bad_request_with(json!({
            "code": "skill_name_invalid",
            "reason": reason,
        }))
    };
    if name.is_empty() {
        return Err(invalid("name 不能为空"));
    }
    if name.chars().count() > MAX_SKILL_NAME_CHARS {
        return Err(invalid("name 过长"));
    }
    if name == "." || name == ".." {
        return Err(invalid("name 不能是 . 或 .."));
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
    {
        return Err(invalid("name 只允许字母、数字与 . - _"));
    }
    Ok(name.to_owned())
}

fn normalize_description(raw: Option<String>) -> Result<Option<String>, ApiError> {
    let Some(text) = raw else {
        return Ok(None);
    };
    let text = text.trim().to_owned();
    if text.is_empty() {
        return Ok(None);
    }
    if text.chars().count() > MAX_SKILL_DESCRIPTION_CHARS {
        return Err(ApiError::bad_request_with(json!({
            "code": "skill_description_invalid",
            "reason": format!("description 超过 {MAX_SKILL_DESCRIPTION_CHARS} 个字符"),
        })));
    }
    Ok(Some(text))
}

fn ensure_content_size(content: &str, scope: Option<WorkspaceId>) -> Result<(), ApiError> {
    if content.len() as u64 > MAX_SKILL_BYTES {
        return Err(ApiError::payload_too_large_with(json!({
            "code": "skill_limit_exceeded",
            "scope": scope_name(scope),
            "reason": "content_too_large",
            "limit_bytes": MAX_SKILL_BYTES,
            "size_bytes": content.len(),
        })));
    }
    Ok(())
}

/// 容量检查：数量按"新增一条"算，字节按"替换掉同名旧内容后的净增量"算。
///
/// 应用层检查（没有对应的数据库约束），因此是**尽力而为**：并发创建可能同时通过
/// 检查。真正的硬不变量是唯一索引；字节配额宁可变宽松一点，也不能误伤正常写入。
async fn ensure_capacity(
    state: &AppState,
    user_id: &str,
    workspace_id: Option<WorkspaceId>,
    incoming_bytes: u64,
    replacing: Option<&str>,
) -> Result<(), ApiError> {
    let records = state
        .stores
        .skills
        .list(user_id, workspace_id)
        .await
        .map_err(map_skill_error)?;

    let mut others = 0u64;
    let mut bytes = 0u64;
    for record in &records {
        if let Some(name) = replacing
            && record.name.eq_ignore_ascii_case(name)
        {
            // 被替换的那条不计入基线（它的内容会被本次写入覆盖）。
            continue;
        }
        others += 1;
        bytes += record.content.len() as u64;
    }

    if others + 1 > MAX_SKILLS_PER_SCOPE {
        return Err(ApiError::payload_too_large_with(json!({
            "code": "skill_limit_exceeded",
            "scope": scope_name(workspace_id),
            "reason": "too_many_skills",
            "limit": MAX_SKILLS_PER_SCOPE,
            "used": others,
        })));
    }
    if bytes + incoming_bytes > MAX_SKILLS_TOTAL_BYTES {
        return Err(ApiError::payload_too_large_with(json!({
            "code": "skill_limit_exceeded",
            "scope": scope_name(workspace_id),
            "reason": "total_bytes_exceeded",
            "limit_bytes": MAX_SKILLS_TOTAL_BYTES,
            "used_bytes": bytes,
            "incoming_bytes": incoming_bytes,
        })));
    }
    Ok(())
}

// ---------------------------------------------------------------- 用户级

/// `GET /api/v1/skills`
pub async fn list(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let records = state
        .stores
        .skills
        .list(&principal.user_id, None)
        .await
        .map_err(map_skill_error)?;
    let items: Vec<Value> = records
        .iter()
        .map(|record| skill_json(record, "user"))
        .collect();
    Ok(Json(json!({ "scope": "user", "items": items })))
}

/// `POST /api/v1/skills`
pub async fn create(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<CreateBody>,
) -> Result<Response, ApiError> {
    create_in_scope(&state, &principal, None, body, "/api/v1/skills").await
}

/// `PATCH /api/v1/skills/{name}`
pub async fn update(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    Json(body): Json<UpdateBody>,
) -> Result<Json<Value>, ApiError> {
    update_in_scope(&state, &principal, None, &name, body).await
}

/// `DELETE /api/v1/skills/{name}`
pub async fn remove(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<StatusCode, ApiError> {
    remove_in_scope(&state, &principal, None, &name).await
}

/// `GET /api/v1/skills/{name}/content`
pub async fn content(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let record = state
        .stores
        .skills
        .get(&principal.user_id, None, &name)
        .await
        .map_err(map_skill_error)?
        .ok_or_else(|| {
            ApiError::not_found_with(json!({ "code": "skill_not_found", "name": name }))
        })?;
    Ok(Json(json!({
        "name": record.name,
        "scope": "user",
        "content": record.content,
        "size_bytes": record.content.len(),
        "updated_at": record.updated_at,
    })))
}

/// `GET /api/v1/skills/limits`
pub async fn limits(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let records = state
        .stores
        .skills
        .list(&principal.user_id, None)
        .await
        .map_err(map_skill_error)?;
    let used_bytes: u64 = records
        .iter()
        .map(|record| record.content.len() as u64)
        .sum();
    let limits = SkillLimits::default();
    Ok(Json(json!({
        "scope": "user",
        "max_skills_per_scope": limits.max_skills_per_scope,
        "max_skill_bytes": limits.max_skill_bytes,
        "max_total_bytes": limits.max_total_bytes,
        "used": {
            "skills": records.len(),
            "bytes": used_bytes,
        },
    })))
}

/// `POST /api/v1/skills/{name}/move`
///
/// 批次 08 的接口清单把它标成 **⊘ v1 暂缓**：移动要处理两层的同名冲突与
/// `.agents/skills` 的可见性切换，收益低。这里显式 501，前端能区分"没实现"
/// 与"参数错了"，而不是收到一个假的 200。
pub async fn move_skill(
    State(_state): State<AppState>,
    _principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    Err(ApiError::not_implemented_with(json!({
        "code": "skill_move_unsupported",
        "name": name,
        "hint": "v1 暂缓：请在目标作用域重新创建技能，原作用域的可以删除",
    })))
}

// ---------------------------------------------------------------- 工作区级

/// `POST /api/v1/workspaces/{workspace_id}/skills`
pub async fn create_workspace(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Json(body): Json<CreateBody>,
) -> Result<Response, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let location = format!("/api/v1/workspaces/{}/skills", workspace.id);
    create_in_scope(&state, &principal, Some(workspace.id), body, &location).await
}

/// `PATCH /api/v1/workspaces/{workspace_id}/skills/{name}`
pub async fn update_workspace(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((workspace_id, name)): AxumPath<(String, String)>,
    Json(body): Json<UpdateBody>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    update_in_scope(&state, &principal, Some(workspace.id), &name, body).await
}

/// `DELETE /api/v1/workspaces/{workspace_id}/skills/{name}`
pub async fn remove_workspace(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((workspace_id, name)): AxumPath<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    remove_in_scope(&state, &principal, Some(workspace.id), &name).await
}

// ---------------------------------------------------------------- 共用实现

async fn create_in_scope(
    state: &AppState,
    principal: &Principal,
    workspace_id: Option<WorkspaceId>,
    body: CreateBody,
    location_prefix: &str,
) -> Result<Response, ApiError> {
    let name = normalize_name(&body.name)?;
    let description = normalize_description(body.description)?;
    ensure_content_size(&body.content, workspace_id)?;
    // Postgres 里 skills.user_id 有外键；先确保 users 行存在（内存实现是 no-op）。
    state.stores.user.get_or_create(&principal.user_id).await?;
    ensure_capacity(
        state,
        &principal.user_id,
        workspace_id,
        body.content.len() as u64,
        None,
    )
    .await?;

    let record = state
        .stores
        .skills
        .create(NewSkill {
            user_id: principal.user_id.clone(),
            workspace_id,
            name,
            description,
            content: body.content,
            // 手动创建的技能没有插件 provenance。
            source_plugin: None,
        })
        .await
        .map_err(map_skill_error)?;

    let location = format!("{location_prefix}/{}", record.name);
    let mut response = (
        StatusCode::CREATED,
        Json(skill_json(&record, scope_name(workspace_id))),
    )
        .into_response();
    if let Ok(value) = HeaderValue::from_str(&location) {
        response
            .headers_mut()
            .insert(header::CONTENT_LOCATION, value);
    }
    Ok(response)
}

async fn update_in_scope(
    state: &AppState,
    principal: &Principal,
    workspace_id: Option<WorkspaceId>,
    name: &str,
    body: UpdateBody,
) -> Result<Json<Value>, ApiError> {
    let name = normalize_name(name)?;
    let new_name = body.name.as_deref().map(normalize_name).transpose()?;
    let description = body.description.map(normalize_description).transpose()?;
    if let Some(content) = &body.content {
        ensure_content_size(content, workspace_id)?;
        ensure_capacity(
            state,
            &principal.user_id,
            workspace_id,
            content.len() as u64,
            Some(&name),
        )
        .await?;
    }

    let record = state
        .stores
        .skills
        .update(
            &principal.user_id,
            workspace_id,
            &name,
            SkillPatch {
                name: new_name,
                description,
                content: body.content,
            },
        )
        .await
        .map_err(map_skill_error)?;
    Ok(Json(skill_json(&record, scope_name(workspace_id))))
}

async fn remove_in_scope(
    state: &AppState,
    principal: &Principal,
    workspace_id: Option<WorkspaceId>,
    name: &str,
) -> Result<StatusCode, ApiError> {
    let deleted = state
        .stores
        .skills
        .delete(&principal.user_id, workspace_id, name)
        .await
        .map_err(map_skill_error)?;
    if !deleted {
        return Err(ApiError::not_found_with(json!({
            "code": "skill_not_found",
            "name": name,
        })));
    }
    Ok(StatusCode::NO_CONTENT)
}
