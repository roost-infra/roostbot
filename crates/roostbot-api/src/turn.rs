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
//! ## 模型优先级（与 dsalpha 对齐）
//!
//! `bot.model` > **线程设置** > 请求里的 `model` > 目录默认。
//!
//! - bot 带模型时：它**就是**这一轮的模型。线程设置与请求里的 model 都被盖过
//!   （记一条 debug 日志），因为"以谁的身份跑"本来就包含模型；
//! - bot 不带模型时：与批次 6 之前完全一样——首轮把请求（或默认）写进线程设置；
//! - **线程级 model 仍然不可改**（[`ApiError::ModelImmutable`]）：换模型 = 新线程，
//!   上下文语义不同。bot 的 model 不属于这条约束：`PATCH /bots/{id}` 改了它，
//!   **下一回合就生效**，因为身份不写回线程设置（见 [`crate::bot_resolver::choose_model`]）。
//!
//! 边界：本函数只负责**接受**回合（202 / job 成功），引擎在后台跑；
//! 调用方拿到的 `run_id` 可以用来查状态或订阅 SSE。

use std::sync::Arc;

use roostbot_agent::model::Model;
use roostbot_core::{BotId, RunId, ThreadId, TurnId};
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus, ThreadSettings};
use roostbot_protocol::{Thread, Turn, TurnStatus};
use roostbot_store::ThreadEventKind;

use crate::auth::{Principal, plan_tier};
use crate::bot_resolver;
use crate::catalog::CatalogError;
use crate::error::ApiError;
use crate::state::AppState;

/// 起回合的输入。`model` 只在**首次**发消息时生效；线程选定后不可更改。
///
/// 例外：这一轮命中的 bot **带了模型**（批次 6b）时，请求里的 `model` 会被身份盖过
/// （见模块文档的模型优先级）。
#[derive(Debug, Clone)]
pub struct StartTurn {
    pub thread_id: ThreadId,
    pub user_id: String,
    pub prompt: String,
    pub model: Option<String>,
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
    let StartTurn {
        thread_id,
        user_id,
        prompt,
        model,
    } = request;
    let run_id = RunId::now();
    let requested = model.and_then(|model| {
        let model = model.trim();
        (!model.is_empty()).then(|| model.to_owned())
    });

    // 先读线程设置：线程可能还不存在（首次发消息），NotFound 视为新建。
    // 模型校验失败（400）不该建线程，所以 create 放到校验之后。
    let stored_thread = match state.stores.thread.load(thread_id).await {
        Ok(stored) => stored.thread,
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

    // 线程级模型一旦选定就不可改：换模型 = 新线程（上下文语义不同）。
    // bot 的 model 不在这一层：它是身份参数，见模块文档的优先级表。
    if let (Some(current), Some(requested)) = (&current, &requested)
        && current != requested
    {
        return Err(ApiError::ModelImmutable {
            thread_id,
            current: current.clone(),
            requested: requested.clone(),
        });
    }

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

    // 这一轮以谁的身份跑（批次 6b）。`paused` 的 bot 在这里就 409，
    // 且发生在盖章 / 建线程之前：被拒的发送不留任何写入。
    let bot = bot_resolver::resolve_turn_bot(state, &user_id, thread_id, Some(&workspace)).await?;

    // 模型优先级：bot.model > 线程设置 > 请求 > 目录默认（见模块文档）。
    let choice = bot_resolver::choose_model(
        bot.as_ref(),
        current.as_deref(),
        requested.as_deref(),
        state.catalog.default_key(),
    );
    let selected = choice.selected.clone();
    let principal = Principal {
        user_id: user_id.clone(),
    };
    let plan = plan_tier(state.stores.user.as_ref(), &principal).await;
    let resolved = state
        .catalog
        .resolve_for(&selected, plan)
        .map_err(|err| model_unavailable(&selected, &err))?;
    let model: Arc<dyn Model> = state.model_factory.build(&resolved).map_err(|err| {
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
                },
                updated_at: String::new(),
            },
            &user_id,
        )
        .await?;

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

    match state.stores.thread.begin_run(thread_id, run_id).await {
        Ok(()) => {}
        Err(roostbot_store::StoreError::Conflict(_)) => {
            return Err(ApiError::TurnInProgress { thread_id });
        }
        Err(err) => return Err(err.into()),
    }
    // 赢下并发准入后才落模型：输掉 409 的请求不该改线程的设置。
    // 只有"线程自己的模型"才落库：bot 带的模型属于身份，见上面的 thread_model。
    if thread_model.is_some() && current.as_deref() != Some(selected.as_str()) {
        state
            .stores
            .thread
            .set_settings(
                thread_id,
                ThreadSettings {
                    model: thread_model.clone(),
                },
            )
            .await?;
    }

    state.admission.try_acquire_turn(run_id).map_err(|err| {
        // admission 失败：把刚抢到的 run 放掉，否则这个线程会被永久锁住。
        ApiError::from(err)
    })?;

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
    let turn_id = TurnId::now();
    let turn = Turn {
        id: turn_id,
        thread_id,
        run_id,
        index: turn_index,
        status: TurnStatus::Running,
    };
    let user_item = Item {
        seq: None,
        id: ItemId::now(),
        turn_id,
        status: ItemStatus::Completed,
        kind: ItemKind::UserMessage {
            text: prompt.clone(),
        },
    };
    if let Err(err) = persist_turn_start(state, thread_id, run_id, turn, user_item).await {
        // 存储失败时不接受这个回合：没落库的历史不可重放。
        state.admission.release_turn(run_id);
        return Err(err);
    }

    spawn_run(
        state,
        RunStart {
            thread_id,
            run_id,
            turn_id,
            history,
            prompt,
            model,
            // 起跑时解析出来的窗口就是这一轮压缩预算的依据（与模型同一份解析结果）。
            context_window: resolved.context_window,
            bot,
        },
    );
    Ok(StartedTurn { run_id, turn_id })
}

// 起跑的共享助手在 `crate::conversation`：房间（rooms）与私信（dm）也走同一条路径，
// 避免两套"落库 + 起跑"实现漂移。
use crate::conversation::{
    RunStart, home_workspace, load_history, persist_turn_start, record_thread_event, spawn_run,
};

/// 线程不存在 / 不属于当前用户 / 已软删：统一 404，对象 detail（批次 3.5）。
pub(crate) fn thread_not_found(thread_id: ThreadId) -> ApiError {
    ApiError::not_found_with(serde_json::json!({
        "code": "thread_not_found",
        "thread_id": thread_id.to_string(),
    }))
}

/// 目录错误 → 契约 §4 的 400 `model_unavailable`。
pub(crate) fn model_unavailable(key: &str, err: &CatalogError) -> ApiError {
    let message = match err {
        CatalogError::UnknownModel(_) => format!("未知模型 {key}"),
        CatalogError::Locked { tier, plan } => {
            format!("模型 {key} 需要套餐 tier {tier}，当前套餐 tier {plan}")
        }
        CatalogError::ProviderMissing(provider) => {
            format!("模型 {key} 的 provider {provider} 未配置")
        }
        CatalogError::KeyMissing(env) => {
            format!("平台未配置模型 {key} 的密钥（环境变量 {env} 未设置）")
        }
        CatalogError::Invalid(reason) => format!("模型清单无效: {reason}"),
    };
    tracing::warn!(model = %key, reason = err.reason(), error = %err, "模型不可用");
    ApiError::ModelUnavailable {
        model: key.to_owned(),
        reason: err.reason(),
        message,
    }
}
