//! **内部**事件：agent 眼里的世界。
//!
//! 与线上事件（`roostbot-protocol::Event`）刻意分开，理由同 Codex 把
//! `Op`/`EventMsg` 与 `thread/*`、`turn/*`、`item/*` 分成两套：
//!
//! - 内部事件描述**语义**（我调了模型、我跑了工具、我中断了），足够给日志、计费、审计用；
//! - 线上事件描述**呈现**（帧、游标、lane、心跳），由 `roostbot-wire` 映射；
//! - 新增内部事件不该逼前端升级；新增线上事件也不该污染循环。
//!
//! 判定标准：如果一条信息只对"谁在跑、跑了什么、花多少"有用，放这里；
//! 如果它对"用户屏幕上出现什么"有用，放 protocol。

use serde::{Deserialize, Serialize};

use crate::compression::CompactionStrategy;
use crate::message::ProviderOpaqueBlock;
use crate::model::Usage;

/// 回合的终态。与数据库 `runs.status` 的取值一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Completed,
    Failed,
    Cancelled,
    /// 暂停等待人工确认（回合结束，但语义上"未完成"）。
    Interrupted,
}

/// 工具调用命中的一个**来源**（issue #325）。
///
/// 运行层在工具成功返回后收集，映射层逐条展开成前端 `provenance` 事件。
/// **不是 item**：它不参与模型上下文，也不写 `items` 历史；只走 SSE 传输层。
/// 字段与 `apps/web/src/types/sse.ts` 的 `ProvenanceEvent` 对齐，另带 issue #325
/// 列的 `url` / `sha256` / `retrieved_at` 三个直白别名。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProvenanceRecord {
    /// 对外稳定 id（UUID v7）。
    pub record_id: String,
    /// 采集时刻（RFC 3339，UTC）。
    pub timestamp: String,
    /// `web_search` / `web_fetch` / `mcp_tool` / …
    pub source_type: String,
    /// 来源唯一标识：URL / `server:tool` / 路径。
    pub identifier: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 与 `identifier` 同值的 URL（web 来源）；非 URL 来源为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// 来源类型内的数据种类 slug（前端 Sources 面板的分组提示）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// 参数指纹（`{"sha256": "..."}`）：前端 `mcp_tool` 的 dedup 判别。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_fingerprint: Option<serde_json::Value>,
    /// 工具参数（只在确认安全时填；凭据类工具不填）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<serde_json::Value>,
    /// 结果内容 SHA-256（与 `sha256` 同值，前端消费这个字段）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_snippet: Option<String>,
    /// issue #325 的直白字段名：与 `result_sha256` 同值。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// issue #325 的直白字段名：与 `timestamp` 同值。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retrieved_at: Option<String>,
}

/// 一次工具调用的结果摘要（完整结果在 transcript 里）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutcome {
    pub call_id: String,
    pub ok: bool,
    pub preview: String,
    /// 可渲染制品（`chart_annotation` / 行情卡…），落到 `tool_result` item 的
    /// `artifact` 字段。旧事件没有它 → `None`（加性字段，向后兼容）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<serde_json::Value>,
}

/// 内部事件。**没有**心跳、没有游标、没有 lane —— 那些是传输层的事。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    RunStarted,
    TextDelta {
        text: String,
    },
    Reasoning {
        text: String,
    },
    /// 模型响应里**必须原样回传**给 provider 的不透明块（thinking + signature）。
    ///
    /// 这是内部事实：它不显示给用户，也不进 `content`；映射层把它落成
    /// `ItemKind::ProviderOpaque`，下一回合投影时挂回 assistant 消息。
    /// 没有这类内容的 provider（OpenAI 兼容）不会发这条事件。
    ProviderOpaque {
        blocks: Vec<ProviderOpaqueBlock>,
    },
    ToolCallStarted {
        call_id: String,
        name: String,
        args: serde_json::Value,
    },
    ToolCallFinished(ToolOutcome),
    /// 工具成功后由运行层收集到的来源（issue #325）。
    ///
    /// 一条内部事件可以带多条记录（`web_search` 一次返回多个 URL），映射层按
    /// 记录逐条发 `provenance` 帧。**不落 item**，只走传输层。
    Provenance {
        records: Vec<ProvenanceRecord>,
    },
    /// 计划更新（整表替换）。
    PlanUpdated {
        steps: Vec<crate::plan::PlanStep>,
    },
    /// 工具执行前需要人工确认（`before_tool` 钩子发出的）。
    ApprovalRequested {
        approval_id: crate::approval::ApprovalId,
        /// 动作分类（`tool_approval` / `workspace_create` / …）。
        kind: roostbot_core::ActionKind,
        action: String,
        /// 真实 tool_call id（映射层写进 item，续跑按它配对）。
        #[serde(default)]
        tool_call_id: Option<String>,
        payload: serde_json::Value,
    },
    /// 审批已有结论（放行 / 拒绝 / 超时）。
    ///
    /// 映射层必须把它落成**同一个** approval item 的 `item_updated`，
    /// 而不是新 item：前端按 id upsert，历史回放才只有一个审批框。
    ApprovalResolved {
        approval_id: crate::approval::ApprovalId,
        /// `approve` / `deny` / `approve_always` / `timeout`。
        decision: String,
        /// 用户拒绝时填的理由（进 item 的 `message`，前端卡片显示）。
        #[serde(default)]
        message: Option<String>,
    },
    Interrupted {
        reason: String,
        payload: serde_json::Value,
    },
    /// **请求序列（series）开始**：从这一步起，模型的请求前缀不再与上一步共享。
    ///
    /// 语义对齐 DSH `dsh-agent-loop` 的 `request/header`：完整头只在变化时重写，
    /// 普通步骤、重试、同一 series 的后续回合都继承旧头。我们这边没有显式的 header
    /// 协议（每次请求都发全量 prompt），但服务端前缀缓存按 token 前缀命中，所以
    /// **一次前缀改写 = 一次 series 边界**。记下原因（工具表变 / 系统消息变 / 压缩 /
    /// 历史被重写）才能把"这回合命中率怎么掉到 40%"归因到具体那一步。
    RequestSeriesStarted {
        /// 本回合内单调递增的 series 编号。
        ///
        /// 回合的初始序列是 1（不单独发 marker）；每次前缀被打断时 +1，
        /// 所以第一条 `RequestSeriesStarted` 的编号是 2。
        series_id: u64,
        /// 稳定字符串：`tools_changed` / `system_changed` /
        /// `messages_rewritten` / `compression`。
        reason: String,
        /// 触发边界的那一步（0 起）。
        step: u32,
    },
    /// 工具产出的一条**制品事件**（与 dsalpha 的 SSE `artifact` 同形）。
    ///
    /// 工具在 [`ToolOutput::events`](crate::tool::ToolOutput::events) 里捎带它；
    /// 映射层落成 `ItemKind::Artifact`，前端投影成 `event: artifact`。
    /// `artifact_type` 决定前端分支（`chart_annotation` / `preview_url` / …），
    /// `artifact_id` 是同一逻辑制品的 upsert 基名。
    Artifact {
        artifact_type: String,
        artifact_id: String,
        payload: serde_json::Value,
    },
    /// 收件箱的消息被取走（T9）。
    ///
    /// 两种用途：
    /// 1. **steering**（`disposition = Steered`）：引擎已把 `text` 追加到本步
    ///    上下文；映射层要据此落一条 `ItemKind::UserMessage`（items 是历史真相），
    ///    并给前端发 `inbox_spliced` 回执。`item_id` 就是最终 item id。
    /// 2. **回合边界**（`disposition = Claimed`）：一条 queued prompt 被取走，
    ///    映射层据此让 `turn_completed.next_turn_queued = true`。
    InboxSpliced {
        /// 收件箱行 id；steer 时同时是落库的 `UserMessage` item id。
        item_id: roostbot_core::ItemId,
        kind: crate::inbox::InboxKind,
        disposition: crate::inbox::InboxDisposition,
        /// steer 的正文（落 item 用）；回合边界的 queued 消息为空（正文由
        /// 新回合的起跑方写成它自己的 user item）。
        #[serde(default)]
        text: String,
    },
    /// 上下文被压缩了一次（本步请求组装前）。
    ///
    /// 映射层要产出一条 `ItemKind::Compaction` 的可视记录；`summary` 非空时
    /// 还要先落一条 `ItemKind::Summary`，并让 compaction 的 `summary_item_id`
    /// 指过去。用户因此能看到"上下文被压缩了、压成了什么"。
    ContextCompacted {
        strategy: CompactionStrategy,
        tokens_before: u32,
        tokens_after: u32,
        dropped_turns: u32,
        /// 摘要正文（不含包装前缀）；预算压缩为 `None`。
        summary: Option<String>,
    },
    /// 一次**可重试的失败**（issue #122）：引擎已经用尽一轮内的模型重试，
    /// 错误属于瞬时类（上游网络 / 429 / 5xx）。
    ///
    /// 发在 `RunFinished` **之前**；映射层把它变成线上 `retry` 帧，并让紧跟着的
    /// `turn_completed` 带 `recovery: "retry"`。不可重试的失败不发这条事件。
    Retry {
        /// 机器可读的失败类别（目前只有 `upstream_error`）。
        error_type: String,
        /// 给用户看的失败说明（与 `RunFinished.error` 同源）。
        message: String,
        /// 是否允许客户端自动重试。
        auto_retry: bool,
        /// 本 turn 的第几次尝试（重试是新 turn，所以恒为 1）。
        retry_count: u32,
        /// 客户端自动重试预算。
        max_retries: u32,
    },
    /// 模型**降级**（issue #187）：这一跳失败，本回合切到链上的下一个模型。
    ///
    /// 与 [`Self::Retry`] 的区别：`Retry` 是"整条链都失败、回合结束、请客户端
    /// 重开一个 turn"；本事件是"回合没死，只是换了个模型继续跑"。所以它**不**让
    /// `turn_completed` 带 `recovery: "retry"`，也不参与终态判断——终态只由
    /// 整条链的最终结果决定。
    ///
    /// 只有**可重试**失败（429 / 5xx / 网络 / 超时）且本步还没吐过增量时才发。
    ModelFallback {
        /// 失败的那个模型的目录 key（主模型时就是起跑选中的 key）。
        from_model: String,
        /// 接手的那个模型的目录 key。
        to_model: String,
        /// `from_model` 是不是主模型（false = 已经降过一次了）。
        from_is_primary: bool,
        /// 失败原因原文，仅用于展示（`ModelError` 的 `Display`）。
        error: String,
        /// 在 `from_model` 上已经尝试过的次数（含首次；退避重试也算）。
        attempts_on_from: u32,
        /// 接手方的 provider 名（`models.json` 的 provider 段）。降级可能换一家，
        /// 前端据此显示"这一跳谁付钱"。
        to_provider: Option<String>,
    },
    /// 回合运行结束（成功 / 失败 / 取消 / 挂起）。
    RunFinished {
        status: AgentStatus,
        error: Option<String>,
        /// 本回合累计用量。缓存读/写字段原样带给 `turn_completed` 帧与日志。
        usage: Usage,
    },
}

/// 事件 + 回合内的单调序号。序号由 `TurnCtx` 维护，映射层用它生成游标。
#[derive(Debug, Clone, PartialEq)]
pub struct AgentEventRecord {
    pub seq: u64,
    pub event: AgentEvent,
}

impl AgentEventRecord {
    #[must_use]
    pub const fn new(seq: u64, event: AgentEvent) -> Self {
        Self { seq, event }
    }
}

/// 事件属于谁：根线程，还是某个子代理线程。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentScope {
    pub thread_id: roostbot_core::ThreadId,
    pub run_id: roostbot_core::RunId,
    /// 子代理的父线程；根回合为 `None`。
    pub parent_thread_id: Option<roostbot_core::ThreadId>,
    /// 这一回合的 turn id。
    ///
    /// 由起跑方（`roostbot-api` 的 `spawn_run`）填：工具要按回合归属落库
    /// （交棒命令的 `command_jobs.turn_id`），而已有构造点（测试、子代理）
    /// 不想被迫编一个，所以是可选的。
    pub turn_id: Option<roostbot_core::TurnId>,
}

impl AgentScope {
    #[must_use]
    pub const fn root(thread_id: roostbot_core::ThreadId, run_id: roostbot_core::RunId) -> Self {
        Self {
            thread_id,
            run_id,
            parent_thread_id: None,
            turn_id: None,
        }
    }

    /// 补上 turn id（链式，不动已有构造点）。
    #[must_use]
    pub const fn with_turn_id(mut self, turn_id: roostbot_core::TurnId) -> Self {
        self.turn_id = Some(turn_id);
        self
    }

    #[must_use]
    pub const fn is_subagent(&self) -> bool {
        self.parent_thread_id.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_core::{RunId as CoreRunId, ThreadId};

    #[test]
    fn scope_marks_subagent() {
        let thread = ThreadId::now();
        let run = CoreRunId::now();
        assert!(!AgentScope::root(thread, run).is_subagent());
        let child = AgentScope {
            thread_id: ThreadId::now(),
            run_id: run,
            parent_thread_id: Some(thread),
            turn_id: None,
        };
        assert!(child.is_subagent());
    }
}
