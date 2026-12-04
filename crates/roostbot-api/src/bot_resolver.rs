//! 回合的身份：**这一轮以哪个 bot 的身份跑**（批次 6b）。
//!
//! 对齐 dsalpha `src/server/services/bots/resolver.py`：bot 是会话层的身份，
//! 线程属于它。每回合入口（`POST /threads/{id}/messages` 与 `automation_fire`
//! 共用的 `turn::start_turn`）先问这里一次，答案决定四件事：
//!
//! 1. **哪个模型**（身份带模型，见 [`choose_model`]）；
//! 2. **工具面**（`tools_allow` / `tools_deny`，见 [`narrow_tools`]）；
//! 3. **哪些工具要审批**（`approval` 档，见 [`guarded_tools`]）；
//! 4. **记忆范围**（`memory_scopes`，见 [`memory_scopes`]）与**技能白名单**
//!    （`skills`）：回合内按它们裁剪 `.agents/*` 挂载点（批次 6d，落点在
//!    `routes::workspaces::workspace_composite_fs` + `conversation::turn_workspace_fs`）。
//!
//! ## resolver 的分支（顺序是契约；issue #61 起默认身份只用于改绑）
//!
//! 1. 线程自己带 `bot_id` → 用它（bot 已删或不属于这个用户 → 落到地方默认，并改绑；
//!    被暂停 → 409，见任务 D 的 [`ApiError::bot_paused`]）；
//! 2. 线程**没有** `bot_id` → `None`：**不自动绑 bot**。普通新建对话是 generic
//!    roostbot，工具全量、system 没有身份段。显式入口（Bot 卡片 / `/chat?bot=`）
//!    在建线程时就把 `bot_id` 写进线程，因此走分支 1；
//! 3. 分支 1 的 bot 不解析时才找"地方的默认身份"：Home 懒创建 `chief_of_staff`
//!    （`created_by = "system"`），其它工作区取最老的 analyst
//!    （[`roostbot_store::BotStore::default_bot_for_workspace`]），并**强制改绑**；
//! 4. 都没有 → `None`：不报错，legacy 线程照旧跑。
//!
//! 分支 1 命中且线程还没有 `bot_id` 时**盖一次**
//! （`update threads set bot_id = $1 where id = $2 and bot_id is null`），
//! 之后不再写：`stamp_bot(..., force = false)` 的 SQL 在数据库里保证这一点。
//!
//! 与 dsalpha 的**有意差异**：
//! - 没有显式 `bot_id` 的线程不自动绑工作区 analyst / Home CoS（issue #61，
//!   方案 A）。dsalpha 的 resolver 会落到地方默认；静默绑定会把用户的普通对话
//!   窄化成某个 Analyst 的工具面，用户并没有选择它。
//! - 非 Home 工作区**不**懒创建 analyst（dsalpha 的 `ensure_workspace_bot` 会建）。
//!   我们的分析师由迁移回填、或用户显式 `POST /bots` 建。
//! - bot 行对**存量** 0010 行允许 `workspace_id` 为空（迁移里只能回填到 Home）；
//!   所以"bot 属于别的地方"这条只在 bot 有 workspace 时才判。
//!
//! ## paused 的边界
//!
//! `paused` 的 bot **不回答**：发送被拒（409 `bot_paused`），但线程、events、历史
//! 仍然可读（dsalpha：threads stay readable）。拒绝发生在**盖章之前**：
//! 一次被拒的发送不该留下归属写入。

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use roostbot_agent::builtin::ApprovalGate;
use roostbot_agent::message::ToolCall;
use roostbot_agent::middleware::{Flow, Middleware, TurnCtx};
use roostbot_agent::tool::{ToolEffects, ToolRegistry, ToolSurface};
use roostbot_core::{ActionKind, ThreadId};
use roostbot_grant::ToolPermissions;
use roostbot_protocol::Workspace;
use roostbot_store::{ApprovalMode, Bot, BotStatus, ROLE_ANALYST, ROLE_CHIEF_OF_STAFF, StoreError};

use crate::approval_broker::{self, DEFAULT_GUARDED_TOOLS};
use crate::conversation::home_workspace;
use crate::error::ApiError;
use crate::state::AppState;

/// Home 工作区的名字。`workspaces_one_home_per_user` 这个部分唯一索引就是按它定义的
/// （迁移 `0004_workspaces.sql`），所以"是不是 Home"判定读名字，不读 id。
pub const HOME_WORKSPACE_NAME: &str = "home";

/// Home 的派生身份名（对齐 dsalpha 的 `ensure_home_bot`）。
///
/// 名字只用于展示；真正的不变量是 `(user_id, role = 'chief_of_staff')` 上的部分唯一索引。
pub const CHIEF_OF_STAFF_NAME: &str = "Chief of Staff";

/// 懒创建 CoS 时记的创建者：它不是任何一个用户"手建"的 bot。
pub const SYSTEM_CREATOR: &str = "system";

/// 这间工作区是不是 Home（Home 的默认身份是 CoS，不是 analyst）。
#[must_use]
pub fn is_home_workspace(workspace: &Workspace) -> bool {
    workspace.name == HOME_WORKSPACE_NAME
}

/// 这一轮以哪个 bot 的身份跑；`None` = 没有 bot 层（legacy 行为，不报错）。
///
/// `workspace` 是这一轮所在的**地方**：`None` 或 Home 都按 Home 处理
/// （dsalpha 的约定：`workspace = None` 就是 Home）。
///
/// 错误只有两种：存储不可用（5xx），以及命中的 bot 已暂停（409 `bot_paused`）。
pub async fn resolve_turn_bot(
    state: &AppState,
    user_id: &str,
    thread_id: ThreadId,
    workspace: Option<&Workspace>,
) -> Result<Option<Bot>, ApiError> {
    // 只要 `bot_id`：用元数据读，别把整条线程的 items 也读出来（每回合一次）。
    let thread = match state.stores.thread.load_thread(thread_id).await {
        Ok(thread) => thread,
        Err(StoreError::NotFound(_)) => None,
        Err(err) => return Err(err.into()),
    };
    let carried = thread.as_ref().and_then(|thread| thread.bot_id);

    let mut rebind = false;
    let mut bot = None;
    if let Some(carried) = carried {
        bot = state
            .stores
            .bots
            .bot_for_user(user_id, carried.as_uuid())
            .await?;
        if bot.is_none() {
            // 线程带的 bot 已经不解析（软删 / 别人的账号）：线程不能留在
            // "指向空"的状态，改绑到地方的默认身份。
            rebind = true;
            tracing::warn!(
                %thread_id,
                bot_id = %carried,
                "线程带的 bot 已删或不属于该用户，改绑地方的默认身份"
            );
        }
    }

    if bot.is_none() && carried.is_some() {
        // 只有**改绑**才找地方默认：原 bot 已删 / 不属于该用户时，线程不能留在
        // 指向空的状态。没有显式 `bot_id` 的新线程**不绑任何 bot**（issue #61）：
        // 普通新建对话是 generic roostbot，工具全量，不能被工作区里"最新的
        // analyst"静默窄化。显式入口（Bot 卡片 / `POST /threads` 带 `bot_id`）
        // 在建线程时就把 `bot_id` 写进线程，走上面的分支。
        bot = default_bot(state, user_id, workspace).await?;
        rebind = true;
    }

    let Some(bot) = bot else {
        // legacy 线程：没有身份也照旧跑，不报错。
        tracing::debug!(%thread_id, "没有 bot 身份，按 legacy 行为跑这一轮");
        return Ok(None);
    };

    if bot.status == BotStatus::Paused {
        // 拒绝在盖章之前：被拒的发送不该留下归属写入。
        return Err(ApiError::bot_paused(bot.id));
    }

    if let Some(thread) = &thread
        && thread.bot_id.map(|carried| carried.as_uuid()) != Some(bot.id)
    {
        // 归属元数据写失败不拦回合（dsalpha 同口径：never fail a turn over a
        // provenance write）。
        match state
            .stores
            .thread
            .stamp_bot(thread_id, bot.id, rebind)
            .await
        {
            Ok(true) => tracing::info!(%thread_id, bot_id = %bot.id, "线程身份已盖章"),
            Ok(false) => tracing::debug!(%thread_id, "线程身份已被其它回合盖上，保留它"),
            Err(err) => {
                tracing::warn!(%thread_id, bot_id = %bot.id, error = %err, "线程身份盖章失败");
            }
        }
    }

    Ok(Some(bot))
}

/// 改绑时用的"地方默认身份"：Home 是 CoS（懒创建），其它工作区是它的 analyst。
///
/// **只在原 `bot_id` 不解析时调用**（issue #61 之后不再给新线程兜默认）。
async fn default_bot(
    state: &AppState,
    user_id: &str,
    workspace: Option<&Workspace>,
) -> Result<Option<Bot>, ApiError> {
    if let Some(workspace) = workspace
        && !is_home_workspace(workspace)
    {
        // 别人的地方：不代它回答（身份跨用户 = 越权）。
        if workspace.owner_id != user_id {
            tracing::info!(
                workspace_id = %workspace.id,
                "工作区不属于这个用户，没有可用的默认身份"
            );
            return Ok(None);
        }
        return Ok(state
            .stores
            .bots
            .default_bot_for_workspace(workspace.id.as_uuid(), ROLE_ANALYST)
            .await?);
    }
    ensure_home_bot(state, user_id).await.map(Some)
}

/// 用户的 CoS：有就取；没有就用**这个用户自己的 Home 工作区**建一行。
///
/// 幂等由数据库收敛（`bots_one_chief_of_staff` 部分唯一索引 + `on conflict`），
/// 所以并发懒创建只会留下一行。
async fn ensure_home_bot(state: &AppState, user_id: &str) -> Result<Bot, ApiError> {
    let home = state
        .stores
        .workspace
        .ensure_home(home_workspace(state, user_id))
        .await?;
    let bot = state
        .stores
        .bots
        .ensure_chief_of_staff(roostbot_store::NewBot {
            id: uuid::Uuid::now_v7(),
            user_id: user_id.to_owned(),
            workspace_id: Some(home.id.as_uuid()),
            name: CHIEF_OF_STAFF_NAME.to_owned(),
            role: ROLE_CHIEF_OF_STAFF.to_owned(),
            runtime: "harness".to_owned(),
            persona: String::new(),
            avatar: serde_json::json!({}),
            provider: None,
            model: None,
            skills: Vec::new(),
            tools_allow: Vec::new(),
            tools_deny: Vec::new(),
            approval: ApprovalMode::Ask,
            memory_scopes: roostbot_store::DEFAULT_MEMORY_SCOPES
                .iter()
                .map(|scope| (*scope).to_owned())
                .collect(),
            status: BotStatus::Active,
            primary_thread_id: None,
            created_by: SYSTEM_CREATOR.to_owned(),
        })
        .await?;
    Ok(bot)
}

// ------------------------------------------------------------------ 模型

/// 一回合实际用的模型，以及它是不是**线程自己的**设置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    /// 送进目录校验、最终构造 `dyn Model` 的 key。
    pub selected: String,
    /// `true` = 模型来自 bot 身份，**不要**写进线程设置（见 [`choose_model`]）。
    pub from_bot: bool,
}

/// 模型优先级：**bot 的 model > 请求 > 线程设置 > 目录默认**。
///
/// 语义是"以谁的身份跑"：身份带模型，所以 bot 定了模型时，线程设置与请求里的
/// model 都被它盖过（请求被忽略，记一条 debug 日志）。
///
/// 反过来，`from_bot = false` 时调用方要把 `selected` 落进线程设置；请求里显式
/// 给了 model 就是"切换线程模型"（issue #30），下一次发送没给请求就以线程设置为准。
/// 两类模型的区别：换掉 bot 的 model（`PATCH /bots/{id}`）下一回合就生效，不算
/// "改线程"；线程自己的 model 只能通过请求或 `PATCH /threads/{id}` 改。
#[must_use]
pub fn choose_model(
    bot: Option<&Bot>,
    thread_model: Option<&str>,
    requested: Option<&str>,
    default_key: &str,
) -> ModelChoice {
    if let Some(model) = bot
        .and_then(|bot| bot.model.as_deref())
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        if requested.is_some_and(|requested| requested != model) {
            tracing::debug!(
                bot_model = model,
                requested,
                "请求的 model 被 bot 身份覆盖（身份带模型）"
            );
        }
        return ModelChoice {
            selected: model.to_owned(),
            from_bot: true,
        };
    }
    let selected = requested.or(thread_model).unwrap_or(default_key);
    ModelChoice {
        selected: selected.to_owned(),
        from_bot: false,
    }
}

// ------------------------------------------------------------------ 工具面

/// 按 bot 的工具面政策过滤 registry：**先 allow（非空 = 白名单），再减 deny**。
///
/// 过滤发生在**构造工具集**时，不在工具内部判断（dsalpha `tools/bots/scope.py`
/// 同口径）：被滤掉的工具对模型不可见，而不是调用时才被拒——模型不该被诱导
/// 去调一个注定失败的签名。
///
/// `allow` 为空 = 全集；`deny` 永远压过 `allow`；两个都空 = 原样返回。
/// 注册表里没有的名字（插件卸了、批次 5b 还没接上的工具）自然被忽略。
///
/// **空交集兜底**（issue #60）：`allow` 非空但与**实际注册表**一个都不相交时，
/// 原样返回全集并记 `WARN`。安装路径已经用 `KNOWN_TOOL_NAMES` 做过一次准入，
/// 但某个部署可能把整族能力都关掉（无常量里的名字被注册）——不能让"一个都没
/// 命中"变成"一个工具都不用"。这与安装时"交集为空 → 写空 allow"是同一语义。
#[must_use]
pub fn narrow_tools(bot: Option<&Bot>, registry: ToolRegistry) -> ToolRegistry {
    TurnTools::from_bot(bot, false).narrow(registry)
}

/// 本回合的工具权限快照（#126）：**网关签发的 grant 是权威**。
///
/// `start_turn` 在占线程槽位之前问一次网关（ADR 0023），回来的 `claims.tools`
/// 就是"这一回合能调什么、什么要问人"的唯一答案。签发之后再改 bot 行、或改部署的
/// `ROOSTBOT_GUARDED_TOOLS`，都不影响已经起跑的这一回合——短时授权的意义就在此。
///
/// 没有 grant 的两条路径（dev 的进程内 vault 发布、未接网关的测试装配）回退到
/// 起跑前的 bot 行，语义与 #126 之前完全一致。
#[derive(Debug, Clone, Default)]
pub struct TurnTools {
    allow: Vec<String>,
    deny: Vec<String>,
    guarded: Vec<String>,
    /// `None` = 没有身份（legacy 回合）：direct 工具不按审批档增强。
    approval: Option<ApprovalMode>,
}

impl TurnTools {
    /// 没有 grant 时的来源：起跑前的 bot 行（+ 部署的本地执行面判定）。
    #[must_use]
    pub fn from_bot(bot: Option<&Bot>, local_exec: bool) -> Self {
        Self {
            allow: bot.map(|bot| bot.tools_allow.clone()).unwrap_or_default(),
            deny: bot.map(|bot| bot.tools_deny.clone()).unwrap_or_default(),
            guarded: guarded_tools(bot, local_exec),
            approval: bot.map(|bot| bot.approval),
        }
    }

    /// grant 里的权限快照：网关已经把 bot 的 allow / deny / approval 与部署的
    /// 守卫面折叠成一份（`apps/gateway/src/grants.rs`），api 不再自己推导。
    #[must_use]
    pub fn from_claims(tools: &ToolPermissions) -> Self {
        Self {
            allow: tools.allow.clone(),
            deny: tools.deny.clone(),
            guarded: tools.guarded.clone(),
            // 网关总会带 `approval`；解析不了按最保守的 `ask`（不放开）。
            approval: Some(ApprovalMode::parse(&tools.approval).unwrap_or_default()),
        }
    }

    /// 一个工具名是否在本回合的工具面里（`allow` 空 = 全集，`deny` 永远压过 allow）。
    #[must_use]
    pub fn allows(&self, name: &str) -> bool {
        allowed_by(&self.allow, &self.deny, name)
    }

    /// 本回合需要人工批准的工具（grant 快照优先）。
    #[must_use]
    pub fn guarded(&self) -> &[String] {
        if roostbot_core::flags::unsafe_full_access_from_env() {
            return &[];
        }
        &self.guarded
    }

    /// 本回合需要人工批准的动作分类（`full` 全放行，其余沿用部署配置）。
    #[must_use]
    pub fn guarded_actions(&self) -> Vec<ActionKind> {
        guarded_actions_for(self.approval)
    }

    /// `ask` / `edits` 下，direct（MCP JSON 工具）调用也要问一次。
    #[must_use]
    pub fn approval_requires_gate(&self) -> bool {
        if roostbot_core::flags::unsafe_full_access_from_env() {
            return false;
        }
        matches!(self.approval, Some(ApprovalMode::Ask | ApprovalMode::Edits))
    }

    /// 按快照过滤注册表（[`narrow_tools`] 的实体；语义与它逐字一致）。
    #[must_use]
    pub fn narrow(&self, registry: ToolRegistry) -> ToolRegistry {
        if self.allow.is_empty() && self.deny.is_empty() {
            return registry;
        }
        let specs = registry.specs();
        let allow_empty = self.allow.iter().all(String::is_empty);
        if !allow_empty
            && !specs.iter().any(|spec| {
                self.allow
                    .iter()
                    .any(|allowed| matches_tool_pattern(allowed, &spec.name))
            })
        {
            // 白名单与注册表零交集 = 配置写错了（工具名拼错 / 这个部署没装那一族）。
            // 回退成"不按白名单裁剪"是为了不让一个写错的白名单把 bot 变成残废，但
            // **黑名单仍然权威**：issue #190 里角色的只读意图就写在 `deny_tools` 上，
            // 这里如果连 deny 一起忽略，一个零交集的白名单就能绕过它。
            tracing::warn!(
                allow = ?self.allow,
                tools = specs.len(),
                "工具白名单与实际注册表零交集，回退为全量工具（deny 仍然生效）"
            );
            for spec in specs {
                if self
                    .deny
                    .iter()
                    .any(|denied| matches_tool_pattern(denied, &spec.name))
                {
                    registry.unregister(&spec.name);
                }
            }
            return registry;
        }
        for spec in specs {
            if !self.allows(&spec.name) {
                registry.unregister(&spec.name);
            }
        }
        registry
    }

    /// 按**子代理角色预设**再收窄一层（issue #190 第 4 条）。
    ///
    /// 三条规则，都是为了"角色只会让工具面更窄，永远不会凭空放权"：
    /// - 角色的 `tools`（白名单）与当前 allow **相交**；当前 allow 为空（= 全集）
    ///   时角色的白名单就是全集。交集为空说明角色与身份对不上（角色写了别的工作
    ///   区的工具名），此时按角色来并记一条 WARN——把白名单丢回全量会直接放权。
    ///   条目支持尾部 `*`（`a-share__*`），用来覆盖**运行时才存在**的 MCP 工具名；
    /// - 角色的 `deny_tools` **并入** deny（deny 永远压过 allow，与 `allows` 一致）；
    /// - `guarded` / `approval` 不动：它们回答的是"要不要问人"，角色不该改这一层。
    ///
    /// 角色什么都没写（`general-purpose`）时返回原快照，一个字节都不改。
    #[must_use]
    pub fn with_role(mut self, role: &crate::subagent_roles::RolePreset) -> Self {
        if role.tools.is_empty() && role.deny_tools.is_empty() {
            return self;
        }
        if !role.tools.is_empty() {
            let current: Vec<String> = self
                .allow
                .iter()
                .filter(|name| !name.is_empty())
                .cloned()
                .collect();
            let narrowed: Vec<String> = if current.is_empty() {
                role.tools.clone()
            } else {
                current
                    .iter()
                    .filter(|name| {
                        role.tools.iter().any(|allowed| {
                            matches_tool_pattern(allowed, name)
                                || matches_tool_pattern(name, allowed)
                        })
                    })
                    .cloned()
                    .collect()
            };
            if narrowed.is_empty() {
                // 零交集 = 角色与身份对不上（角色写了这个工作区根本没有的工具名）。
                // 这里**既不**用角色的白名单（那是给身份加权限——放权），**也不**退成
                // 全量（与放权是同一件事），而是保持身份的工具面并告警，等配置修正。
                // 角色的 `deny_tools` 仍然是权威的：只读之类的意图从那里表达。
                tracing::warn!(
                    role = %role.name,
                    allow = ?current,
                    "角色工具白名单与身份的工具面零交集，保持身份的工具面（不放权）"
                );
            } else {
                self.allow = narrowed;
            }
        }
        for denied in &role.deny_tools {
            if !self.deny.iter().any(|existing| existing == denied) {
                self.deny.push(denied.clone());
            }
        }
        self
    }
}

/// 一个工具名是否在身份的工具面里（`tools_allow` / `tools_deny`）。
///
/// **窄化的唯一实现**：[`narrow_tools`] 用它过滤已有注册表；T4 的直接工具面
/// （`mcp_direct`）在 `narrow_tools` **之后**才并入工具集，所以它必须用同一个
/// 判定自己筛一遍——否则"deny 了的工具"还会以 JSON 工具的身份出现。
///
/// 语义与 [`narrow_tools`] 一致：`allow` 为空 = 全集；`deny` 永远压过 `allow`；
/// 空白名忽略（空 allow 不能变成"全都不许"）。
#[must_use]
pub fn is_tool_allowed(bot: Option<&Bot>, name: &str) -> bool {
    let Some(bot) = bot else {
        return true;
    };
    allowed_by(&bot.tools_allow, &bot.tools_deny, name)
}

/// 工具名是否命中一条 allow / deny 条目。
///
/// 精确名字是默认语义；条目以 `*` 结尾时按前缀匹配（`a-share__*`）。后者是
/// 给动态工具面用的：MCP 工具名（`<server>__<tool>`）在定义角色时还不存在，
/// 角色目录不可能逐个列全（issue #309）。只支持尾部通配，不做完整 glob。
fn matches_tool_pattern(pattern: &str, name: &str) -> bool {
    if pattern.is_empty() {
        return false;
    }
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => pattern == name,
    }
}

/// [`TurnTools::allows`] / [`is_tool_allowed`] 的共同实现（唯一的 allow/deny 判定）。
fn allowed_by(allow: &[String], deny: &[String], name: &str) -> bool {
    let allow_empty = allow.iter().all(String::is_empty);
    let allowed = allow_empty
        || allow
            .iter()
            .any(|allowed| matches_tool_pattern(allowed, name));
    let denied = deny.iter().any(|denied| matches_tool_pattern(denied, name));
    allowed && !denied
}

// ------------------------------------------------------------------ 审批

/// 这一轮**哪些工具需要人工批准**：由 bot 的 `approval` 档决定，
/// 覆盖 `ROOSTBOT_GUARDED_TOOLS`（env 只在没有 bot 身份时是 fallback）。
///
/// | 档位 | 需要审批的工具 |
/// |------|----------------|
/// | `ask` | guarded 面 = env 配置的集合 ∪ 默认集合（`DEFAULT_GUARDED_TOOLS` + 本地执行面附加） |
/// | `edits` | 只写类：默认集合 + 本地执行面附加 |
/// | `auto` / `full` | 空集合：不产生审批 item |
///
/// 动作级（建/删工作区、删会话、交棒）另见 [`guarded_actions`]：`auto` 仍问，
/// `full` 不问。
///
/// **P1 收敛**：默认集合只剩 `publish_artifact`；`run_command` / `execute_code`
/// 只在 `local_exec = true`（执行面直接落在宿主上，`ROOSTBOT_ALLOW_LOCAL_EXEC=1`
/// 生效）时加回。沙箱里命令的边界由 sandbox policy 兜底，不是审批。
///
/// **审批关掉不等于策略关掉**：`auto` / `full` 下 `ExecPolicy` 的 `Forbidden` 与
/// 工作区的 `access` 仍然在工具内部生效（见 `roostbot-sandbox` / `roostbot-tools`），
/// 审批只是"要不要问人"这一层。
#[must_use]
pub fn guarded_tools(bot: Option<&Bot>, local_exec: bool) -> Vec<String> {
    if roostbot_core::flags::unsafe_full_access_from_env() {
        return Vec::new();
    }
    let fallback = approval_broker::guarded_tools_from_env(local_exec);
    let Some(bot) = bot else {
        return fallback;
    };
    let mut tools = match bot.approval {
        ApprovalMode::Ask => {
            let mut union = fallback;
            for name in default_guarded_tools(local_exec) {
                if !union.iter().any(|tool| tool == &name) {
                    union.push(name);
                }
            }
            union
        }
        ApprovalMode::Edits => default_guarded_tools(local_exec),
        ApprovalMode::Auto | ApprovalMode::Full => Vec::new(),
    };
    // 空名字会让 `starts_with("")` 命中一切：装配期就丢掉，别让它变成"全都批"。
    tools.retain(|tool| !tool.trim().is_empty());
    tools
}

/// 默认工具名单 + 本地执行面附加项（不受 env 影响，供 `ask`/`edits` 合并）。
fn default_guarded_tools(local_exec: bool) -> Vec<String> {
    let mut tools: Vec<String> = DEFAULT_GUARDED_TOOLS
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    if local_exec {
        tools.extend(
            approval_broker::LOCAL_GUARDED_TOOLS
                .iter()
                .map(|name| (*name).to_owned()),
        );
    }
    tools
}

/// 本回合**哪些动作分类需要人工批准**。
///
/// 与工具级名单（[`guarded_tools`]）同一条原则：**bot 的审批档覆盖部署默认**。
/// - `ask` / `edits` / `auto`：沿用 `ROOSTBOT_GUARDED_ACTIONS`（缺省 = 五类全问）；
/// - `full`：空集合——"完全自主"意味着连删工作区 / 删会话 / 交棒也不再问。
///
/// 为什么 `auto` 不一起清空：`auto` 的语义是"自动批准更多**工具**"，结构性、
/// 不可逆的动作仍留给用户点头；要全部不问请选 `full`。没有 bot（legacy 回合）
/// 时按部署默认，不因缺少身份而放宽。
///
/// 解析失败在启动路径（`apps/server`）已经快速失败；这里回退默认并记 error，
/// 只是防御性兜底（库里直接装配的入口不会带着坏配置静默放行）。
#[must_use]
pub fn guarded_actions(bot: Option<&Bot>) -> Vec<ActionKind> {
    guarded_actions_for(bot.map(|bot| bot.approval))
}

/// [`guarded_actions`] / [`TurnTools::guarded_actions`] 的共同实现。
fn guarded_actions_for(approval: Option<ApprovalMode>) -> Vec<ActionKind> {
    if roostbot_core::flags::unsafe_full_access_from_env() {
        return Vec::new();
    }
    match approval {
        Some(ApprovalMode::Full) => Vec::new(),
        _ => approval_broker::guarded_actions(),
    }
}

/// 配置解析的启动校验入口（`apps/server` 用；非法值 = 启动失败）。
pub use crate::approval_broker::guarded_actions_from_env;

/// 装配审批中间件所需的**运行时上下文**（都来自这一轮的线程/部署）。
///
/// 放一个结构体而不是继续加参数：这些值一起决定"要不要问"，分开传容易漏。
pub struct ApprovalGateContext<'a> {
    /// 本回合的权限快照（grant claims 或 bot 行，见 [`TurnTools`]）。
    pub tools: &'a TurnTools,
    /// 工作区根目录（`publish_artifact` 的边界判定）；`None` = 不做参数级豁免。
    pub workspace_root: Option<&'a Path>,
    /// 用户级永久允许的读取器；`None` = 每次都问（legacy/测试装配）。
    pub preferences: Option<Arc<dyn roostbot_agent::approval::ApprovalPreferences>>,
}

/// 本回合的审批中间件（`spawn_run` 与回合级测试共用同一条装配路径）。
#[must_use]
pub fn approval_gate(
    broker: Arc<dyn roostbot_agent::approval::ApprovalBroker>,
    context: ApprovalGateContext<'_>,
    timeout: Duration,
) -> ApprovalGate {
    let mut gate = ApprovalGate::new(broker, context.tools.guarded().to_vec())
        .with_timeout_secs(timeout.as_secs())
        .with_guarded_actions(context.tools.guarded_actions());
    if let Some(root) = context.workspace_root {
        gate = gate.with_exemption(Arc::new(approval_broker::PublishArtifactBoundary::new(
            root,
        )));
    }
    if let Some(preferences) = context.preferences {
        gate = gate.with_preferences(preferences);
    }
    gate
}

/// 后台子代理的工具门（issue #309）。
///
/// 子代理是**后台** run：没有人盯着审批卡，也没有人能回答 `ask_user`。dsalpha
/// 的语义是"后台 Task 默认无审批"——这里把它落成一条确定性规则：
///
/// - 只读 / 不需要审批的工具照常执行（auto）；
/// - 需要审批的工具（`requires_approval` 或者命中守卫前缀）、写宿主 / 不可逆 /
///   交互型动作**直接拒绝**，把明确错误作为 tool result 回给模型，回合继续跑；
/// - `ask_user` 永远拒绝（工具面装配时还会把它摘掉，这里是第二道闸）。
///
/// 为什么不是"把审批 broker 换成立即拒绝"：`ApprovalGate` 的拒绝路径是
/// `Flow::Interrupt`，会把整个回合停在"等人"，而这里要的是**调用级失败**。
#[derive(Debug)]
pub struct BackgroundToolGate {
    guarded: Vec<String>,
    /// 本地开发逃生门：连工具声明的 `requires_approval` 也不再拦。
    unsafe_full_access: bool,
}

impl BackgroundToolGate {
    /// `guarded` 来自本回合的权限快照（与 `ApprovalGate` 同一份守卫名单）。
    #[must_use]
    pub fn new(guarded: impl IntoIterator<Item = String>) -> Self {
        Self {
            guarded: guarded.into_iter().collect(),
            unsafe_full_access: roostbot_core::flags::unsafe_full_access_from_env(),
        }
    }

    fn needs_human(&self, call: &ToolCall, surface: &ToolSurface) -> bool {
        if call.name == roostbot_agent::hygiene::ASK_USER_TOOL {
            return true;
        }
        if self.unsafe_full_access {
            return false;
        }
        if self
            .guarded
            .iter()
            .any(|prefix| !prefix.trim().is_empty() && call.name.starts_with(prefix.as_str()))
        {
            return true;
        }
        surface.requires_approval(&call.name) || {
            let effects = surface.effects(&call.name);
            // 未知工具按最保守处理（`effects.bits() == 0` 是"未声明"，同样拒绝）。
            effects.bits() == 0
                || effects.intersects(ToolEffects::WRITES_HOST)
                || effects.intersects(ToolEffects::IRREVERSIBLE)
                || effects.intersects(ToolEffects::INTERACTIVE)
        }
    }
}

#[async_trait::async_trait]
impl Middleware for BackgroundToolGate {
    fn name(&self) -> &'static str {
        "background_subagent_gate"
    }

    async fn before_tool(
        &self,
        _ctx: &mut TurnCtx<'_>,
        call: &ToolCall,
        surface: &ToolSurface,
    ) -> Flow {
        if !self.needs_human(call, surface) {
            return Flow::Continue;
        }
        let reason = if call.name == roostbot_agent::hygiene::ASK_USER_TOOL {
            "后台子代理无人可问：ask_user 不可用。请基于已有信息继续，或在结论里说明无法确认的部分。"
                .to_owned()
        } else {
            format!(
                "后台子代理无人审批：工具 {} 需要人工确认，已直接拒绝。请改用只读工具，或在结论里说明这一项无法完成。",
                call.name
            )
        };
        Flow::Refuse { reason }
    }
}

/// 后台子代理的审批中间件：只读 auto，需要人的动作拒绝（issue #309）。
#[must_use]
pub fn background_tool_gate(tools: &TurnTools) -> BackgroundToolGate {
    BackgroundToolGate::new(tools.guarded().to_vec())
}

// ------------------------------------------------------------------ 记忆

/// 本回合的记忆范围（`memory_scopes`）。
///
/// 空 = 不限制（没有身份 / legacy 回合，以及 `memory_scopes` 为空的存量 bot）。
///
/// 这个集合是**真的生效**的（批次 6d）：`conversation::turn_workspace_fs` 把它交给
/// `workspace_composite_fs`，不在集合里的层会被标成"身份未授权"——
/// 读/列按 404，写按 403 `memory_scope_denied`（见 `CompositeFs` 的模块文档）。
/// 它同时仍被放进 `TurnCtx`，工具可以读它做自己的判断。
///
/// 边界：只作用于 **agent 面**（回合内的工具）。用户的 HTTP 面
/// （`/workspaces/*/files`、`/memory/*`）按 principal 全量构造，不受这个集合影响：
/// 记忆是用户自己的，bot 的 scope 不该限制用户查看或管理它。
#[must_use]
pub fn memory_scopes(bot: Option<&Bot>) -> Vec<String> {
    bot.map(|bot| {
        bot.memory_scopes
            .iter()
            .map(|scope| scope.trim().to_owned())
            .filter(|scope| !scope.is_empty())
            .collect()
    })
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use async_trait::async_trait;
    use roostbot_agent::MiddlewareChain;
    use roostbot_agent::approval::{
        ApprovalBroker, ApprovalDecision, ApprovalError, ApprovalRequest,
    };
    use roostbot_agent::engine::{Engine, EngineOutcome};
    use roostbot_agent::event::{AgentEvent, AgentScope};
    use roostbot_agent::message::{Message, ToolCall};
    use roostbot_agent::middleware::TurnCtx;
    use roostbot_agent::model::{ModelResponse, ScriptedModel, Usage};
    use roostbot_agent::sink::MemorySink;
    use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolSpec};
    use roostbot_core::{Env, RunId, Settings, ThreadId, WorkspaceId};
    use roostbot_policy::{Decision, ExecPolicy, PrefixRule};
    use roostbot_protocol::item::ThreadSettings;
    use roostbot_protocol::workspace::{WorkspaceAccess, WorkspaceStatus};
    use roostbot_protocol::{Thread, Workspace};
    use roostbot_store::{
        Bot, BotStatus, DEFAULT_MEMORY_SCOPES, MemoryThreadStore, NewBot, ROLE_ANALYST,
        ROLE_CHIEF_OF_STAFF,
    };
    use serde_json::{Value, json};
    use uuid::Uuid;

    use super::*;

    /// issue #190 第 4 条：角色只让工具面**更窄**，永远不会凭空放权。
    #[test]
    fn role_narrowing_intersects_allow_and_unions_deny() {
        let role = crate::subagent_roles::RolePreset {
            name: "research".to_owned(),
            description: String::new(),
            role_prompt: String::new(),
            tools: vec!["read_file".to_owned(), "web_search".to_owned()],
            deny_tools: vec!["write_file".to_owned()],
            skills: Vec::new(),
        };
        // 身份白名单里多出来的工具（run_command）会被角色去掉。
        let identity = TurnTools {
            allow: vec!["read_file".to_owned(), "run_command".to_owned()],
            deny: Vec::new(),
            guarded: Vec::new(),
            approval: None,
        };
        let narrowed = identity.clone().with_role(&role);
        assert!(narrowed.allows("read_file"));
        assert!(
            !narrowed.allows("run_command"),
            "角色白名单之外的工具必须消失"
        );
        assert!(
            !narrowed.allows("web_search"),
            "身份没有给的工具，角色也不能给"
        );

        // 身份是全集（allow 空）时，角色白名单就是全集。
        let full = TurnTools::default().with_role(&role);
        assert!(full.allows("web_search"));
        assert!(!full.allows("run_command"));

        // 黑名单永远是并集：即使身份显式允许 write_file。
        let writing = TurnTools {
            allow: vec!["write_file".to_owned()],
            ..TurnTools::default()
        };
        assert!(!writing.with_role(&role).allows("write_file"));

        // 什么都没写的角色（general-purpose）不改任何一个字段。
        let neutral = crate::subagent_roles::RolePreset {
            name: "general-purpose".to_owned(),
            description: String::new(),
            role_prompt: String::new(),
            tools: Vec::new(),
            deny_tools: Vec::new(),
            skills: Vec::new(),
        };
        let untouched = identity.clone().with_role(&neutral);
        assert!(untouched.allows("run_command"));
        assert!(untouched.allows("read_file"));
    }

    /// issue #309：角色的工具白名单支持尾部 `*`，用来覆盖运行时才出现的 MCP
    /// 工具名（`<server>__<tool>`）；deny 同样按前缀生效。
    #[test]
    fn role_tool_patterns_cover_dynamic_mcp_names() {
        let role = crate::subagent_roles::RolePreset {
            name: "research".to_owned(),
            description: String::new(),
            role_prompt: String::new(),
            tools: vec!["read_file".to_owned(), "a-share__*".to_owned()],
            deny_tools: vec!["a-share__dangerous".to_owned()],
            skills: Vec::new(),
        };
        let tools = TurnTools::default().with_role(&role);
        assert!(tools.allows("read_file"));
        assert!(
            tools.allows("a-share__get_a_realtime"),
            "通配条目必须放行动态 MCP 工具"
        );
        assert!(!tools.allows("a-share__dangerous"), "deny 压过 allow");
        assert!(!tools.allows("run_command"), "白名单之外的必须消失");
        assert!(!tools.allows("other-server__tool"));
    }

    /// issue #309：后台子代理门只放行只读动作；需要人的动作返回调用级拒绝
    /// （不是 interrupt / 等审批）。
    #[tokio::test]
    async fn background_gate_refuses_actions_that_need_a_human() {
        use roostbot_agent::message::ToolCall;
        use roostbot_agent::sink::MemorySink;
        use roostbot_agent::tool::{Tool, ToolError, ToolOutput, ToolSpec};

        #[derive(Debug)]
        struct Stub(&'static str, ToolEffects);
        #[async_trait]
        impl Tool for Stub {
            fn spec(&self) -> ToolSpec {
                ToolSpec {
                    name: self.0.to_owned(),
                    description: String::new(),
                    parameters: json!({}),
                }
            }
            fn effects(&self) -> ToolEffects {
                self.1
            }
            async fn call(
                &self,
                _ctx: &roostbot_agent::tool::ToolCtx,
                _args: Value,
            ) -> Result<ToolOutput, ToolError> {
                Ok(ToolOutput {
                    content: String::new(),
                    preview: String::new(),
                    events: Vec::new(),
                    artifact: None,
                })
            }
        }

        let registry = ToolRegistry::new();
        registry.register(Arc::new(Stub("read_file", ToolEffects::READ_ONLY)));
        registry.register(Arc::new(Stub("write_host", ToolEffects::WRITES_HOST)));
        registry.register(Arc::new(Stub("ask_user", ToolEffects::READ_ONLY)));
        let surface = surface_of(&registry);

        let gate = BackgroundToolGate::new(Vec::new());
        let sink = MemorySink::default();
        let mut ctx = TurnCtx::new(
            roostbot_agent::event::AgentScope::root(ThreadId::now(), RunId::now()),
            Vec::new(),
            &sink,
        );
        let call = |name: &str| ToolCall {
            id: format!("call-{name}"),
            name: name.to_owned(),
            args: json!({}),
        };
        assert_eq!(
            gate.before_tool(&mut ctx, &call("read_file"), &surface)
                .await,
            Flow::Continue
        );
        assert!(matches!(
            gate.before_tool(&mut ctx, &call("write_host"), &surface)
                .await,
            Flow::Refuse { .. }
        ));
        assert!(matches!(
            gate.before_tool(&mut ctx, &call("ask_user"), &surface)
                .await,
            Flow::Refuse { .. }
        ));
    }

    fn surface_of(registry: &ToolRegistry) -> ToolSurface {
        ToolSurface::capture(registry)
    }

    const USER: &str = "user-6b";

    fn test_settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join("roostbot-bot-identity-tests"),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn state() -> AppState {
        AppState::builder(test_settings(), None).build()
    }

    /// 需要断言"盖了几次章"的用例：把内存线程存储的句柄留下来。
    fn state_with_threads() -> (AppState, Arc<MemoryThreadStore>) {
        let threads = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(threads.clone())
            .build();
        (state, threads)
    }

    fn workspace(owner: &str, name: &str) -> Workspace {
        Workspace {
            id: WorkspaceId::now(),
            owner_id: owner.to_owned(),
            name: name.to_owned(),
            description: None,
            access: WorkspaceAccess::WorkspaceWrite,
            root_path: std::env::temp_dir()
                .join(format!("roostbot-6b-{}", Uuid::now_v7()))
                .to_string_lossy()
                .into_owned(),
            status: WorkspaceStatus::Ready,
            computer_id: None,
            dir_name: name.to_owned(),
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn new_bot(user: &str, name: &str, role: &str, workspace_id: Option<Uuid>) -> NewBot {
        NewBot {
            id: Uuid::now_v7(),
            user_id: user.to_owned(),
            workspace_id,
            name: name.to_owned(),
            role: role.to_owned(),
            runtime: "harness".to_owned(),
            persona: String::new(),
            avatar: json!({}),
            provider: None,
            model: None,
            skills: Vec::new(),
            tools_allow: Vec::new(),
            tools_deny: Vec::new(),
            approval: ApprovalMode::Ask,
            memory_scopes: DEFAULT_MEMORY_SCOPES
                .iter()
                .map(|scope| (*scope).to_owned())
                .collect(),
            status: BotStatus::Active,
            primary_thread_id: None,
            created_by: user.to_owned(),
        }
    }

    fn thread_in(workspace_id: WorkspaceId, bot: Option<Uuid>) -> Thread {
        Thread {
            id: ThreadId::now(),
            workspace_id,
            title: None,
            parent_thread_id: None,
            bot_id: bot.map(roostbot_core::BotId::from_uuid),
            settings: ThreadSettings::default(),
            updated_at: String::new(),
        }
    }

    async fn stored_bot_id(state: &AppState, thread_id: ThreadId) -> Option<Uuid> {
        state
            .stores
            .thread
            .load(thread_id)
            .await
            .expect("线程应存在")
            .thread
            .expect("线程行应存在")
            .bot_id
            .map(|bot_id| bot_id.as_uuid())
    }

    /// 盖章写入次数（内存实现上等价于 SQL 的 `rows_affected` 累计）。
    fn stamps(threads: &MemoryThreadStore, thread_id: ThreadId) -> usize {
        threads.stamp_writes(thread_id)
    }

    // ------------------------------------------------------------ resolver

    /// 分支 1：线程自己带 bot → 用它，不盖章（已经盖过了）。
    #[tokio::test]
    async fn thread_carried_bot_wins() {
        let (state, threads) = state_with_threads();
        let home = state
            .stores
            .workspace
            .ensure_home(crate::conversation::home_workspace(&state, USER))
            .await
            .unwrap();
        let carried = state
            .stores
            .bots
            .create_bot(new_bot(
                USER,
                "分析师",
                ROLE_ANALYST,
                Some(home.id.as_uuid()),
            ))
            .await
            .unwrap();
        let thread = thread_in(home.id, Some(carried.id));
        state
            .stores
            .thread
            .create(thread.clone(), USER)
            .await
            .unwrap();

        let resolved = resolve_turn_bot(&state, USER, thread.id, Some(&home))
            .await
            .expect("同用户携带的 bot 应解析成功")
            .expect("应命中");
        assert_eq!(resolved.id, carried.id);
        assert_eq!(stamps(&threads, thread.id), 0, "已经带身份的线程不该再写");
    }

    /// issue #61：Home 的新线程（没有显式 bot_id）→ **不绑** CoS，也不懒创建。
    #[tokio::test]
    async fn home_thread_without_a_carried_bot_stays_generic() {
        let (state, threads) = state_with_threads();
        let home = state
            .stores
            .workspace
            .ensure_home(crate::conversation::home_workspace(&state, USER))
            .await
            .unwrap();
        let thread = thread_in(home.id, None);
        state
            .stores
            .thread
            .create(thread.clone(), USER)
            .await
            .unwrap();

        let resolved = resolve_turn_bot(&state, USER, thread.id, Some(&home))
            .await
            .unwrap();
        assert!(resolved.is_none(), "普通新建对话不自动绑 CoS");
        assert_eq!(stamps(&threads, thread.id), 0, "不能静默盖章");
        assert_eq!(stored_bot_id(&state, thread.id).await, None);

        let all = state.stores.bots.list_bots(USER, 50).await.unwrap();
        assert!(
            all.iter().all(|bot| bot.role != ROLE_CHIEF_OF_STAFF),
            "不绑身份也不该懒创建 CoS"
        );
    }

    /// issue #61：非 Home 工作区有 analyst，新线程仍然不自动绑它。
    #[tokio::test]
    async fn workspace_analyst_is_not_auto_bound_to_a_new_thread() {
        let (state, threads) = state_with_threads();
        let scene = workspace(USER, "项目甲");
        let scene = state.stores.workspace.create(scene).await.unwrap();
        let analyst = state
            .stores
            .bots
            .create_bot(new_bot(
                USER,
                "项目甲",
                ROLE_ANALYST,
                Some(scene.id.as_uuid()),
            ))
            .await
            .unwrap();
        let thread = thread_in(scene.id, None);
        state
            .stores
            .thread
            .create(thread.clone(), USER)
            .await
            .unwrap();

        let resolved = resolve_turn_bot(&state, USER, thread.id, Some(&scene))
            .await
            .unwrap();
        assert!(resolved.is_none(), "最新创建的 analyst 不会被静默选中");
        assert_eq!(stored_bot_id(&state, thread.id).await, None);
        assert_eq!(stamps(&threads, thread.id), 0);

        // 显式带 bot_id 的线程仍然解析到它（Bot 卡片 / `/chat?bot=` 的路径）。
        let explicit = thread_in(scene.id, Some(analyst.id));
        state
            .stores
            .thread
            .create(explicit.clone(), USER)
            .await
            .unwrap();
        let resolved = resolve_turn_bot(&state, USER, explicit.id, Some(&scene))
            .await
            .unwrap()
            .expect("显式 bot_id 必须生效");
        assert_eq!(resolved.id, analyst.id);
    }

    /// 分支 4：非 Home 工作区没有 analyst → `None`，**不报错**（legacy 照旧跑）。
    #[tokio::test]
    async fn workspace_without_analyst_keeps_legacy() {
        let (state, threads) = state_with_threads();
        let scene = state
            .stores
            .workspace
            .create(workspace(USER, "空工作区"))
            .await
            .unwrap();
        let thread = thread_in(scene.id, None);
        state
            .stores
            .thread
            .create(thread.clone(), USER)
            .await
            .unwrap();

        let resolved = resolve_turn_bot(&state, USER, thread.id, Some(&scene))
            .await
            .unwrap();
        assert!(resolved.is_none(), "没有身份时返回 None，不是错误");
        assert_eq!(stored_bot_id(&state, thread.id).await, None);
        assert_eq!(stamps(&threads, thread.id), 0);
    }

    /// 线程带的 bot 已被软删 → 落到地方默认，并**改绑**（force）。
    #[tokio::test]
    async fn deleted_carried_bot_is_rebound() {
        let state = state();
        let home = state
            .stores
            .workspace
            .ensure_home(crate::conversation::home_workspace(&state, USER))
            .await
            .unwrap();
        let gone = state
            .stores
            .bots
            .create_bot(new_bot(USER, "临时", ROLE_ANALYST, Some(home.id.as_uuid())))
            .await
            .unwrap();
        let thread = thread_in(home.id, Some(gone.id));
        state
            .stores
            .thread
            .create(thread.clone(), USER)
            .await
            .unwrap();
        assert!(state.stores.bots.delete_bot(gone.id, USER).await.unwrap());

        let resolved = resolve_turn_bot(&state, USER, thread.id, Some(&home))
            .await
            .unwrap()
            .expect("应落到 Home 的 CoS");
        assert_ne!(resolved.id, gone.id);
        assert_eq!(resolved.role, ROLE_CHIEF_OF_STAFF);
        assert_eq!(stored_bot_id(&state, thread.id).await, Some(resolved.id));
    }

    /// 暂停 → 409 `bot_paused`，且**不**留下盖章（拒绝在写之前）。
    #[tokio::test]
    async fn paused_bot_refuses_the_turn() {
        let state = state();
        let home = state
            .stores
            .workspace
            .ensure_home(crate::conversation::home_workspace(&state, USER))
            .await
            .unwrap();
        let mut spec = new_bot(USER, "打烊", ROLE_ANALYST, Some(home.id.as_uuid()));
        spec.status = BotStatus::Paused;
        let paused = state.stores.bots.create_bot(spec).await.unwrap();
        let thread = thread_in(home.id, None);
        state
            .stores
            .thread
            .create(thread.clone(), USER)
            .await
            .unwrap();
        // 线程带着这个暂停的 bot（第一条消息时盖过）。
        assert!(
            state
                .stores
                .thread
                .stamp_bot(thread.id, paused.id, false)
                .await
                .unwrap()
        );

        let error = resolve_turn_bot(&state, USER, thread.id, Some(&home))
            .await
            .expect_err("paused 的 bot 不回答");
        assert_eq!(error.status(), axum::http::StatusCode::CONFLICT);
        let detail = error.detail_json();
        assert_eq!(detail["code"], "bot_paused");
        assert_eq!(detail["bot_id"], json!(paused.id));
    }

    /// 别人的工作区：不代它回答（没有默认身份）。
    #[tokio::test]
    async fn foreign_workspace_has_no_default() {
        let state = state();
        let scene = state
            .stores
            .workspace
            .create(workspace("someone-else", "别人的地方"))
            .await
            .unwrap();
        let _ = state
            .stores
            .bots
            .create_bot(new_bot(
                "someone-else",
                "别人的分析师",
                ROLE_ANALYST,
                Some(scene.id.as_uuid()),
            ))
            .await
            .unwrap();
        let thread = thread_in(scene.id, None);
        state
            .stores
            .thread
            .create(thread.clone(), USER)
            .await
            .unwrap();

        assert!(
            resolve_turn_bot(&state, USER, thread.id, Some(&scene))
                .await
                .unwrap()
                .is_none()
        );
    }

    /// 线程不存在（首次发消息）：resolver 不报错，回答 `None`（新线程不绑 bot）。
    #[tokio::test]
    async fn missing_thread_is_not_an_error() {
        let state = state();
        let home = state
            .stores
            .workspace
            .ensure_home(crate::conversation::home_workspace(&state, USER))
            .await
            .unwrap();
        let resolved = resolve_turn_bot(&state, USER, ThreadId::now(), Some(&home))
            .await
            .unwrap();
        assert!(resolved.is_none(), "没有线程行时也没有默认身份");
    }

    /// 盖章是"只盖一次"：store 层第二次返回 `false`（`where bot_id is null` 不命中）。
    #[tokio::test]
    async fn stamp_writes_only_once() {
        let (state, threads) = state_with_threads();
        let home = state
            .stores
            .workspace
            .ensure_home(crate::conversation::home_workspace(&state, USER))
            .await
            .unwrap();
        let thread = thread_in(home.id, None);
        state
            .stores
            .thread
            .create(thread.clone(), USER)
            .await
            .unwrap();
        let first = Uuid::now_v7();
        let second = Uuid::now_v7();

        assert!(
            state
                .stores
                .thread
                .stamp_bot(thread.id, first, false)
                .await
                .unwrap()
        );
        assert!(
            !state
                .stores
                .thread
                .stamp_bot(thread.id, second, false)
                .await
                .unwrap(),
            "已有身份时不再写"
        );
        assert_eq!(stored_bot_id(&state, thread.id).await, Some(first));
        assert_eq!(stamps(&threads, thread.id), 1);
    }

    // --------------------------------------------------------------- 模型

    fn bot_with_model(model: Option<&str>) -> Bot {
        let mut bot = new_bot(USER, "带模型", ROLE_ANALYST, None)
            .into_bot("2026-11-27T00:00:00.000Z".to_owned());
        bot.model = model.map(str::to_owned);
        bot
    }

    /// 模型优先级：bot > 线程 > 请求 > 目录默认，且 bot 的模型不落线程设置。
    #[test]
    fn model_priority_prefers_the_identity() {
        let bot = bot_with_model(Some("identity-model"));
        let choice = choose_model(
            Some(&bot),
            Some("thread-model"),
            Some("requested"),
            "default",
        );
        assert_eq!(choice.selected, "identity-model");
        assert!(choice.from_bot, "身份带的模型不写回线程设置");

        let choice = choose_model(None, Some("thread-model"), Some("requested"), "default");
        assert_eq!(choice.selected, "requested");
        assert!(!choice.from_bot);

        let choice = choose_model(None, Some("thread-model"), None, "default");
        assert_eq!(choice.selected, "thread-model");

        let choice = choose_model(None, None, None, "default");
        assert_eq!(choice.selected, "default");

        // bot 存在但没定模型：与没有 bot 完全一样（legacy 语义）。
        let choice = choose_model(
            Some(&bot_with_model(None)),
            Some("thread-model"),
            None,
            "default",
        );
        assert_eq!(choice.selected, "thread-model");
        assert!(!choice.from_bot);
    }

    // ------------------------------------------------------------- 工具面

    #[derive(Debug)]
    struct NamedTool {
        name: &'static str,
    }

    #[async_trait]
    impl Tool for NamedTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::from_schema::<serde_json::Value>(self.name, "测试工具")
        }

        async fn call(
            &self,
            _ctx: &ToolCtx,
            _args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text("ok"))
        }
    }

    fn registry() -> ToolRegistry {
        let registry = ToolRegistry::new();
        for name in ["read_file", "write_file", "run_command"] {
            registry.register(Arc::new(NamedTool { name }));
        }
        registry
    }

    fn names(registry: &ToolRegistry) -> Vec<String> {
        let mut names: Vec<String> = registry
            .surface()
            .specs()
            .iter()
            .map(|spec| spec.name.clone())
            .collect();
        names.sort();
        names
    }

    fn bot_with_tools(allow: &[&str], deny: &[&str]) -> Bot {
        let mut bot = new_bot(USER, "工具面", ROLE_ANALYST, None)
            .into_bot("2026-11-27T00:00:00.000Z".to_owned());
        bot.tools_allow = allow.iter().map(|name| (*name).to_owned()).collect();
        bot.tools_deny = deny.iter().map(|name| (*name).to_owned()).collect();
        bot
    }

    /// `tools_deny` 永远压过 allow；`allow` 非空 = 白名单。
    #[test]
    fn tools_allow_and_deny_narrow_the_surface() {
        // 没有 bot：全集。
        assert_eq!(
            names(&narrow_tools(None, registry())),
            vec!["read_file", "run_command", "write_file"]
        );
        // deny：只减掉它。
        assert_eq!(
            names(&narrow_tools(
                Some(&bot_with_tools(&[], &["write_file"])),
                registry()
            )),
            vec!["read_file", "run_command"]
        );
        // allow：只保留它。
        assert_eq!(
            names(&narrow_tools(
                Some(&bot_with_tools(&["read_file"], &[])),
                registry()
            )),
            vec!["read_file"]
        );
        // 两个都有：先 allow 再减 deny（deny 优先）。
        assert_eq!(
            names(&narrow_tools(
                Some(&bot_with_tools(
                    &["read_file", "write_file"],
                    &["write_file"]
                )),
                registry()
            )),
            vec!["read_file"]
        );
    }

    /// #126：有 grant 时**只用 claims 里的快照**，起跑前的 bot 行不再参与判定
    /// （签发之后改 bot 行不影响已经起跑的回合）。
    #[test]
    fn grant_claims_override_the_bot_row() {
        // bot 行：只允许 read_file，又 deny 掉它 → 回退路径下工具面为空。
        let bot = bot_with_tools(&["read_file"], &["read_file"]);
        let claims = ToolPermissions {
            allow: vec!["read_file".to_owned(), "write_file".to_owned()],
            deny: vec!["write_file".to_owned()],
            guarded: vec!["execute_code".to_owned()],
            approval: "auto".to_owned(),
        };

        let tools = TurnTools::from_claims(&claims);
        assert_eq!(
            names(&tools.narrow(registry())),
            vec!["read_file"],
            "快照的 allow ∩ ¬deny 才是这一回合的工具面"
        );
        assert_eq!(
            tools.guarded(),
            ["execute_code"],
            "守卫名单来自快照，不再按 bot 的审批档重算"
        );
        assert!(
            !tools.approval_requires_gate(),
            "auto 下 direct 调用不再问人（审批档也来自快照）"
        );

        // 同一个 bot 行走回退路径：结果不同，证明上面窄化的是快照。
        let from_bot = TurnTools::from_bot(Some(&bot), false);
        assert!(names(&from_bot.narrow(registry())).is_empty());
    }

    /// issue #60 的兜底：`allow` 与**实际注册表**零交集时回到全集，而不是清空。
    #[test]
    fn unknown_only_allow_falls_back_to_the_whole_registry() {
        let toolset = narrow_tools(
            Some(&bot_with_tools(&["get_quote", "WebSearch"], &[])),
            registry(),
        );
        assert_eq!(
            names(&toolset),
            vec!["read_file", "run_command", "write_file"],
            "一个都没命中 = 全量（安装时也会把这种 allow 写成空）"
        );
    }

    /// issue #61 的回归：没有 bot 身份 = 全量工具面（当前 41 个），一个都不少。
    #[test]
    fn generic_turn_keeps_the_full_tool_surface() {
        let registry = ToolRegistry::new();
        for name in crate::bot_tool_names::KNOWN_TOOL_NAMES {
            registry.register(Arc::new(NamedTool { name }));
        }
        let expected = crate::bot_tool_names::KNOWN_TOOL_NAMES.len();
        assert_eq!(registry.specs().len(), expected, "全量工具面一个都不少");
        let toolset = narrow_tools(None, registry);
        assert_eq!(toolset.surface().specs().len(), expected, "没有身份不窄化");
    }

    /// PTC（批次 13）：生成的 SDK 只导出 `narrow_tools` 之后还在工具面里的工具。
    ///
    /// 这是"被 `tools_deny` 的工具不可导入"的执行点：SDK 在**过滤之后**按快照生成，
    /// 不给模型一个"看上去能调、实际被拒"的函数。
    #[test]
    fn ptc_sdk_follows_the_narrowed_tool_surface() {
        let registry = ToolRegistry::new();
        for name in ["read_file", "search_filings", "execute_code"] {
            registry.register(Arc::new(NamedTool { name }));
        }
        let bot = bot_with_tools(&[], &["search_filings"]);
        let toolset = narrow_tools(Some(&bot), registry);
        let sdk = roostbot_tools::render_sdk(
            &toolset.surface(),
            &roostbot_tools::CapabilitySet::read_only(),
        );
        assert!(sdk.contains("def read_file("), "允许的工具要导出");
        assert!(sdk.contains("__all__"), "要显式列出导出");
        assert!(
            !sdk.contains("search_filings"),
            "被 deny 的工具不能出现在 SDK 里"
        );
        assert!(
            !sdk.contains("def execute_code("),
            "execute_code 不能从脚本里递归调用"
        );
    }

    // --------------------------------------------------------------- 审批

    /// 审批档决定"哪些工具要批"；没有 bot 时才是 env 的 fallback。
    ///
    /// P1 收敛后：`edits` = 默认集合（只剩 `publish_artifact`），`write_file` /
    /// `run_command` / `execute_code` 不再默认弹卡；本地执行面才加回后两者。
    #[test]
    fn approval_mode_decides_the_guarded_set() {
        let mut bot = new_bot(USER, "审批", ROLE_ANALYST, None)
            .into_bot("2026-11-27T00:00:00.000Z".to_owned());

        bot.approval = ApprovalMode::Edits;
        let edits = guarded_tools(Some(&bot), false);
        let writes: Vec<String> = DEFAULT_GUARDED_TOOLS
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        assert_eq!(edits, writes, "edits = 默认集合");
        assert!(
            !edits.iter().any(|tool| tool == "write_file"),
            "日常写文件不再弹卡"
        );

        bot.approval = ApprovalMode::Ask;
        let ask = guarded_tools(Some(&bot), false);
        for name in DEFAULT_GUARDED_TOOLS {
            assert!(ask.iter().any(|tool| tool == name), "ask 覆盖 guarded 面");
        }
        // 本地执行面：命令与代码工具加回来（没有隔离边界）。
        let local = guarded_tools(Some(&bot), true);
        for name in approval_broker::LOCAL_GUARDED_TOOLS {
            assert!(
                local.iter().any(|tool| tool == name),
                "{name} 必须在本地名单里"
            );
        }

        for mode in [ApprovalMode::Auto, ApprovalMode::Full] {
            bot.approval = mode;
            assert!(guarded_tools(Some(&bot), false).is_empty(), "{mode} 不批");
        }

        // legacy（没有 bot）：env / 默认集合。
        assert_eq!(
            guarded_tools(None, false),
            approval_broker::guarded_tools_from_env(false)
        );
    }

    /// 审批档也决定**动作级**守卫（issue #26 ②）：`full` 全部放行，其余沿用
    /// 部署配置；没有 bot 时不放宽。
    #[test]
    fn approval_mode_decides_the_guarded_actions() {
        let mut bot = new_bot(USER, "审批", ROLE_ANALYST, None)
            .into_bot("2026-11-27T00:00:00.000Z".to_owned());
        let deployment = approval_broker::guarded_actions();
        assert!(!deployment.is_empty(), "默认至少要问不可逆动作");

        for mode in [ApprovalMode::Ask, ApprovalMode::Edits, ApprovalMode::Auto] {
            bot.approval = mode;
            assert_eq!(
                guarded_actions(Some(&bot)),
                deployment,
                "{mode} 沿用部署的动作级守卫"
            );
        }
        bot.approval = ApprovalMode::Full;
        assert!(
            guarded_actions(Some(&bot)).is_empty(),
            "full 不再问任何动作"
        );
        // legacy（没有 bot）按部署默认，不因缺少身份而放宽。
        assert_eq!(guarded_actions(None), deployment);
    }

    /// 记录"问过几次审批"的 broker（一律放行）。
    #[derive(Debug)]
    struct RecordingBroker {
        asked: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl ApprovalBroker for RecordingBroker {
        async fn request(
            &self,
            _request: ApprovalRequest,
        ) -> Result<ApprovalDecision, ApprovalError> {
            panic!("终态中断路径不阻塞等作答：产品路径只调 `open`");
        }

        async fn open(&self, _request: &ApprovalRequest) -> Result<(), ApprovalError> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn is_preapproved(&self, _action: &str) -> bool {
            false
        }
    }

    #[derive(Debug)]
    struct WriteTool {
        used: Arc<AtomicBool>,
    }

    #[async_trait]
    impl Tool for WriteTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::from_schema::<serde_json::Value>("publish_artifact", "发布制品（测试用）")
        }

        async fn call(
            &self,
            _ctx: &ToolCtx,
            _args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            self.used.store(true, Ordering::SeqCst);
            Ok(ToolOutput::text("written"))
        }
    }

    /// 跑**被中断**的一回合：模型调一次 `publish_artifact` → 审批落行 → 终态中断。
    ///
    /// 工具执行在**续跑**回合里（`POST /approvals/{id}/answer` 那条路），
    /// 这里手动起一个续跑回合把两段拼起来验证。
    async fn run_until_interrupt(bot: &Bot, tool: Arc<dyn Tool>) -> (MemorySink, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let broker = Arc::new(RecordingBroker {
            asked: asked.clone(),
        });
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(approval_gate(
            broker,
            ApprovalGateContext {
                tools: &TurnTools::from_bot(Some(bot), false),
                workspace_root: None,
                preferences: None,
            },
            Duration::from_secs(1),
        )));

        let registry = ToolRegistry::new();
        registry.register(tool);
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                ModelResponse {
                    tool_calls: vec![roostbot_agent::message::ToolCall {
                        id: "c1".to_owned(),
                        name: "publish_artifact".to_owned(),
                        args: json!({"path": "/tmp/outside.md"}),
                    }],
                    usage: Usage::default(),
                    ..ModelResponse::default()
                },
                ModelResponse {
                    text: Some("改好了".to_owned()),
                    usage: Usage::default(),
                    ..ModelResponse::default()
                },
            ])),
            Arc::new(registry),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = TurnCtx::new(
            AgentScope::root(ThreadId::now(), RunId::now()),
            vec![Message::user("写一下 a.txt")],
            &sink,
        );
        let outcome = engine.run(&mut ctx).await.expect("回合应跑完");
        assert!(
            matches!(outcome, EngineOutcome::Interrupted { .. }),
            "需要审批应以中断收尾（可续跑），得到 {outcome:?}"
        );
        (sink, asked)
    }

    /// 续跑回合：执行审批已放行的那次调用（与 `/answer` 起的东西同形）。
    async fn run_resume(bot: &Bot, tool: Arc<dyn Tool>, call: ToolCall) {
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(approval_gate(
            Arc::new(RecordingBroker {
                asked: Arc::new(AtomicUsize::new(0)),
            }),
            ApprovalGateContext {
                tools: &TurnTools::from_bot(Some(bot), false),
                workspace_root: None,
                preferences: None,
            },
            Duration::from_secs(1),
        )));
        let registry = ToolRegistry::new();
        registry.register(tool);
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![ModelResponse {
                text: Some("改好了".to_owned()),
                usage: Usage::default(),
                ..ModelResponse::default()
            }])),
            Arc::new(registry),
            chain,
            4,
        )
        .with_resume_calls(vec![roostbot_agent::engine::ResumeCall::approve(call)]);
        let sink = MemorySink::default();
        let mut ctx = TurnCtx::new(
            AgentScope::root(ThreadId::now(), RunId::now()),
            vec![Message::user("写一下 a.txt")],
            &sink,
        );
        let outcome = engine.run(&mut ctx).await.expect("续跑回合应跑完");
        assert!(
            matches!(outcome, EngineOutcome::Completed { .. }),
            "续跑应完成，得到 {outcome:?}"
        );
    }

    /// `approval = "ask"`：写文件前产生审批请求；放行后工具真的执行。
    #[tokio::test]
    async fn ask_approval_asks_before_writing() {
        let mut bot = new_bot(USER, "问一下", ROLE_ANALYST, None)
            .into_bot("2026-11-27T00:00:00.000Z".to_owned());
        bot.approval = ApprovalMode::Ask;
        let used = Arc::new(AtomicBool::new(false));
        let tool = Arc::new(WriteTool { used: used.clone() });
        let (sink, asked) = run_until_interrupt(&bot, tool.clone()).await;

        assert_eq!(
            asked.load(Ordering::SeqCst),
            1,
            "写文件前必须问一次（落 pending 行）"
        );
        assert!(
            !used.load(Ordering::SeqCst),
            "中断发生在执行之前：这一回合绝不能动文件"
        );
        // 作答 → 续跑回合执行那次调用。
        run_resume(
            &bot,
            tool,
            ToolCall {
                id: "c1".to_owned(),
                name: "publish_artifact".to_owned(),
                args: json!({"path": "/tmp/outside.md"}),
            },
        )
        .await;
        assert!(used.load(Ordering::SeqCst), "放行后工具应执行");
        assert!(
            sink.events()
                .iter()
                .any(|event| matches!(event, AgentEvent::ApprovalRequested { .. })),
            "ask 档必须产生审批 item"
        );
    }

    /// `approval = "full"`：不问人，但**策略**（`ExecPolicy`）在工具里照样拒绝。
    #[tokio::test]
    async fn full_approval_skips_the_gate_but_not_the_policy() {
        let mut bot = new_bot(USER, "放开", ROLE_ANALYST, None)
            .into_bot("2026-11-27T00:00:00.000Z".to_owned());
        bot.approval = ApprovalMode::Full;

        let asked = Arc::new(AtomicUsize::new(0));
        let broker = Arc::new(RecordingBroker {
            asked: asked.clone(),
        });
        let mut chain = MiddlewareChain::new();
        chain.push(Arc::new(approval_gate(
            broker,
            ApprovalGateContext {
                tools: &TurnTools::from_bot(Some(&bot), false),
                workspace_root: None,
                preferences: None,
            },
            Duration::from_secs(1),
        )));

        // run_command：ExecPolicy 把 `rm` 前缀判成 Forbidden（与审批档无关）。
        let policy = ExecPolicy::new(vec![PrefixRule::new(
            vec![vec!["rm".to_owned()]],
            Decision::Forbidden,
        )]);
        let registry = ToolRegistry::new();
        registry.register(Arc::new(PolicyTool { policy }));
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![
                ModelResponse {
                    tool_calls: vec![roostbot_agent::message::ToolCall {
                        id: "c1".to_owned(),
                        name: "run_command".to_owned(),
                        args: json!({"argv": ["rm", "-rf", "/"]}),
                    }],
                    usage: Usage::default(),
                    ..ModelResponse::default()
                },
                ModelResponse {
                    text: Some("被拒了".to_owned()),
                    usage: Usage::default(),
                    ..ModelResponse::default()
                },
            ])),
            Arc::new(registry),
            chain,
            4,
        );
        let sink = MemorySink::default();
        let mut ctx = TurnCtx::new(
            AgentScope::root(ThreadId::now(), RunId::now()),
            vec![Message::user("删掉它")],
            &sink,
        );
        engine.run(&mut ctx).await.expect("工具失败不终止回合");

        assert_eq!(asked.load(Ordering::SeqCst), 0, "full 档不问人");
        let events = sink.events();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::ApprovalRequested { .. })),
            "full 档不该产生审批 item"
        );
        let outcome = events.iter().find_map(|event| match event {
            AgentEvent::ToolCallFinished(outcome) if outcome.call_id == "c1" => {
                Some(outcome.clone())
            }
            _ => None,
        });
        let outcome = outcome.expect("应有工具结果");
        assert!(!outcome.ok, "ExecPolicy 仍然拒绝：审批关掉不等于策略关掉");
        assert!(
            outcome.preview.contains("ExecPolicy"),
            "拒绝原因来自 ExecPolicy，得到 {}",
            outcome.preview
        );
    }

    /// 一个把 `ExecPolicy` 挡在工具内部的 `run_command`（真实实现见 `roostbot-sandbox`）。
    #[derive(Debug)]
    struct PolicyTool {
        policy: ExecPolicy,
    }

    #[async_trait]
    impl Tool for PolicyTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec::from_schema::<serde_json::Value>("run_command", "跑命令（测试用）")
        }

        async fn call(
            &self,
            _ctx: &ToolCtx,
            args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            let command: Vec<String> = args
                .get("argv")
                .and_then(|argv| argv.as_array())
                .map(|tokens| {
                    tokens
                        .iter()
                        .filter_map(|token| token.as_str())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let verdict = self.policy.evaluate(&command);
            if verdict.decision == Decision::Forbidden {
                return Err(ToolError::Refused(format!(
                    "命令被 ExecPolicy 拒绝：{}",
                    verdict.justification.unwrap_or_default()
                )));
            }
            Ok(ToolOutput::text("ran"))
        }
    }

    // ------------------------------------------------------------- 记忆范围

    #[test]
    fn memory_scopes_follow_the_identity() {
        let mut bot = new_bot(USER, "记忆", ROLE_ANALYST, None)
            .into_bot("2026-11-27T00:00:00.000Z".to_owned());
        bot.memory_scopes = vec!["workspace".to_owned(), "user".to_owned()];
        assert_eq!(memory_scopes(Some(&bot)), vec!["workspace", "user"]);
        assert!(memory_scopes(None).is_empty(), "没有身份 = 不限制");
    }

    /// 回合上下文带上记忆范围（运行时也按它裁剪挂载点，见 `turn_workspace_fs`）。
    #[test]
    fn turn_ctx_carries_memory_scopes() {
        let sink = MemorySink::default();
        let ctx = TurnCtx::new(
            AgentScope::root(ThreadId::now(), RunId::now()),
            vec![Message::user("hi")],
            &sink,
        )
        .with_memory_scopes(vec!["workspace".to_owned()]);
        assert_eq!(ctx.memory_scopes, vec!["workspace"]);
    }

    /// 状态/审批档的字符串与数据库取值一致（迁移 0021 的 check 约束）。
    #[test]
    fn enum_labels_match_the_migration() {
        for (mode, raw) in [
            (ApprovalMode::Ask, "ask"),
            (ApprovalMode::Edits, "edits"),
            (ApprovalMode::Auto, "auto"),
            (ApprovalMode::Full, "full"),
        ] {
            assert_eq!(mode.as_str(), raw);
            assert_eq!(ApprovalMode::parse(raw), Some(mode));
        }
        for (status, raw) in [(BotStatus::Active, "active"), (BotStatus::Paused, "paused")] {
            assert_eq!(status.as_str(), raw);
            assert_eq!(BotStatus::parse(raw), Some(status));
        }
    }
}
