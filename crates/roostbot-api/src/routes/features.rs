//! 能力开关（批次 9a）：`GET /api/v1/features` + `PUT /api/v1/features/{key}`。
//!
//! **v1 是进程内静态清单**：开关只影响"前端要不要显示某块功能"，不参与鉴权，
//! 也不落库（没有 features 表）。`PUT` 的值存在进程内存里，重启回到默认值——
//! 这是有意的占位：真正需要持久化的开关属于计费 / 灰度批次，届时换掉
//! [`OVERRIDES`] 一处即可，响应形状不变。
//!
//! ## 形状（P0.3）
//!
//! dsalpha 的 `FeatureState`（`apps/web/src/types/api.ts`）要求每条是**对象**：
//! `{key, label, description, tradeoffs, enabled, gate, min_tier, user_override}`。
//! 我们**没有**分档 / 灰度门禁的概念，所以 `gate` 恒为 `"none"`、`min_tier`
//! 恒为 `null`（不编造 tier）；`user_override` 是 `PUT` 写过的原始值（没写过
//! 就是 `null`）。`tradeoffs` 也没有对应的"实验特性代价"文案，恒为 `null`。
//!
//! 为什么把"没做的集成"也列出来（`enabled: false`）：前端据此决定是否渲染
//! 入口，比"404 才知道没做"更可解释；同时这是"明确不做"的机器可读清单。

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

/// 一条开关的静态定义。`enabled` 是部署默认值（用户覆盖见 [`OVERRIDES`]）。
struct FeatureDef {
    key: &'static str,
    label: &'static str,
    description: &'static str,
    enabled: bool,
}

/// 已实现（`true`）与明确不做（`false`）的能力开关。
///
/// 顺序即响应顺序（数组有序，便于 diff）。文案是给人看的，不参与逻辑。
const FEATURES: &[FeatureDef] = &[
    // 批次 1–5 已落地。
    FeatureDef {
        key: "artifacts",
        label: "Artifacts",
        description: "Render and share artifacts produced in a conversation.",
        enabled: true,
    },
    FeatureDef {
        key: "artifacts.share",
        label: "Artifact sharing",
        description: "Share an artifact outside the workspace with a link.",
        enabled: true,
    },
    FeatureDef {
        key: "mcp",
        label: "MCP servers",
        description: "Connect Model Context Protocol servers to a workspace.",
        enabled: true,
    },
    FeatureDef {
        key: "approvals",
        label: "Approvals",
        description: "Pause a turn for the user to approve a tool call.",
        enabled: true,
    },
    FeatureDef {
        key: "byok",
        label: "Bring your own key",
        description: "Run turns on an API key saved to this account.",
        enabled: true,
    },
    // 批次 9a。
    FeatureDef {
        key: "share_links",
        label: "Share links",
        description: "Create read-only links to a thread or workspace.",
        enabled: true,
    },
    FeatureDef {
        key: "public_share",
        label: "Public pages",
        description: "Serve shared threads and workspaces without a sign-in.",
        enabled: true,
    },
    FeatureDef {
        key: "subagents",
        label: "Subagents",
        description: "Let the agent hand work to subagents.",
        enabled: true,
    },
    FeatureDef {
        key: "providers",
        label: "Providers",
        description: "List the models each configured provider offers.",
        enabled: true,
    },
    // 批次 12b：插件 / 市场 / 页面插件 / 内容台（控制面已落地）。
    FeatureDef {
        key: "content_desk",
        label: "Content desk",
        description: "Plan and track content in the platform content desk.",
        enabled: true,
    },
    FeatureDef {
        key: "marketplace",
        label: "Marketplace",
        description: "Browse and install plugins from the marketplace.",
        enabled: true,
    },
    FeatureDef {
        key: "page_plugins",
        label: "Page plugins",
        description: "Mount plugin-provided pages inside the app.",
        enabled: true,
    },
    FeatureDef {
        key: "plugins",
        label: "Plugins",
        description: "Install and manage workspace plugins.",
        enabled: true,
    },
    // P2.1/P2.2：绑定电脑 + 跨电脑迁移已落地，前端可以显示电脑入口。
    FeatureDef {
        key: "computers",
        label: "Computers",
        description: "Attach the user's own machines to run workspaces.",
        enabled: true,
    },
    // 仍未做的集成（需要三方账号 / 容器 / roost-console）。
    // `billing` 仍为 false：转发已实现（未配 console 时 503），但计费本体不在本批。
    FeatureDef {
        key: "billing",
        label: "Billing",
        description: "Plans, invoices and usage-based charges.",
        enabled: false,
    },
    FeatureDef {
        key: "calendar",
        label: "Calendar",
        description: "Read and write the user's calendar.",
        enabled: false,
    },
    FeatureDef {
        key: "claude_code",
        label: "Claude Code",
        description: "Run Claude Code on a saved setup token.",
        enabled: false,
    },
    // dsalpha 真正的开关名（`useClaudeCode` 读 `claude_code_runtime`）。
    FeatureDef {
        key: "claude_code_runtime",
        label: "Claude Code runtime",
        description: "Run Claude Code turns on this server or the user's computers.",
        enabled: false,
    },
    FeatureDef {
        key: "connected_apps",
        label: "Connected apps",
        description: "Connect third-party SaaS accounts through the integrations proxy.",
        enabled: false,
    },
    FeatureDef {
        key: "insights",
        label: "Insights",
        description: "Portfolio and trading insights over the user's activity.",
        enabled: false,
    },
    // 行情门禁：前端在它为 false 时不调用 `/market-data/*` / `/news` 等上游
    // （本部署没有配置行情上游，调用只会得到 503，见 web-api-gaps 的 B 类）。
    FeatureDef {
        key: "market",
        label: "Market data",
        description: "Live quotes, intraday charts and market status from the configured upstream.",
        enabled: false,
    },
    FeatureDef {
        key: "news",
        label: "News",
        description: "A market news feed with per-symbol filtering.",
        enabled: false,
    },
    FeatureDef {
        key: "oauth",
        label: "OAuth sign-in",
        description: "Sign in to subscription-backed providers with OAuth.",
        enabled: false,
    },
    FeatureDef {
        key: "orders",
        label: "Orders",
        description: "Place and manage brokerage orders.",
        enabled: false,
    },
    FeatureDef {
        key: "wechat",
        label: "WeChat",
        description: "Deliver notifications and messages through WeChat.",
        enabled: false,
    },
];

/// 进程内覆盖（`PUT` 写的值）。**重启即失效**，见模块文档。
static OVERRIDES: LazyLock<Mutex<BTreeMap<String, bool>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn is_known(key: &str) -> bool {
    FEATURES.iter().any(|feature| feature.key == key)
}

/// 当前生效的开关列表：静态清单 + 进程内覆盖。
///
/// `gate` / `min_tier` / `tradeoffs` 没有对应概念，按诚实子集给出
/// `"none"` / `null` / `null`；`user_override` 只反映真的写过的覆盖。
fn features() -> Vec<Value> {
    let overrides = OVERRIDES.lock().expect("能力开关锁未被毒化");
    FEATURES
        .iter()
        .map(|feature| {
            let override_value = overrides.get(feature.key).copied();
            json!({
                "key": feature.key,
                "label": feature.label,
                "description": feature.description,
                "tradeoffs": null,
                "enabled": override_value.unwrap_or(feature.enabled),
                "gate": "none",
                "min_tier": null,
                "user_override": override_value,
            })
        })
        .collect()
}

#[derive(Debug, Deserialize)]
pub struct SetFeatureBody {
    pub enabled: bool,
}

/// `GET /api/v1/features` —— `{"features": [FeatureState, …]}`。
pub async fn list_features(State(_state): State<AppState>, _principal: Principal) -> Json<Value> {
    Json(json!({ "features": features() }))
}

/// `PUT /api/v1/features/{key}` —— 已知键才允许改；未知键 400（不静默创建）。
///
/// 响应与 `GET` 相同（全量列表）：前端的 `setFeatureOverride` 直接拿它刷新缓存。
pub async fn set_feature(
    State(_state): State<AppState>,
    _principal: Principal,
    AxumPath(key): AxumPath<String>,
    Json(body): Json<SetFeatureBody>,
) -> Result<Json<Value>, ApiError> {
    if !is_known(&key) {
        return Err(ApiError::BadRequest(format!("未知的能力开关: {key}")));
    }
    OVERRIDES
        .lock()
        .expect("能力开关锁未被毒化")
        .insert(key, body.enabled);
    Ok(Json(json!({ "features": features() })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(key: &str) -> &'static FeatureDef {
        FEATURES
            .iter()
            .find(|feature| feature.key == key)
            .unwrap_or_else(|| panic!("清单里缺少 {key}"))
    }

    #[test]
    fn every_feature_has_a_documented_state() {
        // 明确不做的集成必须在清单里以 false 出现，前端才知道要隐藏入口。
        for deferred in [
            "billing",
            "wechat",
            "oauth",
            "claude_code",
            "claude_code_runtime",
            "connected_apps",
            "orders",
            "insights",
            "news",
            "calendar",
            "market",
        ] {
            assert!(!find(deferred).enabled, "{deferred} 应作为 false 列出");
        }
        // 已实现的能力必须是 true（含批次 12b 的插件控制面与 P2.1/P2.2 的电脑）。
        for implemented in [
            "public_share",
            "plugins",
            "marketplace",
            "page_plugins",
            "content_desk",
            "computers",
        ] {
            assert!(find(implemented).enabled, "{implemented} 应作为 true 列出");
        }
    }

    /// A7：电脑已落地（P2.1/P2.2）→ `computers=true`；行情上游未配置，新增的
    /// `market` 门禁必须默认 `false`，前端据此不调用 `/market-data/*`。
    #[test]
    fn computers_is_on_and_market_is_off() {
        assert!(find("computers").enabled);
        assert!(!find("market").enabled);
        let list = features();
        let computers = list
            .iter()
            .find(|feature| feature["key"] == "computers")
            .expect("computers");
        let market = list
            .iter()
            .find(|feature| feature["key"] == "market")
            .expect("market");
        assert_eq!(computers["enabled"], true);
        assert_eq!(market["enabled"], false);
    }

    #[test]
    fn keys_are_unique_and_have_copy() {
        let mut seen = std::collections::HashSet::new();
        for feature in FEATURES {
            assert!(seen.insert(feature.key), "key 重复: {}", feature.key);
            assert!(!feature.key.is_empty());
            assert!(!feature.label.trim().is_empty(), "{} 缺 label", feature.key);
            assert!(
                !feature.description.trim().is_empty(),
                "{} 缺 description",
                feature.key
            );
        }
    }

    #[test]
    fn feature_objects_carry_every_frontend_field() {
        let list = features();
        assert_eq!(list.len(), FEATURES.len());
        for feature in &list {
            for field in [
                "key",
                "label",
                "description",
                "tradeoffs",
                "enabled",
                "gate",
                "min_tier",
                "user_override",
            ] {
                assert!(
                    feature.get(field).is_some(),
                    "缺少前端需要的字段 {field}: {feature}"
                );
            }
            assert_eq!(feature["gate"], "none");
            assert!(feature["min_tier"].is_null());
            assert!(feature["enabled"].is_boolean());
        }
    }
}
