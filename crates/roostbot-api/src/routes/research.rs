//! 财报研究（`GET /api/v1/research/quarter/{symbol}`）。
//!
//! # 为什么是 501，而不是空对象
//!
//! 前端 `/research/:symbol` 用 `QuarterResearch.tsx` 直接读 `quarter.metrics`、
//! `quarter.selected`：给它 `{available:false}` 会在 `quarter.metrics.find(...)`
//! 上抛 TypeError，页面白屏。它**能**吃下的只有错误响应——`apiErrorStatus`
//! 把 404 显示成"没有这家公司"，其余（含 501）显示"加载失败 + 重试"。
//!
//! 所以这里给 **501 `research_unavailable`**：路由存在、功能未接入，页面显示
//! 可重试的失败态。**绝不伪造财报数字**：没有上游（SEC/EDGAR 或行情商的
//! fundamentals 接口）时，"收入 / 营业利润 / 现金流"一个都不能编。
//!
//! 接入上游时只换本模块的 `quarter` 实现，路径与 501 的 `code` 不变。

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::Method;
use axum::routing::get;
use serde_json::json;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[route(
    Method::GET,
    "/api/v1/research/quarter/{symbol}",
    || get(quarter),
)];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 符号的展示形态：与前端 `symbol.toUpperCase()` 一致；空符号在路径里不合法。
fn normalize_symbol(raw: &str) -> Result<String, ApiError> {
    let symbol = raw.trim().to_uppercase();
    if symbol.is_empty() {
        return Err(ApiError::bad_request_with(json!({
            "code": "invalid_symbol",
            "message": "symbol 不能为空",
        })));
    }
    Ok(symbol)
}

/// `GET /api/v1/research/quarter/{symbol}`
///
/// 任何符号都返回 **501 `research_unavailable`**：本部署没有财报上游。
/// 不区分"这个符号有没有财报"——那需要上游才答得出来，猜一个 404 会让页面
/// 显示"没有这家公司"（比"功能未接入"更误导）。
pub async fn quarter(
    State(_state): State<AppState>,
    _principal: Principal,
    AxumPath(raw_symbol): AxumPath<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let symbol = normalize_symbol(&raw_symbol)?;
    Err(ApiError::not_implemented_with(json!({
        "code": "research_unavailable",
        "message": "本部署未接入财报数据源（SEC/EDGAR 或行情商 fundamentals），暂不提供季度研究",
        "symbol": symbol,
        "hint": "接入上游后同一路径返回 quarter 形状（symbol/selected/metrics/…）",
    })))
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use roostbot_core::{Env, Settings};
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;
    use crate::state::AppState;

    fn test_settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-research-{}", Uuid::now_v7())),
            market_base_url: None,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn test_state() -> AppState {
        AppState::builder(test_settings(), None).build()
    }

    /// A4：正常调用 → 501 + `research_unavailable`，且**没有任何财报字段**
    /// （不伪造 `metrics` / `selected`）。
    #[tokio::test]
    async fn quarter_reports_the_honest_unavailable() {
        let error = quarter(
            State(test_state()),
            Principal {
                user_id: "alice".to_owned(),
            },
            AxumPath("nvda".to_owned()),
        )
        .await
        .expect_err("没有上游就只能是错误");

        assert_eq!(error.status(), StatusCode::NOT_IMPLEMENTED);
        let detail = error.detail_json();
        assert_eq!(detail["code"], "research_unavailable");
        assert_eq!(detail["symbol"], "NVDA", "符号按前端习惯大写");
        assert!(
            detail.get("metrics").is_none() && detail.get("selected").is_none(),
            "不能出现伪造的财报字段: {detail}"
        );
        assert!(
            detail["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty())
        );
    }

    /// A4：未知符号与已知符号同形——"有没有财报"只有上游答得出，不能猜 404。
    #[tokio::test]
    async fn unknown_symbol_is_not_a_fake_404() {
        let error = quarter(
            State(test_state()),
            Principal {
                user_id: "alice".to_owned(),
            },
            AxumPath("nope".to_owned()),
        )
        .await
        .expect_err("501");
        assert_eq!(error.status(), StatusCode::NOT_IMPLEMENTED);
        assert_eq!(error.detail_json()["code"], "research_unavailable");
    }

    /// A4：未授权 → 401（先鉴权，再谈数据源有没有接）。
    #[tokio::test]
    async fn quarter_requires_a_bearer() {
        let app = crate::router::router(test_state());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/research/quarter/NVDA")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// A4：带 Bearer 走完整路由 → 501 + JSON `detail.code`（形状与页面读取一致）。
    #[tokio::test]
    async fn quarter_over_http_is_501_with_the_code() {
        let app = crate::router::router(test_state());
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/research/quarter/NVDA")
                    .header("authorization", "Bearer alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求");
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        let body = response
            .into_body()
            .collect()
            .await
            .expect("读体")
            .to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).expect("JSON");
        assert_eq!(json["detail"]["code"], "research_unavailable");
        assert_eq!(json["detail"]["symbol"], "NVDA");
    }
}
