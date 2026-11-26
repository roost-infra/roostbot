//! `GET /api/v1/models`：按套餐过滤后的模型清单。
//!
//! 逐条规则见 `docs/contracts/model-catalog.md` §3：
//! `visible: false` 不返回；`tier > plan_tier` 返回但 `locked: true`；
//! 平台 key 未配置 → `available: false`（**不隐藏**，让前端能解释原因）。

use axum::Json;
use axum::extract::State;
use serde_json::json;

use crate::auth::{Principal, plan_tier};
use crate::state::AppState;
use axum::http::Method;
use axum::routing::get;

use crate::routes::{Module, Route, route};

pub const ROUTES: &[Route] = &[
    // 前端调 `/api/v1/models`；`/v1/models` 是契约文档里的简写，保留别名。
    route(Method::GET, "/api/v1/models", || get(list_models)),
    route(Method::GET, "/v1/models", || get(list_models)),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

pub async fn list_models(
    State(state): State<AppState>,
    principal: Principal,
) -> Json<serde_json::Value> {
    let plan_tier = plan_tier(state.stores.user.as_ref(), &principal).await;
    let mut models = state.catalog.list_for_tier(plan_tier);
    // 构造失败过的模型：下一次列表可见地标成不可用。
    for model in &mut models {
        if state.is_model_unavailable(&model.key) {
            model.available = false;
        }
    }
    Json(json!({
        "models": models,
        "plan_tier": plan_tier,
        "default": state.catalog.default_key(),
    }))
}
