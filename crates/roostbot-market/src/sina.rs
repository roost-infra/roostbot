//! 新浪行情备源：`https://hq.sinajs.cn/list=gb_aapl,sh600519,...`。
//!
//! ## 为什么是备源
//!
//! 新浪的行情接口同样不需要 key、支持批量，但**必须带
//! `Referer: https://finance.sina.com.cn`**，否则 403。它只给报价字段，
//! 没有 K 线 / F10，所以日内与日线仍然只有东财。
//!
//! ## 编码与字段（实测，见 `tests/fixtures/sina_*.txt`）
//!
//! 响应是 **GBK**，行格式 `var hq_str_<key>="<逗号分隔字段>";`。三种布局：
//!
//! | 布局 | key 前缀 | 关键字段 |
//! |---|---|---|
//! | 美股 | `gb_` | 0 名称 / 1 现价 / 2 涨跌幅% / 3 时间(**北京**) / 4 涨跌额 / 5 开 / 6 高 / 7 低 / 10 量(股) / 12 市值 / 26 昨收 / 30 成交额 |
//! | A 股 | `sh` / `sz` | 0 名称 / 1 开 / 2 昨收 / 3 现价 / 4 高 / 5 低 / 8 量(**股**) / 9 额(元) / 30 日期 / 31 时间 |
//! | 港股 | `rt_hk` | 0 英文名 / 1 名称 / 2 开 / 3 昨收 / 4 高 / 5 低 / 6 现价 / 7 涨跌额 / 8 涨跌幅% / 11 额 / 12 量 / 17 日期 / 18 时间 |
//!
//! 新浪 A 股只给现价与昨收，涨跌额 / 涨跌幅要自己算（舍入到两位，与东财
//! `f169` / `f170` 一致）。A 股成交量新浪给**股**、东财与腾讯给**手**，所以
//! 股票要 ÷100；A 股**指数**的成交量新浪本身就是手（实测与东财 `f47` 相同），
//! 不做换算。

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::Value;

use crate::InstrumentKind;
use crate::SnapshotKind;
use crate::error::MarketError;
use crate::multisource::{QuoteAdapter, QuoteSourceKind};
use crate::parse::{CN_TZ, HK_TZ, tz_for_market};
use crate::quote::{
    Quote, QuoteBatch, absolute_change, field_f64, field_i64, local_ms, percent_change,
};
use crate::symbols::sina_key;
use crate::transport::{HttpTransport, fetch_gbk};

/// 新浪行情入口（不带尾部 `/`）。
pub const SINA_QUOTE_URL: &str = "https://hq.sinajs.cn";

/// 新浪要求带上这个 `Referer`，否则 403。
pub const SINA_REFERER: (&str, &str) = ("Referer", "https://finance.sina.com.cn");

/// 新浪行情源。
#[derive(Debug)]
pub struct SinaSource {
    transport: Arc<dyn HttpTransport>,
}

impl SinaSource {
    /// 注入传输层（生产与离线测试共用）。
    #[must_use]
    pub fn new(transport: Arc<dyn HttpTransport>) -> Self {
        Self { transport }
    }

    fn keys(instrument: InstrumentKind, symbols: &[String]) -> Vec<(String, String)> {
        symbols
            .iter()
            .filter_map(|symbol| sina_key(instrument, symbol).map(|key| (symbol.clone(), key)))
            .collect()
    }
}

#[async_trait]
impl QuoteAdapter for SinaSource {
    fn kind(&self) -> QuoteSourceKind {
        QuoteSourceKind::Sina
    }

    async fn quotes(
        &self,
        kind: SnapshotKind,
        symbols: &[String],
    ) -> Result<QuoteBatch, MarketError> {
        let instrument = kind.instrument();
        let requested = Self::keys(instrument, symbols);
        if requested.is_empty() {
            return Err(MarketError::NotFound {
                symbol: symbols.join(","),
            });
        }
        let keys: Vec<&str> = requested.iter().map(|(_, key)| key.as_str()).collect();
        let url = format!("{SINA_QUOTE_URL}/list={}", keys.join(","));
        let text = fetch_gbk(self.transport.as_ref(), &url, &[SINA_REFERER], "新浪行情").await?;
        parse_payload(&text, instrument, &requested)
    }
}

fn parse_payload(
    text: &str,
    kind: InstrumentKind,
    requested: &[(String, String)],
) -> Result<QuoteBatch, MarketError> {
    let assignments = assignments(text);
    let mut rows: Vec<Value> = Vec::with_capacity(requested.len());
    let mut tz = None;
    for (raw, key) in requested {
        let Some(payload) = assignments.get(key.as_str()) else {
            continue;
        };
        let fields: Vec<&str> = payload.split(',').collect();
        let result = if key.starts_with("gb_") {
            us_row(kind, raw, &fields)
        } else if key.starts_with("rt_hk") {
            hk_row(kind, raw, &fields)
        } else {
            cn_row(kind, raw, &fields)
        };
        let Some((row, row_tz)) = result else {
            continue;
        };
        rows.push(row);
        tz.get_or_insert(row_tz);
    }
    if rows.is_empty() {
        return Err(MarketError::NotFound {
            symbol: requested
                .iter()
                .map(|(raw, _)| raw.as_str())
                .collect::<Vec<_>>()
                .join(","),
        });
    }
    let as_of = QuoteBatch::latest_as_of(&rows).unwrap_or_else(Utc::now);
    Ok(QuoteBatch {
        rows,
        as_of,
        tz: tz.unwrap_or(chrono_tz::UTC),
    })
}

/// 美股：`gb_*`，时间字段是北京时间。
fn us_row(
    kind: InstrumentKind,
    requested: &str,
    fields: &[&str],
) -> Option<(Value, chrono_tz::Tz)> {
    // 美股指数比个股少几个尾部字段（标普 500 只有 30 个），但 26 号之前的
    // 核心字段都在；成交额（30）缺失时给 null。
    if fields.len() < 27 {
        return None;
    }
    let mut quote = Quote::new("sina", kind, requested);
    quote.currency = "USD";
    quote.name = text_field(fields, 0);
    quote.price = field_f64(fields, 1);
    quote.change_percent = field_f64(fields, 2);
    quote.change = field_f64(fields, 4);
    quote.open = field_f64(fields, 5);
    quote.high = field_f64(fields, 6);
    quote.low = field_f64(fields, 7);
    quote.previous_close = field_f64(fields, 26);
    quote.volume = field_i64(fields, 10);
    quote.amount = field_f64(fields, 30);
    if kind == InstrumentKind::Stock {
        quote.market_cap = field_f64(fields, 12);
    }
    // 新浪美股的时间是北京时间字符串，按 `Asia/Shanghai` 解析。
    quote.as_of_ms =
        text_field(fields, 3).and_then(|raw| local_ms(&raw, "%Y-%m-%d %H:%M:%S", CN_TZ));
    Some((quote.to_value(tz_for_market(105)), tz_for_market(105)))
}

/// A 股：`sh*` / `sz*`，没给涨跌额 / 涨跌幅，自己算。
fn cn_row(
    kind: InstrumentKind,
    requested: &str,
    fields: &[&str],
) -> Option<(Value, chrono_tz::Tz)> {
    if fields.len() < 32 {
        return None;
    }
    let mut quote = Quote::new("sina", kind, requested);
    quote.currency = "CNY";
    quote.name = text_field(fields, 0);
    quote.open = field_f64(fields, 1);
    quote.previous_close = field_f64(fields, 2);
    quote.price = field_f64(fields, 3);
    quote.high = field_f64(fields, 4);
    quote.low = field_f64(fields, 5);
    quote.change = absolute_change(quote.price, quote.previous_close);
    quote.change_percent = percent_change(quote.price, quote.previous_close);
    // 新浪 A 股成交量是股；东财 / 腾讯是手。指数不换算（实测本身是手）。
    quote.volume = field_i64(fields, 8).map(|shares| match kind {
        InstrumentKind::Stock => shares / 100,
        InstrumentKind::Index => shares,
    });
    quote.amount = field_f64(fields, 9);
    quote.as_of_ms = cn_time(fields);
    Some((quote.to_value(tz_for_market(1)), tz_for_market(1)))
}

/// 港股：`rt_hk*`。
fn hk_row(
    kind: InstrumentKind,
    requested: &str,
    fields: &[&str],
) -> Option<(Value, chrono_tz::Tz)> {
    if fields.len() < 19 {
        return None;
    }
    let mut quote = Quote::new("sina", kind, requested);
    quote.currency = "HKD";
    quote.name = text_field(fields, 1);
    quote.name_en = text_field(fields, 0);
    quote.open = field_f64(fields, 2);
    quote.previous_close = field_f64(fields, 3);
    quote.high = field_f64(fields, 4);
    quote.low = field_f64(fields, 5);
    quote.price = field_f64(fields, 6);
    quote.change = field_f64(fields, 7);
    quote.change_percent = field_f64(fields, 8);
    quote.amount = field_f64(fields, 11);
    quote.volume = field_i64(fields, 12);
    quote.as_of_ms = hk_time(fields);
    Some((quote.to_value(tz_for_market(116)), tz_for_market(116)))
}

/// A 股行情时间：`YYYY-MM-DD` + `HH:MM:SS`，北京时间。
fn cn_time(fields: &[&str]) -> Option<i64> {
    let date = fields.get(30)?.trim();
    let time = fields.get(31)?.trim();
    local_ms(&format!("{date} {time}"), "%Y-%m-%d %H:%M:%S", CN_TZ)
}

/// 港股行情时间：`YYYY/MM/DD` + `HH:MM:SS`，香港时间。
fn hk_time(fields: &[&str]) -> Option<i64> {
    let date = fields.get(17)?.trim();
    let time = fields.get(18)?.trim();
    local_ms(&format!("{date} {time}"), "%Y/%m/%d %H:%M:%S", HK_TZ)
}

/// 拆分 `var hq_str_<key>="<payload>";` 行。
fn assignments(text: &str) -> HashMap<&str, &str> {
    text.split(';')
        .filter_map(|chunk| {
            let chunk = chunk.trim();
            let (left, right) = chunk.split_once('=')?;
            let key = left.trim().strip_prefix("var hq_str_")?;
            let payload = right.trim().trim_matches('"');
            (!payload.is_empty()).then_some((key, payload))
        })
        .collect()
}

fn text_field(fields: &[&str], index: usize) -> Option<String> {
    let raw = fields.get(index)?.trim();
    (!raw.is_empty()).then(|| raw.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const US: &[u8] = include_bytes!("../tests/fixtures/sina_us.txt");
    const CN: &[u8] = include_bytes!("../tests/fixtures/sina_cn.txt");
    const INDEX: &[u8] = include_bytes!("../tests/fixtures/sina_index.txt");
    const HK: &[u8] = include_bytes!("../tests/fixtures/sina_hk.txt");

    fn decode(bytes: &[u8]) -> String {
        encoding_rs::GBK.decode(bytes).0.into_owned()
    }

    fn parse(bytes: &[u8], kind: InstrumentKind, requested: &[(&str, &str)]) -> Vec<Value> {
        let requested: Vec<(String, String)> = requested
            .iter()
            .map(|(raw, key)| ((*raw).to_owned(), (*key).to_owned()))
            .collect();
        parse_payload(&decode(bytes), kind, &requested)
            .expect("fixture 可解析")
            .rows
    }

    fn approx(value: &Value, expected: f64) {
        let actual = value
            .as_f64()
            .unwrap_or_else(|| panic!("不是数字：{value}"));
        assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
    }

    #[test]
    fn us_fixture_is_normalized() {
        let rows = parse(
            US,
            InstrumentKind::Stock,
            &[("AAPL", "gb_aapl"), ("MSFT", "gb_msft")],
        );
        assert_eq!(rows.len(), 2);
        let row = &rows[0];
        assert_eq!(row["symbol"], "AAPL");
        assert_eq!(row["name"], "苹果");
        assert_eq!(row["currency"], "USD");
        assert_eq!(row["asset_class"], "equity");
        approx(&row["price"], 358.54);
        approx(&row["change"], 2.96);
        approx(&row["change_percent"], 0.83);
        approx(&row["previous_close"], 355.58);
        approx(&row["open"], 358.21);
        approx(&row["high"], 359.50);
        approx(&row["low"], 355.64);
        approx(&row["amount"], 8_122_753_171.0);
        approx(&row["market_cap"], 5_210_368_534_638.0);
        assert_eq!(row["volume"], 22_683_910_i64);
        // 新浪美股时间是北京时间：09:16:12+08 = 前一日 20:16:12 美东。
        assert_eq!(row["as_of_iso"], "2026-11-27T20:16:12.000-05:00");
        assert_eq!(row["source"], "sina");
    }

    #[test]
    fn a_share_fixture_converts_shares_to_lots() {
        let rows = parse(
            CN,
            InstrumentKind::Stock,
            &[("600519", "sh600519"), ("000001", "sz000001")],
        );
        assert_eq!(rows.len(), 2);
        let row = &rows[0];
        assert_eq!(row["symbol"], "600519");
        assert_eq!(row["name"], "贵州茅台");
        assert_eq!(row["currency"], "CNY");
        approx(&row["price"], 1472.36);
        approx(&row["previous_close"], 1469.0);
        approx(&row["open"], 1469.99);
        approx(&row["high"], 1481.41);
        approx(&row["low"], 1452.99);
        // 新浪 3980835 股 → 东财口径 39808 手（截断到整手）。
        assert_eq!(row["volume"], 39_808_i64);
        approx(&row["amount"], 5_849_112_431.0);
        // 新浪只给价格与昨收，涨跌自己算。
        approx(&row["change"], 3.36);
        approx(&row["change_percent"], 0.23);
        assert_eq!(row["as_of_iso"], "2026-11-27T15:34:59.000+08:00");
        assert_eq!(
            row["pe_ratio"],
            Value::Null,
            "新浪 A 股不给 PE/PB，保持 null"
        );
    }

    #[test]
    fn index_fixture_is_parsed_without_volume_conversion() {
        let rows = parse(
            INDEX,
            InstrumentKind::Index,
            &[("GSPC", "gb_$inx"), ("000001", "sh000001")],
        );
        assert_eq!(rows.len(), 2);
        let spx = &rows[0];
        assert_eq!(spx["symbol"], "GSPC");
        assert_eq!(spx["asset_class"], "index");
        approx(&spx["price"], 7297.4902);
        approx(&spx["change"], 114.71);
        approx(&spx["change_percent"], 1.60);
        assert_eq!(spx["as_of_iso"], "2026-11-27T13:19:44.000-05:00");

        let sh = &rows[1];
        assert_eq!(sh["name"], "上证指数");
        assert_eq!(sh["asset_class"], "index");
        // 指数成交量新浪本身就是手（与东财 f47 相同），不除 100。
        assert_eq!(sh["volume"], 634_626_966_i64);
    }

    #[test]
    fn hk_fixture_is_parsed() {
        let rows = parse(HK, InstrumentKind::Stock, &[("00700.HK", "rt_hk00700")]);
        let row = &rows[0];
        assert_eq!(row["currency"], "HKD");
        assert_eq!(row["name"], "腾讯控股");
        assert_eq!(row["name_en"], "TENCENT");
        approx(&row["price"], 352.0);
        approx(&row["change"], 11.0);
        approx(&row["change_percent"], 3.226);
        assert_eq!(row["volume"], 35_593_034_i64);
        assert_eq!(row["as_of_iso"], "2026-11-27T16:09:03.000+08:00");
    }

    #[test]
    fn unknown_payload_is_not_found() {
        let requested = vec![("NOPE".to_owned(), "gb_nope".to_owned())];
        let error = parse_payload("", InstrumentKind::Stock, &requested).expect_err("空响应");
        assert!(matches!(error, MarketError::NotFound { .. }));
    }
}
