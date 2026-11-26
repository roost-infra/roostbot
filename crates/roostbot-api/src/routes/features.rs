//! 能力开关（批次 9a）：`GET /api/v1/features` + `PUT /api/v1/features/{key}`。
//!
//! **v1 是进程内静态清单**：开关只影响"前端要不要显示某块功能"，不参与鉴权，
//! 也不落库（没有 features 表）。`PUT` 的值存在进程内存里，重启回到默认值——
//! 这是有意的占位：真正需要持久化的开关属于计费 / 灰度批次，届时换掉
//! [`OVERRIDES`] 一处即可，响应形状不变。
//!
//! 为什么把"没做的集成"也列出来（值为 `false`）：前端据此决定是否渲染入口，
//! 比"404 才知道没做"更可解释；同时这是"批次 9a 明确不做"的机器可读清单。

use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex};

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::Method;
use axum::routing::{get, put};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/features", || get(list_features)),
    route(Method::PUT, "/api/v1/features/{key}", || put(set_feature)),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 已实现（`true`）与明确不做（`false`）的能力开关。
///
/// 顺序即响应顺序（`BTreeMap` / JSON 都是有序的，便于 diff）。
const FEATURES: &[(&str, bool)] = &[
    // 批次 1–5 已落地。
    ("artifacts", true),
    ("artifacts.share", true),
    ("mcp", true),
    ("approvals", true),
    ("byok", true),
    // 批次 9a。
    ("share_links", true),
    ("public_share", true),
    ("subagents", true),
    ("providers", true),
    // 批次 12b：插件 / 市场 / 页面插件 / 内容台（控制面已落地）。
    ("content_desk", true),
    ("marketplace", true),
    ("page_plugins", true),
    ("plugins", true),
    // 仍未做的集成（需要三方账号 / 容器 / roost-console）。
    // `billing` 仍为 false：转发已实现（未配 console 时 503），但计费本体不在本批。
    ("billing", false),
    ("calendar", false),
    ("claude_code", false),
    ("computers", false),
    ("connected_apps", false),
    ("oauth", false),
    ("wechat", false),
];

/// 进程内覆盖（`PUT` 写的值）。**重启即失效**，见模块文档。
static OVERRIDES: LazyLock<Mutex<BTreeMap<String, bool>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// 当前生效的开关：静态清单 + 进程内覆盖。
fn features() -> Value {
    let overrides = OVERRIDES.lock().expect("能力开关锁未被毒化");
    let mut merged: BTreeMap<&str, bool> = FEATURES.iter().copied().collect();
    for (key, enabled) in overrides.iter() {
        // 只覆盖已知键：拼错的 key 不应该凭空长出一个开关。
        if let Some(slot) = merged.get_mut(key.as_str()) {
            *slot = *enabled;
        }
    }
    Value::Object(
        merged
            .into_iter()
            .map(|(key, enabled)| (key.to_owned(), Value::Bool(enabled)))
            .collect(),
    )
}

#[derive(Debug, Deserialize)]
pub struct SetFeatureBody {
    pub enabled: bool,
}

/// `GET /api/v1/features` —— `{"features": {"<key>": bool}}`。
pub async fn list_features(State(_state): State<AppState>, _principal: Principal) -> Json<Value> {
    Json(json!({ "features": features() }))
}

/// `PUT /api/v1/features/{key}` —— 已知键才允许改；未知键 400（不静默创建）。
pub async fn set_feature(
    State(_state): State<AppState>,
    _principal: Principal,
    AxumPath(key): AxumPath<String>,
    Json(body): Json<SetFeatureBody>,
) -> Result<Json<Value>, ApiError> {
    let known = FEATURES.iter().any(|(name, _)| *name == key);
    if !known {
        return Err(ApiError::BadRequest(format!("未知的能力开关: {key}")));
    }
    OVERRIDES
        .lock()
        .expect("能力开关锁未被毒化")
        .insert(key.clone(), body.enabled);
    Ok(Json(json!({ "key": key, "enabled": body.enabled })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_feature_has_a_documented_state() {
        // 明确不做的集成必须在清单里以 false 出现，前端才知道要隐藏入口。
        for deferred in [
            "billing",
            "wechat",
            "oauth",
            "claude_code",
            "connected_apps",
        ] {
            assert!(
                FEATURES
                    .iter()
                    .any(|(key, enabled)| *key == deferred && !*enabled),
                "{deferred} 应作为 false 列出"
            );
        }
        // 已实现的能力必须是 true（含批次 12b 的插件控制面）。
        for implemented in [
            "public_share",
            "plugins",
            "marketplace",
            "page_plugins",
            "content_desk",
        ] {
            assert!(
                FEATURES
                    .iter()
                    .any(|(key, enabled)| *key == implemented && *enabled),
                "{implemented} 应作为 true 列出"
            );
        }
    }
}
