//! 模型 provider 列表（批次 9a）：**只读 `models.json`，不建表**。
//!
//! 三条路由对应前端"模型目录与密钥测试"的调用点：
//! - `GET /providers/{provider}/models`：该 provider 的全部可见模型
//!   （`locked` / `available` 现算，规则与 `GET /v1/models` 同一处）；
//! - `GET /providers/{provider}/available-models`：其中**当前套餐可用**的子集
//!   （`available && !locked`），给"选择器只列能用的"用；
//! - `POST /providers/custom/models`：v1 **不实现**（见下）。
//!
//! 自定义模型为什么不在这里落内存：它必须参与模型解析（`ThreadSettings.model`
//! 校验、provider 适配器构造），进程内假条目会让前端"看得见但发不出消息"。
//! 持久化位置（写回 `models.json` 或自定义模型表）属于后续批次，所以这里诚实回
//! 501，而不是假装成功。
//!
//! **密钥永不出现**：响应只有 `models.json` 里的公开字段，`api_key_env` 与
//! 环境变量值都不回显。

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::Method;
use axum::routing::{get, post};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::{Principal, plan_tier};
use crate::error::ApiError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/providers/{provider}/models", || {
        get(list_models)
    }),
    route(
        Method::GET,
        "/api/v1/providers/{provider}/available-models",
        || get(list_available_models),
    ),
    route(Method::POST, "/api/v1/providers/custom/models", || {
        post(create_custom_model)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

fn unknown_provider(provider: &str) -> ApiError {
    ApiError::not_found_with(json!({
        "code": "provider_not_found",
        "provider": provider,
    }))
}

fn provider_models(
    state: &AppState,
    provider: &str,
    plan_tier: u32,
    available_only: bool,
) -> Result<Value, ApiError> {
    if !state.catalog.has_provider(provider) {
        return Err(unknown_provider(provider));
    }
    let mut models = state.catalog.list_for_provider(provider, plan_tier);
    if available_only {
        models.retain(|model| model.available && !model.locked);
    }
    Ok(json!({
        "provider": provider,
        "plan_tier": plan_tier,
        "models": models,
    }))
}

/// `GET /api/v1/providers/{provider}/models`
pub async fn list_models(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(provider): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let tier = plan_tier(state.stores.user.as_ref(), &principal).await;
    Ok(Json(provider_models(&state, &provider, tier, false)?))
}

/// `GET /api/v1/providers/{provider}/available-models`
pub async fn list_available_models(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(provider): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let tier = plan_tier(state.stores.user.as_ref(), &principal).await;
    Ok(Json(provider_models(&state, &provider, tier, true)?))
}

/// 自定义模型的请求体（README 里承诺的字段 + 目录里已有的字段）。
#[derive(Debug, Default, Deserialize)]
pub struct CustomModelBody {
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub context_window: Option<u32>,
    #[serde(default)]
    pub base_url: Option<String>,
}

/// `POST /api/v1/providers/custom/models` —— **v1 未实现（501）**。
///
/// 先校验请求体，字段齐全时直接说明原因；字段不全按 400 处理，
/// 免得客户端以为"是没填对"。
pub async fn create_custom_model(
    State(_state): State<AppState>,
    _principal: Principal,
    Json(body): Json<CustomModelBody>,
) -> Result<Json<Value>, ApiError> {
    let missing: Vec<&str> = [
        ("provider", body.provider.as_deref()),
        ("key", body.key.as_deref()),
        ("display_name", body.display_name.as_deref()),
        ("model_id", body.model_id.as_deref()),
    ]
    .into_iter()
    .filter(|(_, value)| value.is_none_or(|value| value.trim().is_empty()))
    .map(|(field, _)| field)
    .collect();
    if !missing.is_empty() {
        return Err(ApiError::bad_request_with(json!({
            "code": "invalid_custom_model",
            "missing": missing,
        })));
    }
    Err(ApiError::NotImplemented(
        "自定义模型需要持久化（写回 models.json 或建表），v1 暂不支持".to_owned(),
    ))
}
