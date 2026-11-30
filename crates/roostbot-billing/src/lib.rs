//! Roost Console 计费边界 —— **只做客户端**。
//!
//! Console 是钱包、订单与价格的唯一真相；本 crate 不建账本、不算钱、不存价格表，
//! 只把产品侧的动作翻译成 Console 的 HTTP 契约：
//!
//! - [`ConsoleBillingClient`]：`GET /api/v1/billing/roost` 的透明转发——调用
//!   Console 的 validate 接口（#234，状态码/响应体原样透传）；
//! - [`ConsoleClient`]：服务间调用（HMAC）——`validate` / `capability` /
//!   `acquire_lease` / `release_lease` / `resolve_org`。
//!
//! 本 crate 不依赖 `roostbot-api`；API 只做状态装配与错误映射。
//!
//! ## 配置：OSS 模式是正常模式
//!
//! 见 [`ConsoleConfig`]：`ROOSTBOT_CONSOLE_URL` / `ROOSTBOT_CONSOLE_SERVICE_NAME`
//! / `ROOSTBOT_CONSOLE_SERVICE_SECRET`。三个全空 = OSS 模式，客户端一次请求都
//! 不发；部分配置是部署错误，启动期直接报错（不能静默退化成 OSS，否则额度
//! 门禁会悄悄消失）。
//!
//! ## HMAC 与 Console 兼容层
//!
//! 见 [`ConsoleSigner`]：签名原文、头部名称、secret 的原始字节语义都与 Console
//! Go 的 `auth.SignService` 逐字节一致，并有来自 Go 实现的测试向量。`requestURI`
//! 签客户端实际请求的公开路径（含 `/console-api` 这类部署前缀）。
//!
//! ## 错误分类
//!
//! 见 [`ConsoleError`]：401/403 是配置错（修好后可重试）、402/404/408/425/429
//! 与 5xx/网络可重试、409 是“租约已结算”、其余 4xx 是确定的拒绝。
//!
//! ## 不在本 crate
//!
//! - 逐模型用量的**记录**（#229：runs.usage 的 `model_usage[]` 由引擎记录）；
//!   这里只定义 release 上报的线上类型 [`ModelUsage`]；
//! - admission / lease 的**策略**（#230 的中间件集成：回合前 validate、spawn_run
//!   前 acquire、run 结束 release；失败 fail closed / fail open 由调用方决定）；
//! - 本地 pricing / 钱包 / 套餐（#192：Console 唯一真相）。

mod client;
mod config;
mod error;
mod proxy;
mod retry;
mod sign;
mod types;
mod usage;

pub use client::{
    ACQUIRE_PATH, BillingBackend, CAPABILITY_PATH, CHARGE_ENDPOINT, CONSOLE_TIMEOUT, ConsoleClient,
    IDEMPOTENCY_HEADER, RELEASE_PATH, RESOLVE_ORG_PATH, SANDBOX_USAGE_ENDPOINT,
    USAGE_RELEASE_ENDPOINT, VALIDATE_PATH,
};
pub use config::{ConfigError, ConsoleConfig, SERVICE_NAME_ENV, SERVICE_SECRET_ENV, URL_ENV};
pub use error::{ConsoleError, ConsoleErrorBody};
pub use proxy::{BillingClientError, ConsoleBillingClient, UPSTREAM_TIMEOUT, UpstreamResponse};
pub use retry::{RetryClass, classify_error, classify_status};
pub use sign::{
    ConsoleSigner, NONCE_HEADER, SERVICE_HEADER, SIGNATURE_HEADER, SignedHeaders, TIMESTAMP_HEADER,
    USER_ID_HEADER, sha256_hex,
};
pub use types::{
    Debt, LeaseCapability, LeaseRequest, LeaseVerdict, ModelUsage, Org, Quota, ReleaseOutcome,
    ReleaseRequest, ValidateRequest, ValidateResponse,
};
pub use usage::{
    CHARGE_PATH, ChargeRequest, IDEMPOTENCY_KEY_HEADER, RunReleaseRequest, SANDBOX_USAGE_PATH,
    SandboxResources, SandboxUsageRequest, USAGE_RELEASE_PATH, UsageReceipt, run_release_key,
    sandbox_usage_key, subagent_charge_key,
};
