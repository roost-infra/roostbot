//! SEC 文档代理（issue #201）。
//!
//! `GET /api/v1/sec-proxy/document?url=…` 供前端 filing viewer 的 iframe 使用。
//! iframe 不会带 `Authorization`，所以这个端点**不要求 Bearer**；它也不读用户
//! 数据，安全边界只有两条：
//!
//! 1. **只代理白名单域**：HTTPS 的 `sec.gov` 及其子域，重定向逐跳校验（见
//!    [`crate::sec_fetch`]），这是防 SSRF 的唯一闸门；
//! 2. **只回 PDF / HTML**，并给这两种内容都加上禁止脚本的 CSP 与 `nosniff`，
//!    避免把 SEC 页面里的脚本带进应用源。
//!
//! 上游错误统一 502；白名单外是 403（机器可读 `host_not_allowed`），URL 形状
//! 不合法是 400。内容类型不支持是 415。

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{Method, StatusCode, header};
use axum::response::Response;
use axum::routing::get;
use serde::Deserialize;
use serde_json::json;

use crate::error::ApiError;
use crate::routes::{Module, Route, route};
use crate::sec_fetch::{SecFetchError, UrlRejection, validate_document_url};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[route(Method::GET, "/api/v1/sec-proxy/document", || {
    get(proxy_document)
})];

#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

#[derive(Debug, Deserialize)]
pub struct DocumentQuery {
    #[serde(default)]
    pub url: Option<String>,
}

/// 只接受这两种内容；其余一律 415（不要把任意上游字节透传成应用源的内容）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DocumentKind {
    Pdf,
    Html,
}

fn document_kind(content_type: Option<&str>, body: &[u8]) -> Option<DocumentKind> {
    let essence = content_type
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match essence.as_str() {
        "application/pdf" => Some(DocumentKind::Pdf),
        "text/html" | "application/xhtml+xml" => Some(DocumentKind::Html),
        // 上游偶尔不给 Content-Type：按文件头兜底，仍只放行 PDF / HTML。
        "" => {
            if body.starts_with(b"%PDF-") {
                Some(DocumentKind::Pdf)
            } else if sniff_html(body) {
                Some(DocumentKind::Html)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn sniff_html(body: &[u8]) -> bool {
    let head = &body[..body.len().min(1024)];
    let lowered: Vec<u8> = head.to_ascii_lowercase();
    lowered.windows(6).any(|window| window == b"<html>")
        || lowered.windows(5).any(|window| window == b"<html")
}

/// 禁止脚本 / 插件 / 表单；只允许文档自身的内联样式与安全图片。
const DOCUMENT_CSP: &str = "default-src 'none'; img-src 'self' data: https:; \
    style-src 'unsafe-inline'; font-src data:; script-src 'none'; object-src 'none'; \
    base-uri 'none'; form-action 'none'; frame-ancestors 'self'";

/// `GET /api/v1/sec-proxy/document?url=…`
pub async fn proxy_document(
    State(state): State<AppState>,
    Query(query): Query<DocumentQuery>,
) -> Result<Response, ApiError> {
    let Some(raw) = query.url else {
        return Err(ApiError::bad_request_with(json!({
            "code": "invalid_url",
            "message": "缺少 url 参数",
        })));
    };
    let url = validate_document_url(&raw).map_err(|reason| match reason {
        UrlRejection::UnsafeShape => ApiError::bad_request_with(json!({
            "code": "invalid_url",
            "message": "url 必须是 https、无凭据、使用默认端口的绝对地址",
            "url": raw,
        })),
        UrlRejection::HostNotAllowed => ApiError::forbidden_with(json!({
            "code": "host_not_allowed",
            "message": "只代理 sec.gov 及其子域的文档",
            "host": url_host(&raw),
        })),
    })?;

    let fetched = state
        .sec_fetcher
        .fetch(url.as_str())
        .await
        .map_err(upstream_error)?;
    let Some(kind) = document_kind(fetched.content_type.as_deref(), &fetched.body) else {
        return Err(ApiError::unsupported_media_type_with(json!({
            "code": "unsupported_content_type",
            "message": "SEC 文档代理只返回 PDF 或 HTML",
            "content_type": fetched.content_type,
        })));
    };

    let content_type = match kind {
        DocumentKind::Pdf => "application/pdf",
        DocumentKind::Html => "text/html; charset=utf-8",
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_DISPOSITION, disposition(kind))
        .header(header::CACHE_CONTROL, "private, max-age=300")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header("content-security-policy", DOCUMENT_CSP)
        .header("x-frame-options", "SAMEORIGIN")
        .body(Body::from(fetched.body))
        .map_err(|err| ApiError::Internal(format!("构造 SEC 文档响应失败: {err}")))
}

fn disposition(kind: DocumentKind) -> &'static str {
    match kind {
        DocumentKind::Pdf => "inline; filename=\"document.pdf\"",
        DocumentKind::Html => "inline; filename=\"document.html\"",
    }
}

fn url_host(raw: &str) -> Option<String> {
    url::Url::parse(raw)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
}

fn upstream_error(err: SecFetchError) -> ApiError {
    tracing::warn!(error = %err, "SEC 文档抓取失败");
    match err {
        SecFetchError::TooLarge => ApiError::payload_too_large_with(json!({
            "code": "document_too_large",
            "message": "SEC 文档超过代理大小上限",
        })),
        SecFetchError::Request(_) | SecFetchError::Status(_) => ApiError::Structured {
            status: StatusCode::BAD_GATEWAY,
            message: "SEC 文档抓取失败".to_owned(),
            detail: json!({
                "code": "sec_upstream_error",
                "message": "SEC 文档抓取失败",
            }),
        },
    }
}
