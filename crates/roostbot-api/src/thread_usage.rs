//! 线程用量聚合：`GET /api/v1/threads/{thread_id}/usage` 的响应与纯计算。
//!
//! 输入是存储层的原始事实（[`ThreadUsageFacts`]：回合数 + 每个 run 的
//! [`Usage`]），输出是输入框上方状态栏要的那一个对象。除法 / 缺省 / 舍入
//! 全部集中在这里，路由与两种存储实现都不重复口径：
//!
//! - `cache_hit_ratio = Σ cache_read / Σ input`（`input = 0` → `null`）；
//! - `tokens_per_sec = Σ output / (Σ model_ms / 1000)`（`model_ms = 0` → `null`）；
//! - `context_used_tokens` 取**最近一个有用量的 run** 的 `input_tokens`
//!   （`input_tokens` 是 provider 的 `prompt_tokens`，即这一步实际喂进去的上下文）；
//! - `context_used_pct = context_used_tokens / context_window`（窗口未知 → `null`）。
//!
//! 旧数据（没有 `steps` / `model_ms` 的 run）经 `Usage` 的 `serde(default)`
//! 读成 0，因此状态栏不会因为一条历史 run 而 500。

use roostbot_core::Usage;
use roostbot_store::thread::ThreadUsageFacts;
use serde::{Deserialize, Serialize};

/// `GET /threads/{thread_id}/usage` 的响应形状（与前端 `ThreadUsage` 一一对应）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ThreadUsageView {
    pub turns: u32,
    pub steps: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    /// 前缀缓存命中率；没有输入（或没有 run）时 `null`。
    pub cache_hit_ratio: Option<f64>,
    /// 输出 token / 模型耗时；没有计时（旧数据）或没有 run 时 `null`。
    pub tokens_per_sec: Option<f64>,
    /// 线程当前模型的上下文窗口；目录里查不到时 0。
    pub context_window: u32,
    /// 最近一次有用量的 run 的输入 token。
    pub context_used_tokens: u64,
    /// 上下文占用比；窗口未知或没有 run 时 `null`。
    pub context_used_pct: Option<f64>,
    /// 线程当前模型 key；未设置且目录没有默认模型时 `null`。
    ///
    /// 注意这是**配置**（下一回合会用的模型），不是"最近实际服务的那个"。
    pub model: Option<String>,
    /// 最近一个有用量的 run **实际服务**的模型 key（issue #187）。
    ///
    /// 与 `model` 的区别正是降级的意义：主模型 429 切到候选之后，这个字段是
    /// 候选的 key。旧数据没有它 → `null`（未知，不是"没降级"）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_model: Option<String>,
    /// 这些回合一共发生了多少次模型降级（issue #187）。
    #[serde(default)]
    pub fallbacks: u32,
}

/// 把存储事实折算成状态栏对象。
///
/// `turns` 用存储的回合数（不是 `usages.len()`）：失败回合没有用量，但它仍是
/// 一轮对话，状态栏的"轮数"必须和历史页的 `turns` 对得上。
#[must_use]
#[allow(clippy::cast_precision_loss)] // 观察值，f64 精度足够
pub fn aggregate(
    facts: &ThreadUsageFacts,
    model: Option<String>,
    context_window: u32,
) -> ThreadUsageView {
    let mut totals = Usage::default();
    for usage in facts.usages.iter().flatten() {
        totals.add(usage.clone());
    }
    // `flatten` + `rev`：跳过失败 / 旧 run 的 `None`，取最近一次真实用量。
    let last = facts.usages.iter().rev().flatten().next();
    let last_input = last.map(|usage| usage.input_tokens);
    let context_used_tokens = last_input.unwrap_or(0);
    let context_used_pct = match last_input {
        Some(_) if context_window > 0 => {
            Some(context_used_tokens as f64 / f64::from(context_window))
        }
        _ => None,
    };
    ThreadUsageView {
        turns: facts.turns,
        steps: totals.steps,
        input_tokens: totals.input_tokens,
        output_tokens: totals.output_tokens,
        cache_read_tokens: totals.cache_read_tokens,
        cache_write_tokens: totals.cache_write_tokens,
        cache_hit_ratio: totals.cache_hit_ratio(),
        tokens_per_sec: totals.tokens_per_sec(),
        context_window,
        context_used_tokens,
        context_used_pct,
        model,
        // "实际服务的模型"取**最近一个有用量的 run**（与上下文占用的取法同源）：
        // 早期回合用的可能是别的模型，混起来没有意义。
        used_model: last.and_then(|usage| usage.model.clone()),
        fallbacks: totals.fallbacks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(turns: u32, usages: Vec<Option<Usage>>) -> ThreadUsageFacts {
        ThreadUsageFacts { turns, usages }
    }

    fn usage(input: u64, output: u64, cache_read: u64) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: cache_read,
            ..Usage::default()
        }
    }

    #[test]
    fn multi_turn_aggregation_sums_every_counter() {
        let facts = facts(
            3,
            vec![
                Some(Usage {
                    input_tokens: 100,
                    output_tokens: 20,
                    cache_read_tokens: 60,
                    cache_write_tokens: 4,
                    steps: 2,
                    model_ms: 1_000,
                    ..Usage::default()
                }),
                // 失败回合：没有用量，但占一轮。
                None,
                Some(Usage {
                    input_tokens: 300,
                    output_tokens: 40,
                    cache_read_tokens: 240,
                    cache_write_tokens: 0,
                    steps: 3,
                    model_ms: 2_000,
                    ..Usage::default()
                }),
            ],
        );
        let view = aggregate(&facts, Some("deepseek-chat".to_owned()), 65_536);
        assert_eq!(view.turns, 3, "轮数是存储的回合数，不是有用量的 run 数");
        assert_eq!(view.steps, 5);
        assert_eq!(view.input_tokens, 400);
        assert_eq!(view.output_tokens, 60);
        assert_eq!(view.cache_read_tokens, 300);
        assert_eq!(view.cache_write_tokens, 4);
        assert_eq!(view.model.as_deref(), Some("deepseek-chat"));
        assert!((view.cache_hit_ratio.unwrap() - 0.75).abs() < 1e-9);
        // 60 output / 3s
        assert!((view.tokens_per_sec.unwrap() - 20.0).abs() < 1e-9);
        assert_eq!(view.context_used_tokens, 300, "取最近一次 run 的输入");
        assert!((view.context_used_pct.unwrap() - 300.0 / 65_536.0).abs() < 1e-12);
    }

    #[test]
    fn cache_ratio_is_null_without_input_tokens() {
        let facts = facts(1, vec![Some(usage(0, 10, 40))]);
        let view = aggregate(&facts, None, 128_000);
        assert_eq!(view.cache_hit_ratio, None, "没有分母就没有命中率");
        assert_eq!(view.cache_read_tokens, 40);
    }

    #[test]
    fn tokens_per_sec_is_null_when_model_ms_is_zero() {
        let mut old = usage(1_000, 200, 900);
        old.model_ms = 0;
        let view = aggregate(&facts(1, vec![Some(old)]), None, 128_000);
        assert_eq!(
            view.tokens_per_sec, None,
            "旧 run 没有计时 → tok/s 未知，不是 0"
        );
        assert_eq!(view.output_tokens, 200);
    }

    #[test]
    fn context_pct_uses_the_last_run_not_the_sum() {
        let facts = facts(2, vec![Some(usage(1_000, 10, 0)), Some(usage(250, 10, 0))]);
        let view = aggregate(&facts, None, 1_000);
        assert_eq!(view.context_used_tokens, 250);
        assert!((view.context_used_pct.unwrap() - 0.25).abs() < 1e-9);
        assert_eq!(view.input_tokens, 1_250, "总量仍是求和");
    }

    #[test]
    fn context_pct_is_null_when_window_or_runs_are_missing() {
        let unknown_window = aggregate(&facts(1, vec![Some(usage(100, 10, 0))]), None, 0);
        assert_eq!(unknown_window.context_window, 0);
        assert_eq!(unknown_window.context_used_tokens, 100);
        assert_eq!(
            unknown_window.context_used_pct, None,
            "窗口未知时不能编一个占比"
        );

        let no_runs = aggregate(&ThreadUsageFacts::default(), None, 0);
        assert_eq!(no_runs.context_used_pct, None);
    }

    #[test]
    fn no_runs_is_all_zero_and_null() {
        let view = aggregate(
            &ThreadUsageFacts::default(),
            Some("deepseek-chat".to_owned()),
            65_536,
        );
        assert_eq!(view.turns, 0);
        assert_eq!(view.steps, 0);
        assert_eq!(view.input_tokens, 0);
        assert_eq!(view.output_tokens, 0);
        assert_eq!(view.cache_read_tokens, 0);
        assert_eq!(view.cache_write_tokens, 0);
        assert_eq!(view.cache_hit_ratio, None);
        assert_eq!(view.tokens_per_sec, None);
        assert_eq!(view.context_used_tokens, 0);
        assert_eq!(view.context_used_pct, None);
    }

    /// issue #187：降级观测。`fallbacks` 跨回合累加，`used_model` 取最近那个 run。
    #[test]
    fn fallback_observability_is_aggregated_and_reports_the_serving_model() {
        let older = Usage {
            input_tokens: 100,
            fallbacks: 1,
            model: Some("deepseek-reasoner".to_owned()),
            ..Usage::default()
        };
        // 最近一个 run 没有降级，但也没记模型（旧数据）→ used_model 仍是未知。
        let newer = Usage {
            input_tokens: 50,
            ..Usage::default()
        };
        let view = aggregate(&facts(2, vec![Some(older.clone()), Some(newer)]), None, 0);
        assert_eq!(view.fallbacks, 1, "降级次数跨回合累加");
        assert_eq!(
            view.used_model, None,
            "最近那个 run 没记模型 = 未知，不是沿用旧的"
        );

        let view = aggregate(&facts(1, vec![Some(older)]), None, 0);
        assert_eq!(view.fallbacks, 1);
        assert_eq!(view.used_model.as_deref(), Some("deepseek-reasoner"));
    }

    /// 旧 run（`Usage` 加上 `steps` / `model_ms` 之前写的 JSON）必须可读。
    #[test]
    fn legacy_usage_without_new_fields_reads_as_zero() {
        let legacy = serde_json::json!({
            "input_tokens": 1_200,
            "output_tokens": 340,
            "cache_read_tokens": 900,
            "cache_write_tokens": 50,
            "estimated": false,
        });
        let usage: Usage = serde_json::from_value(legacy).expect("旧数据可读");
        assert_eq!(usage.steps, 0);
        assert_eq!(usage.model_ms, 0);
        assert_eq!(usage.output_tokens, 340);

        let view = aggregate(&facts(1, vec![Some(usage)]), None, 0);
        assert_eq!(view.tokens_per_sec, None);
        assert_eq!(view.steps, 0);
        assert_eq!(view.input_tokens, 1_200);
        assert!((view.cache_hit_ratio.unwrap() - 0.75).abs() < 1e-9);
    }

    #[test]
    fn view_serializes_with_the_contract_keys() {
        let view = aggregate(&ThreadUsageFacts::default(), None, 1_000);
        let json = serde_json::to_value(&view).expect("序列化");
        for key in [
            "turns",
            "steps",
            "input_tokens",
            "output_tokens",
            "cache_read_tokens",
            "cache_write_tokens",
            "cache_hit_ratio",
            "tokens_per_sec",
            "context_window",
            "context_used_tokens",
            "context_used_pct",
            "model",
        ] {
            assert!(json.get(key).is_some(), "响应缺字段: {key}");
        }
        assert_eq!(json["model"], serde_json::Value::Null);
        assert_eq!(json["cache_hit_ratio"], serde_json::Value::Null);
    }
}
