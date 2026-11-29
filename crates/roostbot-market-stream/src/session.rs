//! WS 会话的纯逻辑：客户端消息解析、symbol 归一化、latest-wins 合并。
//!
//! 放在这里而不是 axum handler 里，是为了让"慢客户端只保留最新价""订阅
//! 上限""上行消息形状"这些规则可以离网单测，不需要真的开 WebSocket。

use std::collections::HashMap;

use serde::Deserialize;

use crate::tick::Tick;

/// 一条连接上待刷出的 tick：symbol → 最新一条。
///
/// 合并发生在**连接层**：节点内广播可能每秒给同一 symbol 多条（多个 shard
/// 不会，但重连 / 上游重试会让同 symbol 连续出现），慢客户端来不及发时只
/// 保留最后一条，这是 latest-wins 的直接实现。
#[derive(Debug, Default)]
pub struct PendingTicks {
    pending: HashMap<String, Tick>,
}

impl PendingTicks {
    /// 插入（覆盖同 symbol 的旧值）。
    ///
    /// 只接受**更新**的一条：节点内广播可能乱序（重连 / 重试），`seq` 是该
    /// shard 内单调递增的序号，所以"更小的 seq"一定是旧值，丢掉。这样即便
    /// 一条连接先收到旧值再收到新值，刷出的也只会是最新价。
    pub fn insert(&mut self, tick: Tick) {
        match self.pending.get(&tick.symbol) {
            Some(existing) if existing.seq >= tick.seq => {}
            _ => {
                self.pending.insert(tick.symbol.clone(), tick);
            }
        }
    }

    /// 取消某个 symbol 的待发 tick（客户端刚退订时用）。
    pub fn remove(&mut self, symbol: &str) {
        self.pending.remove(symbol);
    }

    /// 取走全部待发 tick（每个 symbol 一条）。
    pub fn drain(&mut self) -> Vec<Tick> {
        self.pending.drain().map(|(_, tick)| tick).collect()
    }

    /// 待发数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

/// 客户端上行消息。
///
/// v1 只认 `subscribe` / `unsubscribe`；`pong` 只用来刷新"客户端还活着"的
/// 时刻，不改变订阅。未知字段忽略（向前兼容）。
#[derive(Debug, Clone, Deserialize)]
pub struct ClientMessage {
    /// `subscribe` / `unsubscribe`。
    pub action: Option<String>,
    /// 目标 symbol（大小写、`^` 前缀由 [`normalize_symbols`] 统一）。
    #[serde(default)]
    pub symbols: Vec<String>,
    /// `ping` / `pong`（心跳回执）。
    #[serde(rename = "type")]
    pub kind: Option<String>,
}

/// 归一化一个 symbol：去空白、去 `^`、转大写（与 `roostbot-market` 一致）。
#[must_use]
pub fn normalize_symbol(raw: &str) -> String {
    raw.trim().trim_start_matches('^').to_ascii_uppercase()
}

/// 归一化一批 symbol：去空、去重、保持顺序。
#[must_use]
pub fn normalize_symbols(symbols: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    symbols
        .iter()
        .map(|symbol| normalize_symbol(symbol))
        .filter(|symbol| !symbol.is_empty() && seen.insert(symbol.clone()))
        .collect()
}

/// `?symbols=` 超过单连接上限。一个具名错误而不是 `()`：调用方要把它翻译成
/// 400 `too_many_symbols`，`Result<_, ()>` 会丢掉"为什么失败"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooManySymbols;

/// 解析 `?symbols=a,b,c`。
///
/// # Errors
/// 超过单连接上限时返回 [`TooManySymbols`]；调用方翻译成 400。
pub fn parse_symbol_list(raw: Option<&str>, max: usize) -> Result<Vec<String>, TooManySymbols> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let symbols: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|symbol| !symbol.is_empty())
        .map(str::to_owned)
        .collect();
    if symbols.len() > max {
        return Err(TooManySymbols);
    }
    Ok(normalize_symbols(&symbols))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tick(symbol: &str, price: f64, seq: u64) -> Tick {
        Tick {
            symbol: symbol.to_owned(),
            market: "us".to_owned(),
            price,
            change: None,
            change_pct: None,
            previous_close: None,
            open: None,
            high: None,
            low: None,
            volume: None,
            amount: None,
            vwap: None,
            bids: None,
            asks: None,
            ts: i64::try_from(seq).unwrap_or(0),
            seq,
        }
    }

    #[test]
    fn pending_keeps_only_the_latest_tick_per_symbol() {
        let mut pending = PendingTicks::default();
        pending.insert(tick("AAPL", 1.0, 1));
        pending.insert(tick("AAPL", 2.0, 2));
        pending.insert(tick("MSFT", 3.0, 3));
        assert_eq!(pending.len(), 2);
        let mut drained = pending.drain();
        drained.sort_by(|left, right| left.symbol.cmp(&right.symbol));
        assert!(
            (drained[0].price - 2.0).abs() < f64::EPSILON,
            "AAPL 只保留最新一条"
        );
        assert_eq!(drained[1].symbol, "MSFT");
        assert!(pending.is_empty());
    }

    #[test]
    fn unsubscribe_drops_pending_ticks() {
        let mut pending = PendingTicks::default();
        pending.insert(tick("AAPL", 1.0, 1));
        pending.remove("AAPL");
        assert!(pending.is_empty());
    }

    #[test]
    fn an_out_of_order_tick_never_overwrites_a_newer_one() {
        let mut pending = PendingTicks::default();
        pending.insert(tick("AAPL", 2.0, 5));
        pending.insert(tick("AAPL", 1.0, 4));
        let drained = pending.drain();
        assert_eq!(drained.len(), 1);
        assert!((drained[0].price - 2.0).abs() < f64::EPSILON);
        assert_eq!(drained[0].seq, 5);

        // 相同 seq 的重复帧也不覆盖（at-most-once 下重复就是异常，别让它改价）。
        let mut pending = PendingTicks::default();
        pending.insert(tick("AAPL", 2.0, 5));
        pending.insert(tick("AAPL", 9.0, 5));
        assert!((pending.drain()[0].price - 2.0).abs() < f64::EPSILON);
    }

    #[test]
    fn client_message_parses_actions_and_pong() {
        let message: ClientMessage =
            serde_json::from_str(r#"{"action":"subscribe","symbols":["aapl"]}"#).unwrap();
        assert_eq!(message.action.as_deref(), Some("subscribe"));
        assert_eq!(message.symbols, vec!["aapl".to_owned()]);

        let pong: ClientMessage = serde_json::from_str(r#"{"type":"pong"}"#).unwrap();
        assert_eq!(pong.kind.as_deref(), Some("pong"));
        assert!(pong.action.is_none());
    }

    #[test]
    fn symbols_are_normalized_deduped_and_capped() {
        let parsed = parse_symbol_list(Some(" aapl,^MSFT,AAPL, "), 4).unwrap();
        assert_eq!(parsed, vec!["AAPL".to_owned(), "MSFT".to_owned()]);
        assert!(parse_symbol_list(Some("A,B"), 1).is_err());
        assert!(parse_symbol_list(None, 1).unwrap().is_empty());
        assert_eq!(normalize_symbol("  ^googl "), "GOOGL");
    }
}
