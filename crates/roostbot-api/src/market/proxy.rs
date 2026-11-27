//! 代理主流程：缓存 → 上游 → 成功 / 降级 / 报错。
//!
//! 顺序是刻意的：
//! 1. 上游未配置 → 立刻 503，**不碰缓存**（缓存里的旧数据也不该掩盖配置缺失）；
//! 2. 缓存未过期 → 直接返回，**不访问上游**；
//! 3. 处于 `Retry-After` 退避窗口 → 用 stale（如果有）或 429，不访问上游；
//! 4. 访问上游：2xx 写缓存；429 记退避；5xx / 网络错误 / 非 JSON 记失败；
//! 5. 失败时若有过期缓存 → 200 + `stale: true` + 原始 `as_of`（降级），否则报错。

use std::fmt::Write as _;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, SecondsFormat, Utc};
use roostbot_store::{MarketCacheEntry, UpstreamFailure, UpstreamState};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::error::market::MarketError;
use crate::market::{DEFAULT_RETRY_AFTER_SECS, http_client};
use crate::state::AppState;

/// 响应的封装方式。
///
/// 行情 / 新闻接口统一走 [`Shape::Envelope`]（`{data, as_of, stale, source}`，
/// 前端按 `data` 读，见 `docs/contracts/market-data.md`）。
///
/// [`Shape::Raw`] 把**上游的 JSON 原样**返回（不加信封）：有些页面直接读上游
/// 形状（例如 `/research/quarter/{symbol}` 读 `quarter.metrics`），套一层信封
/// 会让它在 `metrics` 上取到 undefined。缓存、退避、降级照旧。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape {
    /// 包 `{data, as_of, stale, source}`。
    Envelope,
    /// 原样透传上游 JSON（只有成功 / 缓存命中 / stale 降级会回到这里）。
    Raw,
}

/// 一次转发的输入。`ttl = None` 表示不缓存（私有接口 / 写操作）。
#[derive(Debug)]
pub struct Forward<'a> {
    /// 上游 HTTP 方法（GET / POST）。
    pub method: Method,
    /// 上游路径：以 `/` 开头，与前端调用的路径一致。
    pub path: &'a str,
    /// 原样透传的 query string（不含 `?`）。
    pub query: Option<&'a str>,
    /// 原样透传的请求体（JSON）。
    pub body: Option<Bytes>,
    /// 缓存新鲜期；`None` = 不缓存。
    pub ttl: Option<Duration>,
    /// 透传给上游的 `Authorization`（私有接口用）。
    pub authorization: Option<&'a str>,
    /// 成功响应是否包信封（见 [`Shape`]）。
    pub shape: Shape,
}

/// 转发一个请求。成功时按 [`Forward::shape`] 返回统一信封或原样上游 JSON；
/// 失败与降级的语义两种形状一致。
pub async fn forward(state: &AppState, request: Forward<'_>) -> Result<Response, MarketError> {
    let Some(base) = state.settings.market_base_url.as_deref() else {
        return Err(MarketError::Unconfigured);
    };
    let now = Utc::now();

    let cache_key = request.ttl.map(|_| {
        cache_key(
            &request.method,
            request.path,
            request.query,
            request.body.as_deref(),
        )
    });
    let cached = match cache_key.as_deref() {
        Some(key) => match state.stores.market.get(key).await {
            Ok(entry) => entry,
            Err(err) => {
                // 缓存坏了不该让行情接口整体不可用：降级成"每次打上游"。
                tracing::warn!(error = %err, "行情缓存读取失败，本次直接访问上游");
                None
            }
        },
        None => None,
    };
    if let Some(entry) = &cached
        && entry.expires_at > now
    {
        return Ok(reply(
            &entry.payload,
            request.shape,
            entry.as_of,
            false,
            "cache",
            StatusCode::OK,
            None,
        ));
    }

    // 429 的退避窗口内不再打上游（`Retry-After` 是上游给的，不是我们编的）。
    let health = match state.stores.market.upstream_health().await {
        Ok(health) => health,
        Err(err) => {
            tracing::warn!(error = %err, "上游健康度读取失败");
            roostbot_store::MarketHealth::default()
        }
    };
    if health.in_cooldown(now) {
        let retry_after = health.retry_after_secs.unwrap_or(DEFAULT_RETRY_AFTER_SECS);
        if let Some(entry) = cached {
            return Ok(reply(
                &entry.payload,
                request.shape,
                entry.as_of,
                true,
                "stale_cache",
                StatusCode::OK,
                Some(retry_after),
            ));
        }
        return Err(MarketError::RateLimited {
            retry_after_secs: retry_after,
        });
    }

    let url = upstream_url(base, request.path, request.query);
    let response = match send(&url, &request).await {
        Ok(response) => response,
        Err(err) => {
            tracing::warn!(error = %err, path = %request.path, "行情上游请求失败");
            record_failure(
                state,
                UpstreamFailure {
                    status: None,
                    error: "连接上游失败或超时".to_owned(),
                    retry_after_secs: None,
                    at: now,
                },
            )
            .await;
            return degraded_or_error(
                cached,
                MarketError::UpstreamUnavailable {
                    message: "上游不可达或超时".to_owned(),
                },
                None,
                request.shape,
            );
        }
    };

    let status = response.status();
    let retry_after = retry_after_secs(response.headers());
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(error = %err, path = %request.path, "读取上游响应失败");
            record_failure(
                state,
                UpstreamFailure {
                    status: Some(status.as_u16()),
                    error: "读取上游响应失败".to_owned(),
                    retry_after_secs: retry_after,
                    at: now,
                },
            )
            .await;
            return degraded_or_error(
                cached,
                MarketError::UpstreamUnavailable {
                    message: "读取上游响应失败".to_owned(),
                },
                None,
                request.shape,
            );
        }
    };

    if status.is_success() {
        return match serde_json::from_slice::<Value>(&bytes) {
            Ok(payload) => {
                let as_of = payload_as_of(&payload).unwrap_or(now);
                let expires_at = now
                    + chrono::Duration::from_std(request.ttl.unwrap_or_default())
                        .unwrap_or_else(|_| chrono::Duration::seconds(0));
                if let Some(key) = cache_key {
                    let entry = MarketCacheEntry {
                        key,
                        payload: payload.clone(),
                        as_of,
                        expires_at,
                    };
                    if let Err(err) = state.stores.market.put(entry).await {
                        tracing::warn!(error = %err, "行情缓存写入失败");
                    }
                }
                record_success(state, status.as_u16(), now).await;
                Ok(reply(
                    &payload,
                    request.shape,
                    as_of,
                    false,
                    "upstream",
                    status,
                    None,
                ))
            }
            Err(err) => {
                tracing::warn!(error = %err, path = %request.path, "上游返回的不是 JSON");
                record_failure(
                    state,
                    UpstreamFailure {
                        status: Some(status.as_u16()),
                        error: "上游返回的不是 JSON".to_owned(),
                        retry_after_secs: None,
                        at: now,
                    },
                )
                .await;
                degraded_or_error(
                    cached,
                    MarketError::UpstreamInvalid {
                        message: "上游返回的不是 JSON".to_owned(),
                    },
                    None,
                    request.shape,
                )
            }
        };
    }

    if status == StatusCode::TOO_MANY_REQUESTS {
        let retry_after = retry_after.unwrap_or(DEFAULT_RETRY_AFTER_SECS);
        record_failure(
            state,
            UpstreamFailure {
                status: Some(429),
                error: "上游限流".to_owned(),
                retry_after_secs: Some(retry_after),
                at: now,
            },
        )
        .await;
        return degraded_or_error(
            cached,
            MarketError::RateLimited {
                retry_after_secs: retry_after,
            },
            Some(retry_after),
            request.shape,
        );
    }

    if status.is_client_error() {
        // 4xx 是"请求本身有问题"（符号不存在、参数非法），不是上游故障：
        // 原状态码透传，不写缓存、不降级。
        return Err(MarketError::UpstreamRejected { status });
    }

    record_failure(
        state,
        UpstreamFailure {
            status: Some(status.as_u16()),
            error: format!("上游返回 {status}"),
            retry_after_secs: retry_after,
            at: now,
        },
    )
    .await;
    degraded_or_error(
        cached,
        MarketError::UpstreamUnavailable {
            message: format!("上游返回 {status}"),
        },
        retry_after,
        request.shape,
    )
}

/// `GET /api/v1/market-data/status` 的响应体：**只回显本实例的观察**，不探测上游。
pub async fn status(state: &AppState) -> Response {
    let now = Utc::now();
    let configured = state.settings.market_base_url.is_some();
    let health = match state.stores.market.upstream_health().await {
        Ok(health) => health,
        Err(err) => {
            tracing::warn!(error = %err, "上游健康度读取失败");
            roostbot_store::MarketHealth::default()
        }
    };
    // 未配置时上游状态必须是 down：这不是"健康"，而是根本没有上游。
    let upstream = if configured {
        health.upstream
    } else {
        UpstreamState::Down
    };
    let body = json!({
        "configured": configured,
        "upstream": upstream.as_str(),
        "consecutive_failures": health.consecutive_failures,
        "last_status": health.last_status,
        "last_error": health.last_error,
        "retry_after_secs": health.retry_after_secs,
        "cooldown_until": health.cooldown_until().map(format_as_of),
        "last_success_at": health.last_success_at.map(format_as_of),
        "last_failure_at": health.last_failure_at.map(format_as_of),
        "as_of": format_as_of(now),
    });
    (StatusCode::OK, Json(body)).into_response()
}

/// 发送上游请求；`Retry-After` 等头用于决定退避，不参与缓存。
async fn send(url: &str, request: &Forward<'_>) -> Result<reqwest::Response, reqwest::Error> {
    let client = http_client();
    let mut builder = client.request(request.method.clone(), url);
    builder = builder.header(header::ACCEPT, "application/json");
    if let Some(authorization) = request.authorization {
        builder = builder.header(header::AUTHORIZATION, authorization);
    }
    if let Some(body) = request.body.clone() {
        builder = builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(body);
    }
    builder.send().await
}

/// 基地址 + 完整路径 + 原样 query。
fn upstream_url(base: &str, path: &str, query: Option<&str>) -> String {
    let mut url = format!("{base}{path}");
    if let Some(query) = query.map(str::trim).filter(|query| !query.is_empty()) {
        url.push('?');
        url.push_str(query);
    }
    url
}

/// 路由参数重新编码成路径段（axum 已解码，拼回 URL 前必须转义）。
///
/// 只保留 RFC 3986 unreserved 字符，其余按 UTF-8 字节百分号编码。
#[must_use]
pub fn encode_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// 规范化的缓存键：`METHOD path?sorted-query#body-digest`。
///
/// query 排序后拼接，避免同一次筛选因参数顺序不同而各缓存一份。
/// 公开是为了让契约测试能预置"已过期"的缓存（不需要 sleep 等 TTL）。
#[must_use]
pub fn cache_key(method: &Method, path: &str, query: Option<&str>, body: Option<&[u8]>) -> String {
    let mut params: Vec<&str> = query
        .map(|query| query.split('&').filter(|part| !part.is_empty()).collect())
        .unwrap_or_default();
    params.sort_unstable();
    let digest = body.map(sha256_hex).unwrap_or_default();
    format!("{} {path}?{}#{digest}", method.as_str(), params.join("&"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 上游响应里的 `as_of`（RFC 3339）；没有或解析失败时由调用方用收到响应的时间。
fn payload_as_of(payload: &Value) -> Option<DateTime<Utc>> {
    payload
        .get("as_of")
        .and_then(Value::as_str)
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .map(|time| time.with_timezone(&Utc))
}

fn retry_after_secs(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| raw.trim().parse::<u64>().ok())
}

fn format_as_of(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// 按 [`Shape`] 组装成功响应：信封或原样上游 JSON。
fn reply(
    data: &Value,
    shape: Shape,
    as_of: DateTime<Utc>,
    stale: bool,
    source: &'static str,
    status: StatusCode,
    retry_after: Option<u64>,
) -> Response {
    match shape {
        Shape::Envelope => envelope(data, as_of, stale, source, status, retry_after),
        Shape::Raw => {
            // 原样透传：不把自己的 `as_of` / `stale` 塞进上游对象（那会改形状）；
            // 降级与退避仍通过响应头表达，前端不读也不影响它的 JSON。
            let mut response = (status, Json(data)).into_response();
            attach_backpressure_headers(&mut response, stale, retry_after);
            response
        }
    }
}

/// 统一信封：**所有数据响应都带 `as_of`**（RFC 3339），降级数据带 `stale: true`。
fn envelope(
    data: &Value,
    as_of: DateTime<Utc>,
    stale: bool,
    source: &'static str,
    status: StatusCode,
    retry_after: Option<u64>,
) -> Response {
    // 对象**摊平到顶层**，只有数组/标量才包进 `data`：前端读
    // `body.data`（K 线数组）与 `body.snapshots`/`body.results`（批响应），
    // 再包一层 `data` 会让它拿到对象而不是数组。
    let body = match data {
        Value::Object(map) => {
            let mut map = map.clone();
            map.insert("as_of".to_owned(), Value::String(format_as_of(as_of)));
            map.insert("stale".to_owned(), Value::Bool(stale));
            map.insert("source".to_owned(), Value::String(source.to_owned()));
            Value::Object(map)
        }
        other => json!({
            "data": other,
            "as_of": format_as_of(as_of),
            "stale": stale,
            "source": source,
        }),
    };
    let mut response = (status, Json(body)).into_response();
    attach_backpressure_headers(&mut response, stale, retry_after);
    response
}

/// 降级（`Warning: 110`）与限流（`Retry-After`）的响应头：信封与原样透传共用。
fn attach_backpressure_headers(response: &mut Response, stale: bool, retry_after: Option<u64>) {
    if stale {
        response.headers_mut().insert(
            header::WARNING,
            HeaderValue::from_static("110 - \"Response is stale\""),
        );
    }
    if let Some(secs) = retry_after
        && let Ok(value) = HeaderValue::from_str(&secs.to_string())
    {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
}

/// 上游失败时的降级：有过期数据就回 stale（200），没有就报错。
fn degraded_or_error(
    cached: Option<MarketCacheEntry>,
    error: MarketError,
    retry_after: Option<u64>,
    shape: Shape,
) -> Result<Response, MarketError> {
    match cached {
        Some(entry) => Ok(reply(
            &entry.payload,
            shape,
            entry.as_of,
            true,
            "stale_cache",
            StatusCode::OK,
            retry_after,
        )),
        None => Err(error),
    }
}

async fn record_success(state: &AppState, status: u16, at: DateTime<Utc>) {
    if let Err(err) = state.stores.market.record_success(status, at).await {
        tracing::warn!(error = %err, "上游健康度写入失败");
    }
}

async fn record_failure(state: &AppState, failure: UpstreamFailure) {
    if let Err(err) = state.stores.market.record_failure(failure).await {
        tracing::warn!(error = %err, "上游健康度写入失败");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_key_normalizes_query_order() {
        assert_eq!(
            cache_key(&Method::GET, "/api/v1/news", Some("b=2&a=1"), None),
            cache_key(&Method::GET, "/api/v1/news", Some("a=1&b=2"), None)
        );
        assert_ne!(
            cache_key(&Method::GET, "/api/v1/news", Some("a=1"), None),
            cache_key(&Method::GET, "/api/v1/news", Some("a=2"), None)
        );
    }

    #[test]
    fn post_body_changes_the_key() {
        assert_ne!(
            cache_key(
                &Method::POST,
                "/api/v1/market-data/stocks/names",
                None,
                Some(b"a")
            ),
            cache_key(
                &Method::POST,
                "/api/v1/market-data/stocks/names",
                None,
                Some(b"b")
            )
        );
        assert_eq!(
            cache_key(&Method::POST, "/x", None, Some(b"a")),
            cache_key(&Method::POST, "/x", None, Some(b"a"))
        );
    }

    #[test]
    fn path_segments_are_percent_encoded() {
        assert_eq!(encode_segment("600519.SH"), "600519.SH");
        assert_eq!(encode_segment("BRK B"), "BRK%20B");
        assert_eq!(encode_segment("a/b"), "a%2Fb");
        assert_eq!(encode_segment("腾讯"), "%E8%85%BE%E8%AE%AF");
    }

    #[test]
    fn upstream_as_of_is_used_when_present() {
        let payload = json!({ "as_of": "2026-11-27T00:00:00Z", "items": [] });
        assert_eq!(
            payload_as_of(&payload).map(format_as_of).as_deref(),
            Some("2026-11-27T00:00:00.000Z")
        );
        assert!(payload_as_of(&json!({ "items": [] })).is_none());
        assert!(payload_as_of(&json!({ "as_of": "not-a-time" })).is_none());
    }
}
