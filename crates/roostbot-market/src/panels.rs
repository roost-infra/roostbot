//! 行情页"公司概览 / 分析师 / 财报日历"面板的解析（东财）。
//!
//! 两个上游域：
//!
//! | 用途 | 地址 |
//! |---|---|
//! | 报价 / 52 周区间 | `push2.eastmoney.com/api/qt/stock/get` |
//! | 美股 F10 资料 / 财务 / 评级 | `datacenter.eastmoney.com/securities/api/data/v1/get` |
//!
//! 这里**只做纯解析**：不发请求、不决定 TTL、不碰缓存。拿不到的字段一律
//! 省略或 `null`，绝不补 0 或编一个看起来合理的数：
//!
//! - 东财美股没有"分析师一致预期 EPS"与"财报日历"，`earningsSurprises` /
//!   `revenueByProduct` 等块直接省略，由 API 层把整个接口标成不可用；
//! - 财务指标表（`RPT_USF10_FN_GMAININDICATOR`）没有营业利润 / EBITDA，
//!   对应字段给 `null`；
//! - 现金流表按 `STD_ITEM_CODE` 长表返回，只聚合经营现金流与资本开支两项。

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

use crate::error::MarketError;
use crate::parse::{
    currency_for_market, int_field, nonzero, number_field, rfc3339_in, scaled, tz_for_market,
};
use crate::secid::SecId;

/// secid → 东财美股 F10 的 `SECUCODE`（`GOOGL.O` / `JPM.N` / `AMEX` 的 `.A`）。
///
/// 非美股（或未知市场号）返回 `None`：**不猜**后缀，猜错会返回别的公司的数据。
#[must_use]
pub(crate) fn us_secucode(secid: &SecId) -> Option<String> {
    let suffix = match secid.market {
        105 => "O", // NASDAQ
        106 => "N", // NYSE
        107 => "A", // AMEX
        _ => return None,
    };
    Some(format!("{}.{suffix}", secid.code))
}

/// datacenter 响应 → 行数组。
///
/// 东财用 `code = 9201` / `success = false` 表示"查询成功但返回数据为空"
/// （实测 `SNAP.O` 的机构评级、无 F10 数据的标的都是这个形状）。这是
/// **空结果**，不是错误；其它失败（例如 `9501 报表配置不存在`）才是
/// [`MarketError::Invalid`]——接口形状变了，不能静默当空。
pub(crate) fn datacenter_rows(payload: &Value) -> Result<Vec<Value>, MarketError> {
    if payload
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Ok(payload
            .pointer("/result/data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default());
    }
    let code = payload.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code == 9201 {
        return Ok(Vec::new());
    }
    let message = payload
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("未知错误");
    Err(MarketError::Invalid {
        message: format!("东方财富 datacenter 返回失败：{message}（code {code}）"),
    })
}

/// 一个报价块（`CompanyOverviewArtifact.quote`）。
///
/// 单位与 `snapshot_row` 一致：价格按 `f59` 的小数位换算，涨跌幅按 2 位；
/// 市盈率 `f163`（美股，静）与 `f162`（A 股）都是 ×100，0 表示"不适用"。
#[must_use]
pub(crate) fn quote(data: &Value, market: u32) -> Value {
    let digits = int_field(data, "f59").unwrap_or(2).clamp(0, 6);
    let digits = u32::try_from(digits).unwrap_or(2);
    let tz = tz_for_market(market);
    let pe = nonzero(scaled(data, "f163", 2)).or_else(|| nonzero(scaled(data, "f162", 2)));
    let as_of_local = int_field(data, "f86")
        .and_then(|seconds| DateTime::<Utc>::from_timestamp(seconds, 0))
        .map(|time| rfc3339_in(time, tz));
    json!({
        "price": scaled(data, "f43", digits),
        "change": scaled(data, "f169", digits),
        "changePct": scaled(data, "f170", 2),
        "open": scaled(data, "f46", digits),
        "previousClose": scaled(data, "f60", digits),
        "dayHigh": scaled(data, "f44", digits),
        "dayLow": scaled(data, "f45", digits),
        // 52 周区间是 push2 的 f174 / f175（同样按 f59 放大）。
        "yearHigh": scaled(data, "f174", digits),
        "yearLow": scaled(data, "f175", digits),
        "volume": int_field(data, "f47"),
        "marketCap": nonzero(number_field(data, "f116")),
        "pe": pe,
        "as_of_local": as_of_local,
        "source": "eastmoney",
    })
}

/// 报价的计价币种：优先上游 `f172`（USD / CNY / HKD），否则按市场号推断。
#[must_use]
pub(crate) fn quote_currency(data: &Value, market: u32) -> String {
    data.get("f172")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|code| !code.is_empty())
        .map_or_else(
            || currency_for_market(market).to_owned(),
            str::to_ascii_uppercase,
        )
}

/// 报价时间（`f86`，epoch 秒）；没有就回退到当前时刻。
#[must_use]
pub(crate) fn quote_as_of(data: &Value) -> Option<DateTime<Utc>> {
    int_field(data, "f86").and_then(|seconds| DateTime::<Utc>::from_timestamp(seconds, 0))
}

/// 公司资料 / 证券资料合并成 `profile` 块。
///
/// 字段名是东财的（`BELONG_INDUSTRY` 等），映射成前端可读的键；值为
/// `null` 的字段直接省略。两块都空时返回 `Value::Null`，由调用方省略该键。
#[must_use]
pub(crate) fn company_profile(profile: Option<&Value>, security: Option<&Value>) -> Value {
    let mut map = Map::new();
    let text = |row: &Value, key: &str, date_only: bool| -> Option<Value> {
        row.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| {
                let value = if date_only {
                    value.get(0..10).unwrap_or(value)
                } else {
                    value
                };
                json!(value)
            })
    };
    if let Some(row) = profile {
        for (target, source, date_only) in [
            ("industry", "BELONG_INDUSTRY", false),
            ("website", "ORG_WEB", false),
            ("country", "COUNTRY", false),
            ("address", "ADDRESS", false),
            ("chairman", "CHAIRMAN", false),
            ("founded", "FOUND_DATE", true),
            ("description", "ORG_PROFILE", false),
        ] {
            if let Some(value) = text(row, source, date_only) {
                map.insert(target.to_owned(), value);
            }
        }
        if let Some(employees) = int_field(row, "EMP_NUM").filter(|count| *count > 0) {
            map.insert("employees".to_owned(), json!(employees));
        }
    }
    if let Some(row) = security {
        for (target, source, date_only) in [
            ("exchange", "TRADE_MARKET", false),
            ("isin", "ISIN_CODE", false),
            ("listingDate", "LISTING_DATE", true),
        ] {
            if let Some(value) = text(row, source, date_only) {
                map.insert(target.to_owned(), value);
            }
        }
    }
    if map.is_empty() {
        Value::Null
    } else {
        Value::Object(map)
    }
}

/// 季度财务（`CompanyOverviewArtifact.quarterlyFundamentals`，由旧到新）。
///
/// 只取单季报（`DATE_TYPE_CODE` 003 / 006 / 007 / 008），同一报告期只保留
/// 第一条：东财同一张表里既有单季报也有年报 / 中报累计，混在一起会把
/// "单季营收"画成"全年营收"。
#[must_use]
pub(crate) fn quarterly_fundamentals(rows: &[Value]) -> Vec<Value> {
    let mut seen = std::collections::BTreeSet::new();
    let mut quarters = Vec::new();
    for row in rows {
        let Some(kind) = row.get("DATE_TYPE_CODE").and_then(Value::as_str) else {
            continue;
        };
        if !matches!(kind, "003" | "006" | "007" | "008") {
            continue;
        }
        let Some(date) = report_date(row) else {
            continue;
        };
        if !seen.insert(date.to_owned()) {
            continue;
        }
        let period = row
            .get("REPORT_TYPE")
            .and_then(Value::as_str)
            .unwrap_or(date);
        quarters.push((
            date.to_owned(),
            json!({
                "period": period,
                "date": date,
                "revenue": number_field(row, "OPERATE_INCOME"),
                "netIncome": number_field(row, "PARENT_HOLDER_NETPROFIT"),
                "grossProfit": number_field(row, "GROSS_PROFIT"),
                // 指标表没有营业利润 / EBITDA：省略到 null，不拿净利润顶替。
                "operatingIncome": Value::Null,
                "ebitda": Value::Null,
                "epsDiluted": number_field(row, "DILUTED_EPS")
                    .or_else(|| number_field(row, "BASIC_EPS")),
                // 东财给百分数（59.69），前端按小数（0.5969）乘 100 画图。
                "grossMargin": fraction(row, "GROSS_PROFIT_RATIO"),
                "operatingMargin": Value::Null,
                "netMargin": fraction(row, "NET_PROFIT_RATIO"),
            }),
        ));
        if quarters.len() >= 8 {
            break;
        }
    }
    quarters.reverse();
    quarters.into_iter().map(|(_, row)| row).collect()
}

/// 现金流长表里一个报告期的两个科目（经营现金流 / 资本开支）。
struct Quarter {
    period: Option<String>,
    operating: Option<f64>,
    capex: Option<f64>,
}

/// 季度现金流（`cashFlow`）。
///
/// 东财现金流是"一行一个科目"的长表，这里只聚合：
/// - `003999` 经营活动产生的现金流量净额 → `operatingCashFlow`；
/// - `005002` 购买固定资产（上游是负数流出）→ `capitalExpenditure`；
/// - `freeCashFlow = operatingCashFlow + capitalExpenditure`（两项都有才算）。
#[must_use]
pub(crate) fn cash_flow(rows: &[Value]) -> Vec<Value> {
    let mut quarters: BTreeMap<String, Quarter> = BTreeMap::new();
    for row in rows {
        let Some(date) = report_date(row).map(str::to_owned) else {
            continue;
        };
        let Some(code) = row.get("STD_ITEM_CODE").and_then(Value::as_str) else {
            continue;
        };
        if !matches!(code, "003999" | "005002") {
            continue;
        }
        let amount = number_field(row, "AMOUNT");
        let entry = quarters.entry(date).or_insert_with(|| Quarter {
            period: row.get("REPORT").and_then(Value::as_str).map(str::to_owned),
            operating: None,
            capex: None,
        });
        if code == "003999" {
            entry.operating = amount;
        } else {
            entry.capex = amount;
        }
    }
    let mut values: Vec<(String, Value)> = quarters
        .into_iter()
        .filter_map(|(date, quarter)| {
            let operating = quarter.operating?;
            let free = quarter.capex.map(|capex| operating + capex);
            let period = quarter.period.unwrap_or_else(|| date.clone());
            Some((
                date.clone(),
                json!({
                    "period": period,
                    "date": date,
                    "operatingCashFlow": operating,
                    "capitalExpenditure": quarter.capex,
                    "freeCashFlow": free,
                }),
            ))
        })
        .collect();
    values.sort_by(|left, right| left.0.cmp(&right.0));
    if values.len() > 8 {
        values = values.split_off(values.len() - 8);
    }
    values.into_iter().map(|(_, row)| row).collect()
}

/// 价格表现（`performance`）：用日线收盘价算 1D / 5D / 1M / 3M / 6M / YTD / 1Y。
///
/// 日线是前复权（`fqt=1`），所以这些是含分红的近似总回报；样本不足的区间
/// 直接省略，不拿短窗口冒充长窗口。
#[must_use]
pub(crate) fn performance(rows: &[Value]) -> Value {
    let closes: Vec<(String, f64)> = rows
        .iter()
        .filter_map(|row| {
            let date = row
                .get("time_iso")
                .and_then(Value::as_str)
                .and_then(|raw| raw.get(0..10))?
                .to_owned();
            let close = row.get("close").and_then(Value::as_f64)?;
            Some((date, close))
        })
        .collect();
    if closes.len() < 2 {
        return Value::Null;
    }
    let latest = closes.last().map(|(_, close)| *close).unwrap_or_default();
    if latest <= 0.0 {
        return Value::Null;
    }
    let mut map = Map::new();
    for (key, back) in [
        ("1D", 1usize),
        ("5D", 5),
        ("1M", 21),
        ("3M", 63),
        ("6M", 126),
        ("1Y", 251),
    ] {
        if closes.len() > back {
            let base = closes[closes.len() - 1 - back].1;
            if let Some(pct) = change_percent(latest, base) {
                map.insert(key.to_owned(), json!(pct));
            }
        }
    }
    // YTD 基准 = 去年最后一个交易日的收盘；没有跨年数据就省略。
    let year = closes
        .last()
        .and_then(|(date, _)| date.get(0..4))
        .and_then(|raw| raw.parse::<i32>().ok());
    if let Some(year) = year {
        let first_of_year = format!("{year}-01-01");
        if let Some((_, base)) = closes
            .iter()
            .rev()
            .find(|(date, _)| date.as_str() < first_of_year.as_str())
            && let Some(pct) = change_percent(latest, *base)
        {
            map.insert("YTD".to_owned(), json!(pct));
        }
    }
    if map.is_empty() {
        Value::Null
    } else {
        Value::Object(map)
    }
}

/// 一家机构最近一次（较新）的评级，用来和更老的一次比较。
#[derive(Clone)]
struct Rated {
    rank: i32,
    name: String,
    date: String,
}

/// 机构评级 / 目标价（`GET .../analyst-data` 的响应主体）。
///
/// `rows` 必须是 `RPT_USF10_INFO_ORGRATING` 按 `PUBLISH_DATE` 倒序的页：
/// - `grades` 只输出**评级变化**（同一机构相邻两次评级比较）：把"维持买入"
///   也标成箭头会让图上出现假的上调 / 下调；
/// - `priceTargets` 只用最近 365 天内的目标价（更老的目标价只说明"当年"的
///   看法），并带上这些目标价里最新的日期，让调用方知道它有多旧；
/// - 评级名有中文（买入 / 增持 / 中性…）、英文（BUY / HOLD…）与复合写法
///   （`买入(Buy)`），先归一化再比较等级。
#[must_use]
pub(crate) fn analyst(rows: &[Value], now: DateTime<Utc>) -> Value {
    let cutoff = now - chrono::Duration::days(365);
    let mut targets: Vec<(String, f64)> = Vec::new();
    let mut newer: std::collections::HashMap<String, Rated> = std::collections::HashMap::new();
    let mut grades = Vec::new();
    for row in rows {
        let Some(org) = row.get("ORG_NAME").and_then(Value::as_str) else {
            continue;
        };
        let Some(rating) = row.get("RATING_NAME").and_then(Value::as_str) else {
            continue;
        };
        let Some(date) = publish_date(row) else {
            continue;
        };
        if let Some(target) = target_price(row) {
            let published = DateTime::parse_from_rfc3339(&format!("{date}T00:00:00Z"))
                .ok()
                .map(|time| time.with_timezone(&Utc));
            if published.is_some_and(|time| time >= cutoff) {
                targets.push((date.to_owned(), target));
            }
        }
        let Some(rank) = rating_rank(rating) else {
            continue;
        };
        if let Some(previous) = newer.get(org) {
            let action = match previous.rank.cmp(&rank) {
                std::cmp::Ordering::Greater => Some("upgrade"),
                std::cmp::Ordering::Less => Some("downgrade"),
                std::cmp::Ordering::Equal => None,
            };
            if let Some(action) = action {
                grades.push(json!({
                    // 事件发生在"较新"的那次评级上（这一行是更老的一次）。
                    "date": previous.date,
                    "action": action,
                    "firm": org,
                    "rating": previous.name,
                    "previousRating": rating,
                    "previousDate": date,
                }));
            }
        }
        newer.insert(
            org.to_owned(),
            Rated {
                rank,
                name: rating.to_owned(),
                date: date.to_owned(),
            },
        );
    }
    grades.sort_by(|left, right| {
        left.get("date")
            .and_then(Value::as_str)
            .cmp(&right.get("date").and_then(Value::as_str))
    });
    let count = grades.len();
    let price_targets = if targets.is_empty() {
        Value::Null
    } else {
        let high = targets
            .iter()
            .map(|(_, value)| *value)
            .fold(f64::MIN, f64::max);
        let low = targets
            .iter()
            .map(|(_, value)| *value)
            .fold(f64::MAX, f64::min);
        let sum: f64 = targets.iter().map(|(_, value)| *value).sum();
        let count = u32::try_from(targets.len()).unwrap_or(u32::MAX);
        let consensus = sum / f64::from(count);
        let newest = targets
            .iter()
            .map(|(date, _)| date.as_str())
            .max()
            .unwrap_or_default();
        json!({
            "targetHigh": round2(high),
            "targetLow": round2(low),
            "targetConsensus": round2(consensus),
            "asOf": newest,
            "sampleSize": targets.len(),
        })
    };
    json!({
        "priceTargets": price_targets,
        "grades": grades,
        "count": count,
    })
}

/// 评级文字 → 等级（5 最强，1 最弱）。认不出返回 `None`，不猜。
fn rating_rank(raw: &str) -> Option<i32> {
    let text = raw.trim().to_lowercase();
    if text.is_empty() || text == "none" {
        return None;
    }
    let strong_buy = ["强烈买入", "强烈推荐", "strong buy", "conviction buy"];
    let buy = [
        "买入",
        "buy",
        "推荐",
        "outperform",
        "overweight",
        "accumulate",
        "增持",
    ];
    let hold = [
        "中性",
        "持有",
        "hold",
        "neutral",
        "equal-weight",
        "equal weight",
        "market perform",
    ];
    let sell = [
        "减持",
        "卖出",
        "sell",
        "underperform",
        "underweight",
        "reduce",
        "弱于大市",
    ];
    if strong_buy.iter().any(|word| text.contains(word)) {
        return Some(5);
    }
    if hold.iter().any(|word| text.contains(word)) {
        return Some(3);
    }
    if sell.iter().any(|word| text.contains(word)) {
        return Some(1);
    }
    if buy.iter().any(|word| text.contains(word)) {
        return Some(4);
    }
    None
}

fn target_price(row: &Value) -> Option<f64> {
    match row.get("TARGET_PRICE") {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::String(raw)) => raw.trim().parse::<f64>().ok(),
        _ => None,
    }
    .filter(|value| *value > 0.0)
}

fn report_date(row: &Value) -> Option<&str> {
    row.get("REPORT_DATE")
        .and_then(Value::as_str)
        .and_then(|raw| raw.get(0..10))
}

fn publish_date(row: &Value) -> Option<&str> {
    row.get("PUBLISH_DATE")
        .and_then(Value::as_str)
        .and_then(|raw| raw.get(0..10))
}

/// 百分数 → 小数（`59.69` → `0.5969`）。
fn fraction(row: &Value, key: &str) -> Option<f64> {
    number_field(row, key).map(|value| value / 100.0)
}

fn change_percent(latest: f64, base: f64) -> Option<f64> {
    if base <= 0.0 {
        return None;
    }
    Some(round2((latest / base - 1.0) * 100.0))
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn indicators() -> Vec<Value> {
        vec![
            json!({
                "REPORT_DATE": "2026-09-30 00:00:00",
                "REPORT_TYPE": "2026/Q3",
                "DATE_TYPE_CODE": "006",
                "OPERATE_INCOME": 127_577_000_000i64,
                "PARENT_HOLDER_NETPROFIT": 26_468_000_000i64,
                "GROSS_PROFIT": 76_158_000_000i64,
                "DILUTED_EPS": 2.12,
                "GROSS_PROFIT_RATIO": 59.6957,
                "NET_PROFIT_RATIO": 20.7467,
            }),
            // 同一报告期的累计季报：必须被丢掉。
            json!({
                "REPORT_DATE": "2026-09-30 00:00:00",
                "REPORT_TYPE": "2026/Q9",
                "DATE_TYPE_CODE": "004",
                "OPERATE_INCOME": 357_269_000_000i64,
            }),
            json!({
                "REPORT_DATE": "2026-06-30 00:00:00",
                "REPORT_TYPE": "2026/Q2",
                "DATE_TYPE_CODE": "008",
                "OPERATE_INCOME": 119_796_000_000i64,
                "PARENT_HOLDER_NETPROFIT": 112_193_000_000i64,
            }),
        ]
    }

    #[test]
    fn quarterly_fundamentals_keep_single_quarters_only() {
        let rows = quarterly_fundamentals(&indicators());
        assert_eq!(rows.len(), 2, "累计季报不能混进单季");
        assert_eq!(rows[0]["period"], "2026/Q2", "由旧到新");
        assert_eq!(rows[1]["period"], "2026/Q3");
        assert_eq!(
            rows[1]["revenue"].as_f64().map(|value| value as i64),
            Some(127_577_000_000)
        );
        let gross = rows[1]["grossMargin"].as_f64().expect("毛利率是数字");
        assert!((gross - 0.5969).abs() < 1e-4, "{gross}");
        let net = rows[1]["netMargin"].as_f64().expect("净利率是数字");
        assert!((net - 0.2075).abs() < 1e-4, "{net}");
        assert!(rows[1]["operatingIncome"].is_null());
        assert!(rows[1]["ebitda"].is_null());
    }

    #[test]
    fn cash_flow_sums_outflows_into_free_cash_flow() {
        let rows = vec![
            json!({"REPORT_DATE": "2026-09-30 00:00:00", "REPORT": "2026/Q3", "STD_ITEM_CODE": "003999", "AMOUNT": 42_290_000_000i64}),
            json!({"REPORT_DATE": "2026-09-30 00:00:00", "REPORT": "2026/Q3", "STD_ITEM_CODE": "005002", "AMOUNT": -51_355_000_000i64}),
            json!({"REPORT_DATE": "2026-06-30 00:00:00", "REPORT": "2026/Q2", "STD_ITEM_CODE": "003999", "AMOUNT": 39_069_000_000i64}),
        ];
        let rows = cash_flow(&rows);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[1]["operatingCashFlow"]
                .as_f64()
                .map(|value| value as i64),
            Some(42_290_000_000)
        );
        assert_eq!(
            rows[1]["capitalExpenditure"]
                .as_f64()
                .map(|value| value as i64),
            Some(-51_355_000_000)
        );
        assert_eq!(
            rows[1]["freeCashFlow"].as_f64().map(|value| value as i64),
            Some(-9_065_000_000)
        );
        assert_eq!(rows[0]["freeCashFlow"], Value::Null, "缺资本开支就不算 FCF");
    }

    #[test]
    fn performance_uses_only_periods_with_enough_history() {
        let mut rows = Vec::new();
        for index in 0..400i32 {
            let day = chrono::NaiveDate::from_ymd_opt(2025, 1, 1).expect("日期")
                + chrono::Duration::days(i64::from(index));
            rows.push(json!({
                "time_iso": format!("{}T00:00:00.000-05:00", day.format("%Y-%m-%d")),
                "close": 100.0 + f64::from(index),
            }));
        }
        let data = performance(&rows);
        assert!(data["1D"].is_number());
        assert!(data["5D"].is_number());
        assert!(data["1M"].is_number());
        assert!(data["3M"].is_number());
        assert!(data["6M"].is_number());
        assert!(data["1Y"].is_number());
        assert!(data["YTD"].is_number(), "样本跨年，YTD 必须有值");
        // 只有 2 根 K 线：长周期全部省略，不拿短窗口冒充。
        let short = performance(&rows[..2]);
        assert!(short["1D"].is_number());
        assert!(short.get("1M").is_none());
    }

    #[test]
    fn analyst_reports_changes_but_not_reiterations() {
        let now = DateTime::parse_from_rfc3339("2026-11-28T00:00:00Z")
            .expect("固定 now")
            .with_timezone(&Utc);
        let rows = vec![
            json!({"ORG_NAME": "甲", "RATING_NAME": "中性", "TARGET_PRICE": "422", "PUBLISH_DATE": "2026-11-12 00:00:00"}),
            json!({"ORG_NAME": "乙", "RATING_NAME": "增持", "TARGET_PRICE": null, "PUBLISH_DATE": "2026-10-30 00:00:00"}),
            json!({"ORG_NAME": "甲", "RATING_NAME": "买入", "TARGET_PRICE": 375, "PUBLISH_DATE": "2026-05-09 00:00:00"}),
            // 更老的目标价（超出 365 天）不能被算进一致预期。
            json!({"ORG_NAME": "甲", "RATING_NAME": "卖出", "TARGET_PRICE": 100, "PUBLISH_DATE": "2024-01-02 00:00:00"}),
        ];
        let data = analyst(&rows, now);
        let grades = data["grades"].as_array().expect("grades");
        assert_eq!(grades.len(), 2, "维持评级不产生箭头：{data}");
        assert!(grades.iter().any(|grade| grade["action"] == "upgrade"));
        assert!(grades.iter().any(|grade| grade["action"] == "downgrade"));
        let targets = &data["priceTargets"];
        assert_eq!(targets["targetHigh"], 422.0);
        assert_eq!(targets["targetLow"], 375.0);
        assert_eq!(targets["targetConsensus"], 398.5);
        assert_eq!(targets["asOf"], "2026-11-12");
        assert_eq!(targets["sampleSize"], 2);
    }

    #[test]
    fn analyst_without_recent_targets_says_so_instead_of_zero() {
        let now = DateTime::parse_from_rfc3339("2026-11-28T00:00:00Z")
            .expect("固定 now")
            .with_timezone(&Utc);
        let rows = vec![json!({
            "ORG_NAME": "甲",
            "RATING_NAME": "BUY",
            "TARGET_PRICE": null,
            "PUBLISH_DATE": "2018-10-15 00:00:00"
        })];
        let data = analyst(&rows, now);
        assert!(data["priceTargets"].is_null(), "没有近期目标价就不能编一个");
        assert_eq!(data["count"], 0);
    }

    #[test]
    fn ratings_are_normalized_across_chinese_and_english_spellings() {
        assert_eq!(rating_rank("买入"), Some(4));
        assert_eq!(rating_rank("买入(Buy)"), Some(4));
        assert_eq!(rating_rank("BUY"), Some(4));
        assert_eq!(rating_rank("增持"), Some(4));
        assert_eq!(rating_rank("Accumulate(增持)"), Some(4));
        assert_eq!(rating_rank("Hold"), Some(3));
        assert_eq!(rating_rank("中性"), Some(3));
        assert_eq!(rating_rank("卖出"), Some(1));
        assert_eq!(rating_rank("None"), None);
        assert_eq!(rating_rank(""), None);
    }

    #[test]
    fn us_secucode_maps_each_venue_suffix() {
        let secid = |market, code: &str| SecId {
            market,
            code: code.to_owned(),
        };
        assert_eq!(
            us_secucode(&secid(105, "GOOGL")).as_deref(),
            Some("GOOGL.O")
        );
        assert_eq!(us_secucode(&secid(106, "JPM")).as_deref(), Some("JPM.N"));
        assert_eq!(us_secucode(&secid(107, "XYZ")).as_deref(), Some("XYZ.A"));
        assert_eq!(us_secucode(&secid(1, "600519")), None, "A 股没有美股 F10");
        assert_eq!(us_secucode(&secid(116, "00700")), None, "港股没有美股 F10");
    }

    #[test]
    fn datacenter_empty_is_not_an_error() {
        let empty = json!({"success": false, "code": 9201, "message": "返回数据为空"});
        assert_eq!(datacenter_rows(&empty).expect("空结果不是错误").len(), 0);
        let broken = json!({"success": false, "code": 9501, "message": "报表配置不存在"});
        assert!(matches!(
            datacenter_rows(&broken),
            Err(MarketError::Invalid { .. })
        ));
        let ok = json!({"success": true, "result": {"data": [{"a": 1}]}});
        assert_eq!(datacenter_rows(&ok).expect("正常").len(), 1);
    }
}
