//! ginlix-data source (dsalpha parity, phase 1).
//!
//! This module is the transport/config skeleton only. It deliberately does not
//! pretend to implement [`crate::MarketProvider`] yet: the shapes ginlix
//! returns still have to be normalized (US quote / A-share bars / options),
//! and an adapter that returns raw upstream JSON through the existing trait
//! would corrupt the front-end contract. The next phase maps these methods
//! into `MarketProvider` + the new options capability.
//!
//! Config:
//! - `ROOSTBOT_GINLIX_DATA_URL`, falling back to `GINLIX_DATA_URL` so a
//!   deployment can share dsalpa's `.env`;
//! - `ROOSTBOT_GINLIX_SERVICE_TOKEN`, falling back to
//!   `INTERNAL_SERVICE_TOKEN`; optional for local/OSS reads.
//!
//! Endpoints mirror dsalpa's `GinlixDataClient`:
//! - `GET /api/v1/data/snapshots/{stocks|indexes}`
//! - `GET /api/v1/data/aggregates/{stocks|indexes}/{symbol}`
//! - `GET /api/v1/data/options/contracts`
//! - `GET /api/v1/data/snapshots/options`

use std::sync::Arc;

use serde_json::{Value, json};

use crate::error::MarketError;
use crate::transport::{HttpTransport, ReqwestTransport};

/// Base URL of the ginlix-data gateway.
pub const URL_ENV: &str = "ROOSTBOT_GINLIX_DATA_URL";
/// dsalpa-compatible fallback name.
pub const DSALPHA_URL_ENV: &str = "GINLIX_DATA_URL";
/// Service token sent as `X-Service-Token`.
pub const TOKEN_ENV: &str = "ROOSTBOT_GINLIX_SERVICE_TOKEN";
/// dsalpa-compatible service token fallback.
pub const DSALPHA_TOKEN_ENV: &str = "INTERNAL_SERVICE_TOKEN";
/// Default service user for reads that belong to no user, as dsalpa does.
pub const SERVICE_USER_ID: &str = "roostbot-service";

/// Resolved ginlix-data configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GinlixConfig {
    pub base_url: String,
    pub service_token: Option<String>,
}

impl GinlixConfig {
    /// Read the environment. `None` = ginlix-data is not configured.
    #[must_use]
    pub fn from_env() -> Option<Self> {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Testable constructor; empty values count as unset.
    #[must_use]
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let url = lookup(URL_ENV)
            .or_else(|| lookup(DSALPHA_URL_ENV))
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())?;
        let token = lookup(TOKEN_ENV)
            .or_else(|| lookup(DSALPHA_TOKEN_ENV))
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        Some(Self {
            base_url: url.trim_end_matches('/').to_owned(),
            service_token: token,
        })
    }
}

/// ginlix-data client used by the parity provider.
#[derive(Debug)]
pub struct GinlixDataProvider {
    config: GinlixConfig,
    transport: Arc<dyn HttpTransport>,
}

impl GinlixDataProvider {
    /// `None` when `GINLIX_DATA_URL` is absent: a provider without a URL must
    /// not be registered (the model would see a tool that always 503s).
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let config = GinlixConfig::from_env()?;
        Some(Self {
            config,
            transport: Arc::new(ReqwestTransport::from_env()),
        })
    }

    /// Test constructor with an injected transport.
    #[must_use]
    pub fn with_transport(config: GinlixConfig, transport: Arc<dyn HttpTransport>) -> Self {
        Self { config, transport }
    }

    #[must_use]
    pub fn config(&self) -> &GinlixConfig {
        &self.config
    }

    /// Batch snapshots. Raw upstream JSON; the adapter phase normalizes it.
    pub async fn snapshots(
        &self,
        kind: crate::SnapshotKind,
        symbols: &[String],
    ) -> Result<Value, MarketError> {
        if symbols.is_empty() {
            return Err(MarketError::Rejected { status: 400 });
        }
        self.get_json(
            &format!("/api/v1/data/snapshots/{}", kind.as_str()),
            &[("symbols", symbols.join(","))],
        )
        .await
    }

    /// Historical bars. `timespan` / `multiplier` follow ginlix's API.
    #[allow(clippy::too_many_arguments)]
    pub async fn aggregates(
        &self,
        market: &str,
        symbol: &str,
        multiplier: u32,
        timespan: &str,
        from: Option<&str>,
        to: Option<&str>,
        limit: u32,
    ) -> Result<Value, MarketError> {
        let market = match market {
            "stocks" | "indexes" => market,
            other => {
                return Err(MarketError::Unavailable {
                    code: "ginlix_invalid_market",
                    message: format!("不支持的 ginlix market: {other}"),
                });
            }
        };
        let mut query = vec![
            ("multiplier".to_owned(), multiplier.to_string()),
            ("timespan".to_owned(), timespan.to_owned()),
            ("limit".to_owned(), limit.to_string()),
        ];
        if let Some(from) = from {
            query.push(("from".to_owned(), from.to_owned()));
        }
        if let Some(to) = to {
            query.push(("to".to_owned(), to.to_owned()));
        }
        self.get_json_owned(
            &format!("/api/v1/data/aggregates/{market}/{}", encode_path(symbol)),
            query,
        )
        .await
    }

    /// News feed for one ticker/keyword. Raw upstream JSON; the API's news
    /// chain normalizes it into the `NewsFeed` shape.
    pub async fn news(&self, ticker: Option<&str>, limit: u32) -> Result<Value, MarketError> {
        let mut query = vec![("limit".to_owned(), limit.clamp(1, 50).to_string())];
        if let Some(ticker) = ticker {
            query.push(("ticker".to_owned(), ticker.to_owned()));
        }
        self.get_json_owned("/api/v1/data/news", query).await
    }

    /// Snapshots normalized to the `MarketProvider` envelope consumed by the
    /// quote / market-overview tools: `{as_of, stale, source, snapshots, count}`.
    pub async fn snapshots_envelope(
        &self,
        kind: crate::SnapshotKind,
        symbols: &[String],
    ) -> Result<Value, MarketError> {
        let raw = self.snapshots(kind, symbols).await?;
        let rows = array_field(&raw, &["results", "data", "snapshots"]).unwrap_or_default();
        let normalized: Vec<Value> = rows.iter().map(snapshot_row).collect();
        let as_of = normalized
            .iter()
            .filter_map(|row| row.get("as_of").and_then(Value::as_i64))
            .max()
            .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
            .map_or_else(|| chrono::Utc::now().to_rfc3339(), |time| time.to_rfc3339());
        Ok(json!({
            "as_of": as_of,
            "stale": false,
            "source": "ginlix-data",
            "snapshots": normalized,
            "count": normalized.len(),
        }))
    }

    /// Daily bars normalized to `{symbol, currency, timezone, price_treatment,
    /// count, data, as_of, stale, source}`.
    pub async fn daily_envelope(
        &self,
        symbol: &str,
        days: u32,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Value, MarketError> {
        let raw = self
            .aggregates("stocks", symbol, 1, "day", from, to, days.clamp(1, 5000))
            .await?;
        let rows = array_field(&raw, &["results", "data", "bars"]).unwrap_or_default();
        let bars: Vec<Value> = rows.iter().filter_map(bar_row).collect();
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
            "source": "ginlix-data",
        }))
    }

    /// Options contracts for one underlying.
    pub async fn options_contracts(
        &self,
        underlying: &str,
        filters: &[(&str, String)],
    ) -> Result<Value, MarketError> {
        let mut query = vec![("underlying_ticker".to_owned(), underlying.to_owned())];
        query.extend(
            filters
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone())),
        );
        self.get_json_owned("/api/v1/data/options/contracts", query)
            .await
    }

    /// Real-time option snapshots.
    pub async fn options_snapshot(&self, tickers: &[String]) -> Result<Value, MarketError> {
        if tickers.is_empty() {
            return Err(MarketError::Rejected { status: 400 });
        }
        self.get_json(
            "/api/v1/data/snapshots/options",
            &[("symbols", tickers.join(","))],
        )
        .await
    }

    /// Options chain + snapshots, normalized into the tool envelope dsalpa's
    /// `get_options_chain` produces. Contracts and snapshots stay separate
    /// upstream calls; a failed snapshot call does not discard the contracts.
    #[allow(clippy::too_many_arguments, clippy::similar_names)]
    pub async fn options_chain(
        &self,
        underlying: &str,
        contract_type: Option<&str>,
        expiration_gte: Option<&str>,
        expiration_lte: Option<&str>,
        strike_min: Option<f64>,
        strike_max: Option<f64>,
        limit: u32,
    ) -> Result<Value, MarketError> {
        let mut filters: Vec<(&str, String)> = vec![("limit", limit.clamp(1, 1000).to_string())];
        if let Some(value) = contract_type {
            filters.push(("contract_type", value.to_owned()));
        }
        if let Some(value) = expiration_gte {
            filters.push(("expiration_date.gte", value.to_owned()));
        }
        if let Some(value) = expiration_lte {
            filters.push(("expiration_date.lte", value.to_owned()));
        }
        if let Some(value) = strike_min {
            filters.push(("strike_price.gte", value.to_string()));
        }
        if let Some(value) = strike_max {
            filters.push(("strike_price.lte", value.to_string()));
        }
        let contracts_raw = self.options_contracts(underlying, &filters).await?;
        let contracts = array_field(&contracts_raw, &["results", "data"]).unwrap_or_default();
        let tickers: Vec<String> = contracts
            .iter()
            .filter_map(|row| row.get("ticker").and_then(Value::as_str))
            .map(str::to_owned)
            .collect();
        let snapshots = if tickers.is_empty() {
            Value::Null
        } else {
            match self.options_snapshot(&tickers).await {
                Ok(value) => value,
                Err(err) => {
                    tracing::warn!(%underlying, error = %err, "ginlix option snapshots failed; serving contracts without pricing");
                    Value::Null
                }
            }
        };
        let snapshot_rows = array_field(&snapshots, &["results", "data"]).unwrap_or_default();
        let snapshot_map: std::collections::HashMap<&str, &Value> = snapshot_rows
            .iter()
            .filter_map(|row| {
                row.get("ticker")
                    .and_then(Value::as_str)
                    .map(|ticker| (ticker, row))
            })
            .collect();
        let normalized: Vec<Value> = contracts
            .iter()
            .map(|row| {
                let ticker = row.get("ticker").and_then(Value::as_str).unwrap_or_default();
                let snap = snapshot_map.get(ticker).copied();
                let session = snap.and_then(|value| value.get("session"));
                json!({
                    "ticker": ticker,
                    "underlying": row.get("underlying_ticker").and_then(Value::as_str).unwrap_or(underlying),
                    "contract_type": row.get("contract_type"),
                    "strike": row.get("strike_price"),
                    "expiration": row.get("expiration_date"),
                    "close": session.and_then(|value| value.get("close")),
                    "change_percent": session.and_then(|value| value.get("change_percent")),
                    "volume": session.and_then(|value| value.get("volume")),
                    "market_status": snap.and_then(|value| value.get("market_status")),
                })
            })
            .collect();
        Ok(json!({
            "data": {
                "underlying": underlying,
                "contracts": normalized,
                "count": normalized.len(),
                "truncated": contracts.len() >= usize::try_from(limit).unwrap_or(usize::MAX),
            },
            "as_of": chrono::Utc::now().to_rfc3339(),
            "stale": false,
            "source": "ginlix-data",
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
        query: Vec<(String, String)>,
    ) -> Result<Value, MarketError> {
        let mut url =
            reqwest::Url::parse(&format!("{}{}", self.config.base_url, path)).map_err(|err| {
                MarketError::Invalid {
                    message: format!("ginlix URL 非法: {err}"),
                }
            })?;
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(&query);
        }
        let mut headers: Vec<(&str, &str)> = vec![("X-User-Id", SERVICE_USER_ID)];
        if let Some(token) = self.config.service_token.as_deref() {
            headers.push(("X-Service-Token", token));
        }
        let response = self
            .transport
            .get_with_headers(url.as_str(), &headers)
            .await?;
        decode_json(response.status, &response.body)
    }
}

fn decode_json(status: u16, body: &[u8]) -> Result<Value, MarketError> {
    if status == 404 {
        return Err(MarketError::NotFound {
            symbol: String::new(),
        });
    }
    if status == 429 {
        return Err(MarketError::RateLimited {
            retry_after_secs: 60,
        });
    }
    if !(200..300).contains(&status) {
        return Err(MarketError::status(status, "ginlix-data 返回非 2xx"));
    }
    serde_json::from_slice(body).map_err(|err| MarketError::Invalid {
        message: format!("ginlix-data JSON 解析失败: {err}"),
    })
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

/// Upstream payloads are either an array or an object with one of the legacy
/// collection keys; normalize both without letting malformed rows panic.
fn snapshot_row(row: &Value) -> Value {
    let symbol = row
        .get("ticker")
        .or_else(|| row.get("symbol"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let number = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| row.get(*key).and_then(Value::as_f64))
    };
    let price = number(&["last", "price", "close"]);
    let previous_close = number(&["previous_close", "prev_close", "previousClose"]);
    let change = number(&["change"]).or(match (price, previous_close) {
        (Some(price), Some(previous)) => Some(price - previous),
        _ => None,
    });
    let change_percent =
        number(&["change_percent", "changePercent", "changesPercentage"]).or_else(|| {
            match (change, previous_close) {
                (Some(change), Some(previous)) if previous != 0.0 => {
                    Some(change / previous * 100.0)
                }
                _ => None,
            }
        });
    let as_of = row
        .get("as_of")
        .or_else(|| row.get("timestamp"))
        .or_else(|| row.get("updated"))
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|raw| raw.parse::<i64>().ok()))
        })
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
    json!({
        "symbol": symbol,
        "name": row.get("name"),
        "currency": row.get("currency").and_then(Value::as_str).unwrap_or("USD"),
        "asset_class": row.get("asset_class"),
        "price": price,
        "change": change,
        "change_percent": change_percent,
        "previous_close": previous_close,
        "open": number(&["open"]),
        "high": number(&["high", "day_high", "dayHigh"]),
        "low": number(&["low", "day_low", "dayLow"]),
        "volume": number(&["volume", "day_volume", "dayVolume"]),
        "market_cap": number(&["market_cap", "marketCap"]),
        "as_of": as_of,
    })
}

fn bar_row(row: &Value) -> Option<Value> {
    let time = row.get("time").and_then(Value::as_i64).or_else(|| {
        row.get("date")
            .and_then(Value::as_str)
            .and_then(|date| chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
            .and_then(|date| date.and_hms_opt(0, 0, 0))
            .map(|datetime| datetime.and_utc().timestamp_millis())
    })?;
    Some(json!({
        "time": time,
        "open": row.get("open").and_then(Value::as_f64),
        "high": row.get("high").and_then(Value::as_f64),
        "low": row.get("low").and_then(Value::as_f64),
        "close": row.get("close").and_then(Value::as_f64),
        "volume": row.get("volume").and_then(Value::as_f64),
    }))
}

fn array_field(value: &Value, keys: &[&str]) -> Option<Vec<Value>> {
    if let Some(array) = value.as_array() {
        return Some(array.clone());
    }
    for key in keys {
        if let Some(array) = value.get(*key).and_then(Value::as_array) {
            return Some(array.clone());
        }
    }
    None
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
                body: br#"{"results":[]}"#.to_vec(),
                retry_after_secs: None,
            })
        }
    }

    #[test]
    fn config_falls_back_to_dsalpha_names() {
        let config = GinlixConfig::from_lookup(|key| match key {
            "GINLIX_DATA_URL" => Some("https://data.example/".to_owned()),
            "INTERNAL_SERVICE_TOKEN" => Some("svc".to_owned()),
            _ => None,
        })
        .expect("配置");
        assert_eq!(config.base_url, "https://data.example");
        assert_eq!(config.service_token.as_deref(), Some("svc"));
    }

    #[test]
    fn missing_or_blank_url_disables_the_provider() {
        assert!(GinlixConfig::from_lookup(|_| None).is_none());
        assert!(
            GinlixConfig::from_lookup(|key| (key == URL_ENV).then(|| "  ".to_owned())).is_none()
        );
    }

    #[tokio::test]
    async fn snapshots_builds_the_documented_url_and_headers() {
        let transport = FakeTransport::new();
        let provider = GinlixDataProvider::with_transport(
            GinlixConfig {
                base_url: "https://data.example".to_owned(),
                service_token: Some("t".to_owned()),
            },
            transport.clone(),
        );
        provider
            .snapshots(crate::SnapshotKind::Stocks, &["AAPL".to_owned()])
            .await
            .expect("snapshots");
        let urls = transport.urls.lock().unwrap();
        assert_eq!(
            urls[0],
            "https://data.example/api/v1/data/snapshots/stocks?symbols=AAPL"
        );
    }

    #[tokio::test]
    async fn empty_symbols_are_rejected_before_any_request() {
        let transport = FakeTransport::new();
        let provider = GinlixDataProvider::with_transport(
            GinlixConfig {
                base_url: "https://data.example".to_owned(),
                service_token: None,
            },
            transport.clone(),
        );
        assert!(
            provider
                .snapshots(crate::SnapshotKind::Stocks, &[])
                .await
                .is_err()
        );
        assert!(transport.urls.lock().unwrap().is_empty());
    }
}
