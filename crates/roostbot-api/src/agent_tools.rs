//! 核心 agent 工具的**适配层**：把 `roostbot-tools` 的 service trait 接到既有的
//! HTTP service / store 上。
//!
//! 设计约束（对齐 `docs/design/api-modularization.md`）：
//!
//! - **一组实现，两个入口**：工具适配层不重写业务逻辑。知识四条直接调用
//!   `routes::knowledge` 的 handler（它们已经拥有路径归一化、404/空列表语义）；
//!   写笔记调用 `routes::files::write_file`（同一套路径校验 + 工作区事件流）；
//!   房间读日志调用 `routes::rooms` 的 handler；制品发布调用抽出来的
//!   `routes::artifacts::publish_workspace_path`。
//!
//! - **归属校验只有一套**：线程 / 工作区 / 房间的归属沿用路由层的
//!   `owned_thread_id` / `workspace_for` / `BotStore::room_for_user`。别人的资源
//!   一律按"不存在"回（不泄露存在性），工具把 `ApiError::NotFound` 翻成
//!   [`AgentToolError::NotOwned`]。
//!
//! - **写操作要进变更流**：写笔记复用 `files::write_file`（它已写工作区事件流）；
//!   房间发帖写一条 `room_message` 工作区事件——用户级 feed 只有
//!   `thread_created / turn_finished / thread_archived` 三种 kind（数据库 check
//!   限定），房间消息不是"回合结束"，塞进去会让前端把一次发帖画成一个回合。
//!
//! 装配入口是 [`deps`]：`conversation.rs` 只加**一行**调用。能力的结构性可用性
//! （线程工作区是否可读）与部署开关（`ROOSTBOT_AGENT_TOOLS_DISABLED`）都在这里
//! 收口，失败只降级为"少注册几个工具"，绝不拦回合。

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use chrono::{SecondsFormat, Utc};
use roostbot_protocol::Workspace;
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus};
use roostbot_store::{NewWakeup, Room, ThreadEvent, WakeupStatus};
use roostbot_tools::{
    AgentToolDeps, AgentToolError, ArtifactService, FileSystem, KnowledgeService, RoomService,
    ThreadStatusService,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::error::artifact::ArtifactError;
use crate::error::bot::BotError;
use crate::routes::files::map_file_error;
use crate::routes::knowledge::{
    RelatedQuery, SearchQuery, get_note, knowledge_path, list_notes, search as search_knowledge,
};
use crate::routes::rooms::{ListQuery as RoomListQuery, LogQuery};
use crate::routes::workspace_ops::record_event;
use crate::routes::workspaces::{ensure_home_workspace, workspace_backend, workspace_for};
use crate::state::AppState;

/// 装配一回合的核心工具依赖。
///
/// 失败语义：读不到线程 owner（线程已被删 / 存储抖动）时返回**只有 `update_plan`
/// 的 deps**——工具面少几个能力，回合照跑（与文件面装配失败的处理一致）。
pub(crate) async fn deps(state: &AppState, thread_id: roostbot_core::ThreadId) -> AgentToolDeps {
    let gates = roostbot_tools::AgentToolGates::from_env();
    let owner = match state.stores.thread.owner(thread_id).await {
        Ok(Some(owner)) => owner,
        Ok(None) => {
            tracing::warn!(%thread_id, "线程没有 owner，本回合只注册 update_plan");
            return AgentToolDeps::new(String::new()).with_gates(gates);
        }
        Err(err) => {
            tracing::warn!(%thread_id, error = %err, "读线程 owner 失败，本回合只注册 update_plan");
            return AgentToolDeps::new(String::new()).with_gates(gates);
        }
    };

    let mut deps = AgentToolDeps::new(owner.clone()).with_gates(gates);
    // 线程状态 / 唤醒只依赖 `thread_meta` + `inbox`（`Stores` 里恒在）。
    deps = deps.with_thread_status(Arc::new(ApiThreadStatus {
        state: state.clone(),
    }));
    // 知识库挂在用户的 home 工作区：归属由 `ensure_home_workspace` 按 principal 决定，
    // 恒可用（目录不可写时工具会返回可读错误，而不是"工具不存在"）。
    deps = deps.with_knowledge(Arc::new(ApiKnowledge {
        state: state.clone(),
    }));
    deps = deps.with_rooms(Arc::new(ApiRooms {
        state: state.clone(),
    }));
    // 制品发布需要"当前线程的工作区"才能判定目标是否在工作区内：
    // 工作区读不到就不注册（否则模型会看到一个必然失败的工具）。
    if let Some(workspace_id) = thread_workspace(state, thread_id).await {
        if state
            .stores
            .workspace
            .get(workspace_id)
            .await
            .ok()
            .flatten()
            .is_some()
        {
            deps = deps.with_artifacts(Arc::new(ApiArtifacts {
                state: state.clone(),
            }));
        }
    } else {
        tracing::debug!(%thread_id, "线程工作区不可读：跳过 publish_artifact");
    }
    deps
}

async fn thread_workspace(
    state: &AppState,
    thread_id: roostbot_core::ThreadId,
) -> Option<roostbot_core::WorkspaceId> {
    match state.stores.thread.load_thread(thread_id).await {
        Ok(Some(thread)) => Some(thread.workspace_id),
        Ok(None) => None,
        Err(err) => {
            tracing::warn!(%thread_id, error = %err, "读线程失败：跳过 publish_artifact");
            None
        }
    }
}

fn principal(user_id: &str) -> Principal {
    Principal::new(user_id)
}

// ------------------------------------------------------------------ 错误翻译

/// `ApiError` → 工具错误。
///
/// **先看状态码**：路由层对"不存在 / 不属于当前用户"用的是两种形状（`NotFound`
/// 与 `Structured{404}`，后者带对象 detail），按变体匹配会漏掉一半。状态码是
/// HTTP 面已经收敛好的唯一分类，工具直接沿用。
fn map_api(err: &ApiError) -> AgentToolError {
    let message = err.to_string();
    match err.status().as_u16() {
        // 不区分"不存在"与"无权"：不泄露存在性。
        404 => AgentToolError::NotOwned("线程 / 工作区不存在或不属于当前用户".to_owned()),
        401 | 403 => AgentToolError::Forbidden(message),
        400 | 422 => AgentToolError::InvalidArgs(message),
        429 | 500..=599 => AgentToolError::Unavailable(message),
        // 409（冲突）以及其余状态码：按"失败"回给模型，附原文。
        _ => AgentToolError::Failed(message),
    }
}

fn map_bot_store(err: roostbot_store::BotStoreError) -> AgentToolError {
    match err {
        roostbot_store::BotStoreError::NotFound(_) => {
            AgentToolError::NotFound("房间资源不存在".to_owned())
        }
        roostbot_store::BotStoreError::Conflict(message) => AgentToolError::Failed(message),
        // 其余变体（当前只有 Unavailable）一律按"服务不可用"回给模型。
        other @ roostbot_store::BotStoreError::Unavailable(_) => {
            AgentToolError::Unavailable(other.to_string())
        }
    }
}

fn map_bot(err: BotError) -> AgentToolError {
    match err {
        BotError::NotFound(_) => AgentToolError::NotOwned("房间不存在或不属于当前用户".to_owned()),
        BotError::Forbidden(_) => AgentToolError::Forbidden("无权访问该房间".to_owned()),
        BotError::BadRequest(_) => AgentToolError::InvalidArgs("房间参数非法".to_owned()),
        BotError::Conflict(_) => AgentToolError::Failed("房间状态冲突".to_owned()),
        BotError::Unavailable(_) => AgentToolError::Unavailable("房间服务暂不可用".to_owned()),
        BotError::Api(err) => map_api(&err),
    }
}

fn map_artifact(err: ArtifactError) -> AgentToolError {
    match err {
        ArtifactError::NotFound(_) | ArtifactError::ThreadNotFound => {
            AgentToolError::NotOwned("制品 / 线程不存在或不属于当前用户".to_owned())
        }
        ArtifactError::Forbidden => AgentToolError::Forbidden("无权发布该制品".to_owned()),
        ArtifactError::BadRequest(message)
        | ArtifactError::InvalidPath(message)
        | ArtifactError::Internal(message) => AgentToolError::InvalidArgs(message),
        ArtifactError::TooLarge { reason } => AgentToolError::InvalidArgs((*reason).to_owned()),
        // 锚点 / 投递去向被拒（issue #198）：模型拼错了参数，把原因原样回给它，
        // 它才好改一版重试（这类错误本来就是"工具参数非法"）。
        ArtifactError::InvalidAnchor(err) => AgentToolError::InvalidArgs(err.reason),
        ArtifactError::InvalidDelivery => {
            AgentToolError::InvalidArgs("delivery 只能是 note 或 queued".to_owned())
        }
        ArtifactError::CommentNotFound
        | ArtifactError::UserNotFound(_)
        | ArtifactError::GrantReadOnly
        | ArtifactError::GrantExpiry
        | ArtifactError::DestinationUnavailable
        | ArtifactError::InvalidAfter => AgentToolError::Failed("制品请求非法".to_owned()),
        ArtifactError::Api(err) => map_api(&err),
    }
}

fn map_store(err: roostbot_store::StoreError) -> AgentToolError {
    match err {
        roostbot_store::StoreError::NotFound(_) => {
            AgentToolError::NotFound("资源不存在".to_owned())
        }
        roostbot_store::StoreError::Conflict(message) => AgentToolError::Failed(message),
        other => AgentToolError::Unavailable(other.to_string()),
    }
}

// ------------------------------------------------------------ thread_status

#[derive(Debug)]
struct ApiThreadStatus {
    state: AppState,
}

#[async_trait::async_trait]
impl ThreadStatusService for ApiThreadStatus {
    async fn thread_status(
        &self,
        user_id: &str,
        thread_id: roostbot_core::ThreadId,
    ) -> Result<Value, AgentToolError> {
        let state = &self.state;
        let principal = principal(user_id);
        // 回合状态 / running run / item 数 / 已读游标：复用路由的 status 契约。
        let Json(mut status) = crate::routes::thread_lifecycle::get_status(
            State(state.clone()),
            principal,
            AxumPath(thread_id.to_string()),
        )
        .await
        .map_err(|err| map_api(&err))?;

        // 当前模型：线程设置是唯一事实（POST 起跑时写入）。
        let thread = state
            .stores
            .thread
            .load_thread(thread_id)
            .await
            .map_err(map_store)?;
        let model = thread
            .as_ref()
            .and_then(|thread| thread.settings.model.clone());

        // 待处理消息：收件箱里还没进入历史的条目。
        let pending = state
            .stores
            .inbox
            .list_pending(thread_id)
            .await
            .map_err(map_store)?;

        // 待触发的定时唤醒：让模型能回答"我之前排的唤醒还在不在"。
        let wakeups = state
            .stores
            .thread_meta
            .list_wakeups(thread_id, user_id)
            .await
            .map_err(|err| AgentToolError::Unavailable(err.to_string()))?;
        let pending_wakeups: Vec<Value> = wakeups
            .iter()
            .filter(|wakeup| wakeup.status == WakeupStatus::Pending)
            .map(|wakeup| {
                json!({
                    "id": wakeup.id.to_string(),
                    "fire_at": wakeup.fire_at,
                    "message": wakeup.prompt,
                })
            })
            .collect();

        // 上下文 token 估算：与压缩钩子同一套估算函数（不是计费口径）。
        let (history, turn_index) = crate::conversation::load_history(state, thread_id)
            .await
            .map_err(|err| map_api(&err))?;
        status["current_model"] = json!(model);
        status["context_tokens_estimated"] =
            json!(roostbot_compaction::estimate_messages_tokens(&history));
        status["turn_index"] = json!(turn_index);
        status["pending_messages"] = json!(pending.len());
        status["pending_wakeups"] = json!(pending_wakeups);
        Ok(status)
    }

    async fn schedule_wakeup(
        &self,
        user_id: &str,
        thread_id: roostbot_core::ThreadId,
        fire_at: chrono::DateTime<Utc>,
        message: &str,
    ) -> Result<Value, AgentToolError> {
        let principal = principal(user_id);
        crate::routes::thread_lifecycle::owned_thread_id(&self.state, &principal, &thread_id)
            .await
            .map_err(|err| map_api(&err))?;

        let wakeup = self
            .state
            .stores
            .thread_meta
            .arm_wakeup(NewWakeup {
                id: Uuid::now_v7(),
                thread_id,
                user_id: user_id.to_owned(),
                // 统一存 UTC（RFC 3339，Z）：到点判定只比较时刻，不涉及时区。
                fire_at: fire_at.to_rfc3339_opts(SecondsFormat::Millis, true),
                prompt: message.to_owned(),
            })
            .await
            .map_err(|err| AgentToolError::Unavailable(err.to_string()))?;

        Ok(json!({
            "id": wakeup.id.to_string(),
            "fire_at": wakeup.fire_at,
            "message": wakeup.prompt,
            "status": wakeup.status.as_str(),
        }))
    }
}

// ------------------------------------------------------------- knowledge

#[derive(Debug)]
struct ApiKnowledge {
    state: AppState,
}

/// `to` → Obsidian 双链目标：去掉 `knowledge/` 前缀、首尾斜杠与 `.md` 后缀。
fn wikilink_target(path: &str) -> String {
    let path = path.trim().trim_matches('/');
    let path = path.strip_prefix("knowledge/").unwrap_or(path);
    let path = path.trim_matches('/');
    path.strip_suffix(".md").unwrap_or(path).to_owned()
}

#[async_trait::async_trait]
impl KnowledgeService for ApiKnowledge {
    async fn list_notes(
        &self,
        user_id: &str,
        path: Option<&str>,
        depth: u32,
    ) -> Result<Value, AgentToolError> {
        let Json(value) = list_notes(
            State(self.state.clone()),
            principal(user_id),
            Query(crate::routes::knowledge::ListQuery {
                path: path.map(str::to_owned),
                depth: Some(depth),
                // agent 工具没有"文件夹/分页"概念：不过滤、不截断。
                folder: None,
                limit: None,
            }),
        )
        .await
        .map_err(|err| map_api(&err))?;
        Ok(value)
    }

    async fn read_note(&self, user_id: &str, path: &str) -> Result<Value, AgentToolError> {
        let Json(value) = get_note(
            State(self.state.clone()),
            principal(user_id),
            AxumPath(path.to_owned()),
        )
        .await
        .map_err(|err| map_api(&err))?;
        Ok(value)
    }

    async fn write_note(
        &self,
        user_id: &str,
        path: &str,
        content: &str,
    ) -> Result<Value, AgentToolError> {
        let principal = principal(user_id);
        let workspace = ensure_home_workspace(&self.state, &principal)
            .await
            .map_err(|err| map_api(&err))?;
        let target = knowledge_path(path);
        // 复用文件写入接口：同一套路径校验 + 工作区变更事件（UI 能刷新）。
        let Json(written) = crate::routes::files::write_file(
            State(self.state.clone()),
            principal.clone(),
            AxumPath(workspace.id.to_string()),
            Json(crate::routes::files::WriteBody {
                path: target,
                content: content.to_owned(),
                create_dirs: true,
            }),
        )
        .await
        .map_err(|err| map_api(&err))?;

        // 索引是派生视图：重建失败不能把已经落盘的笔记判成失败。
        let index = match crate::knowledge_index::rebuild(&self.state, &principal).await {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(path, error = ?err, "重建 knowledge/index.md 失败");
                json!({ "path": crate::knowledge_index::INDEX_PATH, "updated": false, "error": err.to_string() })
            }
        };
        Ok(json!({
            "root": "knowledge",
            "path": path.trim().trim_matches('/'),
            "size_bytes": written["size_bytes"].clone(),
            "index": index,
        }))
    }

    async fn link_notes(
        &self,
        user_id: &str,
        from: &str,
        to: &str,
    ) -> Result<Value, AgentToolError> {
        let principal = principal(user_id);
        let workspace = ensure_home_workspace(&self.state, &principal)
            .await
            .map_err(|err| map_api(&err))?;
        let fs = workspace_backend(&self.state, &workspace).map_err(|err| map_api(&err))?;
        let from = from.trim().trim_matches('/');
        let target = wikilink_target(to);
        if target.is_empty() {
            return Err(AgentToolError::InvalidArgs("to 不能为空".to_owned()));
        }
        let content = fs
            .read_whole_file(&knowledge_path(from))
            .await
            .map_err(map_file_error)
            .map_err(|err| map_api(&err))?;
        // 已有同目标链接（任意别名）就不再追加。
        let marker = format!("[[{target}");
        let changed = !content.contains(&marker);
        if changed {
            let mut updated = content.trim_end_matches(['\n', '\r']).to_owned();
            updated.push_str(&format!("\n\n[[{target}]]\n"));
            self.write_note(user_id, from, &updated).await?;
        }
        Ok(json!({
            "from": from,
            "to": to.trim(),
            "link": format!("[[{target}]]"),
            "changed": changed,
        }))
    }

    async fn related(
        &self,
        user_id: &str,
        symbol: Option<&str>,
        sector: Option<&str>,
        limit: usize,
    ) -> Result<Value, AgentToolError> {
        let Json(value) = crate::routes::knowledge::related(
            State(self.state.clone()),
            principal(user_id),
            Query(RelatedQuery {
                symbol: symbol.map(str::to_owned),
                sector: sector.map(str::to_owned),
                limit: Some(limit),
            }),
        )
        .await
        .map_err(|err| map_api(&err))?;
        Ok(value)
    }

    async fn search(
        &self,
        user_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Value, AgentToolError> {
        let Json(value) = search_knowledge(
            State(self.state.clone()),
            principal(user_id),
            Query(SearchQuery {
                q: query.to_owned(),
                limit: Some(limit),
                symbol: None,
                sector: None,
            }),
        )
        .await
        .map_err(|err| map_api(&err))?;
        Ok(value)
    }
}

// ------------------------------------------------------------------ rooms

#[derive(Debug)]
struct ApiRooms {
    state: AppState,
}

impl ApiRooms {
    /// 当前线程所属的房间。房间归属由 `BotStore::list_rooms` 的存储层过滤保证
    /// （owner 本人，或拥有房间里任一活 bot）。
    async fn my_room(
        &self,
        user_id: &str,
        thread_id: roostbot_core::ThreadId,
    ) -> Result<Room, AgentToolError> {
        let rooms = self
            .state
            .stores
            .bots
            .list_rooms(user_id, 200)
            .await
            .map_err(map_bot_store)?;
        rooms
            .into_iter()
            .find(|room| room.thread_id == thread_id)
            .ok_or_else(|| {
                AgentToolError::NotOwned(
                    "当前线程不属于任何房间；房间工具需要在本房间的回合里调用".to_owned(),
                )
            })
    }

    /// `room_id` 必须是当前线程所属的房间：跨房间发帖没有可审计的回合来源
    /// （消息要绑定当前回合的 run）。
    fn ensure_current_room(room: &Room, requested: Option<&str>) -> Result<(), AgentToolError> {
        let Some(raw) = requested.map(str::trim).filter(|raw| !raw.is_empty()) else {
            return Ok(());
        };
        let parsed = Uuid::parse_str(raw)
            .map_err(|_| AgentToolError::InvalidArgs(format!("room_id 不是合法 UUID: {raw:?}")))?;
        if parsed == room.id {
            Ok(())
        } else {
            Err(AgentToolError::NotOwned(format!(
                "只能在当前线程所属的房间发消息（当前房间 {}）；跨房间发帖没有可审计的回合来源",
                room.id
            )))
        }
    }
}

#[async_trait::async_trait]
impl RoomService for ApiRooms {
    async fn list_rooms(&self, user_id: &str) -> Result<Value, AgentToolError> {
        let Json(value) = crate::routes::rooms::list_rooms(
            State(self.state.clone()),
            principal(user_id),
            Query(RoomListQuery {
                limit: Some(50),
                workspace_id: None,
            }),
        )
        .await
        .map_err(map_bot)?;
        Ok(value)
    }

    async fn read_room(
        &self,
        user_id: &str,
        thread_id: roostbot_core::ThreadId,
        room_id: Option<&str>,
        limit: usize,
    ) -> Result<Value, AgentToolError> {
        let principal = principal(user_id);
        let room_id = match room_id.map(str::trim).filter(|raw| !raw.is_empty()) {
            Some(raw) => {
                // 显式房间：归属校验交给路由（owner 或成员；否则 403/404）。
                raw.to_owned()
            }
            None => self.my_room(user_id, thread_id).await?.id.to_string(),
        };
        let Json(room) = crate::routes::rooms::get_room(
            State(self.state.clone()),
            principal.clone(),
            AxumPath(room_id),
        )
        .await
        .map_err(map_bot)?;
        let room = serde_json::to_value(room).unwrap_or(Value::Null);
        let resolved = room["room_id"]
            .as_str()
            .ok_or_else(|| AgentToolError::Failed("房间响应缺少 room_id".to_owned()))?
            .to_owned();
        let Json(log) = crate::routes::rooms::get_room_log(
            State(self.state.clone()),
            principal,
            AxumPath(resolved),
            Query(LogQuery {
                since_seq: None,
                limit: Some(limit),
            }),
        )
        .await
        .map_err(map_bot)?;
        Ok(json!({
            "room": room,
            "entries": log["entries"].clone(),
            "latest_seq": log["latest_seq"].clone(),
        }))
    }

    async fn post_to_room(
        &self,
        user_id: &str,
        thread_id: roostbot_core::ThreadId,
        run_id: roostbot_core::RunId,
        turn_id: Option<roostbot_core::TurnId>,
        room_id: Option<&str>,
        content: &str,
    ) -> Result<Value, AgentToolError> {
        let room = self.my_room(user_id, thread_id).await?;
        Self::ensure_current_room(&room, room_id)?;

        // 消息绑定**当前回合**：`run_id` / `turn_id` 来自工具调用上下文，
        // 房间日志的 sender 由 `room_rounds` 按 turn 投影出来，来源可审计。
        let turn_id = turn_id.unwrap_or_else(roostbot_core::TurnId::now);
        let item = Item {
            seq: None,
            id: ItemId::now(),
            turn_id,
            status: ItemStatus::Completed,
            kind: ItemKind::AgentMessage {
                text: content.to_owned(),
            },
        };
        let item_id = item.id;
        self.state
            .stores
            .thread
            .append(room.thread_id, ThreadEvent::ItemUpserted { run_id, item })
            .await
            .map_err(map_store)?;

        // 变更流：房间日志没有 SSE 增量通道，UI 靠工作区事件流刷新。
        if let Some(workspace_id) = thread_workspace(&self.state, room.thread_id).await {
            record_event(
                &self.state,
                workspace_id,
                "room_message",
                json!({
                    "room_id": room.id.to_string(),
                    "thread_id": room.thread_id.to_string(),
                    "item_id": item_id.to_string(),
                    "run_id": run_id.to_string(),
                    "turn_id": turn_id.to_string(),
                }),
            )
            .await;
        }

        // 回读 seq（日志行按 seq 增量读；让模型能说"发在第几条"）。
        let seq = self
            .state
            .stores
            .thread
            .load_tail(room.thread_id, 5)
            .await
            .map_err(map_store)?
            .items
            .iter()
            .find(|stored| stored.id == item_id)
            .and_then(|stored| stored.seq);

        Ok(json!({
            "room_id": room.id.to_string(),
            "thread_id": room.thread_id.to_string(),
            "item_id": item_id.to_string(),
            "run_id": run_id.to_string(),
            "turn_id": turn_id.to_string(),
            "seq": seq,
        }))
    }
}

// --------------------------------------------------------------- artifacts

#[derive(Debug)]
struct ApiArtifacts {
    state: AppState,
}

impl ApiArtifacts {
    /// 解析当前线程的工作区（归属校验在 `workspace_for` 里）。
    async fn thread_workspace(
        &self,
        principal: &Principal,
        thread_id: roostbot_core::ThreadId,
    ) -> Result<(roostbot_core::WorkspaceId, Workspace), AgentToolError> {
        crate::routes::thread_lifecycle::owned_thread_id(&self.state, principal, &thread_id)
            .await
            .map_err(|err| map_api(&err))?;
        let thread = self
            .state
            .stores
            .thread
            .load_thread(thread_id)
            .await
            .map_err(map_store)?
            .ok_or_else(|| AgentToolError::NotOwned("线程不存在或不属于当前用户".to_owned()))?;
        let workspace = workspace_for(&self.state, principal, &thread.workspace_id.to_string())
            .await
            .map_err(|err| map_api(&err))?;
        Ok((thread.workspace_id, workspace))
    }
}

#[async_trait::async_trait]
impl ArtifactService for ApiArtifacts {
    #[allow(clippy::too_many_arguments)]
    async fn publish(
        &self,
        user_id: &str,
        thread_id: roostbot_core::ThreadId,
        path: &str,
        name: Option<&str>,
        title: Option<&str>,
        label: Option<&str>,
        workspace_id: Option<&str>,
    ) -> Result<Value, AgentToolError> {
        let principal = principal(user_id);
        let (thread_workspace_id, workspace) = self.thread_workspace(&principal, thread_id).await?;

        // 显式指定别的工作区 = 跨工作区发布：工具只负责发起审批，不执行。
        if let Some(raw) = workspace_id.map(str::trim).filter(|raw| !raw.is_empty()) {
            let requested = Uuid::parse_str(raw).map_err(|_| {
                AgentToolError::InvalidArgs(format!("workspace_id 不是合法 UUID: {raw:?}"))
            })?;
            if requested != thread_workspace_id.as_uuid() {
                return Err(AgentToolError::ApprovalRequired(
                    "发布目标是另一个工作区，需要人工审批".to_owned(),
                ));
            }
        }

        let view = crate::routes::artifacts::publish_workspace_path(
            &self.state,
            &principal,
            &workspace,
            path,
            title.map(str::to_owned),
            label.map(str::to_owned),
            name,
            // 生成该制品的线程 = 这条 agent 线程（issue #239 的 creator 目标）。
            Some(thread_id),
        )
        .await
        .map_err(map_artifact)?;
        Ok(serde_json::to_value(view).unwrap_or(Value::Null))
    }
}

// ---------------------------------------------------------------- preview

/// 沙箱端口预览的适配层。
///
/// **复用** `routes::sandbox::preview_url` 的那条链：`control::require` →
/// `provider.preview()` → `handle_for` → `PreviewProvider::preview_url`。
/// 端口校验、provider 不支持时"不伪造 URL"的语义都在同一条路径上，工具与
/// HTTP 面因此不会讲两套话（`POST …/sandbox/preview-url` 与 `get_preview_url`
/// 对同一个端口给同一个结论）。
#[derive(Debug)]
pub(crate) struct ApiPreview {
    state: AppState,
}

impl ApiPreview {
    /// 装配用：`conversation.rs` 每回合造一个（只持有 `AppState` 句柄，很轻）。
    pub(crate) fn new(state: AppState) -> Self {
        Self { state }
    }
}

/// 本部署的预览能力；不支持时返回 `None`，调用方据此**不注册** `get_preview_url`。
///
/// 判据是 provider 是否声明了 `preview()`（docker 有、daytona / local 当前都是
/// `None`），而不是"这个端口有没有映射"——后者是调用时的事实，前者是部署的能力。
/// 注册一个必然失败的工具只会让模型反复重试，所以这里就把能力问清楚。
pub(crate) fn preview_service(state: &AppState) -> Option<Arc<dyn roostbot_tools::PreviewService>> {
    let provider = crate::sandbox::require(state).ok()?;
    provider.preview()?;
    Some(Arc::new(ApiPreview::new(state.clone())))
}

#[async_trait::async_trait]
impl roostbot_tools::PreviewService for ApiPreview {
    async fn preview_url(
        &self,
        user_id: &str,
        thread_id: roostbot_core::ThreadId,
        port: u16,
    ) -> Result<Option<roostbot_tools::PreviewUrl>, AgentToolError> {
        if port == 0 {
            return Err(AgentToolError::InvalidArgs(
                "port 必须是 1..=65535".to_owned(),
            ));
        }
        // 归属：这条线程必须是当前用户的（别人的资源按"不存在"回，不泄露存在性）。
        let principal = principal(user_id);
        crate::routes::thread_lifecycle::owned_thread_id(&self.state, &principal, &thread_id)
            .await
            .map_err(|err| map_api(&err))?;
        let Some(thread) = self
            .state
            .stores
            .thread
            .load_thread(thread_id)
            .await
            .map_err(map_store)?
        else {
            return Err(AgentToolError::NotOwned(
                "线程不存在或不属于当前用户".to_owned(),
            ));
        };
        let workspace_id = thread.workspace_id;

        // 没有沙箱 provider（`ROOSTBOT_SANDBOX_PROVIDER` 未设）= 本部署不支持预览。
        // 这不是错误，是能力缺失：`Ok(None)` 让工具回一句能照做的话。
        let Ok(provider) = crate::sandbox::require(&self.state) else {
            return Ok(None);
        };
        let Some(preview) = provider.preview() else {
            return Ok(None);
        };
        let handle = provider.handle_for(&workspace_id.to_string());
        match preview.preview_url(&handle, port).await {
            Ok(Some(url)) => Ok(Some(roostbot_tools::PreviewUrl {
                url: url.url,
                expires_at: url.expires_at,
            })),
            // provider 支持预览，但这台机器 / 这个端口没有映射：同样是"不支持"。
            Ok(None) => Ok(None),
            Err(err) => Err(AgentToolError::Failed(err.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use roostbot_agent::ToolRegistry;
    use roostbot_core::{Env, RunId, Settings, ThreadId, TurnId, WorkspaceId};
    use roostbot_protocol::item::{ItemKind, Thread, ThreadSettings};
    use roostbot_store::Room;
    use roostbot_tools::{
        AgentToolError, AgentToolGates, ArtifactService, KnowledgeService, RoomService,
        ThreadStatusService, with_agent_tools,
    };
    use uuid::Uuid;

    use super::*;

    fn test_settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            // 每个 AppState 一个独立 data_dir：home 目录名固定，共用会串味。
            data_dir: std::env::temp_dir()
                .join(format!("roostbot-agent-tools-tests-{}", Uuid::now_v7())),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn state() -> AppState {
        AppState::builder(test_settings(), None)
            // 制品快照写内存：测试不落 `./data/artifacts`。
            .with_artifact_blobs(std::sync::Arc::new(crate::artifacts::FakeBlobs::new()))
            .build()
    }

    async fn home_workspace(state: &AppState, user: &str) -> Workspace {
        ensure_home_workspace(state, &principal(user))
            .await
            .expect("home 工作区")
    }

    async fn thread_for(state: &AppState, user: &str, workspace_id: WorkspaceId) -> Thread {
        let thread = Thread {
            id: ThreadId::now(),
            workspace_id,
            title: Some("测试线程".to_owned()),
            parent_thread_id: None,
            bot_id: None,
            settings: ThreadSettings {
                model: Some("test-model".to_owned()),
                ..ThreadSettings::default()
            },
            updated_at: String::new(),
        };
        state
            .stores
            .thread
            .create(thread.clone(), user)
            .await
            .expect("建线程");
        thread
    }

    async fn room_for(state: &AppState, owner: &str, thread_id: ThreadId) -> Room {
        let room = Room {
            id: Uuid::now_v7(),
            owner_id: owner.to_owned(),
            name: "团队".to_owned(),
            thread_id,
            created_at: String::new(),
            updated_at: String::new(),
        };
        state
            .stores
            .bots
            .create_room(room.clone(), &[])
            .await
            .expect("建房间");
        room
    }

    // ---------------------------------------------------- 归属

    #[tokio::test]
    async fn foreign_thread_is_not_owned() {
        let state = state();
        let workspace = home_workspace(&state, "user-bob").await;
        let foreign = thread_for(&state, "user-bob", workspace.id).await;

        let status = ApiThreadStatus {
            state: state.clone(),
        };
        let error = status
            .thread_status("user-alice", foreign.id)
            .await
            .unwrap_err();
        assert!(matches!(error, AgentToolError::NotOwned(_)), "{error:?}");

        let wakeup = status
            .schedule_wakeup(
                "user-alice",
                foreign.id,
                Utc::now() + TimeDelta::hours(1),
                "不该写进去",
            )
            .await
            .unwrap_err();
        assert!(matches!(wakeup, AgentToolError::NotOwned(_)), "{wakeup:?}");
        // 别人的线程上什么都没写。
        assert!(
            state
                .stores
                .thread_meta
                .list_wakeups(foreign.id, "user-bob")
                .await
                .expect("读唤醒")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn deps_skip_tools_without_owner() {
        let state = state();
        // 不存在的线程：owner 读不到 → 只有 update_plan。
        let deps = deps(&state, ThreadId::now()).await;
        let registry = with_agent_tools(ToolRegistry::new(), deps);
        assert!(registry.get("update_plan").is_some());
        assert!(registry.get("thread_status").is_none());
        assert!(registry.get("publish_artifact").is_none());
    }

    #[tokio::test]
    async fn deps_registers_core_tools() {
        let state = state();
        let workspace = home_workspace(&state, "user-alice").await;
        let thread = thread_for(&state, "user-alice", workspace.id).await;
        let deps = deps(&state, thread.id)
            .await
            .with_gates(AgentToolGates::all());
        let registry = with_agent_tools(ToolRegistry::new(), deps);
        for name in [
            "update_plan",
            "thread_status",
            "schedule_wakeup",
            "list_knowledge_notes",
            "read_knowledge_note",
            "write_knowledge_note",
            "search_knowledge_base",
            "link_knowledge_notes",
            "find_related_notes",
            "list_rooms",
            "read_room",
            "post_to_room",
            "publish_artifact",
        ] {
            assert!(registry.get(name).is_some(), "{name} 应已注册");
        }
    }

    // ------------------------------------------------ thread_status / wakeup

    #[tokio::test]
    async fn thread_status_reports_model_and_pending() {
        let state = state();
        let workspace = home_workspace(&state, "user-alice").await;
        let thread = thread_for(&state, "user-alice", workspace.id).await;
        let status = ApiThreadStatus {
            state: state.clone(),
        }
        .thread_status("user-alice", thread.id)
        .await
        .expect("读状态");
        assert_eq!(status["status"], "idle");
        assert_eq!(status["current_model"], "test-model");
        assert_eq!(status["pending_messages"], 0);
        assert_eq!(status["pending_wakeups"], serde_json::json!([]));
        assert!(status["context_tokens_estimated"].is_number());
        assert!(status["item_count"].is_number());
    }

    #[tokio::test]
    async fn schedule_wakeup_lands_in_store() {
        let state = state();
        let workspace = home_workspace(&state, "user-alice").await;
        let thread = thread_for(&state, "user-alice", workspace.id).await;
        let fire_at = Utc::now() + TimeDelta::minutes(30);
        let value = ApiThreadStatus {
            state: state.clone(),
        }
        .schedule_wakeup("user-alice", thread.id, fire_at, "开盘前看一眼")
        .await
        .expect("排唤醒");
        let id = Uuid::parse_str(value["id"].as_str().expect("id")).expect("uuid");

        let wakeups = state
            .stores
            .thread_meta
            .list_wakeups(thread.id, "user-alice")
            .await
            .expect("读唤醒");
        assert_eq!(wakeups.len(), 1);
        assert_eq!(wakeups[0].id, id);
        assert_eq!(wakeups[0].status, WakeupStatus::Pending);
        assert_eq!(wakeups[0].prompt, "开盘前看一眼");

        // 状态里能看到这条待触发唤醒。
        let status = ApiThreadStatus {
            state: state.clone(),
        }
        .thread_status("user-alice", thread.id)
        .await
        .expect("读状态");
        assert_eq!(status["pending_wakeups"][0]["id"], id.to_string());
    }

    // ------------------------------------------------------- knowledge

    #[tokio::test]
    async fn knowledge_write_read_list_search_and_event() {
        let state = state();
        let workspace = home_workspace(&state, "user-alice").await;
        let service = ApiKnowledge {
            state: state.clone(),
        };

        let written = service
            .write_note("user-alice", "guide.md", "# 指南\n\n先看财报。")
            .await
            .expect("写笔记");
        assert_eq!(written["path"], "guide.md");
        assert_eq!(written["root"], "knowledge");
        let path = state.workspace_root(&workspace).join("knowledge/guide.md");
        assert_eq!(
            std::fs::read_to_string(&path).expect("笔记落盘"),
            "# 指南\n\n先看财报。"
        );

        // 变更流：工作区事件流里有一条 write（与 /files/write 同一个写入点）。
        let events = state
            .stores
            .files_meta
            .list_events(workspace.id, 0, 10)
            .await
            .expect("读事件");
        assert!(
            events.iter().any(|event| event.kind == "write"),
            "{events:?}"
        );

        let read = service
            .read_note("user-alice", "guide.md")
            .await
            .expect("读笔记");
        assert!(
            read["content"]
                .as_str()
                .unwrap_or_default()
                .contains("财报")
        );

        let listing = service
            .list_notes("user-alice", None, 2)
            .await
            .expect("列笔记");
        assert!(
            listing["entries"]
                .as_array()
                .expect("entries")
                .iter()
                .any(|entry| entry["path"] == "guide.md"),
            "guide.md 应在列表里（索引文件也会出现）"
        );

        let found = service
            .search("user-alice", "财报", 10)
            .await
            .expect("搜笔记");
        assert_eq!(found["items"][0]["path"], "guide.md");

        // 结构化笔记 → related 能按 symbols 找到；写完后 index.md 同步更新。
        service
            .write_note(
                "user-alice",
                "entities/600519-贵州茅台.md",
                "---\ntitle: 贵州茅台\ntype: entity\nsymbols: [600519.SH]\nsectors: [白酒]\n---\n\n# 贵州茅台\n\n护城河来自品牌。\n",
            )
            .await
            .expect("写实体笔记");
        let related = service
            .related("user-alice", Some("600519.SH"), None, 10)
            .await
            .expect("查相关笔记");
        assert_eq!(related["items"][0]["path"], "entities/600519-贵州茅台.md");

        // 反写双链：正文末尾出现 [[entities/600519-贵州茅台]]。
        let linked = service
            .link_notes("user-alice", "guide.md", "entities/600519-贵州茅台.md")
            .await
            .expect("建双链");
        assert_eq!(linked["changed"], true);
        let guide =
            std::fs::read_to_string(state.workspace_root(&workspace).join("knowledge/guide.md"))
                .expect("读笔记");
        assert!(
            guide.contains("[[entities/600519-贵州茅台]]"),
            "双链应写进正文：{guide}"
        );
        // 幂等：第二次不再追加。
        let again = service
            .link_notes("user-alice", "guide.md", "entities/600519-贵州茅台")
            .await
            .expect("重复建链");
        assert_eq!(again["changed"], false);

        let index =
            std::fs::read_to_string(state.workspace_root(&workspace).join("knowledge/index.md"))
                .expect("索引落盘");
        assert!(index.contains("## entity (1)"), "{index}");
        assert!(
            index.contains("- [[entities/600519-贵州茅台|贵州茅台]]"),
            "{index}"
        );
        assert!(index.contains("## note (1)"), "{index}");
    }

    // ----------------------------------------------------------- rooms

    #[tokio::test]
    async fn post_to_room_binds_run_and_writes_change_event() {
        let state = state();
        let workspace = home_workspace(&state, "user-alice").await;
        let thread = thread_for(&state, "user-alice", workspace.id).await;
        let room = room_for(&state, "user-alice", thread.id).await;
        let run_id = RunId::now();
        let turn_id = TurnId::now();

        let value = ApiRooms {
            state: state.clone(),
        }
        .post_to_room(
            "user-alice",
            thread.id,
            run_id,
            Some(turn_id),
            None,
            "记一条",
        )
        .await
        .expect("发帖");
        assert_eq!(value["room_id"], room.id.to_string());
        assert_eq!(value["run_id"], run_id.to_string());

        let stored = state.stores.thread.load(thread.id).await.expect("读线程");
        let item = stored
            .items
            .iter()
            .find(|item| matches!(item.kind, ItemKind::AgentMessage { .. }))
            .expect("房间里有这条消息");
        assert_eq!(item.turn_id, turn_id, "消息绑定当前回合");
        assert!(matches!(
            &item.kind,
            ItemKind::AgentMessage { text } if text == "记一条"
        ));

        // 变更流：工作区事件流里有一条 room_message。
        let events = state
            .stores
            .files_meta
            .list_events(workspace.id, 0, 10)
            .await
            .expect("读事件");
        assert!(
            events.iter().any(|event| event.kind == "room_message"),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn post_to_room_refuses_other_room_and_foreign_thread() {
        let state = state();
        let workspace = home_workspace(&state, "user-alice").await;
        let thread = thread_for(&state, "user-alice", workspace.id).await;
        let _room = room_for(&state, "user-alice", thread.id).await;
        let other = room_for(&state, "user-alice", ThreadId::now()).await;

        let error = ApiRooms {
            state: state.clone(),
        }
        .post_to_room(
            "user-alice",
            thread.id,
            RunId::now(),
            None,
            Some(&other.id.to_string()),
            "跨房间",
        )
        .await
        .unwrap_err();
        assert!(matches!(error, AgentToolError::NotOwned(_)), "{error:?}");

        // 别人的房间不在 alice 的 `list_rooms` 里 → 同样按"不属于"回。
        let bob_workspace = home_workspace(&state, "user-bob").await;
        let bob_thread = thread_for(&state, "user-bob", bob_workspace.id).await;
        let _bob_room = room_for(&state, "user-bob", bob_thread.id).await;
        let error = ApiRooms {
            state: state.clone(),
        }
        .post_to_room(
            "user-alice",
            bob_thread.id,
            RunId::now(),
            None,
            None,
            "越界",
        )
        .await
        .unwrap_err();
        assert!(matches!(error, AgentToolError::NotOwned(_)), "{error:?}");
    }

    #[tokio::test]
    async fn list_and_read_room_reuse_route_contract() {
        let state = state();
        let workspace = home_workspace(&state, "user-alice").await;
        let thread = thread_for(&state, "user-alice", workspace.id).await;
        let room = room_for(&state, "user-alice", thread.id).await;
        let service = ApiRooms {
            state: state.clone(),
        };

        let rooms = service.list_rooms("user-alice").await.expect("列房间");
        assert_eq!(rooms["rooms"][0]["room_id"], room.id.to_string());

        service
            .post_to_room("user-alice", thread.id, RunId::now(), None, None, "你好")
            .await
            .expect("发帖");
        let log = service
            .read_room("user-alice", thread.id, None, 10)
            .await
            .expect("读日志");
        assert_eq!(log["room"]["room_id"], room.id.to_string());
        assert_eq!(log["entries"][0]["content"], "你好");
    }

    // -------------------------------------------------------- artifacts

    #[tokio::test]
    async fn publish_artifact_inside_workspace() {
        let state = state();
        let workspace = home_workspace(&state, "user-alice").await;
        let thread = thread_for(&state, "user-alice", workspace.id).await;
        let root = state.workspace_root(&workspace);
        std::fs::create_dir_all(root.join("artifacts")).expect("建目录");
        std::fs::write(root.join("artifacts/report.html"), "<h1>周报</h1>").expect("写文件");

        let view = ApiArtifacts {
            state: state.clone(),
        }
        .publish(
            "user-alice",
            thread.id,
            "artifacts/report.html",
            None,
            Some("周报"),
            None,
            None,
        )
        .await
        .expect("发布");
        assert_eq!(view["latest_seq"], 1);
        assert_eq!(view["path"], "artifacts/report.html");
        assert!(view["code"].is_string(), "发布应生成分享码: {view}");
    }

    #[tokio::test]
    async fn publish_artifact_to_other_workspace_requests_approval() {
        let state = state();
        let workspace = home_workspace(&state, "user-alice").await;
        let thread = thread_for(&state, "user-alice", workspace.id).await;
        let other = home_workspace(&state, "user-bob").await;

        let error = ApiArtifacts {
            state: state.clone(),
        }
        .publish(
            "user-alice",
            thread.id,
            "artifacts/report.html",
            None,
            None,
            None,
            Some(&other.id.to_string()),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, AgentToolError::ApprovalRequired(_)),
            "{error:?}"
        );
    }
}
