//! `GET /api/v1/models`：按套餐过滤后的模型清单。
//!
//! 逐条规则见 `docs/contracts/model-catalog.md` §3：
//! `visible: false` 不返回；`tier > plan_tier` 返回但 `locked: true`；
//! 平台 key 未配置 → `available: false`（**不隐藏**，让前端能解释原因）。
//!
//! ## 形状（P0.4）
//!
//! dsalpha 的 `ModelsResponse`（`apps/web/src/api/model.ts`）比我们原来的
//! `{models: [ModelView]}` 大得多。这里只实现**模型选择器真正读的字段**：
//!
//! - `models`: `{provider: {models: [key]}}` —— `useAllModels`/`ModelSelector`
//!   按 provider 分组渲染 `<optgroup>`；
//! - `model_metadata`: 每个模型一条，至少 `provider`（访问过滤按它分组）、
//!   `display_name`、`tier`（前端据此判 locked）。选择器还读 `reasoning_efforts`；
//! - `system_defaults.default_model`：目录里的默认 key（空目录时省略）；
//! - `compaction_profiles` / `search_providers` / `provider_catalog` /
//!   `key_candidates`：**本部署没有这些概念，诚实返回空对象/空数组**，
//!   不编造元数据（见 `docs/design/web-adaptation-todo.md` §P0.4）。
//!
//! 旧形状保留在 `catalog` 键里（`/v1/models` 的既有消费方与测试仍可用），
//! 所以这次是**加字段**而不是删字段。

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::State;
use serde_json::{Map, Value, json};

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

    // 前端要的是"按 provider 分组"的 map，不是扁平数组。
    let mut groups: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut metadata = Map::new();
    for model in &models {
        groups
            .entry(model.provider.as_str())
            .or_default()
            .push(model.key.as_str());
        let mut entry = Map::new();
        entry.insert("provider".to_owned(), json!(model.provider));
        entry.insert("display_name".to_owned(), json!(model.display_name));
        entry.insert("tier".to_owned(), json!(model.tier));
        // 不在 `ModelMetadataEntry` 里、但目录里有的事实：多字段是允许的，
        // 丢了反而让前端没法解释"为什么这个模型跑不了"。
        entry.insert("context_window".to_owned(), json!(model.context_window));
        entry.insert("available".to_owned(), json!(model.available));
        entry.insert("locked".to_owned(), json!(model.locked));
        // 空数组 = 该模型没有推理档位；按前端约定"缺省 = 不渲染选择器"。
        if !model.reasoning_efforts.is_empty() {
            entry.insert(
                "reasoning_efforts".to_owned(),
                json!(model.reasoning_efforts),
            );
        }
        metadata.insert(model.key.clone(), Value::Object(entry));
    }

    let grouped: Map<String, Value> = groups
        .into_iter()
        .map(|(provider, keys)| (provider.to_owned(), json!({ "models": keys })))
        .collect();

    let default = state.catalog.default_key();
    let roles = state.catalog.role_defaults();
    let system_defaults = if default.is_empty() {
        json!({})
    } else {
        // issue #244：角色也暴露给前端（`SystemDefaults` 已读这些键）。
        // 空角色已按回退规则展开，前端拿到的是可直接展示/写回的 key。
        json!({
            "default_model": roles.default_model,
            "background_model": roles.background_model,
            "compaction_model": roles.compaction_model,
            "fetch_model": roles.fetch_model,
            "fallback_models": roles.fallback_models,
        })
    };

    Json(json!({
        "models": grouped,
        "model_metadata": metadata,
        "system_defaults": system_defaults,
        // 未实现的目录：返回空值而不是编造内容。
        "compaction_profiles": {},
        "search_providers": {},
        "provider_catalog": [],
        "key_candidates": {},
        // 旧形状（扁平数组 + available/locked + plan_tier），向后兼容保留。
        "catalog": models,
        "plan_tier": plan_tier,
        "default": default,
    }))
}
