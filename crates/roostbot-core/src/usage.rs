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
