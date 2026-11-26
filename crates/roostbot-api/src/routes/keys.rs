//! 用户 BYOK 的 provider 列表（批次 9a）：`GET /api/v1/keys`。
//!
//! **复用 `user_api_keys`**（批次 2 已落地的表与 `UserStore`），不新建表：
//! 数据来源就是 [`roostbot_store::UserStore::list_api_keys`]，与
//! `GET /api/v1/users/me/api-keys` 是同一份记录。
//!
//! 安全底线与用户中心一致：**只回显 provider / 指纹 / 创建时间**，
//! 明文与密文都不出现在响应里（存储层本身也没有明文）。
//!
//! 与 `users/me/api-keys` 的差别只在视角：那边是"我一直有哪些 key"，
//! 这里是"选模型时可以信赖哪些 provider"，所以额外给一个扁平的 `providers`
//! 数组（前端选择器直接 includes 判断）。

use axum::Json;
use axum::extract::State;
use axum::http::Method;
use axum::routing::get;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[route(Method::GET, "/api/v1/keys", || get(list_keys))];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// `GET /api/v1/keys`
///
/// ```jsonc
/// {
///   "providers": ["anthropic", "openai"],           // 扁平，供 includes 判断
///   "keys": [{"provider": "anthropic", "fingerprint": "sha256:…", "created_at": "…"}]
/// }
/// ```
pub async fn list_keys(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let keys = state.stores.user.list_api_keys(&principal.user_id).await?;
    let providers: Vec<&str> = keys.iter().map(|key| key.provider.as_str()).collect();
    let keys: Vec<Value> = keys
        .iter()
        .map(|key| {
            json!({
                "provider": key.provider,
                "fingerprint": key.fingerprint,
                "created_at": key.created_at,
            })
        })
        .collect();
    Ok(Json(json!({ "providers": providers, "keys": keys })))
}
