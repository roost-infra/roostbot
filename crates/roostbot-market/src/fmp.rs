//! FMP source (dsalpha parity, phase 1).
//!
//! Skeleton only, for the same reason as [`crate::ginlix`]: the existing
//! `MarketProvider` shapes are EastMoney-shaped, and feeding raw FMP payloads
//! through them would break the contract. This module owns config + transport
//! so the adapter and the screener capability can be added without another
//! rewrite.
//!
//! Config:
//! - `ROOSTBOT_FMP_API_KEY`, falling back to `FMP_API_KEY`;
//! - `ROOSTBOT_FMP_BASE_URL`, default `https://financialmodelingprep.com/stable`.
//!
//! Endpoints used by dsalpa:
//! - `/stable/quote`
//! - `/stable/historical-price-eod/full`
//! - `/stable/company-screener`

use std::sync::Arc;

use serde_json::{Value, json};

use crate::error::MarketError;
use crate::transport::{HttpTransport, ReqwestTransport};

/// API key env (roostbot name first, dsalpa fallback).
pub const KEY_ENV: &str = "ROOSTBOT_FMP_API_KEY";
/// dsalpa-compatible key name.
pub const DSALPHA_KEY_ENV: &str = "FMP_API_KEY";
/// Base URL env.
pub const BASE_ENV: &str = "ROOSTBOT_FMP_BASE_URL";
/// FMP's stable API root.
pub const DEFAULT_BASE_URL: &str = "https://financialmodelingprep.com/stable";

/// Resolved FMP configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FmpConfig {
    pub base_url: String,
    pub api_key: String,
}

impl FmpConfig {
    /// `None` when no key is configured; an unkeyed provider must not be
    /// registered (it would only ever 401).
    #[must_use]
    pub fn from_env() -> Option<Self> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Testable constructor; blank values count as unset.
    #[must_use]
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let api_key = lookup(KEY_ENV)
            .or_else(|| lookup(DSALPHA_KEY_ENV))
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())?;
        let base_url = lookup(BASE_ENV)
            .map(|value| value.trim().trim_end_matches('/').to_owned())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned());
        Some(Self { base_url, api_key })
    }
}

/// FMP REST client.
#[derive(Debug)]
pub struct FmpProvider {
    config: FmpConfig,
    transport: Arc<dyn HttpTransport>,
}

impl FmpProvider {
    /// `None` when no FMP key is configured.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let config = FmpConfig::from_env()?;
        Some(Self {
            config,
            transport: Arc::new(ReqwestTransport::from_env()),
        })
    }

    #[must_use]
    pub fn with_transport(config: FmpConfig, transport: Arc<dyn HttpTransport>) -> Self {
        Self { config, transport }
    }

    #[must_use]
    pub fn config(&self) -> &FmpConfig {
        &self.config
    }

    /// Quote(s) for one or more symbols.
    pub async fn quote(&self, symbols: &[String]) -> Result<Value, MarketError> {
        if symbols.is_empty() {
            return Err(MarketError::Rejected { status: 400 });
        }
        self.get_json("/quote", &[("symbol", symbols.join(","))])
            .await
    }

    /// End-of-day history for one symbol.
    pub async fn historical_eod(
        &self,
        symbol: &str,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Value, MarketError> {
        let mut query = vec![("symbol".to_owned(), symbol.to_owned())];
        if let Some(from) = from {
            query.push(("from".to_owned(), from.to_owned()));
        }
        if let Some(to) = to {
            query.push(("to".to_owned(), to.to_owned()));
        }
        self.get_json_owned("/historical-price-eod/full", query)
            .await
    }

    /// Stock news. Raw FMP array; the API's news chain normalizes it.
    pub async fn news(&self, symbols: Option<&str>, limit: u32) -> Result<Value, MarketError> {
        let mut query = vec![("limit".to_owned(), limit.clamp(1, 50).to_string())];
        if let Some(symbols) = symbols {
            query.push(("symbols".to_owned(), symbols.to_owned()));
        }
        self.get_json_owned("/news/stock", query).await
    }

    /// Snapshots normalized to the `MarketProvider` envelope.
    pub async fn snapshots_envelope(&self, symbols: &[String]) -> Result<Value, MarketError> {
        let raw = self.quote(symbols).await?;
        let rows = raw.as_array().cloned().unwrap_or_default();
        let normalized: Vec<Value> = rows.iter().map(snapshot_row).collect();
        let as_of = chrono::Utc::now().to_rfc3339();
        Ok(json!({
            "as_of": as_of,
            "stale": false,
            "source": "fmp",
            "snapshots": normalized,
            "count": normalized.len(),
        }))
    }

    /// Daily bars normalized to `{symbol, data, count, …}`.
    pub async fn daily_envelope(
        &self,
        symbol: &str,
        days: u32,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Value, MarketError> {
        let raw = self.historical_eod(symbol, from, to).await?;
        let rows = raw.as_array().cloned().unwrap_or_default();
        let mut bars: Vec<Value> = rows.iter().filter_map(bar_row).collect();
        bars.sort_by_key(|row| row.get("time").and_then(Value::as_i64).unwrap_or(0));
        let keep = usize::try_from(days).unwrap_or(usize::MAX);
        let bars = bars.split_off(bars.len().saturating_sub(keep));
        let as_of = bars
            .last()
            .and_then(|row| row.get("time").and_then(Value::as_i64))
            .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
            .map_or_else(|| chrono::Utc::now().to_rfc3339(), |time| time.to_rfc3339());
        Ok(json!({
            "symbol": symbol,
            "currency": "USD",
            "timezone": "America/New_York",
            "price_treatment": "raw",
            "count": bars.len(),
            "data": bars,
            "as_of": as_of,
            "stale": false,
            "source": "fmp",
        }))
    }

    /// FMP company screener. `filters` are already camelCase FMP parameters.
    pub async fn company_screener(&self, filters: &[(&str, String)]) -> Result<Value, MarketError> {
        self.get_json_owned(
            "/company-screener",
            filters
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
        )
        .await
    }

    /// Company screener normalized into the model-facing envelope. Raw FMP
    /// rows are camelCase; the tool uses stable snake_case fields so a later
    /// FMP response-shape change stays contained here.
    pub async fn screen_stocks(&self, filters: &[(&str, String)]) -> Result<Value, MarketError> {
        let raw = self.company_screener(filters).await?;
        let rows = raw.as_array().cloned().unwrap_or_default();
        let results: Vec<Value> = rows
            .iter()
            .map(|row| {
                json!({
                    "symbol": row.get("symbol"),
                    "name": row.get("companyName"),
                    "price": row.get("price"),
                    "market_cap": row.get("marketCap"),
                    "volume": row.get("volume"),
                    "change_percent": row.get("changePercentage").or_else(|| row.get("change")),
                    "sector": row.get("sector"),
                    "industry": row.get("industry"),
                    "exchange": row.get("exchangeShortName"),
                    "country": row.get("country"),
                    "beta": row.get("beta"),
                    "dividend": row.get("lastAnnualDividend"),
                    "currency": row.get("currency"),
                })
            })
            .collect();
        Ok(json!({
            "data": {
                "results": results,
                "count": results.len(),
                "filters": filters.iter().map(|(key, value)| ((*key).to_owned(), value.clone())).collect::<std::collections::BTreeMap<_, _>>(),
            },
            "as_of": chrono::Utc::now().to_rfc3339(),
            "stale": false,
            "source": "fmp",
        }))
    }

    async fn get_json(&self, path: &str, query: &[(&str, String)]) -> Result<Value, MarketError> {
        self.get_json_owned(
            path,
            query
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.clone()))
                .collect(),
        )
        .await
    }

    async fn get_json_owned(
        &self,
        path: &str,
        mut query: Vec<(String, String)>,
    ) -> Result<Value, MarketError> {
        query.push(("apikey".to_owned(), self.config.api_key.clone()));
        let mut url =
            reqwest::Url::parse(&format!("{}{}", self.config.base_url, path)).map_err(|err| {
                MarketError::Invalid {
                    message: format!("FMP URL 非法: {err}"),
                }
            })?;
        url.query_pairs_mut().extend_pairs(&query);
        let response = self.transport.get(url.as_str()).await?;
        decode_json(response.status, &response.body)
    }
}

fn decode_json(status: u16, body: &[u8]) -> Result<Value, MarketError> {
    if status == 401 || status == 403 {
        return Err(MarketError::Unavailable {
            code: "fmp_key_rejected",
            message: "FMP 拒绝了这个 API key".to_owned(),
        });
    }
    if status == 429 {
        return Err(MarketError::RateLimited {
            retry_after_secs: 60,
        });
    }
    if !(200..300).contains(&status) {
        return Err(MarketError::status(status, "FMP 返回非 2xx"));
    }
    serde_json::from_slice(body).map_err(|err| MarketError::Invalid {
        message: format!("FMP JSON 解析失败: {err}"),
    })
}

fn snapshot_row(row: &Value) -> Value {
    let number = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| row.get(*key).and_then(Value::as_f64))
    };
    let price = number(&["price", "last", "close"]);
    let previous_close = number(&["previousClose", "previous_close", "prevClose"]);
    let change = number(&["change"]).or(match (price, previous_close) {
        (Some(price), Some(previous)) => Some(price - previous),
        _ => None,
    });
    let change_percent =
        number(&["changesPercentage", "change_percent", "changePercent"]).or_else(|| {
            match (change, previous_close) {
                (Some(change), Some(previous)) if previous != 0.0 => {
                    Some(change / previous * 100.0)
                }
                _ => None,
            }
        });
    json!({
        "symbol": row.get("symbol").and_then(Value::as_str).unwrap_or_default(),
        "name": row.get("name"),
        "currency": row.get("currency").and_then(Value::as_str).unwrap_or("USD"),
        "price": price,
        "change": change,
        "change_percent": change_percent,
        "previous_close": previous_close,
        "open": number(&["open"]),
        "high": number(&["dayHigh", "high"]),
        "low": number(&["dayLow", "low"]),
        "volume": number(&["volume"]),
        "market_cap": number(&["marketCap"]),
        "as_of": chrono::Utc::now().timestamp_millis(),
    })
}

fn bar_row(row: &Value) -> Option<Value> {
    let time = row
        .get("date")
        .and_then(Value::as_str)
        .and_then(|date| chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|datetime| datetime.and_utc().timestamp_millis())?;
    Some(json!({
        "time": time,
        "open": row.get("open").and_then(Value::as_f64),
        "high": row.get("high").and_then(Value::as_f64),
        "low": row.get("low").and_then(Value::as_f64),
        "close": row.get("close").and_then(Value::as_f64),
        "volume": row.get("volume").and_then(Value::as_f64),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::HttpResponse;
    use async_trait::async_trait;
    use std::sync::Mutex;

    #[derive(Debug)]
    struct FakeTransport {
        urls: Mutex<Vec<String>>,
    }

    impl FakeTransport {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                urls: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl HttpTransport for FakeTransport {
        async fn get(&self, url: &str) -> Result<HttpResponse, MarketError> {
            self.urls.lock().unwrap().push(url.to_owned());
            Ok(HttpResponse {
                status: 200,
                body: br"[]".to_vec(),
                retry_after_secs: None,
            })
        }
    }

    #[test]
    fn config_falls_back_to_dsalpha_key_and_default_base() {
        let config = FmpConfig::from_lookup(|key| (key == "FMP_API_KEY").then(|| "key".to_owned()))
            .expect("配置");
        assert_eq!(config.api_key, "key");
        assert_eq!(config.base_url, DEFAULT_BASE_URL);
    }

    #[test]
    fn missing_or_blank_key_disables_the_provider() {
        assert!(FmpConfig::from_lookup(|_| None).is_none());
        assert!(FmpConfig::from_lookup(|key| (key == KEY_ENV).then(|| " ".to_owned())).is_none());
    }

    #[tokio::test]
    async fn screener_passes_camel_case_filters_and_key() {
        let transport = FakeTransport::new();
        let provider = FmpProvider::with_transport(
            FmpConfig {
                base_url: "https://fmp.example".to_owned(),
                api_key: "k".to_owned(),
            },
            transport.clone(),
        );
        provider
            .company_screener(&[("marketCapMoreThan", "1000000000".to_owned())])
            .await
            .expect("screener");
        let urls = transport.urls.lock().unwrap();
        assert!(urls[0].contains("marketCapMoreThan=1000000000"));
        assert!(urls[0].contains("apikey=k"));
    }

    #[tokio::test]
    async fn empty_symbols_are_rejected_before_any_request() {
        let transport = FakeTransport::new();
        let provider = FmpProvider::with_transport(
            FmpConfig {
                base_url: "https://fmp.example".to_owned(),
                api_key: "k".to_owned(),
            },
            transport.clone(),
        );
        assert!(provider.quote(&[]).await.is_err());
        assert!(transport.urls.lock().unwrap().is_empty());
    }
}
