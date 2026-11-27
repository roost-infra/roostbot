//! bot 的领域操作：**HTTP 与 agent 工具共用的唯一实现**。
//!
//! 为什么单独一层：`create_bot` 工具必须是**薄包装**——它不能自己拼 SQL，也不能
//! 自己校验字段（身份层规则见 `docs/batches/batch-06-multi-agent.md`）。把
//! `POST /api/v1/bots` 的实现原样搬到这里，两条入口（`routes/bots.rs` 的 handler 与
//! `bot_tools.rs` 的 `BotDirectory`）就只差一个响应体，校验 / 上限 / 默认值 / 归属
//! 只有一份。
//!
//! 边界（没有变）：
//! - bot 只属于一个用户，非 owner 一律 404（[`resolve`] 用 `bot_for_user` 过滤）；
//! - bot 归属一个工作区：显式指定时必须是**自己的**工作区，否则 400
//!   `workspace_not_found`（不泄露它是否存在）；省略 = 自己的 Home；
//! - `POST /bots` 只建 `analyst`：`chief_of_staff` 是 Home 的派生身份。

use roostbot_core::WorkspaceId;
use roostbot_protocol::Workspace;
use roostbot_store::{Bot, NewBot};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::bot::BotError;
use crate::state::AppState;

/// 每个用户的 bot 上限（`GET /bots` 回给前端展示）。
pub const MAX_BOTS_PER_USER: usize = 20;
const MAX_NAME_CHARS: usize = 120;
/// 列表类字段（skills / tools / memory_scopes）的条数上限。
const MAX_LIST_ITEMS: usize = 64;
/// HTTP 手建只允许 `analyst`。`chief_of_staff` 是 Home 的**派生身份**：
/// 由 resolver 懒创建（`created_by = "system"`），不接受客户端指定。
const ROLE_ANALYST: &str = "analyst";
const DEFAULT_RUNTIME: &str = "harness";

pub(crate) fn parse_uuid(raw: &str, field: &str) -> Result<Uuid, BotError> {
    Uuid::parse_str(raw).map_err(|_| {
        BotError::bad_request(json!({ "code": "invalid_uuid", "field": field, "value": raw }))
    })
}

pub(crate) fn normalize_name(raw: &str) -> Result<String, BotError> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(BotError::bad_request(json!({
            "code": "invalid_name",
            "max_chars": MAX_NAME_CHARS,
        })));
    }
    Ok(name.to_owned())
}

pub(crate) fn normalize_role(raw: Option<&str>) -> Result<String, BotError> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None | Some(ROLE_ANALYST) => Ok(ROLE_ANALYST.to_owned()),
        Some(other) => Err(BotError::bad_request(json!({
            "code": "invalid_role",
            "role": other,
            "allowed": [ROLE_ANALYST],
        }))),
    }
}

pub(crate) fn normalize_runtime(raw: Option<&str>) -> String {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_RUNTIME)
        .to_owned()
}

pub(crate) fn normalize_model(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// 列表类字段：去空白、丢空串、去重（保持顺序），并限制条数。
pub(crate) fn normalize_list(field: &'static str, raw: &[String]) -> Result<Vec<String>, BotError> {
    let mut cleaned: Vec<String> = Vec::with_capacity(raw.len());
    for item in raw {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        if !cleaned.iter().any(|existing| existing == item) {
            cleaned.push(item.to_owned());
        }
    }
    if cleaned.len() > MAX_LIST_ITEMS {
        return Err(BotError::bad_request(json!({
            "code": "too_many_items",
            "field": field,
            "limit": MAX_LIST_ITEMS,
        })));
    }
    Ok(cleaned)
}

pub(crate) fn normalize_approval(raw: &str) -> Result<roostbot_store::ApprovalMode, BotError> {
    let raw = raw.trim();
    roostbot_store::ApprovalMode::parse(raw).ok_or_else(|| {
        BotError::bad_request(json!({
            "code": "invalid_approval",
            "approval": raw,
            "allowed": ["ask", "edits", "auto", "full"],
        }))
    })
}

pub(crate) fn normalize_status(raw: &str) -> Result<roostbot_store::BotStatus, BotError> {
    let raw = raw.trim();
    roostbot_store::BotStatus::parse(raw).ok_or_else(|| {
        BotError::bad_request(json!({
            "code": "invalid_status",
            "status": raw,
            "allowed": ["active", "paused"],
        }))
    })
}

/// 头像必须是 JSON 对象（`{}` 是默认值）。
pub(crate) fn normalize_avatar(raw: &Value) -> Result<Value, BotError> {
    if raw.is_object() {
        Ok(raw.clone())
    } else {
        Err(BotError::bad_request(json!({
            "code": "invalid_avatar",
            "hint": "avatar 必须是 JSON 对象",
        })))
    }
}

/// `primary_thread_id` 的可选 UUID。
pub(crate) fn normalize_thread_ref(raw: Option<&str>) -> Result<Option<Uuid>, BotError> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        None => Ok(None),
        Some(raw) => Uuid::parse_str(raw).map(Some).map_err(|_| {
            BotError::bad_request(json!({
                "code": "invalid_uuid",
                "field": "primary_thread_id",
                "value": raw,
            }))
        }),
    }
}

pub(crate) fn default_memory_scopes() -> Vec<String> {
    roostbot_store::DEFAULT_MEMORY_SCOPES
        .iter()
        .map(|scope| (*scope).to_owned())
        .collect()
}

/// 建一个 bot 的**原始**参数（与 `POST /bots` 的请求体一一对应，字段未经校验）。
///
/// 校验 / 默认值在 [`create`] 里：工具侧只填 name / persona / model / skills，
/// 其余走与 HTTP 相同的默认值。
#[derive(Debug, Default)]
pub(crate) struct BotDraft {
    pub name: String,
    pub role: Option<String>,
    pub runtime: Option<String>,
    pub model: Option<String>,
    /// 归属的工作区（原始字符串；省略 = 用户的 Home）。
    pub workspace_id: Option<String>,
    pub persona: Option<String>,
    pub avatar: Option<Value>,
    pub provider: Option<String>,
    pub skills: Option<Vec<String>>,
    pub tools_allow: Option<Vec<String>>,
    pub tools_deny: Option<Vec<String>>,
    pub approval: Option<String>,
    pub memory_scopes: Option<Vec<String>>,
    pub status: Option<String>,
}

impl BotDraft {
    /// 工具侧的最小草稿：一个 analyst（其余列走默认值）。
    pub(crate) fn analyst(
        name: impl Into<String>,
        persona: impl Into<String>,
        model: Option<String>,
        skills: Vec<String>,
    ) -> Self {
        Self {
            name: name.into(),
            persona: Some(persona.into()),
            model,
            skills: Some(skills),
            ..Self::default()
        }
    }
}

/// 建 bot 时的工作区归属。
///
/// 显式指定 → 必须是**自己的**工作区（别人的 → 400 `workspace_not_found`，
/// 不泄露它是否存在）；省略 → 自己的 Home（`ensure_home` 幂等）。
async fn bot_workspace(
    state: &AppState,
    user_id: &str,
    raw: Option<&str>,
) -> Result<Workspace, BotError> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(state
            .stores
            .workspace
            .ensure_home(crate::conversation::home_workspace(state, user_id))
            .await?);
    };
    let workspace_id = parse_uuid(raw, "workspace_id")?;
    state
        .stores
        .workspace
        .get(WorkspaceId::from_uuid(workspace_id))
        .await?
        .filter(|workspace| workspace.owner_id == user_id)
        .ok_or_else(|| {
            BotError::bad_request(json!({
                "code": "workspace_not_found",
                "workspace_id": workspace_id,
            }))
        })
}

/// 建一个 bot（`POST /api/v1/bots` 与 `create_bot` 工具的共同实现）。
pub(crate) async fn create(
    state: &AppState,
    user_id: &str,
    draft: BotDraft,
) -> Result<Bot, BotError> {
    let name = normalize_name(&draft.name)?;
    let role = normalize_role(draft.role.as_deref())?;
    let runtime = normalize_runtime(draft.runtime.as_deref());

    let existing = state
        .stores
        .bots
        .list_bots(user_id, MAX_BOTS_PER_USER)
        .await?;
    if existing.len() >= MAX_BOTS_PER_USER {
        return Err(BotError::Conflict(json!({
            "code": "bot_limit_reached",
            "limit": MAX_BOTS_PER_USER,
        })));
    }

    let workspace = bot_workspace(state, user_id, draft.workspace_id.as_deref()).await?;
    let approval = match draft.approval.as_deref() {
        Some(raw) => normalize_approval(raw)?,
        None => roostbot_store::ApprovalMode::default(),
    };
    let status = match draft.status.as_deref() {
        Some(raw) => normalize_status(raw)?,
        None => roostbot_store::BotStatus::default(),
    };
    let avatar = match &draft.avatar {
        Some(avatar) => normalize_avatar(avatar)?,
        None => json!({}),
    };

    state
        .stores
        .bots
        .create_bot(NewBot {
            id: Uuid::now_v7(),
            user_id: user_id.to_owned(),
            workspace_id: Some(workspace.id.as_uuid()),
            name,
            role,
            runtime,
            persona: draft
                .persona
                .as_deref()
                .map(str::trim)
                .unwrap_or_default()
                .to_owned(),
            avatar,
            provider: normalize_model(draft.provider.as_deref()),
            model: normalize_model(draft.model.as_deref()),
            skills: normalize_list("skills", draft.skills.as_deref().unwrap_or_default())?,
            tools_allow: normalize_list(
                "tools_allow",
                draft.tools_allow.as_deref().unwrap_or_default(),
            )?,
            tools_deny: normalize_list(
                "tools_deny",
                draft.tools_deny.as_deref().unwrap_or_default(),
            )?,
            approval,
            memory_scopes: match draft.memory_scopes.as_deref() {
                Some(scopes) => normalize_list("memory_scopes", scopes)?,
                None => default_memory_scopes(),
            },
            status,
            primary_thread_id: None,
            created_by: user_id.to_owned(),
        })
        .await
        .map_err(BotError::from)
}

/// 当前用户的活 bot，可按工作区过滤（`None` = 不过滤），新的在前。
pub(crate) async fn list_in_workspace(
    state: &AppState,
    user_id: &str,
    workspace_id: Option<Uuid>,
    limit: usize,
) -> Result<Vec<Bot>, BotError> {
    let bots = state.stores.bots.list_bots(user_id, limit).await?;
    Ok(bots
        .into_iter()
        .filter(|bot| workspace_id.is_none_or(|workspace| bot.workspace_id == Some(workspace)))
        .collect())
}

/// 按 `bot_id` 或**精确名字**（大小写不敏感）找当前用户、当前工作区的 bot。
///
/// 找不到 → `None`（调用方自己决定是 404 还是"没有这个分析师"）。归属过滤在
/// 存储层（`bot_for_user`）与这里的工作区过滤里，跨用户 / 跨工作区都不会命中。
pub(crate) async fn resolve(
    state: &AppState,
    user_id: &str,
    workspace_id: Option<Uuid>,
    reference: &str,
) -> Result<Option<Bot>, BotError> {
    let reference = reference.trim();
    if reference.is_empty() {
        return Ok(None);
    }
    if let Ok(bot_id) = Uuid::parse_str(reference) {
        let bot = state.stores.bots.bot_for_user(user_id, bot_id).await?;
        return Ok(bot.filter(|bot| workspace_id.is_none_or(|ws| bot.workspace_id == Some(ws))));
    }
    let lowered = reference.to_lowercase();
    let bots = list_in_workspace(state, user_id, workspace_id, MAX_BOTS_PER_USER).await?;
    Ok(bots
        .into_iter()
        .find(|bot| bot.name.to_lowercase() == lowered))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_trimmed_and_bounded() {
        assert_eq!(normalize_name("  分析员  ").unwrap(), "分析员");
        assert!(normalize_name("   ").is_err());
        assert!(normalize_name(&"x".repeat(MAX_NAME_CHARS + 1)).is_err());
    }

    #[test]
    fn only_analyst_may_be_created_over_http() {
        assert_eq!(normalize_role(None).unwrap(), ROLE_ANALYST);
        assert_eq!(normalize_role(Some(" analyst ")).unwrap(), ROLE_ANALYST);
        assert!(normalize_role(Some("chief_of_staff")).is_err());
    }

    #[test]
    fn lists_are_cleaned_and_deduplicated() {
        let cleaned = normalize_list("skills", &[" a ".to_owned(), "a".to_owned(), String::new()])
            .expect("合法列表");
        assert_eq!(cleaned, ["a"]);
    }
}
