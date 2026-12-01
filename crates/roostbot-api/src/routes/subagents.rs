//! 子代理**模版目录**（issue #315，P0）。
//!
//! `/api/v1/subagents` 在 dsalpa 里是 subagent 模版 = builtin base + 用户层
//! custom / override，**不是**"已经 spawn 的子线程列表"。本模块把 v1 的实现
//! 对齐到这个数据模型：
//!
//! - `GET /api/v1/subagents`：builtin 角色目录（`subagent_roles`）+ 用户行
//!   （`user_subagents`，迁移 0092）合并后的 views。不再返回 child threads；
//!   子线程的进度属于任务/子代理 tab（`/threads/{id}/tasks/...`，issue #306）。
//! - `GET /api/v1/subagents/{name}`：一个模版 view。名字不是模版时回落到旧的
//!   子线程详情（兼容批次 9a 的只读面）。
//! - `PUT /api/v1/subagents/{name}`：`version = null` 创建 custom；带 version
//!   修改 custom / 生成或更新 override。version 不一致 → `409 version_conflict`。
//! - `DELETE /api/v1/subagents/{name}`：删除 custom；对 override 是"重置回 base"。
//!
//! ## 合并与版本
//!
//! base 的正文/字段来自编进二进制的 `catalog.json`；用户行只存被覆盖的
//! `fields`、`instructions` 与 `roles`。`version = hash(base 内容 + 有效字段)`，
//! 因此 base 目录更新后，旧版本写入也会被 409 挡住。合并/哈希都在本模块，
//! 存储层只做 CAS（AGENTS.md 第 4 条）。
//!
//! ## 子线程仍可读
//!
//! `GET /subagents/{name}`（name 不是模版时）与 `GET /subagents/{name}/turns`
//! 保留批次 9a 的线程视图；真正取消/发消息走 `subagent_tasks` 的接口。
//! `PUT` / `DELETE` 不再碰 child thread。

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{Method, StatusCode};
use axum::routing::{delete, get, put};
use roostbot_core::ThreadId;
use roostbot_protocol::Thread;
use roostbot_store::{
    HistoryProjection, ProjectionPolicy, StoredThread, SubAgentRecord, UserSubAgent,
    UserSubAgentKind, UserSubAgentWrite,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;
use crate::subagent_roles::{self, RolePreset};

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/subagents", || get(list_subagents)),
    route(Method::GET, "/api/v1/subagents/{name}", || {
        get(get_subagent)
    }),
    route(Method::GET, "/api/v1/subagents/{name}/turns", || {
        get(list_turns)
    }),
    route(Method::PUT, "/api/v1/subagents/{name}", || {
        put(update_subagent)
    }),
    route(Method::DELETE, "/api/v1/subagents/{name}", || {
        delete(remove_subagent)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 自定义子代理的数量上限（前端 `limits.max_custom`）。
const MAX_CUSTOM_SUBAGENTS: usize = 50;
/// `description` 的字符上限（与 dsalpha `DESCRIPTION_MAX` 一致）。
const DESCRIPTION_MAX: usize = 400;
/// `instructions` 的字节上限。它会整段进模型上下文，给一个防呆值。
const INSTRUCTIONS_MAX_BYTES: usize = 40_000;
/// 模版名长度上限（`apps/web/.../subagentText.ts::NAME_PATTERN`）。
const NAME_MAX_CHARS: usize = 48;
/// 保留名：`main` 是"代理自己"，不能被用户模版占用。
const RESERVED_NAMES: &[&str] = &["main"];
/// `SubagentView.tools` 的取值（前端 `SubagentTool`）。
const TOOL_KINDS: &[&str] = &["web", "market_data", "code", "shell"];
/// 可以写进 `user_subagents.fields` 的键（前端 `SubagentFields`）。
const WRITABLE_FIELDS: &[&str] = &[
    "enabled",
    "model",
    "effort",
    "tools",
    "search_provider",
    "search_depth",
    "connectors",
    "brokerages",
    "memory",
    "preferred_connectors",
    "preferred_skills",
    "description",
    "instructions",
    "available_to",
];

/// 顶层外壳：`main` / `connectors` / `skills` / `brokerages` / `limits`。
fn subagents_shell(state: &AppState) -> Value {
    let default_model = state.catalog.default_key();
    json!({
        "main": {
            "model": (!default_model.is_empty()).then_some(default_model),
            "effort": Value::Null,
            "search_provider": Value::Null,
            "search_depth": Value::Null,
        },
        // v1 没有 connector / skill 候选目录；P0 不编造可选项。
        "connectors": [],
        "skills": [],
        "brokerages": { "connected": false },
        "limits": {
            "max_custom": MAX_CUSTOM_SUBAGENTS,
            "description_max": DESCRIPTION_MAX,
            "instructions_max_bytes": INSTRUCTIONS_MAX_BYTES,
        },
    })
}

/// `GET /api/v1/subagents`
pub async fn list_subagents(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let subagents = catalog_views(&state, &principal.user_id).await?;
    let mut body = subagents_shell(&state);
    body["subagents"] = Value::Array(subagents);
    body["next_cursor"] = Value::Null;
    Ok(Json(body))
}

/// `GET /api/v1/subagents/{name}`：优先返回模版 view；不是模版时回落到旧的
/// 子线程详情（batch 9a 的只读面）。
pub async fn get_subagent(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    if let Some(view) = view_by_name(&state, &principal.user_id, &name).await? {
        return Ok(Json(json!({ "subagent": view })));
    }
    let (_, stored, record) = owned_child(&state, &principal, &name).await?;
    let thread = stored.thread.as_ref().ok_or_else(subagent_not_found)?;
    let model_messages = HistoryProjection::project(&stored.items, &ProjectionPolicy::default());
    Ok(Json(json!({
        "subagent": child_thread_view(thread, record.as_ref()),
        "turns": turns_of(&stored).len(),
        "items": stored.items.len(),
        "context_messages": model_messages.len(),
    })))
}

#[derive(Debug, Default, Deserialize)]
pub struct DeleteQuery {
    /// 读到的 `version`；省略 = 不做乐观并发检查。
    #[serde(default)]
    pub version: Option<String>,
}

fn version_conflict() -> ApiError {
    ApiError::conflict_with(json!({ "code": "version_conflict" }))
}

fn subagent_not_found() -> ApiError {
    ApiError::not_found_with(json!({ "code": "subagent_not_found" }))
}

fn invalid_field(field: &str, message: impl Into<String>) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_fields",
        "errors": [{ "field": field, "message": message.into() }],
    }))
}

// ---------------------------------------------------------------- 合并 / 视图

/// 名字 → base。base 目录是编进二进制的 builtin（P2 才接 deployment/plugin）。
fn base_for(name: &str) -> Option<&'static RolePreset> {
    subagent_roles::get(name)
}

/// base 自身内容的稳定指纹（目录更新 → 版本变化）。
fn base_fingerprint(base: &RolePreset) -> String {
    let value = serde_json::to_value(base).unwrap_or(Value::Null);
    roostbot_core::hash::json_fingerprint(&value)
}

/// 版本 = base 内容 + 用户覆盖的有效字段。存储层只做字节比较。
fn version_hash(
    base: Option<&RolePreset>,
    fields: &Value,
    instructions: &str,
    roles: &[String],
) -> String {
    roostbot_core::hash::json_fingerprint(&json!({
        "base": base.map(|base| base.name.clone()),
        "base_hash": base.map(base_fingerprint).unwrap_or_default(),
        "fields": fields,
        "instructions": instructions,
        "roles": roles,
    }))
}

/// 一个没有用户行时的 base 版本（前端拿它做第一次 PUT 的 version）。
fn base_version(base: &RolePreset) -> String {
    version_hash(Some(base), &Value::Object(Map::new()), "", &[])
}

fn row_field<'a>(row: Option<&'a UserSubAgent>, key: &str) -> Option<&'a Value> {
    row?.fields.as_object()?.get(key)
}

fn string_of(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(str::to_owned)
}

/// `inherit` = 跟随线程 / 用户设置；其余字符串是固定值。
fn inheritable_string(value: Option<&Value>, fallback: Option<String>) -> Option<String> {
    match value {
        Some(Value::String(text)) if text == "inherit" => None,
        Some(Value::String(text)) => Some(text.clone()),
        _ => fallback,
    }
}

fn bool_of(value: Option<&Value>, fallback: bool) -> bool {
    value.and_then(Value::as_bool).unwrap_or(fallback)
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// 角色目录里的真实工具名 → 前端 `SubagentTool` 的粗粒度分类。
///
/// 这不是运行层的工具面（P2 才按 merge 后的 definition 编译），只是让模版页
/// 能显示"这个角色大概能做什么"。未知工具忽略，不编造分类。
fn view_tools(names: &[String]) -> Vec<&'static str> {
    let mut tools = Vec::new();
    let has = |name: &str| names.iter().any(|tool| tool == name);
    if has("web_search") || has("news") || has("web_fetch") {
        tools.push("web");
    }
    if has("get_quote") || has("get_daily_prices") || has("get_market_overview") || has("portfolio")
    {
        tools.push("market_data");
    }
    if has("execute_code") {
        tools.push("code");
    }
    if has("run_command") {
        tools.push("shell");
    }
    tools
}

fn default_custom_tools() -> Vec<&'static str> {
    // 与前端 New 表单的 Blank 起点一致（server 对"没有 tools 的 custom"的默认）。
    TOOL_KINDS.to_vec()
}

fn effective_tools(base: Option<&RolePreset>, row: Option<&UserSubAgent>) -> Vec<String> {
    match row_field(row, "tools") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .filter(|name| TOOL_KINDS.contains(name))
            .map(str::to_owned)
            .collect(),
        Some(_) => Vec::new(),
        None => base
            .map_or_else(default_custom_tools, |base| view_tools(&base.tools))
            .into_iter()
            .map(str::to_owned)
            .collect(),
    }
}

fn effective_description(base: Option<&RolePreset>, row: Option<&UserSubAgent>) -> String {
    string_of(row_field(row, "description"))
        .or_else(|| base.map(|base| base.description.clone()))
        .unwrap_or_default()
}

fn effective_instructions(base: Option<&RolePreset>, row: Option<&UserSubAgent>) -> String {
    match row {
        Some(row) if row.kind == UserSubAgentKind::Custom => row.instructions.clone(),
        Some(row) if !row.instructions.trim().is_empty() => row.instructions.clone(),
        _ => base
            .map(|base| base.role_prompt.clone())
            .unwrap_or_default(),
    }
}

fn effective_roles(row: Option<&UserSubAgent>) -> Vec<String> {
    let Some(row) = row else {
        return Vec::new();
    };
    if row.roles.is_empty() {
        string_list(row_field(Some(row), "available_to"))
    } else {
        row.roles.clone()
    }
}

/// base 自己的一组值（前端 `SubagentBaseValues`，用于"重置回什么"）。
fn base_values(base: &RolePreset) -> Value {
    json!({
        "model": Value::Null,
        "effort": Value::Null,
        "tools": view_tools(&base.tools),
        "search_provider": Value::Null,
        "search_depth": Value::Null,
        "connectors": false,
        "brokerages": "off",
        "memory": false,
        "preferred_connectors": [],
        "preferred_skills": base.skills,
        "enabled": true,
    })
}

fn user_fields(row: Option<&UserSubAgent>) -> Vec<String> {
    let Some(row) = row else {
        return Vec::new();
    };
    let mut fields: Vec<String> = row
        .fields
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default();
    if !row.instructions.trim().is_empty() {
        fields.push("instructions".to_owned());
    }
    if !row.roles.is_empty() {
        fields.push("available_to".to_owned());
    }
    fields.sort();
    fields.dedup();
    fields
}

/// base + 用户行 → 前端 `SubagentView`。
fn view_for(base: Option<&RolePreset>, row: Option<&UserSubAgent>) -> Value {
    let custom = row.is_some_and(|row| row.kind == UserSubAgentKind::Custom);
    // override 的 base 被删掉（P2 插件卸载）→ orphan：名字保留，base 为 null。
    let orphan = row.is_some_and(|row| row.kind == UserSubAgentKind::Override) && base.is_none();
    let name = row
        .map(|row| row.name.clone())
        .or_else(|| base.map(|base| base.name.clone()))
        .unwrap_or_default();
    let version = row
        .map(|row| row.version.clone())
        .or_else(|| base.map(base_version))
        .unwrap_or_default();
    let description = effective_description(base, row);
    let instructions = effective_instructions(base, row);
    let mut problems = Vec::new();
    if orphan {
        problems.push(json!({
            "code": "base_removed",
            "detail": row.and_then(|row| row.base_key.clone()),
        }));
    }

    json!({
        "name": name,
        "source": if custom { "custom" } else { "builtin" },
        "plugin": Value::Null,
        "kind": if custom { "custom" } else { "base" },
        "edited": row.is_some_and(|row| row.kind == UserSubAgentKind::Override) && base.is_some(),
        "user_fields": user_fields(row),
        // 前端类型要求 string；base 一定有 description，custom 没有就是空串。
        "description": description,
        "instructions": instructions,
        "enabled": bool_of(row_field(row, "enabled"), true),
        "model": inheritable_string(row_field(row, "model"), None),
        "effort": inheritable_string(row_field(row, "effort"), None),
        "tools": effective_tools(base, row),
        "search_provider": inheritable_string(row_field(row, "search_provider"), None),
        "search_depth": inheritable_string(row_field(row, "search_depth"), None),
        "connectors": bool_of(row_field(row, "connectors"), false),
        "brokerages": string_of(row_field(row, "brokerages")).unwrap_or_else(|| "off".to_owned()),
        "memory": bool_of(row_field(row, "memory"), false),
        "preferred_connectors": string_list(row_field(row, "preferred_connectors")),
        "preferred_skills": match row_field(row, "preferred_skills") {
            Some(Value::Array(_)) => string_list(row_field(row, "preferred_skills")),
            _ => base.map(|base| base.skills.clone()).unwrap_or_default(),
        },
        "available_to": effective_roles(row),
        "base": if orphan { Value::Null } else { base.map_or(Value::Null, base_values) },
        "problems": problems,
        "updated_by": row.and_then(|row| row.updated_by.clone()),
        "updated_thread_id": row.and_then(|row| row.updated_thread_id.clone()),
        "updated_thread_title": Value::Null,
        "updated_at": row.map_or(Value::Null, |row| json!(row.updated_at)),
        "file": Value::Null,
        "version": version,
    })
}

/// builtin 全部 + 用户行。builtin 在前（按目录顺序），其余按存储顺序。
async fn catalog_views(state: &AppState, user_id: &str) -> Result<Vec<Value>, ApiError> {
    let rows = state.stores.user_subagent.list(user_id).await?;
    let mut views = Vec::with_capacity(rows.len() + subagent_roles::all().len());
    let mut used = Vec::new();
    for base in subagent_roles::all() {
        let row = rows
            .iter()
            .find(|row| row.name.eq_ignore_ascii_case(&base.name));
        if let Some(row) = row {
            used.push(row.name.clone());
        }
        views.push(view_for(Some(base), row));
    }
    for row in &rows {
        if used.iter().any(|name| name.eq_ignore_ascii_case(&row.name)) {
            continue;
        }
        // 名字不是 builtin 的行：custom，或 base 已被移除的 orphan override。
        views.push(view_for(None, Some(row)));
    }
    Ok(views)
}

async fn view_by_name(
    state: &AppState,
    user_id: &str,
    name: &str,
) -> Result<Option<Value>, ApiError> {
    Ok(catalog_views(state, user_id)
        .await?
        .into_iter()
        .find(|view| {
            view["name"]
                .as_str()
                .is_some_and(|value| value.eq_ignore_ascii_case(name))
        }))
}

// ---------------------------------------------------------------- 写路径

fn validate_name(name: &str) -> Result<(), ApiError> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err(invalid_field("name", "名字不能为空"));
    };
    let valid = name.chars().count() <= NAME_MAX_CHARS
        && (first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-');
    if !valid {
        return Err(invalid_field(
            "name",
            "名字必须匹配 ^[a-z0-9][a-z0-9-]{0,47}$",
        ));
    }
    if RESERVED_NAMES.contains(&name) {
        return Err(invalid_field("name", format!("{name} 是保留名")));
    }
    Ok(())
}

fn validate_fields(fields: &Map<String, Value>) -> Result<(), ApiError> {
    for (field, value) in fields {
        if !WRITABLE_FIELDS.contains(&field.as_str()) {
            return Err(invalid_field(field, "不支持的字段"));
        }
        match field.as_str() {
            "description" => {
                if let Some(text) = value.as_str() {
                    if text.chars().count() > DESCRIPTION_MAX {
                        return Err(invalid_field(
                            field,
                            format!("description 最多 {DESCRIPTION_MAX} 个字符"),
                        ));
                    }
                } else if !value.is_null() {
                    return Err(invalid_field(field, "description 必须是字符串或 null"));
                }
            }
            "instructions" => {
                if let Some(text) = value.as_str() {
                    if text.len() > INSTRUCTIONS_MAX_BYTES {
                        return Err(invalid_field(
                            field,
                            format!("instructions 最多 {INSTRUCTIONS_MAX_BYTES} 字节"),
                        ));
                    }
                } else if !value.is_null() {
                    return Err(invalid_field(field, "instructions 必须是字符串或 null"));
                }
            }
            "enabled" | "connectors" | "memory" => {
                if !value.is_null() && value.as_bool().is_none() {
                    return Err(invalid_field(field, format!("{field} 必须是布尔值或 null")));
                }
            }
            "model" | "effort" | "search_provider" | "search_depth" => {
                if !value.is_null() && value.as_str().is_none() {
                    return Err(invalid_field(field, format!("{field} 必须是字符串或 null")));
                }
            }
            "brokerages" => {
                if !value.is_null() && !matches!(value.as_str(), Some("off" | "on")) {
                    return Err(invalid_field(field, "brokerages 只能是 off / on"));
                }
            }
            "tools" => {
                let Some(items) = value.as_array() else {
                    if value.is_null() {
                        continue;
                    }
                    return Err(invalid_field(field, "tools 必须是字符串数组或 null"));
                };
                for item in items {
                    let Some(tool) = item.as_str() else {
                        return Err(invalid_field(field, "tools 的元素必须是字符串"));
                    };
                    if !TOOL_KINDS.contains(&tool) {
                        return Err(invalid_field(
                            field,
                            format!("未知的 tool: {tool}（支持 {}）", TOOL_KINDS.join(" / ")),
                        ));
                    }
                }
            }
            "preferred_connectors" | "preferred_skills" | "available_to" => {
                let Some(items) = value.as_array() else {
                    if value.is_null() {
                        continue;
                    }
                    return Err(invalid_field(
                        field,
                        format!("{field} 必须是字符串数组或 null"),
                    ));
                };
                if items.iter().any(|item| item.as_str().is_none()) {
                    return Err(invalid_field(field, format!("{field} 的元素必须是字符串")));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// `start_from`：把来源 view 的有效值播种进新 custom。返回
/// `(fields, instructions, roles)`；来源不存在时返回 `None`。
async fn seeded_from(
    state: &AppState,
    user_id: &str,
    source_name: &str,
) -> Result<Option<(Map<String, Value>, String, Vec<String>)>, ApiError> {
    let base = base_for(source_name);
    let row = state.stores.user_subagent.get(user_id, source_name).await?;
    if base.is_none() && row.is_none() {
        return Ok(None);
    }

    let tools = effective_tools(base, row.as_ref());
    let description = effective_description(base, row.as_ref());
    let instructions = effective_instructions(base, row.as_ref());
    let roles = effective_roles(row.as_ref());

    let mut fields = Map::new();
    fields.insert("description".to_owned(), Value::String(description));
    fields.insert(
        "tools".to_owned(),
        Value::Array(tools.into_iter().map(Value::String).collect()),
    );
    for (key, value) in [
        (
            "model",
            inheritable_string(row_field(row.as_ref(), "model"), None),
        ),
        (
            "effort",
            inheritable_string(row_field(row.as_ref(), "effort"), None),
        ),
        (
            "search_provider",
            inheritable_string(row_field(row.as_ref(), "search_provider"), None),
        ),
        (
            "search_depth",
            inheritable_string(row_field(row.as_ref(), "search_depth"), None),
        ),
    ] {
        if let Some(value) = value {
            fields.insert(key.to_owned(), Value::String(value));
        }
    }
    if bool_of(row_field(row.as_ref(), "connectors"), false) {
        fields.insert("connectors".to_owned(), Value::Bool(true));
    }
    if string_of(row_field(row.as_ref(), "brokerages")).as_deref() == Some("on") {
        fields.insert("brokerages".to_owned(), Value::String("on".to_owned()));
    }
    if bool_of(row_field(row.as_ref(), "memory"), false) {
        fields.insert("memory".to_owned(), Value::Bool(true));
    }
    let preferred_connectors = string_list(row_field(row.as_ref(), "preferred_connectors"));
    if !preferred_connectors.is_empty() {
        fields.insert(
            "preferred_connectors".to_owned(),
            Value::Array(
                preferred_connectors
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ),
        );
    }
    let preferred_skills = match row_field(row.as_ref(), "preferred_skills") {
        Some(Value::Array(_)) => string_list(row_field(row.as_ref(), "preferred_skills")),
        _ => base.map(|base| base.skills.clone()).unwrap_or_default(),
    };
    if !preferred_skills.is_empty() {
        fields.insert(
            "preferred_skills".to_owned(),
            Value::Array(preferred_skills.into_iter().map(Value::String).collect()),
        );
    }
    if !bool_of(row_field(row.as_ref(), "enabled"), true) {
        fields.insert("enabled".to_owned(), Value::Bool(false));
    }

    Ok(Some((fields, instructions, roles)))
}

/// `PUT /api/v1/subagents/{name}`：创建 custom / 更新 override。
pub async fn update_subagent(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, ApiError> {
    validate_name(&name)?;
    let Json(body) = body.ok_or_else(|| {
        ApiError::BadRequest("请求体必须是 JSON 对象（version + fields）".to_owned())
    })?;
    let object = body
        .as_object()
        .ok_or_else(|| ApiError::BadRequest("请求体必须是 JSON 对象".to_owned()))?;
    let version = object.get("version").and_then(Value::as_str);
    let start_from = object.get("start_from").and_then(Value::as_str);
    let empty = Map::new();
    let incoming = match object.get("fields") {
        Some(fields) => fields
            .as_object()
            .ok_or_else(|| ApiError::BadRequest("fields 必须是 JSON 对象".to_owned()))?,
        None => &empty,
    };
    validate_fields(incoming)?;

    let base = base_for(&name);
    let row = state
        .stores
        .user_subagent
        .get(&principal.user_id, &name)
        .await?;

    // 乐观并发：version=null 只能新建；带 version 时必须与当前有效版本一致。
    let current_version = row
        .as_ref()
        .map(|row| row.version.clone())
        .or_else(|| base.map(base_version));
    match version {
        None => {
            if current_version.is_some() {
                // 名字已被 builtin / 用户行占用。
                return Err(version_conflict());
            }
            if base.is_none() {
                let custom = state
                    .stores
                    .user_subagent
                    .list(&principal.user_id)
                    .await?
                    .into_iter()
                    .filter(|row| row.kind == UserSubAgentKind::Custom)
                    .count();
                if custom >= MAX_CUSTOM_SUBAGENTS {
                    return Err(ApiError::conflict_with(json!({
                        "code": "max_custom",
                        "max": MAX_CUSTOM_SUBAGENTS,
                    })));
                }
            }
        }
        Some(expected) => {
            let Some(current) = current_version else {
                return Err(subagent_not_found());
            };
            if current != expected {
                return Err(version_conflict());
            }
        }
    }

    // 现有行作底；新建 custom 可以从 `start_from` 复制一份有效值。
    let (mut next_fields, mut instructions, mut roles) = match &row {
        Some(row) => (
            row.fields.as_object().cloned().unwrap_or_default(),
            row.instructions.clone(),
            row.roles.clone(),
        ),
        None => match start_from {
            Some(source) if version.is_none() => seeded_from(&state, &principal.user_id, source)
                .await?
                .unwrap_or_default(),
            _ => (Map::new(), String::new(), Vec::new()),
        },
    };

    for (field, value) in incoming {
        match field.as_str() {
            // 两列是独立字段：null = 清空（override 回到 base；custom 就是空）。
            "instructions" => {
                instructions = value.as_str().map(str::to_owned).unwrap_or_default();
            }
            "available_to" => {
                roles = if value.is_null() {
                    Vec::new()
                } else {
                    string_list(Some(value))
                };
            }
            _ => {
                if value.is_null() {
                    next_fields.remove(field);
                } else {
                    next_fields.insert(field.clone(), value.clone());
                }
            }
        }
    }

    // override 被清空 = 重置回 base，不留一行空覆盖。
    if base.is_some() && next_fields.is_empty() && instructions.is_empty() && roles.is_empty() {
        if let Some(row) = &row {
            state
                .stores
                .user_subagent
                .delete(&principal.user_id, &name, Some(&row.version))
                .await?;
        }
        return Ok(Json(view_for(base, None)));
    }

    let next_fields = Value::Object(next_fields);
    let next_version = version_hash(base, &next_fields, &instructions, &roles);
    let write = UserSubAgentWrite {
        kind: if base.is_some() {
            UserSubAgentKind::Override
        } else {
            UserSubAgentKind::Custom
        },
        base_key: base.map(|base| base.name.clone()),
        fields: next_fields,
        instructions,
        roles,
        version: next_version,
        updated_by: Some("user".to_owned()),
        updated_thread_id: None,
    };
    let record = match &row {
        Some(row) => {
            state
                .stores
                .user_subagent
                .update(&principal.user_id, &name, write, &row.version)
                .await?
        }
        None => {
            state
                .stores
                .user_subagent
                .create(&principal.user_id, &name, write)
                .await?
        }
    };
    Ok(Json(view_for(base, Some(&record))))
}

/// `DELETE /api/v1/subagents/{name}`：删除 custom / 清除 override（重置）。
pub async fn remove_subagent(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<DeleteQuery>,
) -> Result<StatusCode, ApiError> {
    let Some(row) = state
        .stores
        .user_subagent
        .get(&principal.user_id, &name)
        .await?
    else {
        return Err(subagent_not_found());
    };
    if let Some(expected) = query.version.as_deref()
        && expected != row.version
    {
        return Err(version_conflict());
    }
    state
        .stores
        .user_subagent
        .delete(&principal.user_id, &name, query.version.as_deref())
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------- 子线程只读面（兼容）

/// 子代理视图（旧形状：child thread）。只在 `{name}` 不是模版、且确实是一个
/// 属于当前用户的子线程时使用。
fn child_thread_view(thread: &Thread, record: Option<&SubAgentRecord>) -> Value {
    let metadata = thread.settings.metadata.as_ref();
    let persona = metadata.and_then(|meta| meta.persona.clone());
    json!({
        "name": thread.id.to_string(),
        // issue #306：登记表的短名字 `sa-xxxxxxxx`（前端 live 车道的 key 是
        // `task:sa-xxx`；刷新 list 只有 UUID 会建出第二张卡）。加性字段：
        // 没有登记行的老线程为 null；`name` 仍是线程 UUID（dsalpha 既有契约）。
        "task_id": record.map(|record| record.name.clone()),
        "thread_id": thread.id.to_string(),
        "parent_thread_id": thread.parent_thread_id.map(|parent| parent.to_string()),
        "title": thread.title,
        "description": metadata.and_then(|meta| meta.description.clone()),
        "persona": persona,
        "model": thread.settings.model,
        "version": thread.updated_at,
        "updated_at": thread.updated_at,
        "role": record.and_then(|record| record.role.clone()),
        "status": record.map(|record| record.status.as_str()),
        "depth": record.map(|record| record.depth),
        "summary": record.and_then(|record| record.summary.clone()),
        "created_at": record.map(|record| record.created_at.clone()),
        "source": "custom",
        "plugin": Value::Null,
        "kind": "custom",
        "edited": false,
        "user_fields": [],
        "instructions": persona.unwrap_or_default(),
        "enabled": true,
        "effort": Value::Null,
        "tools": [],
        "search_provider": Value::Null,
        "search_depth": Value::Null,
        "connectors": false,
        "brokerages": "off",
        "memory": false,
        "preferred_connectors": [],
        "preferred_skills": [],
        "available_to": [],
        "base": Value::Null,
        "problems": [],
        "updated_by": Value::Null,
        "updated_thread_id": Value::Null,
        "updated_thread_title": Value::Null,
        "file": Value::Null,
    })
}

/// 解析 `{name}`：短名字（`sa-…`，登记表里有）或线程 id（批次 9a 的旧形状）。
async fn resolve_name(
    state: &AppState,
    name: &str,
) -> Result<(ThreadId, Option<SubAgentRecord>), ApiError> {
    if let Ok(thread_id) = name.parse::<ThreadId>() {
        let record = state.stores.subagent.by_thread(thread_id).await?;
        return Ok((thread_id, record));
    }
    match state.stores.subagent.get(name).await? {
        Some(record) => Ok((record.thread_id, Some(record))),
        None => Err(subagent_not_found()),
    }
}

/// 取一个**属于当前用户的子代理线程**。不是子代理 / 不是自己的都 404。
async fn owned_child(
    state: &AppState,
    principal: &Principal,
    name: &str,
) -> Result<(ThreadId, StoredThread, Option<SubAgentRecord>), ApiError> {
    let (thread_id, record) = resolve_name(state, name).await?;
    let threads = state.stores.thread.as_ref();
    let stored = match threads.load(thread_id).await {
        Ok(stored) => stored,
        Err(roostbot_store::StoreError::NotFound(_)) => return Err(subagent_not_found()),
        Err(err) => return Err(err.into()),
    };
    let Some(thread) = stored.thread.as_ref() else {
        return Err(subagent_not_found());
    };
    if thread.parent_thread_id.is_none() {
        return Err(subagent_not_found());
    }
    if threads.owner(thread_id).await?.as_deref() != Some(&principal.user_id) {
        return Err(subagent_not_found());
    }
    Ok((thread_id, stored, record))
}

/// `GET /api/v1/subagents/{name}/turns`（旧形状，child thread 的回合）。
pub async fn list_turns(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let (_, stored, record) = owned_child(&state, &principal, &name).await?;
    let thread = stored.thread.as_ref().ok_or_else(subagent_not_found)?;
    Ok(Json(json!({
        "subagent": child_thread_view(thread, record.as_ref()),
        "turns": turns_of(&stored),
    })))
}

/// items → 回合视图。`turn_id` 只用于分组，**不**回显。
fn turns_of(stored: &StoredThread) -> Vec<Value> {
    let mut turns: Vec<(uuid::Uuid, Vec<Value>)> = Vec::new();
    for item in &stored.items {
        let key = item.turn_id.as_uuid();
        let value = serde_json::to_value(item).unwrap_or(Value::Null);
        match turns.iter_mut().find(|(turn_id, _)| *turn_id == key) {
            Some((_, grouped)) => grouped.push(value),
            None => turns.push((key, vec![value])),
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
