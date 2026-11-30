//! 假 Console：真实 HTTP 服务器，校验 HMAC 头、请求体与错误映射。
//!
//! 每个测试在 `127.0.0.1:0` 起一个 axum 服务，不碰外网、不改进程环境。
//! 签名校验在测试里独立重算（不复用客户端的签名器），Go 向量见 `src/sign.rs`。

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use hmac::{Hmac, KeyInit, Mac};
use roostbot_billing::{
    ConsoleClient, ConsoleConfig, ConsoleError, IDEMPOTENCY_HEADER, LeaseRequest, ModelUsage,
    NONCE_HEADER, ReleaseRequest, RunReleaseRequest, SERVICE_HEADER, SIGNATURE_HEADER,
    SandboxResources, SandboxUsageRequest, TIMESTAMP_HEADER, USER_ID_HEADER, ValidateRequest,
    run_release_key, sandbox_usage_key,
};
use sha2::{Digest, Sha256};

const SERVICE: &str = "roostbot";
const SECRET: &str = "test-secret";
/// 线上部署前缀：基地址是 `https://www.roostbots.com/console-api`。
const PREFIX: &str = "/console-api";

/// 假 Console 收到的一次请求。
#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    path: String,
    headers: HeaderMap,
    body: Vec<u8>,
}

struct Reply {
    status: StatusCode,
    body: String,
    retry_after: Option<u64>,
}

#[derive(Clone)]
struct FakeState {
    reply: Arc<Reply>,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

async fn handler(State(state): State<FakeState>, request: Request<Body>) -> Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, 1 << 20)
        .await
        .unwrap_or_default();
    state.requests.lock().unwrap().push(Recorded {
        method: parts.method.as_str().to_owned(),
        path: parts.uri.path().to_owned(),
        headers: parts.headers,
        body: body.to_vec(),
    });

    let mut response = (state.reply.status, state.reply.body.clone()).into_response();
    response
        .headers_mut()
        .insert("content-type", HeaderValue::from_static("application/json"));
    if let Some(seconds) = state.reply.retry_after {
        response.headers_mut().insert(
            "retry-after",
            HeaderValue::from_str(&seconds.to_string()).expect("秒数是合法 HeaderValue"),
        );
    }
    response
}

/// 一个绑定随机端口的假 Console；drop 时停掉服务。
struct FakeConsole {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Recorded>>>,
    task: tokio::task::JoinHandle<()>,
}

impl FakeConsole {
    async fn start(status: StatusCode, body: impl Into<String>, retry_after: Option<u64>) -> Self {
        let state = FakeState {
            reply: Arc::new(Reply {
                status,
                body: body.into(),
                retry_after,
            }),
            requests: Arc::default(),
        };
        let app = Router::new().fallback(handler).with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定假 Console");
        let addr = listener.local_addr().expect("取本地地址");
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            addr,
            requests: state.requests,
            task,
        }
    }

    fn base_url(&self) -> String {
        let addr = self.addr;
        format!("http://{addr}{PREFIX}")
    }

    fn client(&self) -> ConsoleClient {
        ConsoleClient::new(
            ConsoleConfig::from_parts(&self.base_url(), SERVICE, SECRET).expect("测试配置合法"),
        )
    }

    fn recorded(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }

    fn single(&self) -> Recorded {
        let all = self.recorded();
        assert_eq!(all.len(), 1, "应当只打一次 Console：{all:?}");
        all.into_iter().next().expect("至少一次")
    }
}

impl Drop for FakeConsole {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn header(recorded: &Recorded, name: &str) -> String {
    recorded
        .headers
        .get(name)
        .unwrap_or_else(|| panic!("缺少请求头 {name}"))
        .to_str()
        .expect("头是 ASCII")
        .to_owned()
}

/// 独立重算 Console `SignService` 的签名，断言请求确实按契约签了。
fn assert_signed(recorded: &Recorded, expected_method: &str, expected_path: &str) {
    assert_eq!(recorded.method, expected_method);
    assert_eq!(recorded.path, expected_path);
    assert_eq!(header(recorded, SERVICE_HEADER), SERVICE);
    let timestamp: i64 = header(recorded, TIMESTAMP_HEADER).parse().expect("时间戳");
    let nonce = header(recorded, NONCE_HEADER);
    assert!(
        (8..=128).contains(&nonce.len()),
        "nonce 长度应在 8–128：{nonce}"
    );
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("时钟")
            .as_secs(),
    )
    .expect("秒数");
    assert!((now - timestamp).abs() <= 300, "时间戳应新鲜：{timestamp}");
    let expected = expected_signature(
        SERVICE,
        timestamp,
        &nonce,
        &recorded.method,
        &recorded.path,
        &recorded.body,
        SECRET,
    );
    assert_eq!(
        header(recorded, SIGNATURE_HEADER),
        expected,
        "签名与 Console Go SignService 不一致"
    );
}

fn expected_signature(
    service: &str,
    timestamp: i64,
    nonce: &str,
    method: &str,
    request_uri: &str,
    body: &[u8],
    secret: &str,
) -> String {
    let body_hash = sha256_hex(body);
    let input = format!("{service}\n{timestamp}\n{nonce}\n{method}\n{request_uri}\n{body_hash}");
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC key");
    mac.update(input.as_bytes());
    hex(&mac.finalize().into_bytes())
}

fn sha256_hex(body: &[u8]) -> String {
    hex(&Sha256::digest(body))
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for byte in bytes {
        write!(out, "{byte:02x}").expect("写字符串不会失败");
    }
    out
}

fn body_json(recorded: &Recorded) -> serde_json::Value {
    serde_json::from_slice(&recorded.body).expect("请求体是 JSON")
}

fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-12,
        "期望 {expected}，实际 {actual}"
    );
}

#[tokio::test]
async fn validate_is_hmac_signed_on_the_public_path() {
    let console = FakeConsole::start(
        StatusCode::OK,
        r#"{"access_tier":2,"plan_display_name":"pro","scopes":["workspace:always_on"],
            "quota":{"allowed":true,"limit_type":"credit_limit","remaining_credits":880}}"#,
        None,
    )
    .await;
    let response = console
        .client()
        .validate("user-1", &ValidateRequest::chat())
        .await
        .expect("validate 成功");

    assert_eq!(response.access_tier, 2);
    assert!(response.quota.allowed);
    assert_close(response.quota.remaining_credits.expect("剩余额度"), 880.0);

    let recorded = console.single();
    assert_signed(&recorded, "POST", "/console-api/api/auth/validate");
    assert_eq!(header(&recorded, USER_ID_HEADER), "user-1");
    assert_eq!(recorded.body, br#"{"check_quota":"chat"}"#.to_vec());
    assert_eq!(header(&recorded, "content-type"), "application/json");
}

#[tokio::test]
async fn capability_is_a_signed_empty_get() {
    let console = FakeConsole::start(
        StatusCode::OK,
        r#"{"enabled":true,"lease_ttl_seconds":300,"rate_multiplier_min":0.1,"rate_multiplier_max":100.0}"#,
        None,
    )
    .await;
    let capability = console
        .client()
        .capability()
        .await
        .expect("capability 成功");

    assert!(capability.enabled);
    assert_eq!(capability.lease_ttl_seconds, 300);
    assert_close(capability.rate_multiplier_min, 0.1);

    let recorded = console.single();
    assert_signed(
        &recorded,
        "GET",
        "/console-api/api/auth/billing/leases/capability",
    );
    assert!(recorded.body.is_empty());
    assert!(
        recorded.headers.get(USER_ID_HEADER).is_none(),
        "capability 不带用户"
    );
}

#[tokio::test]
async fn acquire_sends_the_advisory_body_and_parses_a_grant() {
    let console = FakeConsole::start(
        StatusCode::OK,
        r#"{"granted":true,"ceiling_credits":200,"expires_in_seconds":300,"generation":1,"quota":{"allowed":true}}"#,
        None,
    )
    .await;
    let request = LeaseRequest::new("user-1", "run-1")
        .with_spent_credits(12.5)
        .with_rate_multiplier(1.1)
        .with_byok(true);
    let verdict = console
        .client()
        .acquire_lease(&request)
        .await
        .expect("acquire 成功");

    assert!(verdict.granted);
    assert_close(verdict.ceiling_credits, 200.0);
    assert_eq!(verdict.expires_in_seconds, Some(300));
    assert_eq!(verdict.generation, Some(1));

    let recorded = console.single();
    assert_signed(
        &recorded,
        "POST",
        "/console-api/api/auth/billing/leases/acquire",
    );
    assert_eq!(
        body_json(&recorded),
        serde_json::json!({
            "user_id": "user-1",
            "run_ref": "run-1",
            "spent_credits": 12.5,
            "rate_multiplier": 1.1,
            "byok": true,
        })
    );
}

#[tokio::test]
async fn acquire_denial_is_a_200_verdict_not_an_error() {
    let console = FakeConsole::start(
        StatusCode::OK,
        r#"{"granted":false,"quota":{"allowed":false,"limit_type":"credit_limit","message":"Roost 积分不足，请充值"}}"#,
        None,
    )
    .await;
    let verdict = console
        .client()
        .acquire_lease(&LeaseRequest::new("user-1", "run-1"))
        .await
        .expect("额度不足也是 200 回答");

    assert!(!verdict.granted);
    let quota = verdict.quota.expect("拒绝原因");
    assert!(!quota.allowed);
    assert_eq!(quota.message.as_deref(), Some("Roost 积分不足，请充值"));
}

#[tokio::test]
async fn release_sends_the_console_payload() {
    let console = FakeConsole::start(
        StatusCode::OK,
        r#"{"released":true,"settled":true,"charged_credits":42,"amount_minor":42000,
            "price_version":"v2","settings_version":"s1","fallback":false,"debts":[]}"#,
        None,
    )
    .await;
    let request = ReleaseRequest::new("user-1", "run-1")
        .with_generation(3)
        .with_byok(true)
        .with_model_usage([ModelUsage {
            model: "claude-sonnet-5.5".to_owned(),
            input: 150_000,
            output: 2_000,
            cache_read: 10,
            cache_write: 20,
            calls: 3,
        }])
        .with_spent_usd(0.012_3)
        .with_surcharge_minor(250);
    let outcome = console
        .client()
        .release_lease(&request)
        .await
        .expect("release 成功");

    assert!(outcome.released && outcome.settled);
    assert_eq!(outcome.charged_credits, Some(42));
    assert_eq!(outcome.price_version.as_deref(), Some("v2"));
    assert!(outcome.debts.is_empty());

    let recorded = console.single();
    assert_signed(
        &recorded,
        "POST",
        "/console-api/api/auth/billing/leases/release",
    );
    let body = body_json(&recorded);
    assert_eq!(body["user_id"], "user-1");
    assert_eq!(body["run_ref"], "run-1");
    assert_eq!(body["generation"], 3);
    assert_eq!(body["byok"], true);
    assert_eq!(body["model_usage"][0]["model"], "claude-sonnet-5.5");
    assert_eq!(body["model_usage"][0]["input"], 150_000);
    assert_eq!(body["model_usage"][0]["cache_read"], 10);
    assert_eq!(body["model_usage"][0]["calls"], 3);
    assert_eq!(body["surcharge_minor"], 250);
    assert_close(body["spent_usd"].as_f64().expect("spent_usd"), 0.012_3);
}

#[tokio::test]
async fn release_conflict_means_already_settled() {
    let console = FakeConsole::start(
        StatusCode::CONFLICT,
        r#"{"error":{"code":"lease_settled","message":"lease already settled"}}"#,
        None,
    )
    .await;
    let error = console
        .client()
        .release_lease(&ReleaseRequest::new("user-1", "run-1"))
        .await
        .expect_err("409 是已结算，不是成功响应");

    assert_eq!(error.status(), Some(StatusCode::CONFLICT));
    assert_eq!(error.code(), Some("lease_settled"));
    assert!(error.is_already_settled());
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn rate_limit_carries_retry_after() {
    let console = FakeConsole::start(
        StatusCode::TOO_MANY_REQUESTS,
        r#"{"error":{"code":"product_cap","message":"product monthly cap reached"}}"#,
        Some(7),
    )
    .await;
    let error = console
        .client()
        .validate("user-1", &ValidateRequest::chat())
        .await
        .expect_err("429 是错误");

    assert_eq!(error.status(), Some(StatusCode::TOO_MANY_REQUESTS));
    assert_eq!(error.code(), Some("product_cap"));
    assert_eq!(error.retry_after(), Some(Duration::from_secs(7)));
    assert!(error.is_retryable());
    assert!(!error.is_configuration_error());
}

#[tokio::test]
async fn server_error_is_retryable() {
    let console = FakeConsole::start(
        StatusCode::SERVICE_UNAVAILABLE,
        r#"{"error":{"code":"internal_error","message":"internal error"}}"#,
        None,
    )
    .await;
    let error = console.client().capability().await.expect_err("503 是错误");

    assert_eq!(error.status(), Some(StatusCode::SERVICE_UNAVAILABLE));
    assert!(error.is_retryable());
    assert!(!error.is_configuration_error());
}

#[tokio::test]
async fn unreadable_success_body_is_an_invalid_response() {
    let console = FakeConsole::start(StatusCode::OK, "<html>proxy</html>", None).await;
    let error = console
        .client()
        .capability()
        .await
        .expect_err("200 但不是 JSON");

    assert!(matches!(error, ConsoleError::InvalidResponse(_)));
    assert!(error.is_retryable());
}

#[tokio::test]
async fn unreachable_console_is_unavailable() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定临时端口");
    let addr = listener.local_addr().expect("取地址");
    drop(listener);

    let client = ConsoleClient::new(
        ConsoleConfig::from_parts(&format!("http://{addr}"), SERVICE, SECRET).expect("配置"),
    );
    let error = client.capability().await.expect_err("端口已关闭");
    assert!(matches!(error, ConsoleError::Unavailable(_)));
    assert!(error.is_retryable());
}

#[tokio::test]
async fn oss_client_never_sends_and_reports_unconfigured() {
    let client = ConsoleClient::oss();
    assert!(!client.is_configured());
    let error = client
        .validate("user-1", &ValidateRequest::chat())
        .await
        .expect_err("OSS 模式不是静默成功");
    assert!(matches!(error, ConsoleError::Unconfigured));
    assert!(error.is_configuration_error());
    assert!(!error.is_retryable());
}

#[tokio::test]
async fn invalid_amounts_are_rejected_before_any_request() {
    let console = FakeConsole::start(StatusCode::OK, "{}", None).await;
    let error = console
        .client()
        .release_lease(&ReleaseRequest::new("user-1", "run-1").with_spent_usd(f64::NAN))
        .await
        .expect_err("NaN 金额不是合法请求");

    assert!(matches!(error, ConsoleError::InvalidRequest(_)));
    assert!(console.recorded().is_empty(), "非法请求不应发出去");
}

#[tokio::test]
async fn empty_run_ref_is_rejected_before_any_request() {
    let console = FakeConsole::start(StatusCode::OK, "{}", None).await;
    let error = console
        .client()
        .acquire_lease(&LeaseRequest::new("user-1", ""))
        .await
        .expect_err("空 run_ref 不是合法请求");

    assert!(matches!(error, ConsoleError::InvalidRequest(_)));
    assert!(console.recorded().is_empty(), "非法请求不应发出去");
}

#[tokio::test]
async fn sandbox_usage_is_signed_and_carries_the_idempotency_key() {
    let console = FakeConsole::start(StatusCode::OK, "{}", None).await;
    let request = SandboxUsageRequest {
        idempotency_key: sandbox_usage_key("docker", "sb-1", 1_700_000_000_000),
        user_id: "user-1".to_owned(),
        provider: "docker".to_owned(),
        sandbox_id: "sb-1".to_owned(),
        resources: SandboxResources {
            cpu: 2.0,
            memory_gb: 4.0,
            disk_gb: 10,
        },
        seconds: 60.0,
        tier: Some("standard".to_owned()),
        started_at: "2026-01-01T00:00:00.000Z".to_owned(),
        ended_at: "2026-01-01T00:01:00.000Z".to_owned(),
    };
    console
        .client()
        .report_sandbox_usage(&request)
        .await
        .expect("上报成功");

    let recorded = console.single();
    assert_signed(&recorded, "POST", "/console-api/internal/v1/usage/sandbox");
    assert_eq!(
        header(&recorded, IDEMPOTENCY_HEADER),
        "roostbot:docker:sb-1:1700000000000"
    );
    let body = body_json(&recorded);
    assert_eq!(body["provider"], "docker");
    assert_eq!(body["resources"]["memory_gb"], 4.0);
    assert_eq!(body["seconds"], 60.0);
}

#[tokio::test]
async fn release_run_parses_charged_credits() {
    let console = FakeConsole::start(StatusCode::OK, r#"{"charged_credits":42.5}"#, None).await;
    let request = RunReleaseRequest {
        idempotency_key: run_release_key("run-1"),
        user_id: "user-1".to_owned(),
        run_id: "run-1".to_owned(),
        usage: serde_json::json!({"input_tokens": 10}),
    };
    let receipt = console
        .client()
        .release_run(&request)
        .await
        .expect("release 成功");

    assert_close(receipt.charged_credits.expect("回执"), 42.5);
    let recorded = console.single();
    assert_signed(&recorded, "POST", "/console-api/internal/v1/usage/release");
    assert_eq!(header(&recorded, IDEMPOTENCY_HEADER), "roostbot:run:run-1");
}

#[tokio::test]
async fn resolve_org_signs_the_internal_path() {
    let console = FakeConsole::start(
        StatusCode::OK,
        r#"{"id":"org-1","name":"Personal","slug":"personal","plan_code":"pro","role":"owner"}"#,
        None,
    )
    .await;
    let org = console
        .client()
        .resolve_org("user-1")
        .await
        .expect("resolve 成功");
    assert_eq!(org.id, "org-1");
    assert_eq!(org.plan_code, "pro");

    let recorded = console.single();
    assert_signed(
        &recorded,
        "POST",
        "/console-api/internal/v1/orgs/resolve-user",
    );
    assert_eq!(
        body_json(&recorded),
        serde_json::json!({ "user_id": "user-1" })
    );
}
