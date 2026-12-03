//! Capability routing across the native chain and the dsalpa parity sources.
//!
//! US quote / daily requests try ginlix-data, then FMP, then fall back to the
//! existing EastMoney/Tencent/Sina chain. Everything else delegates to that
//! chain unchanged. A provider without its env is simply skipped; when neither
//! ginlix nor FMP is configured this is the old provider by another name.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::error::MarketError;
use crate::fmp::FmpProvider;
use crate::ginlix::GinlixDataProvider;
use crate::{
    BarsQuery, InstrumentKind, MarketProvider, ProviderHealth, RankField, RankOrder, SectorKind,
    SnapshotKind, UnusualKind,
};

/// Routes US quotes/daily through the parity sources, delegating the rest.
pub struct RoutedMarketProvider {
    native: Arc<dyn MarketProvider>,
    ginlix: Option<GinlixDataProvider>,
    fmp: Option<FmpProvider>,
    yfinance: Option<crate::yfinance::YfinanceProvider>,
}

impl fmt::Debug for RoutedMarketProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RoutedMarketProvider")
            .field("ginlix", &self.ginlix.is_some())
            .field("fmp", &self.fmp.is_some())
            .field("yfinance", &self.yfinance.is_some())
            .finish_non_exhaustive()
    }
}

impl RoutedMarketProvider {
    #[must_use]
    pub fn new(
        native: Arc<dyn MarketProvider>,
        ginlix: Option<GinlixDataProvider>,
        fmp: Option<FmpProvider>,
        yfinance: Option<crate::yfinance::YfinanceProvider>,
    ) -> Self {
        Self {
            native,
            ginlix,
            fmp,
            yfinance,
        }
    }

    /// Build from env; absent keys leave the corresponding source out.
    #[must_use]
    pub fn from_env(native: Arc<dyn MarketProvider>) -> Self {
        Self::new(
            native,
            GinlixDataProvider::from_env(),
            FmpProvider::from_env(),
            Some(crate::yfinance::YfinanceProvider::from_env()),
        )
    }

    #[must_use]
    pub fn has_parity_sources(&self) -> bool {
        self.ginlix.is_some() || self.fmp.is_some() || self.yfinance.is_some()
    }

    #[allow(clippy::case_sensitive_file_extension_comparisons)]
    fn uses_parity(symbol: &str) -> bool {
        let upper = symbol.trim().to_ascii_uppercase();
        !(upper.ends_with(".SH")
            || upper.ends_with(".SZ")
            || upper.ends_with(".BJ")
            || upper.ends_with(".HK"))
    }
}

#[async_trait]
impl MarketProvider for RoutedMarketProvider {
    async fn market_status(&self) -> Result<Value, MarketError> {
        self.native.market_status().await
    }

    async fn snapshots(
        &self,
        kind: SnapshotKind,
        symbols: &[String],
    ) -> Result<Value, MarketError> {
        if symbols.iter().all(|symbol| Self::uses_parity(symbol)) {
            if let Some(provider) = &self.ginlix {
                match provider.snapshots_envelope(kind, symbols).await {
                    Ok(value) => return Ok(value),
                    Err(err) => {
                        tracing::debug!(error = %err, "ginlix snapshots failed; trying next source");
                    }
                }
            }
            if let Some(provider) = &self.fmp {
                match provider.snapshots_envelope(symbols).await {
                    Ok(value) => return Ok(value),
                    Err(err) => {
                        tracing::debug!(error = %err, "FMP snapshots failed; falling back to native");
                    }
                }
            }
        }
        self.native.snapshots(kind, symbols).await
    }

    async fn intraday(
        &self,
        kind: InstrumentKind,
        symbol: &str,
        interval: &str,
    ) -> Result<Value, MarketError> {
        self.native.intraday(kind, symbol, interval).await
    }

    async fn daily(
        &self,
        kind: InstrumentKind,
        symbol: &str,
        days: u32,
    ) -> Result<Value, MarketError> {
        if Self::uses_parity(symbol) {
            if let Some(provider) = &self.ginlix {
                match provider.daily_envelope(symbol, days, None, None).await {
                    Ok(value) => return Ok(value),
                    Err(err) => {
                        tracing::debug!(error = %err, "ginlix daily failed; trying next source");
                    }
                }
            }
            if let Some(provider) = &self.fmp {
                match provider.daily_envelope(symbol, days, None, None).await {
                    Ok(value) => return Ok(value),
                    Err(err) => {
                        tracing::debug!(error = %err, "FMP daily failed; falling back to native");
                    }
                }
            }
        }
        self.native.daily(kind, symbol, days).await
    }

    async fn bars(&self, instrument: &str, query: &BarsQuery) -> Result<Value, MarketError> {
        self.native.bars(instrument, query).await
    }

    async fn details(
        &self,
        kind: InstrumentKind,
        symbol: &str,
        limit: u32,
    ) -> Result<Value, MarketError> {
        self.native.details(kind, symbol, limit).await
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Value, MarketError> {
        self.native.search(query, limit).await
    }

    async fn daily_range(
        &self,
        kind: InstrumentKind,
        symbol: &str,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Value, MarketError> {
        if Self::uses_parity(symbol) {
            if let Some(provider) = &self.ginlix {
                match provider.daily_envelope(symbol, 500, from, to).await {
                    Ok(value) => return Ok(value),
                    Err(err) => {
                        tracing::debug!(error = %err, "ginlix daily_range failed; trying next source");
                    }
                }
            }
            if let Some(provider) = &self.fmp {
                match provider.daily_envelope(symbol, 500, from, to).await {
                    Ok(value) => return Ok(value),
                    Err(err) => {
                        tracing::debug!(error = %err, "FMP daily_range failed; falling back to native");
                    }
                }
            }
        }
        self.native.daily_range(kind, symbol, from, to).await
    }

    async fn names(&self, symbols: &[String]) -> Result<Value, MarketError> {
        self.native.names(symbols).await
    }

    fn health(&self) -> ProviderHealth {
        self.native.health()
    }

    async fn overview(&self, kind: InstrumentKind, symbol: &str) -> Result<Value, MarketError> {
        self.native.overview(kind, symbol).await
    }

    async fn analyst_data(&self, kind: InstrumentKind, symbol: &str) -> Result<Value, MarketError> {
        self.native.analyst_data(kind, symbol).await
    }

    async fn earnings_calendar(
        &self,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Value, MarketError> {
        self.native.earnings_calendar(from, to).await
    }

    async fn ashare_breadth(&self) -> Result<Value, MarketError> {
        self.native.ashare_breadth().await
    }

    async fn ashare_rank(
        &self,
        field: RankField,
        order: RankOrder,
        limit: usize,
    ) -> Result<Value, MarketError> {
        self.native.ashare_rank(field, order, limit).await
    }

    async fn ashare_sectors(&self, kind: SectorKind, limit: usize) -> Result<Value, MarketError> {
        self.native.ashare_sectors(kind, limit).await
    }

    async fn ashare_volume_surge(&self, days: u32, limit: usize) -> Result<Value, MarketError> {
        self.native.ashare_volume_surge(days, limit).await
    }

    async fn ashare_limit_pools(&self, kind: crate::LimitPoolKind) -> Result<Value, MarketError> {
        self.native.ashare_limit_pools(kind).await
    }

    async fn ashare_yesterday_limit_up_pool(&self) -> Result<Value, MarketError> {
        self.native.ashare_yesterday_limit_up_pool().await
    }

    async fn ashare_unusual(
        &self,
        kinds: &[UnusualKind],
        limit: usize,
    ) -> Result<Value, MarketError> {
        self.native.ashare_unusual(kinds, limit).await
    }

    async fn ashare_combo_risk(
        &self,
        symbols: &[String],
        weights: &[f64],
        days: u32,
        benchmark: &str,
    ) -> Result<Value, MarketError> {
        self.native
            .ashare_combo_risk(symbols, weights, days, benchmark)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{HttpResponse, HttpTransport};
    use serde_json::json;
    use std::sync::Mutex;

    #[derive(Debug)]
    struct Native;

    #[async_trait]
    impl MarketProvider for Native {
        async fn market_status(&self) -> Result<Value, MarketError> {
            Ok(json!({"native":true}))
        }
        async fn snapshots(&self, _: SnapshotKind, _: &[String]) -> Result<Value, MarketError> {
            Ok(json!({"native":true}))
        }
        async fn intraday(
            &self,
            _: InstrumentKind,
            _: &str,
            _: &str,
        ) -> Result<Value, MarketError> {
            Ok(json!({}))
        }
        async fn daily(&self, _: InstrumentKind, _: &str, _: u32) -> Result<Value, MarketError> {
            Ok(json!({"native":true}))
        }
        async fn bars(&self, _: &str, _: &BarsQuery) -> Result<Value, MarketError> {
            Ok(json!({}))
        }
        async fn details(&self, _: InstrumentKind, _: &str, _: u32) -> Result<Value, MarketError> {
            Ok(json!({}))
        }
        async fn search(&self, _: &str, _: usize) -> Result<Value, MarketError> {
            Ok(json!({}))
        }
        async fn daily_range(
            &self,
            _: InstrumentKind,
            _: &str,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<Value, MarketError> {
            Ok(json!({"native":true}))
        }
        async fn names(&self, _: &[String]) -> Result<Value, MarketError> {
            Ok(json!({}))
        }
        fn health(&self) -> ProviderHealth {
            ProviderHealth::default()
        }
        async fn overview(&self, _: InstrumentKind, _: &str) -> Result<Value, MarketError> {
            Ok(json!({}))
        }
        async fn analyst_data(&self, _: InstrumentKind, _: &str) -> Result<Value, MarketError> {
            Ok(json!({}))
        }
        async fn earnings_calendar(
            &self,
            _: Option<&str>,
            _: Option<&str>,
        ) -> Result<Value, MarketError> {
            Ok(json!({}))
        }
    }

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
                body: br#"{"results":[{"ticker":"AAPL","last":200.0}]}"#.to_vec(),
                retry_after_secs: None,
            })
        }
    }

    #[tokio::test]
    async fn us_snapshots_use_ginlix_before_native() {
        let fake = Arc::new(Fake {
            urls: Mutex::new(Vec::new()),
        });
        let ginlix = GinlixDataProvider::with_transport(
            crate::ginlix::GinlixConfig {
                base_url: "https://g".to_owned(),
                service_token: None,
            },
            fake,
        );
        let routed = RoutedMarketProvider::new(Arc::new(Native), Some(ginlix), None, None);
        let value = routed
            .snapshots(SnapshotKind::Stocks, &["AAPL".to_owned()])
            .await
            .unwrap();
        assert_eq!(value["source"], "ginlix-data");
        assert_eq!(value["snapshots"][0]["symbol"], "AAPL");
    }

    #[tokio::test]
    async fn a_share_snapshots_stay_on_native() {
        let routed = RoutedMarketProvider::new(Arc::new(Native), None, None, None);
        let value = routed
            .snapshots(SnapshotKind::Stocks, &["600519.SH".to_owned()])
            .await
            .unwrap();
        assert_eq!(value["native"], true);
    }
}
