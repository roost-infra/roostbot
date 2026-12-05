//! 行情工具的**装配点**（报价 / 日线 / 市场概览）。
//!
//! 三件事，都只做在这一层：
//!
//! 1. **能力门禁**：[`deps`] 决定数据源：配了 `ROOSTBOT_MARKET_BASE_URL` 用
//!    [`ProxyGateway`]；没配且原生 provider 可用（未设
//!    `ROOSTBOT_MARKET_DISABLED=1`）用 [`NativeGateway`]（东方财富）；两者都
//!    没有才回 [`MarketToolsDeps::unavailable`]，`roostbot_finance_tools::with_market_tools`
//!    原样返回 registry —— 模型看不到注定 503 的工具（与 `routes/features.rs`
//!    的 `market` 能力位同一判定）。
//! 2. **薄包装**：[`ProxyGateway`] 把 [`MarketRequest`] 翻成上游路径 + query +
//!    TTL，再走 `market::proxy::forward`；[`NativeGateway`] 直接把同一请求交给
//!    `roostbot_market::MarketProvider`。缓存 / 429 退避 / stale 降级全部复用
//!    下层，这里**不建 reqwest 客户端**、不算任何指标。
//! 3. **错误翻译**：代理层的 [`MarketError`] → [`MarketGatewayError`]（工具层再把
//!    它翻成模型能读懂的 `market_*` 工具错误，见 `roostbot_finance_tools`）。
//!
//! ## 上游路径
//!
//! 只使用 `routes/market_data.rs` 已经转发的路径（不发明）：
//!
//! | 工具 | 上游路径 |
//! |---|---|
//! | `get_quote` | `GET /api/v1/market-data/snapshots/{stocks\|indexes}?symbols=…` |
//! | `get_daily_prices` | `GET /api/v1/market-data/daily/{stocks\|indexes}/{symbol}?from=…&to=…` |
//! | `get_market_overview` | `GET /api/v1/market-data/snapshots/indexes?symbols=…` + `GET /api/v1/market-data/market-status` |
//! | `get_company_overview` | `GET /api/v1/market-data/stocks/{symbol}/overview` + `…/analyst-data` |
//! | `get_earnings` | `GET /api/v1/market-data/stocks/{symbol}/overview` |
//!
//! 上游**没有**涨跌幅榜（movers）与条件筛选（screener）接口，所以那两个工具不做。

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Bytes;
use axum::http::Method;
use roostbot_market::{InstrumentKind, SnapshotKind};
use roostbot_ports::market::{
    MarketGateway, MarketGatewayError, MarketKind, MarketReply, MarketRequest,
};
use serde_json::Value;

use crate::error::market::MarketError;
use crate::market::{Forward, Shape, encode_segment, proxy, ttl};
use crate::state::AppState;

/// 报价批量快照的上游路径（与 `routes/market_data.rs` 一致）。
const SNAPSHOTS_STOCKS: &str = "/api/v1/market-data/snapshots/stocks";
const SNAPSHOTS_INDEXES: &str = "/api/v1/market-data/snapshots/indexes";
/// 市场状态的上游路径。
const MARKET_STATUS: &str = "/api/v1/market-data/market-status";
/// 日线的上游路径前缀。
const DAILY: &str = "/api/v1/market-data/daily";
/// 公司概览的上游路径前缀。
const OVERVIEW: &str = "/api/v1/market-data/stocks";
/// 分析师评级 / 目标价的路径后缀。
const ANALYST_DATA_SUFFIX: &str = "/analyst-data";
/// 读代理层回包的字节上限（日线最多约 500 根，4 MiB 绰绰有余）。
const MAX_REPLY_BYTES: usize = 4 * 1024 * 1024;

/// 行情工具的装配依赖。
///
/// 数据源优先级与 `/market-data/*` 路由一致：
/// 1. 配了 `ROOSTBOT_MARKET_BASE_URL` → [`ProxyGateway`]（原有行为）；
/// 2. 没配且原生 provider 可用 → [`NativeGateway`]（东方财富，无需 key）；
/// 3. 两者都没有（`ROOSTBOT_MARKET_DISABLED=1`）→ 不注册任何行情工具。
#[must_use]
pub fn gateway(state: &AppState) -> Option<Arc<dyn MarketGateway>> {
    if state.settings.market_base_url.is_some() {
        return Some(Arc::new(ProxyGateway {
            state: state.clone(),
        }));
    }
    state.market_provider.as_ref().map(|provider| {
        Arc::new(NativeGateway {
            provider: Arc::clone(provider),
        }) as Arc<dyn MarketGateway>
    })
}

/// 把工具层的"要什么"接到代理层的一次 `forward`。
#[derive(Debug)]
struct ProxyGateway {
    state: AppState,
}

/// 一次上游调用：路径 + query + TTL。
#[derive(Debug)]
struct UpstreamCall {
    path: String,
    query: Option<String>,
    ttl: std::time::Duration,
}

#[async_trait]
impl MarketGateway for ProxyGateway {
    async fn fetch(&self, request: MarketRequest) -> Result<MarketReply, MarketGatewayError> {
        let call = upstream_call(&request);
        let response = proxy::forward(
            &self.state,
            Forward {
                method: Method::GET,
                path: &call.path,
                query: call.query.as_deref(),
                body: None,
                ttl: Some(call.ttl),
                authorization: None,
                shape: Shape::Envelope,
            },
        )
        .await
        .map_err(map_error)?;

        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), MAX_REPLY_BYTES)
            .await
            .map_err(|err| MarketGatewayError::Invalid {
                message: format!("读取代理响应失败：{err}"),
            })?;
        if !status.is_success() {
            // `forward` 只在成功 / 缓存 / 降级时给 200；这里只是防御。
            return Err(MarketGatewayError::Unavailable {
                message: format!("代理层返回 {status}"),
            });
        }
        decode_envelope(&bytes)
    }
}

/// 原生数据源（东方财富）的薄包装：同一套 [`MarketRequest`]，不走 HTTP 代理，
/// 直接调 `roostbot_market`。缓存 / stale / 错误分类由 provider 负责。
#[derive(Debug)]
struct NativeGateway {
    provider: Arc<dyn roostbot_market::MarketProvider>,
}

#[async_trait]
impl MarketGateway for NativeGateway {
    async fn fetch(&self, request: MarketRequest) -> Result<MarketReply, MarketGatewayError> {
        let envelope = match request {
            MarketRequest::Snapshots { kind, symbols } => {
                let kind = match kind {
                    MarketKind::Stocks => SnapshotKind::Stocks,
                    MarketKind::Indexes => SnapshotKind::Indexes,
                };
                self.provider.snapshots(kind, &symbols).await
            }
            MarketRequest::Daily {
                kind,
                symbol,
                from,
                to,
            } => {
                let kind = match kind {
                    MarketKind::Stocks => InstrumentKind::Stock,
                    MarketKind::Indexes => InstrumentKind::Index,
                };
                self.provider
                    .daily_range(kind, &symbol, from.as_deref(), to.as_deref())
                    .await
            }
            MarketRequest::MarketStatus => self.provider.market_status().await,
            MarketRequest::Overview { symbol } => {
                self.provider.overview(InstrumentKind::Stock, &symbol).await
            }
            MarketRequest::AnalystData { symbol } => {
                self.provider
                    .analyst_data(InstrumentKind::Stock, &symbol)
                    .await
            }
        }
        .map_err(map_native_error)?;
        decode_value(&envelope)
    }
}

/// 请求 → 上游路径 / query / TTL。路径与 query 都必须是 `routes/market_data.rs`
/// 里真实存在的形状。
fn upstream_call(request: &MarketRequest) -> UpstreamCall {
    match request {
        MarketRequest::Snapshots { kind, symbols } => UpstreamCall {
            path: match kind {
                MarketKind::Stocks => SNAPSHOTS_STOCKS.to_owned(),
                MarketKind::Indexes => SNAPSHOTS_INDEXES.to_owned(),
            },
            query: Some(format!(
                "symbols={}",
                symbols
                    .iter()
                    .map(|symbol| encode_segment(symbol))
                    .collect::<Vec<_>>()
                    .join(",")
            )),
            // 与 `/snapshots/*` 相同的 TTL：5 秒（同一 tick 内的重复调用打一次上游）。
            ttl: ttl::SNAPSHOT,
        },
        MarketRequest::Daily {
            kind,
            symbol,
            from,
            to,
        } => {
            let mut params = Vec::new();
            if let Some(from) = from {
                params.push(format!("from={from}"));
            }
            if let Some(to) = to {
                params.push(format!("to={to}"));
            }
            UpstreamCall {
                path: format!("{DAILY}/{}/{}", kind.path_segment(), encode_segment(symbol)),
                query: (!params.is_empty()).then(|| params.join("&")),
                ttl: ttl::DAILY,
            }
        }
        MarketRequest::MarketStatus => UpstreamCall {
            path: MARKET_STATUS.to_owned(),
            query: None,
            ttl: ttl::MARKET_STATUS,
        },
        MarketRequest::Overview { symbol } => UpstreamCall {
            path: format!("{OVERVIEW}/{}/overview", encode_segment(symbol)),
            query: None,
            ttl: ttl::FUNDAMENTAL,
        },
        MarketRequest::AnalystData { symbol } => UpstreamCall {
            path: format!("{OVERVIEW}/{}{ANALYST_DATA_SUFFIX}", encode_segment(symbol)),
            query: None,
            ttl: ttl::FUNDAMENTAL,
        },
    }
}

/// 代理层的 `{data, as_of, stale, source}` 信封 → 工具层的 [`MarketReply`]。
///
/// 没有 `as_of` 的响应不算有效数据（`docs/contracts/market-data.md` §2）：
/// 返回 `Invalid` 而不是把空时间交给模型。
fn decode_envelope(bytes: &Bytes) -> Result<MarketReply, MarketGatewayError> {
    let envelope: Value =
        serde_json::from_slice(bytes).map_err(|err| MarketGatewayError::Invalid {
            message: format!("代理响应不是 JSON：{err}"),
        })?;
    decode_value(&envelope)
}

/// 已经解析好的信封 → 工具层 [`MarketReply`]。代理层与原生 provider 共用。
fn decode_value(envelope: &Value) -> Result<MarketReply, MarketGatewayError> {
    let as_of = envelope
        .get("as_of")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if as_of.is_empty() {
        return Err(MarketGatewayError::Invalid {
            message: "代理响应缺少 as_of".to_owned(),
        });
    }
    Ok(MarketReply {
        // 信封已扁平化：`data` 就是整份 body（K 线数组在 `data.data`，
        // 快照在 `data.snapshots`）。工具侧 `bar_rows`/`snapshot_rows`
        // 两种都兼容，不再二次拆包。
        data: envelope.clone(),
        as_of,
        stale: envelope
            .get("stale")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        source: envelope
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("upstream")
            .to_owned(),
    })
}

/// 原生 provider 错误 → 工具层错误。分类与代理层一致：
/// 未知标的是 `Rejected`（404），网络 / 5xx 是 `Unavailable`（可重试），
/// 429 保留 `Retry-After`。
fn map_native_error(err: roostbot_market::MarketError) -> MarketGatewayError {
    match err {
        roostbot_market::MarketError::NotFound { .. } => {
            MarketGatewayError::Rejected { status: 404 }
        }
        roostbot_market::MarketError::Upstream { message, .. } => {
            MarketGatewayError::Unavailable { message }
        }
        roostbot_market::MarketError::RateLimited { retry_after_secs } => {
            MarketGatewayError::RateLimited { retry_after_secs }
        }
        roostbot_market::MarketError::Invalid { message } => {
            MarketGatewayError::Invalid { message }
        }
        roostbot_market::MarketError::Rejected { status } => {
            MarketGatewayError::Rejected { status }
        }
        // 面板接口（overview / analyst-data）没有对应工具，这个分支只是防御：
        // 工具层没有"数据源不提供该接口"的错误位，用消息把 code 说清楚。
        roostbot_market::MarketError::Unavailable { code, message } => {
            MarketGatewayError::Invalid {
                message: format!("数据源不提供该接口（{code}）：{message}"),
            }
        }
        // 组合风险专用（工具层不请求该端点）：防御性归到 Invalid。
        roostbot_market::MarketError::InsufficientHistory { available, minimum } => {
            MarketGatewayError::Invalid {
                message: format!("历史不足：至少需要 {minimum} 个交易日，实际只有 {available} 个"),
            }
        }
    }
}

/// 代理层错误 → 工具层错误（保留"能不能重试"的区别）。
fn map_error(err: MarketError) -> MarketGatewayError {
    match err {
        MarketError::Unconfigured => MarketGatewayError::Unconfigured,
        MarketError::UpstreamUnavailable { message } => MarketGatewayError::Unavailable { message },
        MarketError::UpstreamInvalid { message } => MarketGatewayError::Invalid { message },
        MarketError::RateLimited { retry_after_secs } => {
            MarketGatewayError::RateLimited { retry_after_secs }
        }
        MarketError::UpstreamRejected { status } => MarketGatewayError::Rejected {
            status: status.as_u16(),
        },
        // 数据源没有这个接口（501）：没有可重试语义，按"不可用的响应"上报，
        // 并把稳定 code 留在消息里。工具层目前不会请求这些面板接口。
        MarketError::SourceUnavailable { code, message } => MarketGatewayError::Invalid {
            message: format!("数据源不提供该接口（{code}）：{message}"),
        },
        // 跨模块错误（鉴权 / 存储）：当作上游暂不可用，别把内部错误原文交给模型。
        MarketError::Api(err) => MarketGatewayError::Unavailable {
            message: err.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::Json;
    use axum::Router;
    use axum::extract::{OriginalUri, State};
    use axum::http::StatusCode;
    use axum::response::{IntoResponse, Response};
    use roostbot_agent::tool::{ToolCtx, ToolError, ToolOutput, ToolRegistry};
    use roostbot_core::{Env, RunId, Settings, ThreadId, TurnId};
    use serde_json::json;
    use uuid::Uuid;

    use super::*;
    use crate::state::AppState;

    fn test_settings(market_base_url: Option<&str>, market_disabled: bool) -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir()
                .join(format!("roostbot-market-tools-{}", Uuid::now_v7())),
            market_base_url: market_base_url.map(str::to_owned),
            market_disabled,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn test_state(market_base_url: Option<&str>) -> AppState {
        AppState::builder(test_settings(market_base_url, false), None).build()
    }

    fn test_state_disabled() -> AppState {
        AppState::builder(test_settings(None, true), None).build()
    }

    fn ctx() -> ToolCtx {
        ToolCtx {
            thread_id: ThreadId::now(),
            run_id: RunId::now(),
            call_id: "call-1".to_owned(),
            turn_id: Some(TurnId::now()),
            preapproved: false,
        }
    }

    /// 假上游：按路径回固定 JSON，记录命中次数与请求的 `path?query`。
    #[derive(Clone)]
    struct Fake {
        status: StatusCode,
        bodies: Arc<BTreeMap<String, Value>>,
        hits: Arc<AtomicUsize>,
        targets: Arc<Mutex<Vec<String>>>,
    }

    struct FakeUpstream {
        base_url: String,
        fake: Fake,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for FakeUpstream {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn fake_handler(State(fake): State<Fake>, OriginalUri(uri): OriginalUri) -> Response {
        fake.hits.fetch_add(1, Ordering::SeqCst);
        let target = uri
            .path_and_query()
            .map_or_else(String::new, |target| target.as_str().to_owned());
        fake.targets.lock().expect("假上游锁未被毒化").push(target);
        let body = fake
            .bodies
            .get(uri.path())
            .cloned()
            .unwrap_or_else(|| json!({ "detail": "unknown path" }));
        (fake.status, Json(body)).into_response()
    }

    async fn spawn_upstream(status: StatusCode, bodies: Vec<(&str, Value)>) -> FakeUpstream {
        let fake = Fake {
            status,
            bodies: Arc::new(
                bodies
                    .into_iter()
                    .map(|(path, body)| (path.to_owned(), body))
                    .collect(),
            ),
            hits: Arc::new(AtomicUsize::new(0)),
            targets: Arc::new(Mutex::new(Vec::new())),
        };
        let app = Router::new()
            .fallback(fake_handler)
            .with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定假上游端口");
        let addr = listener.local_addr().expect("读取假上游地址");
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("假上游启动");
        });
        FakeUpstream {
            base_url: format!("http://{addr}"),
            fake,
            task,
        }
    }

    fn registry_for(state: &AppState) -> ToolRegistry {
        roostbot_finance_tools::with_market_tools(
            ToolRegistry::new(),
            gateway(state).map_or_else(
                roostbot_finance_tools::MarketToolsDeps::unavailable,
                roostbot_finance_tools::MarketToolsDeps::enabled,
            ),
        )
    }

    fn content(output: &ToolOutput) -> Value {
        serde_json::from_str(&output.content).expect("工具 content 必须是 JSON")
    }

    fn snapshot_body() -> Value {
        json!({
            "as_of": "2026-11-28T02:30:00.000Z",
            "snapshots": [
                {
                    "symbol": "AAPL",
                    "name": "Apple Inc.",
                    "currency": "USD",
                    "price": 245.10,
                    "change": 1.20,
                    "change_percent": 0.49,
                    "previous_close": 243.90,
                    "volume": 55_000_000,
                    "as_of": 1_764_300_000_000_i64,
                }
            ],
            "count": 1
        })
    }

    fn daily_body() -> Value {
        json!({
            "as_of": "2026-11-28T02:30:00.000Z",
            "symbol": "600519.SH",
            "currency": "CNY",
            "timezone": "Asia/Shanghai",
            "price_treatment": "raw",
            "count": 2,
            "data": [
                { "time": 1_759_276_800_000_i64, "open": 1600.0, "high": 1620.0, "low": 1590.0, "close": 1610.0, "volume": 1_200_000 },
                { "time": 1_759_363_200_000_i64, "open": 1610.0, "high": 1690.0, "low": 1605.0, "close": 1680.5, "volume": 1_500_000 }
            ]
        })
    }

    /// 能力门禁：没有上游、原生也被 `ROOSTBOT_MARKET_DISABLED=1` 关掉 →
    /// 一个行情工具都不注册。
    #[test]
    fn market_tools_are_absent_when_both_sources_are_unavailable() {
        let state = test_state_disabled();
        assert!(gateway(&state).is_none());
        let registry = registry_for(&state);
        assert!(registry.is_empty(), "{:?}", registry.specs());
        for name in roostbot_finance_tools::MARKET_TOOL_NAMES {
            assert!(registry.get(name).is_none(), "{name} 不该出现");
        }
    }

    /// 没有上游但原生 provider 可用（默认）→ 三个行情工具照常注册。
    #[test]
    fn market_tools_are_registered_by_the_native_source() {
        let state = test_state(None);
        assert!(gateway(&state).is_some(), "原生数据源默认启用");
        let registry = registry_for(&state);
        assert_eq!(
            registry.len(),
            roostbot_finance_tools::MARKET_TOOL_NAMES.len()
        );
        for name in roostbot_finance_tools::MARKET_TOOL_NAMES {
            assert!(registry.get(name).is_some(), "{name} 应在原生模式下注册");
        }
    }

    /// 配置了上游（假上游）→ `get_quote` 成功，文本含价格与带时区的时间；
    /// 同一 tick 的两次调用命中代理层缓存，只打一次上游。
    #[tokio::test]
    async fn get_quote_reads_through_the_proxy_and_reuses_the_cache() {
        let upstream =
            spawn_upstream(StatusCode::OK, vec![(SNAPSHOTS_STOCKS, snapshot_body())]).await;
        let state = test_state(Some(&upstream.base_url));
        let registry = registry_for(&state);
        assert_eq!(
            registry.len(),
            roostbot_finance_tools::MARKET_TOOL_NAMES.len(),
            "全部行情 / 公司数据工具都该注册"
        );
        let tool = registry
            .get(roostbot_finance_tools::GET_QUOTE_TOOL)
            .expect("已注册");

        for _ in 0..2 {
            let output = tool
                .call(&ctx(), json!({ "symbols": ["AAPL"] }))
                .await
                .expect("报价成功");
            let content = content(&output);
            let summary = content["summary"].as_str().expect("summary 是文本");
            assert!(summary.contains("245.10 USD"), "{summary}");
            assert!(
                summary.contains("2026-11-28T02:30:00.000Z"),
                "数据时间必须带时区: {summary}"
            );
            assert_eq!(content["artifact"]["type"], "quote");
        }

        assert_eq!(
            upstream.fake.hits.load(Ordering::SeqCst),
            1,
            "5 秒 TTL 内第二次调用必须走缓存"
        );
        assert_eq!(
            upstream
                .fake
                .targets
                .lock()
                .expect("假上游锁未被毒化")
                .as_slice(),
            ["/api/v1/market-data/snapshots/stocks?symbols=AAPL"]
        );
    }

    /// 上游 503 → 工具错误（`market_upstream_unavailable`），不是 HTTP 500。
    #[tokio::test]
    async fn quote_tool_translates_an_upstream_503() {
        let upstream = spawn_upstream(
            StatusCode::SERVICE_UNAVAILABLE,
            vec![(SNAPSHOTS_STOCKS, json!({ "detail": "upstream down" }))],
        )
        .await;
        let state = test_state(Some(&upstream.base_url));
        let tool = registry_for(&state)
            .get(roostbot_finance_tools::GET_QUOTE_TOOL)
            .expect("已注册");

        let err = tool
            .call(&ctx(), json!({ "symbols": ["AAPL"] }))
            .await
            .expect_err("上游 503 必须是工具错误");
        assert!(
            !matches!(err, ToolError::InvalidArgs(_)),
            "不是参数错误: {err:?}"
        );
        let message = err.to_string();
        assert!(message.contains("market_upstream_unavailable"), "{message}");
        assert!(message.contains("稍后重试"), "{message}");
        assert_eq!(upstream.fake.hits.load(Ordering::SeqCst), 1);
    }

    /// 日线：命中 `/daily/stocks/{symbol}` 并原样带上 from/to。
    #[tokio::test]
    async fn daily_tool_uses_the_daily_route_and_range() {
        let upstream = spawn_upstream(
            StatusCode::OK,
            vec![("/api/v1/market-data/daily/stocks/600519.SH", daily_body())],
        )
        .await;
        let state = test_state(Some(&upstream.base_url));
        let tool = registry_for(&state)
            .get(roostbot_finance_tools::GET_DAILY_PRICES_TOOL)
            .expect("已注册");

        let output = tool
            .call(
                &ctx(),
                json!({
                    "symbol": "600519.SH",
                    "start_date": "2025-10-01",
                    "end_date": "2025-10-31",
                }),
            )
            .await
            .expect("日线成功");
        let content = content(&output);
        let summary = content["summary"].as_str().expect("summary 是文本");
        assert!(summary.contains("收 1680.50"), "{summary}");
        assert!(summary.contains("2025-10-01"), "{summary}");
        assert_eq!(
            content["artifact"]["ohlcv"].as_array().map(Vec::len),
            Some(2)
        );
        assert_eq!(
            upstream
                .fake
                .targets
                .lock()
                .expect("假上游锁未被毒化")
                .as_slice(),
            ["/api/v1/market-data/daily/stocks/600519.SH?from=2025-10-01&to=2025-10-31"]
        );
    }

    /// 概览：读指数快照 + 市场状态两条既有路径，不发明新路径。
    #[tokio::test]
    async fn overview_tool_reads_index_snapshots_and_market_status() {
        let upstream = spawn_upstream(
            StatusCode::OK,
            vec![
                (
                    SNAPSHOTS_INDEXES,
                    json!({
                        "as_of": "2026-11-28T02:30:00.000Z",
                        "snapshots": [
                            { "symbol": "GSPC", "name": "S&P 500", "price": 6845.20, "change": -12.40, "change_percent": -0.18 }
                        ],
                        "count": 1
                    }),
                ),
                (
                    MARKET_STATUS,
                    json!({
                        "as_of": "2026-11-28T02:30:00.000Z",
                        "market": "open",
                        "afterHours": false,
                        "earlyHours": false,
                        "serverTime": "2026-11-28T02:30:05.000Z",
                    }),
                ),
            ],
        )
        .await;
        let state = test_state(Some(&upstream.base_url));
        let tool = registry_for(&state)
            .get(roostbot_finance_tools::GET_MARKET_OVERVIEW_TOOL)
            .expect("已注册");

        let output = tool.call(&ctx(), json!({})).await.expect("概览成功");
        let content = content(&output);
        let summary = content["summary"].as_str().expect("summary 是文本");
        assert!(summary.contains("市场状态：open"), "{summary}");
        assert!(summary.contains("GSPC"), "{summary}");
        assert_eq!(content["artifact"]["type"], "market_overview");

        let targets = upstream
            .fake
            .targets
            .lock()
            .expect("假上游锁未被毒化")
            .clone();
        assert_eq!(
            targets,
            [
                "/api/v1/market-data/snapshots/indexes?symbols=GSPC,IXIC,DJI,RUT,VIX".to_owned(),
                "/api/v1/market-data/market-status".to_owned(),
            ],
            "只走已实现的两条路径"
        );
    }
}
