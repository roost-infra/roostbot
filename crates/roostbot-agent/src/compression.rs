//! 每步请求组装前的上下文压缩钩子。
//!
//! 为什么在 agent 层只留一个 **trait**、不把压缩算法放进来：预算计算（纯函数）
//! 与摘要调用（一次模型调用，可能超时/失败）的实现在 `roostbot-compaction`，
//! 它依赖本 crate；反过来依赖会成环。引擎只认识"给我一份压缩后的消息 + 一本账"。
//!
//! 不变式（实现方必须遵守）：
//! 1. **永不返回失败**。模型不可用/超时/摘要为空都只是"这次没压成"，实现方要么
//!    走纯函数兜底，要么原样返回 `None`；压缩失败不能把回合拖死。
//! 2. **只在真的动手时返回 `Some`**。返回 `None` 表示消息一字未动。
//! 3. `tokens_before` / `tokens_after` 是**估算**，只用于观察与决策，不能计费。
//! 4. 返回 `Some` 时 `messages` 必须已经被原地替换成压缩后的内容（顺序稳定）。

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::message::Message;
use crate::model::Usage;
use crate::tool::ToolSpec;

/// 这次压缩用了哪种策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionStrategy {
    /// 摘要压缩：老历史被一条模型生成的摘要替换（保语义、要调模型、可能失败）。
    Summary,
    /// 预算压缩：不调模型，按 turn 丢最旧的历史（便宜、永不失败、会丢语义）。
    Budget,
}

impl CompactionStrategy {
    /// 线上/日志里的稳定字符串，与 `ItemKind::Compaction.strategy` 一致。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Summary => "summary",
            Self::Budget => "budget",
        }
    }
}

/// 一次压缩的账本。引擎把它原样变成 `AgentEvent::ContextCompacted`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressionReport {
    pub strategy: CompactionStrategy,
    /// 压缩前整条历史的估算 token。
    pub tokens_before: u32,
    /// 压缩后整条历史的估算 token。
    pub tokens_after: u32,
    /// 被丢掉的 turn 数（摘要策略下 = 被摘要替换的 turn 数）。
    pub dropped_turns: u32,
    /// 摘要正文（**不含**给模型的包装前缀）；预算压缩为 `None`。
    ///
    /// 非空时映射层会把它落成一条 `ItemKind::Summary`，并让
    /// `ItemKind::Compaction.summary_item_id` 指向它——用户因此既看得到
    /// "压缩发生了"，也看得到"被压成了什么"。
    pub summary: Option<String>,
    /// 本次压缩**实际发生**的摘要模型调用用量（issue #229）。
    ///
    /// 摘要也是一次真实模型调用，引擎会把它单列成一条 `model_usage` 并计入
    /// 回合聚合用量。`None` = 没有调模型（预算压缩）或没拿到 provider 用量。
    pub usage: Option<Usage>,
}

/// 上下文压缩钩子。引擎在**每步组装请求前**调用一次。
#[async_trait]
pub trait ContextCompression: Send + Sync + std::fmt::Debug {
    /// 需要压缩时原地替换 `messages` 并返回账本；不需要或压不动时返回 `None`。
    ///
    /// `header` 是**本步模型请求的头部**（system 字段 + tools），由引擎在调用前
    /// 抓取。摘要调用必须原样复用它，才能命中服务端前缀缓存（T8b：只付最后一条
    /// 指令 + 摘要输出，而不是整段冷启动）。
    async fn compress(
        &self,
        messages: &mut Vec<Message>,
        header: &CompactionHeader,
    ) -> Option<CompressionReport>;

    /// 回合**中途**是否已经到"不压就会超窗"的紧急程度。
    ///
    /// 引擎默认只在回合边界压一次（步骤 0）：中途压缩会把已经发过的前缀全部改写，
    /// 本回合后续每一步都按全价重算，代价远大于"压完这一轮多花一次"。
    /// 只有估算用量超过窗口的 95%（实现方口径见 `CompressionHook`）才允许中途压，
    /// 并且引擎会显式开新 series + `WARN`。
    ///
    /// 默认 `false`：没有预算信息的实现方永远不会触发中途压缩。
    fn needs_overflow_compaction(&self, _messages: &[Message]) -> bool {
        false
    }
}

/// 模型请求里"前缀缓存可以复用"的头部：与当前请求逐字节相同的 system + tools。
///
/// DSH 的摘要调用正是靠复用它命中热前缀（`dsh-compaction-basic/README.md`：
/// "the replayed system prompt, tools … match the conversation's last routed
/// request byte-for-byte"）。我们把它显式化成一个值，避免实现方各自猜。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompactionHeader {
    /// 请求的 `system` 字段（本仓库目前恒为 `None`，system 是消息列表第 0 条；
    /// 字段保留是为了对齐 provider 的 header 形状）。
    pub system: Option<String>,
    /// 本步广告给模型的工具表，顺序/字节与请求完全一致。
    pub tools: Vec<ToolSpec>,
}

/// 不压缩。引擎的默认值——没有接线时行为与接入前完全一样。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoCompression;

#[async_trait]
impl ContextCompression for NoCompression {
    async fn compress(
        &self,
        _messages: &mut Vec<Message>,
        _header: &CompactionHeader,
    ) -> Option<CompressionReport> {
        None
    }
}
