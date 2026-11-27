//! 匿名入口的最小限流：**进程内计数器**，v1 占位。
//!
//! 适用范围只有 `/api/v1/public/`（分享链接的匿名只读面）。它不是 WAF，也不替代网关：
//!
//! - **进程内**：多副本不共享，重启清零；真实部署应在网关按 IP 限流，
//!   这里的实现保证"单个实例不会被一个 IP 打穿"；
//! - **固定窗口**：每 IP 每分钟 `ROOSTBOT_PUBLIC_RATE_LIMIT`（默认 60）次，
//!   超限返回 429 + `Retry-After`（契约 §1），客户端据此退避；
//! - **客户端 IP**：优先用 TCP 对端地址（`ConnectInfo`，不可伪造）；拿不到时
//!   回退 `X-Forwarded-For` 首跳（反向代理后面才有意义）。两者都没有时归入
//!   `unknown` 桶——**宁可少限，也不要把所有人合成一个桶**，所以 `unknown`
//!   单独计数。
//!
//! 为什么放在中间件而不是每个 handler：匿名面会继续加接口（批次 9b 的
//! 公开制品等），漏写一行就是一个无限流的入口。中间件只按路径前缀判定，
//! 新增 `/api/v1/public/*` 自动受限。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;

/// 覆盖每分钟上限的环境变量。
pub const PUBLIC_RATE_LIMIT_ENV: &str = "ROOSTBOT_PUBLIC_RATE_LIMIT";
/// 默认每分钟上限（v1 占位值：够读一次分享页，不够刷接口）。
pub const DEFAULT_PUBLIC_RATE_LIMIT_PER_MINUTE: u32 = 60;
/// 受上限约束的路径前缀。
pub const PUBLIC_PATH_PREFIX: &str = "/api/v1/public/";
/// 固定窗口长度。
pub const PUBLIC_RATE_WINDOW: Duration = Duration::from_secs(60);
/// 计数器表的软上限：超过就顺手清掉过期桶。匿名流量不该让内存无界增长。
const MAX_BUCKETS: usize = 4_096;

#[derive(Debug, Clone, Copy)]
struct Bucket {
    started: Instant,
    count: u32,
}

/// 固定窗口的 IP 计数器。
#[derive(Debug)]
pub struct IpRateLimiter {
    limit: u32,
    window: Duration,
    buckets: Mutex<HashMap<String, Bucket>>,
}

impl IpRateLimiter {
    #[must_use]
    pub fn new(limit: u32) -> Self {
        Self {
            limit: limit.max(1),
            window: PUBLIC_RATE_WINDOW,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// 读 `ROOSTBOT_PUBLIC_RATE_LIMIT`；非法值回退默认值（配置写错不该让服务起不来）。
    #[must_use]
    pub fn from_env() -> Self {
        let limit = std::env::var(PUBLIC_RATE_LIMIT_ENV)
            .ok()
            .and_then(|raw| raw.trim().parse::<u32>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_PUBLIC_RATE_LIMIT_PER_MINUTE);
        Self::new(limit)
    }

    #[must_use]
    pub const fn limit(&self) -> u32 {
        self.limit
    }

    /// 记一次访问。`Err(retry_after_secs)` = 超限，调用方回 429。
    ///
    /// `retry_after_secs` 至少是 1：0 秒的重试建议会变成客户端忙轮询。
    pub fn check(&self, key: &str) -> Result<(), u64> {
        let mut buckets = self.buckets.lock().expect("限流计数器锁未被毒化");
        if buckets.len() >= MAX_BUCKETS {
            buckets.retain(|_, bucket| bucket.started.elapsed() < self.window);
        }
        let bucket = buckets.entry(key.to_owned()).or_insert(Bucket {
            started: Instant::now(),
            count: 0,
        });
        if bucket.started.elapsed() >= self.window {
            *bucket = Bucket {
                started: Instant::now(),
                count: 0,
            };
        }
        if bucket.count >= self.limit {
            let elapsed = bucket.started.elapsed();
            let remaining = self.window.saturating_sub(elapsed).as_secs().max(1);
            return Err(remaining);
        }
        bucket.count += 1;
        Ok(())
    }
}

/// 进程级计数器。**测试里用独立 IP**（或独立 `IpRateLimiter`）避免互相影响。
static PUBLIC_LIMITER: LazyLock<IpRateLimiter> = LazyLock::new(IpRateLimiter::from_env);

/// 当前生效的每分钟上限（诊断与契约测试用）。
#[must_use]
pub fn public_limit() -> u32 {
    PUBLIC_LIMITER.limit()
}

/// 路径是否属于匿名公开面。
#[must_use]
pub fn is_public_path(path: &str) -> bool {
    path.starts_with(PUBLIC_PATH_PREFIX)
}

/// 匿名公开面的 429（带 `Retry-After`，与契约 §1 一致）。
///
/// `detail` 是带 `message` 的对象：dsalpha 的 `transport.ts` 只读
/// `detail.message`，字符串 detail 会被降级成 "HTTP error! status: 429"。
#[must_use]
pub fn too_many_requests(retry_after: u64) -> Response {
    let mut response = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({
            "detail": {
                "code": "rate_limited",
                "message": "匿名访问过于频繁，请稍后重试",
            }
        })),
    )
        .into_response();
    if let Ok(value) = HeaderValue::from_str(&retry_after.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

/// 中间件：匿名公开面的两件事，**都只按路径前缀判定**。
///
/// 1. 按 IP 限流（超限直接 429）；
/// 2. 响应统一加 `Cache-Control: no-store`——撤销分享后，中间层不能拿旧内容
///    继续服务（"立即 404"不只是数据库语义，也是缓存语义）。
pub async fn guard(request: Request, next: Next) -> Response {
    let public = is_public_path(request.uri().path());
    if public {
        let ip = client_ip(&request);
        if let Err(retry_after) = PUBLIC_LIMITER.check(&ip) {
            tracing::warn!(%ip, retry_after, "匿名公开面触发限流");
            return too_many_requests(retry_after);
        }
    }

    let mut response = next.run(request).await;
    if public {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

/// 客户端 IP：TCP 对端优先（不可伪造），否则 `X-Forwarded-For` 首跳。
fn client_ip(request: &Request) -> String {
    if let Some(ConnectInfo(addr)) = request.extensions().get::<ConnectInfo<SocketAddr>>() {
        return addr.ip().to_string();
    }
    request
        .headers()
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("unknown")
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limiter_allows_up_to_limit_then_rejects() {
        let limiter = IpRateLimiter::new(2);
        assert!(limiter.check("1.2.3.4").is_ok());
        assert!(limiter.check("1.2.3.4").is_ok());
        let retry = limiter.check("1.2.3.4").expect_err("第三次必须被限");
        assert!(retry >= 1, "Retry-After 至少 1 秒: {retry}");
        // 另一个 IP 不受影响。
        assert!(limiter.check("5.6.7.8").is_ok());
    }

    #[test]
    fn only_public_prefix_is_limited() {
        assert!(is_public_path("/api/v1/public/shared/AB12CD34"));
        assert!(!is_public_path("/api/v1/share-links/AB12CD34"));
        assert!(!is_public_path("/api/v1/public"));
    }
}
