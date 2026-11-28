//! symbol → shard 的稳定分片，以及 symbol → 市场/交易所时区的小工具。
//!
//! 分片只用 symbol 的 FNV-1a 哈希：同一个 symbol 在 API 节点、poller、WS
//! 连接三处一定落到同一个 shard，不依赖进程内随机盐（否则多实例的
//! `md:interest:{shard}` 会各写一份，上游负载就按实例数放大了）。

/// 一个 symbol 的 shard：FNV-1a 64 位哈希对 shard 数取模。
///
/// `shards` 必须 > 0（配置解析时保证）。
#[must_use]
pub fn shard_of(symbol: &str, shards: u32) -> u32 {
    debug_assert!(shards > 0, "shard 数必须 > 0");
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in symbol.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (hash % u64::from(shards.max(1))) as u32
}

/// 标的所属市场，用于 tick 的 `market` 字段（前端按市场选时区 / 币种）。
///
/// 规则与 `roostbot-market` 的 symbol 解析一致：后缀优先，纯数字按 A 股，
/// 其余按美股。**不联网**、不猜：只做形状判断，真正的 secid 解析仍由上游
/// provider 负责。
#[must_use]
pub fn market_of(symbol: &str) -> &'static str {
    let upper = symbol.trim().to_ascii_uppercase();
    // 按最后一个点取后缀，而不是逐个 `ends_with(".XX")`：同一条规则既覆盖
    // 交易所后缀，也不触发"字符串看着像文件扩展名"的静态检查误报。
    if let Some((_, suffix)) = upper.rsplit_once('.') {
        match suffix {
            "HK" => return "hk",
            "SH" | "SS" | "SZ" | "BJ" => return "cn",
            _ => {}
        }
    }
    let code = upper.strip_suffix(".US").unwrap_or(&upper);
    if !code.is_empty() && code.chars().all(|ch| ch.is_ascii_digit()) {
        return "cn";
    }
    "us"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shard_is_stable_and_in_range() {
        for symbol in ["AAPL", "600519", "00700.HK", "GSPC"] {
            let shard = shard_of(symbol, 4);
            assert_eq!(shard, shard_of(symbol, 4), "同 symbol 必须同 shard");
            assert!(shard < 4);
        }
        // 不同 symbol 通常落在不同 shard；这里只断言"存在分布"，不碰运气。
        let shards: std::collections::BTreeSet<u32> = ["AAPL", "MSFT", "TSLA", "600519"]
            .iter()
            .map(|symbol| shard_of(symbol, 4))
            .collect();
        assert!(shards.len() > 1, "4 个 symbol 不应全落一个 shard");
    }

    #[test]
    fn market_is_derived_from_shape_only() {
        assert_eq!(market_of("AAPL"), "us");
        assert_eq!(market_of("aapl.us"), "us");
        assert_eq!(market_of("600519"), "cn");
        assert_eq!(market_of("600519.SH"), "cn");
        assert_eq!(market_of("000001.SZ"), "cn");
        assert_eq!(market_of("00700.HK"), "hk");
        assert_eq!(market_of("GSPC"), "us");
    }
}
