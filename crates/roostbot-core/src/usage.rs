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
    /// 逐模型用量（issue #229）。空 = 旧数据 / 没有模型调用。
    ///
    /// 每个成功响应记一条，**不按模型合并**：降级链上主模型与候选各自的
    /// token 分别落在各自的条目里，Console 才能按模型分别计价。空列表不序列化，
    /// 旧客户端 / 旧库看到的 JSON 形状不变。
    ///
    /// 子代理的调用在**父 run 收口时**归集进来（来源标记保持 `source =
    /// "subagent"`），子 run 上仍保留同一批条目的原始副本；两个副本的
    /// [`ModelUsage::call_id`] 相同，计价侧按它去重即可避免重复计价。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_usage: Vec<ModelUsage>,
}

/// 一次模型调用的用量切片（issue #229）：**逐模型计价的输入**。
///
/// 与 [`Usage`] 的聚合值同源：一个回合里所有条目的 token 之和必须等于
/// [`Usage`] 顶层的同名计数（见 [`Usage::model_usage_is_consistent`]）。
/// 估算条目（`estimated = true`）不能用于计费，沿用 [`Usage::billable`] 的规则。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsage {
    /// 这次调用的稳定标识（UUID v7）。同一次调用被归集到父 run 时**保持同一个
    /// 值**，计价侧按它去重，避免父 / 子 run 各记一次造成重复计价。
    ///
    /// 旧数据（本字段引入前）是 `None`：没有跨 run 的副本，天然不需要去重。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    /// 目录（`models.json`）里的 provider 名。未知时为 `None`（旧数据 / 测试装配）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// 目录 key（`models.json` 的 key，不是 provider 的 `model_id`）。
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// 命中提示缓存的输入 token。
    pub cache_read_tokens: u64,
    /// 写入缓存的输入 token。
    pub cache_write_tokens: u64,
    /// 是否来自估算而非 provider 上报。估算值不能用于计费。
    #[serde(default)]
    pub estimated: bool,
    /// 这次调用是否走用户自带的 key（BYOK）。默认 `false`。
    #[serde(default)]
    pub byok: bool,
    /// 调用来源：`None` = 主回合，`Some("subagent")` = 子代理派生的回合。
    ///
    /// 子代理在存储上是独立 run；这个字段让计价侧能把它的用量与来源对上，
    /// 而不会把不同来源的用量混成一个模型条目。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl ModelUsage {
    /// 从一次响应的聚合用量切出逐模型条目。
    #[must_use]
    pub fn from_usage(
        usage: &Usage,
        model: impl Into<String>,
        provider: Option<String>,
        source: Option<String>,
        byok: bool,
    ) -> Self {
        Self {
            // 每次成功调用一个稳定 id：归集到父 run 的副本沿用这个值，计价侧据此去重。
            call_id: Some(uuid::Uuid::now_v7().to_string()),
            provider,
            model: model.into(),
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            estimated: usage.estimated,
            byok,
            source,
        }
    }

    #[must_use]
    pub const fn total(&self) -> u64 {
        // `input_tokens` **已含**命中/写入缓存的输入（见 [`Usage::cache_hit_ratio`] 的口径），
        // 所以这里只能加 output——再加 cache 就是把同一批 token 数两遍。
        self.input_tokens.saturating_add(self.output_tokens)
    }

    /// 可计费 token：估算值不参与计费。
    #[must_use]
    pub const fn billable(&self) -> u64 {
        if self.estimated { 0 } else { self.total() }
    }
}

/// serde 的 `skip_serializing_if` 固定以 `&T` 调用，签名写不成按值。
/// 这里用泛型避开 `clippy::trivially_copy_pass_by_ref`（它只盯具体 Copy 类型）。
fn is_zero<T: PartialEq + Default>(value: &T) -> bool {
    *value == T::default()
}

impl Usage {
    #[must_use]
    pub const fn total(&self) -> u64 {
        // `input_tokens` **已含**命中/写入缓存的输入（见 [`Usage::cache_hit_ratio`] 的口径），
        // 所以这里只能加 output——再加 cache 就是把同一批 token 数两遍。
        self.input_tokens.saturating_add(self.output_tokens)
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

    /// 逐模型条目的 token 求和：`(input, output, cache_read, cache_write)`。
    ///
    /// 与顶层计数的口径完全相同（都是 provider 上报的原值）。旧数据没有
    /// `model_usage`，求和是零，不能据此判断"没有用量"。
    #[must_use]
    pub fn model_usage_sum(&self) -> (u64, u64, u64, u64) {
        self.model_usage.iter().fold(
            (0, 0, 0, 0),
            |(input, output, cache_read, cache_write), entry| {
                (
                    input.saturating_add(entry.input_tokens),
                    output.saturating_add(entry.output_tokens),
                    cache_read.saturating_add(entry.cache_read_tokens),
                    cache_write.saturating_add(entry.cache_write_tokens),
                )
            },
        )
    }

    /// 逐模型求和是否与顶层聚合值一致（issue #229 的告警判据）。
    ///
    /// 空 `model_usage` 视为一致：旧数据 / 没有模型调用的回合没有可对账的条目。
    #[must_use]
    pub fn model_usage_is_consistent(&self) -> bool {
        if self.model_usage.is_empty() {
            return true;
        }
        self.model_usage_sum()
            == (
                self.input_tokens,
                self.output_tokens,
                self.cache_read_tokens,
                self.cache_write_tokens,
            )
    }

    /// 把**另一个 run** 的逐模型条目归集进本 run（issue #229 的子代理归集）。
    ///
    /// 只并条目与四个 token 计数：`steps` / `model_ms` / `model` / `fallbacks`
    /// 是每个 run 自己的事实，混加会让"本回合跑了几步 / 实际服务模型"失真。
    /// token 计数取**条目求和**而不是子 run 的顶层值，保证并入后
    /// [`Usage::model_usage_is_consistent`] 仍然成立。
    ///
    /// 子 run 没有任何条目（旧数据 / 没有模型调用）时不并——顶层计数因此不会
    /// 出现"多了 token 却没有对应条目"的破口。返回是否并入。
    pub fn absorb_model_usage(&mut self, other: &Self) -> bool {
        if other.model_usage.is_empty() {
            return false;
        }
        let (input, output, cache_read, cache_write) = other.model_usage_sum();
        self.input_tokens = self.input_tokens.saturating_add(input);
        self.output_tokens = self.output_tokens.saturating_add(output);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(cache_read);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(cache_write);
        // 条目原样搬过来：`call_id` / `source` 保持不变，计价侧既能把来源对上，
        // 也能按 `call_id` 对父 / 子 run 的同一笔调用去重。
        self.model_usage.extend(other.model_usage.iter().cloned());
        true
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
        // 逐模型条目不合并、不丢：降级链上每个模型 / 每个来源都必须能单独计价。
        self.model_usage.extend(other.model_usage);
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

    /// issue #229：逐模型求和必须与顶层聚合值一致。
    #[test]
    fn model_usage_sum_matches_aggregate_totals() {
        let usage = Usage {
            input_tokens: 30,
            output_tokens: 12,
            cache_read_tokens: 8,
            cache_write_tokens: 2,
            model_usage: vec![
                ModelUsage {
                    provider: Some("primary-provider".to_owned()),
                    model: "primary-model".to_owned(),
                    input_tokens: 10,
                    output_tokens: 5,
                    cache_read_tokens: 3,
                    cache_write_tokens: 1,
                    ..ModelUsage::default()
                },
                ModelUsage {
                    provider: Some("backup-provider".to_owned()),
                    model: "backup-model".to_owned(),
                    input_tokens: 20,
                    output_tokens: 7,
                    cache_read_tokens: 5,
                    cache_write_tokens: 1,
                    ..ModelUsage::default()
                },
            ],
            ..Usage::default()
        };
        assert_eq!(usage.model_usage_sum(), (30, 12, 8, 2));
        assert!(usage.model_usage_is_consistent());

        let broken = Usage {
            input_tokens: 31,
            ..usage
        };
        assert!(!broken.model_usage_is_consistent());
    }

    /// issue #229：累加时逐模型条目原样拼接（不合并成一条）。
    #[test]
    fn add_appends_model_usage_and_keeps_the_sum_consistent() {
        let mut total = Usage::default();
        total.add(Usage {
            input_tokens: 3,
            output_tokens: 1,
            model_usage: vec![ModelUsage {
                model: "primary-model".to_owned(),
                input_tokens: 3,
                output_tokens: 1,
                ..ModelUsage::default()
            }],
            ..Usage::default()
        });
        total.add(Usage {
            input_tokens: 7,
            output_tokens: 2,
            model_usage: vec![ModelUsage {
                model: "backup-model".to_owned(),
                input_tokens: 7,
                output_tokens: 2,
                ..ModelUsage::default()
            }],
            ..Usage::default()
        });

        assert_eq!(total.model_usage.len(), 2, "两个模型分别保留");
        assert_eq!(total.model_usage[0].model, "primary-model");
        assert_eq!(total.model_usage[1].model, "backup-model");
        assert_eq!(total.model_usage_sum(), (10, 3, 0, 0));
        assert_eq!(
            total.model_usage_sum(),
            (
                total.input_tokens,
                total.output_tokens,
                total.cache_read_tokens,
                total.cache_write_tokens,
            )
        );
        assert!(total.model_usage_is_consistent());
    }

    /// issue #229：每次成功调用拿一个稳定且唯一 `call_id`，它是跨 run 去重的键。
    #[test]
    fn from_usage_assigns_a_unique_call_id() {
        let usage = Usage {
            input_tokens: 10,
            output_tokens: 2,
            ..Usage::default()
        };
        let first = ModelUsage::from_usage(&usage, "deepseek-chat", None, None, false);
        let second = ModelUsage::from_usage(&usage, "deepseek-chat", None, None, false);
        assert!(first.call_id.is_some(), "新条目必须有稳定标识");
        assert_ne!(first.call_id, second.call_id, "两次调用不能撞 id");
    }

    /// issue #229：父 run 归集子代理条目时，token 与条目一起并入，且
    /// `steps` / `model` 这类"每个 run 自己的事实"不被污染。
    #[test]
    fn absorb_model_usage_merges_entries_and_keeps_aggregate_consistent() {
        let child_entry = ModelUsage {
            call_id: Some("call-child".to_owned()),
            provider: Some("deepseek".to_owned()),
            model: "deepseek-chat".to_owned(),
            input_tokens: 100,
            output_tokens: 20,
            cache_read_tokens: 40,
            cache_write_tokens: 2,
            source: Some("subagent".to_owned()),
            ..ModelUsage::default()
        };
        let child = Usage {
            input_tokens: 100,
            output_tokens: 20,
            cache_read_tokens: 40,
            cache_write_tokens: 2,
            steps: 3,
            model: Some("deepseek-chat".to_owned()),
            model_usage: vec![child_entry.clone()],
            ..Usage::default()
        };
        let mut parent = Usage {
            input_tokens: 5,
            output_tokens: 1,
            steps: 1,
            model: Some("deepseek-reasoner".to_owned()),
            model_usage: vec![ModelUsage {
                call_id: Some("call-parent".to_owned()),
                model: "deepseek-reasoner".to_owned(),
                input_tokens: 5,
                output_tokens: 1,
                ..ModelUsage::default()
            }],
            ..Usage::default()
        };

        assert!(parent.absorb_model_usage(&child));
        assert_eq!(parent.input_tokens, 105);
        assert_eq!(parent.output_tokens, 21);
        assert_eq!(parent.cache_read_tokens, 40);
        assert_eq!(parent.cache_write_tokens, 2);
        assert_eq!(parent.steps, 1, "父 run 的步数不因子代理而变");
        assert_eq!(
            parent.model.as_deref(),
            Some("deepseek-reasoner"),
            "实际服务模型仍是父 run 自己的"
        );
        assert_eq!(parent.model_usage.len(), 2);
        assert_eq!(parent.model_usage[1], child_entry, "调用身份与来源原样保留");
        assert_eq!(parent.model_usage[1].call_id.as_deref(), Some("call-child"));
        assert!(parent.model_usage_is_consistent());

        // 没有条目的旧数据不并入：否则顶层 token 会多出来却没有对账条目。
        let before = parent.clone();
        assert!(!parent.absorb_model_usage(&Usage {
            input_tokens: 999,
            ..Usage::default()
        }));
        assert_eq!(parent, before);
    }

    /// issue #229：估算条目按条不参与计费，且不影响顶层 `estimated` 的传播。
    #[test]
    fn estimated_model_usage_is_not_billable() {
        let entry = ModelUsage {
            model: "estimated-model".to_owned(),
            input_tokens: 100,
            output_tokens: 50,
            estimated: true,
            ..ModelUsage::default()
        };
        assert_eq!(entry.total(), 150);
        assert_eq!(entry.billable(), 0);

        let mut total = Usage::default();
        total.add(Usage {
            estimated: true,
            model_usage: vec![entry],
            ..Usage::default()
        });
        assert!(total.estimated);
    }

    /// issue #229：旧 JSON 没有 `model_usage` 也能读；新 JSON 可往返。
    #[test]
    fn model_usage_defaults_for_legacy_json_and_survives_roundtrip() {
        let legacy = serde_json::json!({
            "input_tokens": 10,
            "output_tokens": 5,
            "cache_read_tokens": 0,
            "cache_write_tokens": 0,
            "estimated": false
        });
        let usage: Usage = serde_json::from_value(legacy).expect("旧 JSON 可读");
        assert!(usage.model_usage.is_empty());

        let fresh = Usage {
            input_tokens: 10,
            model_usage: vec![ModelUsage {
                call_id: Some("call-229".to_owned()),
                provider: Some("deepseek".to_owned()),
                model: "deepseek-chat".to_owned(),
                input_tokens: 10,
                source: Some("subagent".to_owned()),
                byok: true,
                ..ModelUsage::default()
            }],
            ..Usage::default()
        };
        let json = serde_json::to_value(&fresh).expect("序列化");
        assert_eq!(json["model_usage"][0]["call_id"], "call-229");
        assert_eq!(json["model_usage"][0]["provider"], "deepseek");
        assert_eq!(json["model_usage"][0]["source"], "subagent");
        assert_eq!(json["model_usage"][0]["byok"], true);
        assert_eq!(serde_json::from_value::<Usage>(json).expect("读回"), fresh);

        let empty = serde_json::to_value(Usage::default()).expect("序列化");
        assert!(
            empty.get("model_usage").is_none(),
            "空列表不序列化，旧客户端形状不变"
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
