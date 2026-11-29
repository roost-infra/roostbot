//! 每日市场洞察契约测试（#202）：`/api/v1/insights/{today,generate,{id}}`。
//!
//! 全部离网：内存 store + 固定模型工厂 + 假行情 provider。
//! 覆盖验收点：
//! - generate 生成的 user 消息带持仓 / 自选 / 行情（runtime context）；
//! - 同一天重复 generate 复用同一行、模型只调一次（幂等键）；
//! - today 只回卡片、detail 回 content / sources；
//! - 别人的洞察读不到（404）；
//! - 模型失败 → 502 + 明确 `detail.code`，不是空 JSON；下一次 generate 可重试。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use roostbot_agent::message::Message;
use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse, Usage};
use roostbot_api::AppState;
use roostbot_api::catalog::{FixedModelFactory, ModelCatalog};
use roostbot_core::{Env, Settings};
use roostbot_market::{
    BarsQuery, InstrumentKind, MarketError as ProviderError, MarketProvider, ProviderHealth,
    SnapshotKind,
};
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: &str = "Bearer alice";
const BOB: &str = "Bearer bob";

// ------------------------------------------------------------ 假模型

/// 记录请求次数与最后一次请求；可按开关返回失败。
#[derive(Debug, Default)]
struct ScriptedModel {
    calls: AtomicUsize,
    fail: AtomicBool,
    last: Mutex<Option<ModelRequest>>,
}

impl ScriptedModel {
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn set_fail(&self, fail: bool) {
        self.fail.store(fail, Ordering::SeqCst);
    }

    fn last_prompt(&self) -> String {
        self.last
            .lock()
            .expect("请求锁未被毒化")
            .as_ref()
            .and_then(|request| request.messages.first())
            .map(|message: &Message| message.content.clone())
            .unwrap_or_default()
    }
}

#[async_trait]
impl Model for ScriptedModel {
    async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.last.lock().expect("请求锁未被毒化") = Some(request.clone());
        if self.fail.load(Ordering::SeqCst) {
            return Err(ModelError::Upstream("假装模型挂了".to_owned()));
        }
        let text = json!({
            "headline": "半导体领涨，关注持仓表现",
            "summary": "你的持仓 AAPL 与自选 MSFT 今日走势分化，半导体板块偏强。",
            "topics": [
                {"text": "半导体", "trend": "up"},
                {"text": "利率", "trend": "down"}
            ],
            "content": [
                {"title": "持仓", "body": "AAPL 现价 200，日内 +1.5%。"}
            ],
            "sources": [{"url": "https://example.com/quote", "title": "行情"}]
        })
        .to_string();
        Ok(ModelResponse {
            text: Some(text),
            usage: Usage::default(),
            ..ModelResponse::default()
        })
    }
}

// ------------------------------------------------------------ 假行情

#[derive(Debug, Default)]
struct FakeMarket {
    symbols: Mutex<Vec<String>>,
}

fn unavailable() -> ProviderError {
    ProviderError::Unavailable {
        code: "test_unavailable",
        message: "假 provider 不提供".to_owned(),
    }
}

#[async_trait]
impl MarketProvider for FakeMarket {
    async fn market_status(&self) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn snapshots(
        &self,
        _kind: SnapshotKind,
        symbols: &[String],
    ) -> Result<Value, ProviderError> {
        *self.symbols.lock().expect("symbols 锁未被毒化") = symbols.to_vec();
        let rows: Vec<Value> = symbols
            .iter()
            .map(|symbol| {
                json!({
                    "symbol": symbol,
                    "name": format!("{symbol} Inc."),
                    "price": 200.0,
                    "change_percent": 1.5,
                    "previous_close": 197.0,
                    "currency": "USD",
                    "as_of_iso": "2026-11-29T14:30:00-05:00",
                })
            })
            .collect();
        Ok(json!({
            "as_of": "2026-11-29T19:30:00Z",
            "snapshots": rows,
            "count": symbols.len(),
            "stale": false,
            "source": "fake",
        }))
    }

    async fn intraday(
        &self,
        _kind: InstrumentKind,
        _symbol: &str,
        _interval: &str,
    ) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn daily(
        &self,
        _kind: InstrumentKind,
        _symbol: &str,
        _days: u32,
    ) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn bars(&self, _instrument: &str, _query: &BarsQuery) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn details(
        &self,
        _kind: InstrumentKind,
        _symbol: &str,
        _limit: u32,
    ) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn search(&self, _query: &str, _limit: usize) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn daily_range(
        &self,
        _kind: InstrumentKind,
        _symbol: &str,
        _from: Option<&str>,
        _to: Option<&str>,
    ) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn names(&self, _symbols: &[String]) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    fn health(&self) -> ProviderHealth {
        ProviderHealth::default()
    }

    async fn overview(&self, _kind: InstrumentKind, _symbol: &str) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn analyst_data(
        &self,
        _kind: InstrumentKind,
        _symbol: &str,
    ) -> Result<Value, ProviderError> {
        Err(unavailable())
    }

    async fn earnings_calendar(
        &self,
        _from: Option<&str>,
        _to: Option<&str>,
    ) -> Result<Value, ProviderError> {
        Err(unavailable())
    }
}

// ------------------------------------------------------------ Harness

struct Harness {
    app: axum::Router,
    model: Arc<ScriptedModel>,
    market: Arc<FakeMarket>,
    _dir: tempfile::TempDir,
}

fn test_settings(dir: &std::path::Path) -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        data_dir: dir.to_path_buf(),
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
    }
}

fn harness(fail_model: bool) -> Harness {
    let dir = tempfile::tempdir().expect("建临时 data_dir");
    let model = Arc::new(ScriptedModel::default());
    model.set_fail(fail_model);
    let market = Arc::new(FakeMarket::default());
    let state = AppState::builder(test_settings(dir.path()), None)
        .with_catalog(Arc::new(ModelCatalog::dev_echo()))
        .with_model_factory(Arc::new(FixedModelFactory::new(model.clone())))
        .with_market_provider(market.clone())
        .build();
    Harness {
        app: roostbot_api::router(state),
        model,
        market,
        _dir: dir,
    }
}

impl Harness {
    async fn send(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let body = body.map(|value| value.to_string());
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, token);
        if body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let response = self
            .app
            .clone()
            .oneshot(
                builder
                    .body(body.map_or_else(Body::empty, Body::from))
                    .expect("构造请求"),
            )
            .await
            .expect("路由不应 panic");
        let status = response.status();
        // 契约：所有响应都是 JSON（成功与错误同形）。
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读响应体")
            .to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            assert!(
                content_type.starts_with("application/json"),
                "响应必须是 JSON（Content-Type={content_type}）"
            );
            serde_json::from_slice(&bytes).expect("响应必须是 JSON")
        };
        (status, value)
    }

    async fn seed_context(&self, token: &str) {
        let (status, _) = self
            .send(
                "POST",
                "/api/v1/users/me/portfolio",
                token,
                Some(json!({
                    "symbol": "AAPL",
                    "shares": 10.0,
                    "cost_basis": 180.0,
                    "currency": "USD",
                })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED);

        let (status, watchlist) = self
            .send(
                "POST",
                "/api/v1/users/me/watchlists",
                token,
                Some(json!({ "name": "核心自选" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "建自选失败: {watchlist}");
        let watchlist_id = watchlist["id"].as_str().expect("自选 id").to_owned();
        let (status, item) = self
            .send(
                "POST",
                &format!("/api/v1/users/me/watchlists/{watchlist_id}/items"),
                token,
                Some(json!({ "symbol": "MSFT" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "加自选条目失败: {item}");
    }
}

// ------------------------------------------------------------ tests

#[tokio::test]
async fn generate_uses_runtime_context_and_reuses_today_cache() {
    let harness = harness(false);
    harness.seed_context(ALICE).await;

    let (status, first) = harness
        .send("POST", "/api/v1/insights/generate", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "生成失败: {first}");
    let insight_id = first["market_insight_id"]
        .as_str()
        .expect("返回 market_insight_id")
        .to_owned();
    assert_eq!(first["status"], "completed");
    assert_eq!(first["headline"], "半导体领涨，关注持仓表现");
    assert_eq!(first["content"][0]["title"], "持仓");
    assert_eq!(harness.model.calls(), 1);

    // 生成请求里必须带持仓、自选与行情数字（#188 runtime context 的形状）。
    let prompt = harness.model.last_prompt();
    assert!(prompt.contains("<runtime_context>"), "prompt={prompt}");
    assert!(prompt.contains("AAPL"), "prompt={prompt}");
    assert!(prompt.contains("MSFT"), "prompt={prompt}");
    assert!(prompt.contains("200.0"), "prompt={prompt}");
    let fetched = harness.market.symbols.lock().expect("symbols 锁").clone();
    assert_eq!(fetched, vec!["AAPL".to_owned(), "MSFT".to_owned()]);

    // today 只回卡片（不含 content / sources）。
    let (status, today) = harness
        .send("GET", "/api/v1/insights/today", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(today["count"], 1);
    assert_eq!(today["insights"][0]["market_insight_id"], insight_id);
    assert!(today["insights"][0].get("content").is_none());

    // detail 回全文。
    let (status, detail) = harness
        .send(
            "GET",
            &format!("/api/v1/insights/{insight_id}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["sources"][0]["url"], "https://example.com/quote");
    assert_eq!(detail["content"][0]["body"], "AAPL 现价 200，日内 +1.5%。");

    // 同一天第二次 generate：同一行、模型不再调用。
    let (status, second) = harness
        .send("POST", "/api/v1/insights/generate", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["market_insight_id"], insight_id);
    assert_eq!(harness.model.calls(), 1, "缓存命中不应再调模型");
}

#[tokio::test]
async fn insights_are_scoped_to_the_owner() {
    let harness = harness(false);
    let (status, insight) = harness
        .send("POST", "/api/v1/insights/generate", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let insight_id = insight["market_insight_id"]
        .as_str()
        .expect("id")
        .to_owned();

    let (status, body) = harness
        .send("GET", &format!("/api/v1/insights/{insight_id}"), BOB, None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"]["code"], "insight_not_found");

    let (status, today) = harness
        .send("GET", "/api/v1/insights/today", BOB, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(today["count"], 0);
    assert!(today["insights"].as_array().is_some_and(Vec::is_empty));
}

#[tokio::test]
async fn model_failure_is_explicit_and_retryable() {
    let harness = harness(true);
    let (status, body) = harness
        .send("POST", "/api/v1/insights/generate", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(body["detail"]["code"], "insight_generation_failed");
    assert!(
        body["detail"]["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "失败必须是明确错误: {body}"
    );
    assert!(body.get("headline").is_none(), "不能返回空洞察: {body}");
    assert_eq!(harness.model.calls(), 1);

    // 失败行可以被下一次 generate 接管重试（仍然不算重复烧钱：每次失败都要重试）。
    harness.model.set_fail(false);
    let (status, retried) = harness
        .send("POST", "/api/v1/insights/generate", ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK, "重试失败: {retried}");
    assert_eq!(retried["status"], "completed");
    assert_eq!(harness.model.calls(), 2);
}
