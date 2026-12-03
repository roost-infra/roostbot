//! Bot / workspace / thread admin tools (dsalpha parity batch).
//!
//! These tools sit on top of the same store/route services as the HTTP surface;
//! they do not keep a second validation or persistence path. They are registered
//! only when the turn has a bot actor (see `bot_tools::attach`).

use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::extract::{Path, State};
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolSpec};
use roostbot_core::WorkspaceId;
use roostbot_protocol::workspace::WorkspaceAccess;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::Principal;
use crate::routes::dm::{self, SendBody};
use crate::routes::workspaces::{ensure_dir, ensure_dir_name_free, new_workspace};
use crate::state::AppState;
use crate::workspace_names::workspace_folder_name;
use roostbot_tools::BotActor;

pub const SEND_BOT_MESSAGE_TOOL: &str = "send_bot_message";
pub const LIST_ASSIGNMENTS_TOOL: &str = "list_assignments";
pub const REPLY_GUEST_MESSAGE_TOOL: &str = "reply_guest_message";
pub const READ_OWN_CHAT_TOOL: &str = "read_own_chat";
pub const MANAGE_WORKSPACES_TOOL: &str = "manage_workspaces";
pub const MANAGE_THREADS_TOOL: &str = "manage_threads";
pub const CREATE_ROOM_TOOL: &str = "create_room";
pub const TODO_WRITE_TOOL: &str = "TodoWrite";
pub const REPLY_TO_COMMENT_TOOL: &str = "reply_to_comment";
pub const WATCH_MARKET_TOOL: &str = "watch_market";

pub(crate) fn attach(
    registry: roostbot_agent::ToolRegistry,
    state: &AppState,
    actor: &BotActor,
) -> roostbot_agent::ToolRegistry {
    let state = state.clone();
    registry.register(Arc::new(SendBotMessage {
        state: state.clone(),
        actor: actor.clone(),
    }));
    registry.register(Arc::new(ListAssignments {
        state: state.clone(),
        actor: actor.clone(),
    }));
    registry.register(Arc::new(ReplyGuestMessage {
        state: state.clone(),
        actor: actor.clone(),
    }));
    registry.register(Arc::new(ReadOwnChat {
        state: state.clone(),
        actor: actor.clone(),
    }));
    registry.register(Arc::new(ManageWorkspaces {
        state: state.clone(),
        actor: actor.clone(),
    }));
    registry.register(Arc::new(ManageThreads {
        state: state.clone(),
        actor: actor.clone(),
    }));
    registry.register(Arc::new(CreateRoom {
        state: state.clone(),
        actor: actor.clone(),
    }));
    registry.register(Arc::new(TodoWrite));
    registry.register(Arc::new(ReplyToComment {
        state: state.clone(),
        actor: actor.clone(),
    }));
    registry.register(Arc::new(WatchMarket {
        state,
        actor: actor.clone(),
    }));
    registry
}

fn out(value: Value, preview: impl Into<String>) -> ToolOutput {
    ToolOutput {
        content: value.to_string(),
        preview: preview.into(),
        events: Vec::new(),
        artifact: None,
    }
}

fn map_bot_error(err: crate::error::bot::BotError) -> ToolError {
    use axum::http::StatusCode;
    let status = err.status();
    let code = err
        .detail_json()
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("bot_error")
        .to_owned();
    match status {
        StatusCode::BAD_REQUEST => ToolError::InvalidArgs(code.clone()),
        StatusCode::NOT_FOUND => ToolError::NotFound(code.clone()),
        StatusCode::FORBIDDEN => ToolError::Refused(code.clone()),
        StatusCode::CONFLICT => ToolError::Conflict(code.clone()),
        _ => ToolError::Failed(format!("bot service unavailable ({code})")),
    }
}

fn map_api_error(err: crate::error::ApiError) -> ToolError {
    ToolError::Failed(err.to_string())
}

// ------------------------------------------------------- send_bot_message

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SendBotMessageArgs {
    /// 目标 bot 的 name 或 id（来自 list_bots）。
    pub to: String,
    /// 正文，最多 20k 字符。
    pub content: String,
    /// message | request | reply | question | notice。
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Debug)]
struct SendBotMessage {
    state: AppState,
    actor: BotActor,
}

#[async_trait]
impl Tool for SendBotMessage {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<SendBotMessageArgs>(
            SEND_BOT_MESSAGE_TOOL,
            "给当前工作区里另一个 bot 发一条私信。先用 list_bots 找到目标；kind=request 表示这是一项交办。消息进入 DM 账本，目标在自己的会话里看到。",
        )
    }

    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let args: SendBotMessageArgs =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        let my = self
            .actor
            .bot_id
            .ok_or_else(|| ToolError::Refused("当前线程没有 bot 身份".to_owned()))?;
        let peer = crate::bots_service::resolve(
            &self.state,
            &self.actor.user_id,
            self.actor.workspace_id.map(|id| WorkspaceId::as_uuid(&id)),
            args.to.trim(),
        )
        .await
        .map_err(map_bot_error)?
        .ok_or_else(|| ToolError::NotFound(format!("没有找到 bot: {}", args.to)))?;
        let result = dm::send_message(
            State(self.state.clone()),
            Principal::new(self.actor.user_id.clone()),
            Path(peer.id.to_string()),
            Json(SendBody {
                bot_id: my.as_uuid().to_string(),
                content: args.content,
                kind: args.kind,
            }),
        )
        .await
        .map_err(map_bot_error)?;
        Ok(out(result.0, format!("已发送给 {}", peer.name)))
    }
}

// ----------------------------------------------------- list_assignments

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListAssignmentsArgs {
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug)]
struct ListAssignments {
    state: AppState,
    actor: BotActor,
}

#[async_trait]
impl Tool for ListAssignments {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ListAssignmentsArgs>(
            LIST_ASSIGNMENTS_TOOL,
            "列出你与其它 bot 之间最近的交办 / 请求消息（DM request/reply/question）。用来确认谁在等你的答复。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let args: ListAssignmentsArgs =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        let my = self
            .actor
            .bot_id
            .ok_or_else(|| ToolError::Refused("当前线程没有 bot 身份".to_owned()))?;
        let limit = args.limit.unwrap_or(30).clamp(1, 100) as usize;
        let messages = self
            .state
            .stores
            .bots
            .list_messages_for_user(&self.actor.user_id, 200)
            .await
            .map_err(|e| ToolError::Failed(format!("读 DM 账本失败: {e}")))?;
        let rows: Vec<Value> = messages
            .into_iter()
            .filter(|m| {
                (m.from_bot_id == my.as_uuid() || m.to_bot_id == my.as_uuid())
                    && matches!(m.kind.as_str(), "request" | "reply" | "question")
            })
            .take(limit)
            .map(|m| {
                json!({
                    "message_id": m.id,
                    "from_bot_id": m.from_bot_id,
                    "to_bot_id": m.to_bot_id,
                    "kind": m.kind,
                    "status": m.status,
                    "content": m.content,
                    "created_at": m.created_at,
                })
            })
            .collect();
        Ok(out(
            json!({"assignments": rows, "count": rows.len()}),
            format!("{} 条交办消息", rows.len()),
        ))
    }
}

// --------------------------------------------------- reply_guest_message

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReplyGuestMessageArgs {
    /// 收到的 DM message_id。
    pub message_id: String,
    pub content: String,
    #[serde(default)]
    pub kind: Option<String>,
}

#[derive(Debug)]
struct ReplyGuestMessage {
    state: AppState,
    actor: BotActor,
}

#[async_trait]
impl Tool for ReplyGuestMessage {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ReplyGuestMessageArgs>(
            REPLY_GUEST_MESSAGE_TOOL,
            "回复一条发给你的跨 bot 私信。先收到消息（/bots/messages 或本工具所属线程），用 message_id 指回原消息；回复走同一 DM 账本。",
        )
    }

    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let args: ReplyGuestMessageArgs =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        let my = self
            .actor
            .bot_id
            .ok_or_else(|| ToolError::Refused("当前线程没有 bot 身份".to_owned()))?;
        let message_id = Uuid::parse_str(args.message_id.trim())
            .map_err(|_| ToolError::InvalidArgs("message_id 不是合法 UUID".to_owned()))?;
        let messages = self
            .state
            .stores
            .bots
            .list_messages_for_user(&self.actor.user_id, 500)
            .await
            .map_err(|e| ToolError::Failed(format!("读 DM 账本失败: {e}")))?;
        let original = messages
            .into_iter()
            .find(|m| m.id == message_id && m.to_bot_id == my.as_uuid())
            .ok_or_else(|| ToolError::NotFound("没有找到发给你的这条消息".to_owned()))?;
        let result = dm::send_message(
            State(self.state.clone()),
            Principal::new(self.actor.user_id.clone()),
            Path(original.from_bot_id.to_string()),
            Json(SendBody {
                bot_id: my.as_uuid().to_string(),
                content: args.content,
                kind: args.kind.or_else(|| Some("reply".to_owned())),
            }),
        )
        .await
        .map_err(map_bot_error)?;
        Ok(out(result.0, "已回复"))
    }
}

// --------------------------------------------------------- read_own_chat

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadOwnChatArgs {
    #[serde(default)]
    pub turns: Option<u32>,
}

#[derive(Debug)]
struct ReadOwnChat {
    state: AppState,
    actor: BotActor,
}

#[async_trait]
impl Tool for ReadOwnChat {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ReadOwnChatArgs>(
            READ_OWN_CHAT_TOOL,
            "读这个 bot 与用户最近几轮私聊的内容（来自 bot 的 primary_thread）。用来把私聊里已有的结论带进房间 / 交办。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let args: ReadOwnChatArgs =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        let turns = args.turns.unwrap_or(3).clamp(1, 10) as usize;
        let bot_id = self
            .actor
            .bot_id
            .ok_or_else(|| ToolError::Refused("当前线程没有 bot 身份".to_owned()))?;
        let bot = self
            .state
            .stores
            .bots
            .get_bot(bot_id.as_uuid())
            .await
            .map_err(|e| ToolError::Failed(format!("读 bot 失败: {e}")))?
            .ok_or_else(|| ToolError::NotFound("bot 已不存在".to_owned()))?;
        let Some(thread_id) = bot.primary_thread_id else {
            return Ok(out(json!({"text": "", "turns": 0}), "还没有私聊记录"));
        };
        let thread_id = roostbot_core::ThreadId::from_uuid(thread_id);
        let (messages, _) = crate::conversation::load_history(&self.state, thread_id)
            .await
            .map_err(map_api_error)?;
        let text = messages
            .iter()
            .rev()
            .take(turns * 4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|m| format!("[{:?}] {}", m.role, m.content))
            .collect::<Vec<_>>()
            .join("\n\n");
        Ok(out(
            json!({"thread_id": thread_id, "turns": turns, "text": text}),
            "已读取私聊",
        ))
    }
}

// ------------------------------------------------------- manage_workspaces

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ManageWorkspacesArgs {
    /// list | create | delete
    pub action: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
}

#[derive(Debug)]
struct ManageWorkspaces {
    state: AppState,
    actor: BotActor,
}

#[async_trait]
impl Tool for ManageWorkspaces {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ManageWorkspacesArgs>(
            MANAGE_WORKSPACES_TOOL,
            "列出 / 创建 / 删除当前用户的工作区。删除会移除元数据（不删文件），Home 不能删。",
        )
    }

    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let args: ManageWorkspacesArgs =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        match args.action.as_str() {
            "list" => {
                let rows = self
                    .state
                    .stores
                    .workspace
                    .list(&self.actor.user_id, 100)
                    .await
                    .map_err(|e| ToolError::Failed(e.to_string()))?;
                let items: Vec<Value> = rows
                    .iter()
                    .map(|w| json!({"workspace_id": w.id, "name": w.name, "dir_name": w.dir_name, "access": w.access}))
                    .collect();
                Ok(out(
                    json!({"workspaces": items, "count": items.len()}),
                    format!("{} 个工作区", items.len()),
                ))
            }
            "create" => {
                let name = args
                    .name
                    .as_deref()
                    .ok_or_else(|| ToolError::InvalidArgs("create 需要 name".to_owned()))?;
                let dir = workspace_folder_name(name)
                    .map_err(|e| ToolError::InvalidArgs(format!("{e:?}")))?;
                ensure_dir_name_free(&self.state, &self.actor.user_id, &dir, None)
                    .await
                    .map_err(map_api_error)?;
                let ws = new_workspace(
                    &self.state,
                    &self.actor.user_id,
                    name,
                    args.description,
                    WorkspaceAccess::default(),
                    dir,
                    None,
                );
                let root = self.state.workspace_root(&ws);
                ensure_dir(&root).map_err(map_api_error)?;
                let stored = self
                    .state
                    .stores
                    .workspace
                    .create(ws)
                    .await
                    .map_err(|e| ToolError::Failed(e.to_string()))?;
                Ok(out(
                    json!({"workspace_id": stored.id, "name": stored.name}),
                    "已创建工作区",
                ))
            }
            "delete" => {
                let id = args
                    .workspace_id
                    .as_deref()
                    .ok_or_else(|| ToolError::InvalidArgs("delete 需要 workspace_id".to_owned()))?;
                let id = Uuid::parse_str(id)
                    .map_err(|_| ToolError::InvalidArgs("workspace_id 不是 UUID".to_owned()))?;
                let deleted = self
                    .state
                    .stores
                    .workspace
                    .delete(WorkspaceId::from_uuid(id), &self.actor.user_id)
                    .await
                    .map_err(|e| ToolError::Failed(e.to_string()))?;
                if !deleted {
                    return Err(ToolError::NotFound("工作区不存在".to_owned()));
                }
                Ok(out(json!({"deleted": true}), "已删除工作区"))
            }
            other => Err(ToolError::InvalidArgs(format!("未知 action: {other}"))),
        }
    }
}

// ---------------------------------------------------------- manage_threads

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ManageThreadsArgs {
    /// list | stop | delete
    pub action: String,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug)]
struct ManageThreads {
    state: AppState,
    actor: BotActor,
}

#[async_trait]
impl Tool for ManageThreads {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ManageThreadsArgs>(
            MANAGE_THREADS_TOOL,
            "列出 / 停止 / 删除当前用户的会话线程。stop 是协作式取消；delete 是软删，运行中的线程会拒绝。",
        )
    }

    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let args: ManageThreadsArgs =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        match args.action.as_str() {
            "list" => {
                let workspace_id = args
                    .workspace_id
                    .as_deref()
                    .map(Uuid::parse_str)
                    .transpose()
                    .map_err(|_| ToolError::InvalidArgs("workspace_id 不是 UUID".to_owned()))?;
                let rows = self
                    .state
                    .stores
                    .thread
                    .list_page(
                        &self.actor.user_id,
                        args.limit.unwrap_or(50).clamp(1, 100) as usize,
                        None,
                        false,
                        workspace_id,
                    )
                    .await
                    .map_err(|e| ToolError::Failed(e.to_string()))?;
                let items: Vec<Value> = rows
                    .iter()
                    .map(|row| {
                        json!({
                            "thread_id": row.thread.id,
                            "title": row.thread.title,
                            "workspace_id": row.thread.workspace_id,
                            "updated_at": row.thread.updated_at,
                        })
                    })
                    .collect();
                Ok(out(
                    json!({"threads": items, "count": items.len()}),
                    format!("{} 个线程", items.len()),
                ))
            }
            "stop" => {
                let id = args
                    .thread_id
                    .as_deref()
                    .ok_or_else(|| ToolError::InvalidArgs("stop 需要 thread_id".to_owned()))?;
                let id = roostbot_core::ThreadId::from_uuid(
                    Uuid::parse_str(id)
                        .map_err(|_| ToolError::InvalidArgs("thread_id 不是 UUID".to_owned()))?,
                );
                match self
                    .state
                    .stores
                    .thread
                    .running_run(id)
                    .await
                    .map_err(|e| ToolError::Failed(e.to_string()))?
                {
                    Some(run) if self.state.cancels.cancel_run(run) => {
                        Ok(out(json!({"stopped": true}), "已请求停止"))
                    }
                    Some(_) => Ok(out(
                        json!({"stopped": false, "reason": "run_not_local"}),
                        "未停止",
                    )),
                    None => Ok(out(
                        json!({"stopped": false, "reason": "no_active_run"}),
                        "没有在跑的回合",
                    )),
                }
            }
            "delete" => {
                let id = args
                    .thread_id
                    .as_deref()
                    .ok_or_else(|| ToolError::InvalidArgs("delete 需要 thread_id".to_owned()))?;
                let id = roostbot_core::ThreadId::from_uuid(
                    Uuid::parse_str(id)
                        .map_err(|_| ToolError::InvalidArgs("thread_id 不是 UUID".to_owned()))?,
                );
                let outcome = self
                    .state
                    .stores
                    .thread
                    .soft_delete(id)
                    .await
                    .map_err(|e| ToolError::Failed(e.to_string()))?;
                use roostbot_store::DeleteOutcome;
                match outcome {
                    DeleteOutcome::Deleted => Ok(out(json!({"deleted": true}), "已删除线程")),
                    DeleteOutcome::Busy => {
                        Err(ToolError::Conflict("线程还在跑，先 stop".to_owned()))
                    }
                    DeleteOutcome::NotFound => Err(ToolError::NotFound("线程不存在".to_owned())),
                }
            }
            other => Err(ToolError::InvalidArgs(format!("未知 action: {other}"))),
        }
    }
}

// ------------------------------------------------------------- create_room

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CreateRoomArgs {
    pub name: String,
    /// 成员 bot 的 name 或 id，逗号分隔（至少一个）。
    pub members: String,
}

#[derive(Debug)]
struct CreateRoom {
    state: AppState,
    actor: BotActor,
}

#[async_trait]
impl Tool for CreateRoom {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<CreateRoomArgs>(
            CREATE_ROOM_TOOL,
            "创建一个 bot 群聊房间（至少一个成员）。members 用逗号分隔 bot name 或 id；先用 list_bots 找成员。\
             返回 room_id 和房间的 thread_id；read_room / post_to_room 只能在该房间线程里调用，\
             不要在当前父线程调用。",
        )
    }

    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let args: CreateRoomArgs =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        let tokens: Vec<&str> = args
            .members
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if tokens.is_empty() {
            return Err(ToolError::InvalidArgs("members 不能为空".to_owned()));
        }
        let mut ids = Vec::with_capacity(tokens.len());
        for token in tokens {
            let bot = crate::bots_service::resolve(
                &self.state,
                &self.actor.user_id,
                self.actor.workspace_id.map(|id| WorkspaceId::as_uuid(&id)),
                token,
            )
            .await
            .map_err(map_bot_error)?
            .ok_or_else(|| ToolError::NotFound(format!("没有找到 bot: {token}")))?;
            ids.push(bot.id.to_string());
        }
        let response = crate::routes::rooms::create_room(
            State(self.state.clone()),
            Principal::new(self.actor.user_id.clone()),
            Json(crate::routes::rooms::CreateRoomBody {
                name: args.name,
                member_bot_ids: ids,
                workspace_id: None,
            }),
        )
        .await
        .map_err(map_bot_error)?;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let body: Value =
            serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({"status": status.as_u16()}));
        let preview = match (
            body.get("room_id").and_then(Value::as_str),
            body.get("thread_id").and_then(Value::as_str),
        ) {
            (Some(room_id), Some(thread_id)) => format!(
                "已创建房间 room_id={room_id} thread_id={thread_id}；后续房间操作需进入该房间线程"
            ),
            _ => "已创建房间；后续房间操作需进入该房间线程".to_owned(),
        };
        Ok(out(body, preview))
    }
}

// ------------------------------------------------------------- TodoWrite

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TodoItem {
    pub content: String,
    #[serde(rename = "activeForm", default)]
    pub active_form: String,
    /// pending / in_progress / completed
    pub status: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TodoWriteArgs {
    /// 完整替换的 todo 列表。
    pub todos: Vec<TodoItem>,
}

#[derive(Debug)]
struct TodoWrite;

#[async_trait]
impl Tool for TodoWrite {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<TodoWriteArgs>(
            TODO_WRITE_TOOL,
            "完整替换当前会话的 todo 列表。长任务用它推进度；每次传整个列表，不要只传变化。",
        )
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let args: TodoWriteArgs =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        let mut completed = 0;
        let mut in_progress = 0;
        for todo in &args.todos {
            match todo.status.as_str() {
                "completed" => completed += 1,
                "in_progress" => in_progress += 1,
                "pending" => {}
                other => {
                    return Err(ToolError::InvalidArgs(format!(
                        "status 只能是 pending/in_progress/completed，收到 {other}"
                    )));
                }
            }
            if todo.content.trim().is_empty() {
                return Err(ToolError::InvalidArgs("todo.content 不能为空".to_owned()));
            }
        }
        let total = args.todos.len();
        let payload = json!({
            "todos": args.todos.iter().map(|todo| json!({
                "content": todo.content,
                "activeForm": todo.active_form,
                "status": todo.status,
            })).collect::<Vec<_>>(),
            "total": total,
            "completed": completed,
            "in_progress": in_progress,
            "pending": total.saturating_sub(completed + in_progress),
        });
        Ok(ToolOutput {
            content: json!({"updated": true, "todos": total}).to_string(),
            preview: format!("todo {completed}/{total} 完成"),
            events: vec![roostbot_agent::event::AgentEvent::Artifact {
                artifact_type: "todo_update".to_owned(),
                artifact_id: ctx.call_id.clone(),
                payload,
            }],
            artifact: None,
        })
    }
}

// ------------------------------------------------------- reply_to_comment

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReplyToCommentArgs {
    /// Artifact comment id.
    pub comment_id: String,
    /// Optional artifact id; when omitted the workspace's artifacts are scanned.
    #[serde(default)]
    pub artifact_id: Option<String>,
    pub text: String,
}

#[derive(Debug)]
struct ReplyToComment {
    state: AppState,
    actor: BotActor,
}

#[async_trait]
impl Tool for ReplyToComment {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ReplyToCommentArgs>(
            REPLY_TO_COMMENT_TOOL,
            "回复用户留在文件 / artifact 上的一条评论。comment_id 是评论 id；artifact_id 可省略（会在当前工作区扫描）。回复显示在文件评论线程里。",
        )
    }

    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let args: ReplyToCommentArgs =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        let comment_id = Uuid::parse_str(args.comment_id.trim())
            .map_err(|_| ToolError::InvalidArgs("comment_id 不是 UUID".to_owned()))?;
        let workspace_id = self
            .actor
            .workspace_id
            .ok_or_else(|| ToolError::Refused("当前回合没有工作区，不能回复文件评论".to_owned()))?;
        let artifact_id = if let Some(raw) = args.artifact_id.as_deref() {
            Uuid::parse_str(raw)
                .map_err(|_| ToolError::InvalidArgs("artifact_id 不是 UUID".to_owned()))?
        } else {
            let artifacts = self
                .state
                .stores
                .artifact
                .list_by_workspace(workspace_id.as_uuid())
                .await
                .map_err(|e| ToolError::Failed(format!("列制品失败: {e}")))?;
            let mut found = None;
            for artifact in artifacts {
                if let Ok(comments) = self.state.stores.artifact.comments(artifact.id).await
                    && comments.iter().any(|comment| comment.id == comment_id)
                {
                    found = Some(artifact.id);
                    break;
                }
            }
            found.ok_or_else(|| ToolError::NotFound("当前工作区没有这条评论".to_owned()))?
        };
        let response = crate::routes::artifacts::add_comment_message(
            State(self.state.clone()),
            Principal::new(self.actor.user_id.clone()),
            axum::extract::Path((artifact_id.to_string(), comment_id.to_string())),
            Json(crate::routes::artifacts::CommentMessageBody {
                body: Some(args.text),
                delivery: None,
                thread_id: None,
            }),
        )
        .await
        .map_err(|e| ToolError::Failed(format!("{e:?}")))?;
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .map_err(|e| ToolError::Failed(e.to_string()))?;
        let body: Value =
            serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({"status": status.as_u16()}));
        Ok(out(body, "已回复评论"))
    }
}

// ------------------------------------------------------------- watch_market

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WatchMarketArgs {
    /// Ticker symbols to watch/unwatch. Omit with action=watch to see status.
    #[serde(default)]
    pub symbols: Option<Vec<String>>,
    /// watch | unwatch
    #[serde(default = "default_watch_action")]
    pub action: String,
}

fn default_watch_action() -> String {
    "watch".to_owned()
}

#[derive(Debug)]
struct WatchMarket {
    state: AppState,
    actor: BotActor,
}

const MAX_WATCH_SYMBOLS: usize = 10;

#[async_trait]
impl Tool for WatchMarket {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<WatchMarketArgs>(
            WATCH_MARKET_TOOL,
            "为一个会话登记/取消实时行情观察列表（最多 10 个 symbol）。watch 后行情会以 <market-watch> 形式进入后续上下文；unwatch 省略 symbols 清空。",
        )
    }

    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let args: WatchMarketArgs =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        let mut current = self
            .state
            .stores
            .thread_meta
            .market_watch(self.actor.thread_id, &self.actor.user_id)
            .await
            .map_err(|e| ToolError::Failed(format!("读 watch 列表失败: {e}")))?;
        let symbols: Vec<String> = args
            .symbols
            .unwrap_or_default()
            .into_iter()
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty() && s.len() <= 20)
            .collect();
        match args.action.as_str() {
            "unwatch" => {
                if symbols.is_empty() {
                    current.clear();
                } else {
                    current.retain(|s| !symbols.contains(s));
                }
            }
            "watch" => {
                if symbols.is_empty() {
                    return Ok(out(
                        json!({"symbols": current}),
                        if current.is_empty() {
                            "没有在观察的 symbol".to_owned()
                        } else {
                            format!("正在观察: {}", current.join(", "))
                        },
                    ));
                }
                for symbol in symbols {
                    if !current.contains(&symbol) {
                        current.push(symbol);
                    }
                }
                current.truncate(MAX_WATCH_SYMBOLS);
            }
            other => return Err(ToolError::InvalidArgs(format!("未知 action: {other}"))),
        }
        self.state
            .stores
            .thread_meta
            .set_market_watch(self.actor.thread_id, &self.actor.user_id, &current)
            .await
            .map_err(|e| ToolError::Failed(format!("写 watch 列表失败: {e}")))?;
        Ok(out(
            json!({"symbols": current, "max_symbols": MAX_WATCH_SYMBOLS}),
            if current.is_empty() {
                "已清空 watch".to_owned()
            } else {
                format!("观察: {}", current.join(", "))
            },
        ))
    }
}
