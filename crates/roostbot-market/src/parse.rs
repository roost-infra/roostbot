//! 东方财富 JSON → 本服务响应形状的解析与单位换算。
//!
//! 关键事实（全部来自录制的真实响应，见 `tests/fixtures/`）：
//!
//! - 快照 `f43` 等价格是**放大后的整数**，除数由 `f59`（也就是接口里的
//!   `decimal`）决定：`10^decimal`。AAPL `decimal=3`：`358700 / 1000 = 358.7`；
//!   沪深 300 `decimal=2`：`406306 / 100 = 4063.06`。
//! - 五档：`f11`-`f20` 是**买五 → 买一**、`f31`-`f40` 是**卖五 → 卖一**，
//!   每档「价格,量」成对（`f11` 价格 / `f12` 量）。这些字段只有在快照请求里
//!   带上组选择子 `f531` 时才会返回（2026-11 实测；只请求 `f11`-`f40` 会得到
//!   空的 `data: {}`）。价格同样 ÷ `10^f59`，量对 A 股是**手**、对港股是**股**。
//!   美股 / 指数 / 停牌标的这些字段是 `0`（`fltt=2` 时是 `"-"`），代表**没有盘口**，
//!   不是"零价零量"的报价。
//! - 涨跌额 `f169` 用同一个除数；涨跌幅 `f170` 固定 ×100（`88` = `0.88%`）。
//! - K 线 `klines` 每行是 `日期,开,收,高,低,量`——注意是**开、收、高、低**的顺序，
//!   不是 OHLC。价格已经是最终值，**不再除 decimal**。
//! - 分时 `trends` 每行是 `时间,开,收,高,低,量`，时间一律**北京时间**
//!   （美股也一样：`22:30` = 美东 09:30），要按 `Asia/Shanghai` 解析再转 epoch。
//! - `f86` 是行情时间（epoch 秒）；`f107` 是市场号，用来决定时区与币种。

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, SecondsFormat, TimeZone, Utc};
use chrono_tz::Tz;
use serde_json::{Value, json};

use crate::InstrumentKind;
use crate::secid::{SecId, normalize_symbol};

/// 美股时区。
pub(crate) const US_TZ: Tz = chrono_tz::America::New_York;
/// A 股时区。
pub(crate) const CN_TZ: Tz = chrono_tz::Asia::Shanghai;
/// 港股时区。
pub(crate) const HK_TZ: Tz = chrono_tz::Asia::Hong_Kong;

/// 东方财富行情时间的来源时区：分时 `trends` 的时间戳永远是北京时间。
const TRENDS_TZ: Tz = CN_TZ;

/// 市场号 → 交易所时区。
#[must_use]
pub(crate) fn tz_for_market(market: u32) -> Tz {
    match market {
        0 | 1 => CN_TZ,
        116 => HK_TZ,
        _ => US_TZ,
    }
}

/// 市场号 → 币种。
#[must_use]
pub(crate) fn currency_for_market(market: u32) -> &'static str {
    match market {
        0 | 1 => "CNY",
        116 => "HKD",
        _ => "USD",
    }
}

/// 成交量的单位：A 股（0 / 1）报"手"，其它市场（美股 / 港股）报"股"。
#[must_use]
pub(crate) fn volume_unit_for_market(market: u32) -> &'static str {
    match market {
        0 | 1 => "lot",
        _ => "share",
    }
}

/// 读一个可能是整数 / 浮点的字段。
pub(crate) fn int_field(data: &Value, key: &str) -> Option<i64> {
    data.get(key).and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_f64().map(|number| number as i64))
    })
}

/// 读一个数值字段。
pub(crate) fn number_field(data: &Value, key: &str) -> Option<f64> {
    data.get(key).and_then(Value::as_f64)
}

/// 把"上游用 0 表示不适用"的数值折叠成 `None`（JSON `null`），不把 0 当事实。
pub(crate) fn nonzero(value: Option<f64>) -> Option<f64> {
    value.filter(|number| *number != 0.0)
}

/// 除以 `10^digits`（`decimal` 字段就是 `digits`）。
pub(crate) fn scaled(data: &Value, key: &str, digits: u32) -> Option<f64> {
    number_field(data, key).map(|value| divide(value, digits))
}

fn divide(value: f64, digits: u32) -> f64 {
    let factor = 10f64.powi(i32::try_from(digits.min(6)).unwrap_or(6));
    round_to(value / factor, digits.min(6))
}

pub(crate) fn round_to(value: f64, digits: u32) -> f64 {
    let factor = 10f64.powi(i32::try_from(digits).unwrap_or(0));
    (value * factor).round() / factor
}

/// RFC 3339，带交易所时区偏移（`2026-11-27T09:30:00.000-05:00`）。
#[must_use]
pub(crate) fn rfc3339_in(time: DateTime<Utc>, tz: Tz) -> String {
    time.with_timezone(&tz)
        .to_rfc3339_opts(SecondsFormat::Millis, tz == chrono_tz::UTC)
}

/// RFC 3339，UTC、毫秒、`Z`。
#[must_use]
pub(crate) fn rfc3339_utc(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// `YYYY-MM-DD` + 交易所时区的零点 → epoch ms。
fn venue_midnight_ms(date: &str, tz: Tz) -> Option<i64> {
    let date = NaiveDate::parse_from_str(date.trim(), "%Y-%m-%d").ok()?;
    let naive = date.and_hms_opt(0, 0, 0)?;
    tz.from_local_datetime(&naive)
        .earliest()
        .map(|time| time.timestamp_millis())
}

/// K 线第一列 → epoch ms：日线用交易所零点，分钟线按北京时间解析。
fn kline_time_ms(raw: &str, venue_tz: Tz) -> Option<i64> {
    if raw.contains(':') {
        let naive = NaiveDateTime::parse_from_str(raw.trim(), "%Y-%m-%d %H:%M").ok()?;
        return TRENDS_TZ
            .from_local_datetime(&naive)
            .earliest()
            .map(|time| time.with_timezone(&Utc).timestamp_millis());
    }
    venue_midnight_ms(raw, venue_tz)
}

/// 五档的档位字段：`(价格字段, 量字段)`，从**最近一档**往外排。
///
/// 买盘 `f19/f20` 是买一，往外到 `f11/f12` 买五；卖盘 `f39/f40` 是卖一，
/// 往外到 `f31/f32` 卖五（2026-11 本机 curl 实测，见 `tests/fixtures/` 的
/// `snapshot_600519_depth.json`）。量对 A 股是手，对港股是股。
const BID_LEVELS: [(&str, &str); 5] = [
    ("f19", "f20"),
    ("f17", "f18"),
    ("f15", "f16"),
    ("f13", "f14"),
    ("f11", "f12"),
];
const ASK_LEVELS: [(&str, &str); 5] = [
    ("f39", "f40"),
    ("f37", "f38"),
    ("f35", "f36"),
    ("f33", "f34"),
    ("f31", "f32"),
];

/// 一侧的五档。整侧没有报价（美股 / 指数 / 涨跌停的单边）时返回 `None`。
///
/// 单档缺失（例如涨停时卖档全为 0）保留占位 `{price: null, volume: null}`，
/// 这样数组始终是 5 档，前端按下标对齐不会错位。
fn depth_side(data: &Value, digits: u32, levels: [(&str, &str); 5]) -> Option<Vec<Value>> {
    let mut rows = Vec::with_capacity(levels.len());
    let mut has_any = false;
    for (price_field, volume_field) in levels {
        // 上游用 0 表示"这一档没有挂单"，0 元不是价格。
        let price = scaled(data, price_field, digits).filter(|price| *price > 0.0);
        let volume = int_field(data, volume_field).filter(|volume| *volume > 0);
        has_any |= price.is_some();
        rows.push(json!({
            "price": price,
            "volume": if price.is_some() { volume } else { None },
        }));
    }
    has_any.then_some(rows)
}

/// 盘口五档：`(买盘, 卖盘)`，两侧各自整侧缺失时为 `None`。
///
/// 只有个股有盘口：美股 / 指数返回 `(None, None)`，此时调用方整块省略
/// `bids` / `asks`（不填 0、不填空数组——空数组会被读成"五档都是空的"）。
#[must_use]
pub(crate) fn order_book(data: &Value, digits: u32) -> (Option<Vec<Value>>, Option<Vec<Value>>) {
    (
        depth_side(data, digits, BID_LEVELS),
        depth_side(data, digits, ASK_LEVELS),
    )
}

/// 一个快照行。`kind` 决定 `asset_class`，`requested` 原样回显给前端做键。
#[must_use]
pub(crate) fn snapshot_row(
    kind: InstrumentKind,
    requested: &str,
    secid: &SecId,
    data: &Value,
) -> Value {
    let digits = int_field(data, "f59").unwrap_or(2).clamp(0, 6);
    let digits = u32::try_from(digits).unwrap_or(2);
    let market = int_field(data, "f107").map_or(secid.market, |value| {
        u32::try_from(value).unwrap_or(secid.market)
    });
    let tz = tz_for_market(market);
    let as_of_ms = int_field(data, "f86").map(|seconds| seconds.saturating_mul(1000));
    let code = data
        .get("f57")
        .and_then(Value::as_str)
        .unwrap_or(&secid.code);
    let symbol = {
        let requested = normalize_symbol(requested);
        if requested.is_empty() {
            code.to_owned()
        } else {
            requested
        }
    };
    let name = data.get("f58").and_then(Value::as_str);
    let mut row = json!({
        "symbol": symbol,
        "requested": [requested],
        "name": name,
        "name_local": name,
        "name_en": Value::Null,
        "currency": currency_for_market(market),
        "asset_class": kind.asset_class(),
        "price": scaled(data, "f43", digits),
        "change": scaled(data, "f169", digits),
        "change_percent": scaled(data, "f170", 2),
        "previous_close": scaled(data, "f60", digits),
        "open": scaled(data, "f46", digits),
        "high": scaled(data, "f44", digits),
        "low": scaled(data, "f45", digits),
        "volume": int_field(data, "f47"),
        "amount": nonzero(number_field(data, "f48")),
        "market_cap": nonzero(number_field(data, "f116")),
        // 东方财富对指数 / 不适用标的给 0；0 不是"市盈率 0 倍"，对外必须是 null。
        "pe_ratio": nonzero(scaled(data, "f162", 2)),
        "pb_ratio": nonzero(scaled(data, "f167", 2)),
        "source": "eastmoney",
        "as_of": as_of_ms,
        "as_of_iso": as_of_ms
            .and_then(DateTime::<Utc>::from_timestamp_millis)
            .map(|time| rfc3339_in(time, tz)),
        "eastmoney_code": code,
    });
    let (bids, asks) = order_book(data, digits);
    if let Some(map) = row.as_object_mut() {
        if let Some(bids) = bids {
            map.insert("bids".to_owned(), json!(bids));
        }
        if let Some(asks) = asks {
            map.insert("asks".to_owned(), json!(asks));
        }
    }
    row
}

/// 逐笔成交一行：`时间,价格,成交量,笔数,方向`。
///
/// 时间列只有 `HH:MM:SS`（**没有日期**）且**永远是北京时间**（与 `trends` 一致：
/// 美股 `22:30` = 美东 `09:30`）。日期由调用方用快照的 `f86`（行情时间）当锚点
/// 反推：在"锚点当天 ±1 天"里取**不晚于锚点**的那一个，这样周末（锚点是上一个
/// 交易日）与美股跨零点（北京 22:30 → 次日 05:00）都能落到正确的交易日。
///
/// 方向列：`1` = 卖盘、`2` = 买盘、`4` = 中性（集合竞价）；其它值不给 `side`。
/// 价格是已经按 `decimal` 格式化过的浮点（`fltt=2`），**不再除 `10^f59`**；
/// 量对 A 股是手、对美股 / 港股是股（上游原值）。
#[must_use]
pub(crate) fn parse_detail_line(line: &str, anchor: DateTime<Utc>, venue_tz: Tz) -> Option<Value> {
    let mut parts = line.split(',');
    let raw_time = parts.next()?.trim();
    let price = parts.next()?.trim().parse::<f64>().ok()?;
    let volume = parts
        .next()
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .unwrap_or(0);
    let _trades = parts.next();
    let side = match parts.next().map(str::trim) {
        Some("1") => Some("sell"),
        Some("2") => Some("buy"),
        Some("4") => Some("neutral"),
        _ => None,
    };
    let wall_time = NaiveTime::parse_from_str(raw_time, "%H:%M:%S").ok()?;
    let anchor_day = anchor.with_timezone(&CN_TZ).date_naive();
    let mut best: Option<DateTime<Utc>> = None;
    for offset in [-1_i64, 0, 1] {
        let date = anchor_day.checked_add_signed(chrono::Duration::days(offset))?;
        let naive = date.and_time(wall_time);
        let Some(local) = CN_TZ.from_local_datetime(&naive).earliest() else {
            continue;
        };
        let instant = local.with_timezone(&Utc);
        // 允许 2 分钟误差：`f86` 是最近报价时间，可能略早于最后一笔明细。
        if instant <= anchor + chrono::Duration::minutes(2)
            && best.is_none_or(|best| instant > best)
        {
            best = Some(instant);
        }
    }
    let time = best?;
    Some(json!({
        "time": time.timestamp_millis(),
        "time_iso": rfc3339_in(time, venue_tz),
        "price": price,
        "volume": volume,
        "side": side,
    }))
}

/// 资金流一行（`fflow/daykline/get` 的 `klines`）：
/// `日期,主力净额,小单净额,中单净额,大单净额,超大单净额,主力净占比,...`。
///
/// 净额单位是**元**（美股 / 港股没有核实口径，见 [`crate::eastmoney`] 的
/// `fund_flow`），占比是百分数（`-1.70` = 净流出 1.70%）。
///
/// 六个值全 0 时返回 `None`：全 0 是"没有资金流数据"（美股指数等），不是
/// "净流入 0 元"——对外必须整块省略，不能填 0。
#[must_use]
pub(crate) fn fund_flow_row(line: &str) -> Option<Value> {
    let mut parts = line.split(',');
    let _date = parts.next()?;
    let main_net = parts.next()?.trim().parse::<f64>().ok()?;
    let small = parts.next()?.trim().parse::<f64>().ok()?;
    let medium = parts.next()?.trim().parse::<f64>().ok()?;
    let large = parts.next()?.trim().parse::<f64>().ok()?;
    let super_large = parts.next()?.trim().parse::<f64>().ok()?;
    let main_net_percent = parts.next()?.trim().parse::<f64>().ok()?;
    if [
        main_net,
        small,
        medium,
        large,
        super_large,
        main_net_percent,
    ]
    .iter()
    .all(|value| *value == 0.0)
    {
        return None;
    }
    Some(json!({
        "main_net": main_net,
        "super_large": super_large,
        "large": large,
        "medium": medium,
        "small": small,
        "main_net_percent": main_net_percent,
    }))
}

/// K 线一行：`时间,开,收,高,低,量`（`Open` 在前、`Close` 在后）。
///
/// 日线的时间是 `YYYY-MM-DD`；分钟线的第一列是 `YYYY-MM-DD HH:MM`，且和
/// `trends2` 一样是**北京时间**（实测 `klt=5` 的美股行是 `2026-11-28 01:50`
/// = 美东 12:50）。
///
/// 第 7 列 `f57` 是成交额（元，2026-11 实测）：只有请求了它才有，缺失时
/// **省略该键**而不是补 0——`amount: 0` 会被读成"没有成交"。
#[must_use]
pub(crate) fn parse_kline_line(line: &str, tz: Tz) -> Option<Value> {
    let mut parts = line.split(',');
    let raw_time = parts.next()?.trim().to_owned();
    let open = parts.next()?.trim().parse::<f64>().ok()?;
    let close = parts.next()?.trim().parse::<f64>().ok()?;
    let high = parts.next()?.trim().parse::<f64>().ok()?;
    let low = parts.next()?.trim().parse::<f64>().ok()?;
    let volume = parts
        .next()
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .unwrap_or(0.0) as i64;
    let amount = parts.next().and_then(|raw| raw.trim().parse::<f64>().ok());
    let time = kline_time_ms(&raw_time, tz)?;
    let mut row = json!({
        "time": time,
        "open": open,
        "high": high,
        "low": low,
        "close": close,
        "volume": volume,
        "time_iso": DateTime::<Utc>::from_timestamp_millis(time)
            .map(|time| rfc3339_in(time, tz)),
    });
    if let (Some(amount), Some(map)) = (amount, row.as_object_mut()) {
        map.insert("amount".to_owned(), json!(amount));
    }
    Some(row)
}

/// 分时一行：`时间,开,收,高,低,量`，时间按**北京时间**解析。
#[must_use]
pub(crate) fn parse_trend_line(line: &str, venue_tz: Tz) -> Option<Value> {
    let mut parts = line.split(',');
    let time_raw = parts.next()?.trim();
    let open = parts.next()?.trim().parse::<f64>().ok()?;
    let close = parts.next()?.trim().parse::<f64>().ok()?;
    let high = parts.next()?.trim().parse::<f64>().ok()?;
    let low = parts.next()?.trim().parse::<f64>().ok()?;
    let volume = parts
        .next()
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .unwrap_or(0.0) as i64;
    let naive = NaiveDateTime::parse_from_str(time_raw, "%Y-%m-%d %H:%M").ok()?;
    let utc = TRENDS_TZ
        .from_local_datetime(&naive)
        .earliest()?
        .with_timezone(&Utc);
    Some(json!({
        "time": utc.timestamp_millis(),
        "open": open,
        "high": high,
        "low": low,
        "close": close,
        "volume": volume,
        "time_iso": rfc3339_in(utc, venue_tz),
    }))
}

/// 把 1 分钟行按"每个交易日从开盘起 N 根"聚合（5m / 15m / 30m / 1h / 4h）。
///
/// 不用 epoch 对齐：美股 09:30 开盘，按整点切会把第一根切掉半小时。按交易日
/// 内计数切，第一根从开盘开始，和图表预期一致。
#[must_use]
pub(crate) fn aggregate_trends(rows: &[Value], minutes: u32) -> Vec<Value> {
    if minutes <= 1 {
        return rows.to_vec();
    }
    let mut out: Vec<Value> =
        Vec::with_capacity(rows.len().div_ceil(usize::try_from(minutes).unwrap_or(1)));
    let mut bucket: Option<(String, u32, Value)> = None;
    for row in rows {
        let date = row
            .get("time_iso")
            .and_then(Value::as_str)
            .and_then(|raw| raw.get(0..10))
            .unwrap_or_default()
            .to_owned();
        let start_new = bucket
            .as_ref()
            .is_none_or(|(bucket_date, count, _)| bucket_date != &date || *count >= minutes);
        if start_new {
            if let Some((_, _, aggregated)) = bucket.take() {
                out.push(aggregated);
            }
            bucket = Some((date, 1, row.clone()));
            continue;
        }
        if let Some((_, count, aggregated)) = bucket.as_mut() {
            *count += 1;
            // 收盘 / 最高 / 最低 / 量都往后并；开盘保持第一根。
            aggregated["close"] = row["close"].clone();
            merge_extreme(aggregated, "high", row, true);
            merge_extreme(aggregated, "low", row, false);
            let volume = row.get("volume").and_then(Value::as_i64).unwrap_or(0);
            let total = aggregated
                .get("volume")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .saturating_add(volume);
            aggregated["volume"] = json!(total);
        }
    }
    if let Some((_, _, aggregated)) = bucket {
        out.push(aggregated);
    }
    out
}

fn merge_extreme(aggregated: &mut Value, key: &str, row: &Value, take_max: bool) {
    let Some(candidate) = row.get(key).and_then(Value::as_f64) else {
        return;
    };
    let current = aggregated.get(key).and_then(Value::as_f64);
    let replace = current.is_none_or(|current| {
        if take_max {
            candidate > current
        } else {
            candidate < current
        }
    });
    if replace {
        aggregated[key] = json!(candidate);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn aapl_snapshot() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/snapshot_aapl.json"))
            .expect("fixture 必须是 JSON")
    }

    #[test]
    fn price_uses_the_decimal_field() {
        let payload = aapl_snapshot();
        let data = &payload["data"];
        assert_eq!(int_field(data, "f59"), Some(3));
        assert_eq!(scaled(data, "f43", 3), Some(358.7));
        assert_eq!(scaled(data, "f169", 3), Some(3.12));
        assert_eq!(scaled(data, "f170", 2), Some(0.88));
    }

    #[test]
    fn kline_rows_are_open_close_high_low() {
        let row = parse_kline_line("2026-11-20,352.865,342.560,354.340,340.560,80692545", US_TZ)
            .expect("行可解析");
        assert_eq!(row["open"], 352.865);
        assert_eq!(row["close"], 342.56);
        assert_eq!(row["high"], 354.34);
        assert_eq!(row["low"], 340.56);
        assert_eq!(row["volume"], 80_692_545_i64);
        assert!(row["time"].as_i64().unwrap_or(0) > 0);
        assert!(
            row["time_iso"].as_str().unwrap_or("").contains("-05:00")
                || row["time_iso"].as_str().unwrap_or("").contains("-04:00")
        );
    }

    #[test]
    fn trend_rows_are_beijing_time() {
        let row = parse_trend_line(
            "2026-11-27 22:30,358.440,358.800,358.840,358.360,736424",
            US_TZ,
        )
        .expect("行可解析");
        // 北京 22:30 == 美东 09:30（11 月，EST = UTC-5，北京 = UTC+8）。
        let iso = row["time_iso"].as_str().expect("带时区时间");
        assert!(iso.contains("T09:30:00.000-05:00"), "{iso}");
    }

    #[test]
    fn aggregation_keeps_open_and_sums_volume() {
        let rows: Vec<Value> = [
            "2026-11-27 09:30,1.0,1.1,1.2,0.9,10",
            "2026-11-27 09:31,1.1,1.3,1.4,1.0,20",
            "2026-11-27 09:32,1.3,1.2,1.5,1.1,30",
        ]
        .iter()
        .filter_map(|line| parse_trend_line(line, CN_TZ))
        .collect();
        let aggregated = aggregate_trends(&rows, 2);
        assert_eq!(aggregated.len(), 2);
        assert_eq!(aggregated[0]["open"], 1.0);
        assert_eq!(aggregated[0]["close"], 1.3);
        assert_eq!(aggregated[0]["high"], 1.4);
        assert_eq!(aggregated[0]["low"], 0.9);
        assert_eq!(aggregated[0]["volume"], 30);
    }

    // ------------------------------------------------------------ 五档

    fn snapshot_fixture(name: &str) -> Value {
        serde_json::from_str(match name {
            "snapshot_600519_depth.json" => {
                include_str!("../tests/fixtures/snapshot_600519_depth.json")
            }
            "snapshot_aapl_depth.json" => {
                include_str!("../tests/fixtures/snapshot_aapl_depth.json")
            }
            "snapshot_limit_up_depth.json" => {
                include_str!("../tests/fixtures/snapshot_limit_up_depth.json")
            }
            other => panic!("未知 fixture：{other}"),
        })
        .expect("fixture 必须是 JSON")
    }

    fn row_of(name: &str, kind: InstrumentKind) -> Value {
        let payload = snapshot_fixture(name);
        let data = &payload["data"];
        let secid = SecId {
            market: u32::try_from(int_field(data, "f107").unwrap_or(1)).unwrap_or(1),
            code: data["f57"].as_str().unwrap_or_default().to_owned(),
        };
        snapshot_row(kind, data["f57"].as_str().unwrap_or_default(), &secid, data)
    }

    /// A 股五档：买一 → 买五、卖一 → 卖五，价格按 `f59` 换算，量按手原样。
    #[test]
    fn a_share_order_book_is_scaled_and_nearest_first() {
        let row = row_of("snapshot_600519_depth.json", InstrumentKind::Stock);
        let bids = row["bids"].as_array().expect("A 股必须有买盘");
        let asks = row["asks"].as_array().expect("A 股必须有卖盘");
        assert_eq!(bids.len(), 5);
        assert_eq!(asks.len(), 5);
        // 买一 1472.32 / 1 手，买五 1472.25 / 7 手。
        assert_eq!(bids[0]["price"], 1472.32);
        assert_eq!(bids[0]["volume"], 1);
        assert_eq!(bids[4]["price"], 1472.25);
        assert_eq!(bids[4]["volume"], 7);
        // 卖一 1472.36 / 2 手，卖五 1473.68 / 2 手。
        assert_eq!(asks[0]["price"], 1472.36);
        assert_eq!(asks[0]["volume"], 2);
        assert_eq!(asks[4]["price"], 1473.68);
        // 盘口必须围绕现价：买一 ≤ 现价 < 卖一。
        let price = row["price"].as_f64().expect("现价");
        assert!(bids[0]["price"].as_f64().unwrap_or(0.0) <= price);
        assert!(asks[0]["price"].as_f64().unwrap_or(0.0) >= price);
        // 卖档价严格递增、买档价严格递减。
        for pair in asks.windows(2) {
            assert!(pair[0]["price"].as_f64() < pair[1]["price"].as_f64());
        }
        for pair in bids.windows(2) {
            assert!(pair[0]["price"].as_f64() > pair[1]["price"].as_f64());
        }
    }

    /// 美股没有盘口：字段整块省略，不是空数组、不是 0。
    #[test]
    fn us_snapshot_omits_the_order_book() {
        let row = row_of("snapshot_aapl_depth.json", InstrumentKind::Stock);
        assert!(row.get("bids").is_none(), "{row}");
        assert!(row.get("asks").is_none(), "{row}");
        // 旧字段不受影响。
        assert_eq!(row["price"], 358.54);
    }

    /// 涨停单边：卖档全 0 → 只省略 `asks`，买盘照旧 5 档。
    #[test]
    fn limit_up_keeps_bids_and_omits_asks() {
        let row = row_of("snapshot_limit_up_depth.json", InstrumentKind::Stock);
        assert!(row.get("asks").is_none(), "{row}");
        let bids = row["bids"].as_array().expect("买盘");
        assert_eq!(bids.len(), 5);
        assert_eq!(bids[0]["price"], 6.64);
        assert_eq!(bids[0]["volume"], 49_265);
    }

    /// 单档缺失：保留 5 个槽位，缺的那档是 `{price: null, volume: null}`。
    #[test]
    fn missing_single_level_keeps_the_five_slots() {
        let data = json!({
            "f59": 2,
            "f19": 1000, "f20": 3,
            // 买二 f17 缺失（上游对无挂单的档位给 0）
            "f17": 0, "f18": 0,
            "f15": 998, "f16": 6,
            "f13": 997, "f14": 7,
            "f11": 996, "f12": 8,
            "f39": 1001, "f40": 9,
            "f37": 1002, "f38": 10,
            "f35": 1003, "f36": 11,
            "f33": 1004, "f34": 12,
            "f31": 1005, "f32": 13,
        });
        let (bids, asks) = order_book(&data, 2);
        let bids = bids.expect("有买盘");
        assert_eq!(bids.len(), 5);
        assert_eq!(bids[0], json!({"price": 10.0, "volume": 3}));
        assert_eq!(bids[1], json!({"price": null, "volume": null}));
        assert_eq!(bids[4], json!({"price": 9.96, "volume": 8}));
        assert_eq!(asks.expect("有卖盘").len(), 5);
    }

    /// 上游给 `"-"`（`fltt=2` 时的美股）也按"没有盘口"处理，不能当成 0。
    #[test]
    fn dashed_levels_are_absent_not_zero() {
        let data = json!({
            "f59": 3,
            "f19": "-", "f20": "-",
            "f39": "-", "f40": "-",
        });
        let (bids, asks) = order_book(&data, 3);
        assert!(bids.is_none() && asks.is_none());
    }

    // ------------------------------------------------------------ 逐笔成交

    fn anchor(y: i32, mo: u32, d: u32, h: u32, mi: u32, sec: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, sec)
            .single()
            .expect("合法时间")
    }

    /// A 股：`HH:MM:SS` 落在锚点当天（锚点可以是收盘后的 16:11）。
    #[test]
    fn detail_row_uses_the_anchor_day() {
        let anchor = anchor(2026, 11, 27, 8, 11, 54); // 北京 16:11:54
        let row = parse_detail_line("15:00:00,1472.36,446,219,1", anchor, CN_TZ).expect("行可解析");
        assert_eq!(row["time_iso"], "2026-11-27T15:00:00.000+08:00");
        assert_eq!(row["price"], 1472.36);
        assert_eq!(row["volume"], 446);
        assert_eq!(row["side"], "sell");
        assert_eq!(row["time"], 1_795_762_800_000_i64);
    }

    /// 美股跨零点：北京 22:30（开盘）属于锚点的**前一天**，02:00（收盘）属于锚点当天。
    #[test]
    fn detail_row_handles_the_us_overnight_session() {
        let anchor = anchor(2026, 11, 27, 18, 0, 0); // 北京 11-28 02:00
        let open = parse_detail_line("22:30:00,358.440,60,4,1", anchor, US_TZ).expect("行可解析");
        assert_eq!(open["time_iso"], "2026-11-27T09:30:00.000-05:00");
        let close =
            parse_detail_line("02:00:01,358.540,3568485,12,1", anchor, US_TZ).expect("行可解析");
        assert_eq!(close["time_iso"], "2026-11-27T13:00:01.000-05:00");
        assert_eq!(close["volume"], 3_568_485_i64);
    }

    /// 方向列：1 卖 / 2 买 / 4 中性，其它值不给 side。
    #[test]
    fn detail_row_maps_the_side_column() {
        let anchor = anchor(2026, 11, 27, 8, 0, 0);
        for (line, side) in [
            ("09:30:00,10.0,1,1,1", "sell"),
            ("09:30:01,10.0,1,1,2", "buy"),
            ("09:30:02,10.0,1,0,4", "neutral"),
        ] {
            let row = parse_detail_line(line, anchor, CN_TZ).expect("行可解析");
            assert_eq!(row["side"], side, "{line}");
        }
        let row = parse_detail_line("09:30:03,10.0,1,1,9", anchor, CN_TZ).expect("行可解析");
        assert!(row["side"].is_null(), "{row}");
    }

    // ------------------------------------------------------------ 资金流

    /// A 股资金流：净额单位元、占比是百分数，且 `主力 = 大单 + 超大单` 闭合。
    #[test]
    fn fund_flow_row_maps_the_a_share_columns() {
        let line = "2026-11-27,-99238944.0,-393239.0,99632176.0,-22303072.0,-76935872.0,-1.70,-0.01,1.70,-0.38,-1.32";
        let flow = fund_flow_row(line).expect("有资金流");
        assert_eq!(flow["main_net"], -99_238_944.0);
        assert_eq!(flow["small"], -393_239.0);
        assert_eq!(flow["medium"], 99_632_176.0);
        assert_eq!(flow["large"], -22_303_072.0);
        assert_eq!(flow["super_large"], -76_935_872.0);
        assert_eq!(flow["main_net_percent"], -1.70);
        // 主力 = 大单 + 超大单（上游自己的口径，用来防止列错位）。
        let main = flow["main_net"].as_f64().expect("main_net");
        let sum = flow["large"].as_f64().expect("large") + flow["super_large"].as_f64().unwrap();
        assert!((main - sum).abs() < 1.0, "main={main} sum={sum}");
        // 四类净额（小 / 中 / 大 / 超大）闭合到 0。
        let total = ["small", "medium", "large", "super_large"]
            .iter()
            .map(|key| flow[key].as_f64().unwrap_or(0.0))
            .sum::<f64>();
        assert!(total.abs() < 10.0, "四类净额应闭合：{total}");
    }

    /// 全 0（美股指数 / 没有数据）→ `None`：整块省略，不填 0。
    #[test]
    fn fund_flow_all_zero_is_absent() {
        // 真实响应：`100.SPX` 的日资金流整行是 0（指数没有个股口径的资金流）。
        let payload: Value =
            serde_json::from_str(include_str!("../tests/fixtures/fundflow_spx.json"))
                .expect("fixture 必须是 JSON");
        let line = payload["data"]["klines"][0]
            .as_str()
            .expect("klines 是 CSV 字符串");
        assert!(fund_flow_row(line).is_none(), "{line}");
    }

    /// 缺列 / 半截行不 panic，按"没有数据"处理。
    #[test]
    fn fund_flow_truncated_row_is_absent() {
        assert!(fund_flow_row("").is_none());
        assert!(fund_flow_row("2026-11-27,-99238944.0").is_none());
    }

    /// 坏行（缺列 / 时间格式不对）直接丢弃，不 panic。
    #[test]
    fn malformed_detail_rows_are_dropped() {
        let anchor = anchor(2026, 11, 27, 8, 0, 0);
        assert!(parse_detail_line("", anchor, CN_TZ).is_none());
        assert!(parse_detail_line("09:30:00,not-a-price,1,1,1", anchor, CN_TZ).is_none());
        assert!(parse_detail_line("25:99:99,10.0,1,1,1", anchor, CN_TZ).is_none());
    }
}
