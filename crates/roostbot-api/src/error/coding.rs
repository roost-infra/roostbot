//! Coding / GitHub 连接器的错误出口（AGENTS.md 第 5 条：handler 不拼状态码）。
//!
//! 上游分类 → HTTP：
//!
//! | 领域错误 | HTTP | `detail.code` |
//! |---|---|---|
//! | `Unauthorized` | 401 | （字符串 detail；token 已失效） |
//! | `Forbidden` | 403 | `github_forbidden` |
//! | `NotFound` | 404 | （字符串 detail） |
//! | `Conflict` | 409 | `coding_conflict` |
//! | `NotConnected` | 409 | `github_not_connected` |
//! | `RateLimited` | 429 | （字符串 detail + `Retry-After`） |
//! | `InvalidRepo` / `InvalidRequest` | 400 | （字符串 detail） |
//! | `Unavailable` | 502 | `github_unavailable` |
//! | `InvalidResponse` | 502 | `github_invalid_response` |
//!
//! 502 而不是 500：上游坏了不是本服务的 bug，客户端可以重试。

use axum::http::StatusCode;
use roostbot_coding::CodingError;
use serde_json::json;

use crate::error::ApiError;

impl From<CodingError> for ApiError {
    fn from(err: CodingError) -> Self {
        match err {
            CodingError::InvalidRepo(message) | CodingError::InvalidRequest(message) => {
                Self::BadRequest(message)
            }
            CodingError::Unauthorized => Self::Unauthorized("GitHub token 无效或已过期".to_owned()),
            CodingError::Forbidden(message) => {
                Self::forbidden_with(json!({"code": "github_forbidden", "message": message}))
            }
            CodingError::NotFound => Self::NotFound("GitHub 资源不存在".to_owned()),
            CodingError::Conflict(message) => {
                Self::conflict_with(json!({"code": "coding_conflict", "message": message}))
            }
            CodingError::NotConnected => Self::conflict_with(json!({
                "code": "github_not_connected",
                "message": "这个工作区还没有连接 GitHub",
            })),
            CodingError::RateLimited { retry_after_secs } => {
                Self::TooManyRequests(format!("GitHub 上游限流，{retry_after_secs} 秒后重试"))
            }
            CodingError::Unavailable(message) => Self::Structured {
                status: StatusCode::BAD_GATEWAY,
                message: "GitHub 上游不可用".to_owned(),
                detail: json!({"code": "github_unavailable", "message": message}),
            },
            CodingError::InvalidResponse(message) => Self::Structured {
                status: StatusCode::BAD_GATEWAY,
                message: "GitHub 回包无法解析".to_owned(),
                detail: json!({"code": "github_invalid_response", "message": message}),
            },
        }
    }
}
