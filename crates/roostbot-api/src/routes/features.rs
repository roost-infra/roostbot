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
//!
//! ## 能力驱动（本次）
//!
//! 静态 `enabled` 只表示"**代码已实现**"；最终 `enabled = 静态（或用户覆盖）
//! && capability_ok`。`capability` 由这台部署的配置算出：
//!
//! | key | capability | 何时为 true |
//! |---|---|---|
//! | `market` | `MarketQuotes` | 配了 `ROOSTBOT_MARKET_BASE_URL`，或原生数据源（东方财富）未禁用 |
//! | `news` / `research` | `MarketData` | 配了 `ROOSTBOT_MARKET_BASE_URL`（原生不提供这两块） |
//! | `marketplace` | 无 | 内置 Bot 目录编在二进制里，不再依赖行情上游 |
//! | `market_ws` | `MarketWs` | `ROOSTBOT_MARKET_WS=1` 且启动时 Redis 可达 |
//! | `brokerages` | `Brokerages` | 注册表与每用户开关已实现（issue #201） |
//!
//! `ROOSTBOT_MARKET_DISABLED=1` 是"完全不联网"的部署开关：关掉原生的同时，
//! 没有上游的 `market` 也会回到 false。
//!
//! `market_ws` 是另一条**部署能力**：代码都在（`/ws/v1/market-data/{market}`），
//! 但只有 `ROOSTBOT_MARKET_WS=1` 且 Redis 可达（`AppState::market_stream`
//! 非 `None`）才为 `true`。`false` 时前端不建 WebSocket、继续轮询；端点本身
//! 返回 503 `market_ws_unavailable`（刻意不是 404：路由存在，只是这台部署没有
//! 推送）。见 `docs/design/market-streaming.md`。
//!
//! `browser` 相反：三条 `/sandbox/browser-*` 路由与 MCP 注册已经有了，但静态值
//! 仍为 `false`——**能力开关决定前端入口与 MCP 注册，不决定路由是否存在**。配好
//! `ROOSTBOT_BROWSER_MCP_URL` 后，用户用 `PUT /api/v1/features/browser`（或运维用
//! `ROOSTBOT_BROWSER_ENABLED=1` 强制）打开；未打开时路由仍可调，`browser-*` 的
//! 501 只表示"这个部署没有浏览器运行时"。
//!
//! 这样同一份代码在有上游的部署里显示行情 / 新闻 / 市场 / 研究入口，在没有
//! 上游的部署里全部隐藏——不用改代码，也不用让用户点进一个必然 503 的页面。
//!
//! ## 配置驱动的默认值（issue #37）
//!
//! `connected_apps` 的接口与前端都已落地，默认值取决于这台部署有没有配
//! `ROOSTBOT_CONNECTED_APPS_BASE_URL`：
//!
//! ```text
//! enabled = PUT 覆盖 ?? (base_url.is_some())
//! ```
//!
//! 它**不是** [`Capability`]：能力位是硬门禁，用户覆盖打不开；这里算出的是
//! "没写过覆盖时的默认值"，覆盖仍然优先——没配上游的部署也能用
//! `PUT /api/v1/features/connected_apps` 先把入口打开做调试（路由本身仍会
//! 503 `integration_unconfigured`，不会假装成功）。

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

/// 开关依赖的**部署能力**。静态 `enabled` 只说明"代码已实现"，最终能不能开
/// 还要看这台部署有没有对应的上游 / 集成。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Capability {
    /// 新闻 / 财报研究共用 `ROOSTBOT_MARKET_BASE_URL`：未配置时这些接口
    /// 一律 503，前端不该显示入口。
    ///
    /// **不含 `marketplace`**：内置 Bot 目录（`/market/bots`）是编进二进制的，
    /// 没有上游也照常工作。
    MarketData,
    /// **行情读接口**：上游配了，或原生数据源（东方财富）未禁用。
    ///
    /// 与 [`Capability::MarketData`] 分开：原生只实现了 `market-data` 的
    /// 报价 / 分时 / 日线 / K 线 / 搜索 / 状态，没有实现新闻、bot 市场与财报研究
    /// （那几条仍只来自上游）。把 `market` 和它们绑在同一个能力位上，会让
    /// 没有上游的部署显示"新闻 / 市场 / 研究"入口，点进去却 503。
    MarketQuotes,
    /// 行情实时推送：`AppState::market_stream` 已构造（`ROOSTBOT_MARKET_WS=1`
    /// 且启动时 Redis 可达）。与 `MarketQuotes` 独立：推送坏了只影响 WS，
    /// HTTP 行情照常。
    MarketWs,
    /// 券商连接：目录与每用户开关已实现（issue #201），与行情上游无关。
    Brokerages,
}

impl Capability {
    /// 这台部署是否具备该能力。
    fn available(self, state: &AppState) -> bool {
        match self {
            Self::MarketData => state.settings.market_base_url.is_some(),
            Self::MarketQuotes => {
                state.settings.market_base_url.is_some() || !state.settings.market_disabled
            }
            Self::MarketWs => crate::packs::finance::routes::market_ws::available(state),
            Self::Brokerages => true,
        }
    }
}

/// 一条开关的静态定义。`enabled` 是"代码已实现"（用户覆盖见 [`OVERRIDES`]）；
/// 最终值再与 [`FeatureDef::capability`] 取与。
struct FeatureDef {
    key: &'static str,
    label: &'static str,
    description: &'static str,
    enabled: bool,
    /// `None` = 不依赖部署能力；`Some` = 能力不满足时**恒 false**（用户覆盖也
    /// 打不开：上游没配，打开只会让页面每次都 503）。
    capability: Option<Capability>,
}

/// 静态清单：`enabled` 表示代码已实现（`true`）或明确不做（`false`）。
///
/// 顺序即响应顺序（数组有序，便于 diff）。文案是给人看的，不参与逻辑。
const FEATURES: &[FeatureDef] = &[
    // 批次 1–5 已落地。
    FeatureDef {
        key: "artifacts",
        label: "Artifacts",
        description: "Render and share artifacts produced in a conversation.",
        enabled: true,
        capability: None,
    },
    FeatureDef {
        key: "artifacts.share",
        label: "Artifact sharing",
        description: "Share an artifact outside the workspace with a link.",
        enabled: true,
        capability: None,
    },
    FeatureDef {
        key: "mcp",
        label: "MCP servers",
        description: "Connect Model Context Protocol servers to a workspace.",
        enabled: true,
        capability: None,
    },
    FeatureDef {
        key: "approvals",
        label: "Approvals",
        description: "Pause a turn for the user to approve a tool call.",
        enabled: true,
        capability: None,
    },
    FeatureDef {
        key: "byok",
        label: "Bring your own key",
        description: "Run turns on an API key saved to this account.",
        enabled: true,
        capability: None,
    },
    // 批次 9a。
    FeatureDef {
        key: "share_links",
        label: "Share links",
        description: "Create read-only links to a thread or workspace.",
        enabled: true,
        capability: None,
    },
    FeatureDef {
        key: "public_share",
        label: "Public pages",
        description: "Serve shared threads and workspaces without a sign-in.",
        enabled: true,
        capability: None,
    },
    FeatureDef {
        key: "subagents",
        label: "Subagents",
        description: "Let the agent hand work to subagents.",
        enabled: true,
        capability: None,
    },
    FeatureDef {
        key: "providers",
        label: "Providers",
        description: "List the models each configured provider offers.",
        enabled: true,
        capability: None,
    },
    // 批次 12b：插件 / 市场 / 页面插件 / 内容台（控制面已落地）。
    FeatureDef {
        key: "content_desk",
        label: "Content desk",
        description: "Plan and track content in the platform content desk.",
        enabled: true,
        capability: None,
    },
    FeatureDef {
        key: "marketplace",
        label: "Marketplace",
        description: "Browse built-in Bot templates and install one into a workspace.",
        // `/market/bots` 读的是编进二进制的目录，没有行情上游也能用。
        enabled: true,
        capability: None,
    },
    FeatureDef {
        key: "page_plugins",
        label: "Page plugins",
        description: "Mount plugin-provided pages inside the app.",
        enabled: true,
        capability: None,
    },
    FeatureDef {
        key: "plugins",
        label: "Plugins",
        description: "Install and manage workspace plugins.",
        enabled: true,
        capability: None,
    },
    // P2.1/P2.2：绑定电脑 + 跨电脑迁移已落地，前端可以显示电脑入口。
    FeatureDef {
        key: "computers",
        label: "Computers",
        description: "Attach the user's own machines to run workspaces.",
        enabled: true,
        capability: None,
    },
    // 仍未做的集成（需要三方账号 / 容器 / roost-console）。
    // `billing` 仍为 false：转发已实现（未配 console 时 503），但计费本体不在本批。
    FeatureDef {
        key: "billing",
        label: "Billing",
        description: "Plans, invoices and usage-based charges.",
        enabled: false,
        capability: None,
    },
    // 浏览器：三条 `/sandbox/browser-*` 路由与 MCP 注册已落地，但**默认关闭**。
    // 打开方式：配 `ROOSTBOT_BROWSER_MCP_URL` 后 `PUT /features/browser`，或
    // `ROOSTBOT_BROWSER_ENABLED=1` 强制（见 docs/design/browser.md §5）。
    FeatureDef {
        key: "browser",
        label: "Browser",
        description: "Drive a sandboxed Chrome through Playwright MCP, with screenshots for the user. Off by default: set ROOSTBOT_BROWSER_MCP_URL, then enable via PUT /api/v1/features/browser or ROOSTBOT_BROWSER_ENABLED=1.",
        enabled: false,
        capability: None,
    },
    FeatureDef {
        key: "calendar",
        label: "Calendar",
        description: "Read and write the user's calendar.",
        enabled: false,
        capability: None,
    },
    FeatureDef {
        key: "claude_code",
        label: "Claude Code",
        description: "Run Claude Code on a saved setup token.",
        enabled: false,
        capability: None,
    },
    // dsalpha 真正的开关名（`useClaudeCode` 读 `claude_code_runtime`）。
    FeatureDef {
        key: "claude_code_runtime",
        label: "Claude Code runtime",
        description: "Run Claude Code turns on this server or the user's computers.",
        enabled: false,
        capability: None,
    },
    // 代码已实现（`routes/connected_apps.rs` + 前端 `/apps`）。默认值由
    // [`default_enabled`] 按部署配置算：配了上游才默认开；`PUT` 覆盖仍可
    // 强制开 / 关（调试用）。
    FeatureDef {
        key: "connected_apps",
        label: "Connected apps",
        description: "Connect third-party SaaS accounts through the integrations proxy.",
        enabled: true,
        capability: None,
    },
    FeatureDef {
        key: "insights",
        label: "Insights",
        description: "Portfolio and trading insights over the user's activity.",
        enabled: false,
        capability: None,
    },
    // 行情 / 新闻 / 市场 / 财报研究：代码都在（转发层）。`market` 现在默认
    // 走原生（东方财富），上游只是可选项；新闻 / 市场 / 研究仍只认上游
    // （`MarketData`）。
    FeatureDef {
        key: "market",
        label: "Market data",
        description: "Live quotes, intraday charts and market status, from the configured upstream or the built-in source.",
        enabled: true,
        capability: Some(Capability::MarketQuotes),
    },
    // WS 行情流（`/ws/v1/market-data/{market}`）：代码已落地，能不能开由
    // 部署能力位决定（`ROOSTBOT_MARKET_WS=1` + Redis）。关掉时端点回 503
    // `market_ws_unavailable`，前端继续 HTTP 轮询——降级不是故障。
    FeatureDef {
        key: "market_ws",
        label: "Live market stream",
        description: "Push quotes over /ws/v1/market-data/{market} with a snapshot first frame, then incremental ticks. Requires ROOSTBOT_MARKET_WS=1 and Redis; off means clients keep polling over HTTP.",
        enabled: true,
        capability: Some(Capability::MarketWs),
    },
    FeatureDef {
        key: "news",
        label: "News",
        description: "A market news feed with per-symbol filtering.",
        enabled: true,
        capability: Some(Capability::MarketData),
    },
    FeatureDef {
        key: "research",
        label: "Research",
        description: "Quarterly fundamentals and filings, forwarded from the configured market upstream.",
        enabled: true,
        capability: Some(Capability::MarketData),
    },
    FeatureDef {
        key: "brokerages",
        label: "Brokerages",
        description: "Connect a brokerage account and place orders from the agent.",
        // 目录与开关已实现（issue #201）；与行情上游无关。
        enabled: true,
        capability: Some(Capability::Brokerages),
    },
    FeatureDef {
        key: "oauth",
        label: "OAuth sign-in",
        description: "Sign in to subscription-backed providers with OAuth.",
        enabled: false,
        capability: None,
    },
    FeatureDef {
        key: "orders",
        label: "Orders",
        description: "Place and manage brokerage orders.",
        enabled: false,
        capability: None,
    },
    FeatureDef {
        key: "wechat",
        label: "WeChat",
        description: "Deliver notifications and messages through WeChat.",
        enabled: false,
        capability: None,
    },
];

/// 进程内覆盖（`PUT` 写的值）。**重启即失效**，见模块文档。
static OVERRIDES: LazyLock<Mutex<BTreeMap<String, bool>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn is_known(key: &str) -> bool {
    FEATURES.iter().any(|feature| feature.key == key)
}

/// 某个开关的**当前请求值**（静态默认 || 进程内覆盖），**不含部署能力位**，
/// 也不含 [`default_enabled`] 里按配置算出的默认值（那需要 `AppState`）。
///
/// 给"运行时要不要把某块能力接进工具面"这类判定用（目前只有 `browser` 的 MCP
/// 注册）。HTTP 响应的 `enabled` 仍由 [`features`] 计算——那里还要乘上能力位。
#[must_use]
pub fn effective(key: &str) -> bool {
    let overrides = OVERRIDES.lock().expect("能力开关锁未被毒化");
    let fallback = FEATURES
        .iter()
        .find(|feature| feature.key == key)
        .is_some_and(|feature| feature.enabled);
    overrides.get(key).copied().unwrap_or(fallback)
}

/// 测试用：串行化"改全局覆盖表"的用例（其它读 `effective` 的用例也要拿它）。
#[cfg(test)]
pub(crate) static TEST_OVERRIDE_LOCK: Mutex<()> = Mutex::new(());

/// 测试用：写入 / 清除一条覆盖，返回旧值。
#[cfg(test)]
pub(crate) fn test_override(key: &str, enabled: Option<bool>) -> Option<bool> {
    let mut overrides = OVERRIDES.lock().expect("能力开关锁未被毒化");
    match enabled {
        Some(value) => overrides.insert(key.to_owned(), value),
        None => overrides.remove(key),
    }
}

/// 没写过用户覆盖时，这条开关默认开不开。
///
/// 清单里的 `enabled` 是编译期常量（"代码已实现"），但有的开关还取决于这台
/// 部署的配置：`connected_apps` 的入口只在配了
/// `ROOSTBOT_CONNECTED_APPS_BASE_URL` 后才有意义（否则点进去必然 503）。
/// 所以默认值在这里按 `state` 算。
///
/// 与 [`Capability`] 的区别：能力位是硬门禁，用户覆盖打不开；这里算出的只是
/// 默认值，`PUT` 写的覆盖仍然优先（issue #37：没配上游时也能先打开做调试）。
fn default_enabled(feature: &FeatureDef, state: &AppState) -> bool {
    match feature.key {
        "connected_apps" => state
            .settings
            .integrations
            .connected_apps
            .base_url
            .is_some(),
        _ => feature.enabled,
    }
}

/// 当前生效的开关列表：静态清单 + 进程内覆盖 + **部署能力**。
///
/// `enabled = (覆盖 ?? 默认) && capability_ok`：默认值一般是静态 `enabled`，
/// `connected_apps` 例外（见 [`default_enabled`]）。上游没配时，用户把
/// `market` 打开也没用——打开只会让前端发起必然 503 的调用，所以能力位是
/// 硬门禁，覆盖不能把它掰开。`user_override` 仍如实回显写过的值（那是
/// "用户想要什么"，与"这台部署给不给"是两件事）。
///
/// `gate` / `min_tier` / `tradeoffs` 没有对应概念，按诚实子集给出
/// `"none"` / `null` / `null`；`user_override` 只反映真的写过的覆盖。
fn features(state: &AppState) -> Vec<Value> {
    let overrides = OVERRIDES.lock().expect("能力开关锁未被毒化");
    FEATURES
        .iter()
        .map(|feature| {
            let override_value = overrides.get(feature.key).copied();
            let requested = override_value.unwrap_or_else(|| default_enabled(feature, state));
            let capability_ok = feature.capability.is_none_or(|cap| cap.available(state));
            json!({
                "key": feature.key,
                "label": feature.label,
                "description": feature.description,
                "tradeoffs": null,
                "enabled": requested && capability_ok,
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
pub async fn list_features(State(state): State<AppState>, _principal: Principal) -> Json<Value> {
    Json(json!({ "features": features(&state) }))
}

/// `PUT /api/v1/features/{key}` —— 已知键才允许改；未知键 400（不静默创建）。
///
/// 响应与 `GET` 相同（全量列表）：前端的 `setFeatureOverride` 直接拿它刷新缓存。
/// 覆盖**打不开**能力位不满足的开关（见 [`features`]）。
pub async fn set_feature(
    State(state): State<AppState>,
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
    Ok(Json(json!({ "features": features(&state) })))
}

#[cfg(test)]
mod tests {
    use roostbot_core::{Env, Settings};
    use serde_json::Value;
    use uuid::Uuid;

    use super::*;

    fn find(key: &str) -> &'static FeatureDef {
        FEATURES
            .iter()
            .find(|feature| feature.key == key)
            .unwrap_or_else(|| panic!("清单里缺少 {key}"))
    }

    fn test_settings(market_base_url: Option<&str>, market_disabled: bool) -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-features-{}", Uuid::now_v7())),
            market_base_url: market_base_url.map(str::to_owned),
            market_disabled,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn test_state(market_base_url: Option<&str>, market_disabled: bool) -> AppState {
        AppState::builder(test_settings(market_base_url, market_disabled), None).build()
    }

    /// 只配了连接应用上游（其余集成保持默认）的部署。
    fn connected_apps_state(base_url: Option<&str>) -> AppState {
        let mut settings = test_settings(None, false);
        settings.integrations.connected_apps.base_url = base_url.map(str::to_owned);
        AppState::builder(settings, None).build()
    }

    fn entry<'a>(list: &'a [Value], key: &str) -> &'a Value {
        list.iter()
            .find(|feature| feature["key"] == key)
            .unwrap_or_else(|| panic!("清单里缺少 {key}"))
    }

    fn is_enabled(list: &[Value], key: &str) -> bool {
        entry(list, key)["enabled"]
            .as_bool()
            .expect("enabled 必须是布尔")
    }

    /// 静态 `enabled` 只说明"代码已实现"，不再兼任"这台部署能不能用"。
    #[test]
    fn static_flags_describe_what_the_code_implements() {
        // 明确不做的集成必须在清单里以 false 出现，前端才知道要隐藏入口。
        for deferred in [
            "billing",
            "wechat",
            "oauth",
            "claude_code",
            "claude_code_runtime",
            "orders",
            "insights",
            "calendar",
            "browser",
        ] {
            assert!(!find(deferred).enabled, "{deferred} 应作为 false 列出");
        }
        // 转发 / 控制面代码都在：能不能开由能力位决定（见下面的能力测试）。
        for implemented in [
            "public_share",
            "plugins",
            "marketplace",
            "page_plugins",
            "content_desk",
            "computers",
            "market",
            "market_ws",
            "news",
            "research",
            "brokerages",
            // 代码已实现；默认值由部署是否配了上游决定（见 connected_apps 用例）。
            "connected_apps",
        ] {
            assert!(find(implemented).enabled, "{implemented} 应作为 true 列出");
        }
    }

    /// `market_ws` 是**部署能力**：没注入推送服务（开关没开 / Redis 连不上）时
    /// 恒 false，前端据此不连、继续轮询；注入内存后端后为 true。
    #[test]
    fn market_ws_tracks_the_push_service_not_the_quote_source() {
        // 原生行情可用（默认）也没用：WS 不是数据源问题。
        for state in [
            test_state(None, false),
            test_state(Some("http://127.0.0.1:9"), false),
        ] {
            let list = features(&state);
            let feature = list
                .iter()
                .find(|feature| feature["key"] == "market_ws")
                .unwrap_or_else(|| panic!("清单里缺少 market_ws：{list:?}"));
            assert_eq!(feature["enabled"], false, "没有推送服务时必须为 false");
            assert_eq!(feature["gate"], "none");
            assert!(feature["user_override"].is_null());
            assert!(
                feature["description"]
                    .as_str()
                    .is_some_and(|text| text.contains("ROOSTBOT_MARKET_WS")),
                "描述要说明开关：{}",
                feature["description"]
            );
        }

        // 注入推送服务（测试用内存后端）→ 能力位满足。
        let mut state = test_state(None, false);
        state.market_stream = Some(roostbot_market_stream::MarketStream::memory(
            roostbot_market_stream::StreamConfig::default(),
        ));
        assert!(is_enabled(&features(&state), "market_ws"));
        assert_eq!(
            find("market_ws").capability,
            Some(Capability::MarketWs),
            "market_ws 必须挂能力位，不能被用户覆盖硬开"
        );
    }

    /// `browser` 必须出现在清单里且为 false：基础件到了，路由与 MCP 注册没到，
    /// 前端据此不显示浏览器入口（而不是点进去 404 才知道）。
    #[test]
    fn browser_is_listed_off() {
        // 与"改 browser 覆盖"的注册用例互斥（同一张全局覆盖表）。
        let _serial = TEST_OVERRIDE_LOCK.lock().expect("覆盖表测试锁未被毒化");
        assert!(
            test_override("browser", None).is_none(),
            "用例开始时应无覆盖"
        );
        let list = features(&test_state(None, false));
        let feature = list
            .iter()
            .find(|feature| feature["key"] == "browser")
            .unwrap_or_else(|| panic!("清单里缺少 browser：{list:?}"));
        assert_eq!(feature["enabled"], false);
        assert_eq!(feature["gate"], "none");
        assert!(feature["user_override"].is_null());
        assert!(
            feature["description"]
                .as_str()
                .is_some_and(|text| text.contains("PUT /api/v1/features/browser")),
            "描述要说明怎么打开：{}",
            feature["description"]
        );
        assert_eq!(find("browser").capability, None, "browser 不靠部署能力位");
    }

    /// 能力位声明：`market` 单独用 `MarketQuotes`（原生兜底），
    /// 新闻 / 市场 / 研究共用 `MarketData`（只认上游）；券商恒 false。
    #[test]
    fn capability_gates_are_declared() {
        assert_eq!(find("market").capability, Some(Capability::MarketQuotes));
        for key in ["news", "research"] {
            assert_eq!(find(key).capability, Some(Capability::MarketData), "{key}");
        }
        assert_eq!(
            find("marketplace").capability,
            None,
            "内置 Bot 目录不依赖行情上游"
        );
        assert_eq!(find("brokerages").capability, Some(Capability::Brokerages));
        assert_eq!(find("computers").capability, None);
    }

    /// 未配置上游、原生未禁用 → `market` 仍然可用（东方财富兜底）；
    /// 新闻 / 研究没有原生实现，仍为 false；`marketplace` 是内置目录，恒为 true。
    /// 券商目录与上游无关（issue #201），恒为 true。
    #[test]
    fn native_market_keeps_quotes_available_without_an_upstream() {
        let list = features(&test_state(None, false));
        assert!(is_enabled(&list, "market"), "原生数据源默认启用");
        for key in ["news", "research"] {
            assert!(!is_enabled(&list, key), "{key} 原生不提供，必须为 false");
        }
        assert!(is_enabled(&list, "brokerages"), "券商目录不依赖行情上游");
        assert!(
            is_enabled(&list, "marketplace"),
            "内置 Bot 目录不需要行情上游"
        );
        // 不依赖行情的开关不受影响。
        assert!(is_enabled(&list, "computers"));
        assert!(is_enabled(&list, "plugins"));
    }

    /// 显式 `ROOSTBOT_MARKET_DISABLED=1` 且没有上游 → 行情相关全部 false；
    /// 内置 Bot 目录不受影响。
    #[test]
    fn explicitly_disabled_native_market_turns_every_market_flag_off() {
        let list = features(&test_state(None, true));
        for key in ["market", "news", "research"] {
            assert!(
                !is_enabled(&list, key),
                "{key} 在禁用原生且无上游时必须是 false"
            );
        }
        assert!(is_enabled(&list, "brokerages"), "券商目录不依赖行情上游");
        assert!(is_enabled(&list, "marketplace"));
        assert!(is_enabled(&list, "computers"));
    }

    /// 配置了上游（测试 settings）→ market/news/research 全 true；
    /// marketplace 与 brokerages 和上游无关，仍为 true。
    #[test]
    fn with_an_upstream_the_market_capabilities_are_on() {
        let list = features(&test_state(Some("http://127.0.0.1:9"), false));
        for key in ["market", "news", "marketplace", "research", "brokerages"] {
            assert!(is_enabled(&list, key), "{key} 有上游时应为 true");
        }
        // 上游配了而原生被禁用：仍以配置为准。
        let list = features(&test_state(Some("http://127.0.0.1:9"), true));
        assert!(is_enabled(&list, "market"), "上游优先于原生开关");
    }

    /// 用户覆盖打不开缺失的能力位；`user_override` 仍如实回显用户的意图。
    #[test]
    fn an_override_cannot_open_a_missing_capability() {
        OVERRIDES
            .lock()
            .expect("能力开关锁未被毒化")
            .insert("market".to_owned(), true);
        let list = features(&test_state(None, true));
        let market = list
            .iter()
            .find(|feature| feature["key"] == "market")
            .expect("market");
        assert_eq!(market["enabled"], false, "禁用原生且无上游时覆盖不能硬开");
        assert_eq!(market["user_override"], true);
        OVERRIDES
            .lock()
            .expect("能力开关锁未被毒化")
            .remove("market");
    }

    /// issue #37：`connected_apps` 的默认值 = 这台部署配了上游；
    /// 覆盖仍然双向优先（调试时可以强行打开 / 关闭）。
    #[test]
    fn connected_apps_defaults_to_whether_the_upstream_is_configured() {
        let _serial = TEST_OVERRIDE_LOCK.lock().expect("覆盖表测试锁未被毒化");
        assert!(
            test_override("connected_apps", None).is_none(),
            "用例开始时应无覆盖"
        );
        assert_eq!(
            find("connected_apps").capability,
            None,
            "配置默认值不是硬门禁：覆盖仍优先"
        );

        // 没配上游：默认关。
        let off = features(&connected_apps_state(None));
        assert!(!is_enabled(&off, "connected_apps"), "未配置上游应为 false");
        assert!(entry(&off, "connected_apps")["user_override"].is_null());

        // 配了上游：默认开。
        let on = features(&connected_apps_state(Some("https://composio.test")));
        assert!(is_enabled(&on, "connected_apps"), "配置上游后应为 true");
        assert!(entry(&on, "connected_apps")["user_override"].is_null());

        // 覆盖可以关掉（即使配了上游）。
        test_override("connected_apps", Some(false));
        let forced_off = features(&connected_apps_state(Some("https://composio.test")));
        assert!(!is_enabled(&forced_off, "connected_apps"), "覆盖可强制关闭");
        assert_eq!(entry(&forced_off, "connected_apps")["user_override"], false);

        // 覆盖也可以强行打开（没配上游的调试路径）。
        test_override("connected_apps", Some(true));
        let forced_on = features(&connected_apps_state(None));
        assert!(is_enabled(&forced_on, "connected_apps"), "覆盖可强制打开");
        assert_eq!(entry(&forced_on, "connected_apps")["user_override"], true);

        test_override("connected_apps", None);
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
        let list = features(&test_state(None, false));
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
