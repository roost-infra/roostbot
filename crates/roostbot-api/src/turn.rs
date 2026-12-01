//! 起一个回合：**HTTP 与 worker 共用**的唯一入口。
//!
//! `POST /threads/{id}/messages` 与自动化的 `automation_fire` 都走
//! [`start_turn`]：**身份解析**（批次 6b）、模型校验、工作区归属、并发准入、
//! 历史投影、落库与后台引擎只有一套实现。否则两处各写一份，迟早出现
//! "接口能发、定时任务不能发"的漂移。
//!
//! ## 这一轮以谁的身份跑
//!
//! 每回合先问 [`crate::bot_resolver::resolve_turn_bot`]：线程带的 bot → 地方的默认
//! analyst → Home 的 CoS（懒创建）→ 没有（legacy，照旧跑）。答案决定模型、工具面、
//! 审批档与记忆范围；`paused` 的 bot 在这一步就 409，不写任何东西。
//!
//! ## 模型优先级（issue #30 起可切换）
//!
//! `bot.model` > 请求里的 `model` > 线程设置 > 用户 `preferred_model` > 目录默认。
//!
//! - bot 带模型时：它**就是**这一轮的模型。线程设置与请求里的 model 都被盖过
//!   （记一条 debug 日志），因为"以谁的身份跑"本来就包含模型；
//! - bot 不带模型时：请求里显式给了 `model` 就以它为准，并写回线程设置
//!   （换模型不再需要新线程）；没给就沿用线程设置；线程也没有模型时才看用户
//!   的 `preferred_model`（#238，套餐 / provider 不可用时 warn 后回落目录默认）。
//!   校验与写入都在本函数内完成（目录解析失败 = 400 `model_unavailable`，
//!   赢下并发准入后才落 `settings`）；
//! - bot 的 model 不属于线程设置：`PATCH /bots/{id}` 改了它，**下一回合就生效**
//!   （见 [`crate::bot_resolver::choose_model`]）。
//!
//! 边界：本函数只负责**接受**回合（202 / job 成功），引擎在后台跑；
//! 调用方拿到的 `run_id` 可以用来查状态或订阅 SSE。

use roostbot_core::{BotId, RunId, ThreadId, TurnId};
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus, ThreadSettings};
use roostbot_protocol::{Thread, Turn, TurnStatus};
use roostbot_store::{ThreadEvent, ThreadEventKind};
use roostbot_telemetry::RunSource;
use serde_json::Value;
use uuid::Uuid;

use crate::auth::Principal;
use crate::bot_resolver;
use crate::catalog::{CatalogError, ModelCatalog};
use crate::error::ApiError;
use crate::state::AppState;
use crate::tier::plan_tier;

/// 从首条消息取一个标题：第一行、去掉列表/引用前缀、最多 60 个字符。
fn derive_thread_title(text: &str) -> Option<String> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?
        .trim_start_matches(['#', '>', '-', '*', ' ', '\t'])
        .trim();
    if line.is_empty() {
        return None;
    }
    let mut title: String = line.chars().take(60).collect();
    if line.chars().count() > 60 {
        title.push('…');
    }
    Some(title)
}

/// 起回合的输入。`model` 是"这一轮用哪个模型"：显式给出时以它为准并写回线程
/// 设置（issue #30，线程模型可切换）；没给时沿用线程设置。
///
/// 例外：这一轮命中的 bot **带了模型**（批次 6b）时，请求里的 `model` 会被身份盖过
/// （见模块文档的模型优先级）。
#[derive(Debug, Clone)]
pub struct StartTurn {
    pub thread_id: ThreadId,
    pub user_id: String,
    /// 用户这一轮说的话；`None` = **续跑回合**。
    ///
    /// 续跑（`POST /approvals/{id}/answer`）不伪造一条用户消息：历史里已经有
    /// `assistant(tool_calls)` + `tool(tool_result)` 成对，模型要的是"接着这次
    /// 工具结果往下说"，而不是"用户又说了一句"。`conversation::spawn_run` 因此
    /// 不再无条件 `push(Message::user(..))`。
    pub prompt: Option<String>,
    pub model: Option<String>,
    /// 续跑开头要补结果的工具调用（审批作答后，引擎在模型循环**之前**执行）。
    ///
    /// 空 = 普通回合；非空 = 续跑。`prompt` 与它互斥（续跑不写 user item）。
    pub resume: Vec<roostbot_agent::engine::ResumeCall>,
    /// 用户随这条消息发的图片（已解码校验，尚未落盘）。
    ///
    /// 落盘要等工作区解析出来（见 [`start_turn_with_source`]）：文件名是服务端
    /// uuid，写到 `<workspace>/.agents/uploads/`。空 = 纯文本消息。
    pub(crate) images: Vec<crate::images::NewImage>,
    /// 本条消息点名使用的技能**名字**（已归一化：去重、≤3）。
    ///
    /// 加性字段：默认空 = 不带技能，历史与请求体形状不变。名字在
    /// [`start_turn_with_source`] 里解析成正文（工作区磁盘 → 内置资产），解析
    /// 失败是 400 `unknown_skill`，发生在建线程之前。
    pub skills: Vec<String>,
    /// 这是一次 **retry** 时，被重试的 turn（issue #122，ADR 0023）。
    ///
    /// 新 turn **不带 user 消息**（`prompt = None`）：它从失败 turn 已落库的历史
    /// 继续跑，避免把同一句提问在历史里写两遍。`runs.retry_of_turn_id` 记下
    /// 这层关系，`runs_retry_of_turn` 唯一索引保证一个失败 turn 最多重试一次。
    pub retry_of: Option<TurnId>,
    /// 本次 send **点名**投递的评论（"立即发送"，issue #239）；空 = 走排队领取。
    ///
    /// 领取动作把评论置 `sent` + 已读后返回正文，与排队领取的注入落点相同。
    /// 只有"开新回合"的路径带它：线程在跑时收件箱只能存文本，API 层直接 409
    /// `comments_unavailable`，不静默丢评论。
    pub(crate) comment_ids: Vec<Uuid>,
    /// 用户发送这批评论时的阅读位置（前端 `ArtifactReading`）。`None` = 没有
    /// 点名评论 / 排队领取（不知道用户当下的阅读位置）。
    pub(crate) comment_reading: Option<crate::message_comments::CommentReading>,
}

impl StartTurn {
    /// 普通回合：用户发了一句话。
    #[must_use]
    pub fn user(
        thread_id: ThreadId,
        user_id: impl Into<String>,
        prompt: impl Into<String>,
    ) -> Self {
        Self {
            thread_id,
            user_id: user_id.into(),
            prompt: Some(prompt.into()),
            model: None,
            resume: Vec::new(),
            images: Vec::new(),
            skills: Vec::new(),
            retry_of: None,
            comment_ids: Vec::new(),
            comment_reading: None,
        }
    }

    /// 续跑回合：审批已结算，先把这次调用补进历史再接着跑（无 user 消息）。
    #[must_use]
    pub fn resume(
        thread_id: ThreadId,
        user_id: impl Into<String>,
        call: roostbot_agent::engine::ResumeCall,
    ) -> Self {
        Self::resume_with(thread_id, user_id, vec![call])
    }

    /// 同 [`Self::resume`]，但一次补多个调用（park 唤醒的调用列表也是这个形状）。
    #[must_use]
    pub fn resume_with(
        thread_id: ThreadId,
        user_id: impl Into<String>,
        calls: Vec<roostbot_agent::engine::ResumeCall>,
    ) -> Self {
        Self {
            thread_id,
            user_id: user_id.into(),
            prompt: None,
            model: None,
            resume: calls,
            images: Vec::new(),
            skills: Vec::new(),
            retry_of: None,
            comment_ids: Vec::new(),
            comment_reading: None,
        }
    }

    /// retry 回合（issue #122）：不写 user item，从失败 turn 的历史继续跑。
    ///
    /// 调用方（`routes::threads::post_retry`）已经校验过 `retried_turn_id` 是
    /// 线程最新失败 turn；这里只负责把关系落进 `runs.retry_of_turn_id`。
    #[must_use]
    pub fn retry(thread_id: ThreadId, user_id: impl Into<String>, retried_turn_id: TurnId) -> Self {
        Self {
            thread_id,
            user_id: user_id.into(),
            prompt: None,
            model: None,
            resume: Vec::new(),
            images: Vec::new(),
            skills: Vec::new(),
            retry_of: Some(retried_turn_id),
            comment_ids: Vec::new(),
            comment_reading: None,
        }
    }

    /// 指定模型（显式给出时以它为准并写回线程设置；续跑沿用线程设置）。
    #[must_use]
    pub fn with_model(mut self, model: Option<String>) -> Self {
        self.model = model;
        self
    }

    /// 带上随消息发送的图片（已解析/校验）。续跑回合不用它。
    #[must_use]
    pub(crate) fn with_images(mut self, images: Vec<crate::images::NewImage>) -> Self {
        self.images = images;
        self
    }

    /// 带上本条消息点名使用的技能名（已归一化）。续跑回合不用它。
    #[must_use]
    pub fn with_skills(mut self, skills: Vec<String>) -> Self {
        self.skills = skills;
        self
    }

    /// 带上本次 send 点名投递的评论（"立即发送"，issue #239）。
    #[must_use]
    pub fn with_comments(
        mut self,
        comment_ids: Vec<Uuid>,
        reading: Option<crate::message_comments::CommentReading>,
    ) -> Self {
        self.comment_ids = comment_ids;
        self.comment_reading = reading;
        self
    }
}

/// 已接受的回合。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartedTurn {
    pub run_id: RunId,
    pub turn_id: TurnId,
}

/// 接受一个回合：校验 → 准入 → 落 turn/user item → 后台跑引擎。
///
/// 失败时**不**留下线程或 run：模型校验、准入、历史读取都在写库之前；
/// 唯一的例外是 `begin_run` 赢下后存储抖动，此时会归还准入槽位再返回错误。
pub async fn start_turn(state: &AppState, request: StartTurn) -> Result<StartedTurn, ApiError> {
    start_turn_with_source(state, request, RunSource::Thread).await
}

/// 同 [`start_turn`]，但显式指定来源（`runs_started_total{source}`）。
///
/// 只有"自动化触发"与"线程/房间"需要区分：其余调用方（定时唤醒、子代理、收件箱
/// 续跑）都属于线程路径，用默认值即可——默认值集中在 [`start_turn`] 一处。
pub async fn start_turn_with_source(
    state: &AppState,
    request: StartTurn,
    source: RunSource,
) -> Result<StartedTurn, ApiError> {
    let StartTurn {
        thread_id,
        user_id,
        prompt,
        model,
        resume,
        images,
        skills,
        retry_of,
        comment_ids,
        comment_reading,
    } = request;
    let run_id = RunId::now();
    let requested = model.and_then(|model| {
        let model = model.trim();
        (!model.is_empty()).then(|| model.to_owned())
    });

    // 先读线程设置：线程可能还不存在（首次发消息），NotFound 视为新建。
    // 模型校验失败（400）不该建线程，所以 create 放到校验之后。
    // 起跑前只需要元数据（设置/存在性），不读 items——那会为每回合多读最多 5000 条。
    let stored_thread = match state.stores.thread.load_thread(thread_id).await {
        Ok(thread) => thread,
        Err(roostbot_store::StoreError::NotFound(_)) => {
            // 「已软删」不能当成「首次创建」：否则给已删除的线程发消息会复活它。
            if state.stores.thread.deleted(thread_id).await? {
                return Err(thread_not_found(thread_id));
            }
            None
        }
        Err(err) => return Err(err.into()),
    };
    // 归属：别人的线程一律 404（不泄露存在性）；首次创建时 owner 为 None。
    if stored_thread.is_some()
        && state.stores.thread.owner(thread_id).await?.as_deref() != Some(user_id.as_str())
    {
        return Err(thread_not_found(thread_id));
    }
    let current = stored_thread
        .as_ref()
        .and_then(|thread| thread.settings.model.clone());

    // issue #30：线程模型**可切换**。请求里的 `model` 与当前不同时以请求为准，
    // 下面选中的模型会写回线程设置（借同一套目录解析 / 准入后再落库的路径，
    // 被拒的请求不留写入）。bot 身份优先的规则不变：`choose_model` 在 bot 带
    // 模型时忽略请求，此时 `from_bot = true`，模型仍不写进线程设置。

    // 这一轮**在哪个地方**跑：已存在的线程以自己的工作区为准（房间 / DM 线程挂在
    // home），新线程落在用户的 home。先定地方，再问身份——"地方的默认 bot"要它。
    let home = state
        .stores
        .workspace
        .ensure_home(home_workspace(state, &user_id))
        .await?;
    let workspace = match stored_thread.as_ref().map(|thread| thread.workspace_id) {
        Some(workspace_id) if workspace_id != home.id && !workspace_id.as_uuid().is_nil() => state
            .stores
            .workspace
            .get(workspace_id)
            .await?
            .unwrap_or_else(|| home.clone()),
        _ => home.clone(),
    };

    // 消息级技能：工作区定了才能读 `.agents/skills/`，所以解析放在这里——**建线程
    // 之前**。未知技能在这里 400 `unknown_skill`，被拒的发送不留任何写入。
    let skills = crate::message_skills::resolve(&state.workspace_root(&workspace), &skills)?;

    // 这一轮以谁的身份跑（批次 6b）。`paused` 的 bot 在这里就 409，
    // 且发生在盖章 / 建线程之前：被拒的发送不留任何写入。
    let bot = bot_resolver::resolve_turn_bot(state, &user_id, thread_id, Some(&workspace)).await?;

    let principal = Principal::new(user_id.clone());
    let plan = plan_tier(state, &principal).await;
    // 身份带 provider（批次 6d）：它是**硬约束**而不是提示——bot 指定了 provider
    // 时，这一轮必须跑在那个 provider 的模型上；目录里该模型属于别的 provider
    // 就明确报 400 `provider_unavailable`，不静默换一个 provider 跑。
    let bot_provider = bot
        .as_ref()
        .and_then(|bot| bot.provider.as_deref())
        .map(str::trim)
        .filter(|provider| !provider.is_empty());

    // #238：用户偏好是"没有更具体选择时"的默认。读失败按空偏好处理：
    // 偏好服务抖动不该让用户发不出消息（偏好只是路由提示，不是授权）。
    let preferences = match state.stores.user.get_preferences(&user_id).await {
        Ok(preferences) => preferences,
        Err(err) => {
            tracing::warn!(user = %user_id, error = %err, "读取用户偏好失败，本回合按默认设置跑");
            Value::Object(serde_json::Map::new())
        }
    };
    let bot_has_model = bot
        .as_ref()
        .and_then(|bot| bot.model.as_deref())
        .map(str::trim)
        .is_some_and(|model| !model.is_empty());
    let preference_model = if !bot_has_model && current.is_none() && requested.is_none() {
        preferred_model(&state.catalog, &preferences, plan, bot_provider)
    } else {
        None
    };

    // 模型优先级：bot.model > 请求 > 线程设置 > 用户 preferred_model > 目录默认。
    let thread_or_preferred = current.clone().or(preference_model);
    let choice = bot_resolver::choose_model(
        bot.as_ref(),
        thread_or_preferred.as_deref(),
        requested.as_deref(),
        state.catalog.default_key(),
    );
    let selected = choice.selected.clone();
    // issue #187：解析出**整条**降级链（主模型 + 候选）。链的候选只做尽力而为，
    // 主模型的失败语义与引入降级前完全一致；#238 的用户 `fallback_models`
    // 追加在部署清单的候选之后。
    let mut chain = state
        .catalog
        .resolve_chain(&selected, plan, bot_provider)
        .map_err(|err| model_unavailable(&selected, &err))?;
    append_user_fallbacks(&state.catalog, &mut chain, &preferences, plan, bot_provider);
    let offered_efforts = chain.primary.reasoning_efforts.clone();
    let (turn_model, fallbacks) =
        crate::conversation::build_turn_chain(state, chain).map_err(|err| {
            tracing::error!(model = %selected, error = %err, "模型构造失败");
            // 契约 §4：构造失败要标记不可用，下一次列表可见。
            state.mark_model_unavailable(&selected);
            ApiError::ModelInitFailed {
                model: selected.clone(),
                reason: err.to_string(),
            }
        })?;

    // 校验通过后才建线程，并把选中的模型写进线程设置（两种存储都落库）。
    //
    // 身份在**建线程时**就写上（新线程因此第一次发送后就有 `bot_id`）；
    // 已存在的线程在 resolver 里已经"盖一次"，`create` 也不会覆盖它
    // （内存实现保住已有 bot_id，PG 侧是 `coalesce`）。
    let thread_model = if choice.from_bot {
        // 模型来自 bot 身份：**不**写进线程设置，否则 `PATCH /bots` 改的模型会被
        // 线程里的旧值挡住（那就不再是"下一回合生效"）。
        None
    } else {
        Some(selected.clone())
    };
    // #238：线程没有显式推理档位 / 快速模式时，把用户 `model_preference` 的
    // per-model profile（账户级同名字段兜底）作为缺省值。常规路径先
    // `POST /threads` 建线程再发首条消息，此时 `stored_thread` 已是 Some，所以
    // 判断依据是**线程设置里这两个字段是否为空**，而不是线程是否存在。
    // 线程上的显式值（PATCH 写入 / 上次补齐后落库的值）永远优先：`Some` 不被覆盖。
    // bot 身份的模型不属于线程设置，也不谈 per-model profile。
    let (pref_effort, pref_fast) = if thread_model.is_some() {
        model_preference_tuning(&preferences, &selected, &offered_efforts)
    } else {
        (None, None)
    };
    let missing_effort = stored_thread
        .as_ref()
        .is_none_or(|thread| thread.settings.reasoning_effort.is_none());
    let missing_fast = stored_thread
        .as_ref()
        .is_none_or(|thread| thread.settings.fast_mode.is_none());
    let seed_effort = if missing_effort { pref_effort } else { None };
    let seed_fast = if missing_fast { pref_fast } else { None };
    state
        .stores
        .thread
        .create(
            Thread {
                id: thread_id,
                workspace_id: workspace.id,
                title: None,
                parent_thread_id: None,
                bot_id: bot.as_ref().map(|bot| BotId::from_uuid(bot.id)),
                settings: ThreadSettings {
                    model: thread_model.clone(),
                    reasoning_effort: seed_effort.clone(),
                    fast_mode: seed_fast,
                    ..ThreadSettings::default()
                },
                updated_at: String::new(),
            },
            &user_id,
        )
        .await?;

    // 主会话（批次 6d）：bot 第一次被用来开线程时记下来，`GET /bots/{id}` 回显给
    // UI（"回到这个 bot 的主会话"）。语义是**只在为空时写**（存储层 CAS），
    // 所以并发两回合、或之后在别的线程里跑，都不会把主会话改来改去。
    //
    // 子代理线程**不算**主会话（`parent_thread_id` 非空直接跳过）：子线程继承
    // 父线程的 bot（`subagent_spawner`），不跳过会让一个 bot 的主会话变成某次
    // 派活的内部线程——UI 不该"回到"那里。
    //
    // 与线程盖章同口径：归属元数据写失败**不拦回合**（never fail a turn over a
    // provenance write），只记日志。
    let is_subagent_thread = stored_thread
        .as_ref()
        .is_some_and(|thread| thread.parent_thread_id.is_some());
    if let Some(bot) = &bot
        && !is_subagent_thread
    {
        match state
            .stores
            .bots
            .set_primary_thread(bot.id, thread_id)
            .await
        {
            Ok(true) => {
                tracing::info!(bot_id = %bot.id, %thread_id, "已记录 bot 的主会话线程");
            }
            Ok(false) => tracing::debug!(bot_id = %bot.id, %thread_id, "主会话已存在，保留它"),
            Err(err) => {
                tracing::warn!(bot_id = %bot.id, %thread_id, error = %err, "主会话写入失败");
            }
        }
    }

    // 变更流："线程创建"（用户级 feed 的另一个写入点）。
    // `create` 是幂等的（已存在只刷新 `updated_at`），所以只在这一回合**真的新建**
    // 线程时写一条 —— 否则第二个回合又会冒出一条"新线程"。
    if stored_thread.is_none() {
        record_thread_event(
            state.stores.user_center.as_ref(),
            &user_id,
            thread_id,
            ThreadEventKind::ThreadCreated,
            serde_json::json!({ "workspace_id": home.id.to_string() }),
        )
        .await;
    }

    // 授权在网关（ADR 0023）：起回合时**只调一次**，且在占线程槽位之前——
    // 网关不可用要 503，不能留下一个永远 `running` 的 run。写出来的 vault 文件
    // 是明文，所以这一回合真的起跑前任何失败都由 `PendingVault` 的 Drop 删掉。
    let prepared = crate::vault::prepare_vault_for_run(
        state,
        &user_id,
        workspace.id,
        run_id,
        bot.as_ref().map(|bot| bot.id),
    )
    .await?;

    // 图片落盘放在 `begin_run` **之前**：一旦占住了线程的 running 槽位，
    // 后续任何失败（包括写图片）都必须走完整的回合收尾；写文件这种可重试的
    // 前置步骤失败时，宁可在磁盘上留个孤儿文件，也不要留下一个永远 running
    // 的 run 把线程锁死。
    //
    // 只读工作区连 `.agents/*` 都不该写（与文件工具的策略一致）：图片请求
    // 在这里明拒，不偷偷绕过 access。
    if !images.is_empty()
        && matches!(
            workspace.access,
            roostbot_protocol::workspace::WorkspaceAccess::ReadOnly
        )
    {
        return Err(ApiError::WriteDenied);
    }
    // 文件名是服务端 uuid；字节留在 `stored_images` 里给当前回合直接编 data URL，
    // 不必回读（历史回放才需要读文件，见 `images::resolve_history_images`）。
    let stored_images =
        crate::images::persist_all(&state.workspace_root(&workspace), workspace.id, images).await?;
    let prompt_images = crate::images::to_message_images(&stored_images);
    let image_refs: Vec<roostbot_protocol::item::ImageRef> = stored_images
        .iter()
        .map(|stored| stored.image.clone())
        .collect();

    // retry（issue #122）：与普通回合共用同一套准入 / 落库 / 起跑，只是
    // run 行多记一个 `retry_of_turn_id`，且不带新的 user item（`prompt=None`）。
    // `runs_retry_of_turn` 的部分唯一索引在数据库里挡住「同一个 turn 重试两次」。
    match retry_of {
        Some(retried_turn_id) => {
            match state
                .stores
                .thread
                .begin_retry_run(thread_id, run_id, retried_turn_id)
                .await
            {
                Ok(()) => {}
                Err(roostbot_store::StoreError::Conflict(_)) => {
                    return Err(ApiError::TurnInProgress { thread_id });
                }
                Err(err) => return Err(err.into()),
            }
        }
        None => match state.stores.thread.begin_run(thread_id, run_id).await {
            Ok(()) => {}
            Err(roostbot_store::StoreError::Conflict(_)) => {
                return Err(ApiError::TurnInProgress { thread_id });
            }
            Err(err) => return Err(err.into()),
        },
    }
    // 赢下线程的并发准入（`begin_run`）后才落设置：输掉 409 的请求不该改线程。
    // 只有"线程自己的模型"才落库：bot 带的模型属于身份，见上面的 thread_model。
    // 线程缺省的 per-model profile 值与模型一起落库：PG 的 `create` 不写 settings，
    // 真正的写入在这一步；预创建线程的首条消息也靠这一步补齐。
    //
    // 整对象覆盖必须**保留已有字段**（T8b 的 `skills_hash`）：一次模型写入
    // 不能把技能清单簿记抹掉，否则下一回合会重复追加一条 system。
    //
    // `turn_id` 在这里先生成：下面的设置写入失败时要收尾**这一次** run，
    // 而 `TurnStarted` 还没落库（items.turn_id 没有外键，先写系统 item 合法）。
    let turn_id = TurnId::now();
    let model_changed = thread_model.is_some() && current.as_deref() != Some(selected.as_str());
    if model_changed || seed_effort.is_some() || seed_fast.is_some() {
        let mut settings = stored_thread
            .as_ref()
            .map_or_else(ThreadSettings::default, |thread| thread.settings.clone());
        if model_changed {
            settings.model.clone_from(&thread_model);
        }
        // 只补空：线程上的显式值（PATCH 写入）优先。
        if settings.reasoning_effort.is_none() {
            settings.reasoning_effort = seed_effort;
        }
        if settings.fast_mode.is_none() {
            settings.fast_mode = seed_fast;
        }
        if let Err(err) = state.stores.thread.set_settings(thread_id, settings).await {
            // `begin_run` 已经占住线程的 running 槽位：写入失败必须先把这一次
            // run 收口，否则同一线程的后续发送会一直 409，直到租约清扫。
            // 只结束这一个 run，不影响其它回合。
            if let Err(cleanup) = state
                .stores
                .thread
                .append(
                    thread_id,
                    ThreadEvent::TurnFinished {
                        run_id,
                        turn_id,
                        status: TurnStatus::Failed,
                        usage: None,
                    },
                )
                .await
            {
                tracing::warn!(
                    %thread_id,
                    %run_id,
                    error = %cleanup,
                    "回合设置写入失败后收尾 run 也失败"
                );
            }
            return Err(err.into());
        }
    }

    state.admission.try_acquire_turn(run_id).map_err(|err| {
        // admission 失败：把刚抢到的 run 放掉，否则这个线程会被永久锁住。
        ApiError::from(err)
    })?;

    // T8b：会话级 system / 技能清单必须在**本轮 user item 之前**落库。
    // item 的写入顺序就是历史顺序：放后面会让下一轮投影把清单更新挪到 user
    // 之后，"第 N 回合以上一回合为前缀"就断了。
    // 返回值 = 本回合可用技能名（issue #92）：读触发中间件据此过滤"未知技能名"。
    // `None`（清单没算出来）时不装中间件，不记录任何读触发。
    let known_skills =
        crate::conversation::sync_session_system(state, thread_id, turn_id, run_id, bot.as_ref())
            .await;

    // issue #190 第 4 条：子代理的角色预设。线程设置里存的只是角色名，正文在
    // 编进二进制的角色目录里（`subagent_roles`）。普通线程没有这一段 → `None`，
    // 工具面与提示词与引入之前完全一致。
    let role = crate::subagent_roles::for_thread(stored_thread.as_ref());

    // 读历史放在准入之后：429 的请求不应该碰存储。
    let (history, turn_index) = match load_history(state, thread_id).await {
        Ok(prepared) => prepared,
        Err(err) => {
            // 不能漏掉已经占用的槽位，否则存储故障会让 API 永久 429。
            state.admission.release_turn(run_id);
            return Err(err);
        }
    };

    tracing::info!(
        %thread_id,
        %run_id,
        user = %user_id,
        history_messages = history.len(),
        "接受回合"
    );
    let turn = Turn {
        id: turn_id,
        thread_id,
        run_id,
        index: turn_index,
        status: TurnStatus::Running,
    };
    // 续跑回合没有 user item：历史里的"用户输入"早就在原地了，伪造一条会让
    // 模型以为用户又说了话，也会把前缀缓存整段推走。
    let user_item = prompt.as_ref().map(|prompt| Item {
        seq: None,
        id: ItemId::now(),
        turn_id,
        status: ItemStatus::Completed,
        kind: ItemKind::UserMessage {
            text: prompt.clone(),
            images: image_refs,
        },
    });
    if let Err(err) = persist_turn_start(state, thread_id, run_id, turn, user_item).await {
        // 存储失败时不接受这个回合：没落库的历史不可重放。
        state.admission.release_turn(run_id);
        return Err(err);
    }

    // 首个回合给线程起个标题：前端标题栏读 `thread.title`，为空时只能回退成
    // 工作区名（所有对话看起来同名）。只写一次；已经给过标题就不动。
    if stored_thread
        .as_ref()
        .and_then(|thread| thread.title.as_deref())
        .is_none_or(str::is_empty)
        && let Some(text) = prompt.as_deref()
        && let Some(title) = derive_thread_title(text)
        && let Err(err) = state
            .stores
            .thread
            .update_thread(thread_id, Some(Some(title)), None, None)
            .await
    {
        tracing::warn!(%thread_id, error = %err, "首回合写线程标题失败（不拦回合）");
    }

    // 文件评论：点名投递（"立即发送"，issue #239）先领，再领排队中的（issue
    // #198）。两次领取都是"置 sent + 已读"的原子动作，命名那批已经 sent，
    // 排队口径不会重复带。续跑/重试回合（`prompt = None`）不领：
    // 它们不是"下一次 send"。
    let comments = if prompt.is_some() {
        let mut comments = if comment_ids.is_empty() {
            Vec::new()
        } else {
            deliver_named_comments(state, &user_id, &comment_ids).await
        };
        comments.extend(deliver_queued_comments(state, thread_id, &user_id).await);
        comments
    } else {
        Vec::new()
    };
    // 阅读位置只对"点名投递"这一批有意义；没有评论时也不进上下文。
    let comment_reading = (!comments.is_empty()).then_some(comment_reading).flatten();

    // 走到这里才提交 vault 文件：上面的每一步都可能失败，失败时 Drop 已删文件。
    // grant（token + claims）跟着回合进 `RunStart`：工具面按 claims 的权限快照装配。
    let grant = prepared.grant;
    let vault_file = prepared.vault.commit();

    spawn_run(
        state,
        RunStart {
            thread_id,
            workspace_id: Some(workspace.id),
            run_id,
            turn_id,
            history,
            prompt,
            prompt_images,
            resume,
            skills,
            known_skills,
            comments,
            comment_reading,
            model: turn_model.model,
            // 起跑时解析出来的窗口就是这一轮压缩预算的依据（与模型同一份解析结果）。
            context_window: turn_model.context_window,
            bot,
            vault_file,
            grant,
            source,
            provider: turn_model.provider,
            model_key: turn_model.key,
            // issue #229：子代理线程的模型用量带来源，普通线程不带。
            usage_source: is_subagent_thread.then(|| "subagent".to_owned()),
            fallbacks,
            role,
            background_subagent: is_subagent_thread,
        },
    );
    Ok(StartedTurn { run_id, turn_id })
}

// 起跑的共享助手在 `crate::conversation`：房间（rooms）与私信（dm）也走同一条路径，
// 避免两套"落库 + 起跑"实现漂移。
use crate::conversation::{
    RunStart, home_workspace, load_history, persist_turn_start, record_thread_event, spawn_run,
};

/// 领走该线程排队的文件评论。路径与追问由存储层在**同一个动作**里一起返回
/// （见 `ArtifactStore::deliver_queued_comments`），这里只做渲染前的组装。
///
/// 存储层的错误在这里降级成空列表 + warn：评论是**附加上下文**，取不到不该让
/// 用户这一句话发不出去（与 `sync_session_system` 的"簿记失败不拦回合"同一条）。
async fn deliver_queued_comments(
    state: &AppState,
    thread_id: ThreadId,
    user_id: &str,
) -> Vec<crate::message_comments::InjectedComment> {
    match state
        .stores
        .artifact
        .deliver_queued_comments(
            thread_id,
            user_id,
            crate::message_comments::MAX_COMMENTS_PER_SEND,
        )
        .await
    {
        Ok(claimed) => claimed
            .into_iter()
            .map(|(comment, path, replies)| {
                crate::message_comments::InjectedComment::new(&comment, path, replies)
            })
            .collect(),
        Err(err) => {
            tracing::warn!(%thread_id, error = %err, "领取排队评论失败，本轮不带评论");
            Vec::new()
        }
    }
}

/// 领走本次 send **点名**的评论（"立即发送"，issue #239）。
///
/// 与 [`deliver_queued_comments`] 一样降级为空列表 + warn：存储取不到不该让用户
/// 这句话发不出去（评论是附加上下文）。API 层已经把 id 校验成 UUID、作者过滤在
/// 存储层做。
async fn deliver_named_comments(
    state: &AppState,
    user_id: &str,
    comment_ids: &[Uuid],
) -> Vec<crate::message_comments::InjectedComment> {
    match state
        .stores
        .artifact
        .deliver_comments(user_id, comment_ids)
        .await
    {
        Ok(claimed) => claimed
            .into_iter()
            .map(|(comment, path, replies)| {
                crate::message_comments::InjectedComment::new(&comment, path, replies)
            })
            .collect(),
        Err(err) => {
            tracing::warn!(error = %err, "领取点名评论失败，本轮不带评论");
            Vec::new()
        }
    }
}

/// 线程不存在 / 不属于当前用户 / 已软删：统一 404，对象 detail（批次 3.5）。
pub(crate) fn thread_not_found(thread_id: ThreadId) -> ApiError {
    ApiError::not_found_with(serde_json::json!({
        "code": "thread_not_found",
        "thread_id": thread_id.to_string(),
    }))
}

/// 目录错误 → 契约 §4 的 400 `model_unavailable`。
///
/// 例外是 [`CatalogError::ProviderUnavailable`]（批次 6d）：那是**身份与目录的
/// provider 冲突**，不是"模型不可用"，契约形状是 400 + 对象 detail
/// `{"code":"provider_unavailable","provider":…,"model":…}`——客户端据此知道
/// 该换模型还是该改 bot 的 provider。
pub(crate) fn model_unavailable(key: &str, err: &CatalogError) -> ApiError {
    let message = match err {
        CatalogError::UnknownModel(_) => format!("未知模型 {key}"),
        CatalogError::Locked { tier, plan } => {
            format!("模型 {key} 需要套餐 tier {tier}，当前套餐 tier {plan}")
        }
        CatalogError::ProviderMissing(provider) => {
            format!("模型 {key} 的 provider {provider} 未配置")
        }
        CatalogError::ProviderUnavailable { provider, .. } => {
            format!("bot 指定的 provider {provider} 下没有模型 {key}")
        }
        CatalogError::KeyMissing(env) => {
            format!("平台未配置模型 {key} 的密钥（环境变量 {env} 未设置）")
        }
        CatalogError::Invalid(reason) => format!("模型清单无效: {reason}"),
    };
    tracing::warn!(model = %key, reason = err.reason(), error = %err, "模型不可用");
    if let CatalogError::ProviderUnavailable { provider, model } = err {
        return ApiError::bad_request_with(serde_json::json!({
            "code": "provider_unavailable",
            "model": model,
            "provider": provider,
            "reason": err.reason(),
            "message": message,
        }));
    }
    ApiError::ModelUnavailable {
        model: key.to_owned(),
        reason: err.reason(),
        message,
    }
}

// --------------------------------------------- 用户 model_preference（#238）

/// 读一个模型偏好键：`model_preference` 优先，`other_preference` 兜底
/// （迁移前写入的旧形状，前端也按同一顺序读）。
fn model_preference_value<'a>(preferences: &'a Value, key: &str) -> Option<&'a Value> {
    preferences
        .get("model_preference")
        .and_then(|bag| bag.get(key))
        .or_else(|| {
            preferences
                .get("other_preference")
                .and_then(|bag| bag.get(key))
        })
}

/// 新线程的默认模型：用户的 `preferred_model`，但只有当前套餐允许、
/// provider 约束满足、密钥可解析时才采用。不可用时只 warn，回落到目录默认
/// ——保存一个暂时不可用的偏好不该让之后每条消息都 400。
fn preferred_model(
    catalog: &ModelCatalog,
    preferences: &Value,
    plan: u32,
    provider: Option<&str>,
) -> Option<String> {
    let key = model_preference_value(preferences, "preferred_model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())?;
    match catalog.resolve_for_provider(key, plan, provider) {
        Ok(_) => Some(key.to_owned()),
        Err(err) => {
            tracing::warn!(
                model = %key,
                reason = err.reason(),
                error = %err,
                "preferred_model 当前不可用，本回合回落到目录默认模型"
            );
            None
        }
    }
}

/// 把用户的 `fallback_models` 合并进 #187 的降级链。
///
/// 部署清单里的候选先跑（运维定义的主链），用户候选按保存顺序追加；重复和
/// 主模型自己跳过。每条候选都尽力而为：套餐不够 / 密钥缺失 / provider 约束
/// 不满足时只 warn，不让整条链起不来（与 `resolve_chain` 的语义一致）。
fn append_user_fallbacks(
    catalog: &ModelCatalog,
    chain: &mut crate::catalog::ResolvedChain,
    preferences: &Value,
    plan: u32,
    provider: Option<&str>,
) {
    let Some(candidates) =
        model_preference_value(preferences, "fallback_models").and_then(Value::as_array)
    else {
        return;
    };
    for key in candidates
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        if key == chain.primary.key || chain.fallbacks.iter().any(|fallback| fallback.key == key) {
            continue;
        }
        match catalog.resolve_for_provider(key, plan, provider) {
            Ok(resolved) => chain.fallbacks.push(resolved),
            Err(err) => tracing::warn!(
                model = %chain.primary.key,
                candidate = %key,
                reason = err.reason(),
                error = %err,
                "用户降级模型当前不可用，跳过"
            ),
        }
    }
}

/// 用户为该模型保存的 profile（`model_preference.profiles[model]`）。
fn model_profile<'a>(
    preferences: &'a Value,
    model: &str,
) -> Option<&'a serde_json::Map<String, Value>> {
    preferences
        .get("model_preference")?
        .get("profiles")?
        .get(model)?
        .as_object()
}

/// profile 字段优先，账户级同名字段兜底（与前端 `resolveTuningField` 一致）；
/// `null` 等同「没有覆盖」。
fn tuning_value<'a>(
    preferences: &'a Value,
    profile: Option<&'a serde_json::Map<String, Value>>,
    key: &str,
) -> Option<&'a Value> {
    profile
        .and_then(|profile| profile.get(key))
        .filter(|value| !value.is_null())
        .or_else(|| model_preference_value(preferences, key))
        .filter(|value| !value.is_null())
}

/// 线程缺省的推理档位 / 快速模式：`reasoning_effort` / `fast_mode` 是线程级
/// 设置（PATCH 已有），这里把 `model_preference` 作为**线程没有显式值时的
/// 默认**。补齐后写回线程设置，之后的回合以线程设置为准；PATCH 写入的显式值
/// 不会被覆盖，PATCH `null` 清除后下一回合重新按偏好补齐。
///
/// 模型没有声明任何推理档位时（`reasoning_efforts` 为空）该 provider 不支持
/// 这一档，忽略并 WARN。profile 里其它采样参数（temperature/top_p 等）当前
/// 没有 provider 映射，同样忽略并 WARN，不写进任何下游请求。
fn model_preference_tuning(
    preferences: &Value,
    selected: &str,
    offered_efforts: &[String],
) -> (Option<String>, Option<bool>) {
    let profile = model_profile(preferences, selected);
    if let Some(profile) = profile {
        for key in [
            "temperature",
            "top_p",
            "top_k",
            "max_tokens",
            "max_output_tokens",
        ] {
            if profile.get(key).is_some_and(|value| !value.is_null()) {
                tracing::warn!(
                    model = %selected,
                    key,
                    "model_preference profile 参数没有 provider 映射，已忽略"
                );
            }
        }
    }
    let effort = tuning_value(preferences, profile, "reasoning_effort")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|effort| !effort.is_empty())
        .and_then(|effort| {
            if offered_efforts.iter().any(|offered| offered == effort) {
                Some(effort.to_owned())
            } else {
                tracing::warn!(
                    model = %selected,
                    effort,
                    "模型不提供该 reasoning_effort，忽略该值"
                );
                None
            }
        });
    let fast_mode = tuning_value(preferences, profile, "fast_mode").and_then(Value::as_bool);
    (effort, fast_mode)
}

// ------------------------------------------------- 身份接线（批次 6d）

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use axum::Json;
    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse};
    use roostbot_core::{BotId, Env, Settings, WorkspaceId};
    use roostbot_protocol::Thread;
    use roostbot_protocol::item::ThreadSettings;
    use roostbot_store::{ApprovalMode, BotStatus, NewBot, ROLE_ANALYST, StoreError};
    use uuid::Uuid;

    use super::*;
    use crate::catalog::{FixedModelFactory, ModelCatalog, ModelFactory, ProviderModelFactory};
    use crate::demo_model::EchoModel;
    use crate::routes::thread_lifecycle::{PatchThreadBody, patch_thread};

    const CATALOG: &str = r#"
    {
      "default": "echo",
      "providers": {
        "local": {"base_url": "", "api_key_env": "UNUSED"},
        "cloud": {"base_url": "https://example.invalid/v1", "api_key_env": "UNUSED_TOO"}
      },
      "models": [
        {"key":"echo","display_name":"Echo","provider":"local","model_id":"echo",
         "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]},
        {"key":"echo2","display_name":"Echo 2","provider":"local","model_id":"echo",
         "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]},
        {"key":"reasoner","display_name":"Reasoner","provider":"local","model_id":"echo",
         "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":["low","high"]},
        {"key":"cloudy","display_name":"Cloudy","provider":"cloud","model_id":"cloudy",
         "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
      ]
    }
    "#;

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-turn-{}", Uuid::now_v7())),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn state(model: Arc<dyn Model>) -> AppState {
        AppState::builder(settings(), None)
            .with_catalog(Arc::new(
                ModelCatalog::from_json(CATALOG).expect("测试目录合法"),
            ))
            .with_model_factory(Arc::new(FixedModelFactory::new(model)))
            .build()
    }

    /// 8) provider 冲突的错误形状：400 + 对象 detail（带 provider）。
    #[test]
    fn provider_conflict_is_400_provider_unavailable() {
        let err = model_unavailable(
            "echo",
            &CatalogError::ProviderUnavailable {
                model: "echo".to_owned(),
                provider: "cloud".to_owned(),
            },
        );
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        let detail = err.detail_json();
        assert_eq!(detail["code"], "provider_unavailable");
        assert_eq!(detail["provider"], "cloud");
        assert_eq!(detail["model"], "echo");
        // 其它目录错误仍然是 `model_unavailable`（形状不回退）。
        let other = model_unavailable("nope", &CatalogError::UnknownModel("nope".to_owned()));
        assert_eq!(other.detail_json()["code"], "model_unavailable");
    }

    /// 9) provider 一致时行为不变：用真实工厂跑 `resolve_for_provider` 的等价路径。
    #[test]
    fn provider_match_keeps_the_resolved_provider() {
        let catalog = ModelCatalog::from_json(CATALOG).expect("目录合法");
        let resolved = catalog
            .resolve_for_provider("echo", 0, Some("local"))
            .expect("一致应可解析");
        assert_eq!(resolved.provider, "local");
        // 真实工厂能构造它（local = 进程内 echo，不需要密钥）。
        assert!(ProviderModelFactory.build(&resolved).is_ok());
    }

    fn new_bot(user_id: &str) -> NewBot {
        NewBot {
            id: Uuid::now_v7(),
            user_id: user_id.to_owned(),
            workspace_id: None,
            name: "分析师".to_owned(),
            role: ROLE_ANALYST.to_owned(),
            runtime: "harness".to_owned(),
            persona: String::new(),
            avatar: serde_json::json!({}),
            provider: None,
            model: None,
            skills: Vec::new(),
            tools_allow: Vec::new(),
            tools_deny: Vec::new(),
            approval: ApprovalMode::Ask,
            memory_scopes: Vec::new(),
            status: BotStatus::Active,
            primary_thread_id: None,
            created_by: user_id.to_owned(),
        }
    }

    /// 10a) 主会话第一次写入、第二次不覆盖（API 回合路径）。
    ///
    /// issue #61 起普通新建对话不再自动绑 Bot；这里走**显式身份**路径：
    /// 线程行先带上 `bot_id`，回合才会记录 bot 的主会话。
    #[tokio::test]
    async fn first_turn_records_the_primary_thread_once() {
        let state = state(Arc::new(EchoModel));
        let user = "user-a";
        let bot = state
            .stores
            .bots
            .create_bot(new_bot(user))
            .await
            .expect("建 bot");
        let home = state
            .stores
            .workspace
            .ensure_home(crate::conversation::home_workspace(&state, user))
            .await
            .unwrap();
        let thread_a = ThreadId::now();
        state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_a,
                    workspace_id: home.id,
                    title: None,
                    parent_thread_id: None,
                    bot_id: Some(BotId::from_uuid(bot.id)),
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                user,
            )
            .await
            .unwrap();
        start_turn(
            &state,
            StartTurn::user(thread_a, user.to_owned(), "你好".to_owned()),
        )
        .await
        .expect("第一回合应被接受");

        let bot = state
            .stores
            .bots
            .get_bot(bot.id)
            .await
            .unwrap()
            .expect("bot 应存在");
        assert_eq!(bot.primary_thread_id, Some(thread_a.as_uuid()));

        // 第二个线程复用同一个 bot：主会话保持第一条，不被覆盖。
        let thread_b = ThreadId::now();
        state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_b,
                    workspace_id: home.id,
                    title: None,
                    parent_thread_id: None,
                    bot_id: Some(BotId::from_uuid(bot.id)),
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                user,
            )
            .await
            .unwrap();
        start_turn(
            &state,
            StartTurn::user(thread_b, user.to_owned(), "再来".to_owned()),
        )
        .await
        .expect("第二回合应被接受");
        let bot = state
            .stores
            .bots
            .get_bot(bot.id)
            .await
            .unwrap()
            .expect("bot 应存在");
        assert_eq!(
            bot.primary_thread_id,
            Some(thread_a.as_uuid()),
            "主会话只写一次"
        );
    }

    /// 10b) 删除线程时把主会话置空（软删不会触发外键 set null）。
    #[tokio::test]
    async fn deleting_a_thread_clears_the_primary_thread() {
        let state = state(Arc::new(EchoModel));
        let user = "user-a";
        let bot = state
            .stores
            .bots
            .create_bot(new_bot(user))
            .await
            .expect("建 bot");

        let thread_id = ThreadId::now();
        state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: WorkspaceId::now(),
                    title: None,
                    parent_thread_id: None,
                    bot_id: Some(BotId::from_uuid(bot.id)),
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                user,
            )
            .await
            .expect("建线程");
        assert!(
            state
                .stores
                .bots
                .set_primary_thread(bot.id, thread_id)
                .await
                .expect("写主会话")
        );

        let response = crate::routes::thread_lifecycle::delete_thread(
            State(state.clone()),
            crate::auth::Principal::new(user),
            Path(thread_id.to_string()),
        )
        .await
        .expect("删除线程");
        assert_eq!(response, StatusCode::NO_CONTENT);

        let bot = state
            .stores
            .bots
            .get_bot(bot.id)
            .await
            .unwrap()
            .expect("bot 应存在");
        assert!(
            bot.primary_thread_id.is_none(),
            "线程删了，主会话不能指向它"
        );
        // 线程确实被软删了（不是硬删）。
        assert!(matches!(
            state.stores.thread.load(thread_id).await,
            Err(StoreError::NotFound(_))
        ));
    }

    /// 子代理线程不写主会话：它继承父线程的身份，但只是回合内部实现。
    #[tokio::test]
    async fn subagent_threads_do_not_become_the_primary_thread() {
        let state = state(Arc::new(EchoModel));
        let user = "user-a";
        let bot = state
            .stores
            .bots
            .create_bot(new_bot(user))
            .await
            .expect("建 bot");

        let parent = ThreadId::now();
        let child = ThreadId::now();
        for (id, parent_thread_id) in [(parent, None), (child, Some(parent))] {
            state
                .stores
                .thread
                .create(
                    Thread {
                        id,
                        workspace_id: WorkspaceId::now(),
                        title: None,
                        parent_thread_id,
                        bot_id: Some(BotId::from_uuid(bot.id)),
                        settings: ThreadSettings::default(),
                        updated_at: String::new(),
                    },
                    user,
                )
                .await
                .expect("建线程");
        }

        start_turn(
            &state,
            StartTurn::user(child, user.to_owned(), "派活".to_owned()),
        )
        .await
        .expect("子线程回合应被接受");

        let bot = state.stores.bots.get_bot(bot.id).await.unwrap().unwrap();
        assert!(bot.primary_thread_id.is_none(), "子代理线程不该成为主会话");
    }

    /// 端到端：图片随回合进 `ModelRequest`，provider 拿到的 content 是
    /// parts 形状且带 data URL；item 里只有引用（没有 base64）。
    #[tokio::test]
    async fn image_reaches_the_model_request_as_a_data_url() {
        #[derive(Debug, Default)]
        struct RecordingModel {
            requests: Mutex<Vec<ModelRequest>>,
        }

        #[async_trait]
        impl Model for RecordingModel {
            async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
                self.requests
                    .lock()
                    .expect("锁未被毒化")
                    .push(request.clone());
                Ok(ModelResponse {
                    text: Some("看到了".to_owned()),
                    ..ModelResponse::default()
                })
            }
        }

        let model = Arc::new(RecordingModel::default());
        let state = AppState::builder(settings(), None)
            .with_catalog(Arc::new(
                ModelCatalog::from_json(CATALOG).expect("测试目录合法"),
            ))
            .with_model_factory(Arc::new(FixedModelFactory::new(model.clone())))
            .build();
        let thread_id = ThreadId::now();
        // 最小 PNG（签名 + IHDR + 宽高）：入口只做结构校验。
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());

        start_turn(
            &state,
            StartTurn::user(thread_id, "user-a".to_owned(), "看这张图").with_images(vec![
                crate::images::NewImage {
                    media_type: "image/png",
                    bytes: png,
                    description: "GOOGL 1D 图表".to_owned(),
                    width: Some(640),
                    height: Some(480),
                },
            ]),
        )
        .await
        .expect("带图片的回合应被接受");

        for _ in 0..600 {
            if !model.requests.lock().expect("锁未被毒化").is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let requests = model.requests.lock().expect("锁未被毒化").clone();
        let request = requests.first().expect("3s 内应有模型调用");
        let user_message = request
            .messages
            .iter()
            .rev()
            .find(|message| message.role == roostbot_agent::Role::User)
            .expect("有 user 消息");
        let parts = user_message.wire_content();
        let parts = parts.as_array().expect("有图时 content 必须是 parts");
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[0]["text"], "看这张图");
        assert_eq!(parts[1]["type"], "image_url");
        assert!(
            parts[1]["image_url"]["url"]
                .as_str()
                .is_some_and(|url| url.starts_with("data:image/png;base64,")),
            "provider 必须收到 data URL: {}",
            parts[1]
        );

        // item 里是引用（路径 + 尺寸），没有 base64。
        let stored = state.stores.thread.load(thread_id).await.expect("线程");
        let item = stored
            .items
            .iter()
            .find(|item| matches!(item.kind, ItemKind::UserMessage { .. }))
            .expect("有 user item");
        let ItemKind::UserMessage { images, .. } = &item.kind else {
            unreachable!()
        };
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].media_type, "image/png");
        assert_eq!(images[0].width, Some(640));
        assert!(images[0].path.starts_with(".agents/uploads/"));
        assert!(
            !serde_json::to_string(item).unwrap().contains("base64"),
            "item 不能带 base64"
        );
    }

    /// 与 bot 的 provider 不一致时，回合在**写任何东西之前**就被拒（400）。
    ///
    /// 目录/身份校验都在建线程、盖章、写主会话之前，被拒的发送不留痕迹。
    #[tokio::test]
    async fn provider_conflict_rejects_the_turn_before_writing_anything() {
        let state = state(Arc::new(EchoModel));
        let user = "user-a";
        // 一个 provider 与默认模型（local）不一致的 bot。
        let mut bot = new_bot(user);
        bot.provider = Some("cloud".to_owned());
        let bot = state.stores.bots.create_bot(bot).await.expect("建 bot");

        // 线程已经绑在这个 bot 上（resolver 分支 1），所以这一回合的身份确定是它。
        let thread_id = ThreadId::now();
        state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: WorkspaceId::now(),
                    title: None,
                    parent_thread_id: None,
                    bot_id: Some(BotId::from_uuid(bot.id)),
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                user,
            )
            .await
            .expect("建线程");

        let err = start_turn(&state, StartTurn::user(thread_id, user.to_owned(), "你好"))
            .await
            .expect_err("provider 冲突必须拒绝");
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        assert_eq!(err.detail_json()["code"], "provider_unavailable");
        assert_eq!(err.detail_json()["provider"], "cloud");

        // 没有回合落库，也没有主会话写入。
        let stored = state.stores.thread.load(thread_id).await.expect("线程还在");
        assert!(stored.turns.is_empty(), "被拒的回合不该落 turn");
        let bot = state.stores.bots.get_bot(bot.id).await.unwrap().unwrap();
        assert!(bot.primary_thread_id.is_none());
    }

    // ---------------------------------------------------- issue #30：发送时切换模型

    #[derive(Debug, Default)]
    struct RecordingFactory {
        seen: Mutex<Vec<String>>,
    }

    impl RecordingFactory {
        fn seen(&self) -> Vec<String> {
            self.seen.lock().expect("锁未被毒化").clone()
        }
    }

    impl ModelFactory for RecordingFactory {
        fn build(
            &self,
            resolved: &crate::catalog::ResolvedModel,
        ) -> Result<Arc<dyn Model>, ModelError> {
            self.seen
                .lock()
                .expect("锁未被毒化")
                .push(resolved.key.clone());
            Ok(Arc::new(EchoModel))
        }
    }

    fn state_with_recording() -> (AppState, Arc<RecordingFactory>) {
        let factory = Arc::new(RecordingFactory::default());
        let state = AppState::builder(settings(), None)
            .with_catalog(Arc::new(
                ModelCatalog::from_json(CATALOG).expect("测试目录合法"),
            ))
            .with_model_factory(factory.clone())
            .build();
        (state, factory)
    }

    async fn seed_thread_with_model(
        state: &AppState,
        user: &str,
        model: Option<&str>,
        bot_id: Option<BotId>,
    ) -> ThreadId {
        let thread_id = ThreadId::now();
        state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: WorkspaceId::default(),
                    title: None,
                    parent_thread_id: None,
                    bot_id,
                    settings: ThreadSettings {
                        model: model.map(str::to_owned),
                        ..ThreadSettings::default()
                    },
                    updated_at: String::new(),
                },
                user,
            )
            .await
            .expect("建线程");
        thread_id
    }

    /// 第二次发送带不同 model：以请求为准，写回线程设置，并且这一轮真的用它。
    #[tokio::test]
    async fn requested_model_switches_the_thread_and_runs_on_it() {
        let (state, factory) = state_with_recording();
        let user = "user-a";
        let thread_id = seed_thread_with_model(&state, user, Some("echo"), None).await;

        start_turn(
            &state,
            StartTurn::user(thread_id, user.to_owned(), "换模型")
                .with_model(Some("echo2".to_owned())),
        )
        .await
        .expect("切换模型应被接受");

        assert_eq!(factory.seen(), vec!["echo2".to_owned()], "这一轮用新模型");
        let stored = state.stores.thread.load(thread_id).await.unwrap();
        assert_eq!(
            stored.thread.unwrap().settings.model.as_deref(),
            Some("echo2"),
            "新模型写回线程设置"
        );
    }

    /// 重复发送相同模型：行为不变（不额外掉模型、不报错）。
    #[tokio::test]
    async fn resending_the_same_model_keeps_the_thread_setting() {
        let (state, factory) = state_with_recording();
        let user = "user-a";
        let thread_id = seed_thread_with_model(&state, user, Some("echo"), None).await;

        start_turn(
            &state,
            StartTurn::user(thread_id, user.to_owned(), "再说一次")
                .with_model(Some("echo".to_owned())),
        )
        .await
        .expect("相同模型应被接受");

        assert_eq!(factory.seen(), vec!["echo".to_owned()]);
        let stored = state.stores.thread.load(thread_id).await.unwrap();
        assert_eq!(
            stored.thread.unwrap().settings.model.as_deref(),
            Some("echo")
        );
    }

    /// 请求里的模型不可解析：400 `model_unavailable`，且线程设置保持原模型。
    #[tokio::test]
    async fn unknown_requested_model_is_400_and_keeps_the_thread_setting() {
        let (state, factory) = state_with_recording();
        let user = "user-a";
        let thread_id = seed_thread_with_model(&state, user, Some("echo"), None).await;

        let err = start_turn(
            &state,
            StartTurn::user(thread_id, user.to_owned(), "换到不存在的模型")
                .with_model(Some("missing".to_owned())),
        )
        .await
        .expect_err("未知模型必须拒绝");
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        assert_eq!(err.detail_json()["code"], "model_unavailable");
        assert!(factory.seen().is_empty(), "校验失败前不构造模型");

        let stored = state.stores.thread.load(thread_id).await.unwrap();
        assert_eq!(
            stored.thread.unwrap().settings.model.as_deref(),
            Some("echo")
        );
        assert!(stored.turns.is_empty(), "被拒的发送不落回合");
    }

    /// bot 身份带模型时，请求里的 model 不覆盖它，也不写进线程设置。
    #[tokio::test]
    async fn bot_identity_model_still_wins_over_the_requested_model() {
        let (state, factory) = state_with_recording();
        let user = "user-a";
        let mut bot = new_bot(user);
        bot.model = Some("echo".to_owned());
        let bot = state.stores.bots.create_bot(bot).await.expect("建 bot");
        let thread_id =
            seed_thread_with_model(&state, user, None, Some(BotId::from_uuid(bot.id))).await;

        start_turn(
            &state,
            StartTurn::user(thread_id, user.to_owned(), "以 bot 的身份跑")
                .with_model(Some("echo2".to_owned())),
        )
        .await
        .expect("bot 线程应被接受");

        assert_eq!(factory.seen(), vec!["echo".to_owned()], "身份模型优先");
        let stored = state.stores.thread.load(thread_id).await.unwrap();
        assert_eq!(
            stored.thread.unwrap().settings.model,
            None,
            "bot 的模型不属于线程设置"
        );
    }

    // ------------------------------------------ issue #238：model_preference

    async fn seed_preferences(state: &AppState, user: &str, patch: Value) {
        state.stores.user.get_or_create(user).await.expect("建用户");
        state
            .stores
            .user
            .merge_preferences(user, &patch)
            .await
            .expect("存偏好");
    }

    /// 保存 preferred_model 后，新线程没有显式 model 就用它，并写回线程设置。
    #[tokio::test]
    async fn preferred_model_runs_a_new_thread_and_is_persisted() {
        let (state, factory) = state_with_recording();
        let user = "user-a";
        seed_preferences(
            &state,
            user,
            serde_json::json!({"model_preference": {"preferred_model": "echo2"}}),
        )
        .await;

        let thread_id = ThreadId::now();
        start_turn(&state, StartTurn::user(thread_id, user.to_owned(), "你好"))
            .await
            .expect("应接受新建线程的回合");

        assert_eq!(factory.seen(), vec!["echo2".to_owned()], "新线程用偏好模型");
        let stored = state.stores.thread.load(thread_id).await.unwrap();
        assert_eq!(
            stored.thread.unwrap().settings.model.as_deref(),
            Some("echo2"),
            "偏好模型写回线程设置，后续回合不再依赖偏好"
        );
    }

    /// preferred_model 不可解析（拼错 / 套餐不够 / 密钥缺失）时回落目录默认，
    /// 不把保存过的偏好变成每回合 400。
    #[tokio::test]
    async fn unavailable_preferred_model_falls_back_to_the_catalog_default() {
        let (state, factory) = state_with_recording();
        let user = "user-a";
        seed_preferences(
            &state,
            user,
            serde_json::json!({"model_preference": {"preferred_model": "missing"}}),
        )
        .await;

        let thread_id = ThreadId::now();
        start_turn(&state, StartTurn::user(thread_id, user.to_owned(), "你好"))
            .await
            .expect("偏好不可用不该拒绝回合");

        assert_eq!(factory.seen(), vec!["echo".to_owned()], "回落目录默认");
        let stored = state.stores.thread.load(thread_id).await.unwrap();
        assert_eq!(
            stored.thread.unwrap().settings.model.as_deref(),
            Some("echo")
        );
    }

    /// fallback_models 与 #187 的清单候选合并后一起进引擎。
    #[tokio::test]
    async fn user_fallback_models_extend_the_engine_chain() {
        let (state, factory) = state_with_recording();
        let user = "user-a";
        seed_preferences(
            &state,
            user,
            serde_json::json!({"model_preference": {"fallback_models": ["echo2"]}}),
        )
        .await;

        let thread_id = ThreadId::now();
        start_turn(&state, StartTurn::user(thread_id, user.to_owned(), "你好"))
            .await
            .expect("应接受回合");

        assert_eq!(
            factory.seen(),
            vec!["echo".to_owned(), "echo2".to_owned()],
            "主模型先构造，用户候选随后接入降级链"
        );
    }

    /// per-model profile 的 reasoning_effort / fast_mode 作为新线程初始值。
    #[tokio::test]
    async fn model_profile_seeds_new_thread_tuning() {
        let (state, factory) = state_with_recording();
        let user = "user-a";
        seed_preferences(
            &state,
            user,
            serde_json::json!({
                "model_preference": {
                    "profiles": {
                        "reasoner": {"reasoning_effort": "high", "fast_mode": true}
                    }
                }
            }),
        )
        .await;

        let thread_id = ThreadId::now();
        start_turn(
            &state,
            StartTurn::user(thread_id, user.to_owned(), "你好")
                .with_model(Some("reasoner".to_owned())),
        )
        .await
        .expect("应接受回合");

        assert_eq!(factory.seen(), vec!["reasoner".to_owned()]);
        let stored = state.stores.thread.load(thread_id).await.unwrap();
        let settings = stored.thread.unwrap().settings;
        assert_eq!(settings.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(settings.fast_mode, Some(true));
    }

    /// 常规路径先 `POST /threads` 建线程（只写 model），再发首条消息：进入
    /// `start_turn_with_source` 时 `stored_thread` 已是 `Some`。线程没有显式
    /// 调优时，首条消息仍应补上 per-model profile 的值（PR #278 major finding）。
    #[tokio::test]
    async fn precreated_thread_first_message_seeds_model_profile_tuning() {
        let (state, factory) = state_with_recording();
        let user = "user-a";
        seed_preferences(
            &state,
            user,
            serde_json::json!({
                "model_preference": {
                    "profiles": {
                        "reasoner": {"reasoning_effort": "high", "fast_mode": true}
                    }
                }
            }),
        )
        .await;
        // 与 `POST /api/v1/threads` 等价：线程已存在，settings 里只有 model。
        let thread_id = seed_thread_with_model(&state, user, Some("reasoner"), None).await;

        start_turn(&state, StartTurn::user(thread_id, user.to_owned(), "你好"))
            .await
            .expect("应接受回合");

        assert_eq!(factory.seen(), vec!["reasoner".to_owned()]);
        let stored = state.stores.thread.load(thread_id).await.unwrap();
        let settings = stored.thread.unwrap().settings;
        assert_eq!(settings.model.as_deref(), Some("reasoner"));
        assert_eq!(settings.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(settings.fast_mode, Some(true));
    }

    async fn patch_thread_tuning(
        state: &AppState,
        user: &str,
        thread_id: ThreadId,
        reasoning_effort: Option<Option<&str>>,
        fast_mode: Option<Option<bool>>,
    ) -> Value {
        let Json(view) = patch_thread(
            State(state.clone()),
            Principal::new(user.to_owned()),
            Path(thread_id.to_string()),
            Json(PatchThreadBody {
                reasoning_effort: reasoning_effort.map(|value| value.map(str::to_owned)),
                fast_mode,
                ..PatchThreadBody::default()
            }),
        )
        .await
        .expect("PATCH 应成功");
        view
    }

    /// PATCH 写入的显式调优值优先于 model profile，即使线程是预创建的、首条
    /// 消息还没发。
    #[tokio::test]
    async fn patched_explicit_tuning_wins_on_precreated_thread() {
        let (state, _factory) = state_with_recording();
        let user = "user-a";
        seed_preferences(
            &state,
            user,
            serde_json::json!({
                "model_preference": {
                    "profiles": {
                        "reasoner": {"reasoning_effort": "high", "fast_mode": true}
                    }
                }
            }),
        )
        .await;
        let thread_id = seed_thread_with_model(&state, user, Some("reasoner"), None).await;
        let view = patch_thread_tuning(
            &state,
            user,
            thread_id,
            Some(Some("low")),
            Some(Some(false)),
        )
        .await;
        assert_eq!(view["reasoning_effort"], "low");
        assert_eq!(view["fast_mode"], false);

        start_turn(&state, StartTurn::user(thread_id, user.to_owned(), "你好"))
            .await
            .expect("应接受回合");

        let stored = state.stores.thread.load(thread_id).await.unwrap();
        let settings = stored.thread.unwrap().settings;
        assert_eq!(settings.reasoning_effort.as_deref(), Some("low"));
        assert_eq!(settings.fast_mode, Some(false));
    }

    /// PATCH `null` = 删掉线程级显式值（「回到默认」）：下一次回合重新按
    /// `model_preference` 补齐，与 `None` = 没有线程级显式设置的语义一致。
    #[tokio::test]
    async fn patched_null_tuning_returns_to_model_preference() {
        let (state, _factory) = state_with_recording();
        let user = "user-a";
        seed_preferences(
            &state,
            user,
            serde_json::json!({
                "model_preference": {
                    "profiles": {
                        "reasoner": {"reasoning_effort": "high", "fast_mode": true}
                    }
                }
            }),
        )
        .await;
        let thread_id = seed_thread_with_model(&state, user, Some("reasoner"), None).await;
        let view = patch_thread_tuning(&state, user, thread_id, Some(None), Some(None)).await;
        assert_eq!(view["reasoning_effort"], Value::Null);
        assert_eq!(view["fast_mode"], Value::Null);

        start_turn(&state, StartTurn::user(thread_id, user.to_owned(), "你好"))
            .await
            .expect("应接受回合");

        let stored = state.stores.thread.load(thread_id).await.unwrap();
        let settings = stored.thread.unwrap().settings;
        assert_eq!(settings.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(settings.fast_mode, Some(true));
    }

    /// 线程级 PATCH 写入的值优先于 model profile：已有线程不会再被 profile 改写。
    #[tokio::test]
    async fn thread_level_tuning_wins_over_the_model_profile() {
        let (state, _factory) = state_with_recording();
        let user = "user-a";
        seed_preferences(
            &state,
            user,
            serde_json::json!({
                "model_preference": {
                    "profiles": {
                        "reasoner": {"reasoning_effort": "high", "fast_mode": true}
                    }
                }
            }),
        )
        .await;
        let thread_id = ThreadId::now();
        state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: WorkspaceId::default(),
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings {
                        model: Some("reasoner".to_owned()),
                        reasoning_effort: Some("low".to_owned()),
                        fast_mode: Some(false),
                        ..ThreadSettings::default()
                    },
                    updated_at: String::new(),
                },
                user,
            )
            .await
            .expect("建线程");

        start_turn(&state, StartTurn::user(thread_id, user.to_owned(), "你好"))
            .await
            .expect("应接受回合");

        let stored = state.stores.thread.load(thread_id).await.unwrap();
        let settings = stored.thread.unwrap().settings;
        assert_eq!(settings.reasoning_effort.as_deref(), Some("low"));
        assert_eq!(settings.fast_mode, Some(false));
    }
}
