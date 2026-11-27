//! 规范化用量。**跨 provider 的唯一计量口径**。
//!
//! 各家字段不同（输入/输出、缓存读/写、思考 token 是否单列），
//! 全部在这里归一，计费与预算只认这一个类型。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// 命中提示缓存的输入 token（通常按折扣计价）。
    pub cache_read_tokens: u64,
    /// 写入缓存的输入 token（通常加价）。
    pub cache_write_tokens: u64,
    /// 是否来自估算而非 provider 上报。估算值不能用于计费。
    pub estimated: bool,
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
}
