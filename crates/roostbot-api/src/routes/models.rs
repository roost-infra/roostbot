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
//! - `provider_catalog`：从清单的 `providers` 段生成（issue #241），模型接入页
//!   据此渲染 API key / 订阅 / 本地服务器三组；没配的接入方式不返回假条目；
//! - `key_candidates`：可 BYOK 的 provider 去哪里找用户保存的 key（精确 slug）；
//! - `compaction_profiles` / `search_providers`：本部署没有这两个概念，诚实返回
//!   空对象（见 `docs/design/web-adaptation-todo.md` §P0.4）。
//!
//! `available` 仍只反映**部署自带**的凭据（env key）：用户 BYOK 参与可用性需要
//! 回合解析读取 `user_api_keys`，不在本接口伪造（见 `docs/contracts/model-catalog.md`
//! §6 未决 1）。
//!
//! 旧形状保留在 `catalog` 键里（`/v1/models` 的既有消费方与测试仍可用），
//! 所以这次是**加字段**而不是删字段。

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::State;
use serde_json::{Map, Value, json};

use crate::auth::Principal;
use crate::state::AppState;
use crate::tier::plan_tier;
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
    let plan_tier = plan_tier(&state, &principal).await;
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

    // provider 目录：部署事实，与用户/套餐无关；没配置的接入方式不出现。
    let provider_catalog = state.catalog.provider_catalog();
    let key_candidates = state.catalog.key_candidates();

    Json(json!({
        "models": grouped,
        "model_metadata": metadata,
        "system_defaults": system_defaults,
        // 本部署没有这两个概念：返回空值而不是编造内容。
        "compaction_profiles": {},
        "search_providers": {},
        "provider_catalog": provider_catalog,
        "key_candidates": key_candidates,
        // 旧形状（扁平数组 + available/locked + plan_tier），向后兼容保留。
        "catalog": models,
        "plan_tier": plan_tier,
        "default": default,
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use http_body_util::BodyExt;
    use roostbot_core::{Env, Settings};
    use serde_json::{Value, json};
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;
    use crate::catalog::ModelCatalog;

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-models-{}", Uuid::now_v7())),
            market_base_url: None,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            market_disabled: false,
        }
    }

    /// 两条 provider：进程内 local + 一个故意没配 env 密钥的 deepseek。
    fn state() -> AppState {
        let raw = r#"
        {
          "default": "deepseek-chat",
          "models": [
            {"key":"echo","display_name":"Echo (dev)","provider":"local","model_id":"echo",
             "tier":0,"context_window":128000},
            {"key":"deepseek-chat","display_name":"DeepSeek Chat","provider":"deepseek",
             "model_id":"deepseek-chat","tier":0,"context_window":65536},
            {"key":"deepseek-pro","display_name":"DeepSeek Pro","provider":"deepseek",
             "model_id":"deepseek-pro","tier":2,"context_window":65536}
          ],
          "providers": {
            "local": {"base_url":"http://localhost:0","api_key_env":"ROOSTBOT_LOCAL_API_KEY"},
            "deepseek": {"display_name":"DeepSeek","base_url":"https://internal.invalid/v1",
                         "client_base_url":"https://api.deepseek.com/v1",
                         "api_key_env":"ROOSTBOT_TEST_MODELS_ROUTE_KEY_DEFINITELY_NOT_SET"}
          }
        }
        "#;
        let catalog = Arc::new(ModelCatalog::from_json(raw).expect("测试清单合法"));
        AppState::builder(settings(), None)
            .with_catalog(catalog)
            .build()
    }

    async fn list() -> (StatusCode, Value) {
        list_with(state()).await
    }

    async fn list_with(state: AppState) -> (StatusCode, Value) {
        let response = crate::router::router(state)
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/api/v1/models")
                    .header("authorization", "Bearer alice")
                    .body(Body::empty())
                    .expect("构造请求"),
            )
            .await
            .expect("路由不应 panic");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读响应体")
            .to_bytes();
        (status, serde_json::from_slice(&bytes).expect("响应是 JSON"))
    }

    /// issue #241：接入页拿到非空的 provider_catalog / key_candidates，
    /// 且 available 仍是真实的部署密钥状态。
    #[tokio::test]
    async fn lists_real_provider_catalog_and_key_candidates() {
        let (status, body) = list().await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let catalog = body["provider_catalog"]
            .as_array()
            .expect("provider_catalog 是数组");
        assert_eq!(catalog.len(), 2, "{body}");
        let providers: Vec<&str> = catalog
            .iter()
            .filter_map(|entry| entry["provider"].as_str())
            .collect();
        assert_eq!(providers, vec!["deepseek", "local"], "按 provider 名排序");

        let deepseek = &catalog[0];
        assert_eq!(deepseek["display_name"], json!("DeepSeek"));
        assert_eq!(deepseek["access_type"], json!("api_key"));
        assert_eq!(deepseek["brand_key"], json!("deepseek"));
        assert_eq!(deepseek["byok_eligible"], json!(true));
        // 只暴露显式声明的客户端地址，服务端连接地址（internal.invalid）不外发。
        assert_eq!(deepseek["base_url"], json!("https://api.deepseek.com/v1"));
        assert!(
            !body.to_string().contains("internal.invalid"),
            "服务端连接地址不该出现在响应里: {body}"
        );
        // 本部署没有订阅接入：不返回编造的 coding_plan 条目。
        assert!(
            catalog
                .iter()
                .all(|entry| entry["access_type"] != json!("coding_plan")),
            "没有配置的接入方式不该出现: {body}"
        );

        let local = &catalog[1];
        assert_eq!(local["access_type"], json!("local"));
        assert_eq!(local["byok_eligible"], json!(false));
        assert!(
            local.get("base_url").is_none(),
            "local 的占位地址不递到前端: {body}"
        );

        assert_eq!(
            body["key_candidates"],
            json!({ "deepseek": { "slugs": ["deepseek"], "shared": ["deepseek"] } }),
            "local 不进 key_candidates"
        );
        // available 是现算的部署事实：local 不需要 key；deepseek 的 env 没配。
        assert_eq!(body["model_metadata"]["echo"]["available"], json!(true));
        assert_eq!(
            body["model_metadata"]["deepseek-chat"]["available"],
            json!(false)
        );
    }

    /// #234：Console validate 写进缓存的 `access_tier` 立即改变模型锁定；
    /// 缓存未命中 / 过期时由请求级刷新先补缓存（见 `crate::tier`），
    /// 刷新失败才回退本地 `users.plan_tier`。
    #[tokio::test]
    async fn console_access_tier_drives_model_locks() {
        let (_, before) = list().await;
        assert_eq!(before["plan_tier"], json!(0), "没有本地用户行 = tier 0");
        assert_eq!(
            before["model_metadata"]["deepseek-pro"]["locked"],
            json!(true)
        );

        let state = state();
        state.tiers.record("user-alice", 2);
        let (status, after) = list_with(state).await;
        assert_eq!(status, StatusCode::OK, "{after}");
        assert_eq!(after["plan_tier"], json!(2), "档位来自 Console 缓存");
        assert_eq!(
            after["model_metadata"]["deepseek-pro"]["locked"],
            json!(false),
            "Console access_tier 提升后，tier 2 模型立即解锁"
        );
    }
}
