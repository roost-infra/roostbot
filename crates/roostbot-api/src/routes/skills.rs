//! 技能：`/api/v1/skills/*`（用户级）与 `/api/v1/workspaces/{id}/skills/*`（工作区级）。
//!
//! 两层作用域与记忆一致：用户级跨工作区，工作区级只属于那间工作区；同名时
//! **工作区级覆盖用户级**（物化与挂载点的合并规则，见 `skills_sync`）。
//!
//! 边界（T7a 起）：
//! - 真相在 DB：一行技能 = 一整棵目录（`files jsonb`，path → text，上限 64 文件 / 1 MiB）；
//!   旧的单条 `content` 保留兼容，`files` 为空时回退；
//! - 名字在作用域内大小写不敏感唯一，斜杠命令 `command` 同样唯一，重复 409；
//! - `POST /skills` 接受 **JSON**（`content` 或 `files`）与 **multipart zip**；
//!   `GET /skills/{name}/content` 返回整棵文件树；`POST /skills/{name}/move` 改名 / 换 scope；
//! - 物化产物在 `.agents/skills/`：`POST /workspaces/{id}/skills/sync` 显式触发，
//!   每回合开始也会自动跑一次（见 `conversation::sync_session_system`）。agent 在沙箱里
//!   自装的技能在这条路径上**只被发现、永不删除**（`skills_sync::is_agent_installed`）。

use std::collections::{BTreeMap, HashSet};
use std::io::{Cursor, Read as _};

use axum::Json;
use axum::body::Body;
use axum::extract::multipart::Multipart;
use axum::extract::{FromRequest, Path as AxumPath, Query, Request, State};
use axum::http::Method;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use roostbot_core::WorkspaceId;
use roostbot_store::{
    DEFAULT_ENTRY_PATH, MAX_SKILL_DESCRIPTION_CHARS, MAX_SKILL_ENTRY_BYTES, MAX_SKILL_FILE_BYTES,
    MAX_SKILL_FILES, MAX_SKILL_NAME_CHARS, MAX_SKILL_UPLOAD_BYTES, MAX_SKILLS_PER_SCOPE,
    MAX_SKILLS_TOTAL_BYTES, NewSkill, SkillLimits, SkillPatch, SkillRecord, SkillStoreError,
};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::workspaces::{ensure_dir, workspace_for};
use crate::routes::{Module, Route, route};
use crate::skills_sync::{
    AgentSkillMeta, SKILLS_LOCK_FILE, SKILLS_MANIFEST_FILE, list_agent_skills,
    normalize_skill_path, parse_frontmatter, sync_workspace_skills,
};
use crate::state::AppState;

/// `all_scopes` 一次可枚举的工作区上限（只做防呆，不翻页）。
const ALL_SCOPES_WORKSPACE_LIMIT: usize = 10_000;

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
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/skills",
        || get(list_workspace),
    ),
    // 物化：把 DB 里的技能同步到 `.agents/skills/`（幂等，返回同步报告）。
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/skills/sync",
        || post(sync_workspace),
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

// ---------------------------------------------------------------- 请求形状

/// JSON 建技能的请求体。`content` 与 `files` 至少给一个，两个都给时以 `files` 为准。
#[derive(Debug, Default, Deserialize)]
pub struct CreateBody {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub files: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub entry_path: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    pub confirmed: Option<bool>,
}

/// PATCH 的语义：**省略 = 不动**，`null = 清空**（双层 Option 才能区分）。
#[derive(Debug, Default, Deserialize)]
pub struct UpdateBody {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub description: Option<Option<String>>,
    /// 单文件正文（旧路径）。与 `files` 同给时 `files` 胜。
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub files: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub entry_path: Option<String>,
    /// `null` = 清空斜杠命令（回到用名字当触发词）。
    #[serde(default, deserialize_with = "double_option")]
    pub command: Option<Option<String>>,
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    pub confirmed: Option<bool>,
    /// 停用 / 启用。停用**不删行**：物化时目录留着、清单里去掉。
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// `POST /skills/{name}/move`：改名与/或换作用域。
///
/// `to_workspace_id: null` = 用户级（跨工作区）；字段**缺失** = 作用域不动。
#[derive(Debug, Default, Deserialize)]
pub struct MoveBody {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub from_workspace_id: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub to_workspace_id: Option<Option<String>>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    /// 带上一间工作区 = 返回**该工作区的合并视图**（工作区级覆盖用户级），
    /// 并附上 agent 自装的技能（`source: "agent"`）。
    #[serde(default)]
    pub workspace_id: Option<String>,
    /// 前端 `useSkills({ includeDisabled })`：默认只回启用的行（斜杠菜单），
    /// 管理视图传 `true` 连停用的一起回。
    #[serde(default)]
    pub include_disabled: bool,
    /// 前端 `useSkills({ allScopes })`：不带 `workspace_id` 时，除用户级行
    /// 再附上该用户所有工作区的行（行上带 `workspace_id`）。Plugins 页用。
    #[serde(default)]
    pub all_scopes: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct ContentQuery {
    pub workspace_id: Option<String>,
}

/// 建技能的归一化草稿（JSON / zip 两条入口汇到这一处）。
#[derive(Debug, Clone)]
pub struct SkillDraft {
    pub name: String,
    pub description: Option<String>,
    pub files: BTreeMap<String, String>,
    pub entry_path: String,
    pub command: Option<String>,
    pub allowed_tools: Vec<String>,
    pub confirmed: bool,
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

fn agent_json(meta: &AgentSkillMeta, shadows_inherited: bool) -> Value {
    json!({
        "name": meta.name,
        "scope": "workspace",
        // 前端 SkillInfo.origin 的词表是 platform|user|workspace；agent 自装归
        // workspace（它确实只存在于这间工作区的磁盘上）。
        "origin": "workspace",
        "tool_count": 0,
        "tools": Vec::<String>::new(),
        "plugin_id": Value::Null,
        "disabled_scope": Value::Null,
        "shadows_inherited": shadows_inherited,
        "source": "agent",
        "description": meta.description,
        "size_bytes": meta.total_bytes(),
        "file_count": meta.file_count(),
        "entry": meta.entry_path,
        "command": Value::Null,
        "allowed_tools": [],
        "confirmed": true,
        "enabled": true,
        // agent 自装的目录不归 API 管：能列、能读，不能改 / 删。
        "editable": false,
        "deletable": false,
    })
}

/// 一行 DB 技能的列表形状（前端 `SkillInfo`）。
///
/// `shadows_inherited` = 这一行**遮住了下一层**的同名技能：用户级遮住内置
/// （platform），工作区级遮住用户级或内置。被遮住的那一行不出现在列表里——
/// 与工作区覆盖用户级是同一条规则，只是内置层永远在最下面。
fn skill_json(record: &SkillRecord, scope: &str, shadows_inherited: bool) -> Value {
    json!({
        "name": record.name,
        "scope": scope,
        // 前端 SkillInfo.origin（platform|user|workspace）。DB 的两层归 user /
        // workspace；内置层在 `platform_skills::PlatformSkill::json`。
        "origin": scope,
        // v1 的技能不打包/暴露可调工具（`allowed_tools` 是工具白名单，不是
        // 技能自带的工具）→ 空数组 + 0，不把白名单冒充成 tools。
        "tool_count": 0,
        "tools": Vec::<String>::new(),
        "plugin_id": Value::Null,
        "disabled_scope": Value::Null,
        "shadows_inherited": shadows_inherited,
        "source": record.source(),
        "description": record.description,
        "size_bytes": record.total_bytes(),
        "file_count": record.file_count,
        "entry": record.entry_path,
        "command": record.command,
        "allowed_tools": record.allowed_tools,
        "confirmed": record.confirmed,
        "enabled": record.enabled,
        // 数据库里的行都归 API 管：前端 SkillInfo 读这两个开关来画
        // 编辑 / 删除按钮（agent 自装行在上面单独给 false）。
        "editable": true,
        "deletable": true,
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

/// 技能名会变成 `.agents/skills/<name>/` 的路径段，所以只允许安全字符。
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
    if name == "." || name == ".." || name.starts_with('.') {
        return Err(invalid("name 不能以 . 开头"));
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

/// 斜杠命令：小写字母 / 数字 / 连字符，≤ 64。前导 `/` 容忍，空 = 清空别名。
fn normalize_command(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let command = raw.trim().trim_start_matches('/').trim();
    if command.is_empty() {
        return Ok(None);
    }
    if command.chars().count() > 64
        || !command
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
    {
        return Err(ApiError::bad_request_with(json!({
            "code": "skill_command_invalid",
            "reason": "斜杠命令只允许小写字母、数字与连字符（≤ 64）",
        })));
    }
    Ok(Some(command.to_owned()))
}

fn validate_allowed_tools(raw: Option<Vec<String>>) -> Result<Vec<String>, ApiError> {
    let Some(tools) = raw else {
        return Ok(Vec::new());
    };
    if tools.len() > 100 {
        return Err(ApiError::bad_request_with(json!({
            "code": "skill_tools_invalid",
            "reason": "allowed_tools 最多 100 个",
        })));
    }
    for tool in &tools {
        if tool.is_empty() || tool.len() > 80 {
            return Err(ApiError::bad_request_with(json!({
                "code": "skill_tools_invalid",
                "reason": "工具名长度必须在 1..=80",
                "tool": tool,
            })));
        }
    }
    Ok(tools.clone())
}

/// `entry_path` 归一化：默认 `SKILL.md`，必须是合法的相对路径。
fn normalize_entry_path(raw: Option<&str>) -> Result<String, ApiError> {
    let entry = raw.unwrap_or(DEFAULT_ENTRY_PATH).trim();
    normalize_skill_path(entry).ok_or_else(|| {
        ApiError::bad_request_with(json!({
            "code": "skill_file_invalid",
            "path": entry,
            "reason": "entry_path 必须是相对路径，且不能含 ..",
        }))
    })
}

/// 一整棵文件树的校验：路径、条数、单文件、总量、入口文件。
///
/// 所有上限都来自 `roostbot_store`（`GET /skills/limits` 回显同一组数），
/// 这里**不重复写第二份常量**。
fn validate_files(
    files: &BTreeMap<String, String>,
    entry_path: &str,
    scope: Option<WorkspaceId>,
) -> Result<(), ApiError> {
    if files.is_empty() {
        return Err(ApiError::bad_request_with(json!({
            "code": "skill_content_required",
            "reason": "技能至少要有一个文件（通常是 SKILL.md）",
        })));
    }
    if files.len() as u64 > MAX_SKILL_FILES {
        return Err(ApiError::payload_too_large_with(json!({
            "code": "skill_limit_exceeded",
            "scope": scope_name(scope),
            "reason": "too_many_files",
            "limit": MAX_SKILL_FILES,
            "used": files.len(),
        })));
    }
    let mut total = 0u64;
    for (path, content) in files {
        if normalize_skill_path(path).is_none() {
            return Err(ApiError::bad_request_with(json!({
                "code": "skill_file_invalid",
                "path": path,
                "reason": "文件路径必须是相对路径，且不能含 .. 或反斜杠",
            })));
        }
        let size = content.len() as u64;
        if size > MAX_SKILL_FILE_BYTES {
            return Err(ApiError::payload_too_large_with(json!({
                "code": "skill_limit_exceeded",
                "scope": scope_name(scope),
                "reason": "file_too_large",
                "path": path,
                "limit_bytes": MAX_SKILL_FILE_BYTES,
                "size_bytes": size,
            })));
        }
        total += size;
    }
    if total > MAX_SKILLS_TOTAL_BYTES {
        return Err(ApiError::payload_too_large_with(json!({
            "code": "skill_limit_exceeded",
            "scope": scope_name(scope),
            "reason": "total_bytes_exceeded",
            "limit_bytes": MAX_SKILLS_TOTAL_BYTES,
            "size_bytes": total,
        })));
    }
    let Some(entry) = files.get(entry_path) else {
        return Err(ApiError::bad_request_with(json!({
            "code": "skill_entry_missing",
            "entry": entry_path,
            "reason": "入口文件不在 files 里",
        })));
    };
    if entry.len() as u64 > MAX_SKILL_ENTRY_BYTES {
        return Err(ApiError::payload_too_large_with(json!({
            "code": "skill_limit_exceeded",
            "scope": scope_name(scope),
            "reason": "entry_too_large",
            "path": entry_path,
            "limit_bytes": MAX_SKILL_ENTRY_BYTES,
            "size_bytes": entry.len(),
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
        bytes += record.total_bytes();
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

fn files_bytes(files: &BTreeMap<String, String>) -> u64 {
    files.values().map(|content| content.len() as u64).sum()
}

// ---------------------------------------------------------------- JSON / zip → draft

fn draft_from_json(body: CreateBody, scope: Option<WorkspaceId>) -> Result<SkillDraft, ApiError> {
    if body.name.trim().is_empty() {
        return Err(ApiError::bad_request_with(json!({
            "code": "skill_name_invalid",
            "reason": "name 不能为空",
        })));
    }
    let name = normalize_name(&body.name)?;
    let entry_path = normalize_entry_path(body.entry_path.as_deref())?;
    let mut files = body.files.unwrap_or_default();
    // `content` 与 `files` 的兼容规则：`files` 给了就用它；只有 `content`（或
    // `files` 里没有入口文件而另外给了 `content`）时把 content 当成入口文件。
    if let Some(content) = body.content {
        if files.is_empty() || !files.contains_key(&entry_path) {
            files.insert(entry_path.clone(), content);
        } else {
            return Err(ApiError::bad_request_with(json!({
                "code": "skill_content_conflict",
                "reason": "content 与 files 同时给了入口文件正文；只保留一个",
                "entry": entry_path,
            })));
        }
    }
    validate_files(&files, &entry_path, scope)?;
    let description = normalize_description(body.description)?;
    let command = normalize_command(body.command.as_deref())?;
    let allowed_tools = validate_allowed_tools(body.allowed_tools)?;
    Ok(SkillDraft {
        name,
        description,
        files,
        entry_path,
        command,
        allowed_tools,
        // 用户亲手建 / 上传的默认已确认；插件导入口径另有 confirmed=false 的路径。
        confirmed: body.confirmed.unwrap_or(true),
    })
}

/// multipart 里的 zip → draft。
fn draft_from_zip(
    bytes: &[u8],
    overrides: ZipOverrides,
    scope: Option<WorkspaceId>,
) -> Result<SkillDraft, ApiError> {
    if bytes.len() as u64 > MAX_SKILL_UPLOAD_BYTES {
        return Err(ApiError::payload_too_large_with(json!({
            "code": "skill_limit_exceeded",
            "scope": scope_name(scope),
            "reason": "upload_too_large",
            "limit_bytes": MAX_SKILL_UPLOAD_BYTES,
            "size_bytes": bytes.len(),
        })));
    }
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|err| {
        ApiError::bad_request_with(json!({
            "code": "skill_zip_invalid",
            "reason": format!("不是合法的 zip: {err}"),
        }))
    })?;
    let mut raw: Vec<(String, String)> = Vec::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|err| {
            ApiError::bad_request_with(json!({
                "code": "skill_zip_invalid",
                "reason": format!("读不了 zip 条目: {err}"),
            }))
        })?;
        if entry.is_dir() {
            continue;
        }
        let Some(path) = entry.enclosed_name() else {
            return Err(ApiError::bad_request_with(json!({
                "code": "skill_file_invalid",
                "path": entry.name().map(std::borrow::Cow::into_owned).unwrap_or_default(),
                "reason": "zip 里有越界路径",
            })));
        };
        let rel = path.to_string_lossy().replace('\\', "/");
        // 打包残留不是技能内容。
        if rel.starts_with("__MACOSX")
            || rel.ends_with(".DS_Store")
            || rel.split('/').any(|part| part == "__pycache__")
        {
            continue;
        }
        if entry.size() > MAX_SKILL_FILE_BYTES {
            return Err(ApiError::payload_too_large_with(json!({
                "code": "skill_limit_exceeded",
                "scope": scope_name(scope),
                "reason": "file_too_large",
                "path": rel,
                "limit_bytes": MAX_SKILL_FILE_BYTES,
                "size_bytes": entry.size(),
            })));
        }
        let mut content = String::new();
        entry.read_to_string(&mut content).map_err(|_| {
            ApiError::bad_request_with(json!({
                "code": "skill_file_invalid",
                "path": rel,
                "reason": "技能文件必须是 UTF-8 文本",
            }))
        })?;
        raw.push((rel, content));
        if raw.len() as u64 > MAX_SKILL_FILES * 4 {
            return Err(ApiError::payload_too_large_with(json!({
                "code": "skill_limit_exceeded",
                "scope": scope_name(scope),
                "reason": "too_many_files",
                "limit": MAX_SKILL_FILES,
            })));
        }
    }

    // 允许 zip 带一个顶层目录（`my-skill/SKILL.md`）：所有条目共享同一前缀时剥掉它。
    let top = common_top_level(&raw);
    let mut files = BTreeMap::new();
    for (rel, content) in raw {
        let rel = top
            .as_deref()
            .and_then(|top| rel.strip_prefix(&format!("{top}/")))
            .unwrap_or(&rel)
            .to_owned();
        files.insert(rel, content);
    }
    let entry_path = DEFAULT_ENTRY_PATH.to_owned();
    let Some(entry_content) = files.get(&entry_path) else {
        return Err(ApiError::bad_request_with(json!({
            "code": "skill_entry_missing",
            "entry": entry_path,
            "reason": "zip 根部（或单一顶层目录里）必须有 SKILL.md",
        })));
    };
    let (frontmatter_name, frontmatter_description) = parse_frontmatter(entry_content);
    let name = overrides.name.or(frontmatter_name).or(top).ok_or_else(|| {
        ApiError::bad_request_with(json!({
            "code": "skill_name_invalid",
            "reason": "无法确定技能名：在 SKILL.md frontmatter 里写 name，或用单一顶层目录名",
        }))
    })?;
    let name = normalize_name(&name)?;
    let description = match overrides.description {
        Some(description) => normalize_description(Some(description))?,
        None => normalize_description(frontmatter_description)?,
    };
    validate_files(&files, &entry_path, scope)?;
    let command = normalize_command(overrides.command.as_deref())?;
    Ok(SkillDraft {
        name,
        description,
        files,
        entry_path,
        command,
        allowed_tools: validate_allowed_tools(overrides.allowed_tools)?,
        confirmed: overrides.confirmed.unwrap_or(true),
    })
}

/// zip 里所有条目共享的**唯一**顶层目录名（`None` = 根部就是内容）。
fn common_top_level(raw: &[(String, String)]) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let mut top: Option<&str> = None;
    for (rel, _) in raw {
        let (head, rest) = rel.split_once('/')?;
        if rest.is_empty() {
            return None;
        }
        match top {
            None => top = Some(head),
            Some(existing) if existing == head => {}
            Some(_) => return None,
        }
    }
    top.map(str::to_owned)
}

/// zip 上传里可选的信封字段（和 SKILL.md frontmatter 冲突时以字段为准）。
#[derive(Debug, Default)]
struct ZipOverrides {
    name: Option<String>,
    description: Option<String>,
    command: Option<String>,
    allowed_tools: Option<Vec<String>>,
    confirmed: Option<bool>,
}

async fn read_multipart(mut multipart: Multipart) -> Result<(Vec<u8>, ZipOverrides), ApiError> {
    let mut bytes: Option<Vec<u8>> = None;
    let mut overrides = ZipOverrides::default();
    loop {
        let field = multipart.next_field().await.map_err(|err| {
            let status = err.status();
            if status == StatusCode::PAYLOAD_TOO_LARGE {
                ApiError::payload_too_large_with(json!({
                    "code": "skill_limit_exceeded",
                    "reason": "upload_too_large",
                    "limit_bytes": MAX_SKILL_UPLOAD_BYTES,
                }))
            } else {
                ApiError::bad_request_with(json!({
                    "code": "skill_upload_invalid",
                    "reason": format!("multipart 读不了: {err}"),
                }))
            }
        })?;
        let Some(field) = field else { break };
        let field_name = field.name().unwrap_or_default().to_owned();
        match field_name.as_str() {
            "file" => {
                let data = field.bytes().await.map_err(|err| {
                    ApiError::bad_request_with(json!({
                        "code": "skill_upload_invalid",
                        "field": "file",
                        "reason": format!("file 读不了: {err}"),
                    }))
                })?;
                if data.len() as u64 > MAX_SKILL_UPLOAD_BYTES {
                    return Err(ApiError::payload_too_large_with(json!({
                        "code": "skill_limit_exceeded",
                        "reason": "upload_too_large",
                        "limit_bytes": MAX_SKILL_UPLOAD_BYTES,
                        "size_bytes": data.len(),
                    })));
                }
                bytes = Some(data.to_vec());
            }
            // 信封里的标量字段：读成文本，校验交给下面的 normalize_*。
            other @ ("name" | "description" | "command" | "confirmed" | "allowed_tools") => {
                let text = field.text().await.map_err(|err| {
                    ApiError::bad_request_with(json!({
                        "code": "skill_upload_invalid",
                        "field": other,
                        "reason": format!("字段读不了: {err}"),
                    }))
                })?;
                apply_zip_field(&mut overrides, other, &text)?;
            }
            _ => {} // 未知字段忽略：前端可能带预览用的元数据。
        }
    }
    let bytes = bytes.ok_or_else(|| {
        ApiError::bad_request_with(json!({
            "code": "skill_upload_invalid",
            "field": "file",
            "reason": "multipart 必须带 file 字段（技能 zip）",
        }))
    })?;
    Ok((bytes, overrides))
}

fn apply_zip_field(overrides: &mut ZipOverrides, field: &str, text: &str) -> Result<(), ApiError> {
    let text = text.trim();
    match field {
        "name" if !text.is_empty() => overrides.name = Some(text.to_owned()),
        "description" if !text.is_empty() => overrides.description = Some(text.to_owned()),
        "command" if !text.is_empty() => overrides.command = Some(text.to_owned()),
        "confirmed" if !text.is_empty() => {
            overrides.confirmed = Some(matches!(text, "true" | "1" | "yes"));
        }
        "allowed_tools" if !text.is_empty() => {
            // 接受 JSON 数组或逗号分隔两种写法（curl 手敲时后者更顺手）。
            let tools: Vec<String> = if text.starts_with('[') {
                serde_json::from_str(text).map_err(|err| {
                    ApiError::bad_request_with(json!({
                        "code": "skill_tools_invalid",
                        "reason": format!("allowed_tools 不是合法的 JSON 数组: {err}"),
                    }))
                })?
            } else {
                text.split(',').map(|tool| tool.trim().to_owned()).collect()
            };
            overrides.allowed_tools =
                Some(tools.into_iter().filter(|tool| !tool.is_empty()).collect());
        }
        _ => {}
    }
    Ok(())
}

/// 内置（platform）技能的行：跳过被任何一层遮住的名字。
fn platform_rows(shadowed: &HashSet<String>) -> Vec<Value> {
    crate::platform_skills::PLATFORM_SKILLS
        .iter()
        .filter(|skill| !shadowed.contains(&skill.name.to_lowercase()))
        .map(crate::platform_skills::PlatformSkill::json)
        .collect()
}

/// 列表统一按名字排序（大小写不敏感）：三层合并后顺序不能取决于存储返回的顺序。
fn sort_by_name(items: &mut [Value]) {
    items.sort_by(|left, right| {
        left["name"]
            .as_str()
            .unwrap_or_default()
            .to_lowercase()
            .cmp(&right["name"].as_str().unwrap_or_default().to_lowercase())
    });
}

// ---------------------------------------------------------------- 用户级

/// `GET /api/v1/skills`（可选 `?workspace_id=` 取合并视图 + agent 自装）。
pub async fn list(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    if let Some(workspace_id) = query.workspace_id {
        let workspace = workspace_for(&state, &principal, &workspace_id).await?;
        return list_for_workspace(&state, &principal, &workspace, query.include_disabled).await;
    }
    let records = state
        .stores
        .skills
        .list(&principal.user_id, None)
        .await
        .map_err(map_skill_error)?;
    let platform_names = crate::platform_skills::names_lower();
    let mut items: Vec<Value> = Vec::new();
    // 用户级行遮住同名的内置技能（与工作区遮住用户级同一条规则）。
    let mut shadowed: HashSet<String> = HashSet::new();
    for record in &records {
        let key = record.name.to_lowercase();
        let shadows = platform_names.contains(&key);
        // 停用的行仍然遮住内置项：它只是被停用，不是不存在。
        shadowed.insert(key);
        if !query.include_disabled && !record.enabled {
            continue;
        }
        let mut item = skill_json(record, "user", shadows);
        if query.all_scopes {
            item["workspace_id"] = Value::Null;
        }
        items.push(item);
    }
    // all_scopes：再加上该用户每间工作区的行（用户级同名不被覆盖——
    // 这里不是合并视图，每一项都带着自己的 workspace_id）。
    if query.all_scopes {
        let workspaces = state
            .stores
            .workspace
            .list(&principal.user_id, ALL_SCOPES_WORKSPACE_LIMIT)
            .await?;
        for workspace in workspaces {
            let rows = state
                .stores
                .skills
                .list(&principal.user_id, Some(workspace.id))
                .await
                .map_err(map_skill_error)?;
            for record in &rows {
                let key = record.name.to_lowercase();
                let shadows = platform_names.contains(&key);
                shadowed.insert(key);
                if !query.include_disabled && !record.enabled {
                    continue;
                }
                let mut item = skill_json(record, "workspace", shadows);
                item["workspace_id"] = json!(workspace.id.to_string());
                items.push(item);
            }
        }
    }
    // 内置层永远在最后合并：**任何**一层同名行（含停用的、all_scopes 里的）
    // 都遮住它，所以先收集所有已出现的小写名字，再补没被遮住的。
    items.extend(platform_rows(&shadowed));
    sort_by_name(&mut items);
    // 前端（`ChatAgent/utils/api/skills.ts::getSkills`）读 `data.skills`；
    // `items` 是既有键，保留给旧客户端。两个键同值。
    let skills = items.clone();
    Ok(Json(json!({
        "scope": "user",
        // 内置技能不占配额：它们是只读资产，不经过 `ensure_capacity`。
        "items": items,
        "skills": skills,
    })))
}

/// `GET /api/v1/workspaces/{workspace_id}/skills`：该工作区的合并视图。
pub async fn list_workspace(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    list_for_workspace(&state, &principal, &workspace, query.include_disabled).await
}

async fn list_for_workspace(
    state: &AppState,
    principal: &Principal,
    workspace: &roostbot_protocol::Workspace,
    include_disabled: bool,
) -> Result<Json<Value>, ApiError> {
    let user_rows = state
        .stores
        .skills
        .list(&principal.user_id, None)
        .await
        .map_err(map_skill_error)?;
    let workspace_rows = state
        .stores
        .skills
        .list(&principal.user_id, Some(workspace.id))
        .await
        .map_err(map_skill_error)?;
    let platform_names = crate::platform_skills::names_lower();
    // 每个键记 (行, 作用域, 是否遮住了下一层)。三层合并：工作区级 > 用户级 >
    // 内置（platform）。
    let mut merged: BTreeMap<String, (SkillRecord, &'static str, bool)> = BTreeMap::new();
    // 先合并（工作区级覆盖用户级），再按 enabled 过滤：停用的工作区级技能
    // 仍然**遮住**同名的用户级技能，而不是把它漏出来。
    for record in user_rows {
        let key = record.name.to_lowercase();
        let shadows = platform_names.contains(&key);
        merged.insert(key, (record, "user", shadows));
    }
    for record in workspace_rows {
        let key = record.name.to_lowercase();
        // 工作区级遮住用户级（已在表里）**或**内置技能。
        let shadows = platform_names.contains(&key) || merged.contains_key(&key);
        merged.insert(key, (record, "workspace", shadows));
    }

    let managed: HashSet<String> = merged.keys().cloned().collect();
    let agent_skills = list_agent_skills(&state.workspace_root(workspace), &managed);
    let mut shadowed: HashSet<String> = managed.clone();
    // agent 自装（磁盘上的目录）同样遮住同名内置技能：消息级解析先读工作区
    // 磁盘，所以列表里的可见性必须与解析顺序一致。
    let mut items: Vec<Value> = merged
        .values()
        .filter(|(record, _, _)| include_disabled || record.enabled)
        .map(|(record, scope, shadows)| skill_json(record, scope, *shadows))
        .collect();
    for meta in &agent_skills {
        let key = meta.name.to_lowercase();
        let shadows = platform_names.contains(&key);
        shadowed.insert(key);
        items.push(agent_json(meta, shadows));
    }
    items.extend(platform_rows(&shadowed));
    sort_by_name(&mut items);
    // 工作区视图与用户视图同一个前端读法：`data.skills`（`items` 保留兼容）。
    let skills = items.clone();
    Ok(Json(json!({
        "scope": "workspace",
        "workspace_id": workspace.id.to_string(),
        "items": items,
        "skills": skills,
    })))
}

/// `POST /api/v1/skills`：JSON（`content`/`files`）或 multipart（zip）。
///
/// 两条入口在 handler 里按 `Content-Type` 分流——同一个 URL 两种载荷，
/// 由调用方按手头的东西选，而不是逼前端先把文件树拼成 JSON。
pub async fn create(
    State(state): State<AppState>,
    principal: Principal,
    request: Request<Body>,
) -> Result<Response, ApiError> {
    let draft = read_draft(request, &state, None).await?;
    create_in_scope(&state, &principal, None, draft, "/api/v1/skills").await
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

/// `GET /api/v1/skills/{name}/content`：整棵文件树（`entry` + `files`）。
///
/// `files` 是 `path → text`，`content` 仍保留为**入口文件正文**（旧客户端兼容）。
pub async fn content(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<ContentQuery>,
) -> Result<Json<Value>, ApiError> {
    let name = normalize_name(&name)?;
    let mut record = state
        .stores
        .skills
        .get(&principal.user_id, None, &name)
        .await
        .map_err(map_skill_error)?;
    let mut scope = "user";
    if record.is_none()
        && let Some(workspace_id) = &query.workspace_id
    {
        // 用户级没有 → 看该工作区的合并视图（工作区级覆盖用户级）；
        // 再没有就试着读 agent 自装的目录（DB 里没有它的行）。
        let workspace = workspace_for(&state, &principal, workspace_id).await?;
        let workspace_record = state
            .stores
            .skills
            .get(&principal.user_id, Some(workspace.id), &name)
            .await
            .map_err(map_skill_error)?;
        if workspace_record.is_some() {
            record = workspace_record;
            scope = "workspace";
        } else {
            let managed = HashSet::new();
            let agent = list_agent_skills(&state.workspace_root(&workspace), &managed)
                .into_iter()
                .find(|meta| meta.name.eq_ignore_ascii_case(&name));
            if let Some(meta) = agent {
                let files = meta.files();
                return Ok(Json(json!({
                    "name": meta.name,
                    "scope": "workspace",
                    "source": "agent",
                    "entry": meta.entry_path,
                    "files": files,
                    "content": files.get(&meta.entry_path),
                    "file_count": meta.file_count(),
                    "size_bytes": meta.total_bytes(),
                    "updated_at": Value::Null,
                })));
            }
        }
    }
    let Some(record) = record else {
        // 内置（platform）技能没有 DB 行，正文在二进制里：列表能展示，详情也得能
        // 打开，否则前端点开内置技能只有一张空面板。
        let Some(skill) = crate::platform_skills::get(&name) else {
            return Err(ApiError::not_found_with(json!({
                "code": "skill_not_found",
                "name": name,
            })));
        };
        // 整包文件集（`SKILL.md` + 随包的 `scripts/` / `references/`），与 DB 行同形。
        let files: BTreeMap<String, String> = skill
            .files
            .iter()
            .map(|(path, body)| ((*path).to_owned(), (*body).to_owned()))
            .collect();
        let file_count = files.len();
        let size_bytes = skill.size_bytes();
        return Ok(Json(json!({
            "name": skill.name,
            "scope": "platform",
            "source": "platform",
            "entry": skill.entry,
            "files": files,
            "content": skill.content,
            "file_count": file_count,
            "size_bytes": size_bytes,
            "command": Value::Null,
            "allowed_tools": [],
            "confirmed": true,
            "updated_at": Value::Null,
        })));
    };
    let files = record.effective_files();
    Ok(Json(json!({
        "name": record.name,
        "scope": scope,
        "source": record.source(),
        "entry": record.entry_path,
        "files": files,
        "content": record.entry_content(),
        "file_count": record.file_count,
        "content_hash": record.content_hash,
        "size_bytes": record.total_bytes(),
        "command": record.command,
        "allowed_tools": record.allowed_tools,
        "confirmed": record.confirmed,
        "updated_at": record.updated_at,
    })))
}

/// `GET /api/v1/skills/limits`：真实上限（与校验用的是同一组常量）。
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
    let used_bytes: u64 = records.iter().map(SkillRecord::total_bytes).sum();
    let limits = SkillLimits::default();
    Ok(Json(json!({
        "scope": "user",
        "max_skills_per_scope": limits.max_skills_per_scope,
        // 单技能（整棵目录）与单作用域：两者都是 1 MiB，但语义不同。
        "max_skill_bytes": limits.max_skill_bytes,
        "max_total_bytes": limits.max_total_bytes,
        "max_files": limits.max_files,
        "max_file_bytes": limits.max_file_bytes,
        "max_entry_bytes": limits.max_entry_bytes,
        "max_upload_bytes": limits.max_upload_bytes,
        "used": {
            "skills": records.len(),
            "bytes": used_bytes,
        },
    })))
}

/// `POST /api/v1/skills/{name}/move`：改名与/或换作用域。
///
/// 唯一性冲突（目标作用域已有同名 / 别名撞车）→ 409 `skill_exists`；
/// 平台技能没有行，不能移动。
pub async fn move_skill(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    Json(body): Json<MoveBody>,
) -> Result<Json<Value>, ApiError> {
    let name = normalize_name(&name)?;
    let from = match body.from_workspace_id.as_deref() {
        Some(workspace_id) => {
            let workspace = workspace_for(&state, &principal, workspace_id).await?;
            Some(workspace.id)
        }
        None => None,
    };
    let to = match body.to_workspace_id {
        Some(Some(workspace_id)) => {
            let workspace = workspace_for(&state, &principal, &workspace_id).await?;
            Some(workspace.id)
        }
        Some(None) => None,
        // 字段缺失 = 作用域不动，从来源原样带过去。
        None => from,
    };
    let new_name = body.name.as_deref().map(normalize_name).transpose()?;
    if from == to && new_name.as_deref().is_none_or(|target| target == name) {
        return Err(ApiError::bad_request_with(json!({
            "code": "skill_move_noop",
            "reason": "目标名字与作用域都没变",
        })));
    }
    let record = state
        .stores
        .skills
        .move_scope(&principal.user_id, from, &name, to, new_name.as_deref())
        .await
        .map_err(map_skill_error)?;
    Ok(Json(skill_json(
        &record,
        scope_name(record.workspace_id),
        crate::platform_skills::get(&record.name).is_some(),
    )))
}

// ---------------------------------------------------------------- 工作区级

/// `POST /api/v1/workspaces/{workspace_id}/skills`（JSON 或 multipart zip）。
pub async fn create_workspace(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
    request: Request<Body>,
) -> Result<Response, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let draft = read_draft(request, &state, Some(workspace.id)).await?;
    let location = format!("/api/v1/workspaces/{}/skills", workspace.id);
    create_in_scope(&state, &principal, Some(workspace.id), draft, &location).await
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

/// `POST /api/v1/workspaces/{workspace_id}/skills/sync`：显式物化。
///
/// 幂等：每回合开始也会跑（`conversation::sync_session_system`），这个接口是"现在就要看到磁盘
/// 上的效果"的入口（前端在 agent 装完技能后刷新页面，或运维核查）。
pub async fn sync_workspace(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(workspace_id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let workspace = workspace_for(&state, &principal, &workspace_id).await?;
    let root = state.workspace_root(&workspace);
    ensure_dir(&root)?;
    let report = sync_workspace_skills(
        state.stores.skills.as_ref(),
        &principal.user_id,
        workspace.id,
        &root,
    )
    .await
    .map_err(|err| {
        tracing::warn!(error = %err, workspace = %workspace.id, "技能物化失败");
        ApiError::service_unavailable_with(json!({
            "code": "skill_sync_failed",
            "message": err.to_string(),
        }))
    })?;
    Ok(Json(json!({
        "workspace_id": workspace.id.to_string(),
        "written": report.written,
        "unchanged": report.unchanged,
        "pruned": report.pruned,
        "discovered": report.discovered,
        "collisions": report.collisions,
        "visible": report.visible,
        "platform_written": report.platform_written,
        "platform_unchanged": report.platform_unchanged,
        "platform_pruned": report.platform_pruned,
        // 两个索引文件的相对路径：前端/运维可以直接去工作区里找。
        "manifest": format!(".agents/skills/{SKILLS_MANIFEST_FILE}"),
        "lock": format!(".agents/skills/{SKILLS_LOCK_FILE}"),
        "platform_manifest": crate::skills_sync::PLATFORM_MANIFEST_FILE,
    })))
}

// ---------------------------------------------------------------- 共用实现

/// 按 `Content-Type` 分流请求体：multipart → zip；其余 → JSON。
async fn read_draft(
    request: Request<Body>,
    state: &AppState,
    scope: Option<WorkspaceId>,
) -> Result<SkillDraft, ApiError> {
    let is_multipart = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("multipart/form-data"));
    if is_multipart {
        let multipart = Multipart::from_request(request, state)
            .await
            .map_err(|err| {
                let status = err.status();
                if status == StatusCode::PAYLOAD_TOO_LARGE {
                    ApiError::payload_too_large_with(json!({
                        "code": "skill_limit_exceeded",
                        "reason": "upload_too_large",
                        "limit_bytes": MAX_SKILL_UPLOAD_BYTES,
                    }))
                } else {
                    ApiError::bad_request_with(json!({
                        "code": "skill_upload_invalid",
                        "reason": err.body_text(),
                    }))
                }
            })?;
        let (bytes, overrides) = read_multipart(multipart).await?;
        draft_from_zip(&bytes, overrides, scope)
    } else {
        let Json(body) = Json::<CreateBody>::from_request(request, state)
            .await
            .map_err(|err| {
                let status = err.status();
                if status == StatusCode::PAYLOAD_TOO_LARGE {
                    ApiError::payload_too_large_with(json!({
                        "code": "skill_limit_exceeded",
                        "reason": "upload_too_large",
                        "limit_bytes": MAX_SKILL_UPLOAD_BYTES,
                    }))
                } else {
                    ApiError::bad_request_with(json!({
                        "code": "skill_body_invalid",
                        "reason": err.body_text(),
                    }))
                }
            })?;
        draft_from_json(body, scope)
    }
}

async fn create_in_scope(
    state: &AppState,
    principal: &Principal,
    workspace_id: Option<WorkspaceId>,
    draft: SkillDraft,
    location_prefix: &str,
) -> Result<Response, ApiError> {
    let bytes = files_bytes(&draft.files);
    // 别名不能等于技能名（名字本身就是默认触发词）。
    let command = draft
        .command
        .filter(|command| !command.eq_ignore_ascii_case(&draft.name));
    // Postgres 里 skills.user_id 有外键；先确保 users 行存在（内存实现是 no-op）。
    state.stores.user.get_or_create(&principal.user_id).await?;
    ensure_capacity(state, &principal.user_id, workspace_id, bytes, None).await?;

    let entry_content = draft
        .files
        .get(&draft.entry_path)
        .cloned()
        .unwrap_or_default();
    let record = state
        .stores
        .skills
        .create(
            NewSkill::new(&principal.user_id, workspace_id, &draft.name, entry_content)
                .with_description(draft.description)
                .with_files(draft.files)
                .with_entry_path(draft.entry_path)
                .with_command(command)
                .with_allowed_tools(draft.allowed_tools)
                .with_confirmed(draft.confirmed),
        )
        .await
        .map_err(map_skill_error)?;

    let location = format!("{location_prefix}/{}", record.name);
    let mut response = (
        StatusCode::CREATED,
        Json(skill_json(
            &record,
            scope_name(workspace_id),
            crate::platform_skills::get(&record.name).is_some(),
        )),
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

    // 先用现有行算出"更新后的文件树"，再按同一套上限校验（PATCH 不能绕开 create 的检查）。
    let existing = state
        .stores
        .skills
        .get(&principal.user_id, workspace_id, &name)
        .await
        .map_err(map_skill_error)?
        .ok_or_else(|| {
            ApiError::not_found_with(json!({ "code": "skill_not_found", "name": name }))
        })?;
    let entry_path = match body.entry_path.as_deref() {
        Some(raw) => normalize_entry_path(Some(raw))?,
        None => existing.entry_path.clone(),
    };
    // `files` 胜；只给 `content` 时退回单文件正文。
    let files_patch = body.files;
    let content_patch = body.content;
    let resulting_files = if let Some(files) = &files_patch {
        files.clone()
    } else if let Some(content) = &content_patch {
        BTreeMap::from([(entry_path.clone(), content.clone())])
    } else {
        existing.effective_files()
    };
    if files_patch.is_some() || content_patch.is_some() || body.entry_path.is_some() {
        validate_files(&resulting_files, &entry_path, workspace_id)?;
        ensure_capacity(
            state,
            &principal.user_id,
            workspace_id,
            files_bytes(&resulting_files),
            Some(&existing.name),
        )
        .await?;
    }
    let command = match body.command {
        Some(raw) => {
            Some(normalize_command(raw.as_deref())?.filter(|c| !c.eq_ignore_ascii_case(&name)))
        }
        None => None,
    };
    let allowed_tools = body
        .allowed_tools
        .map(|tools| validate_allowed_tools(Some(tools)))
        .transpose()?;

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
                content: content_patch,
                files: files_patch,
                entry_path: body.entry_path.map(|_| entry_path),
                command,
                allowed_tools,
                confirmed: body.confirmed,
                enabled: body.enabled,
            },
        )
        .await
        .map_err(map_skill_error)?;
    Ok(Json(skill_json(
        &record,
        scope_name(workspace_id),
        crate::platform_skills::get(&record.name).is_some(),
    )))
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

/// 内置（platform）技能的列表合并：三层可见性、遮蔽、配额。
///
/// 被测的是"`GET /skills` 到底返回什么"，不是内部实现：每条断言都对着响应 JSON。
#[cfg(test)]
mod platform_tests {
    use std::sync::Arc;

    use roostbot_core::{Env, Settings};
    use roostbot_protocol::Workspace;
    use roostbot_store::NewSkill;
    use uuid::Uuid;

    use super::*;
    use crate::catalog::{FixedModelFactory, ModelCatalog};
    use crate::demo_model::EchoModel;
    use crate::routes::workspaces::ensure_home_workspace;

    const CATALOG: &str = r#"
    {
      "default": "echo",
      "providers": {
        "local": {"base_url": "", "api_key_env": "UNUSED"}
      },
      "models": [
        {"key":"echo","display_name":"Echo","provider":"local","model_id":"echo",
         "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
      ]
    }
    "#;

    const USER: &str = "user-alice";

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-skills-{}", Uuid::now_v7())),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    async fn fixture() -> (AppState, Principal, Workspace) {
        let state = AppState::builder(settings(), None)
            .with_catalog(Arc::new(
                ModelCatalog::from_json(CATALOG).expect("测试目录合法"),
            ))
            .with_model_factory(Arc::new(FixedModelFactory::new(Arc::new(EchoModel))))
            .build();
        let principal = Principal::new(USER);
        let workspace = ensure_home_workspace(&state, &principal)
            .await
            .expect("home 工作区应可创建");
        (state, principal, workspace)
    }

    async fn create_skill(
        state: &AppState,
        workspace: Option<WorkspaceId>,
        name: &str,
        enabled: bool,
    ) {
        let record = state
            .stores
            .skills
            .create(NewSkill::new(USER, workspace, name, format!("# {name}\n")))
            .await
            .expect("建技能");
        if !enabled {
            state
                .stores
                .skills
                .update(
                    USER,
                    workspace,
                    name,
                    roostbot_store::SkillPatch {
                        enabled: Some(false),
                        ..roostbot_store::SkillPatch::default()
                    },
                )
                .await
                .expect("停用技能");
        }
        let _ = record;
    }

    async fn user_listing(
        state: &AppState,
        principal: &Principal,
        include_disabled: bool,
        all_scopes: bool,
    ) -> Vec<Value> {
        let Json(body) = list(
            State(state.clone()),
            principal.clone(),
            Query(ListQuery {
                workspace_id: None,
                include_disabled,
                all_scopes,
            }),
        )
        .await
        .expect("列技能");
        let items = body["items"].as_array().expect("items 是数组").clone();
        // 前端读 `skills`：两个键必须同值（这里顺手锁住契约）。
        assert_eq!(body["skills"], body["items"]);
        items
    }

    async fn workspace_listing(
        state: &AppState,
        principal: &Principal,
        workspace: &Workspace,
        include_disabled: bool,
    ) -> Vec<Value> {
        let Json(body) = list_workspace(
            State(state.clone()),
            principal.clone(),
            AxumPath(workspace.id.to_string()),
            Query(ListQuery {
                workspace_id: None,
                include_disabled,
                all_scopes: false,
            }),
        )
        .await
        .expect("列工作区技能");
        body["items"].as_array().expect("items").clone()
    }

    fn names(items: &[Value]) -> Vec<String> {
        items
            .iter()
            .map(|item| item["name"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    fn find<'a>(items: &'a [Value], name: &str) -> Option<&'a Value> {
        items.iter().find(|item| item["name"] == name)
    }

    /// 空列表也返回全部内置技能，形状是只读 platform，计数是整包实数。
    #[tokio::test]
    async fn platform_skills_are_listed_by_default() {
        let (state, principal, _workspace) = fixture().await;
        let items = user_listing(&state, &principal, false, false).await;

        let mut expected: Vec<String> = crate::platform_skills::PLATFORM_SKILLS
            .iter()
            .map(|skill| skill.name.to_owned())
            .collect();
        expected.sort();
        assert_eq!(names(&items), expected, "内置技能都要出现，并按名字排序");
        assert_eq!(
            items.len(),
            crate::platform_skills::PLATFORM_SKILLS.len(),
            "清单数量 = assets/skills 下的资产数"
        );
        // 抽样钉住"新迁进来的也在"：只靠 PLATFORM_SKILLS 自比会漏掉整段漏注册。
        for name in ["a-share-limit-up", "dcf-model", "run-workflow", "xlsx"] {
            assert!(names(&items).iter().any(|item| item == name), "{name} 缺席");
        }
        for item in &items {
            assert_eq!(item["origin"], "platform", "{item}");
            assert_eq!(item["scope"], "platform");
            assert_eq!(item["enabled"], true, "内置不可停用");
            assert_eq!(item["editable"], false);
            assert_eq!(item["deletable"], false);
            assert_eq!(item["shadows_inherited"], false);
            assert_eq!(item["plugin_id"], Value::Null);
            assert_eq!(item["disabled_scope"], Value::Null);
            assert_eq!(item["tool_count"], 0, "不把工具面冒充成技能工具");
            assert_eq!(item["tools"], json!([]));
            assert!(
                item["description"].as_str().is_some_and(|d| !d.is_empty()),
                "描述来自 SKILL.md frontmatter: {item}"
            );
            assert!(item["size_bytes"].as_u64().unwrap_or(0) > 0);
        }
        // 计数是**整包**的实数，不是"入口一行"：多文件技能的行必须与 `PlatformSkill` 一致，
        // 否则前端会以为一个带 10 个脚本的技能只有 1 个文件、点开只有一个文件。
        for skill in crate::platform_skills::PLATFORM_SKILLS {
            let row = find(&items, skill.name).expect("每一项都要有一行");
            assert_eq!(
                row["file_count"].as_u64(),
                Some(skill.files.len() as u64),
                "{name} 的 file_count 不是整包文件数",
                name = skill.name
            );
            assert_eq!(
                row["size_bytes"].as_u64(),
                Some(skill.size_bytes()),
                "{name} 的 size_bytes 不是整包字节数",
                name = skill.name
            );
        }
        assert!(
            crate::platform_skills::PLATFORM_SKILLS
                .iter()
                .any(|skill| skill.files.len() > 1),
            "至少要有一个多文件内置技能，否则上面的断言退化成单文件"
        );
    }

    /// 带 `scripts/` 的多文件内置技能：详情把整包文件一起交出去，而不是只有 SKILL.md。
    #[tokio::test]
    async fn multi_file_platform_skill_content_lists_every_file() {
        let (state, principal, _workspace) = fixture().await;
        let Some(skill) = crate::platform_skills::PLATFORM_SKILLS
            .iter()
            .find(|skill| skill.files.len() > 1)
        else {
            panic!("至少要有一个多文件内置技能");
        };
        let Json(body) = content(
            State(state.clone()),
            principal.clone(),
            AxumPath(skill.name.to_owned()),
            Query(ContentQuery::default()),
        )
        .await
        .expect("读多文件内置技能");
        assert_eq!(body["file_count"], skill.files.len());
        assert_eq!(body["size_bytes"], skill.size_bytes());
        let files = body["files"].as_object().expect("files 是对象");
        assert_eq!(files.len(), skill.files.len());
        for (path, text) in skill.files {
            assert_eq!(files[*path].as_str(), Some(*text), "缺文件: {path}");
        }
        // 随包脚本必须真的在 `files` 里（不是只把入口塞进去）。
        let subdir = skill
            .files
            .iter()
            .map(|(path, _)| *path)
            .find(|path| path.contains('/'))
            .unwrap_or_else(|| panic!("{} 没有子目录文件", skill.name));
        assert!(files.contains_key(subdir), "缺子目录文件: {subdir}");
        // `content` 仍然是入口正文，不是整包拼接。
        assert_eq!(body["content"].as_str(), Some(skill.content));
    }

    /// 用户级同名技能遮住内置项：内置行消失，用户行标 `shadows_inherited`。
    #[tokio::test]
    async fn user_skill_shadows_the_platform_skill() {
        let (state, principal, _workspace) = fixture().await;
        create_skill(&state, None, "morning-note", true).await;

        let items = user_listing(&state, &principal, false, false).await;
        let morning = find(&items, "morning-note").expect("用户行仍在");
        assert_eq!(morning["origin"], "user");
        assert_eq!(morning["shadows_inherited"], true);
        assert_eq!(
            items.len(),
            crate::platform_skills::PLATFORM_SKILLS.len(),
            "一个内置被遮住，用户行补位"
        );
        assert_eq!(
            items
                .iter()
                .filter(|item| item["name"] == "morning-note")
                .count(),
            1,
            "同名只能有一行"
        );
    }

    /// 工作区级同名技能遮住用户级**与**内置：三层只留最上面一行。
    #[tokio::test]
    async fn workspace_skill_shadows_both_lower_tiers() {
        let (state, principal, workspace) = fixture().await;
        create_skill(&state, None, "market-watch", true).await;
        create_skill(&state, Some(workspace.id), "market-watch", true).await;

        let items = workspace_listing(&state, &principal, &workspace, false).await;
        let row = find(&items, "market-watch").expect("工作区行");
        assert_eq!(row["origin"], "workspace");
        assert_eq!(row["shadows_inherited"], true, "遮住了 user + platform");
        assert_eq!(
            items
                .iter()
                .filter(|item| item["name"] == "market-watch")
                .count(),
            1
        );

        // 用户视图（不带 workspace_id）里工作区行不该出现：内置被用户级遮住。
        let user_items = user_listing(&state, &principal, false, false).await;
        // 用户视图看不到工作区级行，市场观察这条由用户级行占据。
        assert_eq!(
            find(&user_items, "market-watch").map(|row| row["origin"].clone()),
            Some(json!("user"))
        );
    }

    /// 停用的用户级技能仍然遮住内置项；`include_disabled` 时内置仍返回（别的名字）。
    #[tokio::test]
    async fn disabled_shadow_keeps_the_platform_row_hidden_and_include_disabled_returns_rows() {
        let (state, principal, _workspace) = fixture().await;
        create_skill(&state, None, "chart-annotation", false).await;

        let enabled_only = user_listing(&state, &principal, false, false).await;
        assert!(
            !names(&enabled_only).contains(&"chart-annotation".to_owned()),
            "停用的用户行不出现，但它仍遮住内置项：{enabled_only:?}"
        );
        assert_eq!(
            enabled_only.len(),
            crate::platform_skills::PLATFORM_SKILLS.len() - 1,
            "内置数 - 被遮住的那个"
        );

        let with_disabled = user_listing(&state, &principal, true, false).await;
        let row = find(&with_disabled, "chart-annotation").expect("停用行回来了");
        assert_eq!(row["origin"], "user");
        assert_eq!(row["enabled"], false);
        assert_eq!(row["shadows_inherited"], true);
        assert_eq!(
            with_disabled.len(),
            crate::platform_skills::PLATFORM_SKILLS.len()
        );
        // 其余 47 个内置仍然按 platform 出现。
        assert_eq!(
            with_disabled
                .iter()
                .filter(|item| item["origin"] == "platform")
                .count(),
            crate::platform_skills::PLATFORM_SKILLS.len() - 1
        );
    }

    /// 内置技能不占配额：`used.skills` 只数 DB 行。
    #[tokio::test]
    async fn platform_skills_do_not_count_toward_the_quota() {
        let (state, principal, _workspace) = fixture().await;
        let Json(body) = limits(State(state.clone()), principal.clone())
            .await
            .expect("读上限");
        assert_eq!(body["used"]["skills"], 0, "内置不占已用名额");
        assert_eq!(body["used"]["bytes"], 0);

        create_skill(&state, None, "my-own-note", true).await;
        let Json(body) = limits(State(state.clone()), principal.clone())
            .await
            .expect("读上限");
        assert_eq!(body["used"]["skills"], 1, "只有 DB 行计数");
        assert_eq!(
            user_listing(&state, &principal, false, false).await.len(),
            crate::platform_skills::PLATFORM_SKILLS.len() + 1,
            "内置数 + 1 用户行"
        );
    }

    /// `GET /skills/{name}/content` 对内置技能可用：详情页能打开，不用 DB 行。
    ///
    /// 形状与 DB/agent 三个来源同形：`files` 是整包（含 `SKILL.md`），`content` 仍是
    /// 入口正文（旧客户端兼容），`file_count`/`size_bytes` 是整包的实数。
    #[tokio::test]
    async fn platform_skill_content_is_readable() {
        let (state, principal, _workspace) = fixture().await;
        let skill = crate::platform_skills::get("morning-note").unwrap();
        let Json(body) = content(
            State(state.clone()),
            principal.clone(),
            AxumPath("morning-note".to_owned()),
            Query(ContentQuery::default()),
        )
        .await
        .expect("读内置技能正文");
        assert_eq!(body["scope"], "platform");
        assert_eq!(body["source"], "platform");
        assert_eq!(body["entry"], "SKILL.md");
        assert_eq!(body["file_count"], skill.files.len());
        assert_eq!(body["size_bytes"], skill.size_bytes());
        // `files` 覆盖整包：每一个随包文件都在，正文逐字节相同。
        let files = body["files"].as_object().expect("files 是对象");
        assert_eq!(files.len(), skill.files.len());
        for (path, text) in skill.files {
            assert_eq!(files[*path].as_str(), Some(*text), "缺文件: {path}");
        }
        let text = body["content"].as_str().expect("正文");
        assert!(text.contains("# Morning Note"), "{text:.80}");
        assert!(text.starts_with("---"), "详情给的是整份 SKILL.md");
        assert_eq!(text, skill.content, "content 恒等于入口文件正文");
        // 单文件技能的字节数就等于入口长度，老行为不变。
        assert_eq!(
            body["size_bytes"].as_u64(),
            Some(skill.content.len() as u64)
        );

        // 真正不存在的名字仍然 404（内置兜底不能把 404 全吞掉）。
        let err = content(
            State(state.clone()),
            principal,
            AxumPath("no-such-skill".to_owned()),
            Query(ContentQuery::default()),
        )
        .await
        .expect_err("未知技能 404");
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
        assert_eq!(err.detail_json()["code"], "skill_not_found");
    }

    /// 工作区磁盘上 agent 自装的同名目录也遮住内置项：列表可见性 = 消息级解析顺序。
    #[tokio::test]
    async fn agent_installed_directory_shadows_the_platform_skill() {
        let (state, principal, workspace) = fixture().await;
        let root = state.workspace_root(&workspace);
        let dir = root.join(".agents/skills/morning-note");
        std::fs::create_dir_all(&dir).expect("建目录");
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: morning-note\ndescription: 工作区自己的版本\n---\n\n# 本地版\n",
        )
        .expect("写 SKILL.md");

        let items = workspace_listing(&state, &principal, &workspace, false).await;
        let row = find(&items, "morning-note").expect("agent 行");
        assert_eq!(row["source"], "agent");
        assert_eq!(row["origin"], "workspace");
        assert_eq!(row["shadows_inherited"], true);
        assert_eq!(row["description"], "工作区自己的版本");
        assert_eq!(
            items
                .iter()
                .filter(|item| item["name"] == "morning-note")
                .count(),
            1
        );
    }

    /// all_scopes 视图也合并内置层，并且工作区级同名行遮住它。
    #[tokio::test]
    async fn all_scopes_listing_merges_the_platform_tier() {
        let (state, principal, workspace) = fixture().await;
        create_skill(&state, Some(workspace.id), "earnings-preview", true).await;

        let items = user_listing(&state, &principal, false, true).await;
        let row = find(&items, "earnings-preview").expect("工作区行");
        assert_eq!(row["origin"], "workspace");
        assert_eq!(row["shadows_inherited"], true);
        assert_eq!(
            items
                .iter()
                .filter(|item| item["origin"] == "platform")
                .count(),
            47,
            "被工作区行遮住的那一个内置项不再出现（内置数 - 1）"
        );
    }
}
