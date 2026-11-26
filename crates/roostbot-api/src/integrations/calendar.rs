//! 财报日历代理：`GET /api/v1/calendar/earnings`。
//!
//! 本模块**不拥有财报数据**：请求转发给 `ROOSTBOT_CALENDAR_BASE_URL`，
//! 成功响应写入 `market_cache`（与行情代理共用同一张缓存表，`TTL = 5min`），
//! 未配置上游时 503 `integration_unconfigured`，绝不返回空数组。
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
}
