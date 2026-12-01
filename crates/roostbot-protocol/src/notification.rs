//! 服务端 → 客户端的通知。
//!
//! 语义对齐 Codex 的 `item/started` / `item/completed` / `turn/*`，
//! 传输用 SSE（浏览器的 EventSource 直接可用），而不是 JSON-RPC over stdio。

use roostbot_core::{RunId, ThreadId, TurnId};
use serde::{Deserialize, Serialize};

use crate::item::{Item, TurnStatus};
use roostbot_core::ItemId;

/// 一条来源记录（issue #325），随 `provenance` 帧平铺在线路上。
///
/// 字段与前端 `apps/web/src/types/sse.ts` 的 `ProvenanceEvent` 逐字对齐；
/// `url` / `sha256` / `retrieved_at` 是 issue #325 列出的直白别名，与
/// `identifier` / `result_sha256` / `timestamp` 同值（前端不读，也不会因此
/// 破坏 dedup）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProvenanceRecord {
    pub record_id: String,
    /// 来源 agent：`main` / `task:{id}`；未知时缺省。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub timestamp: String,
    pub source_type: String,
    pub identifier: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_fingerprint: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_snippet: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrieved_at: Option<String>,
}

/// 通知。序列化后是 `{"type": "...", ...}`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Notification {
    /// 回合开始。
    TurnStarted { turn_id: TurnId },
    /// 内容心跳：长时间没有模型增量 / 工具输出时，告诉客户端"回合还活着"。
    ///
    /// 不是历史事实：不落 items、不进模型上下文，只走 SSE 传输层。由 run
    /// 租约心跳任务在**同一个 ticker** 上发出（见 `roostbot-api::run_lease`），
    /// 所以数据库续租与 SSE 心跳不会各起一条定时器。
    ///
    /// 前端把它当未知类型忽略（不渲染成消息），但字节到达会重置
    /// `watchStreamSilence` 的静默计时，避免长模型调用被误判成断流。
    Heartbeat {
        /// 本回合的 turn id；与 `turn_started` 同源。
        turn_id: TurnId,
        /// 服务端发出这一帧的 Unix 毫秒时间戳。
        ts: i64,
    },
    /// 一个新的 item 出现（此时可能还没有内容）。
    ItemStarted { item: Item },
    /// 文本增量。只有 `is_streamable()` 的 item 会有。
    ///
    /// `kind` 是这段增量所属 item 的类型名（与 [`crate::ItemKind::type_name`]
    /// 同源：`agent_message` / `reasoning`）。客户端据此区分"思考 vs 正文"，
    /// 不必再靠流上记住的 `item_started` 猜——乱序或重连后那个记忆会错。
    ///
    /// `serde(default)`：旧帧没有 `kind`（空串 = 未知），客户端按正文处理，
    /// 与加字段之前完全一致。
    ItemDelta {
        item_id: ItemId,
        delta: String,
        #[serde(default)]
        kind: String,
    },
    /// item 内容被**更新**（同一个 id 整表替换）。
    ///
    /// 目前只用于 `plan`：模型每改一次计划就发一条，前端按 id upsert。
    ItemUpdated { item: Item },
    /// item 结束（含最终内容）。
    ItemCompleted { item: Item },
    /// 收件箱消息被取走（T9：steering / queue / interrupt）。
    ///
    /// 这是"消息已收下 / 已进入上下文"的实时回执：`inbox_id` 与
    /// `POST …/messages` 202 响应里的 `inbox_id` 相同；steer 被取走时它同时是
    /// 落进历史的 `UserMessage` item id（前端可以按 id 去重）。
    ///
    /// 加变体是**兼容**变更：旧帧里没有这个类型，旧客户端按未知类型忽略。
    InboxSpliced {
        inbox_id: ItemId,
        /// `steer` / `queue` / `interrupt`。
        kind: String,
        /// `steered`（进了下一步上下文）/ `queued`（回合边界取走）/ `interrupted`。
        disposition: String,
        /// 被取走消息的正文。
        ///
        /// steer 时是用户刚发的原话（前端拿它画乐观行）；回合边界的
        /// `queued` 边界取走时是**空串**（正文由新回合自己的 user item 落库，
        /// 这里不重复）。旧帧没有这个字段（`serde(default)`）= 空串。
        #[serde(default)]
        text: String,
    },
    /// 一次**可重试的失败**（issue #122）。
    ///
    /// 在 `turn_completed{status=failed}` 之前发出：引擎已经用尽一轮内的模型
    /// 重试，错误属于瞬时类（上游网络 / 429 / 5xx）。客户端可以自动重试，
    /// 方式是 `POST /api/v1/threads/{thread_id}/retry` 带本帧的 `run_id`。
    ///
    /// 与 `turn_completed` 分开是刻意的：`turn_completed` 是终态账本，必须有
    /// 且只有一条；`retry` 是**恢复建议**，将来可能对同一个终态发多条（不同
    /// 恢复动作），也可能不发（不可重试的失败）。旧客户端忽略未知类型即可。
    Retry {
        /// 机器可读的失败类别。目前只有 `upstream_error`。
        error_type: String,
        /// 给用户看的失败说明（与紧跟着的 `turn_completed.error` 同源）。
        message: String,
        /// 是否允许客户端自动重试。
        auto_retry: bool,
        /// 这是本 turn 的第几次尝试（1 起）。
        ///
        /// 重试是**新 turn**（ADR 0023），所以每次失败都是 1；客户端自己数
        /// 自动重试了几次。
        retry_count: u32,
        /// 客户端自动重试预算。服务端只给建议，真正的退避与次数由客户端执行。
        max_retries: u32,
        /// 恢复动作：`retry` = 用 `POST /threads/{id}/retry` 重跑这个 run。
        ///
        /// `resend`（原样重发）只适用于「服务端从未起过 run」的 HTTP 失败，
        /// 没有 SSE 流可承载，不在本帧出现（ADR 0023）。
        recovery: String,
    },
    /// 模型降级（issue #187）：本回合从一个模型切到了链上的下一个。
    ///
    /// 字段名照 `apps/web/src/types/sse.ts` 的 `ModelFallbackEvent` 逐字对齐
    /// （前端是契约）：`from_model` / `to_model` / `from_is_primary` / `error` /
    /// `attempts_on_from`。`status_code` 字段前端有，但我们的 `ModelError` 只带
    /// 有限的重试原因、不带原始状态码，所以这里**不发**它（前端按 `null` 处理）。
    ///
    /// **瞬时帧**，与 `retry` 同口径：不落 item，因此刷新后的历史里没有它
    /// （要持久化才能回放，见 ADR 0031 的代价一节）。回合没结束——终态由整条
    /// 降级链的最终结果决定，`turn_completed` 也不会因此带 `recovery`。
    ModelFallback {
        /// 失败的那个模型的目录 key。
        from_model: String,
        /// 接手的那个模型的目录 key。
        to_model: String,
        /// `from_model` 是不是主模型（false = 又一次降级）。
        from_is_primary: bool,
        /// 失败原因原文，仅用于展示。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// 在 `from_model` 上尝试过的次数（含首次）。
        #[serde(default)]
        attempts_on_from: u32,
        /// 接手方的 provider 名（降级可能换一家，前端据此显示"谁付钱"）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        to_provider: Option<String>,
    },
    /// 工具成功调用命中的一个来源（issue #325）。
    ///
    /// **瞬时传输帧**：不落 item、不进模型上下文，但会进入 run 的帧回放缓冲
    /// （SSE 重连 `Last-Event-ID` 能补到同一批记录）。前端按 `record_id` +
    /// `(source_type, identifier)` 去重；`web_search` 一次调用会发多条。
    Provenance(ProvenanceRecord),
    /// Workflow run 开始（issue #180）。
    ///
    /// 这些帧与回合帧共用同一条 SSE 传输与游标，但**不是** item：workflow
    /// 进度不进模型上下文，前端按类型渲染进度卡片。`run_id` 是 workflow run 的
    /// UUID（与 `Frame.run_id` 的包装不同，后者是传输通道 id）。
    WorkflowStarted { run_id: uuid::Uuid, name: String },
    /// Workflow 的一个顶层步骤开始。
    WorkflowStepStarted {
        run_id: uuid::Uuid,
        step_id: String,
        kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// Workflow 的一个顶层步骤结束。
    WorkflowStepDone {
        run_id: uuid::Uuid,
        step_id: String,
        status: String,
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Workflow 日志（失败降级、上限提示等）。
    WorkflowLog { run_id: uuid::Uuid, message: String },
    /// Workflow run 成功结束。
    WorkflowCompleted {
        run_id: uuid::Uuid,
        result_preview: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result_ref: Option<String>,
    },
    /// Workflow run 失败结束。
    WorkflowFailed {
        run_id: uuid::Uuid,
        code: String,
        message: String,
    },
    /// Workflow run 已取消。
    WorkflowCancelled { run_id: uuid::Uuid },
    /// 子代理启动（issue #306）。
    ///
    /// 由 `RealSubAgentSpawner::watch` 发在**父 run** 的 SSE 上（`Frame.run_id`
    /// 是父 run）：前端据此立刻出现任务卡片，按 `agent`（`task:sa-xxx`）归组，
    /// 并用 `tool_call_id` 与父会话里那张 `spawn_agent` 工具卡对齐。
    ///
    /// 这一组 `subagent_*` 帧是**传输层**事件，不落 items：子代理的真相在它自己的
    /// 线程历史里（刷新走 `GET /threads/{child_thread_id}`，ADR 0006/0008）。
    /// 加变体是兼容变更：旧客户端按未知类型忽略。
    #[serde(rename = "subagent_started")]
    SubAgentStarted {
        /// 父线程上的稳定标识：`task:<sa-id>`。
        agent: String,
        /// 派生它的父 run（与 `Frame.run_id` 同值，省客户端再取一层）。
        parent_run_id: RunId,
        /// 子代理线程（点开看它的历史）。
        child_thread_id: ThreadId,
        /// 子代理本回合的 run（后续转发帧都来自它）。
        child_run_id: RunId,
        /// 解析后的角色预设名；未知 / 没给是空串。
        role: String,
        /// 子线程标题（任务首行截断）；空串表示没有。
        title: String,
        /// 触发 spawn 的模型工具调用 id（与 `tool_call` item 的 `call_id` 对齐）。
        /// 非工具路径（交棒 / workflow）是空串。
        tool_call_id: String,
    },
    /// 子代理发起了一次工具调用（issue #306）。`item.kind` 是 `ToolCall`。
    #[serde(rename = "subagent_tool_call")]
    SubAgentToolCall {
        /// 父线程上的稳定标识：`task:<sa-id>`。
        agent: String,
        /// 派生它的父 run。
        parent_run_id: RunId,
        /// 子线程里的工具调用 item（`item.turn_id` 是子回合）。
        item: Item,
    },
    /// 子代理的工具结果（issue #306）。`item.kind` 是 `ToolResult`。
    #[serde(rename = "subagent_tool_result")]
    SubAgentToolResult {
        /// 父线程上的稳定标识：`task:<sa-id>`。
        agent: String,
        /// 派生它的父 run。
        parent_run_id: RunId,
        /// 子线程里的工具结果 item（`item.turn_id` 是子回合）。
        item: Item,
    },
    /// 子代理的正文 / 推理增量（issue #306）。
    ///
    /// `phase` 三态，与前端 `start` / `delta` / `complete` 一一对应：
    /// - `start`：item 出现。`delta` 是推理快照（`agent_message` 是空串）；
    /// - `delta`：增量正文（只有 `agent_message` 会有）；
    /// - `complete`：item 的最终全文（前端可以只当收口信号用）。
    #[serde(rename = "subagent_message")]
    SubAgentMessage {
        /// 父线程上的稳定标识：`task:<sa-id>`。
        agent: String,
        /// 派生它的父 run。
        parent_run_id: RunId,
        /// 子线程里的 item id（前端按它 upsert 子卡片）。
        item_id: ItemId,
        /// `agent_message` / `reasoning`（与 `ItemKind::type_name` 同源）。
        kind: String,
        /// `start` / `delta` / `complete`。
        phase: String,
        /// 本帧携带的文本（见类型文档）。
        delta: String,
    },
    /// 子代理运行状态（issue #306）。
    ///
    /// 起跑发一次 `running`；终态由 `watch` 在子回合落库后发
    /// `completed` / `failed` / `cancelled` / `interrupted`。
    #[serde(rename = "subagent_status")]
    SubAgentStatus {
        /// 父线程上的稳定标识：`task:<sa-id>`。
        agent: String,
        /// 派生它的父 run。
        parent_run_id: RunId,
        /// `running` / `completed` / `failed` / `cancelled` / `interrupted`。
        status: String,
        /// 失败 / 取消的原因（与 `subagent_done.summary` 同源）；成功时没有。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// 子代理结束（issue #306）。终态帧，前端据此收口卡片。
    #[serde(rename = "subagent_done")]
    SubAgentDone {
        /// 父线程上的稳定标识：`task:<sa-id>`。
        agent: String,
        /// 派生它的父 run。
        parent_run_id: RunId,
        /// 登记表词表：`completed` / `failed` / `cancelled`。
        status: String,
        /// 结案文本（成功是最后一条 `agent_message`，失败是错误说明）。
        summary: String,
        /// 子回合 `turn_completed` 里的用量；帧缺省（旧记录 / hub 退役）时没有。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<roostbot_core::Usage>,
    },
    /// 回合结束。每个 turn 恰好一个。
    TurnCompleted {
        turn_id: TurnId,
        status: TurnStatus,
        error: Option<String>,
        /// 本回合累计用量（含缓存读/写）。
        ///
        /// 旧帧没有这个字段（`serde(default)`）；客户端不能假设它一定存在。
        /// 缓存字段是前缀缓存是否命中的唯一证据，前端/计费都从这里看。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<roostbot_core::Usage>,
        /// 本回合前缀缓存命中率（`cache_read / input`，与 `Usage::cache_hit_ratio` 同源）。
        ///
        /// 派生字段：`usage` 已经带了分子分母，这里只是省掉客户端各算一遍。
        /// 旧帧没有它，`None` 表示未知（不是 0）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_hit_ratio: Option<f64>,
        /// 收件箱里还有一条 queued prompt，本回合结束后会**自动开新回合**
        /// （T9 回合边界）。旧帧没有这个字段（`serde(default)`）= `false`。
        #[serde(default)]
        next_turn_queued: bool,
        /// 本回合的 token 汇总，与前端 `run_end.token_totals` 同形。
        ///
        /// **派生字段**：值全部来自 [`Self::usage`]，不另记一套计数（两套数字
        /// 迟早对不上）。`usage` 是给计费/缓存归因看的完整形状；这一个只回答
        /// "这一回合输入/输出各用了多少"，是前端关流时要收敛的那两个数。
        ///
        /// 旧帧没有它（`serde(default)`），`None` 表示未知（不是 0）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token_totals: Option<TokenTotals>,
        /// 这次失败可以用哪个动作恢复（issue #122）。
        ///
        /// 目前只有 `retry`：前面发过 `retry` 帧，客户端可以用
        /// `POST /threads/{id}/retry` 重跑。不可重试的失败 / 成功 / 取消没有
        /// 这个字段（`None`，旧帧同样缺省）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recovery: Option<String>,
    },
}

/// 回合 token 汇总：`{input_tokens, output_tokens}`。
///
/// 字段名与前端 `ThreadTokenTotals`（`apps/web …/utils/api/messages.ts`）
/// 逐字一致；由 [`TokenTotals::from_usage`] 从 `Usage` 派生。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

impl TokenTotals {
    /// 从已有的 `Usage` 派生。`Usage` 是本回合唯一计数来源。
    #[must_use]
    pub const fn from_usage(usage: &roostbot_core::Usage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
        }
    }
}

impl Notification {
    /// 线上事件名。改动即破坏性变更。
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::TurnStarted { .. } => "turn_started",
            Self::Heartbeat { .. } => "heartbeat",
            Self::ItemStarted { .. } => "item_started",
            Self::ItemDelta { .. } => "item_delta",
            Self::ItemUpdated { .. } => "item_updated",
            Self::ItemCompleted { .. } => "item_completed",
            Self::InboxSpliced { .. } => "inbox_spliced",
            Self::Retry { .. } => "retry",
            Self::ModelFallback { .. } => "model_fallback",
            Self::Provenance(_) => "provenance",
            Self::WorkflowStarted { .. } => "workflow_started",
            Self::WorkflowStepStarted { .. } => "workflow_step_started",
            Self::WorkflowStepDone { .. } => "workflow_step_done",
            Self::WorkflowLog { .. } => "workflow_log",
            Self::WorkflowCompleted { .. } => "workflow_completed",
            Self::WorkflowFailed { .. } => "workflow_failed",
            Self::WorkflowCancelled { .. } => "workflow_cancelled",
            Self::SubAgentStarted { .. } => "subagent_started",
            Self::SubAgentToolCall { .. } => "subagent_tool_call",
            Self::SubAgentToolResult { .. } => "subagent_tool_result",
            Self::SubAgentMessage { .. } => "subagent_message",
            Self::SubAgentStatus { .. } => "subagent_status",
            Self::SubAgentDone { .. } => "subagent_done",
            Self::TurnCompleted { .. } => "turn_completed",
        }
    }
}

/// 线上帧：通知 + 定位信息。游标用 `run:<run_id>#<seq>`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub run_id: RunId,
    pub thread_id: ThreadId,
    pub seq: u64,
    #[serde(flatten)]
    pub notification: Notification,
}

impl Frame {
    #[must_use]
    pub const fn new(
        run_id: RunId,
        thread_id: ThreadId,
        seq: u64,
        notification: Notification,
    ) -> Self {
        Self {
            run_id,
            thread_id,
            seq,
            notification,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::{ItemKind, ItemStatus};

    #[test]
    fn notification_is_tagged_and_flattened_into_frame() {
        let item = Item {
            id: ItemId::now(),
            seq: None,
            turn_id: TurnId::now(),
            status: ItemStatus::Started,
            kind: ItemKind::AgentMessage {
                text: String::new(),
            },
        };
        let thread_id = ThreadId::now();
        let frame = Frame::new(
            RunId::now(),
            thread_id,
            3,
            Notification::ItemStarted { item },
        );
        let json = serde_json::to_value(&frame).unwrap();
        assert_eq!(json["seq"], 3);
        assert_eq!(json["type"], "item_started");
        assert_eq!(json["item"]["type"], "agent_message");
        // 往返一致
        let back: Frame = serde_json::from_value(json).unwrap();
        assert_eq!(back, frame);
    }

    #[test]
    fn turn_completed_carries_status_and_cache_usage() {
        let usage = roostbot_core::Usage {
            input_tokens: 100,
            output_tokens: 20,
            cache_read_tokens: 64,
            cache_write_tokens: 8,
            estimated: false,
            ..roostbot_core::Usage::default()
        };
        let n = Notification::TurnCompleted {
            turn_id: TurnId::now(),
            status: TurnStatus::Cancelled,
            error: None,
            cache_hit_ratio: Some(0.64),
            next_turn_queued: true,
            token_totals: Some(TokenTotals::from_usage(&usage)),
            usage: Some(usage),
            recovery: None,
        };
        assert_eq!(n.type_name(), "turn_completed");
        let json = serde_json::to_value(&n).unwrap();
        assert_eq!(json["status"], "cancelled");
        assert_eq!(json["usage"]["cache_read_tokens"], 64);
        assert_eq!(json["usage"]["cache_write_tokens"], 8);
        assert_eq!(json["cache_hit_ratio"], 0.64);
        assert_eq!(json["next_turn_queued"], true);

        // 旧帧没有 usage 字段，必须还能反序列化（`serde(default)`）。
        let old: Notification = serde_json::from_value(serde_json::json!({
            "type": "turn_completed",
            "turn_id": TurnId::now(),
            "status": "completed",
            "error": null,
        }))
        .expect("旧帧应可读");
        assert!(matches!(
            old,
            Notification::TurnCompleted {
                usage: None,
                next_turn_queued: false,
                token_totals: None,
                ..
            }
        ));
    }

    /// P1.5 #1：`item_delta.kind` 是 item 的类型名；旧帧（无 kind）读成空串。
    #[test]
    fn item_delta_kind_is_the_item_type_name() {
        let agent_message = Notification::ItemDelta {
            item_id: ItemId::now(),
            delta: "你好".to_owned(),
            kind: ItemKind::AgentMessage {
                text: String::new(),
            }
            .type_name()
            .to_owned(),
        };
        let json = serde_json::to_value(&agent_message).unwrap();
        assert_eq!(
            json["kind"], "agent_message",
            "正文增量的 kind 必须与 ItemKind::type_name() 一致"
        );

        let reasoning = Notification::ItemDelta {
            item_id: ItemId::now(),
            delta: "想一想".to_owned(),
            kind: ItemKind::Reasoning {
                text: String::new(),
            }
            .type_name()
            .to_owned(),
        };
        let json = serde_json::to_value(&reasoning).unwrap();
        assert_eq!(json["kind"], "reasoning");

        // 旧帧没有 kind：必须仍可反序列化，默认空串（= 未知，客户端按正文处理）。
        let old: Notification = serde_json::from_value(serde_json::json!({
            "type": "item_delta",
            "item_id": ItemId::now(),
            "delta": "旧",
        }))
        .expect("旧帧应可读");
        assert!(matches!(
            old,
            Notification::ItemDelta { ref delta, ref kind, .. } if delta == "旧" && kind.is_empty()
        ));

        // 新帧往返一致。
        let back: Notification = serde_json::from_value(json).unwrap();
        assert_eq!(back, reasoning);
    }

    /// P1.5 #3：`inbox_spliced.text` 透传 steer 正文；queued 边界是空串；
    /// 旧帧（无 text）读成空串。
    #[test]
    fn inbox_spliced_text_round_trips_and_defaults_to_empty() {
        let steer = Notification::InboxSpliced {
            inbox_id: ItemId::now(),
            kind: "steer".to_owned(),
            disposition: "steered".to_owned(),
            text: "再去看看资产负债表".to_owned(),
        };
        let json = serde_json::to_value(&steer).unwrap();
        assert_eq!(json["text"], "再去看看资产负债表");
        assert_eq!(serde_json::from_value::<Notification>(json).unwrap(), steer);

        // queued 边界：引擎的事件里正文就是空串（正文由新回合的 user item 落）。
        let claimed = Notification::InboxSpliced {
            inbox_id: ItemId::now(),
            kind: "queue".to_owned(),
            disposition: "claimed".to_owned(),
            text: String::new(),
        };
        assert_eq!(serde_json::to_value(&claimed).unwrap()["text"], "");

        // 旧帧：没有 text 也能读。
        let old: Notification = serde_json::from_value(serde_json::json!({
            "type": "inbox_spliced",
            "inbox_id": ItemId::now(),
            "kind": "steer",
            "disposition": "steered",
        }))
        .expect("旧帧应可读");
        assert!(matches!(
            old,
            Notification::InboxSpliced { ref text, .. } if text.is_empty()
        ));
    }

    /// issue #187：`model_fallback` 的线上形状必须与前端 `ModelFallbackEvent`
    /// （`apps/web/src/types/sse.ts`）逐字对齐——前端是契约，字段名不能自己发明。
    #[test]
    fn model_fallback_frame_matches_the_frontend_shape() {
        let n = Notification::ModelFallback {
            from_model: "deepseek-chat".to_owned(),
            to_model: "deepseek-reasoner".to_owned(),
            from_is_primary: true,
            error: Some("429: 额度用尽".to_owned()),
            attempts_on_from: 4,
            to_provider: Some("deepseek".to_owned()),
        };
        assert_eq!(n.type_name(), "model_fallback");
        let json = serde_json::to_value(&n).unwrap();
        assert_eq!(json["type"], "model_fallback");
        assert_eq!(json["from_model"], "deepseek-chat");
        assert_eq!(json["to_model"], "deepseek-reasoner");
        assert_eq!(json["from_is_primary"], true);
        assert_eq!(json["error"], "429: 额度用尽");
        assert_eq!(json["attempts_on_from"], 4);
        assert_eq!(json["to_provider"], "deepseek");
        // 往返一致（帧在 hub 里被序列化后重放）。
        assert_eq!(serde_json::from_value::<Notification>(json).unwrap(), n);
    }

    /// P1.5 #4：`token_totals` 与 `usage` 同源（不是第二套计数），且可缺省。
    #[test]
    fn turn_completed_token_totals_mirror_usage() {
        let usage = roostbot_core::Usage {
            input_tokens: 1_200,
            output_tokens: 340,
            cache_read_tokens: 900,
            cache_write_tokens: 50,
            estimated: false,
            ..roostbot_core::Usage::default()
        };
        let totals = TokenTotals::from_usage(&usage);
        assert_eq!(totals.input_tokens, usage.input_tokens);
        assert_eq!(
            totals.output_tokens, usage.output_tokens,
            "汇总只能从 usage 派生，不能另算一套"
        );

        let n = Notification::TurnCompleted {
            turn_id: TurnId::now(),
            status: TurnStatus::Completed,
            error: None,
            cache_hit_ratio: usage.cache_hit_ratio(),
            usage: Some(usage),
            next_turn_queued: false,
            token_totals: Some(totals),
            recovery: None,
        };
        let json = serde_json::to_value(&n).unwrap();
        assert_eq!(json["token_totals"]["input_tokens"], 1_200);
        assert_eq!(json["token_totals"]["output_tokens"], 340);

        // 缺省（旧帧 / 未知用量）：字段不出现，读出来是 None。
        let bare: Notification = serde_json::from_value(serde_json::json!({
            "type": "turn_completed",
            "turn_id": TurnId::now(),
            "status": "completed",
            "error": null,
        }))
        .expect("旧帧应可读");
        assert!(matches!(
            bare,
            Notification::TurnCompleted {
                token_totals: None,
                ..
            }
        ));
        let json = serde_json::to_value(&bare).unwrap();
        assert!(
            json.get("token_totals").is_none(),
            "未知用量不写字段（不是写 0）"
        );
    }

    /// issue #196：内容心跳是独立的线上类型，带 turn 与服务端时间戳。
    #[test]
    fn heartbeat_names_turn_and_timestamp() {
        let turn_id = TurnId::now();
        let n = Notification::Heartbeat {
            turn_id,
            ts: 1_700_000_000_123,
        };
        assert_eq!(n.type_name(), "heartbeat");
        let json = serde_json::to_value(&n).unwrap();
        assert_eq!(json["type"], "heartbeat");
        assert_eq!(json["turn_id"], turn_id.to_string());
        assert_eq!(json["ts"], 1_700_000_000_123_i64);
        let back: Notification = serde_json::from_value(json).expect("往返一致");
        assert_eq!(back, n);
    }

    /// issue #122：`retry` 是独立的线上类型，带恢复动作与重试预算。
    #[test]
    fn retry_frame_names_recovery_and_limits() {
        let n = Notification::Retry {
            error_type: "upstream_error".to_owned(),
            message: "模型调用失败: 连接超时".to_owned(),
            auto_retry: true,
            retry_count: 1,
            max_retries: 3,
            recovery: "retry".to_owned(),
        };
        assert_eq!(n.type_name(), "retry");
        let json = serde_json::to_value(&n).unwrap();
        assert_eq!(json["type"], "retry");
        assert_eq!(json["error_type"], "upstream_error");
        assert_eq!(json["auto_retry"], true);
        assert_eq!(json["retry_count"], 1);
        assert_eq!(json["max_retries"], 3);
        assert_eq!(json["recovery"], "retry");
        let back: Notification = serde_json::from_value(json).expect("往返一致");
        assert_eq!(back, n);
    }

    /// `turn_completed.recovery` 是加性字段：旧帧没有它也能读；没有恢复动作时
    /// 不写字段（不是写 null）。
    #[test]
    fn turn_completed_recovery_is_optional() {
        let n = Notification::TurnCompleted {
            turn_id: TurnId::now(),
            status: TurnStatus::Failed,
            error: Some("模型调用失败: 连接超时".to_owned()),
            usage: None,
            cache_hit_ratio: None,
            next_turn_queued: false,
            token_totals: None,
            recovery: Some("retry".to_owned()),
        };
        let json = serde_json::to_value(&n).unwrap();
        assert_eq!(json["recovery"], "retry");

        let old: Notification = serde_json::from_value(serde_json::json!({
            "type": "turn_completed",
            "turn_id": TurnId::now(),
            "status": "failed",
            "error": "boom",
        }))
        .expect("没有 recovery 的旧帧应可读");
        assert!(matches!(
            old,
            Notification::TurnCompleted { recovery: None, .. }
        ));
        let json = serde_json::to_value(&old).unwrap();
        assert!(json.get("recovery").is_none(), "没有恢复动作时不写字段");
    }

    /// issue #306：`subagent_*` 帧必须**扁平**进 `Frame`（与既有变体同形）。
    ///
    /// 前端是契约：它直接读 `frame.type` / `frame.agent` / `frame.parent_run_id`
    /// 与 `subagent_started` 的展示字段，不拆 `notification` 子对象。
    #[test]
    fn subagent_started_flattens_into_the_frame() {
        let parent_run = RunId::now();
        let child_thread = ThreadId::now();
        let child_run = RunId::now();
        let notification = Notification::SubAgentStarted {
            agent: "task:sa-1a2b3c4d".to_owned(),
            parent_run_id: parent_run,
            child_thread_id: child_thread,
            child_run_id: child_run,
            role: "research".to_owned(),
            title: "查估值".to_owned(),
            tool_call_id: "call-1".to_owned(),
        };
        assert_eq!(notification.type_name(), "subagent_started");

        let frame = Frame::new(parent_run, ThreadId::now(), 7, notification);
        let json = serde_json::to_value(&frame).unwrap();
        // 传输定位字段与通知字段在同一个对象里（flatten）。
        assert_eq!(json["type"], "subagent_started");
        assert_eq!(json["run_id"], parent_run.to_string());
        assert_eq!(json["seq"], 7);
        assert_eq!(json["agent"], "task:sa-1a2b3c4d");
        assert_eq!(json["parent_run_id"], parent_run.to_string());
        assert_eq!(json["child_thread_id"], child_thread.to_string());
        assert_eq!(json["child_run_id"], child_run.to_string());
        assert_eq!(json["role"], "research");
        assert_eq!(json["title"], "查估值");
        assert_eq!(json["tool_call_id"], "call-1");
        // 帧在 hub 里被序列化后重放：往返必须一致。
        let back: Frame = serde_json::from_value(json).unwrap();
        assert_eq!(back, frame);
    }

    /// issue #306：其余五个子代理帧的线上形状 + 往返。
    #[test]
    fn subagent_frame_shapes_round_trip() {
        let parent_run = RunId::now();
        let item = Item {
            id: ItemId::now(),
            seq: None,
            turn_id: TurnId::now(),
            status: ItemStatus::Started,
            kind: ItemKind::ToolCall {
                call_id: "call-1".to_owned(),
                name: "read_file".to_owned(),
                args: serde_json::json!({ "path": "a.txt" }),
            },
        };
        let tool_call = Notification::SubAgentToolCall {
            agent: "task:sa-1a2b3c4d".to_owned(),
            parent_run_id: parent_run,
            item: item.clone(),
        };
        let json = serde_json::to_value(&tool_call).unwrap();
        assert_eq!(json["type"], "subagent_tool_call");
        assert_eq!(json["parent_run_id"], parent_run.to_string());
        assert_eq!(json["item"]["type"], "tool_call");
        assert_eq!(
            serde_json::from_value::<Notification>(json).unwrap(),
            tool_call
        );

        let result_item = Item {
            id: ItemId::now(),
            seq: None,
            turn_id: TurnId::now(),
            status: ItemStatus::Completed,
            kind: ItemKind::ToolResult {
                call_id: "call-1".to_owned(),
                ok: true,
                preview: "三行".to_owned(),
                artifact: None,
            },
        };
        let tool_result = Notification::SubAgentToolResult {
            agent: "task:sa-1a2b3c4d".to_owned(),
            parent_run_id: parent_run,
            item: result_item,
        };
        let json = serde_json::to_value(&tool_result).unwrap();
        assert_eq!(json["type"], "subagent_tool_result");
        assert_eq!(json["item"]["type"], "tool_result");
        assert_eq!(
            serde_json::from_value::<Notification>(json).unwrap(),
            tool_result
        );

        let message = Notification::SubAgentMessage {
            agent: "task:sa-1a2b3c4d".to_owned(),
            parent_run_id: parent_run,
            item_id: ItemId::now(),
            kind: "agent_message".to_owned(),
            phase: "delta".to_owned(),
            delta: "你好".to_owned(),
        };
        let json = serde_json::to_value(&message).unwrap();
        assert_eq!(json["type"], "subagent_message");
        assert_eq!(json["kind"], "agent_message");
        assert_eq!(json["phase"], "delta");
        assert_eq!(json["delta"], "你好");
        assert_eq!(
            serde_json::from_value::<Notification>(json).unwrap(),
            message
        );

        let status = Notification::SubAgentStatus {
            agent: "task:sa-1a2b3c4d".to_owned(),
            parent_run_id: parent_run,
            status: "cancelled".to_owned(),
            error: Some("子代理已取消".to_owned()),
        };
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["type"], "subagent_status");
        assert_eq!(json["status"], "cancelled");
        assert_eq!(json["error"], "子代理已取消");
        assert_eq!(
            serde_json::from_value::<Notification>(json).unwrap(),
            status
        );

        // 成功时没有 error：不写字段（不是写 null），旧客户端读成 None。
        let running = Notification::SubAgentStatus {
            agent: "task:sa-1a2b3c4d".to_owned(),
            parent_run_id: parent_run,
            status: "running".to_owned(),
            error: None,
        };
        let json = serde_json::to_value(&running).unwrap();
        assert!(json.get("error").is_none(), "running 不写 error 字段");
        assert_eq!(
            serde_json::from_value::<Notification>(json).unwrap(),
            running
        );

        let usage = roostbot_core::Usage {
            input_tokens: 12,
            output_tokens: 3,
            ..roostbot_core::Usage::default()
        };
        let done = Notification::SubAgentDone {
            agent: "task:sa-1a2b3c4d".to_owned(),
            parent_run_id: parent_run,
            status: "completed".to_owned(),
            summary: "找到了".to_owned(),
            usage: Some(usage),
        };
        let json = serde_json::to_value(&done).unwrap();
        assert_eq!(json["type"], "subagent_done");
        assert_eq!(json["status"], "completed");
        assert_eq!(json["usage"]["input_tokens"], 12);
        assert_eq!(serde_json::from_value::<Notification>(json).unwrap(), done);

        // hub 退役 / 旧记录没有 usage：字段缺省，读到 None。
        let bare = Notification::SubAgentDone {
            agent: "task:sa-1a2b3c4d".to_owned(),
            parent_run_id: parent_run,
            status: "failed".to_owned(),
            summary: "失败".to_owned(),
            usage: None,
        };
        let json = serde_json::to_value(&bare).unwrap();
        assert!(json.get("usage").is_none(), "未知用量不写字段（不是写 0）");
        assert_eq!(serde_json::from_value::<Notification>(json).unwrap(), bare);
    }
}
