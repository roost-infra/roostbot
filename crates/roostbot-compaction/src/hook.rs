//! 引擎侧压缩钩子的接线：**先摘要、后预算**，两条路都不会让回合失败。
//!
//! 顺序的理由：
//! - 摘要保住语义（用户改了哪些文件、任务目标是什么），是首选；
//! - 摘要要调模型，会超时、会 401、会返回空串——任何失败都必须还能继续跑，
//!   所以兜底是纯函数的 [`crate::compact_to_budget`]；
//! - 两条路都产出一条 `Compaction` 账本，用户看得见"上下文被压了"。

use std::time::Duration;

use async_trait::async_trait;
use roostbot_agent::compression::{CompactionStrategy, CompressionReport, ContextCompression};
use roostbot_agent::message::{Message, Role, summary_message};

use crate::{
    CompactionMode, CompactionRequest, Compactor, TokenBudget, compact_to_budget,
    estimate_messages_tokens,
};

/// 摘要调用超时。60s 足够一次正常摘要，又不会让用户盯着"卡住"的回合。
pub const DEFAULT_COMPACTION_TIMEOUT: Duration = Duration::from_secs(60);

/// 摘要目标长度：usable 的 1/10，夹在 [64, 4000]。
///
/// 下限 64 是给测试的极小预算用的；上限 4000 保证摘要本身不会把窗口又撑满。
fn summary_target(budget: &TokenBudget) -> u32 {
    (budget.usable() / 10).clamp(64, 4_000)
}

/// 引擎的 [`ContextCompression`] 实现。
///
/// 泛型而不是 `dyn Compactor`：生产上用 [`crate::ModelCompactor`]，测试用假实现，
/// 单态化后没有额外虚调用开销。
#[derive(Debug)]
pub struct CompressionHook<C: Compactor> {
    budget: TokenBudget,
    compactor: C,
    timeout: Duration,
}

impl<C: Compactor> CompressionHook<C> {
    #[must_use]
    pub fn new(budget: TokenBudget, compactor: C) -> Self {
        Self {
            budget,
            compactor,
            timeout: DEFAULT_COMPACTION_TIMEOUT,
        }
    }

    /// 覆盖摘要超时（测试压到毫秒级）。
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    #[must_use]
    pub const fn budget(&self) -> &TokenBudget {
        &self.budget
    }
}

#[async_trait]
impl<C: Compactor + 'static> ContextCompression for CompressionHook<C> {
    /// 中途压缩的紧急线：估算用量 ≥ 窗口的 95%。
    ///
    /// 比常规触发线（约窗口 70%）晚得多是刻意的：常规触发发生在**回合边界**，
    /// 中途只处理"再不压，下一步就会被上游 400 掉"的情况。整数比较避免浮点
    /// 在跨平台上的不一致（预算计算必须可复现）。
    fn needs_overflow_compaction(&self, messages: &[Message]) -> bool {
        let used = u64::from(estimate_messages_tokens(messages));
        let window = u64::from(self.budget.context_window);
        window > 0 && used.saturating_mul(100) >= window.saturating_mul(95)
    }

    async fn compress(&self, messages: &mut Vec<Message>) -> Option<CompressionReport> {
        let tokens_before = estimate_messages_tokens(messages);
        if !self.budget.needs_compaction(tokens_before) {
            return None;
        }

        // 当前回合 = 最后一条 user 消息及其之后的内容。摘要只覆盖它**之前**的历史：
        // 当前回合的原文（用户这次要什么）必须原样保留，不能被摘要吃掉。
        let Some(split) = messages
            .iter()
            .rposition(|message| message.role == Role::User)
        else {
            return self.budget_fallback(messages, tokens_before);
        };

        // 开头的 system 消息（若中间件插过）属于平台配置，不是历史，摘要不能吞掉它。
        let leading_system = messages
            .iter()
            .take_while(|message| message.role == Role::System)
            .count();
        if split > leading_system {
            let old = messages[leading_system..split].to_vec();
            let request = CompactionRequest {
                messages: old.clone(),
                target_tokens: summary_target(&self.budget),
                mode: CompactionMode::Inline,
            };
            match tokio::time::timeout(self.timeout, self.compactor.compact(request)).await {
                Ok(Ok(outcome)) => {
                    // 摘要 + 当前回合原文。只有真能塞进 usable 才接受；
                    // 塞不进就当作"摘要没成功"，继续走预算兜底（结果只会更小）。
                    let mut candidate = Vec::with_capacity(messages.len() - split + 2);
                    candidate.extend(messages[..leading_system].iter().cloned());
                    candidate.push(summary_message(outcome.summary.clone()));
                    candidate.extend(messages[split..].iter().cloned());
                    let tokens_after = estimate_messages_tokens(&candidate);
                    if tokens_after <= self.budget.trigger_tokens() {
                        let dropped_turns = u32_from_usize(
                            old.iter()
                                .filter(|message| message.role == Role::User)
                                .count(),
                        );
                        *messages = candidate;
                        tracing::info!(
                            tokens_before,
                            tokens_after,
                            dropped_turns,
                            "上下文已摘要压缩"
                        );
                        return Some(CompressionReport {
                            strategy: CompactionStrategy::Summary,
                            tokens_before,
                            tokens_after,
                            dropped_turns,
                            summary: Some(outcome.summary),
                        });
                    }
                    tracing::warn!(
                        tokens_after,
                        trigger = self.budget.trigger_tokens(),
                        "摘要压缩后仍超预算，改用预算压缩"
                    );
                }
                Ok(Err(err)) => {
                    tracing::warn!(error = %err, "摘要压缩失败，改用预算压缩");
                }
                Err(_) => {
                    tracing::warn!(
                        timeout_ms = u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX),
                        "摘要压缩超时，改用预算压缩"
                    );
                }
            }
        }

        self.budget_fallback(messages, tokens_before)
    }
}

impl<C: Compactor> CompressionHook<C> {
    /// 兜底：纯函数，不碰模型。规则见 [`crate::compact_to_budget`]。
    fn budget_fallback(
        &self,
        messages: &mut Vec<Message>,
        tokens_before: u32,
    ) -> Option<CompressionReport> {
        let result = compact_to_budget(std::mem::take(messages), &self.budget);
        let dropped_turns = u32_from_usize(result.dropped_turns);
        *messages = result.messages;
        if dropped_turns == 0 {
            // 一条都没丢（例如只有一个巨大 turn）：不报"压缩过了"，否则用户会被
            // 反复告知"已经压缩"却看不到任何变化。下一次估算仍然超预算，但无可再压。
            return None;
        }
        tracing::info!(
            tokens_before,
            tokens_after = result.estimated_tokens_after,
            dropped_turns,
            still_over_budget = result.still_over_budget,
            "上下文已预算压缩"
        );
        Some(CompressionReport {
            strategy: CompactionStrategy::Budget,
            tokens_before,
            tokens_after: result.estimated_tokens_after,
            dropped_turns,
            summary: None,
        })
    }
}

fn u32_from_usize(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use roostbot_agent::message::Message;
    use roostbot_agent::model::{ModelResponse, ScriptedModel};

    use super::*;
    use crate::{CompactionError, CompactionOutcome, ModelCompactor, estimate_tokens};

    /// 恰好 `tokens` 个估算 token 的 ASCII 文本。
    fn padded(tokens: u32) -> String {
        "a".repeat((tokens * 4) as usize)
    }

    fn turn(label_tokens: u32) -> Vec<Message> {
        vec![
            Message::user(padded(label_tokens / 2)),
            Message::assistant(padded(label_tokens / 2), Vec::new()),
        ]
    }

    /// usable = 500、keep_recent = 100、触发线 = 400。
    fn budget() -> TokenBudget {
        TokenBudget {
            context_window: 600,
            reserve_output: 100,
            keep_recent: 100,
            warn_permille: 150,
        }
    }

    #[derive(Debug)]
    enum Behavior {
        Summary(&'static str),
        Fail,
        Slow,
    }

    #[derive(Debug)]
    struct FakeCompactor {
        behavior: Behavior,
    }

    #[async_trait]
    impl Compactor for FakeCompactor {
        async fn compact(
            &self,
            _request: CompactionRequest,
        ) -> Result<CompactionOutcome, CompactionError> {
            match self.behavior {
                Behavior::Summary(text) => Ok(CompactionOutcome {
                    summary: text.to_owned(),
                    replaced: 1,
                }),
                Behavior::Fail => Err(CompactionError::Unavailable("401".to_owned())),
                Behavior::Slow => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Ok(CompactionOutcome {
                        summary: "迟到的摘要".to_owned(),
                        replaced: 1,
                    })
                }
            }
        }
    }

    /// 两轮旧历史（各 200 token）+ 当前回合 50 token = 450 > 触发线 400。
    fn conversation() -> Vec<Message> {
        let mut messages = [turn(200), turn(200)].concat();
        messages.push(Message::user(padded(50)));
        messages
    }

    #[tokio::test]
    async fn below_trigger_is_noop() {
        let hook = CompressionHook::new(
            budget(),
            FakeCompactor {
                behavior: Behavior::Fail,
            },
        );
        let mut messages = vec![Message::user(padded(10))];
        let before = messages.clone();
        assert!(hook.compress(&mut messages).await.is_none());
        assert_eq!(messages, before);
    }

    #[tokio::test]
    async fn summary_strategy_replaces_old_history() {
        let hook = CompressionHook::new(
            budget(),
            FakeCompactor {
                behavior: Behavior::Summary("旧历史摘要"),
            },
        );
        let mut messages = conversation();
        let current = messages.last().cloned().expect("有当前回合");
        let report = hook.compress(&mut messages).await.expect("应压缩");

        assert_eq!(report.strategy, CompactionStrategy::Summary);
        assert_eq!(report.dropped_turns, 2);
        assert_eq!(report.summary.as_deref(), Some("旧历史摘要"));
        assert_eq!(messages.len(), 2, "摘要 + 当前回合原文");
        assert!(
            messages[0]
                .content
                .starts_with(roostbot_agent::SUMMARY_PREFIX)
        );
        assert!(messages[0].content.contains("旧历史摘要"));
        assert_eq!(messages[1].content, current.content);
        assert!(report.tokens_after <= budget().trigger_tokens());
        assert_eq!(report.tokens_after, estimate_messages_tokens(&messages));
    }

    #[tokio::test]
    async fn system_message_survives_summary_compaction() {
        let hook = CompressionHook::new(
            budget(),
            FakeCompactor {
                behavior: Behavior::Summary("旧历史摘要"),
            },
        );
        let mut messages = vec![
            Message::system("你是研究助理。"),
            Message::user(padded(300)),
            Message::assistant(padded(100), Vec::new()),
            Message::user(padded(50)),
        ];
        let report = hook.compress(&mut messages).await.expect("应摘要压缩");
        assert_eq!(report.strategy, CompactionStrategy::Summary);
        assert_eq!(messages[0].role, Role::System);
        assert_eq!(messages[0].content, "你是研究助理。");
        assert!(
            messages[1]
                .content
                .starts_with(roostbot_agent::SUMMARY_PREFIX)
        );
        assert_eq!(messages[2].content, padded(50));
    }

    #[tokio::test]
    async fn summary_failure_falls_back_to_budget() {
        let hook = CompressionHook::new(
            budget(),
            FakeCompactor {
                behavior: Behavior::Fail,
            },
        );
        let mut messages = conversation();
        let current = messages.last().cloned().expect("有当前回合");
        let report = hook.compress(&mut messages).await.expect("兜底也应生效");

        assert_eq!(report.strategy, CompactionStrategy::Budget);
        assert!(report.summary.is_none());
        assert_eq!(report.dropped_turns, 2, "两轮旧历史都要丢");
        assert_eq!(messages.len(), 1, "只保留当前回合");
        assert_eq!(messages[0].content, current.content);
        assert!(report.tokens_after <= budget().keep_recent);
    }

    #[tokio::test]
    async fn summary_timeout_falls_back_to_budget() {
        let hook = CompressionHook::new(
            budget(),
            FakeCompactor {
                behavior: Behavior::Slow,
            },
        )
        .with_timeout(Duration::from_millis(10));
        let mut messages = conversation();
        let report = hook.compress(&mut messages).await.expect("超时也必须兜底");

        assert_eq!(report.strategy, CompactionStrategy::Budget);
        assert_eq!(messages.len(), 1);
    }

    #[tokio::test]
    async fn oversized_summary_is_rejected_and_budget_used() {
        // 摘要本身 500 token > 触发线 400：不能把摘要塞回窗口。
        let huge = "b".repeat(2_000);
        let hook = CompressionHook::new(
            budget(),
            FakeCompactor {
                behavior: Behavior::Summary(Box::leak(huge.into_boxed_str())),
            },
        );
        let mut messages = conversation();
        let report = hook.compress(&mut messages).await.expect("应兜底");
        assert_eq!(report.strategy, CompactionStrategy::Budget);
        assert!(report.tokens_after <= budget().keep_recent);
    }

    #[tokio::test]
    async fn huge_single_turn_is_not_reported_as_compacted() {
        // 只有当前回合且超预算：无可丢的 turn，不能骗用户"已经压缩"。
        let hook = CompressionHook::new(
            budget(),
            FakeCompactor {
                behavior: Behavior::Fail,
            },
        );
        let mut messages = vec![Message::user(padded(600))];
        let before = messages.clone();
        assert!(hook.compress(&mut messages).await.is_none());
        assert_eq!(messages, before);
    }

    #[tokio::test]
    async fn model_compactor_uses_the_same_model_handle() {
        let model = Arc::new(ScriptedModel::new(vec![ModelResponse {
            text: Some("模型生成的摘要".to_owned()),
            ..ModelResponse::default()
        }]));
        let hook = CompressionHook::new(budget(), ModelCompactor::new(model));
        let mut messages = conversation();
        let report = hook.compress(&mut messages).await.expect("应摘要压缩");

        assert_eq!(report.strategy, CompactionStrategy::Summary);
        assert_eq!(report.summary.as_deref(), Some("模型生成的摘要"));
        assert_eq!(messages.len(), 2);
    }

    #[test]
    fn budget_is_derived_from_context_window_with_safety_margin() {
        let budget = TokenBudget::from_context_window(128_000);
        // 安全余量 12_800 + 输出预留 8_192。
        assert_eq!(budget.reserve_output, 20_992);
        assert_eq!(budget.usable(), 107_008);
        assert_eq!(budget.keep_recent, 107_008 / 5);
        assert_eq!(
            budget.trigger_tokens(),
            budget.usable() - budget.keep_recent
        );
        // 触发线在窗口约 67%，给输出与估算偏差留足空间。
        assert!(budget.trigger_tokens() < 128_000 * 7 / 10);
        assert!(budget.usable() > budget.trigger_tokens());
        // 默认预算（120k）不受影响：既有测试仍按老口径。
        assert_eq!(TokenBudget::default().usable(), 100_000);
    }

    #[test]
    fn summary_message_prefix_is_stable_and_counts_as_user_text() {
        let message = summary_message("内容");
        assert_eq!(message.role, Role::User);
        assert!(message.content.starts_with(roostbot_agent::SUMMARY_PREFIX));
        assert!(estimate_tokens(&message.content) > 1);
    }

    /// 中途压缩的紧急线是**窗口的 95%**，比常规触发线（约 70%）晚得多。
    #[test]
    fn overflow_threshold_is_95_percent_of_the_context_window() {
        let hook = CompressionHook::new(
            budget(),
            FakeCompactor {
                behavior: Behavior::Fail,
            },
        );
        // window = 600 → 95% = 570 token。
        let below = vec![Message::user(padded(569))];
        assert!(
            !hook.needs_overflow_compaction(&below),
            "569/600 还没到 95%"
        );
        let at = vec![Message::user(padded(570))];
        assert!(hook.needs_overflow_compaction(&at), "570/600 到线");
        let over = vec![Message::user(padded(600))];
        assert!(hook.needs_overflow_compaction(&over));
        // 空历史不触发（也没有可压的东西）。
        assert!(!hook.needs_overflow_compaction(&[]));
    }
}

#[cfg(test)]
mod engine_tests {
    use std::sync::Arc;

    use roostbot_agent::engine::Engine;
    use roostbot_agent::event::AgentScope;
    use roostbot_agent::message::Message;
    use roostbot_agent::middleware::{MiddlewareChain, TurnCtx};
    use roostbot_agent::model::{ModelResponse, ScriptedModel};
    use roostbot_agent::sink::MemorySink;
    use roostbot_agent::tool::ToolRegistry;
    use roostbot_core::{RunId, ThreadId};

    use super::*;
    use crate::{CompactionError, CompactionOutcome, estimate_messages_tokens};

    fn padded(tokens: u32) -> String {
        "a".repeat((tokens * 4) as usize)
    }

    #[derive(Debug)]
    struct FailingCompactor;

    #[async_trait]
    impl Compactor for FailingCompactor {
        async fn compact(
            &self,
            _request: CompactionRequest,
        ) -> Result<CompactionOutcome, CompactionError> {
            Err(CompactionError::Unavailable("摘要模型 503".to_owned()))
        }
    }

    /// 摘要失败时回合仍然成功，而且发出去的是**兜底压缩后**的消息。
    #[tokio::test]
    async fn failing_summary_does_not_fail_the_turn() {
        let budget = TokenBudget {
            context_window: 600,
            reserve_output: 100,
            keep_recent: 100,
            warn_permille: 150,
        };
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![ModelResponse {
                text: Some("继续".to_owned()),
                ..ModelResponse::default()
            }])),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        )
        .with_compression(Arc::new(CompressionHook::new(budget, FailingCompactor)));
        let sink = MemorySink::default();
        let mut messages = vec![
            Message::user(padded(200)),
            Message::assistant(padded(200), Vec::new()),
            Message::user(padded(50)),
        ];
        let mut ctx = TurnCtx::new(
            AgentScope::root(ThreadId::now(), RunId::now()),
            messages.clone(),
            &sink,
        );
        let outcome = engine.run(&mut ctx).await.expect("压缩失败不能拖死回合");

        assert!(matches!(
            outcome,
            roostbot_agent::engine::EngineOutcome::Completed { .. }
        ));
        assert!(
            ctx.messages.len() < messages.len(),
            "兜底压缩应真的丢了旧 turn"
        );
        messages = ctx.messages;
        assert!(estimate_messages_tokens(&messages) <= budget.trigger_tokens());
    }
}
