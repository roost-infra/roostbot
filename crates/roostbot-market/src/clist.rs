//! 东方财富 `clist`（全市场 / 板块列表）的纯解析与聚合（ADR 0019）。
//!
//! 上游是 **一次请求拿一页** 的列表接口：
//! `https://push2.eastmoney.com/api/qt/clist/get`。它同时是「全市场行情」
//! （`fs=m:0+t:6,m:0+t:80,m:1+t:2,m:1+t:23`）与「行业 / 概念板块」
//! （`fs=m:90+t:2` / `m:90+t:3`）的数据源。请求、分页与缓存都在
//! [`crate::eastmoney`]；这里**只做纯解析与聚合**：不发请求、不决定 TTL，
//! 便于用录制的 JSON 做单测。
//!
//! 字段口径（`fltt=2&invt=2`，2026-11 本机实测）：
//!
//! | 字段 | 含义 |
//! |---|---|
//! | `f2` | 最新价 / 板块点位 |
//! | `f3` | 涨跌幅（%） |
//! | `f5` | 成交量（A 股为手） |
//! | `f6` | 成交额（元） |
//! | `f7` | 振幅（%） |
//! | `f8` | 换手率（%） |
//! | `f10` | 量比 |
//! | `f12` / `f13` | 代码 / 市场号（1 = 沪，0 = 深或北） |
//! | `f14` | 名称 |
//! | `f104` / `f105` | 板块内上涨 / 下跌家数 |
//! | `f124` | 行情时间（Unix 秒） |
//! | `f128` / `f140` / `f141` | 领涨股名称 / 代码 / 市场号 |
//!
//! 停牌 / 无报价的行会给字符串 `"-"`：解析成 `None`，**不补 0**；聚合时
//! 这类行不进涨跌分布（否则"平盘"会被停牌股灌水）。因此 `total` 是
//! **有报价的标的数**，与各分布桶之和严格相等。

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

use crate::error::MarketError;

/// 全市场 A 股：深主板 / 创业板 / 沪主板 / 科创板。
pub const ALL_A_SHARES_FS: &str = "m:0+t:6,m:0+t:80,m:1+t:2,m:1+t:23";
/// 行业板块。
pub const INDUSTRY_FS: &str = "m:90+t:2";
/// 概念板块。
pub const CONCEPT_FS: &str = "m:90+t:3";

/// 全市场 / 排行请求的字段。
pub const QUOTE_FIELDS: &str = "f2,f3,f5,f6,f7,f8,f10,f12,f13,f14,f124";
/// 板块请求的字段（多要板块内涨跌家数与领涨股）。
pub const SECTOR_FIELDS: &str = "f2,f3,f6,f8,f12,f14,f104,f105,f124,f128,f140,f141";

/// 涨停 / 跌停的近似阈值：涨跌幅绝对值 ≥ 9.8% 即计入。
///
/// 东财 clist 不直接给"是否涨停"（那在 P1 的 `push2ex` 涨停池里），这里用
/// 幅度归一：10% 主板、20% 创业板 / 科创板、30% 北交所的涨停都会落进
/// `≥ 9.8`，代价是极少数无涨跌幅限制的新股会被算成涨停。
pub const LIMIT_UP_THRESHOLD: f64 = 9.8;
/// 跌停阈值（见 [`LIMIT_UP_THRESHOLD`]）。
pub const LIMIT_DOWN_THRESHOLD: f64 = -9.8;

/// 涨跌分布的 13 个桶，按从跌到涨排序。
///
/// 桶是**半开区间** `[low, high)`（最两端的桶除外），例如 `-9~-7` 表示
/// `[-9, -7)`：`-7.0` 属于 `-7~-5`。这样每个有报价的标的恰好落进一个桶，
/// 各桶之和等于 [`Breadth::total`]。
pub const BUCKET_LABELS: [&str; 13] = [
    "≤-9", "-9~-7", "-7~-5", "-5~-3", "-3~-1", "-1~0", "0", "0~1", "1~3", "3~5", "5~7", "7~9", "≥9",
];

/// 排行可选字段（`/ashare/rank?field=`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RankField {
    Change,
    VolumeRatio,
    Turnover,
    Amplitude,
}

impl RankField {
    /// 解析查询参数；未知值返回 `None`（由 API 层转 400，不静默回落）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "change" => Some(Self::Change),
            "volume_ratio" => Some(Self::VolumeRatio),
            "turnover" => Some(Self::Turnover),
            "amplitude" => Some(Self::Amplitude),
            _ => None,
        }
    }

    /// 对外的名字（响应里回显）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Change => "change",
            Self::VolumeRatio => "volume_ratio",
            Self::Turnover => "turnover",
            Self::Amplitude => "amplitude",
        }
    }

    /// 上游排序字段 `fid`。
    #[must_use]
    pub const fn fid(self) -> &'static str {
        match self {
            Self::Change => "f3",
            Self::VolumeRatio => "f10",
            Self::Turnover => "f8",
            Self::Amplitude => "f7",
        }
    }
}

/// 排行的方向（`/ashare/rank?order=`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RankOrder {
    Desc,
    Asc,
}

impl RankOrder {
    /// 解析查询参数；未知值返回 `None`（API 层转 400）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "desc" => Some(Self::Desc),
            "asc" => Some(Self::Asc),
            _ => None,
        }
    }

    /// 对外的名字（响应里回显）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Desc => "desc",
            Self::Asc => "asc",
        }
    }

    /// 上游的 `po`：1 = 降序，0 = 升序。
    #[must_use]
    pub const fn po(self) -> u8 {
        match self {
            Self::Desc => 1,
            Self::Asc => 0,
        }
    }
}

/// 板块类别（`/ashare/sectors?kind=`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectorKind {
    Industry,
    Concept,
}

impl SectorKind {
    /// 解析查询参数；未知值返回 `None`（API 层转 400）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "industry" => Some(Self::Industry),
            "concept" => Some(Self::Concept),
            _ => None,
        }
    }

    /// 对外的名字（响应里回显）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Industry => "industry",
            Self::Concept => "concept",
        }
    }

    /// 上游的 `fs` 过滤串。
    #[must_use]
    pub const fn fs(self) -> &'static str {
        match self {
            Self::Industry => INDUSTRY_FS,
            Self::Concept => CONCEPT_FS,
        }
    }
}

/// 一行 clist（个股 / 指数 / 板块共用；没有的字段是 `None`）。
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    /// 上游代码（`600519` / `BK0477`）。
    pub code: String,
    /// 市场号（1 = 沪，0 = 深 / 北）。
    pub market: u32,
    /// 名称。
    pub name: String,
    /// 展示用标的（`600519.SH`；板块代码原样）。
    pub symbol: String,
    /// 最新价 / 点位。
    pub price: Option<f64>,
    /// 涨跌幅（%）。
    pub change_pct: Option<f64>,
    /// 成交量（A 股为手）。
    pub volume: Option<f64>,
    /// 成交额（元）。
    pub amount: Option<f64>,
    /// 振幅（%）。
    pub amplitude: Option<f64>,
    /// 换手率（%）。
    pub turnover: Option<f64>,
    /// 量比。
    pub volume_ratio: Option<f64>,
    /// 板块内上涨家数。
    pub up: Option<u32>,
    /// 板块内下跌家数。
    pub down: Option<u32>,
    /// 领涨股名称。
    pub lead_name: Option<String>,
    /// 领涨股展示用标的。
    pub lead_symbol: Option<String>,
    /// 行情时间（Unix 秒）。
    pub as_of: Option<i64>,
}

impl Row {
    /// 解析一行；缺代码的行直接丢弃。
    #[must_use]
    pub fn from_value(value: &Value) -> Option<Self> {
        let code = value.get("f12").and_then(Value::as_str)?.trim().to_owned();
        if code.is_empty() {
            return None;
        }
        let market = integer(value, "f13")
            .and_then(|raw| u32::try_from(raw).ok())
            .unwrap_or(0);
        let name = value
            .get("f14")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let lead_name = value
            .get("f128")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        let lead_market = integer(value, "f141")
            .and_then(|raw| u32::try_from(raw).ok())
            .unwrap_or(0);
        let lead_symbol = value
            .get("f140")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|code| !code.is_empty())
            .map(|code| symbol_for(lead_market, code));
        Some(Self {
            symbol: symbol_for(market, &code),
            code,
            market,
            name,
            price: number(value, "f2"),
            change_pct: number(value, "f3"),
            volume: number(value, "f5"),
            amount: number(value, "f6"),
            amplitude: number(value, "f7"),
            turnover: number(value, "f8"),
            volume_ratio: number(value, "f10"),
            up: count(value, "f104"),
            down: count(value, "f105"),
            lead_name,
            lead_symbol,
            as_of: integer(value, "f124"),
        })
    }
}

/// 列表响应 → 行数组。
///
/// `rc != 0` 是上游报错（形状变了 / 参数被拒），转 [`MarketError::Invalid`]；
/// `data: null` 是"空列表"，不是错误。
pub fn rows(payload: &Value) -> Result<Vec<Row>, MarketError> {
    let rc = integer(payload, "rc").unwrap_or(0);
    if rc != 0 {
        return Err(MarketError::Invalid {
            message: format!("东方财富 clist 返回 rc={rc}"),
        });
    }
    let Some(data) = payload.get("data").filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let diff = data
        .get("diff")
        .and_then(Value::as_array)
        .ok_or_else(|| MarketError::Invalid {
            message: "东方财富 clist 响应缺少 data.diff 数组".to_owned(),
        })?;
    Ok(diff.iter().filter_map(Row::from_value).collect())
}

/// 上游报告的标的总数（翻页用；缺失时 `None`）。
#[must_use]
pub fn total(payload: &Value) -> Option<u32> {
    payload
        .pointer("/data/total")
        .and_then(Value::as_i64)
        .and_then(|raw| u32::try_from(raw).ok())
}

/// 一批行里最新的行情时间。
#[must_use]
pub fn latest_as_of(rows: &[Row]) -> Option<DateTime<Utc>> {
    rows.iter()
        .filter_map(|row| row.as_of)
        .max()
        .and_then(|seconds| DateTime::<Utc>::from_timestamp(seconds, 0))
}

/// 代码 + 市场号 → 展示用标的。
///
/// 市场号 1 = 沪；0 里北交所的代码以 4 / 8 / 9 开头（`920xxx` 也是北交所），
/// 其余是深市。板块代码（`BK...`）原样返回。
#[must_use]
pub fn symbol_for(market: u32, code: &str) -> String {
    if code.starts_with("BK") {
        return code.to_owned();
    }
    let venue = if market == 1 {
        "SH"
    } else if code.starts_with('4') || code.starts_with('8') || code.starts_with('9') {
        "BJ"
    } else {
        "SZ"
    };
    format!("{code}.{venue}")
}

/// 一个涨跌分布桶。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bucket {
    /// 桶名（见 [`BUCKET_LABELS`]）。
    pub bucket: &'static str,
    /// 落在这个桶里的标的数。
    pub count: u32,
}

/// 全市场涨跌聚合。
#[derive(Debug, Clone, PartialEq)]
pub struct Breadth {
    /// 有报价的标的数（= 各分布桶之和）。
    pub total: u32,
    /// 上涨家数。
    pub up: u32,
    /// 下跌家数。
    pub down: u32,
    /// 平盘家数。
    pub flat: u32,
    /// 涨幅 ≥ 9.8% 的家数。
    pub limit_up: u32,
    /// 跌幅 ≤ -9.8% 的家数。
    pub limit_down: u32,
    /// 上涨家数占比，0..1，保留 3 位小数。
    pub temperature: f64,
    /// 13 个桶（固定顺序，缺失的桶 `count: 0`）。
    pub buckets: Vec<Bucket>,
}

/// 把一批带涨跌幅的行聚合成涨跌分布。
///
/// 没有涨跌幅（停牌 / `"-"`）的行**不计数**：`total` 是"有报价的标的数"，
/// 不是"全市场挂牌数"，这样各桶之和与 `total` 严格相等。
#[must_use]
pub fn breadth(rows: &[Row]) -> Breadth {
    let mut counts = [0_u32; BUCKET_LABELS.len()];
    let mut up = 0_u32;
    let mut down = 0_u32;
    let mut flat = 0_u32;
    let mut limit_up = 0_u32;
    let mut limit_down = 0_u32;
    for row in rows {
        let Some(change) = row.change_pct else {
            continue;
        };
        counts[bucket_index(change)] += 1;
        if change > 0.0 {
            up += 1;
        } else if change < 0.0 {
            down += 1;
        } else {
            flat += 1;
        }
        if change >= LIMIT_UP_THRESHOLD {
            limit_up += 1;
        }
        if change <= LIMIT_DOWN_THRESHOLD {
            limit_down += 1;
        }
    }
    let total = up + down + flat;
    let temperature = if total == 0 {
        0.0
    } else {
        (f64::from(up) / f64::from(total) * 1000.0).round() / 1000.0
    };
    let buckets = BUCKET_LABELS
        .iter()
        .zip(counts)
        .map(|(bucket, count)| Bucket { bucket, count })
        .collect();
    Breadth {
        total,
        up,
        down,
        flat,
        limit_up,
        limit_down,
        temperature,
        buckets,
    }
}

/// 排行一行 → 对外 JSON。
#[must_use]
pub fn rank_item(row: &Row) -> Value {
    json!({
        "symbol": row.symbol,
        "name": row.name,
        "price": row.price,
        "change_pct": row.change_pct,
        "volume_ratio": row.volume_ratio,
        // 两种拼写都保留：`turnover` 是 #157 的形状，`turnover_rate` 是
        // ADR 0019 的形状；前端读哪个都不缺。
        "turnover": row.turnover,
        "turnover_rate": row.turnover,
        "amplitude": row.amplitude,
        "amount": row.amount,
    })
}

/// 板块一行 → 对外 JSON。
#[must_use]
pub fn sector_item(row: &Row) -> Value {
    json!({
        "code": row.code,
        "name": row.name,
        "change_pct": row.change_pct,
        "turnover_rate": row.turnover,
        "amount": row.amount,
        "up": row.up,
        "down": row.down,
        // `leading` 是 #157 的形状；`lead_name` / `lead_symbol` 是 ADR 0019 的。
        "leading": row.lead_name,
        "lead_name": row.lead_name,
        "lead_symbol": row.lead_symbol,
    })
}

/// 涨跌幅 → 桶下标（半开区间，见 [`BUCKET_LABELS`]）。
fn bucket_index(change: f64) -> usize {
    if change <= -9.0 {
        0
    } else if change < -7.0 {
        1
    } else if change < -5.0 {
        2
    } else if change < -3.0 {
        3
    } else if change < -1.0 {
        4
    } else if change < 0.0 {
        5
    } else if change == 0.0 {
        6
    } else if change < 1.0 {
        7
    } else if change < 3.0 {
        8
    } else if change < 5.0 {
        9
    } else if change < 7.0 {
        10
    } else if change < 9.0 {
        11
    } else {
        12
    }
}

/// 数字字段：上游可能给数字，也可能给 `"-"`（停牌）。
fn number(value: &Value, key: &str) -> Option<f64> {
    match value.get(key)? {
        Value::Number(number) => number.as_f64(),
        Value::String(raw) => raw.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn integer(value: &Value, key: &str) -> Option<i64> {
    match value.get(key)? {
        Value::Number(number) => number.as_i64(),
        Value::String(raw) => raw.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn count(value: &Value, key: &str) -> Option<u32> {
    integer(value, key).and_then(|raw| u32::try_from(raw).ok())
}

/// 构造一个 clist 单页响应（测试与文档用；生产响应来自上游）。
#[must_use]
pub fn page(rows: &[Value], total: u32) -> Value {
    let mut data = Map::new();
    data.insert("total".to_owned(), json!(total));
    data.insert("diff".to_owned(), Value::Array(rows.to_vec()));
    json!({ "rc": 0, "data": Value::Object(data) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quote(code: &str, market: u32, change: f64) -> Value {
        json!({
            "f2": 10.0, "f3": change, "f5": 1000, "f6": 10000.0,
            "f7": 2.0, "f8": 1.5, "f10": 1.2, "f12": code, "f13": market,
            "f14": "测试", "f124": 1_795_765_197,
        })
    }

    #[test]
    fn rows_parse_numbers_and_skip_code_less_entries() {
        let payload = page(
            &[
                quote("600519", 1, 2.31),
                quote("300750", 0, -1.2),
                json!({ "f14": "没有代码" }),
            ],
            3,
        );
        let rows = rows(&payload).expect("解析成功");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].symbol, "600519.SH");
        assert_eq!(rows[1].symbol, "300750.SZ");
        assert_eq!(rows[0].change_pct, Some(2.31));
        assert_eq!(total(&payload), Some(3));
        assert!(latest_as_of(&rows).is_some());
    }

    #[test]
    fn bse_codes_get_the_bj_suffix() {
        assert_eq!(symbol_for(0, "920001"), "920001.BJ");
        assert_eq!(symbol_for(0, "430047"), "430047.BJ");
        assert_eq!(symbol_for(0, "002594"), "002594.SZ");
        assert_eq!(symbol_for(1, "688371"), "688371.SH");
        assert_eq!(symbol_for(0, "BK0477"), "BK0477");
    }

    #[test]
    fn suspended_rows_are_parsed_as_null_figures() {
        let payload = page(
            &[json!({ "f3": "-", "f12": "600001", "f13": 1, "f124": 1_795_765_197 })],
            1,
        );
        let rows = rows(&payload).expect("解析成功");
        assert_eq!(rows[0].change_pct, None);
        assert_eq!(rows[0].price, None);
    }

    #[test]
    fn breadth_counts_every_quoted_row_once() {
        let rows: Vec<Row> = [
            quote("600519", 1, 10.01),
            quote("300750", 0, 9.9),
            quote("000001", 0, 2.5),
            quote("600036", 1, 0.0),
            quote("002594", 0, -0.4),
            quote("601318", 1, -9.99),
            json!({ "f3": "-", "f12": "600001", "f13": 1 }),
        ]
        .iter()
        .filter_map(Row::from_value)
        .collect();
        let breadth = breadth(&rows);
        assert_eq!(breadth.total, 6, "停牌股不计入");
        assert_eq!(breadth.up, 3);
        assert_eq!(breadth.down, 2);
        assert_eq!(breadth.flat, 1);
        assert_eq!(breadth.limit_up, 2, "≥ 9.8 的都算涨停");
        assert_eq!(breadth.limit_down, 1);
        assert!((breadth.temperature - 0.5).abs() < 1e-9);
        assert_eq!(
            breadth
                .buckets
                .iter()
                .map(|bucket| bucket.count)
                .sum::<u32>(),
            breadth.total,
            "各桶之和必须等于 total"
        );
        assert_eq!(breadth.buckets.len(), BUCKET_LABELS.len());
    }

    #[test]
    fn buckets_use_half_open_intervals() {
        let rows: Vec<Row> = [
            json!({ "f3": -9.0 }),
            json!({ "f3": -8.99 }),
            json!({ "f3": -7.0 }),
            json!({ "f3": 0.0 }),
            json!({ "f3": 0.01 }),
            json!({ "f3": 0.99 }),
            json!({ "f3": 1.0 }),
            json!({ "f3": 9.0 }),
        ]
        .iter()
        .map(|value| {
            let mut value = value.clone();
            value["f12"] = json!("600000");
            value["f13"] = json!(1);
            Row::from_value(&value).expect("行可解析")
        })
        .collect();
        let breadth = breadth(&rows);
        let count = |label: &str| {
            breadth
                .buckets
                .iter()
                .find(|bucket| bucket.bucket == label)
                .map_or(0, |bucket| bucket.count)
        };
        assert_eq!(count("≤-9"), 1);
        assert_eq!(count("-9~-7"), 1);
        assert_eq!(count("-7~-5"), 1);
        assert_eq!(count("0"), 1);
        assert_eq!(count("0~1"), 2);
        assert_eq!(count("1~3"), 1);
        assert_eq!(count("≥9"), 1);
    }

    #[test]
    fn an_empty_market_is_zero_not_an_error() {
        let payload = json!({ "rc": 0, "data": null });
        assert!(rows(&payload).expect("空列表可解析").is_empty());
        let breadth = breadth(&[]);
        assert_eq!(breadth.total, 0);
        assert!(breadth.temperature.abs() < 1e-9);
        assert!(
            breadth.buckets.iter().all(|bucket| bucket.count == 0),
            "没有数据时每个桶都是 0"
        );
    }

    #[test]
    fn upstream_rc_is_an_invalid_response() {
        let error = rows(&json!({ "rc": 102, "data": null })).expect_err("rc 非 0");
        assert!(matches!(error, MarketError::Invalid { .. }));
    }

    #[test]
    fn rank_and_sector_items_carry_both_spellings() {
        let sector = json!({
            "f2": 36281.19, "f3": 17.6, "f6": 44_511_473_222.0, "f8": 3.91,
            "f12": "BK1326", "f14": "半导体设备", "f104": 25, "f105": 0,
            "f124": 1_795_765_197, "f128": "三佳科技", "f140": "600520", "f141": 1,
        });
        let row = Row::from_value(&sector).expect("板块行可解析");
        let item = sector_item(&row);
        assert_eq!(item["code"], "BK1326");
        assert_eq!(item["up"], 25);
        assert_eq!(item["down"], 0);
        assert_eq!(item["leading"], "三佳科技");
        assert_eq!(item["lead_symbol"], "600520.SH");
        assert_eq!(item["turnover_rate"], 3.91);
        assert_eq!(item["amount"], 44_511_473_222.0);

        let quote = Row::from_value(&quote("600519", 1, 2.31)).expect("个股行可解析");
        let item = rank_item(&quote);
        assert_eq!(item["symbol"], "600519.SH");
        assert_eq!(item["change_pct"], 2.31);
        assert_eq!(item["turnover"], 1.5);
        assert_eq!(item["turnover_rate"], 1.5);
        assert_eq!(item["volume_ratio"], 1.2);
    }
}
