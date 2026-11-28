//! 备源的 symbol 规则：`600519` → `sh600519`、`AAPL` → `usAAPL` /
//! `gb_aapl`、`SPX` → `us.INX` / `gb_$inx`。
//!
//! 解析顺序与东财的 `resolve_secid` 前三步一致（内置表 → 后缀 → 纯数字推断），
//! 但**不发搜索请求**：备源是降级路径，不能因为一次映射去联网反查。映射不出来
//! 的标的就跳过这个源（见 [`crate::quote::Quote`] 的调用方），不猜。
//!
//! 实测（2026-11，本机直连）：
//! - 腾讯：A 股 `sh600519` / `sz000001`，美股 `usAAPL`，美股指数 `us.INX`
//!   （`usSPX` 无数据）、`usDJI`、`usIXIC`、`usNDX`，港股 `hk00700`。
//! - 新浪：A 股同上，美股 `gb_aapl`，美股指数 `gb_$inx` / `gb_$dji` / `gb_$ndx`
//!   （`gb_$rut`、`gb_$vix` 空），港股 `rt_hk00700`。

use crate::InstrumentKind;
use crate::secid::{SecId, builtin_secid, normalize_symbol, secid_from_numeric, secid_from_suffix};

/// 备源能离线解析出的 `SecId`（不查搜索）。
#[must_use]
pub fn backup_secid(kind: InstrumentKind, raw: &str) -> Option<SecId> {
    let symbol = normalize_symbol(raw);
    if symbol.is_empty() {
        return None;
    }
    builtin_secid(kind, &symbol)
        .or_else(|| secid_from_suffix(&symbol))
        .or_else(|| us_suffix(&symbol))
        .or_else(|| secid_from_numeric(kind, &symbol))
}

/// `AAPL.US` 这类后缀：东财靠搜索反查，备源按"`.US` = 美股 ticker"直接解析。
fn us_suffix(symbol: &str) -> Option<SecId> {
    let (stem, suffix) = symbol.rsplit_once('.')?;
    if suffix != "US" || stem.is_empty() {
        return None;
    }
    Some(SecId {
        market: 105,
        code: stem.to_owned(),
    })
}

/// 腾讯的查询 key。
#[must_use]
pub fn tencent_key(kind: InstrumentKind, raw: &str) -> Option<String> {
    let secid = backup_secid(kind, raw)?;
    Some(match secid.market {
        0 => format!("sz{}", secid.code),
        1 => format!("sh{}", secid.code),
        100 => format!("us{}", us_index_tencent(&secid.code)?),
        116 => format!("hk{}", secid.code),
        // 105 / 106 / 107 都是美股 ticker。
        _ => format!("us{}", secid.code),
    })
}

/// 新浪的查询 key。
#[must_use]
pub fn sina_key(kind: InstrumentKind, raw: &str) -> Option<String> {
    let secid = backup_secid(kind, raw)?;
    Some(match secid.market {
        0 => format!("sz{}", secid.code),
        1 => format!("sh{}", secid.code),
        100 => us_index_sina(&secid.code)?.to_owned(),
        116 => format!("rt_hk{}", secid.code),
        // 105 / 106 / 107 都是美股 ticker。
        _ => format!("gb_{}", secid.code.to_ascii_lowercase()),
    })
}

/// 东财的美股指数代码 → 腾讯代码。
fn us_index_tencent(code: &str) -> Option<&'static str> {
    match code {
        "SPX" => Some(".INX"),
        "DJIA" => Some("DJI"),
        "NDX" => Some("NDX"),
        "RUT" => Some("RUT"),
        "VIX" => Some("VIX"),
        _ => None,
    }
}

/// 东财的美股指数代码 → 新浪 key；新浪没有 RUT / VIX 的行情（实测空串）。
fn us_index_sina(code: &str) -> Option<&'static str> {
    match code {
        "SPX" => Some("gb_$inx"),
        "DJIA" => Some("gb_$dji"),
        "NDX" => Some("gb_$ndx"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tencent_symbols_cover_each_market() {
        assert_eq!(
            tencent_key(InstrumentKind::Stock, "600519").as_deref(),
            Some("sh600519")
        );
        assert_eq!(
            tencent_key(InstrumentKind::Stock, "600519.SH").as_deref(),
            Some("sh600519")
        );
        assert_eq!(
            tencent_key(InstrumentKind::Stock, "000001").as_deref(),
            Some("sz000001")
        );
        assert_eq!(
            tencent_key(InstrumentKind::Stock, "AAPL").as_deref(),
            Some("usAAPL")
        );
        assert_eq!(
            tencent_key(InstrumentKind::Stock, "aapl.us").as_deref(),
            Some("usAAPL"),
            "`.US` 后缀按 ticker 解析"
        );
        assert_eq!(
            tencent_key(InstrumentKind::Index, "GSPC").as_deref(),
            Some("us.INX"),
            "前端用 GSPC，腾讯的标普 500 是 us.INX"
        );
        assert_eq!(
            tencent_key(InstrumentKind::Index, "000001").as_deref(),
            Some("sh000001"),
            "指数上下文下 000001 是上证指数，不是平安银行"
        );
        assert_eq!(
            tencent_key(InstrumentKind::Index, "399001").as_deref(),
            Some("sz399001")
        );
        assert_eq!(
            tencent_key(InstrumentKind::Stock, "00700.HK").as_deref(),
            Some("hk00700")
        );
    }

    #[test]
    fn sina_symbols_cover_each_market_and_skip_unsupported_indexes() {
        assert_eq!(
            sina_key(InstrumentKind::Stock, "AAPL").as_deref(),
            Some("gb_aapl")
        );
        assert_eq!(
            sina_key(InstrumentKind::Index, "GSPC").as_deref(),
            Some("gb_$inx")
        );
        assert_eq!(
            sina_key(InstrumentKind::Index, "DJI").as_deref(),
            Some("gb_$dji")
        );
        assert_eq!(
            sina_key(InstrumentKind::Index, "RUT"),
            None,
            "新浪没有罗素 2000 行情（实测空串），不伪造"
        );
        assert_eq!(
            sina_key(InstrumentKind::Stock, "00700.HK").as_deref(),
            Some("rt_hk00700")
        );
    }

    #[test]
    fn unknown_symbols_have_no_offline_mapping() {
        assert_eq!(tencent_key(InstrumentKind::Stock, "??????"), None);
        assert_eq!(sina_key(InstrumentKind::Stock, ""), None);
    }
}
