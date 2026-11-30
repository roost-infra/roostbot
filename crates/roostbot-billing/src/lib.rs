//! Roost Console 计费边界。
//!
//! **只做客户端**：不建账本、不算钱；Console 是钱包/订单/价格的唯一真相。
//! 当前提供三件事：
//! 1. `GET /api/v1/billing/roost` 的代理（状态码/响应体原样透传）；
//! 2. 服务间 HMAC 签名（`X-Roost-Service/Timestamp/Nonce/Signature`），
//!    供 #230 的 validate / lease / usage 调用复用；
//! 3. #231 的服务间用量上报：沙箱用量、子代理 charge、回合 release。
//!
//! 本 crate 不依赖 `roostbot-api`；API 只做状态装配与错误映射。

use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use http::{HeaderMap, HeaderValue, StatusCode, header};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// 上游路径：Console 需要提供与本服务同名的路径。
pub const UPSTREAM_PATH: &str = "/api/v1/billing/roost";
/// 服务间沙箱用量上报。
pub const SANDBOX_USAGE_PATH: &str = "/internal/v1/usage/sandbox";
/// 服务间单次 charge（子 agent / task 用量）。
pub const CHARGE_PATH: &str = "/internal/v1/usage/charge";
/// 回合结算（release）。
pub const RELEASE_PATH: &str = "/internal/v1/usage/release";
/// Console 基地址（与 `roostbot-core::Integrations` 同名，但本 crate 不反向依赖它）。
pub const CONSOLE_BASE_URL_ENV: &str = "ROOSTBOT_CONSOLE_BASE_URL";
/// Console 服务间签名密钥（base64，见 [`decode_secret`]）。
pub const SERVICE_SECRET_ENV: &str = "ROOSTBOT_CONSOLE_SERVICE_SECRET";
/// 签名里的服务名（Console `SERVICE_SECRETS` 的 key）。
pub const SERVICE_NAME_ENV: &str = "ROOSTBOT_CONSOLE_SERVICE_NAME";
/// 服务名默认值。
pub const DEFAULT_SERVICE_NAME: &str = "roostbot";
/// 交互式读，宁可快速失败让前端重试。
pub const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(10);

/// 计费客户端错误。API 层把它映射成 503/502。
#[derive(Debug, thiserror::Error)]
pub enum BillingClientError {
    /// 没有配置 Console base URL。
    #[error("console 未配置")]
    Unconfigured,
    /// 上游不可达 / 超时 / 读响应失败。
    #[error("console 不可用: {0}")]
    Unavailable(String),
}

/// 原样透传的上游响应。
#[derive(Debug)]
pub struct UpstreamResponse {
    pub status: StatusCode,
    pub content_type: Option<HeaderValue>,
    pub retry_after: Option<HeaderValue>,
    pub body: bytes::Bytes,
}

// ---------------------------------------------------------------- 用量事件

/// 沙箱资源（`resources` 对象）。单位：cpu 核、内存 GB、磁盘 GB。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxResources {
    pub cpu: f64,
    pub memory_gb: f64,
    pub disk_gb: u32,
}

/// `POST /internal/v1/usage/sandbox` 的请求体。
///
/// `idempotency_key` 是**账单幂等键**：同一段沙箱运行区间只能扣一次。
/// 键同时放在 body 与 `Idempotency-Key` 头里（Console 侧任取其一都能去重）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxUsageRequest {
    pub idempotency_key: String,
    pub user_id: String,
    pub provider: String,
    pub sandbox_id: String,
    pub resources: SandboxResources,
    /// 沙箱存续秒数（`ended_at - started_at`，负值按 0）。
    pub seconds: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    pub started_at: String,
    pub ended_at: String,
}

/// 子 agent / task 的独立 charge。**不并进父 release**，避免重复计费。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChargeRequest {
    pub idempotency_key: String,
    pub user_id: String,
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<String>,
    /// `roostbot-core::Usage` 的 JSON（字段口径由 core 演进）。
    pub usage: Value,
}

/// 回合 release 请求。失败时原样落 `run_settlements.payload`，worker 用同一个
/// `idempotency_key` 重试——重试成功也不会重复扣。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReleaseRequest {
    pub idempotency_key: String,
    pub user_id: String,
    pub run_id: String,
    /// `roostbot-core::Usage` 的 JSON。
    pub usage: Value,
}

/// Console 对一次 charge / release 的回执。沙箱上报不关心正文。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageReceipt {
    /// Console 实际扣掉的额度；`None` = 上游没回这个字段。
    #[serde(default)]
    pub charged_credits: Option<f64>,
}

/// 失败的可重试分类。**分类是账单语义，不是 HTTP 语义**。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryClass {
    /// 可重试：网络不可达、5xx，以及 issue #231 点名的 401/402/403/404。
    Retryable,
    /// 409：Console 认为已经结算过，按成功处理。
    AlreadySettled,
    /// 其余 4xx：重试不会成功，落库为 settled + error，留痕不丢。
    Permanent,
}

impl RetryClass {
    /// 稳定的 label 取值（指标 / 日志用）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Retryable => "retryable",
            Self::AlreadySettled => "already_settled",
            Self::Permanent => "permanent",
        }
    }
}

/// 服务间计费调用失败。
#[derive(Debug, thiserror::Error)]
pub enum BillingCallError {
    /// 网络不可达 / 超时 / 读写响应失败。永远可重试。
    #[error("console 不可达: {0}")]
    Unavailable(String),
    /// Console 明确返回了非 2xx。
    #[error("console 拒绝请求: HTTP {status}: {message}")]
    Rejected { status: u16, message: String },
    /// 2xx 但响应体无法解析（契约被破坏）。
    #[error("console 响应非法: {0}")]
    InvalidResponse(String),
}

impl BillingCallError {
    /// 这次失败该怎么处理。worker 只按这个分类落库，不自己解析文案。
    #[must_use]
    pub fn class(&self) -> RetryClass {
        match self {
            Self::Unavailable(_) => RetryClass::Retryable,
            Self::Rejected { status, .. } => classify_status(*status),
            Self::InvalidResponse(_) => RetryClass::Permanent,
        }
    }
}

/// HTTP 状态 → 账单重试分类。
///
/// issue #231 明确：**401/402/403/404 可重试**（可能是配置/账户状态在 Console
/// 侧还没就绪），其余 4xx 不重试（400 是请求形状错，重试只是烧队列），
/// 5xx 与网络错误可重试。409 对 release 表示"已结算过"，不是失败。
#[must_use]
pub fn classify_status(status: u16) -> RetryClass {
    match status {
        409 => RetryClass::AlreadySettled,
        401..=404 | 500..=599 => RetryClass::Retryable,
        // 其余 4xx（含 400 / 429）与 1xx/3xx：重试不会改变结果，settled + error。
        _ => RetryClass::Permanent,
    }
}

/// 一段沙箱运行区间的稳定幂等键：
/// `roostbot:<provider>:<sandbox_id>:<started_at_millis>`。
///
/// 同一个 provider 沙箱会被复用（Daytona 唤醒同名沙箱、Docker 固定容器名），
/// 单靠 `(provider, sandbox_id)` 无法区分"同一沙箱的第几段运行"。`started_at`
/// 是控制面每次起沙箱时写下的起跑时刻：同一区间重试上报不变，resume 后的新区间
/// 会得到新键。这与 `sandbox_runs` 的主键 `(provider, sandbox_id, started_at)`
/// （一段已关闭区间一行）一一对应，两处不要各自换口径。
#[must_use]
pub fn sandbox_usage_key(provider: &str, sandbox_id: &str, started_at_millis: i64) -> String {
    format!("roostbot:{provider}:{sandbox_id}:{started_at_millis}")
}

/// 回合 release 的稳定幂等键：`roostbot:run:<run_id>`。
#[must_use]
pub fn run_release_key(run_id: impl std::fmt::Display) -> String {
    format!("roostbot:run:{run_id}")
}

/// 子 agent / task charge 的稳定幂等键：`roostbot:subagent:<run_id>`。
///
/// 子 run 有独立 `run_id`，所以与父 release 的键天然不同；同时它只出现在
/// charge 路径，不会和父 release 合并成两次扣费。
#[must_use]
pub fn subagent_charge_key(run_id: impl std::fmt::Display) -> String {
    format!("roostbot:subagent:{run_id}")
}

/// 服务间计费接口。worker 只认这个 trait，测试注入假实现即可离网跑。
#[async_trait]
pub trait BillingBackend: Send + Sync {
    /// 上报一段已关闭沙箱的用量。成功 = Console 已接受（或已幂等去重）。
    async fn report_sandbox_usage(
        &self,
        request: &SandboxUsageRequest,
    ) -> Result<(), BillingCallError>;

    /// 上报一次独立的子 agent / task 用量。
    async fn charge_usage(&self, request: &ChargeRequest)
    -> Result<UsageReceipt, BillingCallError>;

    /// 结算一个回合（release）。
    async fn release_run(&self, request: &ReleaseRequest)
    -> Result<UsageReceipt, BillingCallError>;
}

// ---------------------------------------------------------------- HTTP 客户端

#[derive(Debug, Clone)]
struct ConsoleSigning {
    hmac: ConsoleHmac,
    service_token: Option<String>,
}

/// 计费代理客户端。连接池只建一次（每个实例复用）。
#[derive(Debug, Clone)]
pub struct ConsoleBillingClient {
    base_url: String,
    http: reqwest::Client,
    signing: Option<ConsoleSigning>,
}

impl ConsoleBillingClient {
    /// `base_url` 已由调用方从配置读出；空串视为未配置。
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            http: reqwest::Client::builder()
                .timeout(UPSTREAM_TIMEOUT)
                .user_agent("roostbot-billing-proxy")
                .build()
                .expect("构造 HTTP 客户端失败"),
            signing: None,
        }
    }

    /// 带服务间签名（`ROOSTBOT_CONSOLE_SERVICE_SECRET`）与可选 Bearer 令牌。
    #[must_use]
    pub fn with_service_auth(mut self, hmac: ConsoleHmac, service_token: Option<String>) -> Self {
        self.signing = Some(ConsoleSigning {
            hmac,
            service_token,
        });
        self
    }

    /// 从环境变量构造：没配 `ROOSTBOT_CONSOLE_BASE_URL` 就是 `None`（计费关闭）。
    ///
    /// 签名密钥可缺省（未配 = 不签名，保留给已完成 #230 的部署按需启用）；
    /// `ROOSTBOT_SERVICE_TOKEN` 配了就作为 Bearer 一起带。
    #[must_use]
    pub fn from_env() -> Option<Self> {
        let base = non_empty(CONSOLE_BASE_URL_ENV)?;
        let mut client = Self::new(base);
        if let Some(secret) = non_empty(SERVICE_SECRET_ENV) {
            let service =
                non_empty(SERVICE_NAME_ENV).unwrap_or_else(|| DEFAULT_SERVICE_NAME.to_owned());
            // Console 的 `SERVICE_SECRETS` 是 base64；解码失败时按原始字节处理，
            // 方便本地用明文 secret 调试（两者都不落日志）。
            let secret = decode_secret(&secret).unwrap_or_else(|| secret.into_bytes());
            client = client.with_service_auth(
                ConsoleHmac::new(service, secret),
                non_empty("ROOSTBOT_SERVICE_TOKEN"),
            );
        }
        Some(client)
    }

    /// `GET {base}/api/v1/billing/roost`。
    ///
    /// `authorization` 是调用方的 Bearer 原值，原样带给 Console（同一信任域）。
    pub async fn fetch_roost(
        &self,
        authorization: Option<&str>,
    ) -> Result<UpstreamResponse, BillingClientError> {
        let base = self.base_url.trim_end_matches('/');
        if base.is_empty() {
            return Err(BillingClientError::Unconfigured);
        }
        let url = format!("{base}{UPSTREAM_PATH}");
        let mut request = self
            .http
            .get(url)
            .header(header::ACCEPT, "application/json");
        if let Some(authorization) = authorization {
            request = request.header(header::AUTHORIZATION, authorization);
        }
        let upstream = request
            .send()
            .await
            .map_err(|err| BillingClientError::Unavailable(err.to_string()))?;
        let status = upstream.status();
        let content_type = upstream.headers().get(header::CONTENT_TYPE).cloned();
        let retry_after = upstream.headers().get(header::RETRY_AFTER).cloned();
        let body = upstream
            .bytes()
            .await
            .map_err(|err| BillingClientError::Unavailable(err.to_string()))?;
        Ok(UpstreamResponse {
            status,
            content_type,
            retry_after,
            body,
        })
    }

    /// 服务间 `POST`：JSON body + `Idempotency-Key` + 可选 HMAC / Bearer。
    async fn post_json<B, R>(
        &self,
        path: &str,
        body: &B,
        idempotency_key: &str,
    ) -> Result<R, BillingCallError>
    where
        B: Serialize + ?Sized,
        R: DeserializeOwned + Default,
    {
        let base = self.base_url.trim_end_matches('/');
        if base.is_empty() {
            return Err(BillingCallError::Unavailable("console 未配置".to_owned()));
        }
        let payload = serde_json::to_vec(body)
            .map_err(|err| BillingCallError::InvalidResponse(format!("序列化请求失败: {err}")))?;
        let mut request = self
            .http
            .post(format!("{base}{path}"))
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json")
            .header("Idempotency-Key", idempotency_key)
            .body(payload.clone());
        if let Some(signing) = &self.signing {
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| {
                    i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
                });
            let nonce = request_nonce(timestamp);
            let signed = signing
                .hmac
                .headers("POST", path, &payload, timestamp, &nonce);
            for (name, value) in &signed {
                request = request.header(name.as_str(), value.as_bytes());
            }
            if let Some(token) = &signing.service_token {
                request = request.bearer_auth(token);
            }
        }
        let response = request
            .send()
            .await
            .map_err(|err| BillingCallError::Unavailable(err.to_string()))?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|err| BillingCallError::Unavailable(err.to_string()))?;
        if !status.is_success() {
            let message: String = String::from_utf8_lossy(&bytes).chars().take(512).collect();
            return Err(BillingCallError::Rejected {
                status: status.as_u16(),
                message,
            });
        }
        if bytes.is_empty() {
            return Ok(R::default());
        }
        serde_json::from_slice(&bytes)
            .map_err(|err| BillingCallError::InvalidResponse(format!("解析响应失败: {err}")))
    }
}

#[async_trait]
impl BillingBackend for ConsoleBillingClient {
    async fn report_sandbox_usage(
        &self,
        request: &SandboxUsageRequest,
    ) -> Result<(), BillingCallError> {
        let _: UsageReceipt = self
            .post_json(SANDBOX_USAGE_PATH, request, &request.idempotency_key)
            .await?;
        Ok(())
    }

    async fn charge_usage(
        &self,
        request: &ChargeRequest,
    ) -> Result<UsageReceipt, BillingCallError> {
        self.post_json(CHARGE_PATH, request, &request.idempotency_key)
            .await
    }

    async fn release_run(
        &self,
        request: &ReleaseRequest,
    ) -> Result<UsageReceipt, BillingCallError> {
        self.post_json(RELEASE_PATH, request, &request.idempotency_key)
            .await
    }
}

fn non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// 一次性 nonce：时间戳 + 进程内计数器（同一纳秒内并发调用也不会重复）。
fn request_nonce(timestamp: i64) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{timestamp:x}-{counter:x}")
}

/// 服务间调用的 HMAC 签名。
///
/// 输入与 Console 的兼容层一致：`service\nts\nnonce\nmethod\npath\nsha256(body)`，
/// 输出头 `X-Roost-Service` / `X-Roost-Timestamp` / `X-Roost-Nonce` /
/// `X-Roost-Signature`。签名是十六进制小写。
#[derive(Debug, Clone)]
pub struct ConsoleHmac {
    service: String,
    secret: Vec<u8>,
}

impl ConsoleHmac {
    #[must_use]
    pub fn new(service: impl Into<String>, secret: impl Into<Vec<u8>>) -> Self {
        Self {
            service: service.into(),
            secret: secret.into(),
        }
    }

    /// 生成签名头。`timestamp` 秒级 Unix；`nonce` 由调用方保证一次性。
    #[must_use]
    pub fn headers(
        &self,
        method: &str,
        path: &str,
        body: &[u8],
        timestamp: i64,
        nonce: &str,
    ) -> HeaderMap {
        let body_hash = hex_lower(&Sha256::digest(body));
        let signing = format!(
            "{}\n{}\n{}\n{}\n{}\n{}",
            self.service,
            timestamp,
            nonce,
            method.to_uppercase(),
            path,
            body_hash
        );
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.secret).expect("HMAC 接受任意 key");
        mac.update(signing.as_bytes());
        let signature = hex_lower(&mac.finalize().into_bytes());

        let mut headers = HeaderMap::new();
        let entries = [
            ("x-roost-service", self.service.clone()),
            ("x-roost-timestamp", timestamp.to_string()),
            ("x-roost-nonce", nonce.to_owned()),
            ("x-roost-signature", signature),
        ];
        for (name, value) in entries {
            headers.insert(
                name,
                HeaderValue::from_str(&value).expect("签名头都是 ASCII"),
            );
        }
        headers
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(out, "{byte:02x}").expect("写字符串不会失败");
    }
    out
}

/// 签名密钥的推荐编码：32 字节 base64（Console `SERVICE_SECRETS` 的格式）。
#[must_use]
pub fn decode_secret(base64_secret: &str) -> Option<Vec<u8>> {
    STANDARD.decode(base64_secret.trim()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_is_deterministic_and_covers_method_path_body() {
        let hmac = ConsoleHmac::new("roostbot", b"secret".to_vec());
        let a = hmac.headers("GET", "/api/auth/validate", b"", 1_700_000_000, "n1");
        let b = hmac.headers("GET", "/api/auth/validate", b"", 1_700_000_000, "n1");
        assert_eq!(a.get("x-roost-signature"), b.get("x-roost-signature"));
        let c = hmac.headers("GET", "/api/auth/validate", b"x", 1_700_000_000, "n1");
        assert_ne!(a.get("x-roost-signature"), c.get("x-roost-signature"));
        assert_eq!(a.get("x-roost-service").unwrap(), "roostbot");
    }

    #[test]
    fn decode_secret_reads_base64() {
        let encoded = STANDARD.encode(b"12345678901234567890123456789012");
        assert_eq!(decode_secret(&encoded).unwrap().len(), 32);
        assert!(decode_secret("not base64!!").is_none());
    }

    /// issue #231 点名的四个状态可重试；其余 4xx 不重试；409 已结算。
    #[test]
    fn retry_classification_matches_the_billing_contract() {
        for status in [401, 402, 403, 404] {
            assert_eq!(
                classify_status(status),
                RetryClass::Retryable,
                "HTTP {status} 必须可重试"
            );
        }
        for status in [400, 405, 409, 410, 422, 429] {
            let expected = if status == 409 {
                RetryClass::AlreadySettled
            } else {
                RetryClass::Permanent
            };
            assert_eq!(classify_status(status), expected, "HTTP {status}");
        }
        for status in [500, 502, 503, 504] {
            assert_eq!(classify_status(status), RetryClass::Retryable);
        }
        assert_eq!(
            BillingCallError::Unavailable("timeout".to_owned()).class(),
            RetryClass::Retryable
        );
    }

    /// 幂等键必须稳定且三路互不冲突——它们是 Console 去重的唯一依据。
    #[test]
    fn idempotency_keys_are_stable_and_namespaced() {
        assert_eq!(
            sandbox_usage_key("daytona", "sb-123", 1_700_000_000_000),
            "roostbot:daytona:sb-123:1700000000000"
        );
        assert_eq!(
            run_release_key("0190a000-0000-7000-8000-000000000001"),
            "roostbot:run:0190a000-0000-7000-8000-000000000001"
        );
        assert_eq!(
            subagent_charge_key("0190a000-0000-7000-8000-000000000001"),
            "roostbot:subagent:0190a000-0000-7000-8000-000000000001"
        );
        assert_ne!(
            sandbox_usage_key("docker", "sb-1", 1_700_000_000_000),
            sandbox_usage_key("daytona", "sb-1", 1_700_000_000_000),
            "同一 id 在不同 provider 下不是同一个沙箱"
        );
        // 复用同一个 provider 沙箱（Daytona 唤醒 / Docker 固定容器名）时，
        // 只有 started_at 能区分两段运行区间——否则 resume 的用量会被上一段吞掉。
        assert_ne!(
            sandbox_usage_key("docker", "sb-1", 1_700_000_000_000),
            sandbox_usage_key("docker", "sb-1", 1_700_000_600_000),
            "resume 后的新区间必须是新幂等键"
        );
        // 同一区间重试上报：键是纯函数派生，重算必须一致。
        let retry_key = sandbox_usage_key("docker", "sb-1", 1_700_000_000_000);
        assert_eq!(retry_key, "roostbot:docker:sb-1:1700000000000");
    }

    /// 空 base URL = 没配置：usage 调用直接判可重试，不发请求。
    #[tokio::test]
    async fn empty_base_url_is_retryable_without_network() {
        let client = ConsoleBillingClient::new("");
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
            started_at: "2026-01-01T00:00:00Z".to_owned(),
            ended_at: "2026-01-01T00:01:00Z".to_owned(),
        };
        let err = client
            .report_sandbox_usage(&request)
            .await
            .expect_err("空地址必须失败");
        assert_eq!(err.class(), RetryClass::Retryable);
    }
}
