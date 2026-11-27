//! 线程存储与历史投影。
//!
//! 分工：
//! - [`ThreadStore`]：只负责读写事实，不关心 UI；实现见 [`MemoryThreadStore`]
//!   与 [`PgThreadStore`]；
//! - [`HistoryProjection`]：把事实装配成"一个 turn 下面有哪些 item、按什么顺序"，
//!   以及**模型上下文**（`Vec<Message>`）；
//! - [`RetentionPolicy`]：多久、多大之后可以归档（对应 Codex 的 rollout 冷压缩）。
//!
//! **items 是模型上下文的唯一真相**：events 表只用于 run 内回放，重连时读的是它；
//! 跨回合的历史必须走 items。

pub mod memory;
pub mod pg;

pub use memory::MemoryThreadStore;
pub use pg::PgThreadStore;

use roostbot_agent::message::{Message, Role, ToolCall};
use roostbot_core::{RunId, ThreadId};
use roostbot_protocol::item::{Item, ItemKind, ItemStatus};
use roostbot_protocol::{Thread, Turn, TurnStatus};
use uuid::Uuid;

use crate::{StoreError, StoredThread};

/// 线程列表游标：上一页最后一条的 `(updated_at, id)`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadCursor {
    pub updated_at: String,
    pub id: ThreadId,
}

/// 列表行：线程本身 + 生命周期列（协议 `Thread` 不带归档/删除状态）。
#[derive(Debug, Clone)]
pub struct ThreadSummary {
    pub thread: Thread,
    pub archived: bool,
}

/// 软删的三种结果。调用方据此决定 204 / 409 / 404。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted,
    /// 仍有 running 的回合。
    Busy,
    /// 不存在或已删。
    NotFound,
}

/// `turn → run` 反查结果（interrupt / status 用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnRun {
    pub run_id: RunId,
    pub status: TurnStatus,
}

/// 线程统计（`GET /threads/{id}/status` 用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadStats {
    pub item_count: u64,
    pub last_activity_at: Option<String>,
}

/// 新产生的事实（写入用）。
///
/// `ItemUpserted` 带 `run_id`：`items.run_id` 有外键，而协议里的 `Item` 不携带
/// run（item 属于 turn，run 是执行实例）。由写入方补上。
#[derive(Debug, Clone)]
pub enum ThreadEvent {
    TurnStarted(Turn),
    ItemUpserted {
        run_id: RunId,
        item: Item,
    },
    TurnFinished {
        run_id: RunId,
        turn_id: roostbot_core::TurnId,
        status: TurnStatus,
    },
}
/// 存储接口。实现可以是 Postgres、本地文件，或对另一个服务的 RPC。
#[async_trait::async_trait]
pub trait ThreadStore: Send + Sync + std::fmt::Debug {
    /// 幂等创建线程（已存在则保留原 owner，刷新 `updated_at`）。
    async fn create(&self, thread: Thread, user_id: &str) -> Result<(), StoreError>;
    async fn load(&self, thread_id: ThreadId) -> Result<StoredThread, StoreError>;
    async fn append(&self, thread_id: ThreadId, event: ThreadEvent) -> Result<(), StoreError>;
    async fn list(&self, limit: usize) -> Result<Vec<Thread>, StoreError>;

    /// 子代理线程（`parent_thread_id` 非空），按 `updated_at` 倒序。
    ///
    /// 只读查询，**归属过滤在存储层做**（`user_id`），不靠调用方事后筛：
    /// 子代理是线程，跨用户列出等于泄露别人的对话。`parent` 为 `Some` 时
    /// 只取该父线程的直接子代理。
    async fn list_children(
        &self,
        user_id: &str,
        parent: Option<ThreadId>,
        limit: usize,
    ) -> Result<Vec<Thread>, StoreError>;

    /// 为该线程**抢占**一个在跑的回合。
    ///
    /// 这是并发准入的权威：同一线程同时只允许一个 running 的 run。
    /// 已被占用时返回 [`StoreError::Conflict`]，API 据此回 409 `turn_in_progress`。
    /// 必须先于 admission 槽位调用——否则会"占了槽再失败"，白占一个名额。
    async fn begin_run(&self, thread_id: ThreadId, run_id: RunId) -> Result<(), StoreError>;

    /// 覆写线程设置（目前只有 `model`）。
    ///
    /// 单独一个方法而不是走 `append`：设置不是事件，没有先后顺序语义，
    /// 也不需要回放。线程不存在时返回 `NotFound`。
    async fn set_settings(
        &self,
        thread_id: ThreadId,
        settings: roostbot_protocol::item::ThreadSettings,
    ) -> Result<(), StoreError>;

    /// 线程所有者（`threads.user_id`）。
    ///
    /// 审批作答要区分"不是线程所有者 → 403 `approval_forbidden`"，
    /// 而线程对象本身不携带 owner。线程不存在时返回 `None`。
    async fn owner(&self, thread_id: ThreadId) -> Result<Option<String>, StoreError>;

    /// 给线程盖一次 bot 身份（批次 6b，`threads.bot_id`）。
    ///
    /// `force = false`：只在 `bot_id is null` 时写——这就是"legacy 线程首次使用时
    /// 盖一次，之后不再写"。`force = true`：线程原来带的 bot 已删或不属于这个用户，
    /// 改绑到地方的默认身份。
    ///
    /// 返回是否真的改到了行；`false` = 已经有身份（或线程不存在）。
    /// 这是**归属元数据**，不改 `updated_at`。
    async fn stamp_bot(
        &self,
        thread_id: ThreadId,
        bot_id: Uuid,
        force: bool,
    ) -> Result<bool, StoreError>;

    /// 解除父子关联（`DELETE /subagents/{name}`）：把 `parent_thread_id` 置空。
    ///
    /// **不删线程**：子代理的对话历史仍然是用户可读的事实（ADR 0013），
    /// 只是不再出现在父线程的子代理列表里。返回是否改到了行。
    async fn detach_parent(&self, thread_id: ThreadId) -> Result<bool, StoreError>;

    /// 行存在且已软删（`deleted_at` 非空）。
    ///
    /// `load` 对「不存在」与「已删」都返回 `NotFound`；起回合时需要把已删的线程
    /// 与首次创建区分开，否则会复活一个已删除的线程。
    async fn deleted(&self, thread_id: ThreadId) -> Result<bool, StoreError>;

    /// 某用户的线程分页列表（已删不出现；`archived` 选择归档/未归档）。
    ///
    /// `limit` 由调用方夹到 1..=200；`cursor` 是上一页最后一条的
    /// `(updated_at, id)`，按 `updated_at desc, id desc` 排序。
    async fn list_page(
        &self,
        user_id: &str,
        limit: usize,
        cursor: Option<ThreadCursor>,
        archived: bool,
    ) -> Result<Vec<ThreadSummary>, StoreError>;

    /// 改标题 / 归档。`title` 三态：`None` 不改、`Some(None)` 清空、`Some(Some)` 写入。
    async fn update_thread(
        &self,
        thread_id: ThreadId,
        title: Option<Option<String>>,
        archived: Option<bool>,
    ) -> Result<ThreadSummary, StoreError>;

    /// 软删；有 running 回合时返回 [`DeleteOutcome::Busy`]。
    async fn soft_delete(&self, thread_id: ThreadId) -> Result<DeleteOutcome, StoreError>;

    /// 按 `(thread_id, turn_id)` 反查 run。
    async fn run_for_turn(
        &self,
        thread_id: ThreadId,
        turn_id: roostbot_core::TurnId,
    ) -> Result<Option<TurnRun>, StoreError>;

    /// 该线程当前 running 的 run（没有则 `None`）。
    async fn running_run(&self, thread_id: ThreadId) -> Result<Option<RunId>, StoreError>;

    /// item 数与最后活动时间。`last_activity_at` 用线程的 `updated_at`
    /// （两种存储都会在 item 写入时刷新它）。
    async fn stats(&self, thread_id: ThreadId) -> Result<ThreadStats, StoreError>;
}
/// 一个 turn 的视图。
#[derive(Debug, Clone, PartialEq)]
pub struct TurnView {
    pub turn: Turn,
    pub items: Vec<Item>,
}

/// 模型上下文的窗口策略。
///
/// 两个上限**取先到者**，且只允许在 `user_message` 边界切：
/// 工具调用与它的结果属于同一个 turn，切在中间会让模型看到孤立的 tool 消息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectionPolicy {
    /// 最多保留最近多少个 turn。
    pub max_turns: usize,
    /// 最多保留最近多少条消息。
    pub max_messages: usize,
}

impl Default for ProjectionPolicy {
    fn default() -> Self {
        Self {
            max_turns: 20,
            max_messages: 100,
        }
    }
}

/// 把事实装配成视图（UI）或消息（模型）。
#[derive(Debug, Default, Clone, Copy)]
pub struct HistoryProjection;

impl HistoryProjection {
    /// 把 **按 position 升序** 的 items 投影成模型消息。
    ///
    /// 调用方负责保证 items 的顺序（`ItemRepo::list_by_thread` / 内存实现都按
    /// position 返回）；投影本身保持输入顺序。
    ///
    /// 丢弃：`reasoning` / `plan` / `approval_request` / `error`（不进入模型上下文）。
    #[must_use]
    pub fn project(items: &[Item], policy: &ProjectionPolicy) -> Vec<Message> {
        let mut messages = Vec::with_capacity(items.len());
        // 当前 turn 的第一条消息下标；`tool_call` 只并入**本 turn** 的 assistant。
        let mut turn_start = 0;

        for item in items {
            match &item.kind {
                ItemKind::UserMessage { text } => {
                    messages.push(Message::user(text.clone()));
                    turn_start = messages.len();
                }
                // 只有完成的回复进上下文：started 的快照是空串（正文还在流）。
                ItemKind::AgentMessage { text } if item.status == ItemStatus::Completed => {
                    messages.push(Message::assistant(text.clone(), Vec::new()));
                }
                ItemKind::ToolCall {
                    call_id,
                    name,
                    args,
                } => {
                    let call = ToolCall {
                        id: call_id.clone(),
                        name: name.clone(),
                        args: args.clone(),
                    };
                    let merge_into_current_turn = messages.len() > turn_start
                        && messages.last().is_some_and(|message: &Message| {
                            message.role == Role::Assistant && message.tool_calls.is_empty()
                        });
                    if merge_into_current_turn {
                        // 模型同一次响应里既说了话又调了工具：合成一条 assistant 消息。
                        if let Some(message) = messages.last_mut() {
                            message.tool_calls.push(call);
                        }
                    } else {
                        messages.push(Message::assistant(String::new(), vec![call]));
                    }
                }
                ItemKind::ToolResult {
                    call_id,
                    ok,
                    preview,
                } => {
                    // 协议里只保存 preview（完整内容在 transcript）；失败保留 ERROR 前缀，
                    // 与引擎回给模型的形状一致。
                    let content = if *ok {
                        preview.clone()
                    } else {
                        format!("ERROR: {preview}")
                    };
                    messages.push(Message::tool_result(call_id.clone(), content));
                }
                // 未完成的回复与以下类型都不进模型上下文。
                ItemKind::AgentMessage { .. }
                | ItemKind::Reasoning { .. }
                | ItemKind::Plan { .. }
                | ItemKind::ApprovalRequest { .. }
                // 交棒命令的输出是 UI 事实（`command_output`）；工具结果已经以
                // `tool_result` 进过上下文，再注入一次会让同一条命令出现两遍。
                | ItemKind::CommandOutput { .. }
                // 子代理的完成通知是父线程的 UI/审计事实；子代理的结论已经由
                // `wait_agent` 的 tool 结果进过上下文，再注入一次会重复。
                | ItemKind::SubAgentResult { .. }
                | ItemKind::Error { .. } => {}
            }
        }

        trim_to_window(messages, policy)
    }

    /// 把事实装配成 UI 视图：按 `turn.index` 排序，turn 内按 item id 排序
    /// （UUIDv7 天然按生成时间有序）。
    #[must_use]
    pub fn view(stored: &StoredThread) -> Vec<TurnView> {
        let mut turns = stored.turns.clone();
        turns.sort_by_key(|turn| turn.index);
        turns
            .into_iter()
            .map(|turn| {
                let mut items: Vec<Item> = stored
                    .items
                    .iter()
                    .filter(|item| item.turn_id == turn.id)
                    .cloned()
                    .collect();
                items.sort_by_key(|item| item.id.as_uuid());
                TurnView { turn, items }
            })
            .collect()
    }
}

/// 在 `user_message` 边界上裁掉过老的 turn。
///
/// 规则：
/// - 最后一个 turn 永远保留（即使它自己超过 `max_messages`，也不能切碎工具对）；
/// - 向前扩展时同时检查两个上限，任一超限就停（"取先到者"）；
/// - 没有 user 消息（理论上不该发生）时不裁，避免切出无主消息。
fn trim_to_window(mut messages: Vec<Message>, policy: &ProjectionPolicy) -> Vec<Message> {
    let boundaries: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message.role == Role::User)
        .map(|(index, _)| index)
        .collect();

    let Some((&last, rest)) = boundaries.split_last() else {
        return messages;
    };

    let mut start = last;
    let mut turns = 1usize;
    for &boundary in rest.iter().rev() {
        let next_turns = turns + 1;
        let next_len = messages.len() - boundary;
        if next_turns > policy.max_turns || next_len > policy.max_messages {
            break;
        }
        start = boundary;
        turns = next_turns;
    }

    messages.split_off(start)
}

/// 保留策略。骨架：只描述意图，不做清理。
#[derive(Debug, Clone, Copy)]
pub struct RetentionPolicy {
    /// 超过这个天数的 turn 可以归档。
    pub max_age_days: u32,
    /// 单线程超过这个体量可以压缩。
    pub max_items_per_thread: usize,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            max_age_days: 90,
            max_items_per_thread: 5_000,
        }
    }
}

impl RetentionPolicy {
    #[must_use]
    pub const fn should_archive(&self, age_days: u32, item_count: usize) -> bool {
        age_days > self.max_age_days || item_count > self.max_items_per_thread
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_core::{RunId, TurnId};
    use roostbot_protocol::item::{ItemId, ItemKind, ItemStatus, TurnStatus};
    use roostbot_protocol::{PlanStep, PlanStepStatus};

    fn turn(thread: ThreadId, index: u32) -> Turn {
        Turn {
            id: TurnId::now(),
            thread_id: thread,
            run_id: RunId::now(),
            index,
            status: TurnStatus::Completed,
        }
    }

    fn item(turn_id: TurnId, kind: ItemKind) -> Item {
        Item {
            seq: Some(0),
            id: ItemId::now(),
            turn_id,
            status: ItemStatus::Completed,
            kind,
        }
    }

    fn user(turn_id: TurnId, text: &str) -> Item {
        item(turn_id, ItemKind::UserMessage { text: text.into() })
    }

    fn assistant(turn_id: TurnId, text: &str) -> Item {
        item(turn_id, ItemKind::AgentMessage { text: text.into() })
    }

    fn tool_call(turn_id: TurnId, call_id: &str) -> Item {
        item(
            turn_id,
            ItemKind::ToolCall {
                call_id: call_id.into(),
                name: "search".into(),
                args: serde_json::json!({ "q": "x" }),
            },
        )
    }

    fn tool_result(turn_id: TurnId, call_id: &str, ok: bool) -> Item {
        item(
            turn_id,
            ItemKind::ToolResult {
                call_id: call_id.into(),
                ok,
                preview: "3 条".into(),
            },
        )
    }

    fn text_of(message: &Message) -> &str {
        &message.content
    }

    #[test]
    fn projection_groups_items_by_turn_and_sorts() {
        let thread = ThreadId::now();
        let second = turn(thread, 2);
        let first = turn(thread, 1);
        let a = assistant(first.id, "a");
        let b = assistant(second.id, "b");

        let stored = StoredThread {
            thread: None,
            // 故意乱序传入
            turns: vec![second.clone(), first.clone()],
            items: vec![b.clone(), a.clone()],
        };
        let views = HistoryProjection::view(&stored);
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].turn.index, 1);
        assert_eq!(views[0].items.len(), 1);
        assert_eq!(views[1].turn.index, 2);
    }

    #[test]
    fn empty_turn_projects_to_no_items() {
        let thread = ThreadId::now();
        let stored = StoredThread {
            thread: None,
            turns: vec![turn(thread, 1)],
            items: vec![],
        };
        let views = HistoryProjection::view(&stored);
        assert_eq!(views.len(), 1);
        assert!(views[0].items.is_empty());
    }

    #[test]
    fn retention_archives_on_age_or_volume() {
        let policy = RetentionPolicy::default();
        assert!(!policy.should_archive(10, 100));
        assert!(policy.should_archive(91, 100));
        assert!(policy.should_archive(10, 5_001));
    }

    // ------------------------------------------------------- 历史投影

    #[test]
    fn projection_keeps_tool_pairs() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "查一下"),
            assistant(turn_id, "我来查"),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
            assistant(turn_id, "查到了"),
        ];

        let messages = HistoryProjection::project(&items, &ProjectionPolicy::default());

        assert_eq!(messages.len(), 4, "文本 + tool_call 合成一条 assistant");
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(text_of(&messages[0]), "查一下");

        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(text_of(&messages[1]), "我来查");
        assert_eq!(messages[1].tool_calls.len(), 1);
        assert_eq!(messages[1].tool_calls[0].id, "c1");

        assert_eq!(messages[2].role, Role::Tool);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(text_of(&messages[2]), "3 条");

        assert_eq!(messages[3].role, Role::Assistant);
        assert_eq!(text_of(&messages[3]), "查到了");
    }

    #[test]
    fn projection_synthesizes_assistant_when_tool_call_has_no_text() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "查一下"),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", false),
        ];

        let messages = HistoryProjection::project(&items, &ProjectionPolicy::default());

        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(text_of(&messages[1]), "");
        assert_eq!(messages[1].tool_calls[0].id, "c1");
        assert_eq!(messages[2].role, Role::Tool);
        assert!(
            text_of(&messages[2]).starts_with("ERROR: "),
            "失败的工具结果要带 ERROR 前缀"
        );
    }

    #[test]
    fn projection_drops_reasoning_and_plan() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "做个计划"),
            item(
                turn_id,
                ItemKind::Reasoning {
                    text: "思考…".into(),
                },
            ),
            item(
                turn_id,
                ItemKind::Plan {
                    steps: vec![PlanStep {
                        step: "第一步".into(),
                        status: PlanStepStatus::Pending,
                    }],
                },
            ),
            item(
                turn_id,
                ItemKind::ApprovalRequest {
                    reason: "要下单".into(),
                    payload: serde_json::json!({}),
                    decision: None,
                },
            ),
            item(
                turn_id,
                ItemKind::Error {
                    message: "boom".into(),
                },
            ),
            assistant(turn_id, "计划如下"),
        ];

        let messages = HistoryProjection::project(&items, &ProjectionPolicy::default());

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(text_of(&messages[1]), "计划如下");
    }

    #[test]
    fn projection_cuts_at_user_boundary() {
        // 每轮 4 条消息：user / tool_call(并入 assistant) / tool_result / assistant。
        // 构造 30 轮，默认策略只应保留最近 20 轮 = 80 条消息。
        let mut items = Vec::new();
        for index in 0..30 {
            let turn_id = TurnId::now();
            let call_id = format!("c{index}");
            items.push(user(turn_id, &format!("问{index}")));
            items.push(tool_call(turn_id, &call_id));
            items.push(tool_result(turn_id, &call_id, true));
            items.push(assistant(turn_id, &format!("答{index}")));
        }

        let messages = HistoryProjection::project(&items, &ProjectionPolicy::default());
        assert_eq!(messages.len(), 80, "20 轮 × 4 条");
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(text_of(&messages[0]), "问10", "从第 10 轮开始保留 20 轮");
        assert_eq!(messages.last().unwrap().role, Role::Assistant);
        // 工具对不能被切散：每个 tool 消息前面必须出现过对应的 call_id。
        let mut seen_calls = std::collections::HashSet::new();
        for message in &messages {
            if message.role == Role::Assistant {
                seen_calls.extend(message.tool_calls.iter().map(|call| call.id.clone()));
            }
            if message.role == Role::Tool {
                let call_id = message
                    .tool_call_id
                    .clone()
                    .expect("tool 消息必须带 call_id");
                assert!(
                    seen_calls.contains(&call_id),
                    "被保留的 tool 消息缺少对应调用"
                );
            }
        }

        // 消息上限先到：10 条只够 2 轮，仍然从 user 边界开始。
        let narrow = ProjectionPolicy {
            max_turns: 100,
            max_messages: 10,
        };
        let messages = HistoryProjection::project(&items, &narrow);
        assert_eq!(messages.len(), 8);
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(text_of(&messages[0]), "问28");
    }

    #[test]
    fn projection_never_starts_with_orphan_tool_message() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "第一轮"),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
            assistant(turn_id, "好了"),
            user(turn_id, "第二轮"),
            assistant(turn_id, "嗯"),
        ];
        let policy = ProjectionPolicy {
            max_turns: 1,
            max_messages: 100,
        };
        let messages = HistoryProjection::project(&items, &policy);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(text_of(&messages[0]), "第二轮");
    }
}
