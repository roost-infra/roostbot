//! issue #187 / ADR 0031：模型 fallback 链的 HTTP 契约。
//!
//! 覆盖：
//! - 主模型可重试失败（429）→ 自动切到链上的下一个模型，回合**成功**；
//! - SSE 上有 `event: model_fallback`，帧里带 `from_model` / `to_model` /
//!   `attempts_on_from`，且排在 `turn_completed` 之前；
//! - `turn_completed.usage` 记下**实际服务**的模型与降级次数（观测要求）；
//! - 整条链都失败 → 失败语义与引入降级前完全一致（`event: retry` +
//!   `turn_completed` 带 `recovery: "retry"`）；
//! - 清单校验：`fallbacks` 指向不存在的 key → 加载即报错（启动失败）。
//!
//! 全部离网：`AppState::builder(..., None)` 落到内存存储，模型是假实现。

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse, RetryReason};
use roostbot_api::catalog::{ModelFactory, ResolvedModel};
use roostbot_api::{AppState, ModelCatalog};
use roostbot_core::{Env, Settings, ThreadId};
use serde_json::json;
use tower::ServiceExt;

const OWNER: &str = "fallback-owner-token";

/// 两条模型的清单：`primary` 的降级链指向 `backup`，两家都在 local（不需要密钥）。
const CATALOG: &str = r#"
{
  "default": "primary",
  "models": [
    {"key":"primary","display_name":"Primary","provider":"local","model_id":"primary",
     "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[],
     "fallbacks":["backup"]},
    {"key":"backup","display_name":"Backup","provider":"local","model_id":"backup",
     "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
  ],
  "providers": {"local": {"base_url": "http://localhost:0", "api_key_env": "UNUSED"}}
}
"#;

fn settings(tag: &str) -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
        data_dir: std::env::temp_dir().join(format!("roostbot-fallback-{tag}-{}", ThreadId::now())),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
    }
}

/// 永远 429：模拟主模型额度用尽。
#[derive(Debug)]
struct RateLimitedModel;

#[async_trait]
impl Model for RateLimitedModel {
    async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        Err(ModelError::upstream(
            RetryReason::RateLimit,
            "429: 额度用尽",
        ))
    }
}

/// 永远 5xx：模拟整条链都挂了。
#[derive(Debug)]
struct ServerErrorModel;

#[async_trait]
impl Model for ServerErrorModel {
    async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        Err(ModelError::upstream(RetryReason::Server, "503: 上游不可用"))
    }
}

/// 正常回一句。
#[derive(Debug)]
struct TextModel;

#[async_trait]
impl Model for TextModel {
    async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        Ok(ModelResponse {
            text: Some("兜底回合完成".to_owned()),
            ..ModelResponse::default()
        })
    }
}

/// 按 catalog key 分派模型：这是"主模型挂、候选活着"的最小装配。
#[derive(Debug)]
struct ChainFactory {
    models: HashMap<String, Arc<dyn Model>>,
}

impl ChainFactory {
    fn new(primary: Arc<dyn Model>, backup: Arc<dyn Model>) -> Self {
        Self {
            models: HashMap::from([
                ("primary".to_owned(), primary),
                ("backup".to_owned(), backup),
            ]),
        }
    }
}

impl ModelFactory for ChainFactory {
    fn build(&self, resolved: &ResolvedModel) -> Result<Arc<dyn Model>, ModelError> {
        self.models
            .get(&resolved.key)
            .cloned()
            .ok_or_else(|| ModelError::Config(format!("测试没有为 {} 准备模型", resolved.key)))
    }
}

struct Harness {
    app: axum::Router,
}

impl Harness {
    fn new(tag: &str, primary: Arc<dyn Model>, backup: Arc<dyn Model>) -> Self {
        let catalog = Arc::new(ModelCatalog::from_json(CATALOG).expect("测试清单合法"));
        let state = AppState::builder(settings(tag), None)
            .with_catalog(catalog)
            .with_model_factory(Arc::new(ChainFactory::new(primary, backup)))
            .build();
        Self {
            app: roostbot_api::router(state),
        }
    }

    /// 发一条消息（顺带建线程），返回 (thread_id, run_id)。
    async fn send(&self, prompt: &str) -> (ThreadId, String) {
        let thread = ThreadId::now();
        let response: Response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/api/v1/threads/{thread}/messages"))
                    .header(header::AUTHORIZATION, format!("Bearer {OWNER}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "message": prompt }).to_string()))
                    .expect("构造请求"),
            )
            .await
            .expect("路由不应 panic");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let location = response
            .headers()
            .get(header::CONTENT_LOCATION)
            .expect("必须有 Content-Location")
            .to_str()
            .expect("Location 是 ASCII")
            .to_owned();
        let run_id = location.rsplit('/').next().expect("run_id").to_owned();
        (thread, run_id)
    }

    /// 读该 run 的完整 SSE（`turn_completed` 之后服务端自然收流）。
    async fn stream(&self, thread: ThreadId, run_id: &str) -> String {
        let stream: Response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/threads/{thread}/events?run_id={run_id}"))
                    .header(header::AUTHORIZATION, format!("Bearer {OWNER}"))
                    .body(Body::empty())
                    .expect("构造请求"),
            )
            .await
            .expect("路由不应 panic");
        assert_eq!(stream.status(), StatusCode::OK);
        String::from_utf8_lossy(
            &stream
                .into_body()
                .collect()
                .await
                .expect("读 SSE")
                .to_bytes(),
        )
        .to_string()
    }
}

/// 主模型 429 → 切 fallback → 回合成功，且降级事实同时出现在帧与 usage 里。
#[tokio::test]
async fn fallback_frame_and_usage_record_the_switch() {
    let harness = Harness::new("ok", Arc::new(RateLimitedModel), Arc::new(TextModel));
    let (thread, run_id) = harness.send("写报告").await;
    let text = harness.stream(thread, &run_id).await;

    assert!(
        text.contains("event: model_fallback"),
        "缺少 model_fallback 帧: {text}"
    );
    // 字段名照前端 `ModelFallbackEvent`（apps/web/src/types/sse.ts）逐字对齐。
    assert!(text.contains(r#""from_model":"primary""#), "{text}");
    assert!(text.contains(r#""to_model":"backup""#), "{text}");
    assert!(
        text.contains(r#""from_is_primary":true"#),
        "首次降级要标 from_is_primary"
    );
    assert!(
        text.contains(r#""attempts_on_from":4"#),
        "首次 + 3 次退避重试 = 4 次尝试: {text}"
    );
    // 降级发生在 turn_completed 之前（否则前端拿到终态就关流了）。
    let fallback_at = text.find("event: model_fallback").expect("有降级帧");
    let completed_at = text
        .find("event: turn_completed")
        .expect("有 turn_completed");
    assert!(fallback_at < completed_at, "降级帧必须在终态之前");

    // 回合成功。
    let completed = &text[completed_at..];
    assert!(
        completed.contains(r#""status":"completed""#),
        "降级之后回合应成功: {completed}"
    );
    assert!(
        !completed.contains(r#""recovery""#),
        "降级成功不是失败，终态不该带 recovery: {completed}"
    );
    // 观测要求（issue #187）：usage 记录实际服务的模型与降级次数。
    assert!(
        completed.contains(r#""model":"backup""#),
        "usage.model 应是真正出活的模型: {completed}"
    );
    assert!(
        completed.contains(r#""fallbacks":1"#),
        "usage.fallbacks 应记 1 次: {completed}"
    );
}

/// 整条链都失败：`retry` 帧与 `recovery` 语义与引入降级前逐字一致。
#[tokio::test]
async fn whole_chain_failing_keeps_the_retry_contract() {
    let harness = Harness::new(
        "fail",
        Arc::new(RateLimitedModel),
        Arc::new(ServerErrorModel),
    );
    let (thread, run_id) = harness.send("写报告").await;
    let text = harness.stream(thread, &run_id).await;

    // 降级确实发生过（主模型 → 候选）。
    assert!(
        text.contains("event: model_fallback"),
        "缺 model_fallback: {text}"
    );
    // 但终态仍是失败 + retry 帧（不回归）。
    assert!(text.contains("event: retry"), "缺少 retry 帧: {text}");
    let retry_at = text.find("event: retry").expect("有 retry");
    let completed_at = text
        .find("event: turn_completed")
        .expect("有 turn_completed");
    assert!(retry_at < completed_at, "retry 必须在 turn_completed 之前");
    let completed = &text[completed_at..];
    assert!(
        completed.contains(r#""status":"failed""#),
        "整条链失败 → failed: {completed}"
    );
    assert!(
        completed.contains(r#""recovery":"retry""#),
        "failed + 可重试 → recovery:retry: {completed}"
    );
}

/// 清单校验（issue #187 验收第 4 条）：`fallbacks` 指向不存在的 key → 加载即失败。
///
/// 这条链只会在主模型 429 的那一刻才被走到，等到那时运维早已不在现场，所以它必须
/// 在**启动**时报错——`apps/server` 用 `ModelCatalog::load_strict()`，坏清单直接
/// `bail!`。这里断言同一套校验在目录层就拒绝。
#[test]
fn dangling_fallback_key_is_rejected_at_load_time() {
    let dangling = r#"
    {
      "default": "primary",
      "models": [
        {"key":"primary","display_name":"Primary","provider":"local","model_id":"primary",
         "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[],
         "fallbacks":["no-such-model"]}
      ],
      "providers": {"local": {"base_url": "http://localhost:0", "api_key_env": "UNUSED"}}
    }
    "#;
    let err = ModelCatalog::from_json(dangling).expect_err("坏链必须被拒");
    let message = err.to_string();
    assert!(
        message.contains("no-such-model"),
        "错误信息要点名那个 key: {message}"
    );
}
