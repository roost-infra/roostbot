//! 引擎侧压缩钩子的接线：**先摘要、后预算**，两条路都不会让回合失败。
//!
//! 顺序的理由：
//! - 摘要保住语义（用户改了哪些文件、任务目标是什么），是首选；
//! - 摘要要调模型，会超时、会 401、会返回空串——任何失败都必须还能继续跑，
//!   所以兜底是纯函数的 [`crate::compact_to_budget`]；
//! - 两条路都产出一条 `Compaction` 账本，用户看得见"上下文被压了"。

use std::time::Duration;

use async_trait::async_trait;
use roostbot_agent::compression::{
    CompactionHeader, CompactionStrategy, CompressionReport, ContextCompression,
};
use roostbot_agent::message::{Message, Role, summary_message};
use roostbot_agent::model::Usage;
use roostbot_telemetry::Telemetry;
use tracing::Instrument;

use crate::{
    CompactionMode, CompactionOutcome, CompactionRequest, Compactor, TokenBudget,
    compact_to_budget, estimate_messages_tokens,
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
    /// 压缩指标 / span 的出口；默认 disabled（测试零依赖）。
    telemetry: Telemetry,
}

impl<C: Compactor> CompressionHook<C> {
    #[must_use]
    pub fn new(budget: TokenBudget, compactor: C) -> Self {
        Self {
            budget,
            compactor,
            timeout: DEFAULT_COMPACTION_TIMEOUT,
            telemetry: Telemetry::disabled(),
        }
    }

    /// 覆盖摘要超时（测试压到毫秒级）。
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// 接上指标句柄（`spawn_run` 的构造点用；`disabled` 时全部 no-op）。
    #[must_use]
    pub fn with_telemetry(mut self, telemetry: Telemetry) -> Self {
        self.telemetry = telemetry;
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

    async fn compress(
        &self,
        messages: &mut Vec<Message>,
        header: &CompactionHeader,
    ) -> Option<CompressionReport> {
        // `compaction` span 覆盖"估算 → 摘要模型调用（可能 60s）→ 预算兜底"整段，
        // 是 `run` span 的子 span（`model.call` 由 agent 层在摘要调用上再套一层）。
        // 字段在拿到账本后回填；耗时就是 span 的时长。
        let span = tracing::info_span!(
            "compaction",
            strategy = tracing::field::Empty,
            tokens_before = tracing::field::Empty,
            tokens_after = tracing::field::Empty,
        );
        let report = self
            .compress_inner(messages, header)
            .instrument(span.clone())
            .await;
        if let Some(report) = &report {
            span.record("strategy", report.strategy.as_str());
            span.record("tokens_before", report.tokens_before);
            span.record("tokens_after", report.tokens_after);
            // 指标：每发生一次真压缩记一次；`context_tokens_after_compaction`
            // 与账本里的 `tokens_after` 同源（估算 token，不是 provider 计量）。
            self.telemetry.compaction(report.strategy.as_str());
            self.telemetry
                .context_tokens_after_compaction(u64::from(report.tokens_after));
        }
        report
    }
}

impl<C: Compactor> CompressionHook<C> {
    /// `compress` 的本体（span / 指标由上面的 trait 实现统一包住）。
    async fn compress_inner(
        &self,
        messages: &mut Vec<Message>,
        header: &CompactionHeader,
    ) -> Option<CompressionReport> {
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
            return self.budget_fallback(messages, tokens_before, None);
        };

        // 开头的 system 消息（若中间件插过）属于平台配置，不是历史，摘要不能吞掉它。
        let leading_system = messages
            .iter()
            .take_while(|message| message.role == Role::System)
            .count();
        if split > leading_system {
            let old = messages[leading_system..split].to_vec();
            // T8b：摘要请求复用本步请求的热前缀。
            // - `system` / `tools` 原样带上（与主请求逐字节相同）；
            // - 前导 system 消息作为 `system_messages` 重放（对话请求里 system
            //   就是消息列表第 0 条）；
            // - 被压缩段原文按原消息重放，最后由 compactor 追加一条指令。
            // 于是摘要请求 = 主请求的前缀 + 一条冷指令，服务端缓存可命中。
            let request = CompactionRequest {
                system: header.system.clone(),
                system_messages: messages[..leading_system].to_vec(),
                tools: header.tools.clone(),
                messages: old.clone(),
                target_tokens: summary_target(&self.budget),
                mode: CompactionMode::Inline,
            };
            // 摘要调用一旦真的发出去，token 就已经花了：即使摘要最后没被采用
            // （塞不进预算 / 超时前已返回），也要把 provider 上报的用量带进账本。
            let mut summary_usage: Option<Usage> = None;
            match tokio::time::timeout(self.timeout, self.compactor.compact(request)).await {
                Ok(Ok(outcome)) => {
                    let CompactionOutcome { summary, usage, .. } = outcome;
                    summary_usage = usage;
                    // 摘要 + 当前回合原文。只有真能塞进 usable 才接受；
                    // 塞不进就当作"摘要没成功"，继续走预算兜底（结果只会更小）。
                    let mut candidate = Vec::with_capacity(messages.len() - split + 2);
                    candidate.extend(messages[..leading_system].iter().cloned());
                    candidate.push(summary_message(summary.clone()));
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
                            summary: Some(summary),
                            usage: summary_usage,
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
            return self.budget_fallback(messages, tokens_before, summary_usage);
        }

        self.budget_fallback(messages, tokens_before, None)
    }
}

impl<C: Compactor> CompressionHook<C> {
    /// 兜底：纯函数，不碰模型。规则见 [`crate::compact_to_budget`]。
    ///
    /// `model_call_usage` 是**已经发生**的摘要调用用量（摘要被拒 / 没用上时
    /// 仍要计入账本，否则 token 花了却没人看见）。
    fn budget_fallback(
        &self,
        messages: &mut Vec<Message>,
        tokens_before: u32,
        model_call_usage: Option<Usage>,
    ) -> Option<CompressionReport> {
        let result = compact_to_budget(std::mem::take(messages), &self.budget);
        let dropped_turns = u32_from_usize(result.dropped_turns);
        *messages = result.messages;
        if dropped_turns == 0 {
            // 一条都没丢（例如只有一个巨大 turn）：不报"压缩过了"，否则用户会被
            // 反复告知"已经压缩"却看不到任何变化。下一次估算仍然超预算，但无可再压。
            //
            // 这条路径无法把已经发生的摘要用量带回去（账本只有 `Some` 才被引擎
            // 记录）：保留告警，别让少算变成静默事实（issue #229）。
            if model_call_usage.is_some() {
                tracing::warn!(
                    tokens_before,
                    "摘要调用已消耗 token，但预算兜底没有可丢弃的历史，账本无法记录这次用量"
                );
            }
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
            usage: model_call_usage,
        })
    }
}

fn u32_from_usize(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use roostbot_agent::message::Message;
    use roostbot_agent::model::{ModelResponse, ScriptedModel};

    use super::*;
    use crate::{CompactionError, CompactionOutcome, ModelCompactor, estimate_tokens};

    /// 没有 system/tools 的请求头（大多数预算/替换逻辑的测试不需要它们）。
    fn header() -> CompactionHeader {
        CompactionHeader::default()
    }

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
                    // issue #229：摘要调用也要带 provider 用量回账本。
                    usage: Some(Usage {
                        input_tokens: 42,
                        output_tokens: 7,
                        ..Usage::default()
                    }),
                }),
                Behavior::Fail => Err(CompactionError::Unavailable("401".to_owned())),
                Behavior::Slow => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Ok(CompactionOutcome {
                        summary: "迟到的摘要".to_owned(),
                        replaced: 1,
                        usage: None,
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
        assert!(hook.compress(&mut messages, &header()).await.is_none());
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
        let report = hook
            .compress(&mut messages, &header())
            .await
            .expect("应压缩");

        assert_eq!(report.strategy, CompactionStrategy::Summary);
        assert_eq!(report.dropped_turns, 2);
        assert_eq!(report.summary.as_deref(), Some("旧历史摘要"));
        assert_eq!(
            report.usage,
            Some(Usage {
                input_tokens: 42,
                output_tokens: 7,
                ..Usage::default()
            }),
            "摘要调用的 provider 用量必须回传（issue #229）"
        );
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
        let report = hook
            .compress(&mut messages, &header())
            .await
            .expect("应摘要压缩");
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

    /// 捕获 `CompactionRequest` 的假摘要器（验证热前缀参数）。
    #[derive(Debug, Clone)]
    struct RecordingCompactor {
        requests: Arc<Mutex<Vec<CompactionRequest>>>,
    }

    #[async_trait]
    impl Compactor for RecordingCompactor {
        async fn compact(
            &self,
            request: CompactionRequest,
        ) -> Result<CompactionOutcome, CompactionError> {
            self.requests.lock().expect("锁未被毒化").push(request);
            Ok(CompactionOutcome {
                summary: "旧历史摘要".to_owned(),
                replaced: 1,
                usage: None,
            })
        }
    }

    /// T8b：摘要请求必须带上**本步请求头**（system + tools）和前缀原文。
    #[tokio::test]
    async fn summary_request_reuses_the_current_request_header() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let hook = CompressionHook::new(
            budget(),
            RecordingCompactor {
                requests: Arc::clone(&seen),
            },
        );
        let tools = vec![roostbot_agent::tool::ToolSpec {
            name: "read_file".to_owned(),
            description: "读文件".to_owned(),
            parameters: serde_json::json!({ "type": "object" }),
        }];
        let header = CompactionHeader {
            system: Some("会话 system 字段".to_owned()),
            tools: tools.clone(),
        };
        let mut messages = vec![
            Message::system("会话级系统提示"),
            Message::user(padded(300)),
            Message::assistant(padded(100), Vec::new()),
            Message::user(padded(50)),
        ];
        let report = hook
            .compress(&mut messages, &header)
            .await
            .expect("应摘要压缩");
        assert_eq!(report.strategy, CompactionStrategy::Summary);
        assert_eq!(report.dropped_turns, 1);

        let request = seen
            .lock()
            .expect("锁未被毒化")
            .pop()
            .expect("一次摘要请求");
        assert_eq!(
            request.system.as_deref(),
            Some("会话 system 字段"),
            "system 字段必须与主请求逐字节相同"
        );
        assert_eq!(request.tools, tools, "tools 必须与主请求逐字节相同");
        assert_eq!(request.system_messages.len(), 1, "会话级 system 要重放");
        assert_eq!(request.system_messages[0].content, "会话级系统提示");
        assert_eq!(
            request.messages.len(),
            2,
            "被压缩段 = system 之后、最后一条 user 之前的历史"
        );
        assert_eq!(request.messages[0].content, padded(300));
        assert_eq!(request.messages[1].content, padded(100));
        // 当前回合的 user 不在被压缩段里。
        assert!(
            request.messages.iter().all(|m| m.content != padded(50)),
            "当前回合原文不能进摘要段"
        );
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
        let report = hook
            .compress(&mut messages, &header())
            .await
            .expect("兜底也应生效");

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
        let report = hook
            .compress(&mut messages, &header())
            .await
            .expect("超时也必须兜底");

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
        let report = hook
            .compress(&mut messages, &header())
            .await
            .expect("应兜底");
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
        assert!(hook.compress(&mut messages, &header()).await.is_none());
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
        let report = hook
            .compress(&mut messages, &header())
            .await
            .expect("应摘要压缩");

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
