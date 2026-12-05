//! Telemetry 配置：**只从环境读一次**，之后所有行为都由 [`TelemetryConfig`] 决定。
//!
//! 三条纪律（见 `docs/design/observability.md`）：
//!
//! 1. 未配置 = no-op：`OTEL_EXPORTER_OTLP_ENDPOINT` 与 `ROOSTBOT_METRICS_ADDR`
//!    都没设时，`roostbot-telemetry-otlp::init` 不装 exporter、不绑端口、不 panic；
//! 2. 采样率默认 10%（`ROOSTBOT_OTEL_SAMPLE`），错误/慢请求靠 collector 补采；
//! 3. 服务身份（service.name / instance.id / env / version）写进 OTel `Resource`，
//!    Prometheus 的 `target_info` 会带出来，Grafana 按 `service=~"roostbot.*"` 过滤。
//!
//! # 默认指标端口（按 service）
//!
//! 同机部署的进程各占一个端口，避免抢端口：`roostbot-api` → 9092、
//! `roostbot-worker` → 9093、`roostbot-gateway` → 9094，其它 service 回退 9092
//! （见 [`default_metrics_addr`]）。`ROOSTBOT_METRICS_ADDR` 显式写地址时优先。

use std::env;
use std::net::SocketAddr;

use thiserror::Error;

/// 默认采样率：10%。
pub const DEFAULT_SAMPLER: f64 = 0.1;

/// 指标端点的回退监听地址（未知 service 用；等同 API 端口）。
pub const DEFAULT_METRICS_ADDR: &str = "127.0.0.1:9092";

/// API 的默认指标端口（`127.0.0.1:9092`）。
pub const API_METRICS_PORT: u16 = 9092;

/// worker 的默认指标端口（`127.0.0.1:9093`）。
pub const WORKER_METRICS_PORT: u16 = 9093;

/// gateway 的默认指标端口（`127.0.0.1:9094`）。
pub const GATEWAY_METRICS_PORT: u16 = 9094;

/// 指标端点环境变量。未设置 = 不开启（no-op）。
pub const METRICS_ADDR_ENV: &str = "ROOSTBOT_METRICS_ADDR";

/// 采样率环境变量。
pub const SAMPLE_ENV: &str = "ROOSTBOT_OTEL_SAMPLE";

/// 部署环境变量（dev/staging/prod）。
pub const ENV_ENV: &str = "ROOSTBOT_ENV";

/// OTLP exporter 端点环境变量（标准 OTel 名字）。
pub const OTLP_ENDPOINT_ENV: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";

/// Telemetry 初始化配置。
///
/// 字段与 `docs/design/observability.md` §服务身份 一一对应；`init` 另外读
/// [`METRICS_ADDR_ENV`]（指标端点是**部署**旋钮，不是服务身份的一部分，
/// 所以不塞进这个结构，避免测试为了改端口去写进程环境变量）。
#[derive(Debug, Clone, PartialEq)]
pub struct TelemetryConfig {
    /// OTLP HTTP 端点，例如 `http://127.0.0.1:4318`。`None` / 空白 = 不导出 trace。
    pub endpoint: Option<String>,
    /// 采样率 `0.0..=1.0`；默认 [`DEFAULT_SAMPLER`]。
    pub sampler: f64,
    /// `deployment.environment`（dev / staging / prod）。
    pub env: String,
    /// `service.name`（`roostbot-api` / `roostbot-worker` / `roostbot-gateway`）。
    ///
    /// 同时决定 `ROOSTBOT_METRICS_ADDR=1` 时的默认端口（见 [`default_metrics_addr`]）。
    pub service: String,
}

impl TelemetryConfig {
    /// 显式构造（测试用；不读环境）。
    #[must_use]
    pub fn new(service: impl Into<String>, env: impl Into<String>) -> Self {
        Self {
            endpoint: None,
            sampler: DEFAULT_SAMPLER,
            env: env.into(),
            service: service.into(),
        }
    }

    /// 从环境读：`OTEL_EXPORTER_OTLP_ENDPOINT` / `ROOSTBOT_OTEL_SAMPLE` /
    /// `ROOSTBOT_ENV`；`service` 由调用方给（API 与 worker 是两个进程）。
    ///
    /// 读不到就用安全默认值，**不因为配置缺失而启动失败**：可观测性不该拦住服务。
    #[must_use]
    pub fn from_env(service: impl Into<String>) -> Self {
        let endpoint = env_var(OTLP_ENDPOINT_ENV);
        let sampler = parse_sampler(env_var(SAMPLE_ENV).as_deref());
        let env = env_var(ENV_ENV).unwrap_or_else(|| "dev".to_owned());
        Self {
            endpoint,
            sampler,
            env,
            service: service.into(),
        }
    }

    /// 覆盖端点（测试 / 显式部署配置）。
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = Some(endpoint.into());
        self
    }

    /// 覆盖采样率（会被 clamp 到 `0..=1`）。
    #[must_use]
    pub fn with_sampler(mut self, sampler: f64) -> Self {
        self.sampler = clamp_sampler(sampler);
        self
    }

    /// 端点是否真的可用（空白字符串等于没配）。
    #[must_use]
    pub fn trace_enabled(&self) -> bool {
        self.endpoint
            .as_deref()
            .is_some_and(|endpoint| !endpoint.trim().is_empty())
    }
}

/// Telemetry 初始化错误。
///
/// 注意：**未配置不是错误**。只有显式配置了却装不上（端点非法、端口被占）才返回
/// `Err`——那时让进程快速失败，比带着半套可观测性跑更诚实。
#[derive(Debug, Error)]
pub enum TelemetryError {
    /// OTLP 端点非法 / exporter 构造失败。
    #[error("OTLP exporter 构造失败: {0}")]
    Trace(String),
    /// Prometheus exporter / meter provider 构造失败。
    #[error("Prometheus exporter 构造失败: {0}")]
    Metrics(String),
    /// `ROOSTBOT_METRICS_ADDR` 不是合法地址。
    #[error("{METRICS_ADDR_ENV} 不是合法地址（{value}）: {reason}")]
    InvalidMetricsAddr {
        /// 原始取值。
        value: String,
        /// 解析失败原因。
        reason: String,
    },
    /// 指标端口绑定失败（被占 / 权限）。
    #[error("绑定指标端口失败（{addr}）: {source}")]
    Bind {
        /// 目标地址。
        addr: SocketAddr,
        /// 底层 IO 错误。
        source: std::io::Error,
    },
    /// 其他 IO 错误（监听线程启动失败等）。
    #[error("telemetry IO 错误: {0}")]
    Io(#[from] std::io::Error),
    /// 关停时 flush/shutdown 失败（数据可能丢一部分）。
    #[error("telemetry 关停失败: {0}")]
    Shutdown(String),
}

/// 读一个环境变量，空白视为未设置（部署里 `FOO=` 很常见）。
fn env_var(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// 采样率解析：非法值退回默认；越界 clamp。
#[must_use]
pub fn parse_sampler(raw: Option<&str>) -> f64 {
    raw.and_then(|value| value.trim().parse::<f64>().ok())
        .map_or(DEFAULT_SAMPLER, clamp_sampler)
}

/// 采样率 clamp 到 `0..=1`（NaN 退回默认）。
#[must_use]
pub fn clamp_sampler(value: f64) -> f64 {
    if value.is_nan() {
        DEFAULT_SAMPLER
    } else {
        value.clamp(0.0, 1.0)
    }
}

/// 解析指标监听地址。
///
/// 取值约定（`ROOSTBOT_METRICS_ADDR`）：
///
/// - 未设置 / 空白 / `0` / `off` / `false` → `None`（不启动 `/metrics`，no-op）；
/// - `1` / `true` / `default` → 按 [`default_metrics_addr`] 取该 service 的默认端口；
/// - 其他 → 必须是 `host:port`（只支持 IP，避免启动时做 DNS），**显式地址优先**；
/// - `:9092` 这类裸端口按 `127.0.0.1:9092` 处理。
///
/// 同机部署的四个进程各占一个端口，避免 API 与 gateway 抢 9092：
/// `roostbot-api` → 9092、`roostbot-worker` → 9093、`roostbot-gateway` → 9094，
/// 其它 service 回退到 9092（见 [`default_metrics_addr`]）。
pub fn parse_metrics_addr(
    raw: Option<&str>,
    service: &str,
) -> Result<Option<SocketAddr>, TelemetryError> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    if matches!(
        raw.to_ascii_lowercase().as_str(),
        "0" | "off" | "false" | "no"
    ) {
        return Ok(None);
    }
    if matches!(
        raw.to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "default"
    ) {
        // 走 service-aware 默认端口：gateway 不能和 API 抢 9092。
        return Ok(Some(default_metrics_addr(service)));
    }
    // 裸端口（`:9092`）：补上本机回环。只绑本机是 47.90 的既有纪律。
    let candidate = raw
        .strip_prefix(':')
        .map_or_else(|| raw.to_owned(), |port| format!("127.0.0.1:{port}"));
    Ok(Some(parse_socket_addr(&candidate)?))
}

/// 按 `service` 取默认指标监听地址（只绑 `127.0.0.1`）。
///
/// | service | 默认端口 |
/// |---|---|
/// | `roostbot-api` | 9092 |
/// | `roostbot-worker` | 9093 |
/// | `roostbot-gateway` | 9094 |
/// | 其它（测试 / 新进程） | 9092（[`DEFAULT_METRICS_ADDR`]） |
#[must_use]
pub fn default_metrics_addr(service: &str) -> SocketAddr {
    let port = match service {
        "roostbot-worker" => WORKER_METRICS_PORT,
        "roostbot-gateway" => GATEWAY_METRICS_PORT,
        // api 与未知 service 都回退到 9092。
        _ => API_METRICS_PORT,
    };
    SocketAddr::from(([127, 0, 0, 1], port))
}

/// 把字符串解析成 [`SocketAddr`]，错误带上原始值。
fn parse_socket_addr(value: &str) -> Result<SocketAddr, TelemetryError> {
    value
        .parse::<SocketAddr>()
        .map_err(|err| TelemetryError::InvalidMetricsAddr {
            value: value.to_owned(),
            reason: err.to_string(),
        })
}

/// 指标端点：环境显式开启时才返回地址（默认端口按 service 取）。
pub fn metrics_addr_from_env(service: &str) -> Result<Option<SocketAddr>, TelemetryError> {
    parse_metrics_addr(env::var(METRICS_ADDR_ENV).ok().as_deref(), service)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampler_parsing_defaults_and_clamps() {
        assert!((parse_sampler(None) - DEFAULT_SAMPLER).abs() < 1e-9);
        assert!((parse_sampler(Some("  ")) - DEFAULT_SAMPLER).abs() < 1e-9);
        assert!((parse_sampler(Some("abc")) - DEFAULT_SAMPLER).abs() < 1e-9);
        assert!((parse_sampler(Some("0.5")) - 0.5).abs() < 1e-9);
        assert!((parse_sampler(Some("2")) - 1.0).abs() < 1e-9);
        assert!((parse_sampler(Some("-1")) - 0.0).abs() < 1e-9);
        assert!((parse_sampler(Some("NaN")) - DEFAULT_SAMPLER).abs() < 1e-9);
    }

    /// 未设置 = 关闭（no-op 的第一道门），显式开关与地址都要能认。
    #[test]
    fn metrics_addr_is_none_unless_explicitly_enabled() {
        let api = "roostbot-api";
        assert_eq!(parse_metrics_addr(None, api).expect("无配置不是错误"), None);
        assert_eq!(parse_metrics_addr(Some("   "), api).expect("空白"), None);
        for off in ["0", "off", "false", "no", "OFF"] {
            assert_eq!(
                parse_metrics_addr(Some(off), api).expect("关闭"),
                None,
                "{off}"
            );
        }
        for on in ["1", "true", "yes", "default"] {
            assert_eq!(
                parse_metrics_addr(Some(on), api).expect("默认端口"),
                Some(DEFAULT_METRICS_ADDR.parse().expect("默认地址合法")),
                "{on}"
            );
        }
        assert_eq!(
            parse_metrics_addr(Some("127.0.0.1:19092"), api).expect("显式地址"),
            Some("127.0.0.1:19092".parse().expect("合法"))
        );
        assert_eq!(
            parse_metrics_addr(Some(":19093"), api).expect("裸端口补回环"),
            Some("127.0.0.1:19093".parse().expect("合法"))
        );
        let err = parse_metrics_addr(Some("not-an-addr"), api).expect_err("非法地址要报错");
        assert!(matches!(err, TelemetryError::InvalidMetricsAddr { .. }));
    }

    /// 默认端口按 service 区分：同机 api / worker / gateway 不能互抢端口。
    #[test]
    fn default_metrics_port_depends_on_service() {
        let addr = |value: &str| value.parse::<SocketAddr>().expect("合法地址");
        assert_eq!(default_metrics_addr("roostbot-api"), addr("127.0.0.1:9092"));
        assert_eq!(
            default_metrics_addr("roostbot-worker"),
            addr("127.0.0.1:9093")
        );
        assert_eq!(
            default_metrics_addr("roostbot-gateway"),
            addr("127.0.0.1:9094")
        );
        // 未知 service（单测 / 新进程）回退到 API 端口。
        assert_eq!(
            default_metrics_addr("roostbot-test"),
            addr("127.0.0.1:9092")
        );

        // 环境开关走 service 映射，显式地址仍然优先于 service。
        assert_eq!(
            parse_metrics_addr(Some("1"), "roostbot-worker").expect("开关"),
            Some(addr("127.0.0.1:9093"))
        );
        assert_eq!(
            parse_metrics_addr(Some("1"), "roostbot-gateway").expect("开关"),
            Some(addr("127.0.0.1:9094"))
        );
        assert_eq!(
            parse_metrics_addr(Some("127.0.0.1:19092"), "roostbot-gateway").expect("显式地址"),
            Some(addr("127.0.0.1:19092")),
            "显式地址必须优先于 service 默认端口"
        );
        assert_eq!(
            DEFAULT_METRICS_ADDR
                .parse::<SocketAddr>()
                .expect("回退地址"),
            default_metrics_addr("unknown-service")
        );
    }

    #[test]
    fn config_defaults_are_noop() {
        let config = TelemetryConfig::new("roostbot-api", "dev");
        assert!(!config.trace_enabled(), "默认不导出 trace");
        assert!(config.endpoint.is_none());
        assert!((config.sampler - DEFAULT_SAMPLER).abs() < 1e-9);
        assert_eq!(config.service, "roostbot-api");
        assert_eq!(config.env, "dev");
    }

    /// 空白端点等于没配（部署里 `OTEL_EXPORTER_OTLP_ENDPOINT=` 很常见）。
    #[test]
    fn blank_endpoint_is_not_trace_enabled() {
        let config = TelemetryConfig::new("s", "dev").with_endpoint("   ");
        assert!(!config.trace_enabled());
        let config = TelemetryConfig::new("s", "dev").with_endpoint("http://127.0.0.1:4318");
        assert!(config.trace_enabled());
    }

    #[test]
    fn sampler_override_is_clamped() {
        assert!((TelemetryConfig::new("s", "dev").with_sampler(3.0).sampler - 1.0).abs() < 1e-9);
        assert!((TelemetryConfig::new("s", "dev").with_sampler(-3.0).sampler - 0.0).abs() < 1e-9);
    }
}
