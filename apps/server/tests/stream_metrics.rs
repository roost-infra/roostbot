//! 流式指标：跑一个**真实回合**（假流式模型，离网），断言指标确实被记录。
//!
//! 覆盖两件事：
//! 1. 正常流式回合：帧数 / 字符数 / 首包 / 间隔 / 吞吐都从真实链路采到；
//! 2. 模型失败回合：指标仍然记录（失败回合也要能回答"慢在哪"）。
//!
//! 口径的纯计算部分在 `roostbot-api` 的模块单测里（构造时间序列，不依赖时钟）；
//! 这里只验证接线：`spawn_run` → sink / writer / 模型装饰器 → hub 暂存。

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_agent::model::{
    Model, ModelError, ModelRequest, ModelResponse, PieceSink, StreamPiece,
};
use roostbot_api::catalog::FixedModelFactory;
use roostbot_api::stream_metrics::StreamMetrics;
use roostbot_api::{Admission, AppState, ModelCatalog, router};
use roostbot_core::{Env, RunId, Settings};
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: &str = "Bearer alice-token";
/// 每片之间的间隔：让"首包 vs 间隔 vs 吞吐"三者能被区分开。
const PIECE_INTERVAL: Duration = Duration::from_millis(15);
const PIECES: [&str; 5] = ["你", "好", "，", "世", "界"];

/// 抓 `roostbot::stream_metrics` 的日志：测试里断言，`--nocapture` 下还能打出真实样例。
static CAPTURED_LOG: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();

#[derive(Debug, Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("锁未被毒化").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// 只放行指标日志（别的日志静音，避免淹没测试输出）；进程内只装一次。
fn install_log_capture() -> Arc<Mutex<Vec<u8>>> {
    CAPTURED_LOG
        .get_or_init(|| {
            let buffer = Arc::new(Mutex::new(Vec::new()));
            let subscriber = tracing_subscriber::fmt()
                .with_ansi(false)
                .with_env_filter(tracing_subscriber::EnvFilter::new(
                    "off,roostbot::stream_metrics=info",
                ))
                .with_writer(Capture(Arc::clone(&buffer)))
                .finish();
            tracing::subscriber::set_global_default(subscriber).expect("安装日志捕获");
            buffer
        })
        .clone()
}

fn settings(data_dir: std::path::PathBuf) -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        market_base_url: None,
        market_disabled: false,
        data_dir,
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        integrations: roostbot_core::IntegrationSettings::default(),
    }
}

struct Harness {
    app: Router,
    state: AppState,
    _dir: tempfile::TempDir,
}

impl Harness {
    fn with_model(model: Arc<dyn Model>) -> Self {
        let dir = tempfile::tempdir().expect("建临时 data_dir");
        let state = AppState::builder(settings(dir.path().to_path_buf()), None)
            .with_admission(Admission::with_limit(8))
            .with_catalog(Arc::new(ModelCatalog::dev_echo()))
            .with_model_factory(Arc::new(FixedModelFactory::new(model)))
            .build();
        Self {
            app: router(state.clone()),
            state,
            _dir: dir,
        }
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let body = body.map(|json| json.to_string().into_bytes());
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, token);
        if body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let response: Response = self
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
        let headers = response.headers().clone();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读响应体")
            .to_bytes()
            .to_vec();
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|err| {
                panic!(
                    "响应体必须是 JSON: {err}；body={}",
                    String::from_utf8_lossy(&bytes)
                )
            })
        };
        (status, headers, json)
    }

    /// 建线程并起一个回合，返回 `run_id`。
    async fn start_turn(&self, token: &str) -> RunId {
        let (status, _, thread) = self
            .send(
                "POST",
                "/api/v1/threads",
                token,
                Some(json!({ "title": "指标" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "建线程失败: {thread}");
        let thread_id = thread["id"].as_str().expect("线程必须有 id");

        let (status, _, body) = self
            .send(
                "POST",
                &format!("/api/v1/threads/{thread_id}/messages"),
                token,
                Some(json!({ "message": "hi" })),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "起回合失败: {body}");
        body["run_id"]
            .as_str()
            .expect("202 必须带 run_id")
            .parse::<RunId>()
            .expect("run_id 是合法 UUID")
    }

    /// 等回合结束、指标进 hub（`retire_later` 不影响指标保留）。
    async fn wait_metrics(&self, run_id: RunId) -> StreamMetrics {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(metrics) = self.state.runs.stream_metrics(run_id) {
                return metrics;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "5s 内回合没有记录流式指标"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

/// 逐片吐字的假模型：每片之间 sleep，让帧时间有可观测的间隔。
#[derive(Debug)]
struct PieceModel;

#[async_trait]
impl Model for PieceModel {
    async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        Ok(ModelResponse {
            text: Some(PIECES.concat()),
            ..ModelResponse::default()
        })
    }

    async fn stream(
        &self,
        _request: &ModelRequest,
        sink: PieceSink<'_>,
    ) -> Result<ModelResponse, ModelError> {
        for piece in PIECES {
            tokio::time::sleep(PIECE_INTERVAL).await;
            sink(StreamPiece::Text(piece.to_owned()));
        }
        Ok(ModelResponse {
            text: Some(PIECES.concat()),
            ..ModelResponse::default()
        })
    }
}

/// 直接失败的假模型：失败回合也必须留下指标。
#[derive(Debug)]
struct FailingModel;

#[async_trait]
impl Model for FailingModel {
    async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        Err(ModelError::Refused("拒绝".to_owned()))
    }

    async fn stream(
        &self,
        _request: &ModelRequest,
        _sink: PieceSink<'_>,
    ) -> Result<ModelResponse, ModelError> {
        Err(ModelError::Refused("拒绝".to_owned()))
    }
}

#[tokio::test]
async fn streaming_turn_records_frame_metrics() {
    let captured = install_log_capture();
    let harness = Harness::with_model(Arc::new(PieceModel));
    let run_id = harness.start_turn(ALICE).await;
    let metrics = harness.wait_metrics(run_id).await;

    assert_eq!(metrics.chunks, 5, "五片正文 = 五个 delta: {metrics:?}");
    assert_eq!(metrics.chars, 5, "按字符计（不是字节）: {metrics:?}");
    let ttft = metrics.ttft_ms.expect("有正文增量就必须有 ttft");
    assert!(ttft >= 5, "首片前等了 15ms，ttft 不应接近 0: {metrics:?}");
    assert!(
        metrics.first_frame_ms <= ttft,
        "第一帧（turn_started）必须不晚于首个 delta: {metrics:?}"
    );
    assert!(
        metrics.chunk_gap_p50_ms >= 5,
        "片间隔应接近 15ms: {metrics:?}"
    );
    assert!(
        metrics.chunk_gap_p95_ms >= metrics.chunk_gap_p50_ms,
        "p95 不可能小于 p50: {metrics:?}"
    );
    assert!(
        metrics.chars_per_sec > 0.0 && metrics.chars_per_sec.is_finite(),
        "生成速率必须为正且有限: {metrics:?}"
    );
    assert!(metrics.total_ms >= ttft, "总时长必须覆盖首包: {metrics:?}");
    assert!(metrics.model_ms > 0, "模型调用计时不能是 0: {metrics:?}");

    // 日志是这一批的交付物：真实回合必须留下一条字段齐全的 `stream_metrics`。
    let log = captured.lock().expect("锁未被毒化").clone();
    let log = String::from_utf8(log).expect("UTF-8");
    let line = log
        .lines()
        .find(|line| line.contains("stream_metrics") && line.contains("chunks=5"))
        .unwrap_or_else(|| panic!("没有捕获到本回合的指标日志: {log}"));
    println!("STREAM_METRICS_LOG: {line}");
    for field in [
        "first_frame_ms=",
        "ttft_ms=",
        "model_ms=",
        "tool_ms=",
        "persist_ms=",
        "chunks=",
        "chars=",
        "chars_per_sec=",
        "chunk_gap_p50_ms=",
        "chunk_gap_p95_ms=",
        "total_ms=",
    ] {
        assert!(line.contains(field), "日志缺字段 {field}: {line}");
    }
}

#[tokio::test]
async fn failed_turn_still_records_metrics() {
    let harness = Harness::with_model(Arc::new(FailingModel));
    let run_id = harness.start_turn(ALICE).await;
    let metrics = harness.wait_metrics(run_id).await;

    // 失败回合没有正文增量：ttft 必须是 None（不伪造 0），但首帧/总时长仍然可测。
    assert_eq!(metrics.ttft_ms, None);
    assert_eq!(metrics.chunks, 0);
    assert_eq!(metrics.chars, 0);
    assert_eq!(metrics.chunk_gap_p50_ms, 0);
    assert!(
        metrics.total_ms >= metrics.first_frame_ms,
        "总时长必须覆盖首帧: {metrics:?}"
    );
    assert!(metrics.chars_per_sec.is_finite());
}
