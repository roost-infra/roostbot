//! symbol → 东方财富 secid 的解析（内置映射 + 后缀规则 + 搜索反查缓存）。
//!
//! secid 的形状是 `<market>.<code>`：
//!
//! | 市场 | market | 例 |
//! |---|---|---|
//! | 美股（NASDAQ / NYSE / AMEX） | 105 / 106 / 107 | `105.AAPL` |
//! | 美股指数 | 100 | `100.SPX` / `100.NDX` / `100.DJIA` / `100.RUT` / `100.VIX` |
//! | 上交所（A 股 / 指数） | 1 | `1.600519` / `1.000300` |
//! | 深交所（A 股 / 指数） | 0 | `0.000001` / `0.399001` |
//! | 港股 | 116 | `116.00700` |
//!
//! 解析顺序（[`EastmoneyProvider::resolve_secid`](crate::EastmoneyProvider)）：
//! 1. 内置表（`GSPC`→`100.SPX`、`600519.SH`→`1.600519`、`000001` 按股票 /
//!    指数分开解析等）；
//! 2. 后缀（`.SH`/`.SS`/`.SZ`/`.BJ`/`.HK`）；
//! 3. 纯数字代码的沪深推断（6/9/5 开头 → 沪，其余 → 深；指数 399/899 → 深）；
//! 4. 以上都没命中 → 搜索接口反查（结果按 [`SecIdCache`] 缓存，正负都缓存）。
//!
//! 未知标的最终返回 [`MarketError::NotFound`](crate::MarketError::NotFound)，
//! 而不是"猜一个 secid 去试"。

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::InstrumentKind;

/// 东方财富 secid。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SecId {
    /// 市场号（见模块文档）。
    pub market: u32,
    /// 代码（美股是 ticker，A 股是 6 位数字）。
    pub code: String,
}

impl SecId {
    /// `market.code`，直接拼进查询串。
    #[must_use]
    pub fn as_id(&self) -> String {
        format!("{}.{}", self.market, self.code)
    }
}

impl fmt::Display for SecId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_id())
    }
}

/// 去掉首尾空白、`^` 前缀与大小写差异。
#[must_use]
pub(crate) fn normalize_symbol(raw: &str) -> String {
    raw.trim().trim_start_matches('^').to_ascii_uppercase()
}

/// 内置映射：不需要搜索就能确定的常见标的。
///
/// `000001` 在股票与指数两个接口里是两个不同的东西（平安银行 vs 上证指数），
/// 所以表按 [`InstrumentKind`] 分开查。
#[must_use]
pub fn builtin_secid(kind: InstrumentKind, raw: &str) -> Option<SecId> {
    let symbol = normalize_symbol(raw);
    let us = |market: u32, code: &str| {
        Some(SecId {
            market,
            code: code.to_owned(),
        })
    };
    let cn = |market: u32, code: &str| {
        Some(SecId {
            market,
            code: code.to_owned(),
        })
    };
    match symbol.as_str() {
        // 美股指数：前端用 GSPC / IXIC / DJI 的写法，东方财富用 SPX / NDX / DJIA。
        "SPX" | "GSPC" => us(100, "SPX"),
        "NDX" | "IXIC" => us(100, "NDX"),
        "DJIA" | "DJI" => us(100, "DJIA"),
        "RUT" => us(100, "RUT"),
        "VIX" => us(100, "VIX"),
        // 美股（NASDAQ / NYSE）。其余 ticker 交给搜索反查。
        "AAPL" | "MSFT" | "GOOGL" | "AMZN" | "NVDA" | "META" | "TSLA" | "AVGO" => us(105, &symbol),
        "BRK-B" | "BABA" | "V" | "JNJ" | "WMT" => us(106, &symbol),
        // A 股。
        "600519" | "601318" | "600036" | "600900" | "000858" | "300750" => cn(1, &symbol),
        "000001" => match kind {
            InstrumentKind::Index => cn(1, "000001"),
            InstrumentKind::Stock => cn(0, "000001"),
        },
        // A 股指数。
        "000300" | "000016" | "000688" => match kind {
            InstrumentKind::Index => cn(1, &symbol),
            InstrumentKind::Stock => None,
        },
        "399001" | "399006" | "399005" => match kind {
            InstrumentKind::Index => cn(0, &symbol),
            InstrumentKind::Stock => None,
        },
        _ => None,
    }
}

/// 后缀规则：`600519.SH` / `000001.SZ` / `00700.HK` / `AAPL.US`。
#[must_use]
pub fn secid_from_suffix(raw: &str) -> Option<SecId> {
    let symbol = normalize_symbol(raw);
    let (stem, suffix) = symbol.rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }
    let market = match suffix {
        "SH" | "SS" => 1,
        "SZ" | "BJ" => 0,
        "HK" => 116,
        "US" => return None,
        _ => return None,
    };
    Some(SecId {
        market,
        code: stem.to_owned(),
    })
}

/// 纯数字代码的沪深推断（只在没有后缀、也不在内置表时使用）。
#[must_use]
pub fn secid_from_numeric(kind: InstrumentKind, raw: &str) -> Option<SecId> {
    let symbol = normalize_symbol(raw);
    if symbol.is_empty() || !symbol.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let market = match kind {
        InstrumentKind::Index => {
            if symbol.starts_with("399") || symbol.starts_with("899") {
                0
            } else {
                1
            }
        }
        InstrumentKind::Stock => {
            if symbol.starts_with(['6', '9', '5']) {
                1
            } else {
                0
            }
        }
    };
    Some(SecId {
        market,
        code: symbol,
    })
}

/// 代码 → 市场（搜索结果的 `MktNum` 或反查后的 secid 用）。
#[must_use]
pub fn market_for_exchange(exchange: &str) -> Option<u32> {
    match exchange.trim().to_ascii_uppercase().as_str() {
        "SH" | "SS" => Some(1),
        "SZ" | "BJ" => Some(0),
        "HK" => Some(116),
        "NASDAQ" => Some(105),
        "NYSE" => Some(106),
        "AMEX" => Some(107),
        _ => None,
    }
}

/// secid 解析结果缓存（正负都缓存：未知 ticker 不该每次都打搜索）。
#[derive(Debug)]
pub(crate) struct SecIdCache {
    entries: Mutex<HashMap<String, (Option<SecId>, Instant)>>,
    positive_ttl: Duration,
    negative_ttl: Duration,
}

impl SecIdCache {
    pub(crate) fn new(positive_ttl: Duration, negative_ttl: Duration) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            positive_ttl,
            negative_ttl,
        }
    }

    /// `Some(Some(secid))` = 命中；`Some(None)` = 负缓存命中；`None` = 未命中。
    pub(crate) fn get(&self, key: &str) -> Option<Option<SecId>> {
        let mut entries = self.entries.lock().ok()?;
        match entries.get(key) {
            Some((value, expires_at)) if *expires_at > Instant::now() => Some(value.clone()),
            Some(_) => {
                entries.remove(key);
                None
            }
            None => None,
        }
    }

    pub(crate) fn insert(&self, key: String, value: Option<SecId>) {
        let ttl = if value.is_some() {
            self.positive_ttl
        } else {
            self.negative_ttl
        };
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        // 与 TtlCache 同一取舍：有界，满了先清过期，再满了整表清空。
        if entries.len() >= 4096 {
            let now = Instant::now();
            entries.retain(|_, (_, expires_at)| *expires_at > now);
            if entries.len() >= 4096 {
                entries.clear();
            }
        }
        entries.insert(key, (value, Instant::now() + ttl));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_covers_each_market_shape() {
        assert_eq!(
            builtin_secid(InstrumentKind::Stock, "AAPL"),
            Some(SecId {
                market: 105,
                code: "AAPL".to_owned()
            })
        );
        assert_eq!(
            builtin_secid(InstrumentKind::Index, "GSPC").map(|id| id.as_id()),
            Some("100.SPX".to_owned())
        );
        assert_eq!(
            builtin_secid(InstrumentKind::Stock, "600519.SH").map(|id| id.as_id()),
            None,
            "带后缀的先走后缀规则"
        );
        assert_eq!(
            builtin_secid(InstrumentKind::Stock, "000001").map(|id| id.as_id()),
            Some("0.000001".to_owned())
        );
        assert_eq!(
            builtin_secid(InstrumentKind::Index, "000001").map(|id| id.as_id()),
            Some("1.000001".to_owned())
        );
        assert_eq!(
            builtin_secid(InstrumentKind::Index, "399001").map(|id| id.as_id()),
            Some("0.399001".to_owned())
        );
    }

    #[test]
    fn suffix_rules() {
        assert_eq!(
            secid_from_suffix("600519.sh").map(|id| id.as_id()),
            Some("1.600519".to_owned())
        );
        assert_eq!(
            secid_from_suffix("000001.SZ").map(|id| id.as_id()),
            Some("0.000001".to_owned())
        );
        assert_eq!(
            secid_from_suffix("00700.HK").map(|id| id.as_id()),
            Some("116.00700".to_owned())
        );
        assert!(secid_from_suffix("00700.US").is_none());
        assert!(secid_from_suffix("AAPL").is_none());
    }

    #[test]
    fn numeric_inference_splits_stock_and_index() {
        assert_eq!(
            secid_from_numeric(InstrumentKind::Stock, "600519").map(|id| id.as_id()),
            Some("1.600519".to_owned())
        );
        assert_eq!(
            secid_from_numeric(InstrumentKind::Stock, "000001").map(|id| id.as_id()),
            Some("0.000001".to_owned())
        );
        assert_eq!(
            secid_from_numeric(InstrumentKind::Index, "000300").map(|id| id.as_id()),
            Some("1.000300".to_owned())
        );
        assert_eq!(
            secid_from_numeric(InstrumentKind::Index, "399001").map(|id| id.as_id()),
            Some("0.399001".to_owned())
        );
        assert!(secid_from_numeric(InstrumentKind::Stock, "AAPL").is_none());
    }

    #[test]
    fn cache_distinguishes_negative_hits() {
        let cache = SecIdCache::new(Duration::from_secs(60), Duration::from_secs(60));
        cache.insert("stock:aaa".to_owned(), None);
        assert_eq!(cache.get("stock:aaa"), Some(None));
        assert_eq!(cache.get("stock:bbb"), None);
    }
}
