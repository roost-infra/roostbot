//! 内置 Bot 市场的错误：响应形状由本模块拥有，不挤进 [`crate::error::ApiError`]。
//!
//! 前端（`apps/web/src/pages/Store/api.ts`）只需要 `detail` 里的可读文案，
//! 并区分四种状态码：
//! - 404：模板 slug 不存在 / 工作区不是自己的（`workspace_not_found`）；
//! - 400：Home 工作区（`market_home_workspace`），Home 放着派生的 Chief of Staff；
//! - 409：工作区满 20 个（`market_workspace_full`）/ 名字被占（`market_name_taken`）；
//! - 500：编进二进制的目录坏了（部署问题，不是客户端的错）。
//!
//! 存储 / bot 校验的错误沿用它们自己的出口，这里只做转发。

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::error::ApiError;
use crate::error::bot::BotError;

#[derive(Debug)]
pub enum BotMarketError {
    /// 404：这个 build 没有该模板。
    TemplateNotFound,
    /// 404：工作区不存在或不属于当前用户（不泄露别人的工作区是否存在）。
    WorkspaceNotFound,
    /// 400：请求体 / 路径参数非法。
    InvalidRequest(Value),
    /// 400：Home 工作区不能装（Home 的派生身份是 CoS）。
    HomeWorkspace,
    /// 409：工作区已经有 20 个 bot。
    WorkspaceFull { limit: usize },
    /// 409：候选名字都被占用（`name`、`name 2` … `name 6`）。
    NameTaken { name: String },
    /// 500：内置目录解析 / 校验失败。
    CatalogUnavailable(String),
    /// 透传 bot 领域错误（`bots_service::create` 的校验 / 上限）。
    Bot(BotError),
    /// 跨模块错误（鉴权 / 存储），沿用 [`ApiError`] 的出口。
    Api(ApiError),
}

impl BotMarketError {
    #[must_use]
    pub fn catalog(error: impl std::fmt::Display) -> Self {
        Self::CatalogUnavailable(error.to_string())
    }

    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::TemplateNotFound | Self::WorkspaceNotFound => StatusCode::NOT_FOUND,
            Self::InvalidRequest(_) | Self::HomeWorkspace => StatusCode::BAD_REQUEST,
            Self::WorkspaceFull { .. } | Self::NameTaken { .. } => StatusCode::CONFLICT,
            Self::CatalogUnavailable(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Bot(err) => err.status(),
            Self::Api(err) => err.status(),
        }
    }

    #[must_use]
    pub fn detail_json(&self) -> Value {
        match self {
            Self::TemplateNotFound => json!({
                "code": "market_bot_not_found",
                "message": "这个 build 没有该 Bot 模板。",
            }),
            Self::WorkspaceNotFound => json!({
                "code": "workspace_not_found",
                "message": "工作区不存在，或不属于当前用户。",
            }),
            Self::InvalidRequest(detail) => detail.clone(),
            Self::HomeWorkspace => json!({
                "code": "market_home_workspace",
                "message": "Home 工作区放着 Chief of Staff；请把 Bot 装到别的工作区。",
            }),
            Self::WorkspaceFull { limit } => json!({
                "code": "market_workspace_full",
                "message": format!("这间工作区最多放 {limit} 个 Bot；先删一个再装。"),
                "limit": limit,
            }),
            Self::NameTaken { name } => json!({
                "code": "market_name_taken",
                "message": "这个名字在这间工作区已被占用；换一个名字再试。",
                "name": name,
            }),
            Self::CatalogUnavailable(reason) => json!({
                "code": "market_catalog_invalid",
                "message": "内置 Bot 目录不合法（部署问题）。",
                "reason": reason,
            }),
            Self::Bot(err) => err.detail_json(),
            Self::Api(err) => err.detail_json(),
        }
    }
}

impl IntoResponse for BotMarketError {
    fn into_response(self) -> Response {
        match self {
            Self::Bot(err) => err.into_response(),
            Self::Api(err) => err.into_response(),
            other => {
                let status = other.status();
                let detail = other.detail_json();
                if status.is_server_error() {
                    tracing::error!(status = %status, detail = %detail, "Bot 市场请求失败");
                }
                (status, Json(json!({ "detail": detail }))).into_response()
            }
        }
    }
}

impl From<BotError> for BotMarketError {
    fn from(err: BotError) -> Self {
        Self::Bot(err)
    }
}

impl From<roostbot_store::StoreError> for BotMarketError {
    fn from(err: roostbot_store::StoreError) -> Self {
        Self::Api(err.into())
    }
}
