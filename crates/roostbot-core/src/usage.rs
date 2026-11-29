//! 规范化用量。**跨 provider 的唯一计量口径**。
//!
//! 各家字段不同（输入/输出、缓存读/写、思考 token 是否单列），
//! 全部在这里归一，计费与预算只认这一个类型。

use serde::{Deserialize, Serialize};

/// 为什么不再 `Copy`：`model` 是降级链上**实际出活**的那个模型的 key（动态字符串）。
/// 它是 issue #187 的观测要求（"usage 里记录实际使用的 model"），留在用量里才能跟着
/// `runs.usage` 一起持久化、一起被 `GET /runs/{id}` 透出。代价是少数 `*usage`
/// 变成 `.clone()`，都在同一次改动里。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// 命中提示缓存的输入 token（通常按折扣计价）。
    pub cache_read_tokens: u64,
    /// 写入缓存的输入 token（通常加价）。
    pub cache_write_tokens: u64,
    /// 是否来自估算而非 provider 上报。估算值不能用于计费。
    pub estimated: bool,
    /// 这个回合里模型循环跑了多少步（= 多少次模型调用）。
    ///
    /// 由 `roostbot-agent::Engine` 在回合内累计。provider 上报的单次响应用量
    /// 恒为 0（模型不知道自己在循环里的第几步），只有回合汇总有值。
    /// `serde(default)`：旧库 / 旧客户端没有这个字段也能读。
    #[serde(default)]
    pub steps: u32,
    /// 这个回合花在模型调用上的总耗时（毫秒）。
    ///
    /// 由引擎用 `Instant` 计量（含可重试错误的退避），**不是** API 层的流式
    /// metrics：`GET /runs/{id}` 与 `GET /threads/{id}/usage` 读的是持久化后的
    /// 这份值，进程重启也不会丢。`serde(default)`：旧数据可读。
    #[serde(default)]
    pub model_ms: u64,
    /// 本回合**实际服务**的模型目录 key（issue #187）。
    ///
    /// 降级发生过时它是最后接住的那个候选，而不是起跑时选的主模型——这是
    /// "主模型 429 切了过去，账单/日志到底算谁的" 的唯一可信来源。
    /// 由引擎在每次成功响应后写（**最后一步赢**）；provider 上报的单次用量里
    /// 恒为 `None`（适配器不知道目录 key）。`serde(default)`：旧数据读成 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 本回合发生了几次模型降级（`model_fallback` 事件的次数，issue #187）。
    #[serde(default)]
    pub fallbacks: u32,
    /// 本回合真正附进模型请求的图片数量（issue #191）。
    ///
    /// 只统计 `ImageCapture` 注入的多模态内容；零值不序列化，旧客户端 / 旧库
    /// 看到的 JSON 形状逐字节不变。用户上传的图片走消息本身，不在这里重复计数。
    #[serde(default, skip_serializing_if = "is_zero")]
    pub image_count: u32,
    /// 本回合附进模型请求的图片字节数（解码后大小，不是 base64 长度）。
    #[serde(default, skip_serializing_if = "is_zero")]
    pub image_bytes: u64,
}

/// serde 的 `skip_serializing_if` 固定以 `&T` 调用，签名写不成按值。
/// 这里用泛型避开 `clippy::trivially_copy_pass_by_ref`（它只盯具体 Copy 类型）。
fn is_zero<T: PartialEq + Default>(value: &T) -> bool {
    *value == T::default()
}

impl Usage {
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    /// 可计费 token：估算值不参与计费。
    #[must_use]
    pub const fn billable(&self) -> u64 {
        if self.estimated { 0 } else { self.total() }
    }

    /// 前缀缓存命中率：`cache_read_tokens / input_tokens`。
    ///
    /// **唯一口径**：`input_tokens` 是 provider 上报的 `prompt_tokens`（含命中部分），
    /// 所以这个比值天然 ≤ 1；输入为 0（空请求）没有命中率可言，返回 `None`。
    ///
    /// 只用于观察与告警（服务端前缀缓存是自动的），**不能用于计费**：计费仍按
    /// 各字段原值。回合级汇总与单步指标都用这一个实现，避免两处算法漂移。
    #[must_use]
    #[allow(clippy::cast_precision_loss)] // 用量是观察值，f64 精度足够
    pub fn cache_hit_ratio(&self) -> Option<f64> {
        (self.input_tokens > 0).then(|| self.cache_read_tokens as f64 / self.input_tokens as f64)
    }

    /// 输出 token 速率（tok/s）。`model_ms = 0`（没有计时 / 旧数据）时无速率可言。
    #[must_use]
    #[allow(clippy::cast_precision_loss)] // 观察值，f64 精度足够
    pub fn tokens_per_sec(&self) -> Option<f64> {
        (self.model_ms > 0).then(|| self.output_tokens as f64 / (self.model_ms as f64 / 1_000.0))
    }

    pub fn add(&mut self, other: Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
        // 只要有一项是估算，整条用量就不能算精确。
        self.estimated = self.estimated || other.estimated;
        self.steps = self.steps.saturating_add(other.steps);
        self.model_ms = self.model_ms.saturating_add(other.model_ms);
        self.fallbacks = self.fallbacks.saturating_add(other.fallbacks);
        // 合并口径：**后写的赢**。回合汇总按步累加，所以留下的是最后一步真正
        // 服务的模型；线程级聚合（多回合）同样取最近一个有值的那一回合——
        // "实际使用" 本来就是时点事实，加起来没有意义。
        if other.model.is_some() {
            self.model = other.model;
        }
        self.image_count = self.image_count.saturating_add(other.image_count);
        self.image_bytes = self.image_bytes.saturating_add(other.image_bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimated_usage_is_not_billable() {
        let usage = Usage {
            input_tokens: 100,
            output_tokens: 50,
            estimated: true,
            ..Usage::default()
        };
        assert_eq!(usage.total(), 150);
        assert_eq!(usage.billable(), 0);
    }

    #[test]
    fn cache_hit_ratio_is_cache_read_over_input() {
        let usage = Usage {
            input_tokens: 200,
            cache_read_tokens: 150,
            ..Usage::default()
        };
        assert_eq!(usage.cache_hit_ratio(), Some(0.75));
        assert_eq!(
            Usage::default().cache_hit_ratio(),
            None,
            "没有输入就没有分母"
        );
        // 坏数据（cached > input）不 panic：比值 > 1 原样暴露，交给上层判断。
        let bad = Usage {
            input_tokens: 10,
            cache_read_tokens: 20,
            ..Usage::default()
        };
        assert_eq!(bad.cache_hit_ratio(), Some(2.0));
    }

    #[test]
    fn add_propagates_estimated_flag() {
        let mut total = Usage::default();
        total.add(Usage {
            input_tokens: 10,
            ..Usage::default()
        });
        total.add(Usage {
            output_tokens: 5,
            estimated: true,
            ..Usage::default()
        });
        assert_eq!(total.total(), 15);
        assert!(total.estimated, "混入估算值后整体不再精确");
    }

    #[test]
    fn add_sums_steps_and_model_ms() {
        let mut total = Usage {
            steps: 2,
            model_ms: 1_500,
            ..Usage::default()
        };
        total.add(Usage {
            steps: 3,
            model_ms: 2_500,
            ..Usage::default()
        });
        assert_eq!(total.steps, 5);
        assert_eq!(total.model_ms, 4_000);
    }

    #[test]
    fn tokens_per_sec_needs_elapsed_time() {
        let usage = Usage {
            output_tokens: 300,
            model_ms: 1_500,
            ..Usage::default()
        };
        assert_eq!(usage.tokens_per_sec(), Some(200.0));
        assert_eq!(
            Usage {
                output_tokens: 300,
                ..Usage::default()
            }
            .tokens_per_sec(),
            None,
            "旧数据没有 model_ms：速率未知，不是 0"
        );
    }

    /// issue #39：加上 `steps` / `model_ms` 之前写进 `runs.usage` 的 JSON 必须可读。
    #[test]
    fn new_fields_default_when_absent_from_old_json() {
        let legacy = serde_json::json!({
            "input_tokens": 10,
            "output_tokens": 5,
            "cache_read_tokens": 0,
            "cache_write_tokens": 0,
            "estimated": false
        });
        let usage: Usage = serde_json::from_value(legacy).expect("旧 JSON 可读");
        assert_eq!(usage.steps, 0);
        assert_eq!(usage.model_ms, 0);
        assert_eq!(usage.total(), 15);

        let fresh = serde_json::to_value(Usage {
            steps: 4,
            model_ms: 900,
            ..Usage::default()
        })
        .expect("序列化");
        assert_eq!(fresh["steps"], 4);
        assert_eq!(fresh["model_ms"], 900);
    }

    /// issue #187：降级观测。旧 JSON（没有这两个字段）读成"没有降级过 / 模型未知"。
    #[test]
    fn fallback_observability_defaults_and_survives_json() {
        let legacy = serde_json::json!({
            "input_tokens": 10,
            "output_tokens": 5,
            "cache_read_tokens": 0,
            "cache_write_tokens": 0,
            "estimated": false
        });
        let usage: Usage = serde_json::from_value(legacy).expect("旧 JSON 可读");
        assert_eq!(usage.fallbacks, 0);
        assert_eq!(usage.model, None);

        // 写进 runs.usage 之后要能原样读回来（观测字段必须持久化）。
        let degraded = Usage {
            input_tokens: 10,
            fallbacks: 1,
            model: Some("deepseek-reasoner".to_owned()),
            ..Usage::default()
        };
        let json = serde_json::to_value(&degraded).expect("序列化");
        assert_eq!(json["fallbacks"], 1);
        assert_eq!(json["model"], "deepseek-reasoner");
        assert_eq!(
            serde_json::from_value::<Usage>(json).expect("读回"),
            degraded
        );
    }

    /// 累加口径：降级次数相加，`model` 取**最后一次**有值的（实际服务的那个）。
    #[test]
    fn add_keeps_the_last_served_model_and_sums_fallbacks() {
        let mut total = Usage {
            model: Some("deepseek-chat".to_owned()),
            ..Usage::default()
        };
        // provider 上报的单次用量不带 model：不能把已有的值冲掉。
        total.add(Usage {
            input_tokens: 10,
            ..Usage::default()
        });
        assert_eq!(total.model.as_deref(), Some("deepseek-chat"));

        // 降级到另一个模型之后的一步：后写的赢。
        total.add(Usage {
            fallbacks: 1,
            model: Some("deepseek-reasoner".to_owned()),
            ..Usage::default()
        });
        assert_eq!(total.model.as_deref(), Some("deepseek-reasoner"));
        assert_eq!(total.fallbacks, 1);
        assert_eq!(total.input_tokens, 10);
    }
}
