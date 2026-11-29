//! 财报日历：`GET /api/v1/calendar/earnings`。
//!
//! 三条分支：
//! 1. 配了 `ROOSTBOT_CALENDAR_BASE_URL` → 转发并缓存 5 分钟（历史行为不变）；
//! 2. 没配上游但原生行情可用（东财）→ 走原生 provider。**当前东财没有财报
//!    日历数据源**，所以原生分支如实返回 501 `earnings_calendar_unavailable`
//!    （不用空数组冒充"这段时间没有财报"）；
//! 3. 两者都没有 → 503 `integration_unconfigured`。
//!
//! 日期参数与 Python 版一致：`from` 默认今天，`to` 默认 `from + 7 天`；
//! 日期格式非法 / `from > to` → 400 `invalid_date_range`。

use axum::http::Method;
use chrono::{Days, NaiveDate, SecondsFormat, Utc};
use roostbot_store::MarketCacheEntry;
use serde_json::{Value, json};

use crate::error::integration::IntegrationError;
use crate::integrations::{UpstreamRequest, call, require_configured, upstream_url};
use crate::market::encode_segment;
use crate::state::AppState;

/// 财报日历的缓存新鲜期。
const TTL_SECS: i64 = 300;

/// `GET /api/v1/calendar/earnings?from=YYYY-MM-DD&to=YYYY-MM-DD`。
pub async fn earnings(
    state: &AppState,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<Value, IntegrationError> {
    // 配了日历上游：转发 + 缓存，行为不变。
    if state.settings.integrations.calendar.base_url.is_some() {
        return upstream(state, from, to).await;
    }
    // 没配上游但原生行情可用：交给 provider（它知道东财有没有这个数据源）。
    if crate::market::native_available(state) {
        return native(state, from, to).await;
    }
    // 两条路都没有：保持旧 503。
    Err(IntegrationError::Unconfigured {
        provider: "calendar",
    })
}

/// 原生分支：先校验日期（400），再由 provider 决定有没有数据。
async fn native(
    state: &AppState,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<Value, IntegrationError> {
    let (from, to) = date_range(from, to)?;
    let Some(provider) = state.market_provider.as_ref() else {
        return Err(IntegrationError::Unconfigured {
            provider: "calendar",
        });
    };
    let from = from.to_string();
    let to = to.to_string();
    provider
        .earnings_calendar(Some(&from), Some(&to))
        .await
        .map_err(native_error)
}

/// 原生 provider 的错误 → 集成层错误（状态码语义与 `MarketError` 相同）。
fn native_error(err: roostbot_market::MarketError) -> IntegrationError {
    use roostbot_market::MarketError as Native;
    match err {
        Native::Unavailable { code, message } => {
            IntegrationError::SourceNotAvailable { code, message }
        }
        Native::RateLimited { retry_after_secs } => {
            IntegrationError::RateLimited { retry_after_secs }
        }
        Native::Upstream { message, .. } => IntegrationError::UpstreamUnavailable {
            provider: "calendar",
            message,
        },
        Native::Invalid { message } => IntegrationError::UpstreamInvalid {
            provider: "calendar",
            message,
        },
        Native::Rejected { status } => IntegrationError::UpstreamUnavailable {
            provider: "calendar",
            message: format!("东方财富拒绝财报日历查询（HTTP {status}）"),
        },
        Native::NotFound { symbol } => IntegrationError::NotFound {
            code: "earnings_calendar_unavailable",
            message: format!("未知标的：{symbol}"),
        },
        // 组合风险专用（日历端点不会产生它）：防御性归到"上游给了不能用的东西"。
        Native::InsufficientHistory { available, minimum } => IntegrationError::UpstreamInvalid {
            provider: "calendar",
            message: format!("历史不足：至少需要 {minimum} 个交易日，实际只有 {available} 个"),
        },
    }
}

/// 已配置上游的转发分支（原 `earnings` 的主体）。
async fn upstream(
    state: &AppState,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<Value, IntegrationError> {
    let settings = require_configured(&state.settings.integrations.calendar, "calendar")?;
    let (from, to) = date_range(from, to)?;
    let cache_key = format!("calendar:earnings:{from}:{to}");
    let now = Utc::now();

    if let Ok(Some(entry)) = state.stores.market.get(&cache_key).await
        && entry.expires_at > now
    {
        return Ok(entry.payload);
    }

    let base = settings.base_url.as_deref().expect("已校验有 base URL");
    let path = format!(
        "/api/v1/calendar/earnings?from={}&to={}",
        encode_segment(&from.to_string()),
        encode_segment(&to.to_string()),
    );
    let response = call(
        state,
        UpstreamRequest {
            provider: "calendar",
            method: Method::GET,
            url: upstream_url(base, &path),
            body: None,
            secret: settings.secret.as_deref(),
            client_id: settings.client_id.as_deref(),
            idempotent: true,
        },
    )
    .await?;

    if !response.status.is_success() {
        // 上游失败：过期缓存仍可降级返回，但必须带 stale 标记。
        if let Ok(Some(entry)) = state.stores.market.get(&cache_key).await {
            return Ok(with_stale(entry.payload));
        }
        return Err(upstream_rejected(response.status.as_u16()));
    }

    let payload = normalize(response.body);
    let entry = MarketCacheEntry {
        key: cache_key,
        payload: payload.clone(),
        as_of: now,
        expires_at: now + chrono::Duration::seconds(TTL_SECS),
    };
    if let Err(err) = state.stores.market.put(entry).await {
        tracing::warn!(error = %err, "财报日历缓存写入失败");
    }
    Ok(payload)
}

/// 默认日期与区间校验。
fn date_range(
    from: Option<&str>,
    to: Option<&str>,
) -> Result<(NaiveDate, NaiveDate), IntegrationError> {
    let first = match from.map(str::trim).filter(|value| !value.is_empty()) {
        Some(raw) => parse_date(raw)?,
        None => Utc::now().date_naive(),
    };
    let last = match to.map(str::trim).filter(|value| !value.is_empty()) {
        Some(raw) => parse_date(raw)?,
        None => first.checked_add_days(Days::new(7)).unwrap_or(first),
    };
    if first > last {
        return Err(IntegrationError::BadRequest {
            code: "invalid_date_range",
            message: "from 不能晚于 to".to_owned(),
        });
    }
    Ok((first, last))
}

fn parse_date(raw: &str) -> Result<NaiveDate, IntegrationError> {
    NaiveDate::parse_from_str(raw, "%Y-%m-%d").map_err(|_| IntegrationError::BadRequest {
        code: "invalid_date_range",
        message: "from / to 必须是 YYYY-MM-DD".to_owned(),
    })
}

/// 上游若返回裸数组，包成前端约定的 `{data, count}`。
fn normalize(body: Value) -> Value {
    match body {
        Value::Array(items) => {
            let count = items.len();
            json!({ "data": items, "count": count })
        }
        Value::Object(mut map) => {
            if !map.contains_key("count")
                && let Some(items) = map.get("data").and_then(Value::as_array)
            {
                let count = items.len();
                map.insert("count".to_owned(), Value::from(count));
            }
            Value::Object(map)
        }
        other => other,
    }
}

fn with_stale(mut payload: Value) -> Value {
    if let Value::Object(map) = &mut payload {
        map.insert("stale".to_owned(), Value::Bool(true));
        map.insert(
            "as_of".to_owned(),
            Value::String(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)),
        );
    }
    payload
}

fn upstream_rejected(status: u16) -> IntegrationError {
    IntegrationError::UpstreamUnavailable {
        provider: "calendar",
        message: format!("上游拒绝财报日历查询（上游 {status}）"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_defaults_and_validation() {
        let (from, to) = date_range(None, None).expect("默认区间");
        assert_eq!(to - from, chrono::Duration::days(7));
        assert!(date_range(Some("2026-11-27"), Some("2026-11-20")).is_err());
        assert!(date_range(Some("2026-13-01"), None).is_err());
        assert_eq!(
            date_range(Some("2026-11-27"), Some("2026-11-27"))
                .expect("同一天")
                .0,
            NaiveDate::from_ymd_opt(2026, 11, 27).unwrap()
        );
    }

    #[test]
    fn bare_array_is_wrapped() {
        let normalized = normalize(json!([{ "symbol": "AAPL" }]));
        assert_eq!(normalized["count"], 1);
        assert_eq!(normalized["data"][0]["symbol"], "AAPL");
    }

    // ------------------------------------------------------------ 原生分支

    use std::sync::Arc;

    use async_trait::async_trait;
    use roostbot_core::{Env, Settings};
    use roostbot_market::{
        EastmoneyConfig, EastmoneyProvider, HttpResponse, HttpTransport,
        MarketError as ProviderError,
    };
    use uuid::Uuid;

    #[derive(Debug)]
    struct NoUpstream;

    #[async_trait]
    impl HttpTransport for NoUpstream {
        async fn get(&self, _url: &str) -> Result<HttpResponse, ProviderError> {
            Ok(HttpResponse {
                status: 404,
                body: b"{}".to_vec(),
                retry_after_secs: None,
            })
        }
    }

    fn settings(market_disabled: bool) -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-calendar-{}", Uuid::now_v7())),
            market_base_url: None,
            market_disabled,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn native_state() -> AppState {
        let provider =
            EastmoneyProvider::with_transport(Arc::new(NoUpstream), EastmoneyConfig::default());
        AppState::builder(settings(false), None)
            .with_market_provider(Arc::new(provider))
            .build()
    }

    /// 没配日历上游、原生可用 → 501 + 稳定 code（不是空数组，也不是 503）。
    #[tokio::test]
    async fn native_calendar_is_501_with_the_stable_code() {
        let state = native_state();
        let error = earnings(&state, None, None)
            .await
            .expect_err("东财没有财报日历");
        assert_eq!(error.status(), axum::http::StatusCode::NOT_IMPLEMENTED);
        let detail = error.detail_json();
        assert_eq!(detail["code"], "earnings_calendar_unavailable");
        assert!(detail["message"].is_string());
    }

    /// 原生分支也要先校验日期：非法区间仍然 400。
    #[tokio::test]
    async fn native_calendar_keeps_date_validation() {
        let state = native_state();
        let error = earnings(&state, Some("2026-13-01"), None)
            .await
            .expect_err("非法日期");
        assert_eq!(error.status(), axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(error.detail_json()["code"], "invalid_date_range");
        let error = earnings(&state, Some("2026-11-27"), Some("2026-11-20"))
            .await
            .expect_err("from > to");
        assert_eq!(error.status(), axum::http::StatusCode::BAD_REQUEST);
    }

    /// 日历上游与原生都关掉 → 旧 503 `integration_unconfigured`。
    #[tokio::test]
    async fn without_any_source_the_calendar_is_503() {
        let state = AppState::builder(settings(true), None).build();
        let error = earnings(&state, None, None).await.expect_err("没有数据源");
        assert_eq!(error.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error.detail_json()["code"], "integration_unconfigured");
    }

    /// provider 的错误映射不会把"数据源没有"混成 502。
    #[test]
    fn provider_errors_map_to_integration_errors() {
        let error = native_error(roostbot_market::MarketError::Unavailable {
            code: "earnings_calendar_unavailable",
            message: "没有数据源".to_owned(),
        });
        assert_eq!(error.status(), axum::http::StatusCode::NOT_IMPLEMENTED);
        assert_eq!(error.detail_json()["code"], "earnings_calendar_unavailable");
        let error = native_error(roostbot_market::MarketError::status(503, "boom"));
        assert_eq!(error.status(), axum::http::StatusCode::BAD_GATEWAY);
        let error = native_error(roostbot_market::MarketError::RateLimited {
            retry_after_secs: 9,
        });
        assert_eq!(error.status(), axum::http::StatusCode::TOO_MANY_REQUESTS);
    }
}
