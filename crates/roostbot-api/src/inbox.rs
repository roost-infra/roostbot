//! 线程收件箱的 HTTP 语义（T9）：回合在跑时再发消息 → steer / queue / interrupt。
//!
//! 这一层只做三件事：
//!
//! 1. **决定路径**：线程有 running run → 写收件箱并 202；空闲 → 走原来的
//!    [`crate::turn::start_turn`]（`mode=queue` 空闲时也直接开回合，不排队）；
//! 2. **原子去重**：`Idempotency-Key` 由 `InboxStore::append` 的唯一索引保证；
//! 3. **在引擎与存储之间架桥**： [`ApiInbox`] 把 `InboxStore` 的 claim 结果
//!    转成引擎要的 [`InboxMessage`]，并在回合边界把取到的 queued prompt
//!    交给 `start_turn` 开新回合。
//!
//! 为什么先查 `running_run` 而不是直接 `start_turn` 再看 409：`begin_run` 抢的是
//! `runs` 的槽位，抢输之后线程已经"在跑"了，但我们还需要知道是**哪个 run**
//! 才能把 steer 绑到它上面。所以先读权威状态，再决定。抢跑竞态（读的时候空闲、
//! 真正 `begin_run` 时被别人赢了）在 [`accept`] 里兜底转成收件箱路径——用户不该
//! 因为两个请求同时到达而收到 409。

use async_trait::async_trait;
use roostbot_agent::inbox::{AgentInbox, InboxKind as AgentInboxKind, InboxMessage};
use roostbot_core::{ItemId, RunId, ThreadId};
use roostbot_store::{InboxKind, InboxStore, NewInboxItem};
use tracing::Instrument;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::state::AppState;
use crate::turn::StartTurn;

/// 发送消息时用户可选的投递方式。缺省 `auto` = 空闲开回合 / 忙碌 steer。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MessageMode {
    #[default]
    Auto,
    Steer,
    Queue,
    Interrupt,
}

impl MessageMode {
    /// 解析请求体里的 `mode`。大小写不敏感；空串按 `auto`。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Some(Self::Auto),
            "steer" => Some(Self::Steer),
            "queue" => Some(Self::Queue),
            "interrupt" => Some(Self::Interrupt),
            _ => None,
        }
    }
}

/// [`accept`] 的结果：要么开了一个回合，要么只进了收件箱。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcceptOutcome {
    Started(crate::turn::StartedTurn),
    Inboxed {
        inbox_id: ItemId,
        /// `steered` / `queued` / `interrupted`。
        disposition: &'static str,
    },
}

/// 线程归属校验：别人的 / 已删的线程一律 404（不泄露存在性）。
///
/// 线程**还不存在**是合法的（首次发消息）：交给 `start_turn` 创建。
pub(crate) async fn ensure_thread_owned(
    state: &AppState,
    thread_id: ThreadId,
    user_id: &str,
) -> Result<(), ApiError> {
    match state.stores.thread.owner(thread_id).await? {
        Some(owner) if owner == user_id => Ok(()),
        Some(_) => Err(crate::turn::thread_not_found(thread_id)),
        None => {
            // `owner == None` 同时覆盖"从未存在"与"已软删"；已软删不能当成首次创建，
            // 否则给删除的线程发消息会复活它。
            if state.stores.thread.deleted(thread_id).await? {
                Err(crate::turn::thread_not_found(thread_id))
            } else {
                Ok(())
            }
        }
    }
}

/// 一次 send 点名投递的评论（"立即发送"，issue #239）。
///
/// 收件箱（线程在跑时的 steer / queue）只能存文本，带不了评论：那种情况 API 层
/// 直接 409 `comments_unavailable`，不静默丢。
#[derive(Debug, Clone)]
pub(crate) struct NamedComments {
    pub ids: Vec<uuid::Uuid>,
    pub reading: crate::message_comments::CommentReading,
}

/// 评论只能随"开新回合"投递：线程在跑时收件箱只存文本，带不了评论正文与锚点。
///
/// 宁可 409 让前端等回合结束后重发，也不要静默丢掉用户点名的评论
/// （与图片 / 技能 while running 同一套理由，issue #239）。
fn comments_unavailable(thread_id: ThreadId) -> ApiError {
    ApiError::conflict_with(serde_json::json!({
        "code": "comments_unavailable",
        "message": "线程正在跑：文件评论只能随新回合发送，请等当前回合结束后重发",
        "thread_id": thread_id.to_string(),
    }))
}

/// `POST /threads/{id}/messages` 的入口：决定"开回合"还是"进收件箱"。
pub(crate) async fn accept(
    state: &AppState,
    principal: &Principal,
    thread_id: ThreadId,
    prompt: String,
    model: Option<String>,
    mode: MessageMode,
    idempotency_key: Option<&str>,
    images: Vec<crate::images::NewImage>,
    skills: Vec<String>,
    comments: Option<NamedComments>,
) -> Result<AcceptOutcome, ApiError> {
    ensure_thread_owned(state, thread_id, &principal.user_id).await?;

    if let Some(run_id) = state.stores.thread.running_run(thread_id).await? {
        if comments.is_some() {
            return Err(comments_unavailable(thread_id));
        }
        return accept_into_running(
            state,
            principal,
            thread_id,
            run_id,
            prompt,
            mode,
            idempotency_key,
            images,
            skills,
        )
        .await;
    }

    // 空闲：与现在完全一样，直接开回合。`mode=queue` 也走这里（空闲时排队没有意义）。
    // 图片随回合一起走；只有并发抢跑（下面的 TurnInProgress 分支）才需要克隆一份。
    // 技能名同样随回合下去，正文在 `turn::start_turn` 里解析（工作区已确定）。
    match crate::turn::start_turn(
        state,
        StartTurn::user(thread_id, principal.user_id.clone(), prompt.clone())
            .with_model(model.clone())
            .with_images(images.clone())
            .with_skills(skills.clone())
            .with_comments(
                comments
                    .as_ref()
                    .map(|comments| comments.ids.clone())
                    .unwrap_or_default(),
                comments.as_ref().map(|comments| comments.reading),
            ),
    )
    .await
    {
        Ok(started) => Ok(AcceptOutcome::Started(started)),
        // 抢跑竞态：读状态时空闲，`begin_run` 却被另一个请求赢了。转收件箱，
        // 不把 409 抛给用户（409 只应来自"线程有意拒绝回合"，不是并发抖动）。
        // 带评论的 send 例外：收件箱存不下评论，宁可 409 让客户端重发。
        Err(ApiError::TurnInProgress { .. }) => {
            if comments.is_some() {
                return Err(comments_unavailable(thread_id));
            }
            match state.stores.thread.running_run(thread_id).await? {
                Some(run_id) => {
                    accept_into_running(
                        state,
                        principal,
                        thread_id,
                        run_id,
                        prompt,
                        mode,
                        idempotency_key,
                        images,
                        skills,
                    )
                    .await
                }
                None => Err(ApiError::TurnInProgress { thread_id }),
            }
        }
        Err(err) => Err(err),
    }
}

#[allow(clippy::too_many_arguments)] // 收件箱路径把一整个发送请求拆开传，与 accept 同形
async fn accept_into_running(
    state: &AppState,
    principal: &Principal,
    thread_id: ThreadId,
    run_id: RunId,
    prompt: String,
    mode: MessageMode,
    idempotency_key: Option<&str>,
    images: Vec<crate::images::NewImage>,
    skills: Vec<String>,
) -> Result<AcceptOutcome, ApiError> {
    // 收件箱只存文本（steer 是把一句话插进正在跑的步骤，queue 在回合边界
    // 才变成新回合）。图片**不能**在这里静默丢掉：宁可 409 让用户等回合结束，
    // 也不要发出去一张模型根本没看到的图。
    if !images.is_empty() {
        return Err(ApiError::conflict_with(serde_json::json!({
            "code": "images_unsupported_while_running",
            "message": "线程正在跑：图片只能随新回合发送，请等当前回合结束后重发",
            "thread_id": thread_id.to_string(),
        })));
    }
    // 技能与图片同理：收件箱只存文本，正文注入是**回合级**的（在上下文尾部追加
    // 一条临时消息）。静默丢掉等于用户点了技能却没生效，所以宁可 409 让他重发。
    if !skills.is_empty() {
        return Err(ApiError::conflict_with(serde_json::json!({
            "code": "skills_unsupported_while_running",
            "message": "线程正在跑：技能只能随新回合发送，请等当前回合结束后重发",
            "thread_id": thread_id.to_string(),
        })));
    }
    let kind = match mode {
        MessageMode::Auto | MessageMode::Steer => InboxKind::Steer,
        MessageMode::Queue => InboxKind::Queue,
        MessageMode::Interrupt => InboxKind::Interrupt,
    };
    // steer 绑定到要进入的那个 run；queue / interrupt 属于线程，不绑 run。
    let bound_run = (kind == InboxKind::Steer).then_some(run_id);
    let item = state
        .stores
        .inbox
        .append(NewInboxItem {
            id: ItemId::now(),
            thread_id,
            user_id: &principal.user_id,
            run_id: bound_run,
            kind,
            content: &prompt,
            attachments: &[],
            idempotency_key,
        })
        .await?;

    if mode == MessageMode::Interrupt {
        // 先写收件箱再取消：反过来的话，取消与回合结束之间的窗口里这条消息
        // 会找不到"它要接替的那个回合"，只能等下一次边界（更慢，且更难解释）。
        if state.cancels.cancel_run(run_id) {
            tracing::info!(%thread_id, inbox_id = %item.id, "interrupt：已取消在飞回合");
        } else {
            tracing::debug!(
                %thread_id,
                %run_id,
                "interrupt：取消登记不在本进程（run 可能刚结束），消息留在收件箱"
            );
        }
    }

    // disposition 取自**落库后的行**而不是请求：同 key 重放时返回的是第一次的行，
    // 客户端看到的 disposition 必须与第一次一致。
    let disposition = match item.kind {
        InboxKind::Steer => "steered",
        InboxKind::Queue => "queued",
        InboxKind::Interrupt => "interrupted",
    };
    Ok(AcceptOutcome::Inboxed {
        inbox_id: item.id,
        disposition,
    })
}

/// 引擎侧收件箱适配器：`InboxStore` → [`AgentInbox`]。
///
/// 存储错误降级为空结果（打 WARN）：收件箱是旁路，不该让一个好回合因为读它失败
/// 而失败。反过来，漏掉一条 steer 最坏是"这一步没带上"，下一步还会再 claim。
#[derive(Debug)]
pub struct ApiInbox {
    store: std::sync::Arc<dyn InboxStore>,
    /// 收件箱认领计数（`inbox_claims_total{kind}`）。默认 disabled（测试零依赖）。
    telemetry: roostbot_telemetry::Telemetry,
}

impl ApiInbox {
    #[must_use]
    pub fn new(store: std::sync::Arc<dyn InboxStore>) -> Self {
        Self {
            store,
            telemetry: roostbot_telemetry::Telemetry::disabled(),
        }
    }

    /// 接上指标句柄（`spawn_run` 的构造点用）。
    #[must_use]
    pub fn with_telemetry(mut self, telemetry: roostbot_telemetry::Telemetry) -> Self {
        self.telemetry = telemetry;
        self
    }
}

fn to_agent_message(item: roostbot_store::InboxItem) -> InboxMessage {
    InboxMessage {
        id: item.id,
        text: item.content,
        kind: match item.kind {
            InboxKind::Steer => AgentInboxKind::Steer,
            InboxKind::Queue => AgentInboxKind::Queue,
            InboxKind::Interrupt => AgentInboxKind::Interrupt,
        },
    }
}

/// `inbox_claims_total{kind}` 的 label：目录只有 `steer|queue` 两档。
///
/// `interrupt` 并入 `queue`（设计 §3：它同样在回合边界变成新回合，只是先取消
/// 在飞回合）；把 interrupt 单列一档会让"排队消息"与"打断消息"在面板上分裂，
/// 而运维要回答的是"用户消息进模型前等了多久"。
fn claim_label(kind: InboxKind) -> &'static str {
    match kind {
        InboxKind::Steer => "steer",
        InboxKind::Queue | InboxKind::Interrupt => "queue",
    }
}

#[async_trait]
impl AgentInbox for ApiInbox {
    async fn claim_steering(&self, run_id: RunId) -> Vec<InboxMessage> {
        // 认领是"消息真的被喂给模型"的时点（不是 append）：`inbox_claims_total`
        // 因此与前端看到的"已插入"一致，重复 claim（幂等失败）不会重复计数。
        let claimed = self
            .store
            .claim_steering(run_id)
            .instrument(tracing::info_span!("inbox.claim", kind = "steer", %run_id))
            .await;
        match claimed {
            Ok(items) => {
                for item in &items {
                    self.telemetry.inbox_claim(claim_label(item.kind));
                }
                items.into_iter().map(to_agent_message).collect()
            }
            Err(err) => {
                tracing::warn!(%run_id, error = %err, "读取 steer 失败，本步不带新输入");
                Vec::new()
            }
        }
    }

    async fn claim_next_queued(&self, thread_id: ThreadId) -> Option<InboxMessage> {
        let claimed = self
            .store
            .claim_next_queued(thread_id)
            .instrument(tracing::info_span!("inbox.claim", kind = "queue", %thread_id))
            .await;
        match claimed {
            Ok(Some(item)) => {
                // 指标只有 `steer|queue` 两档（§3）；`interrupt` 并入 queue。
                self.telemetry.inbox_claim(claim_label(item.kind));
                Some(to_agent_message(item))
            }
            Ok(None) => None,
            Err(err) => {
                tracing::warn!(%thread_id, error = %err, "读取排队消息失败，不自动开新回合");
                None
            }
        }
    }
}

/// 回合结束：把引擎在边界取到的那条 queued prompt 变成**新回合**。
///
/// 调用点在 `spawn_run`：旧 run 的 `TurnFinished` 已落库之后（`begin_run` 的
/// 唯一索引要求旧 run 已不是 running），准入槽位已归还。
///
/// 起跑失败（线程被删 / 模型不可用 / 准入满）时把行**放回 pending**，
/// 消息不丢——下一个回合边界还会再试一次。
pub(crate) async fn resume_queued_turn(
    state: &AppState,
    thread_id: ThreadId,
    item: roostbot_agent::inbox::InboxMessage,
) {
    let user_id = match state.stores.thread.owner(thread_id).await {
        Ok(Some(user_id)) => user_id,
        Ok(None) => {
            tracing::warn!(%thread_id, inbox_id = %item.id, "排队消息所属线程没有 owner，放回 pending");
            requeue(state, item.id).await;
            return;
        }
        Err(err) => {
            tracing::warn!(%thread_id, error = %err, "读线程 owner 失败，排队消息放回 pending");
            requeue(state, item.id).await;
            return;
        }
    };
    match crate::turn::start_turn(
        state,
        StartTurn::user(thread_id, user_id, item.text.clone()),
    )
    .await
    {
        Ok(started) => {
            tracing::info!(
                %thread_id,
                inbox_id = %item.id,
                run_id = %started.run_id,
                "回合边界：已用排队消息开新回合"
            );
            if let Err(err) = state.stores.inbox.deliver(item.id).await {
                tracing::warn!(inbox_id = %item.id, error = %err, "排队消息已消费但状态未落库");
            }
        }
        Err(err) => {
            tracing::warn!(
                %thread_id,
                inbox_id = %item.id,
                status = ?err.status(),
                "排队消息起跑失败，放回 pending"
            );
            requeue(state, item.id).await;
        }
    }
}

async fn requeue(state: &AppState, id: ItemId) {
    if let Err(err) = state.stores.inbox.requeue(id).await {
        tracing::warn!(inbox_id = %id, error = %err, "排队消息回滚 pending 失败");
    }
}

/// 202 响应体（收件箱路径）。只回必要字段：`inbox_id` 用于去重与轮询，
/// `disposition` 用于前端决定"显示成已插入"还是"显示成待发送"。
#[must_use]
pub fn inboxed_body(thread_id: ThreadId, outcome: &AcceptOutcome) -> serde_json::Value {
    match outcome {
        AcceptOutcome::Started(started) => serde_json::json!({
            "run_id": started.run_id,
            "turn_id": started.turn_id,
            "thread_id": thread_id,
            "status": "running",
        }),
        AcceptOutcome::Inboxed {
            inbox_id,
            disposition,
        } => serde_json::json!({
            "inbox_id": inbox_id,
            "disposition": disposition,
            "thread_id": thread_id,
            "status": "inboxed",
        }),
    }
}

/// `GET /threads/{id}/inbox` 的一行。
#[must_use]
pub fn pending_json(item: &roostbot_store::InboxItem) -> serde_json::Value {
    serde_json::json!({
        "inbox_id": item.id,
        "kind": item.kind.as_str(),
        "content": item.content,
        "run_id": item.run_id.map(|run| run.to_string()),
        "created_at": item.created_at,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use axum::Json;
    use axum::extract::{Path, State};
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use roostbot_agent::cancel::Cancellation;
    use roostbot_agent::message::Role;
    use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse, Usage};
    use roostbot_core::{Env, RunId, Settings, TurnId, WorkspaceId};
    use roostbot_protocol::item::{Item, ItemId, ItemKind};
    use roostbot_protocol::{Thread, TurnStatus};
    use roostbot_store::InboxKind;

    use super::*;
    use crate::catalog::{FixedModelFactory, ModelCatalog};
    use crate::demo_model::EchoModel;

    /// `inbox_claims_total` 的 label 映射：steer 保持，queue/interrupt 合并成 queue。
    #[test]
    fn claim_label_has_only_two_low_cardinality_buckets() {
        assert_eq!(claim_label(InboxKind::Steer), "steer");
        assert_eq!(claim_label(InboxKind::Queue), "queue");
        assert_eq!(claim_label(InboxKind::Interrupt), "queue");
    }

    /// `ApiInbox` 的 claim 仍然原样返回消息（指标接线不能改变 claim 语义）。
    ///
    /// 指标本身由 telemetry crate 的渲染测试覆盖；这里锁的是"计数包在正确的
    /// 调用点、没有吞掉/重复 claim"。
    #[tokio::test]
    async fn api_inbox_claims_steering_and_queued_without_changing_results() {
        use roostbot_store::{MemoryInboxStore, NewInboxItem};

        let store = Arc::new(MemoryInboxStore::new());
        let thread_id = ThreadId::now();
        let run_id = RunId::now();
        store
            .append(NewInboxItem {
                id: ItemId::now(),
                thread_id,
                user_id: "user-alice",
                run_id: Some(run_id),
                kind: InboxKind::Steer,
                content: "插一句话",
                attachments: &[],
                idempotency_key: None,
            })
            .await
            .expect("写 steer");
        store
            .append(NewInboxItem {
                id: ItemId::now(),
                thread_id,
                user_id: "user-alice",
                run_id: None,
                kind: InboxKind::Interrupt,
                content: "停一下",
                attachments: &[],
                idempotency_key: None,
            })
            .await
            .expect("写 interrupt");

        let inbox =
            ApiInbox::new(store.clone()).with_telemetry(roostbot_telemetry::Telemetry::disabled());
        let steered = inbox.claim_steering(run_id).await;
        assert_eq!(steered.len(), 1);
        assert_eq!(steered[0].text, "插一句话");
        assert!(matches!(steered[0].kind, AgentInboxKind::Steer));

        // 回合边界：任何 kind 都取一条（interrupt 也走这里）。
        let queued = inbox.claim_next_queued(thread_id).await.expect("有一条");
        assert_eq!(queued.text, "停一下");
        assert!(matches!(queued.kind, AgentInboxKind::Interrupt));
        assert!(
            inbox.claim_next_queued(thread_id).await.is_none(),
            "claim 是原子的，不会重复拿同一条"
        );
    }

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

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-inbox-{}", uuid::Uuid::now_v7())),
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

    fn principal(user: &str) -> crate::auth::Principal {
        crate::auth::Principal {
            user_id: user.to_owned(),
        }
    }

    /// 建一条属于 `user` 的线程（收件箱测试不关心工作区是否真实存在）。
    async fn owned_thread(state: &AppState, user: &str) -> ThreadId {
        let thread = ThreadId::now();
        state
            .stores
            .thread
            .create(
                Thread {
                    id: thread,
                    workspace_id: WorkspaceId::now(),
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: roostbot_protocol::item::ThreadSettings::default(),
                    updated_at: String::new(),
                },
                user,
            )
            .await
            .expect("建线程");
        thread
    }

    /// 模拟"线程正在跑一个回合"：占住 begin_run 槽位并登记取消 flag。
    async fn running_thread(
        state: &AppState,
        user: &str,
    ) -> (ThreadId, RunId, Arc<roostbot_agent::cancel::CancelFlag>) {
        let thread = owned_thread(state, user).await;
        let run = RunId::now();
        state
            .stores
            .thread
            .begin_run(thread, run)
            .await
            .expect("占住在飞回合");
        let flag = state.cancels.register(thread, run, TurnId::now());
        (thread, run, flag)
    }

    fn send_body(message: &str, mode: Option<&str>) -> Json<crate::routes::threads::SendBody> {
        Json(crate::routes::threads::SendBody {
            message: Some(message.to_owned()),
            model: None,
            mode: mode.map(str::to_owned),
            attachments: None,
            additional_context: None,
            skills: None,
            hitl_response: None,
            artifact_comment_ids: None,
            reading: None,
        })
    }

    async fn post(
        state: &AppState,
        user: &str,
        thread: ThreadId,
        message: &str,
        mode: Option<&str>,
        idempotency_key: Option<&str>,
    ) -> Result<axum::response::Response, ApiError> {
        let mut headers = HeaderMap::new();
        if let Some(key) = idempotency_key {
            headers.insert("idempotency-key", HeaderValue::from_str(key).unwrap());
        }
        crate::routes::threads::post_message(
            State(state.clone()),
            principal(user),
            Path(thread.to_string()),
            headers,
            Some(send_body(message, mode)),
        )
        .await
    }

    async fn json_body(response: axum::response::Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("读响应体");
        serde_json::from_slice(&bytes).expect("响应体是 JSON")
    }

    async fn wait_for(mut check: impl FnMut() -> bool, what: &str) {
        for _ in 0..600 {
            if check() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("3s 内没有等到：{what}");
    }

    async fn wait_turns(
        state: &AppState,
        thread: ThreadId,
        count: usize,
    ) -> Vec<roostbot_protocol::Turn> {
        for _ in 0..600 {
            if let Ok(stored) = state.stores.thread.load(thread).await
                && stored.turns.len() == count
                && stored
                    .turns
                    .last()
                    .is_some_and(|turn| turn.status != TurnStatus::Running)
            {
                return stored.turns;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("3s 内没有等到 {count} 个回合结束");
    }

    fn user_texts(items: &[Item]) -> Vec<(ItemId, String)> {
        items
            .iter()
            .filter_map(|item| match &item.kind {
                ItemKind::UserMessage { text, .. } => Some((item.id, text.clone())),
                _ => None,
            })
            .collect()
    }

    /// 按"真正发给模型的形状"序列化每条消息，用来做前缀逐字节比较。
    fn wire_bytes(request: &ModelRequest) -> Vec<Vec<u8>> {
        request
            .messages
            .iter()
            .map(|message| {
                serde_json::to_vec(&serde_json::json!({
                    "role": message.role,
                    "content": message.content,
                    "tool_calls": message.tool_calls,
                    "tool_call_id": message.tool_call_id,
                }))
                .expect("可序列化")
            })
            .collect()
    }

    #[derive(Debug)]
    struct RecordingModel {
        steps: Mutex<VecDeque<ModelResponse>>,
        requests: Mutex<Vec<ModelRequest>>,
    }

    impl RecordingModel {
        fn new(steps: Vec<ModelResponse>) -> Self {
            Self {
                steps: Mutex::new(steps.into()),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<ModelRequest> {
            self.requests.lock().expect("锁未被毒化").clone()
        }
    }

    #[async_trait]
    impl Model for RecordingModel {
        async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
            self.requests
                .lock()
                .expect("锁未被毒化")
                .push(request.clone());
            self.steps
                .lock()
                .expect("锁未被毒化")
                .pop_front()
                .ok_or_else(|| ModelError::Upstream("脚本已耗尽".to_owned()))
        }
    }

    /// 第一次调用阻塞到测试放行；返回一次工具调用，逼引擎进入第二步（steer 的消费点）。
    #[derive(Debug, Default)]
    struct GateModel {
        requests: Mutex<Vec<ModelRequest>>,
        calls: AtomicUsize,
        entered: AtomicBool,
        release: tokio::sync::Notify,
    }

    impl GateModel {
        fn requests(&self) -> Vec<ModelRequest> {
            self.requests.lock().expect("锁未被毒化").clone()
        }

        fn entered(&self) -> bool {
            self.entered.load(Ordering::SeqCst)
        }
    }

    fn text_response(text: &str) -> ModelResponse {
        ModelResponse {
            text: Some(text.to_owned()),
            usage: Usage::default(),
            ..ModelResponse::default()
        }
    }

    fn tool_call_response() -> ModelResponse {
        ModelResponse {
            tool_calls: vec![roostbot_agent::message::ToolCall {
                id: "c1".to_owned(),
                name: "no_such_tool".to_owned(),
                args: serde_json::json!({}),
            }],
            usage: Usage::default(),
            ..ModelResponse::default()
        }
    }

    #[async_trait]
    impl Model for GateModel {
        async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
            self.requests
                .lock()
                .expect("锁未被毒化")
                .push(request.clone());
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                self.entered.store(true, Ordering::SeqCst);
                self.release.notified().await;
                return Ok(tool_call_response());
            }
            Ok(text_response("完成"))
        }
    }

    // ------------------------------------------------------ 202 路径

    /// 验收 1（HTTP 半边）：回合中 `mode=auto` → 202 + `{inbox_id, disposition}`，
    /// 不 409；消息绑定到当前 run 并进入 pending。
    #[tokio::test]
    async fn auto_while_running_is_steered_not_rejected() {
        let state = state(Arc::new(EchoModel));
        let (thread, run, _flag) = running_thread(&state, "user-a").await;

        let response = post(&state, "user-a", thread, "再去看看资产负债表", None, None)
            .await
            .expect("不该 409");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let json = json_body(response).await;
        assert_eq!(json["disposition"], "steered");
        assert_eq!(json["status"], "inboxed");

        let pending = state.stores.inbox.list_pending(thread).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].kind, InboxKind::Steer);
        assert_eq!(pending[0].run_id, Some(run));
        assert_eq!(pending[0].content, "再去看看资产负债表");
        assert_eq!(json["inbox_id"], pending[0].id.to_string());
    }

    /// `mode=queue` → 202 `queued`，不绑定 run（回合边界按线程取）。
    #[tokio::test]
    async fn queue_while_running_is_queued_for_the_turn_boundary() {
        let state = state(Arc::new(EchoModel));
        let (thread, _run, _flag) = running_thread(&state, "user-a").await;

        let response = post(
            &state,
            "user-a",
            thread,
            "然后写个备忘录",
            Some("queue"),
            None,
        )
        .await
        .expect("不该 409");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let json = json_body(response).await;
        assert_eq!(json["disposition"], "queued");

        let pending = state.stores.inbox.list_pending(thread).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].kind, InboxKind::Queue);
        assert_eq!(pending[0].run_id, None);
    }

    /// 验收 3（HTTP 半边）：`mode=interrupt` 取消当前 run，消息按 interrupt 落库。
    #[tokio::test]
    async fn interrupt_while_running_cancels_the_run() {
        let state = state(Arc::new(EchoModel));
        let (thread, _run, flag) = running_thread(&state, "user-a").await;

        let response = post(&state, "user-a", thread, "别算了", Some("interrupt"), None)
            .await
            .expect("不该 409");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert_eq!(json_body(response).await["disposition"], "interrupted");
        assert!(flag.is_cancelled(), "interrupt 必须打到在飞回合的取消 flag");

        let pending = state.stores.inbox.list_pending(thread).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].kind, InboxKind::Interrupt);
    }

    /// 空闲时 `mode=queue` 也直接开回合（没有东西可排）。
    #[tokio::test]
    async fn idle_queue_starts_a_turn_instead_of_queueing() {
        let state = state(Arc::new(EchoModel));
        let thread = ThreadId::now();

        let response = post(&state, "user-a", thread, "先干活", Some("queue"), None)
            .await
            .expect("空闲时应直接开回合");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let json = json_body(response).await;
        assert!(json.get("run_id").is_some(), "空闲路径回 run_id");
        assert!(json.get("inbox_id").is_none());
        assert!(
            state
                .stores
                .inbox
                .list_pending(thread)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// 验收 5：同一 `Idempotency-Key` 重放不产生第二条。
    #[tokio::test]
    async fn idempotency_key_replay_does_not_duplicate() {
        let state = state(Arc::new(EchoModel));
        let (thread, _run, _flag) = running_thread(&state, "user-a").await;

        let first = post(&state, "user-a", thread, "查一下", None, Some("req-1"))
            .await
            .expect("第一次");
        let id = json_body(first).await["inbox_id"].clone();
        let second = post(&state, "user-a", thread, "查一下", None, Some("req-1"))
            .await
            .expect("重放");
        assert_eq!(json_body(second).await["inbox_id"], id);

        let pending = state.stores.inbox.list_pending(thread).await.unwrap();
        assert_eq!(pending.len(), 1, "同 key 只能有一行");
        assert_eq!(pending[0].id.to_string(), id.as_str().unwrap());
    }

    /// 验收 4：两个并发 steer 都保留，pending 按 `created_at`（同时间按 id）排序。
    #[tokio::test]
    async fn concurrent_steering_requests_both_survive_in_order() {
        let state = state(Arc::new(EchoModel));
        let (thread, _run, _flag) = running_thread(&state, "user-a").await;
        let state = Arc::new(state);

        let left = tokio::spawn({
            let state = state.clone();
            async move { post(&state, "user-a", thread, "左", None, None).await }
        });
        let right = tokio::spawn({
            let state = state.clone();
            async move { post(&state, "user-a", thread, "右", None, None).await }
        });
        let (left, right) = tokio::join!(left, right);
        assert_eq!(left.unwrap().unwrap().status(), StatusCode::ACCEPTED);
        assert_eq!(right.unwrap().unwrap().status(), StatusCode::ACCEPTED);

        let pending = state.stores.inbox.list_pending(thread).await.unwrap();
        assert_eq!(pending.len(), 2, "两条都要在");
        // 顺序断言：列表本身必须按 (created_at, id) 有序。
        for pair in pending.windows(2) {
            assert!(
                (pair[0].created_at.as_str(), pair[0].id)
                    <= (pair[1].created_at.as_str(), pair[1].id),
                "pending 必须按到达顺序"
            );
        }
    }

    /// 非法的 mode / 非空附件都被拒绝，且不落一行。
    #[tokio::test]
    async fn invalid_mode_and_attachments_are_rejected() {
        let state = state(Arc::new(EchoModel));
        let (thread, _run, _flag) = running_thread(&state, "user-a").await;
        let err = post(&state, "user-a", thread, "x", Some("explode"), None)
            .await
            .expect_err("非法 mode");
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        assert_eq!(err.detail_json()["code"], "invalid_message_mode");

        let err = crate::routes::threads::post_message(
            State(state.clone()),
            principal("user-a"),
            Path(thread.to_string()),
            HeaderMap::new(),
            Some(Json(crate::routes::threads::SendBody {
                message: Some("带附件".to_owned()),
                model: None,
                mode: None,
                attachments: Some(vec![serde_json::json!({"name": "a.png"})]),
                additional_context: None,
                skills: None,
                hitl_response: None,
                artifact_comment_ids: None,
                reading: None,
            })),
        )
        .await
        .expect_err("非空附件");
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        assert_eq!(err.detail_json()["code"], "attachments_unsupported");
        assert!(
            state
                .stores
                .inbox
                .list_pending(thread)
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// 在跑线程 + 消息级技能：409（技能正文是回合级的，收件箱只存文本）。
    #[tokio::test]
    async fn skills_while_running_are_rejected_instead_of_silently_dropped() {
        let state = state(Arc::new(EchoModel));
        let (thread, _run, _flag) = running_thread(&state, "user-a").await;

        let err = crate::routes::threads::post_message(
            State(state.clone()),
            principal("user-a"),
            Path(thread.to_string()),
            HeaderMap::new(),
            Some(Json(crate::routes::threads::SendBody {
                message: Some("再画一条".to_owned()),
                model: None,
                mode: None,
                attachments: None,
                additional_context: None,
                skills: Some(vec!["chart-annotation".to_owned()]),
                hitl_response: None,
                artifact_comment_ids: None,
                reading: None,
            })),
        )
        .await
        .expect_err("在跑线程带技能应 409");
        assert_eq!(err.status(), StatusCode::CONFLICT);
        assert_eq!(
            err.detail_json()["code"],
            "skills_unsupported_while_running"
        );
        assert!(
            state
                .stores
                .inbox
                .list_pending(thread)
                .await
                .unwrap()
                .is_empty(),
            "被拒的发送不落收件箱"
        );
    }

    /// 验收 6：GET 列出 pending，DELETE 撤销后不再被 claim，重复 DELETE 404。
    #[tokio::test]
    async fn list_and_cancel_round_trip() {
        let state = state(Arc::new(EchoModel));
        let (thread, _run, _flag) = running_thread(&state, "user-a").await;
        let response = post(&state, "user-a", thread, "取消我", Some("queue"), None)
            .await
            .expect("入箱");
        let inbox_id = json_body(response).await["inbox_id"].clone();
        let item_id: ItemId = inbox_id.as_str().unwrap().parse().unwrap();

        let listed = crate::routes::threads::list_inbox(
            State(state.clone()),
            principal("user-a"),
            Path(thread.to_string()),
        )
        .await
        .expect("列表");
        let json = json_body(listed).await;
        assert_eq!(json["items"].as_array().unwrap().len(), 1);
        assert_eq!(json["items"][0]["inbox_id"], inbox_id);

        let response = crate::routes::threads::delete_inbox_item(
            State(state.clone()),
            principal("user-a"),
            Path((thread.to_string(), item_id.to_string())),
        )
        .await
        .expect("撤销");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(
            state
                .stores
                .inbox
                .list_pending(thread)
                .await
                .unwrap()
                .is_empty()
        );

        let err = crate::routes::threads::delete_inbox_item(
            State(state.clone()),
            principal("user-a"),
            Path((thread.to_string(), item_id.to_string())),
        )
        .await
        .expect_err("已撤销");
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
        assert_eq!(err.detail_json()["code"], "inbox_item_not_found");
    }

    // ------------------------------------------------------ 回合边界（端到端）

    /// 验收 1/7/8：steer 在**下一个 step** 进入模型请求，前缀逐字节不变，
    /// 且落成历史里的 `UserMessage`（item id = 202 里的 inbox_id）。
    #[tokio::test]
    async fn steering_reaches_the_next_step_and_lands_in_items() {
        let model = Arc::new(GateModel::default());
        let state = state(model.clone());
        let thread = ThreadId::now();
        let started = crate::turn::start_turn(
            &state,
            StartTurn::user(thread, "user-a".to_owned(), "查一下".to_owned()),
        )
        .await
        .expect("第一回合被接受");
        wait_for(|| model.entered(), "模型第一次调用").await;

        let response = post(&state, "user-a", thread, "再去看看资产负债表", None, None)
            .await
            .expect("steer 不该 409");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let inbox_id = json_body(response).await["inbox_id"].clone();

        model.release.notify_one();
        wait_turns(&state, thread, 1).await;

        let requests = model.requests();
        assert_eq!(requests.len(), 2, "一次工具调用 + 一次收尾");
        let first = wire_bytes(&requests[0]);
        let second_prefix = wire_bytes(&requests[1])
            .into_iter()
            .take(first.len())
            .collect::<Vec<_>>();
        assert_eq!(first, second_prefix, "前缀必须逐字节不变");
        let last = requests[1].messages.last().expect("steer 在最末");
        assert_eq!(last.role, Role::User);
        assert_eq!(last.content, "再去看看资产负债表");

        let stored = state.stores.thread.load(thread).await.expect("读线程");
        let users = user_texts(&stored.items);
        assert_eq!(users.last().expect("有 steer item").1, "再去看看资产负债表");
        assert_eq!(
            users.last().unwrap().0.to_string(),
            inbox_id.as_str().unwrap()
        );
        assert!(
            stored.items.iter().any(
                |item| matches!(&item.kind, ItemKind::UserMessage { text, .. } if text == "查一下")
            ),
            "原来的 user 消息也在"
        );
        // 第一回合的 run 结束后，收件箱不再有 pending。
        assert!(
            state
                .stores
                .inbox
                .list_pending(thread)
                .await
                .unwrap()
                .is_empty()
        );
        let _ = started;
    }

    /// 验收 2：`mode=queue` 在回合结束后自动开新回合，新回合第一条 user 消息是它；
    /// `turn_completed.next_turn_queued = true`。
    #[tokio::test]
    async fn queued_prompt_starts_the_next_turn_at_the_boundary() {
        let model = Arc::new(RecordingModel::new(vec![
            text_response("第一轮回复"),
            text_response("第二轮回复"),
        ]));
        let state = state(model.clone());
        let thread = owned_thread(&state, "user-a").await;
        let queued = state
            .stores
            .inbox
            .append(roostbot_store::NewInboxItem {
                id: ItemId::now(),
                thread_id: thread,
                user_id: "user-a",
                run_id: None,
                kind: InboxKind::Queue,
                content: "然后写个备忘录",
                attachments: &[],
                idempotency_key: None,
            })
            .await
            .expect("预置排队消息");

        let started = crate::turn::start_turn(
            &state,
            StartTurn::user(thread, "user-a".to_owned(), "先查资料".to_owned()),
        )
        .await
        .expect("第一回合被接受");

        let turns = wait_turns(&state, thread, 2).await;
        assert_eq!(turns[0].status, TurnStatus::Completed);
        assert_eq!(turns[1].status, TurnStatus::Completed);
        let stored = state.stores.thread.load(thread).await.unwrap();
        let second_turn_users: Vec<String> = stored
            .items
            .iter()
            .filter(|item| item.turn_id == turns[1].id)
            .filter_map(|item| match &item.kind {
                ItemKind::UserMessage { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            second_turn_users,
            vec!["然后写个备忘录"],
            "新回合第一条 user 是它"
        );

        // 第二轮请求里确实带着这条排队消息。
        let requests = model.requests();
        assert_eq!(requests.len(), 2, "两个回合各一次模型调用");
        assert_eq!(
            requests[1].messages.last().expect("第二轮有 user").content,
            "然后写个备忘录"
        );

        // 收件箱行已消费。
        let all = state.stores.inbox.list_pending(thread).await.unwrap();
        assert!(all.is_empty(), "排队消息已被取走");
        assert_eq!(
            state.stores.inbox.list_pending(thread).await.unwrap().len(),
            0
        );
        let _ = queued;

        // 第一回合的 `turn_completed` 带上 next_turn_queued=true。
        let frames = state
            .runs
            .subscribe(started.run_id, None)
            .expect("run 的帧还在保留期")
            .replay;
        let completed = frames
            .iter()
            .find_map(|frame| match &frame.notification {
                roostbot_protocol::Notification::TurnCompleted {
                    next_turn_queued, ..
                } => Some(*next_turn_queued),
                _ => None,
            })
            .expect("有 turn_completed");
        assert!(completed, "turn_completed 必须告诉前端还有排队回合");
        assert!(
            frames.iter().any(|frame| matches!(
                frame.notification,
                roostbot_protocol::Notification::InboxSpliced { .. }
            )),
            "边界 claim 要发 inbox_spliced"
        );
    }

    /// 回合失败时队列**不丢**：不 claim、不回滚、留在 pending，等下一个边界。
    #[tokio::test]
    async fn failed_turn_keeps_the_queue_pending() {
        // 空脚本 = 第一次模型调用就失败。
        let state = state(Arc::new(RecordingModel::new(vec![])));
        let thread = owned_thread(&state, "user-a").await;
        let item = state
            .stores
            .inbox
            .append(roostbot_store::NewInboxItem {
                id: ItemId::now(),
                thread_id: thread,
                user_id: "user-a",
                run_id: None,
                kind: InboxKind::Queue,
                content: "失败也要留着",
                attachments: &[],
                idempotency_key: None,
            })
            .await
            .expect("预置排队消息");

        crate::turn::start_turn(
            &state,
            StartTurn::user(thread, "user-a".to_owned(), "会失败".to_owned()),
        )
        .await
        .expect("回合被接受");

        let turns = wait_turns(&state, thread, 1).await;
        assert_eq!(turns[0].status, TurnStatus::Failed);
        let pending = state.stores.inbox.list_pending(thread).await.unwrap();
        assert_eq!(pending.len(), 1, "失败不消费队列");
        assert_eq!(pending[0].id, item.id);
    }

    /// 验收 3：interrupt 先取消当前回合（`turn_completed.status=cancelled`），
    /// 随后按到达顺序开新回合（先排队的 A 先跑，B 留到下个边界）。
    #[tokio::test]
    async fn interrupt_cancels_then_drains_the_queue_in_arrival_order() {
        let model = Arc::new(RecordingModel::new(vec![
            text_response("回复 A"),
            text_response("回复 B"),
        ]));
        let state = state(model.clone());
        let thread = owned_thread(&state, "user-a").await;
        let first = state
            .stores
            .inbox
            .append(roostbot_store::NewInboxItem {
                id: ItemId::now(),
                thread_id: thread,
                user_id: "user-a",
                run_id: None,
                kind: InboxKind::Queue,
                content: "先排队的",
                attachments: &[],
                idempotency_key: None,
            })
            .await
            .expect("A");
        let second = state
            .stores
            .inbox
            .append(roostbot_store::NewInboxItem {
                id: ItemId::now(),
                thread_id: thread,
                user_id: "user-a",
                run_id: None,
                kind: InboxKind::Interrupt,
                content: "打断的",
                attachments: &[],
                idempotency_key: None,
            })
            .await
            .expect("B");
        assert!(first.created_at <= second.created_at);

        let started = crate::turn::start_turn(
            &state,
            StartTurn::user(thread, "user-a".to_owned(), "原来的回合".to_owned()),
        )
        .await
        .expect("回合被接受");
        // 同一个 current_thread runtime：spawn 出来的引擎任务还没跑，先置取消。
        assert!(state.cancels.cancel_run(started.run_id));

        let turns = wait_turns(&state, thread, 3).await;
        assert_eq!(turns[0].status, TurnStatus::Cancelled, "被打断的回合");
        assert_eq!(turns[1].status, TurnStatus::Completed);
        assert_eq!(turns[2].status, TurnStatus::Completed);

        let stored = state.stores.thread.load(thread).await.unwrap();
        let user_of = |turn: &roostbot_protocol::Turn| -> Vec<String> {
            stored
                .items
                .iter()
                .filter(|item| item.turn_id == turn.id)
                .filter_map(|item| match &item.kind {
                    ItemKind::UserMessage { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect()
        };
        assert_eq!(user_of(&turns[1]), vec!["先排队的"], "FIFO：A 先跑");
        assert_eq!(user_of(&turns[2]), vec!["打断的"], "B 下一个边界跑");
        assert!(
            state
                .stores
                .inbox
                .list_pending(thread)
                .await
                .unwrap()
                .is_empty()
        );
    }
}
