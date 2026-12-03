//! Yahoo Finance source (dsalpha parity, phase 2).
//!
//! dsalpa's `yfinance` provider is a Python package; the same public endpoints
//! are reachable over HTTP. This module is the config/transport skeleton and
//! the news/search slice used by the news chain. Quote/daily parity is left for
//! the normalizer phase; the existing native chain remains the fallback.
//!
//! Config: `ROOSTBOT_YFINANCE_BASE_URL`, default
//! `https://query1.finance.yahoo.com`.

use std::sync::Arc;

use serde_json::{Value, json};

use crate::error::MarketError;
use crate::transport::{HttpTransport, ReqwestTransport};

pub const BASE_ENV: &str = "ROOSTBOT_YFINANCE_BASE_URL";
pub const DEFAULT_BASE_URL: &str = "https://query1.finance.yahoo.com";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YfinanceConfig {
    pub base_url: String,
}

impl YfinanceConfig {
    #[must_use]
    pub fn from_env() -> Self {
        let base_url = std::env::var(BASE_ENV)
            .ok()
            .map(|value| value.trim().trim_end_matches('/').to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
        Self { base_url }
    }
}

/// Yahoo Finance REST client.
#[derive(Debug)]
pub struct YfinanceProvider {
    config: YfinanceConfig,
    transport: Arc<dyn HttpTransport>,
}

impl YfinanceProvider {
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            config: YfinanceConfig::from_env(),
            transport: Arc::new(ReqwestTransport::from_env()),
        }
    }

    #[must_use]
    pub fn with_transport(config: YfinanceConfig, transport: Arc<dyn HttpTransport>) -> Self {
        Self { config, transport }
    }

    #[must_use]
    pub fn config(&self) -> &YfinanceConfig {
        &self.config
    }

    /// Snapshots through the chart endpoint, normalized to the provider
    /// envelope. Yahoo's batch quote endpoint needs a crumb; chart does not.
    pub async fn snapshots_envelope(&self, symbols: &[String]) -> Result<Value, MarketError> {
        let mut rows = Vec::new();
        for symbol in symbols {
            let raw = self.chart(symbol, "1d", "1d").await?;
            if let Some(row) = snapshot_row(&raw, symbol) {
                rows.push(row);
            }
        }
        let as_of = rows
            .iter()
            .filter_map(|row| row.get("as_of").and_then(Value::as_i64))
            .max()
            .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
            .map_or_else(|| chrono::Utc::now().to_rfc3339(), |time| time.to_rfc3339());
        Ok(json!({
            "as_of": as_of,
            "stale": false,
            "source": "yfinance",
            "snapshots": rows,
            "count": rows.len(),
        }))
    }

    /// Daily bars normalized to `{symbol, data, count, …}`.
    pub async fn daily_envelope(&self, symbol: &str, days: u32) -> Result<Value, MarketError> {
        let range = match days {
            0..=5 => "5d",
            6..=30 => "1mo",
            31..=90 => "3mo",
            91..=180 => "6mo",
            181..=365 => "1y",
            _ => "2y",
        };
        let raw = self.chart(symbol, range, "1d").await?;
        let mut bars = bars(&raw);
        let keep = usize::try_from(days).unwrap_or(usize::MAX);
        let bars = bars.split_off(bars.len().saturating_sub(keep));
        let as_of = bars
            .last()
            .and_then(|row| row.get("time").and_then(Value::as_i64))
            .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
            .map_or_else(|| chrono::Utc::now().to_rfc3339(), |time| time.to_rfc3339());
        Ok(json!({
            "symbol": symbol,
            "currency": meta_str(&raw, "currency").unwrap_or("USD"),
            "timezone": meta_str(&raw, "exchangeTimezoneName").unwrap_or("UTC"),
            "price_treatment": "raw",
            "count": bars.len(),
            "data": bars,
            "as_of": as_of,
            "stale": false,
            "source": "yfinance",
        }))
    }

    async fn chart(&self, symbol: &str, range: &str, interval: &str) -> Result<Value, MarketError> {
        if symbol.trim().is_empty() {
            return Err(MarketError::Rejected { status: 400 });
        }
        let mut url = reqwest::Url::parse(&format!(
            "{}/v8/finance/chart/{}",
            self.config.base_url,
            encode_path(symbol.trim())
        ))
        .map_err(|err| MarketError::Invalid {
            message: format!("yfinance URL 非法: {err}"),
        })?;
        url.query_pairs_mut()
            .append_pair("range", range)
            .append_pair("interval", interval);
        let response = self.transport.get(url.as_str()).await?;
        decode_json(response.status, &response.body)
    }

    /// Yahoo's news search: `/v1/finance/search?q=…&newsCount=…`.
    pub async fn news(&self, symbol: &str, limit: u32) -> Result<Value, MarketError> {
        if symbol.trim().is_empty() {
            return Err(MarketError::Rejected { status: 400 });
        }
        let mut url = reqwest::Url::parse(&format!("{}/v1/finance/search", self.config.base_url))
            .map_err(|err| MarketError::Invalid {
            message: format!("yfinance URL 非法: {err}"),
        })?;
        url.query_pairs_mut()
            .append_pair("q", symbol)
            .append_pair("newsCount", &limit.clamp(1, 50).to_string())
            .append_pair("quotesCount", "0");
        let response = self.transport.get(url.as_str()).await?;
        decode_json(response.status, &response.body)
    }
}

fn decode_json(status: u16, body: &[u8]) -> Result<Value, MarketError> {
    if status == 429 {
        return Err(MarketError::RateLimited {
            retry_after_secs: 60,
        });
    }
    if !(200..300).contains(&status) {
        return Err(MarketError::status(status, "yfinance 返回非 2xx"));
    }
    serde_json::from_slice(body).map_err(|err| MarketError::Invalid {
        message: format!("yfinance JSON 解析失败: {err}"),
    })
}

fn chart_result(raw: &Value) -> Option<&Value> {
    raw.get("chart")?.get("result")?.as_array()?.first()
}

fn meta_str<'a>(raw: &'a Value, key: &str) -> Option<&'a str> {
    chart_result(raw)?.get("meta")?.get(key)?.as_str()
}

fn snapshot_row(raw: &Value, symbol: &str) -> Option<Value> {
    let result = chart_result(raw)?;
    let meta = result.get("meta")?;
    let price = meta.get("regularMarketPrice").and_then(Value::as_f64);
    let previous = meta
        .get("chartPreviousClose")
        .or_else(|| meta.get("previousClose"))
        .and_then(Value::as_f64);
    let change = price
        .zip(previous)
        .map(|(price, previous)| price - previous);
    let change_percent = change
        .zip(previous)
        .and_then(|(change, previous)| (previous != 0.0).then_some(change / previous * 100.0));
    Some(json!({
        "symbol": meta.get("symbol").and_then(Value::as_str).unwrap_or(symbol),
        "name": meta.get("longName").or_else(|| meta.get("shortName")),
        "currency": meta.get("currency").and_then(Value::as_str).unwrap_or("USD"),
        "price": price,
        "change": change,
        "change_percent": change_percent,
        "previous_close": previous,
        "open": meta.get("regularMarketOpen").and_then(Value::as_f64),
        "high": meta.get("regularMarketDayHigh").and_then(Value::as_f64),
        "low": meta.get("regularMarketDayLow").and_then(Value::as_f64),
        "volume": meta.get("regularMarketVolume").and_then(Value::as_f64),
        "market_cap": meta.get("marketCap").and_then(Value::as_f64),
        "as_of": meta.get("regularMarketTime").and_then(Value::as_i64).map_or_else(|| chrono::Utc::now().timestamp_millis(), |sec| sec * 1000),
    }))
}

fn bars(raw: &Value) -> Vec<Value> {
    let Some(result) = chart_result(raw) else {
        return Vec::new();
    };
    let Some(times) = result.get("timestamp").and_then(Value::as_array) else {
        return Vec::new();
    };
    let Some(quote) = result
        .get("indicators")
        .and_then(|value| value.get("quote"))
        .and_then(Value::as_array)
        .and_then(|quotes| quotes.first())
    else {
        return Vec::new();
    };
    let arr = |key: &str| quote.get(key).and_then(Value::as_array);
    let (open, high, low, close, volume) = (
        arr("open"),
        arr("high"),
        arr("low"),
        arr("close"),
        arr("volume"),
    );
    times
        .iter()
        .enumerate()
        .filter_map(|(index, time)| {
            let close = close?.get(index).and_then(Value::as_f64)?;
            Some(json!({
                "time": time.as_i64()? * 1000,
                "open": open.and_then(|values| values.get(index)).and_then(Value::as_f64),
                "high": high.and_then(|values| values.get(index)).and_then(Value::as_f64),
                "low": low.and_then(|values| values.get(index)).and_then(Value::as_f64),
                "close": close,
                "volume": volume.and_then(|values| values.get(index)).and_then(Value::as_f64),
            }))
        })
        .collect()
}

fn encode_path(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            _ => {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                out.push('%');
                out.push(char::from(HEX[usize::from(byte >> 4)]));
                out.push(char::from(HEX[usize::from(byte & 0x0f)]));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::HttpResponse;
    use async_trait::async_trait;
    use std::sync::Mutex;

    #[derive(Debug)]
    struct Fake {
        urls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl HttpTransport for Fake {
        async fn get(&self, url: &str) -> Result<HttpResponse, MarketError> {
            self.urls.lock().unwrap().push(url.to_owned());
            Ok(HttpResponse {
                status: 200,
                body: br#"{"news":[]}"#.to_vec(),
                retry_after_secs: None,
            })
        }
    }

    #[tokio::test]
    async fn news_builds_yahoo_search_url() {
        let fake = Arc::new(Fake {
            urls: Mutex::new(Vec::new()),
        });
        let provider = YfinanceProvider::with_transport(
            YfinanceConfig {
                base_url: "https://y".to_owned(),
            },
            fake.clone(),
        );
        provider.news("AAPL", 5).await.unwrap();
        let urls = fake.urls.lock().unwrap();
        assert!(urls[0].contains("/v1/finance/search?"));
        assert!(urls[0].contains("newsCount=5"));
    }
}
