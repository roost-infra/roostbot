//! Data-source-backed tools that do not fit the legacy `MarketRequest` enum:
//! options chain (ginlix-data) and company screener (FMP).
//!
//! The providers are constructed lazily from the environment and shared across
//! turns. A missing URL/key means the tool is not registered at all, so the
//! model never sees a tool that can only return a configuration error.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use roostbot_agent::tool::ToolRegistry;
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolSpec};
use roostbot_market::fmp::FmpProvider;
use roostbot_market::ginlix::GinlixDataProvider;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

pub const GET_OPTIONS_CHAIN_TOOL: &str = "get_options_chain";
pub const SCREEN_STOCKS_TOOL: &str = "screen_stocks";

pub(crate) fn ginlix_provider() -> Option<Arc<GinlixDataProvider>> {
    static PROVIDER: OnceLock<Option<Arc<GinlixDataProvider>>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| GinlixDataProvider::from_env().map(Arc::new))
        .clone()
}

pub(crate) fn fmp_provider() -> Option<Arc<FmpProvider>> {
    static PROVIDER: OnceLock<Option<Arc<FmpProvider>>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| FmpProvider::from_env().map(Arc::new))
        .clone()
}

/// Register only the tools whose source is configured. Call after the market
/// tools so a deployment without ginlix/FMP keeps exactly its old surface.
pub(crate) fn attach(registry: ToolRegistry) -> ToolRegistry {
    if let Some(provider) = ginlix_provider() {
        registry.register(Arc::new(GetOptionsChain { provider }));
    }
    if let Some(provider) = fmp_provider() {
        registry.register(Arc::new(ScreenStocks { provider }));
    }
    registry
}

pub(crate) fn yfinance_provider() -> Arc<roostbot_market::yfinance::YfinanceProvider> {
    static PROVIDER: OnceLock<Arc<roostbot_market::yfinance::YfinanceProvider>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| Arc::new(roostbot_market::yfinance::YfinanceProvider::from_env()))
        .clone()
}

fn output(value: Value, preview: impl Into<String>) -> ToolOutput {
    ToolOutput {
        content: value.to_string(),
        preview: preview.into(),
        events: Vec::new(),
        artifact: Some(value),
    }
}

// ------------------------------------------------------------ get_options_chain

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetOptionsChainArgs {
    /// Underlying ticker, e.g. `AAPL` / `TSLA`. US-listed options only.
    pub underlying: String,
    /// `call` or `put`; omit for both.
    #[serde(default)]
    pub contract_type: Option<String>,
    /// Minimum expiration `YYYY-MM-DD`.
    #[serde(default)]
    pub expiration_date_gte: Option<String>,
    /// Maximum expiration `YYYY-MM-DD`.
    #[serde(default)]
    pub expiration_date_lte: Option<String>,
    #[serde(default)]
    pub strike_min: Option<f64>,
    #[serde(default)]
    pub strike_max: Option<f64>,
    /// Max contracts (default 20, clamped to 1000).
    #[serde(default = "default_options_limit")]
    pub limit: u32,
}

fn default_options_limit() -> u32 {
    20
}

#[derive(Debug)]
struct GetOptionsChain {
    provider: Arc<GinlixDataProvider>,
}

#[async_trait]
impl Tool for GetOptionsChain {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<GetOptionsChainArgs>(
            GET_OPTIONS_CHAIN_TOOL,
            "查询美股期权合约链：按 underlying、call/put、到期日区间、行权价区间筛选，\
             并用实时 snapshot 补上 close / 涨跌幅 / volume。只支持美股期权。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let args: GetOptionsChainArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let underlying = args.underlying.trim().to_ascii_uppercase();
        if underlying.is_empty() {
            return Err(ToolError::InvalidArgs("underlying 不能为空".to_owned()));
        }
        let contract_type = args.contract_type.as_deref().map(str::trim);
        if !matches!(contract_type, None | Some("call" | "put")) {
            return Err(ToolError::InvalidArgs(
                "contract_type 只能是 call 或 put".to_owned(),
            ));
        }
        let value = self
            .provider
            .options_chain(
                &underlying,
                contract_type,
                args.expiration_date_gte.as_deref(),
                args.expiration_date_lte.as_deref(),
                args.strike_min,
                args.strike_max,
                args.limit,
            )
            .await
            .map_err(|err| ToolError::Failed(err.to_string()))?;
        let count = value
            .get("data")
            .and_then(|data| data.get("count"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Ok(output(
            value,
            format!("{underlying} 期权链：{count} 份合约（ginlix-data）"),
        ))
    }
}

// --------------------------------------------------------------- screen_stocks

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ScreenStocksArgs {
    #[serde(default)]
    pub market_cap_more_than: Option<f64>,
    #[serde(default)]
    pub market_cap_lower_than: Option<f64>,
    #[serde(default)]
    pub price_more_than: Option<f64>,
    #[serde(default)]
    pub price_lower_than: Option<f64>,
    #[serde(default)]
    pub volume_more_than: Option<f64>,
    #[serde(default)]
    pub volume_lower_than: Option<f64>,
    #[serde(default)]
    pub beta_more_than: Option<f64>,
    #[serde(default)]
    pub beta_lower_than: Option<f64>,
    #[serde(default)]
    pub dividend_more_than: Option<f64>,
    #[serde(default)]
    pub dividend_lower_than: Option<f64>,
    #[serde(default)]
    pub sector: Option<String>,
    #[serde(default)]
    pub industry: Option<String>,
    #[serde(default)]
    pub exchange: Option<String>,
    #[serde(default)]
    pub country: Option<String>,
    #[serde(default)]
    pub is_etf: Option<bool>,
    #[serde(default)]
    pub is_fund: Option<bool>,
    #[serde(default)]
    pub is_actively_trading: Option<bool>,
    #[serde(default = "default_screen_limit")]
    pub limit: u32,
}

fn default_screen_limit() -> u32 {
    50
}

#[derive(Debug)]
struct ScreenStocks {
    provider: Arc<FmpProvider>,
}

#[async_trait]
impl Tool for ScreenStocks {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ScreenStocksArgs>(
            SCREEN_STOCKS_TOOL,
            "通过 FMP company screener 按市值 / 价格 / 成交量 / beta / 股息 / 行业 / \
             交易所 / 国家筛选股票。阈值使用每个 listing 自己的货币；默认排除 ETF/fund，\
             除非 is_etf / is_fund 显式为 true。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let args: ScreenStocksArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let mut filters: Vec<(&str, String)> = Vec::new();
        let mut push_num = |key: &'static str, value: Option<f64>| {
            if let Some(value) = value {
                filters.push((key, value.to_string()));
            }
        };
        push_num("marketCapMoreThan", args.market_cap_more_than);
        push_num("marketCapLowerThan", args.market_cap_lower_than);
        push_num("priceMoreThan", args.price_more_than);
        push_num("priceLowerThan", args.price_lower_than);
        push_num("volumeMoreThan", args.volume_more_than);
        push_num("volumeLowerThan", args.volume_lower_than);
        push_num("betaMoreThan", args.beta_more_than);
        push_num("betaLowerThan", args.beta_lower_than);
        push_num("dividendMoreThan", args.dividend_more_than);
        push_num("dividendLowerThan", args.dividend_lower_than);
        for (key, value) in [
            ("sector", args.sector),
            ("industry", args.industry),
            ("exchange", args.exchange),
            ("country", args.country),
        ] {
            if let Some(value) = value
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
            {
                filters.push((key, value));
            }
        }
        for (key, value) in [
            ("isEtf", args.is_etf),
            ("isFund", args.is_fund),
            ("isActivelyTrading", args.is_actively_trading),
        ] {
            if let Some(value) = value {
                filters.push((key, value.to_string()));
            }
        }
        filters.push(("limit", args.limit.clamp(1, 100).to_string()));
        let value = self
            .provider
            .screen_stocks(&filters)
            .await
            .map_err(|err| ToolError::Failed(err.to_string()))?;
        let count = value
            .get("data")
            .and_then(|data| data.get("count"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        Ok(output(value, format!("FMP 筛选结果：{count} 只")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_market::error::MarketError;
    use roostbot_market::transport::{HttpResponse, HttpTransport};
    use std::sync::Mutex;

    #[derive(Debug)]
    struct Fake {
        urls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl HttpTransport for Fake {
        async fn get(&self, url: &str) -> Result<HttpResponse, MarketError> {
            self.urls.lock().unwrap().push(url.to_owned());
            let body = if url.contains("options/contracts") {
                br#"{"results":[{"ticker":"O:AAPL","contract_type":"call","strike_price":200.0,"expiration_date":"2026-01-16"}]}"#.to_vec()
            } else if url.contains("snapshots/options") {
                br#"{"results":[{"ticker":"O:AAPL","session":{"close":5.0,"change_percent":2.0,"volume":10}}]}"#.to_vec()
            } else {
                br#"[{"symbol":"AAPL","companyName":"Apple","price":200.0,"marketCap":3000000000000}]"#.to_vec()
            };
            Ok(HttpResponse {
                status: 200,
                body,
                retry_after_secs: None,
            })
        }
    }

    #[tokio::test]
    async fn options_normalization_merges_snapshots() {
        let fake = Arc::new(Fake {
            urls: Mutex::new(Vec::new()),
        });
        let provider = Arc::new(GinlixDataProvider::with_transport(
            roostbot_market::ginlix::GinlixConfig {
                base_url: "https://g".to_owned(),
                service_token: None,
            },
            fake.clone(),
        ));
        let value = provider
            .options_chain("AAPL", Some("call"), None, None, None, None, 20)
            .await
            .unwrap();
        let contract = &value["data"]["contracts"][0];
        assert_eq!(contract["ticker"], "O:AAPL");
        assert_eq!(contract["close"], 5.0);
        assert_eq!(contract["change_percent"], 2.0);
    }

    #[tokio::test]
    async fn screener_normalization_maps_fields() {
        let fake = Arc::new(Fake {
            urls: Mutex::new(Vec::new()),
        });
        let provider = Arc::new(FmpProvider::with_transport(
            roostbot_market::fmp::FmpConfig {
                base_url: "https://f".to_owned(),
                api_key: "k".to_owned(),
            },
            fake.clone(),
        ));
        let value = provider
            .screen_stocks(&[("marketCapMoreThan", "1000000000".to_owned())])
            .await
            .unwrap();
        assert_eq!(value["data"]["results"][0]["symbol"], "AAPL");
        assert_eq!(
            value["data"]["results"][0]["market_cap"],
            3_000_000_000_000.0_f64
        );
    }
}
