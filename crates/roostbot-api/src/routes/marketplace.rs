//! 插件市场（issue #34，1 条）：`GET /api/v1/marketplace` 读**编进二进制**的目录。
//!
//! 目录 = `assets/plugins/<pack>/plugin.json`（10 个包：9 个从 dsalpha 迁来 +
//! `quant-mcp`），由 [`crate::plugin_catalog`] 解析。响应形状对齐前端
//! `MarketplaceResponse`（`apps/web/src/pages/ChatAgent/utils/api/marketplace.ts`）：
//!
//! - `entries` 是条目（不是旧的 `plugins` 键）；
//! - `configured: true`，`vocabulary` 为空表（这些包没有资产 × 地区覆盖矩阵）；
//! - 额外回 `source: "bundled"`，标记"编进二进制"而不是运维放的
//!   `marketplace.json`。旧的 `{"plugins": [], "source": "static"}` 已废弃
//!   ——前端从来读的是 `entries`。
//!
//! 与 Bot 市场 `/api/v1/market/bots` 是两回事：那是 Bot 模板，这里是插件目录。
//!
//! 目录坏了 → 500 `marketplace_invalid`：构建期资产解析失败是 bug，不能伪装成
//! "目录为空"，否则市场页面只会静默空着。

use axum::Json;
use axum::http::Method;
use axum::routing::get;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::plugin::PluginError;
use crate::plugin_catalog;
use crate::routes::{Module, Route, route};

pub const ROUTES: &[Route] = &[route(Method::GET, "/api/v1/marketplace", || {
    get(list_marketplace)
})];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// `GET /api/v1/marketplace`
pub async fn list_marketplace(_principal: Principal) -> Result<Json<Value>, PluginError> {
    plugin_catalog::response().map(Json).map_err(|reason| {
        PluginError::Internal(json!({
            "code": "marketplace_invalid",
            "reason": reason,
            "hint": "assets/plugins/<pack>/plugin.json 必须能解析",
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 路由读的是内置目录，不是 `marketplace.json`：响应对齐前端形状。
    #[test]
    fn bundled_catalog_uses_the_frontend_shape() {
        let response = plugin_catalog::response().expect("内置目录必须可解析");
        assert_eq!(response["configured"], true);
        assert_eq!(
            response["source"], "bundled",
            "source 从 static 改为 bundled"
        );
        assert_eq!(response["entries"].as_array().map(Vec::len), Some(10));
        assert!(
            response.get("plugins").is_none(),
            "前端读 entries；旧 plugins 键已废弃"
        );
    }
}
