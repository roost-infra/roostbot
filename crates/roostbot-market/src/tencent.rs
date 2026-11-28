//! 腾讯行情备源：`https://qt.gtimg.cn/q=usAAPL,sh600519,...`。
//!
//! ## 为什么是备源
//!
//! 腾讯的公开行情接口**不需要 key、不需要代理**，一次请求可以带多个标的
//! （逗号分隔），字段比东财少但足够撑住报价面板（现价 / 涨跌 / 量额 / 市值）。
//! 它没有东财的 F10（公司资料 / 财务 / 评级）与美股财报日历，所以那些能力
//! 仍然只有东财。
//!
//! ## 编码与字段
//!
//! 响应是 **GBK**（名字是中文），所以先按 GBK 解码再按 `~` 切字段。字段顺序
//! 实测（见 `tests/fixtures/tencent_*.txt`，2026-11-28 录制）：
//!
//! | 字段 | 含义 |
//! |---|---|
//! | 0 | 品种类型（`200` 美股 / `1` 沪 / `51` 深 / `100` 港股） |
//! | 1 | 名称 |
//! | 2 | 上游代码（`AAPL.OQ` / `.INX` / `600519`） |
//! | 3 / 4 / 5 | 现价 / 昨收 / 今开 |
//! | 6 | 成交量（A 股手，美股 / 港股股） |
//! | 30 | 行情时间（美股 `Y-m-d H:M:S` 美东；A 股 `YmdHis` 北京；港股 `Y/m/d` 香港） |
//! | 31 / 32 | 涨跌额 / 涨跌幅（%） |
//! | 33 / 34 | 最高 / 最低 |
//! | 37 | 成交额（A 股万元；美股 / 港股原币） |
//! | 44 | 总市值（亿） |
//! | 46 | 美股 / 港股英文名（A 股这个位置是市净率） |
//! | 52 | A 股市盈率（动态）；`46` 为市净率 |
//!
//! 字段缺失 / 上游给空串时一律 `null`（见 [`crate::quote::Quote`]），不补零。

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::Value;

use crate::InstrumentKind;
use crate::SnapshotKind;
use crate::error::MarketError;
use crate::multisource::{QuoteAdapter, QuoteSourceKind};
use crate::parse::{CN_TZ, HK_TZ, US_TZ, currency_for_market, tz_for_market};
use crate::quote::{Quote, QuoteBatch, field_f64, field_i64, local_ms};
use crate::symbols::tencent_key;
use crate::transport::{HttpTransport, fetch_gbk};

/// 腾讯行情入口（不带尾部 `/`）。
pub const TENCENT_QUOTE_URL: &str = "https://qt.gtimg.cn";

/// 腾讯行情源。
#[derive(Debug)]
pub struct TencentSource {
    transport: Arc<dyn HttpTransport>,
}

impl TencentSource {
    /// 注入传输层（生产与离线测试共用）。
    #[must_use]
    pub fn new(transport: Arc<dyn HttpTransport>) -> Self {
        Self { transport }
    }

    /// 把请求里的标的映射成腾讯 key；一个都映射不出来就不打上游。
    fn keys(instrument: InstrumentKind, symbols: &[String]) -> Vec<(String, String)> {
        symbols
            .iter()
            .filter_map(|symbol| tencent_key(instrument, symbol).map(|key| (symbol.clone(), key)))
            .collect()
    }
}

#[async_trait]
impl QuoteAdapter for TencentSource {
    fn kind(&self) -> QuoteSourceKind {
        QuoteSourceKind::Tencent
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
        // 批量：所有标的拼进同一个 URL，一次上游请求。
        let keys: Vec<&str> = requested.iter().map(|(_, key)| key.as_str()).collect();
        let url = format!("{TENCENT_QUOTE_URL}/q={}", keys.join(","));
        let text = fetch_gbk(self.transport.as_ref(), &url, &[], "腾讯行情").await?;
        parse_payload(&text, instrument, &requested)
    }
}

/// 解析一次腾讯批量响应。`requested` 是 `(原始标的, 腾讯 key)`，顺序即输出顺序。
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
        let fields: Vec<&str> = payload.split('~').collect();
        // 少于 35 个字段的行是残缺的（停牌 / 上游改版）：跳过，不猜。
        if fields.len() < 35 {
            continue;
        }
        let market = market_of_key(key);
        let row_tz = tz_for_market(market);
        rows.push(quote_from_fields(key, kind, raw, &fields, market, row_tz));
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

/// 一行的字段 → 归一化报价。
fn quote_from_fields(
    key: &str,
    kind: InstrumentKind,
    requested: &str,
    fields: &[&str],
    market: u32,
    tz: chrono_tz::Tz,
) -> Value {
    let mut quote = Quote::new("tencent", kind, requested);
    quote.currency = currency_for_market(market);
    quote.name = text_field(fields, 1);
    // A 股的第 46 字段是市净率，不是英文名；只有美股 / 港股这个位置是名字。
    if !(market == 0 || market == 1) {
        quote.name_en = text_field(fields, 46).filter(|name| name.parse::<f64>().is_err());
    }
    quote.price = field_f64(fields, 3);
    quote.previous_close = field_f64(fields, 4);
    quote.open = field_f64(fields, 5);
    quote.change = field_f64(fields, 31);
    quote.change_percent = field_f64(fields, 32);
    quote.high = field_f64(fields, 33);
    quote.low = field_f64(fields, 34);
    quote.volume = field_i64(fields, 6);
    // A 股成交额单位是万元，美股 / 港股是原币。
    quote.amount = if market == 0 || market == 1 {
        field_f64(fields, 37).map(|value| value * 1e4)
    } else {
        field_f64(fields, 37)
    };
    if kind == InstrumentKind::Stock {
        // 总市值单位是亿（实测 600519 = 18405.70 亿 = 东财 f116）。
        quote.market_cap = field_f64(fields, 44).map(|value| value * 1e8);
        if market == 0 || market == 1 {
            // 东财 f162 / f167 在 A 股上分别是动态市盈率与市净率。
            quote.pe_ratio = field_f64(fields, 52);
            quote.pb_ratio = field_f64(fields, 46);
        }
    }
    quote.as_of_ms = text_field(fields, 30).and_then(|raw| timestamp_ms(key, &raw));
    quote.to_value(tz)
}

/// 拆分 `v_<key>="<payload>";` 行。
fn assignments(text: &str) -> HashMap<&str, &str> {
    text.split(';')
        .filter_map(|chunk| {
            let chunk = chunk.trim();
            let (left, right) = chunk.split_once('=')?;
            let key = left.trim().strip_prefix("v_")?;
            let payload = right.trim().trim_matches('"');
            (!payload.is_empty()).then_some((key, payload))
        })
        .collect()
}

fn market_of_key(key: &str) -> u32 {
    if key.starts_with("us") {
        105
    } else if key.starts_with("hk") {
        116
    } else if key.starts_with("sz") {
        0
    } else {
        1
    }
}

fn text_field(fields: &[&str], index: usize) -> Option<String> {
    let raw = fields.get(index)?.trim();
    (!raw.is_empty()).then(|| raw.to_owned())
}

/// 行情时间：美股美东、A 股北京、港股香港。
fn timestamp_ms(key: &str, raw: &str) -> Option<i64> {
    if key.starts_with("us") {
        local_ms(raw, "%Y-%m-%d %H:%M:%S", US_TZ)
    } else if key.starts_with("hk") {
        local_ms(raw, "%Y/%m/%d %H:%M:%S", HK_TZ)
    } else {
        local_ms(raw, "%Y%m%d%H%M%S", CN_TZ)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const US: &[u8] = include_bytes!("../tests/fixtures/tencent_us.txt");
    const CN: &[u8] = include_bytes!("../tests/fixtures/tencent_cn.txt");
    const INDEX: &[u8] = include_bytes!("../tests/fixtures/tencent_index.txt");
    const HK: &[u8] = include_bytes!("../tests/fixtures/tencent_hk.txt");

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
            &[("AAPL", "usAAPL"), ("MSFT", "usMSFT")],
        );
        assert_eq!(rows.len(), 2, "一条 fixture 里的两个标的一次解析出来");
        let row = &rows[0];
        assert_eq!(row["symbol"], "AAPL");
        assert_eq!(row["name"], "苹果");
        assert_eq!(row["name_en"], "Apple Inc.");
        assert_eq!(row["currency"], "USD");
        assert_eq!(row["asset_class"], "equity");
        approx(&row["price"], 358.54);
        approx(&row["previous_close"], 355.58);
        approx(&row["open"], 358.21);
        approx(&row["change"], 2.96);
        approx(&row["change_percent"], 0.83);
        approx(&row["high"], 359.50);
        approx(&row["low"], 355.64);
        approx(&row["amount"], 8_121_644_199.0);
        approx(&row["market_cap"], 5_207_116_174_000.0);
        assert_eq!(row["volume"], 22_683_910_i64);
        assert_eq!(
            row["as_of_iso"], "2026-11-27T13:00:01.000-05:00",
            "美股时间按美东解析：{row}"
        );
        assert_eq!(row["source"], "tencent");
        assert_eq!(row["eastmoney_code"], Value::Null);
        assert_eq!(rows[1]["symbol"], "MSFT");
    }

    #[test]
    fn a_share_fixture_uses_lots_and_cny() {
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
        approx(&row["change"], 3.36);
        approx(&row["change_percent"], 0.23);
        approx(&row["previous_close"], 1469.0);
        approx(&row["open"], 1469.99);
        approx(&row["high"], 1481.41);
        approx(&row["low"], 1452.99);
        // A 股成交量是手；成交额字段是万元 → 元。
        assert_eq!(row["volume"], 39_808_i64);
        approx(&row["amount"], 5_849_110_000.0);
        approx(&row["market_cap"], 1_840_570_000_000.0);
        approx(&row["pe_ratio"], 21.41);
        approx(&row["pb_ratio"], 6.79);
        assert_eq!(row["as_of_iso"], "2026-11-27T16:14:54.000+08:00");
        assert_eq!(
            row["name_en"],
            Value::Null,
            "A 股这个位置是市净率，不是英文名"
        );
    }

    #[test]
    fn index_fixture_is_parsed() {
        let rows = parse(
            INDEX,
            InstrumentKind::Index,
            &[("GSPC", "us.INX"), ("000001", "sh000001")],
        );
        assert_eq!(rows.len(), 2);
        let spx = &rows[0];
        assert_eq!(spx["symbol"], "GSPC");
        assert_eq!(spx["asset_class"], "index");
        assert_eq!(spx["currency"], "USD");
        approx(&spx["price"], 7297.49);
        approx(&spx["change"], 114.71);
        approx(&spx["change_percent"], 1.60);
        assert_eq!(spx["market_cap"], Value::Null, "指数没有市值，不编");
        assert_eq!(spx["as_of_iso"], "2026-11-27T13:38:39.000-05:00");

        let sh = &rows[1];
        assert_eq!(sh["symbol"], "000001");
        assert_eq!(sh["name"], "上证指数");
        assert_eq!(sh["currency"], "CNY");
        assert_eq!(sh["asset_class"], "index");
        approx(&sh["price"], 3606.49);
        assert_eq!(sh["as_of_iso"], "2026-11-27T16:14:27.000+08:00");
    }

    #[test]
    fn hk_fixture_is_parsed() {
        let rows = parse(HK, InstrumentKind::Stock, &[("00700.HK", "hk00700")]);
        let row = &rows[0];
        assert_eq!(row["currency"], "HKD");
        approx(&row["price"], 352.0);
        assert_eq!(row["volume"], 35_593_034_i64);
        assert_eq!(row["name_en"], "TENCENT");
        assert_eq!(row["as_of_iso"], "2026-11-27T16:09:04.000+08:00");
    }

    #[test]
    fn unknown_payload_is_not_found_not_empty_rows() {
        let requested = vec![("NOPE".to_owned(), "usNOPE".to_owned())];
        let error = parse_payload("", InstrumentKind::Stock, &requested).expect_err("空响应");
        assert!(matches!(error, MarketError::NotFound { .. }));
    }
}
