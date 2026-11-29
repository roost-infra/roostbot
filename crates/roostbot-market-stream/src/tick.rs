//! tick / snapshot 的数据形状与帧编码。
//!
//! 前端的旧 quote 行用 `change_percent` / `as_of`（Unix 毫秒）；WS 帧沿用同
//! 一族字段名，tick 用契约里写的 `change_pct` / `ts`，两者在
//! `useMarketDataWS` 里映射一次。**帧是单向的**：服务端只发
//! `snapshot` / `tick` / `ping` / `error`，客户端的 `subscribe` /
//! `unsubscribe` / `pong` 见 `session.rs`。

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::shard::market_of;

/// `md:snap:{symbol}` 的值：一行报价的全量当前值。
///
/// 字段与 `roostbot-market` 的 `snapshot_row` 对齐（`change_percent` /
/// `as_of` / `bids` / `asks`），这样首帧不需要再做一层翻译；备源没有五档，
/// `bids` / `asks` 就是 `null`，**不补空数组**——前端据此知道"这个源没有深度"。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct MarketSnapshot {
    /// 归一化后的 symbol（大写、去掉 `^`）。
    pub symbol: String,
    /// `us` / `cn` / `hk`（见 [`market_of`](crate::shard::market_of)）。
    pub market: String,
    /// 名称（本地语言）。
    pub name: Option<String>,
    /// 英文名（备源可能有）。
    pub name_en: Option<String>,
    /// 币种（`USD` / `CNY` / `HKD`）。
    pub currency: Option<String>,
    /// `equity` / `index`。
    pub asset_class: Option<String>,
    /// 现价。
    pub price: Option<f64>,
    /// 涨跌额。
    pub change: Option<f64>,
    /// 涨跌幅（百分数，`0.83` = 0.83%）。
    pub change_pct: Option<f64>,
    /// 昨收。
    pub previous_close: Option<f64>,
    /// 今开。
    pub open: Option<f64>,
    /// 最高。
    pub high: Option<f64>,
    /// 最低。
    pub low: Option<f64>,
    /// 成交量（A 股是手，美股 / 港股是股）。
    pub volume: Option<i64>,
    /// 成交额。
    pub amount: Option<f64>,
    /// 实际来源（`eastmoney` / `tencent` / `sina`）。
    pub source: Option<String>,
    /// 行情时间的 Unix 毫秒。
    pub as_of: Option<i64>,
    /// 五档买盘（每档 `{price, volume}`）；源没有深度时是 `null`。
    pub bids: Option<Value>,
    /// 五档卖盘。
    pub asks: Option<Value>,
}

impl MarketSnapshot {
    /// 从 provider 返回的一行（`snapshot_row` 形状）构造。
    #[must_use]
    pub fn from_row(row: &Value, fallback_symbol: &str) -> Self {
        let symbol = row
            .get("symbol")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|symbol| !symbol.is_empty())
            .unwrap_or(fallback_symbol)
            .to_owned();
        let market = row
            .get("market")
            .and_then(Value::as_str)
            .map_or_else(|| market_of(&symbol).to_owned(), str::to_owned);
        Self {
            symbol,
            market,
            name: string_field(row, "name"),
            name_en: string_field(row, "name_en"),
            currency: string_field(row, "currency"),
            asset_class: string_field(row, "asset_class"),
            price: number_field(row, "price"),
            change: number_field(row, "change"),
            change_pct: number_field(row, "change_percent"),
            previous_close: number_field(row, "previous_close"),
            open: number_field(row, "open"),
            high: number_field(row, "high"),
            low: number_field(row, "low"),
            volume: int_field(row, "volume"),
            amount: number_field(row, "amount"),
            source: string_field(row, "source"),
            as_of: int_field(row, "as_of"),
            bids: row.get("bids").filter(|value| !value.is_null()).cloned(),
            asks: row.get("asks").filter(|value| !value.is_null()).cloned(),
        }
    }

    /// 一行快照变成 tick（价格缺失时不发：`null` 不是行情）。
    ///
    /// OHLC / 成交量 / 成交额**与首帧同一来源、同一时刻**，源没有就是 `null`，
    /// 不补 0；VWAP 见 [`MarketSnapshot::vwap`]。
    #[must_use]
    pub fn to_tick(&self, seq: u64, now_ms: i64) -> Option<Tick> {
        Some(Tick {
            symbol: self.symbol.clone(),
            market: self.market.clone(),
            price: self.price?,
            change: self.change,
            change_pct: self.change_pct,
            previous_close: self.previous_close,
            open: self.open,
            high: self.high,
            low: self.low,
            volume: self.volume,
            amount: self.amount,
            vwap: self.vwap(),
            bids: self.bids.clone(),
            asks: self.asks.clone(),
            ts: now_ms,
            seq,
        })
    }

    /// 均价（VWAP）＝成交额 ÷ 成交量，**只在单位对得上时才给**。
    ///
    /// 美股 / 港股的 `volume` 是股、`amount` 是币，两者相除就是每股均价；
    /// A 股的 `volume` 是手（1 手 = 100 股），相除会得到一个放大 100 倍的
    /// "每手均价"——宁可不给（`null`），也不发一个口径不对的数。指数/备源
    /// 缺 amount 时同样是 `null`。
    #[must_use]
    fn vwap(&self) -> Option<f64> {
        if !matches!(self.market.as_str(), "us" | "hk") {
            return None;
        }
        let amount = self.amount?;
        let volume = self.volume?;
        if !(amount.is_finite() && amount > 0.0) || volume <= 0 {
            return None;
        }
        #[allow(clippy::cast_precision_loss)]
        let vwap = amount / volume as f64;
        vwap.is_finite().then_some(vwap)
    }
}

/// 一条增量 tick。
///
/// 契约字段是 `{symbol, market, price, change_pct, ts, seq}`；另外带
/// `change` / `previous_close`（前端报头的涨跌额与涨跌色）、当日 OHLC /
/// 成交量 / 成交额 / VWAP（与首帧 `snapshot` 同源，源没有就是 `null`）和
/// `bids` / `asks`（五档，源没有就是 `null`）。
///
/// **tick 也带当日累计量**：行情源给的是"当前快照"，不是逐笔；把这些字段
/// 带上，前端一次 tick 就能更新报头，不必依赖首帧是否到过（重连 / 追订时
/// 首帧可能只有占位行）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tick {
    /// 标的。
    pub symbol: String,
    /// `us` / `cn` / `hk`。
    pub market: String,
    /// 现价（必有）。
    pub price: f64,
    /// 涨跌额。
    pub change: Option<f64>,
    /// 涨跌幅（百分数）。
    pub change_pct: Option<f64>,
    /// 昨收。
    pub previous_close: Option<f64>,
    /// 今开；源没有时 `null`。
    ///
    /// 新增字段一律 `serde(default)`：滚动发布时旧写入方的 payload 没有它们，
    /// 新节点必须还能解出来（tick 是 at-most-once，不值得为此丢弃）。
    #[serde(default)]
    pub open: Option<f64>,
    /// 最高。
    #[serde(default)]
    pub high: Option<f64>,
    /// 最低。
    #[serde(default)]
    pub low: Option<f64>,
    /// 当日成交量（A 股手 / 美股 / 港股股，与 HTTP 面口径一致）。
    #[serde(default)]
    pub volume: Option<i64>,
    /// 当日成交额。
    #[serde(default)]
    pub amount: Option<f64>,
    /// 均价（VWAP，`amount / volume`）；单位对不上（A 股手）或缺字段时 `null`。
    #[serde(default)]
    pub vwap: Option<f64>,
    /// 五档买盘。
    pub bids: Option<Value>,
    /// 五档卖盘。
    pub asks: Option<Value>,
    /// 发出本条 tick 的 Unix 毫秒（不是行情时间；行情时间在首帧 `as_of`）。
    pub ts: i64,
    /// 该 shard 内单调递增的序号。
    pub seq: u64,
}

/// 首帧：全量当前值。`seq` 不在快照里——快照是"当前值"，不是某条 tick 的
/// 结果；客户端把后续 tick 的 `seq` 当作"比首帧新"的凭据即可。
#[must_use]
pub fn snapshot_frame(market: &str, rows: &[MarketSnapshot]) -> String {
    let as_of = rows
        .iter()
        .filter_map(|row| row.as_of)
        .max()
        .unwrap_or_else(crate::now_ms);
    json!({
        "type": "snapshot",
        "market": market,
        "as_of": as_of,
        "symbols": rows,
    })
    .to_string()
}

/// 增量帧。
#[must_use]
pub fn tick_frame(tick: &Tick) -> String {
    let mut value = serde_json::to_value(tick).unwrap_or_else(|_| json!({}));
    if let Some(object) = value.as_object_mut() {
        object.insert("type".to_owned(), json!("tick"));
    }
    value.to_string()
}

/// 心跳帧。
#[must_use]
pub fn ping_frame() -> String {
    json!({ "type": "ping", "ts": crate::now_ms() }).to_string()
}

/// 错误帧（发完就关连接）。
#[must_use]
pub fn error_frame(code: &str, message: &str) -> String {
    json!({ "type": "error", "code": code, "message": message }).to_string()
}

/// 现在（Unix 毫秒）。
#[must_use]
pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// 从 provider 的 `snapshots` 响应里取出可用的行。
///
/// 兼容两种信封：provider 直接回 `{snapshots: [...]}`（原生 source chain），
/// 或 `data.snapshots`（代理层形状）。同一 symbol 重复出现时保留第一条。
#[must_use]
pub fn parse_snapshots(value: &Value, market: &str) -> Vec<MarketSnapshot> {
    let rows = value
        .get("snapshots")
        .and_then(Value::as_array)
        .or_else(|| value.pointer("/data/snapshots").and_then(Value::as_array))
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let mut snapshot = MarketSnapshot::from_row(row, "");
        if snapshot.symbol.is_empty() || !seen.insert(snapshot.symbol.clone()) {
            continue;
        }
        if snapshot.market.is_empty() {
            market.clone_into(&mut snapshot.market);
        }
        out.push(snapshot);
    }
    out
}

fn string_field(row: &Value, key: &str) -> Option<String> {
    row.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn number_field(row: &Value, key: &str) -> Option<f64> {
    row.get(key).and_then(Value::as_f64)
}

fn int_field(row: &Value, key: &str) -> Option<i64> {
    row.get(key).and_then(Value::as_i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row() -> Value {
        json!({
            "symbol": "AAPL",
            "name": "Apple Inc.",
            "currency": "USD",
            "asset_class": "equity",
            "price": 190.5,
            "change": 1.2,
            "change_percent": 0.63,
            "previous_close": 189.3,
            "open": 189.9,
            "high": 191.0,
            "low": 189.1,
            "volume": 1234,
            "amount": 234_460.0,
            "source": "eastmoney",
            "as_of": 1_700_000_000_000i64,
            "bids": [{ "price": 190.49, "volume": 3 }],
            "asks": null,
        })
    }

    #[test]
    fn row_maps_every_field_and_keeps_absent_depth_null() {
        let snapshot = MarketSnapshot::from_row(&row(), "AAPL");
        assert_eq!(snapshot.symbol, "AAPL");
        assert_eq!(snapshot.market, "us");
        assert_eq!(snapshot.price, Some(190.5));
        assert_eq!(snapshot.change_pct, Some(0.63));
        assert_eq!(snapshot.previous_close, Some(189.3));
        assert_eq!(snapshot.volume, Some(1234));
        assert!(snapshot.bids.is_some(), "东财有深度时应透传");
        assert!(snapshot.asks.is_none(), "null 深度保持 null，不补空数组");
    }

    #[test]
    fn tick_requires_a_price() {
        let mut snapshot = MarketSnapshot::from_row(&row(), "AAPL");
        let tick = snapshot.to_tick(7, 42).expect("有价格就该有 tick");
        assert_eq!(tick.seq, 7);
        assert_eq!(tick.ts, 42);
        snapshot.price = None;
        assert!(snapshot.to_tick(8, 43).is_none(), "没有价格不发 tick");
    }

    #[test]
    fn tick_carries_the_day_figures_scaled_to_shares() {
        // 美股：volume 是股、amount 是美元，VWAP = amount / volume。
        let tick = MarketSnapshot::from_row(&row(), "AAPL")
            .to_tick(1, 0)
            .expect("有价格");
        assert_eq!(tick.open, Some(189.9));
        assert_eq!(tick.high, Some(191.0));
        assert_eq!(tick.low, Some(189.1));
        assert_eq!(tick.volume, Some(1234));
        assert_eq!(tick.amount, Some(234_460.0));
        assert!((tick.vwap.expect("美股有 VWAP") - 190.0).abs() < 1e-9);

        // A 股：volume 是手，amount / volume 会放大 100 倍——宁可不给。
        let mut a_share = MarketSnapshot::from_row(&row(), "600519");
        a_share.market = "cn".to_owned();
        assert_eq!(a_share.to_tick(1, 0).expect("有价格").vwap, None);

        // 源没有 amount：OHLC 照发，VWAP 是 null（不拿 price 冒充均价）。
        let mut sparse = MarketSnapshot::from_row(&row(), "AAPL");
        sparse.amount = None;
        let tick = sparse.to_tick(1, 0).expect("有价格");
        assert_eq!(tick.volume, Some(1234));
        assert_eq!(tick.amount, None);
        assert_eq!(tick.vwap, None);
    }

    #[test]
    fn old_payloads_without_day_figures_still_decode() {
        // 滚动发布：旧写入方（没有 OHLC/量额）的 tick 新节点必须能读。
        let legacy = json!({
            "symbol": "AAPL",
            "market": "us",
            "price": 190.5,
            "change": 1.2,
            "change_pct": 0.63,
            "previous_close": 189.3,
            "bids": null,
            "asks": null,
            "ts": 42,
            "seq": 9,
        });
        let tick: Tick = serde_json::from_value(legacy).expect("旧 payload 仍可解码");
        assert_eq!(tick.open, None);
        assert_eq!(tick.vwap, None);
    }

    #[test]
    fn snapshot_frame_is_full_and_tick_frame_is_typed() {
        let snapshot = MarketSnapshot::from_row(&row(), "AAPL");
        let frame: Value =
            serde_json::from_str(&snapshot_frame("stock", &[snapshot])).expect("合法 JSON");
        assert_eq!(frame["type"], "snapshot");
        assert_eq!(frame["market"], "stock");
        assert_eq!(frame["symbols"][0]["symbol"], "AAPL");
        assert!(frame.get("seq").is_none());

        let tick = Tick {
            symbol: "AAPL".to_owned(),
            market: "us".to_owned(),
            price: 190.5,
            change: Some(1.2),
            change_pct: Some(0.63),
            previous_close: Some(189.3),
            open: Some(189.9),
            high: Some(191.0),
            low: Some(189.1),
            volume: Some(1234),
            amount: Some(234_460.0),
            vwap: Some(190.0),
            bids: None,
            asks: None,
            ts: 42,
            seq: 9,
        };
        let frame: Value = serde_json::from_str(&tick_frame(&tick)).expect("合法 JSON");
        assert_eq!(frame["type"], "tick");
        assert_eq!(frame["symbol"], "AAPL");
        assert_eq!(frame["change_pct"], 0.63);
        assert_eq!(frame["seq"], 9);
        assert_eq!(frame["open"], 189.9);
        assert_eq!(frame["volume"], 1234);
        assert_eq!(frame["vwap"], 190.0);
    }

    #[test]
    fn parse_snapshots_accepts_both_envelopes_and_dedupes() {
        let value = json!({
            "data": { "snapshots": [row(), row()] }
        });
        let rows = parse_snapshots(&value, "stock");
        assert_eq!(rows.len(), 1, "同一 symbol 只保留一条");
        let direct = json!({ "snapshots": [row()] });
        assert_eq!(parse_snapshots(&direct, "stock").len(), 1);
        assert!(parse_snapshots(&json!({}), "stock").is_empty());
    }
}
