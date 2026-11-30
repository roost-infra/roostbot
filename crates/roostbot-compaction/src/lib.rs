//! 上下文压缩（骨架）。
//!
//! Codex 把这件事拆成 6 个文件（`compact.rs` / `compact_token_budget.rs` /
//! `compact_remote.rs` / `compact_remote_v2.rs` / `compact_model_fallback.rs` …），
//! 核心教训是：**预算计算**与**摘要调用**必须分开。
//!
//! - 预算：纯函数，可测、可解释（"为什么现在触发压缩"）；
//! - 摘要：一次模型调用，可能要换便宜模型、可能失败、可能超时。
//!
//! dsalpha 那份 7k 行压缩中间件长歪，就是因为两件事缠在一起。
//!
//! 现在两种压缩都在这个 crate 里，但**互不替代**：
//!
//! - 预算压缩（[`compact_to_budget`]）：纯函数，不调模型，只丢旧 turn；
//!   便宜、永远可执行、会丢语义，是任何情况下都能走完的兜底；
//! - 摘要压缩（[`Compactor`]）：一次模型调用，可能失败/超时/换模型，用于需要保留语义时。
//!
//! 两者都只产出"新的消息列表"，替换 `Vec<Message>` 的动作留给 engine。

mod budget_compaction;
mod estimate;
mod hook;
mod model_compactor;

pub use budget_compaction::{BudgetCompaction, compact_to_budget};
pub use estimate::{estimate_message_tokens, estimate_messages_tokens, estimate_tokens};
pub use hook::{CompressionHook, DEFAULT_COMPACTION_TIMEOUT};
pub use model_compactor::{DEFAULT_SUMMARY_TOKENS, ModelCompactor, compaction_instruction};

use roostbot_agent::message::Message;
use roostbot_agent::model::Usage;
use roostbot_agent::tool::ToolSpec;
use thiserror::Error;

/// 上下文预算。
#[derive(Debug, Clone, Copy)]
pub struct TokenBudget {
    /// 模型上下文窗口。
    pub context_window: u32,
    /// 预留给输出与工具结果。
    pub reserve_output: u32,
    /// 压缩后保留最近多少 token 的原文。
    pub keep_recent: u32,
    /// 低于这个千分比就开始提醒（150 = 15%）。
    /// 用整数而不是 f32：预算计算必须可复现，浮点在跨平台/跨架构上不保证一致。
    pub warn_permille: u32,
}

/// 预留输出（`max_tokens`）的默认值：目录里没有该字段时的兜底。
pub const DEFAULT_OUTPUT_RESERVE: u32 = 8_192;

/// 安全余量：窗口的 10%。provider 的 tokenizer 与我们的估算有偏差，
/// 拿满窗口去请求会被上游 400 掉，所以宁可在本地早一点压缩。
pub const SAFETY_PERMILLE: u32 = 100;

/// 压缩后**保底保留**的最近原文比例：预算压缩保留 `usable / 5`。
pub const KEEP_RECENT_DIVISOR: u32 = 5;

impl Default for TokenBudget {
    fn default() -> Self {
        // 与 Codex 默认量级一致：120k 窗口、留 20k、低于 15% 就压缩。
        Self {
            context_window: 120_000,
            reserve_output: 20_000,
            keep_recent: 20_000,
            warn_permille: 150,
        }
    }
}

impl TokenBudget {
    /// 从模型目录的 `context_window` 推导预算。
    ///
    /// 预留 = `max_tokens`（目录没有就取 [`DEFAULT_OUTPUT_RESERVE`]，并按窗口
    /// 1/8 收紧）+ 窗口 10% 的安全余量；`keep_recent` = usable 的 1/5。
    /// 于是触发线大约是窗口的 70% 左右——比"撞到上游 400 再退避"便宜得多。
    ///
    /// 目录里的 `context_window` 是该模型**真实**窗口，不含我们的安全余量；
    /// 安全余量在这里一次性扣掉，`usable()` 不需要再知道它。
    #[must_use]
    pub fn from_context_window(context_window: u32) -> Self {
        let safety = context_window.saturating_mul(SAFETY_PERMILLE) / 1_000;
        // 输出预留跟着窗口缩放，但不低于一个能让模型正常收尾的量。
        let output = (context_window / 8).clamp(256, DEFAULT_OUTPUT_RESERVE);
        let reserve_output = safety.saturating_add(output).min(context_window / 2);
        let usable = context_window.saturating_sub(reserve_output);
        Self {
            context_window,
            reserve_output,
            keep_recent: usable / KEEP_RECENT_DIVISOR,
            warn_permille: 150,
        }
    }

    /// 触发压缩的估算 token 线：高于它就走 `plan` 的 `Compact` 分支。
    ///
    /// 与 [`TokenBudget::plan`] 同一个口径（`remaining <= keep_recent`），
    /// 只是把"剩余多少"翻成"已用多少"，方便调用方直接比较。
    #[must_use]
    pub const fn trigger_tokens(&self) -> u32 {
        self.usable().saturating_sub(self.keep_recent)
    }

    /// 估算 token 是否到了必须压缩的程度。
    #[must_use]
    pub const fn needs_compaction(&self, used: u32) -> bool {
        used >= self.trigger_tokens()
    }
}

/// 压缩决策。**纯函数产出**，不碰模型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionPlan {
    /// 还够用。
    None,
    /// 快到阈值，提醒模型记笔记。
    Warn { remaining: u32 },
    /// 必须压缩。
    Compact { target: u32 },
}

impl TokenBudget {
    #[must_use]
    pub const fn usable(&self) -> u32 {
        self.context_window.saturating_sub(self.reserve_output)
    }

    /// 提醒阈值：`max(2 × keep_recent, warn_permille‰ × usable)`。
    ///
    /// 取 max 是因为两个来源都可能更早：留得多（keep_recent 大）时要提前提醒，
    /// 窗口小（ratio 更紧）时也要提前提醒。dsalpha 的"剩余 40k 或 15%"就是这个形状。
    #[must_use]
    pub fn warn_at(&self) -> u32 {
        let by_ratio = self.usable().saturating_mul(self.warn_permille) / 1_000;
        self.keep_recent.saturating_mul(2).max(by_ratio)
    }

    #[must_use]
    pub fn plan(&self, used: u32) -> CompactionPlan {
        let remaining = self.usable().saturating_sub(used);
        // 先判"必须压缩"，再判"该提醒"：两者的阈值不能重叠。
        if remaining <= self.keep_recent {
            CompactionPlan::Compact {
                target: self.keep_recent,
            }
        } else if remaining <= self.warn_at() {
            CompactionPlan::Warn { remaining }
        } else {
            CompactionPlan::None
        }
    }

    /// 需要压缩时直接产出压缩结果；`None` 表示还够用。
    ///
    /// 决策口径与 [`TokenBudget::plan`] 完全一致：只有 `Compact` 才动手，
    /// `Warn` 只是提醒模型记笔记，不丢历史。压缩本身不调模型
    /// （见 [`compact_to_budget`]），所以这条路径在任何情况下都能返回。
    #[must_use]
    pub fn compact_if_needed(&self, messages: Vec<Message>) -> Option<BudgetCompaction> {
        let used = estimate_messages_tokens(&messages);
        match self.plan(used) {
            CompactionPlan::Compact { .. } => Some(compact_to_budget(messages, self)),
            CompactionPlan::None | CompactionPlan::Warn { remaining: _ } => None,
        }
    }
}

/// 摘要怎么做。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactionMode {
    /// 用同一个模型在线摘要。
    Inline,
    /// 交给便宜模型（Codex 的 remote 路径）。
    Remote { model: String },
}

/// 一次摘要压缩的输入。
///
/// **T8b：摘要请求必须复用对话的热前缀。** `system` / `system_messages` /
/// `tools` 三个字段由调用方（`CompressionHook`）从**本步模型请求**原样拷来，
/// `ModelCompactor` 不做任何重排或改写；只有最后追加的压缩指令是冷 token。
/// 这样摘要调用与主对话请求共享同一段前缀，服务端缓存命中
/// （DSH `dsh-compaction-basic/README.md:234`）。
#[derive(Debug, Clone)]
pub struct CompactionRequest {
    /// 请求的 `system` 字段（与主请求逐字节相同；本仓库目前恒为 `None`）。
    pub system: Option<String>,
    /// 会话级 system 消息（surface node 0，原样重放）。
    pub system_messages: Vec<Message>,
    /// 当前请求的 tools（原样重放；顺序/字节决定缓存命中）。
    pub tools: Vec<ToolSpec>,
    /// 被压缩段的原文（不渲染成转录，按原消息逐个重放）。
    pub messages: Vec<Message>,
    pub target_tokens: u32,
    pub mode: CompactionMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionOutcome {
    /// 摘要**正文**（不含包装前缀）。
    ///
    /// 故意只给正文：包装（[`roostbot_agent::summary_message`]）由回放侧统一做，
    /// 否则线上消息与下一轮投影会各加一次前缀，前缀缓存的字节就不一致了。
    pub summary: String,
    /// 被摘要替换掉的消息数量。
    pub replaced: usize,
    /// 这次摘要调用 provider 上报的用量（issue #229）。
    ///
    /// 摘要也是**一次真实的模型调用**，计价必须看见它。`None` = 没有拿到用量
    /// （假实现 / 旧装配）；引擎会把它单列成一条 `model_usage` 并计入聚合用量。
    pub usage: Option<Usage>,
}

#[derive(Debug, Error)]
pub enum CompactionError {
    #[error("摘要模型不可用: {0}")]
    Unavailable(String),
    #[error("摘要超时")]
    Timeout,
    #[error("摘要结果为空")]
    Empty,
}

/// 摘要器。实现要调用模型，因此是异步 trait。
#[async_trait::async_trait]
pub trait Compactor: Send + Sync + std::fmt::Debug {
    async fn compact(
        &self,
        request: CompactionRequest,
    ) -> Result<CompactionOutcome, CompactionError>;
}

/// 骨架实现：永远返回不可用，避免"以为压缩已经生效"。
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableCompactor;

#[async_trait::async_trait]
impl Compactor for UnavailableCompactor {
    async fn compact(
        &self,
        _request: CompactionRequest,
    ) -> Result<CompactionOutcome, CompactionError> {
        Err(CompactionError::Unavailable("摘要器未接入".to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_plan_when_context_is_empty() {
        let budget = TokenBudget::default();
        assert_eq!(budget.plan(0), CompactionPlan::None);
        assert_eq!(budget.usable(), 100_000);
    }

    #[test]
    fn warn_threshold_is_double_keep_recent_by_default() {
        let budget = TokenBudget::default();
        assert_eq!(budget.warn_at(), 40_000);
    }

    #[test]
    fn warns_when_remaining_drops_below_warn_at() {
        let budget = TokenBudget::default();
        // usable 100k，used 60k → 剩余 40k，刚好到提醒线
        assert_eq!(
            budget.plan(60_000),
            CompactionPlan::Warn { remaining: 40_000 }
        );
        // 剩余 50k 还安全
        assert_eq!(budget.plan(50_000), CompactionPlan::None);
    }

    #[test]
    fn compacts_when_only_keep_recent_is_left() {
        let budget = TokenBudget::default();
        // 剩余 20k == keep_recent → 压缩
        assert_eq!(
            budget.plan(80_000),
            CompactionPlan::Compact { target: 20_000 }
        );
        // 剩余 15k 也压缩（不会退化成 Warn）
        assert_eq!(
            budget.plan(85_000),
            CompactionPlan::Compact { target: 20_000 }
        );
    }

    #[tokio::test]
    async fn skeleton_compactor_is_unavailable() {
        let err = UnavailableCompactor
            .compact(CompactionRequest {
                system: None,
                system_messages: Vec::new(),
                tools: Vec::new(),
                messages: Vec::new(),
                target_tokens: 1_000,
                mode: CompactionMode::Inline,
            })
            .await
            .unwrap_err();
        assert!(matches!(err, CompactionError::Unavailable(_)));
    }
}
