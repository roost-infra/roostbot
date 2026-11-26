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

pub async fn list_models(
    State(state): State<AppState>,
    principal: Principal,
) -> Json<serde_json::Value> {
    let plan_tier = plan_tier(state.users.as_ref(), &principal).await;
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
