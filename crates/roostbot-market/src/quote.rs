//! 多源报价的归一化：腾讯 / 新浪 → 东方财富快照行形状。
//!
//! 前端（以及行情工具）只认东财 `snapshot_row` 的字段（见
//! [`crate::parse::snapshot_row`]）。两个备源的字段顺序、单位、时间格式都不
//! 同，差异全部收口在这里；拿不到的字段给 `null`，**不补零、不猜**。
//!
//! ## 单位（实测对照东财 `tests/fixtures/snapshot_*` 录制件）
//!
//! | 字段 | 东财 | 腾讯 | 新浪 |
//! |---|---|---|---|
//! | A 股成交量 | `f47` 手 | 第 6 字段 手 | 第 9 字段 **股**（÷100） |
//! | A 股指数成交量 | 手 | 第 6 字段 手 | 第 9 字段 手（不换算） |
//! | 美股 / 港股成交量 | 股 | 股 | 股 |
//! | A 股成交额 | `f48` 元 | 第 37 字段 **万元**（×1e4） | 第 10 字段 元 |
//! | 美股 / 港股成交额 | 美元 / 港币 | 美元 / 港币 | 美元 / 港币 |
//! | 市值 | `f116` | 第 44 字段 **亿**（×1e8） | 美股第 13 字段 美元 |
//!
//! ## 时间
//!
//! 三个源的时间都是"交易所本地时间字符串"，按市场解析后存 Unix 毫秒：
//! 美股 `America/New_York`、A 股 `Asia/Shanghai`、港股 `Asia/Hong_Kong`。
//! **例外**：新浪美股的 `时间`（第 4 字段）是**北京时间**（实测同一时刻的
//! 腾讯给美东、新浪给北京，两者相差 13 小时），所以按 `Asia/Shanghai` 解析，
//! 再按交易所时区渲染 `as_of_iso`。

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use serde_json::{Value, json};

use crate::InstrumentKind;
use crate::parse::{rfc3339_in, round_to};
use crate::secid::normalize_symbol;

/// 归一化后的一行报价：字段与东财 `snapshot_row` 一一对应。
#[derive(Debug, Clone, Default)]
pub struct Quote {
    /// 归一化后的标的（`normalize_symbol` 的结果）。
    pub symbol: String,
    /// 调用方原样传入的标的（回显给前端做键）。
    pub requested: String,
    /// 名称（备源给的是 GBK 中文名，已解码）。
    pub name: Option<String>,
    /// 英文名（腾讯美股给 `Apple Inc.`；没有就是 `null`）。
    pub name_en: Option<String>,
    /// 币种（按市场推断，与东财 `currency_for_market` 同一套）。
    pub currency: &'static str,
    /// `equity` / `index`。
    pub asset_class: &'static str,
    /// 现价。
    pub price: Option<f64>,
    /// 涨跌额。
    pub change: Option<f64>,
    /// 涨跌幅（百分数，`0.83` = 0.83%）。
    pub change_percent: Option<f64>,
    /// 昨收。
    pub previous_close: Option<f64>,
    /// 今开。
    pub open: Option<f64>,
    /// 最高。
    pub high: Option<f64>,
    /// 最低。
    pub low: Option<f64>,
    /// 成交量（A 股股票是手，美股 / 港股 / 指数是股，与东财一致）。
    pub volume: Option<i64>,
    /// 成交额。
    pub amount: Option<f64>,
    /// 总市值。
    pub market_cap: Option<f64>,
    /// 市盈率（动态）。
    pub pe_ratio: Option<f64>,
    /// 市净率。
    pub pb_ratio: Option<f64>,
    /// 行情时间的 Unix 毫秒。
    pub as_of_ms: Option<i64>,
    /// 实际来源（`eastmoney` / `tencent` / `sina`）。
    pub source: &'static str,
}

impl Quote {
    /// 起一行：先填来源、标的与市场相关字段。
    #[must_use]
    pub fn new(source: &'static str, kind: InstrumentKind, requested: &str) -> Self {
        let normalized = normalize_symbol(requested);
        Self {
            symbol: if normalized.is_empty() {
                requested.trim().to_owned()
            } else {
                normalized
            },
            requested: requested.to_owned(),
            name: None,
            name_en: None,
            currency: "",
            asset_class: kind.asset_class(),
            price: None,
            change: None,
            change_percent: None,
            previous_close: None,
            open: None,
            high: None,
            low: None,
            volume: None,
            amount: None,
            market_cap: None,
            pe_ratio: None,
            pb_ratio: None,
            as_of_ms: None,
            source,
        }
    }

    /// 转成与东财 `snapshot_row` 完全相同的 JSON 对象。
    #[must_use]
    pub fn to_value(&self, tz: Tz) -> Value {
        let as_of_iso = self
            .as_of_ms
            .and_then(DateTime::<Utc>::from_timestamp_millis)
            .map(|time| rfc3339_in(time, tz));
        json!({
            "symbol": self.symbol,
            "requested": [self.requested],
            "name": self.name,
            "name_local": self.name,
            "name_en": self.name_en,
            "currency": self.currency,
            "asset_class": self.asset_class,
            "price": self.price,
            "change": self.change,
            "change_percent": self.change_percent,
            "previous_close": self.previous_close,
            "open": self.open,
            "high": self.high,
            "low": self.low,
            "volume": self.volume,
            "amount": self.amount,
            "market_cap": self.market_cap,
            "pe_ratio": self.pe_ratio,
            "pb_ratio": self.pb_ratio,
            "source": self.source,
            "as_of": self.as_of_ms,
            "as_of_iso": as_of_iso,
            // 东财私有字段：备源没有，显式 `null` 保持行形状稳定。
            "eastmoney_code": Value::Null,
        })
    }
}

/// 一个源一次批量取数的结果。
#[derive(Debug, Clone)]
pub struct QuoteBatch {
    /// 归一化后的行（顺序与请求一致）。
    pub rows: Vec<Value>,
    /// 这批数据里最新的时间（空数据时由调用方给 `Utc::now()`）。
    pub as_of: DateTime<Utc>,
    /// 信封 `as_of` 渲染用的时区（取第一个能解析的标的的交易所时区）。
    pub tz: Tz,
}

impl QuoteBatch {
    /// 从行里推导最新的行情时间。
    #[must_use]
    pub fn latest_as_of(rows: &[Value]) -> Option<DateTime<Utc>> {
        rows.iter()
            .filter_map(|row| row.get("as_of").and_then(Value::as_i64))
            .max()
            .and_then(DateTime::<Utc>::from_timestamp_millis)
    }
}

/// 读第 `index` 个 `~` / `,` 分隔字段并解析成 `f64`。
#[must_use]
pub(crate) fn field_f64(fields: &[&str], index: usize) -> Option<f64> {
    let raw = fields.get(index)?.trim();
    if raw.is_empty() || raw == "--" {
        return None;
    }
    raw.parse::<f64>().ok().filter(|value| value.is_finite())
}

/// 读整数（成交量这类字段偶尔带 `.0`）。
#[must_use]
pub(crate) fn field_i64(fields: &[&str], index: usize) -> Option<i64> {
    let value = field_f64(fields, index)?;
    i64::try_from(value.round() as i128).ok()
}

/// 把"本地时间字符串 + 格式 + 时区"解析成 Unix 毫秒。
#[must_use]
pub(crate) fn local_ms(raw: &str, format: &str, tz: Tz) -> Option<i64> {
    let naive = NaiveDateTime::parse_from_str(raw.trim(), format).ok()?;
    tz.from_local_datetime(&naive)
        .earliest()
        .map(|time| time.timestamp_millis())
}

/// 涨跌额 → 涨跌幅（百分数，四舍五入到两位）。
///
/// 新浪 A 股只给价格与昨收，涨跌幅要自己算；舍入规则与东财 `f170` 一致
/// （两位小数），避免 `0.228...` 这种浮点噪声进响应。
#[must_use]
pub(crate) fn percent_change(price: Option<f64>, previous_close: Option<f64>) -> Option<f64> {
    let price = price?;
    let previous_close = previous_close?;
    if previous_close == 0.0 {
        return None;
    }
    Some(round_to(
        (price - previous_close) / previous_close * 100.0,
        2,
    ))
}

/// 涨跌额（价格 - 昨收，按两位小数舍入）。
#[must_use]
pub(crate) fn absolute_change(price: Option<f64>, previous_close: Option<f64>) -> Option<f64> {
    Some(round_to(price? - previous_close?, 2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_helpers_round_like_eastmoney() {
        assert_eq!(absolute_change(Some(1472.36), Some(1469.0)), Some(3.36));
        assert_eq!(percent_change(Some(1472.36), Some(1469.0)), Some(0.23));
        assert_eq!(absolute_change(Some(12.23), Some(12.45)), Some(-0.22));
        assert_eq!(percent_change(Some(12.23), Some(12.45)), Some(-1.77));
        assert_eq!(percent_change(Some(1.0), Some(0.0)), None);
    }

    #[test]
    fn row_shape_matches_eastmoney() {
        let quote = Quote::new("tencent", InstrumentKind::Stock, "aapl");
        let value = quote.to_value(crate::parse::US_TZ);
        assert_eq!(value["symbol"], "AAPL");
        assert_eq!(value["requested"][0], "aapl");
        assert_eq!(value["asset_class"], "equity");
        assert_eq!(value["eastmoney_code"], Value::Null);
        for field in [
            "name",
            "name_local",
            "name_en",
            "currency",
            "price",
            "change",
            "change_percent",
            "previous_close",
            "open",
            "high",
            "low",
            "volume",
            "amount",
            "market_cap",
            "pe_ratio",
            "pb_ratio",
            "source",
            "as_of",
            "as_of_iso",
        ] {
            assert!(value.get(field).is_some(), "缺字段 {field}: {value}");
        }
    }
}
