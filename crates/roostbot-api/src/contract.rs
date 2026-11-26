//! 路由声明表：**唯一真相**。
//!
//! `router()` 由这张表构建，`--dump-routes` 也从这里导出。所以"实现了哪些接口"
//! 与"CI 校验的清单"不可能漂移 —— 不需要解析源码。
//!
//! 与前端契约的关系见 `contract/README.md`：前端调用清单在 `contract/api-contract.json`，
//! CI 用 `scripts/check-contract.mjs` 比对两张表。

use axum::http::Method;
use axum::routing::MethodRouter;
use axum::routing::{delete, get, patch, post, put};

use crate::routes::{health, mcp, mcp_vault, models, threads};
use crate::state::AppState;

/// 一条路由：方法 + 路径 + 构造 `MethodRouter` 的闭包。
///
/// 用 `fn` 指针而不是 `MethodRouter` 值，是为了让这张表是 `const`，
/// 也方便同一路径的多个方法在组装时合并。
pub struct Route {
    pub method: Method,
    pub path: &'static str,
    pub make: fn() -> MethodRouter<AppState>,
}

const fn route(method: Method, path: &'static str, make: fn() -> MethodRouter<AppState>) -> Route {
    Route { method, path, make }
}

/// 全部已实现的路由。
///
/// 约定：**路径写全**（含 `/api/v1` 前缀），不要用 `nest` —— 这样这张表可以
/// 直接被脚本读取、直接与前端清单比对。
pub const ROUTES: &[Route] = &[
    // 健康检查
    route(Method::GET, "/health", || get(health::health)),
    route(Method::GET, "/health/live", || get(health::live)),
    route(Method::GET, "/health/ready", || get(health::ready)),
    // 模型目录：前端调 `/api/v1/models`；`/v1/models` 是契约文档里的简写，保留别名。
    route(Method::GET, "/api/v1/models", || get(models::list_models)),
    route(Method::GET, "/v1/models", || get(models::list_models)),
    // 线程与回合
    route(Method::POST, "/api/v1/threads/{thread_id}/messages", || {
        post(threads::post_message)
    }),
    route(Method::GET, "/api/v1/threads/{thread_id}", || {
        get(threads::get_thread)
    }),
    route(Method::GET, "/api/v1/threads/{thread_id}/events", || {
        get(threads::stream_events)
    }),
    route(Method::GET, "/api/v1/runs/{run_id}", || {
        get(threads::get_run)
    }),
    // MCP：工作区级配置（批次 5a，docs/contracts/mcp.md §3 的前 14 条）
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/mcp/servers",
        || get(mcp::list_workspace_servers),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/mcp/servers",
        || post(mcp::create_server),
    ),
    route(
        Method::PUT,
        "/api/v1/workspaces/{workspace_id}/mcp/servers/{name}",
        || put(mcp::update_server),
    ),
    route(
        Method::DELETE,
        "/api/v1/workspaces/{workspace_id}/mcp/servers/{name}",
        || delete(mcp::delete_server),
    ),
    route(
        Method::PATCH,
        "/api/v1/workspaces/{workspace_id}/mcp/servers/{name}/enabled",
        || patch(mcp::set_server_enabled),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/mcp/servers/import",
        || post(mcp::import_servers),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/mcp/servers/{name}/discover",
        || post(mcp::discover_server),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/mcp/servers/{name}/tools",
        || get(mcp::server_tools),
    ),
    // MCP：跨工作区汇总与试连
    route(Method::GET, "/api/v1/mcp/servers", || {
        get(mcp::list_all_servers)
    }),
    route(Method::POST, "/api/v1/mcp/servers/probe", || {
        post(mcp::probe_server)
    }),
    // MCP vault：只写不读明文
    route(Method::GET, "/api/v1/mcp/vault/secrets", || {
        get(mcp_vault::list_secrets)
    }),
    route(Method::POST, "/api/v1/mcp/vault/secrets", || {
        post(mcp_vault::create_secret)
    }),
    route(Method::PUT, "/api/v1/mcp/vault/secrets/{name}", || {
        put(mcp_vault::update_secret)
    }),
    route(Method::DELETE, "/api/v1/mcp/vault/secrets/{name}", || {
        delete(mcp_vault::delete_secret)
    }),
];

/// 供 `--dump-routes` 与测试使用：`[(方法, 路径)]`。
#[must_use]
pub fn declared() -> Vec<(&'static str, &'static str)> {
    ROUTES.iter().map(|r| (r.method.as_str(), r.path)).collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn no_duplicate_method_path_pairs() {
        let mut seen = BTreeSet::new();
        for (method, path) in declared() {
            assert!(seen.insert((method, path)), "重复声明: {method} {path}");
        }
    }

    #[test]
    fn every_path_is_absolute() {
        for (_, path) in declared() {
            assert!(path.starts_with('/'), "路径必须是绝对路径: {path}");
            assert!(!path.contains('*'), "不支持通配: {path}");
        }
    }
}
