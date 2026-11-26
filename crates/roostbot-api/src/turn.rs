//! 起一个回合：**HTTP 与 worker 共用**的唯一入口。
//!
//! `POST /threads/{id}/messages` 与自动化的 `automation_fire` 都走
//! [`start_turn`]：模型校验、工作区归属、并发准入、历史投影、落库与后台引擎
//! 只有一套实现。否则两处各写一份，迟早出现"接口能发、定时任务不能发"的漂移。
//!
//! 边界：本函数只负责**接受**回合（202 / job 成功），引擎在后台跑；
//! 调用方拿到的 `run_id` 可以用来查状态或订阅 SSE。

use std::sync::Arc;

use roostbot_agent::model::Model;
use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus, ThreadSettings};
use roostbot_protocol::{Thread, Turn, TurnStatus};

use crate::auth::{Principal, plan_tier};
use crate::catalog::CatalogError;
use crate::error::ApiError;
use crate::state::AppState;

/// 起回合的输入。`model` 只在**首次**发消息时生效；线程选定后不可更改。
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
        Err(roostbot_store::StoreError::NotFound(_)) => None,
        Err(err) => return Err(err.into()),
    };
    let current = stored_thread
        .as_ref()
        .and_then(|thread| thread.settings.model.clone());

    // 模型一旦选定就不可改：换模型 = 新线程（上下文语义不同）。
    if let (Some(current), Some(requested)) = (&current, &requested)
        && current != requested
    {
        return Err(ApiError::ModelImmutable {
            thread_id,
            current: current.clone(),
            requested: requested.clone(),
        });
    }

    // 校验顺序与契约 §4 一致：存在 → visible → tier → provider key。
    let selected = requested
        .or(current.clone())
        .unwrap_or_else(|| state.catalog.default_key().to_owned());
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

    // 线程挂在用户的 home 工作区下：线程级设置（模型）与工作区级资源
    // （文件、MCP）从此有共同的归属。
    let home = state
        .stores
        .workspace
        .ensure_home(home_workspace(state, &user_id))
        .await?;

    // 校验通过后才建线程，并把选中的模型写进线程设置（两种存储都落库）。
    state
        .stores
        .thread
        .create(
            Thread {
                id: thread_id,
                workspace_id: home.id,
                title: None,
                parent_thread_id: None,
                settings: ThreadSettings {
                    model: Some(selected.clone()),
                },
                updated_at: String::new(),
            },
            &user_id,
        )
        .await?;

    match state.stores.thread.begin_run(thread_id, run_id).await {
        Ok(()) => {}
        Err(roostbot_store::StoreError::Conflict(_)) => {
            return Err(ApiError::TurnInProgress { thread_id });
        }
        Err(err) => return Err(err.into()),
    }
    // 赢下并发准入后才落模型：输掉 409 的请求不该改线程的设置。
    if current.as_deref() != Some(selected.as_str()) {
        state
            .stores
            .thread
            .set_settings(
                thread_id,
                ThreadSettings {
                    model: Some(selected.clone()),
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

    spawn_run(state, thread_id, run_id, turn_id, history, prompt, model);
    Ok(StartedTurn { run_id, turn_id })
}

// 起跑的共享助手在 `crate::conversation`：房间（rooms）与私信（dm）也走同一条路径，
// 避免两套"落库 + 起跑"实现漂移。
use crate::conversation::{home_workspace, load_history, persist_turn_start, spawn_run};

/// 目录错误 → 契约 §4 的 400 `model_unavailable`。
fn model_unavailable(key: &str, err: &CatalogError) -> ApiError {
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
