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

use crate::routes::{
    approvals, artifacts, files, health, mcp, mcp_vault, models, threads, users, workspaces,
};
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
    // 工作区（批次 1：CRUD + home）
    route(Method::GET, "/api/v1/workspaces", || {
        get(workspaces::list_workspaces)
    }),
    route(Method::POST, "/api/v1/workspaces", || {
        post(workspaces::create_workspace)
    }),
    // 静态段必须写在 `{workspace_id}` 之前（matchit 静态优先，但顺序更易读）。
    route(Method::GET, "/api/v1/workspaces/home", || {
        get(workspaces::home_workspace)
    }),
    // 前端（dsalpha web）用 POST 建/取 home；GET 是同一语义的别名。
    route(Method::POST, "/api/v1/workspaces/home", || {
        post(workspaces::home_workspace)
    }),
    route(Method::GET, "/api/v1/workspaces/{workspace_id}", || {
        get(workspaces::get_workspace)
    }),
    route(Method::PUT, "/api/v1/workspaces/{workspace_id}", || {
        put(workspaces::update_workspace)
    }),
    route(Method::DELETE, "/api/v1/workspaces/{workspace_id}", || {
        delete(workspaces::delete_workspace)
    }),
    // 工作区文件（复用 LocalFs）
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/files",
        || get(files::list_files),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/files/read",
        || get(files::read_file),
    ),
    route(
        Method::PUT,
        "/api/v1/workspaces/{workspace_id}/files/write",
        || put(files::write_file),
    ),
    route(
        Method::DELETE,
        "/api/v1/workspaces/{workspace_id}/files",
        || delete(files::delete_entry),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/files/upload",
        || post(files::upload_file),
    ),
    // 用户中心（批次 2）：资料 / 偏好 / BYOK key / 交易权限
    route(Method::GET, "/api/v1/users/me", || get(users::get_me)),
    route(Method::PUT, "/api/v1/users/me", || put(users::put_me)),
    route(Method::GET, "/api/v1/users/me/preferences", || {
        get(users::get_preferences)
    }),
    route(Method::PUT, "/api/v1/users/me/preferences", || {
        put(users::put_preferences)
    }),
    route(Method::GET, "/api/v1/users/me/api-keys", || {
        get(users::list_api_keys)
    }),
    route(Method::PUT, "/api/v1/users/me/api-keys", || {
        put(users::put_api_key)
    }),
    route(
        Method::DELETE,
        "/api/v1/users/me/api-keys/{provider}",
        || delete(users::delete_api_key),
    ),
    route(Method::GET, "/api/v1/users/me/trading-permission", || {
        get(users::get_trading_permission)
    }),
    route(Method::PUT, "/api/v1/users/me/trading-permission", || {
        put(users::put_trading_permission)
    }),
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
    // 审批（批次 3，docs/contracts/approvals.md §3）
    route(Method::GET, "/api/v1/threads/{thread_id}/approvals", || {
        get(approvals::list_approvals)
    }),
    route(Method::GET, "/api/v1/approvals/{approval_id}", || {
        get(approvals::get_approval)
    }),
    route(
        Method::POST,
        "/api/v1/approvals/{approval_id}/answer",
        || post(approvals::answer_approval),
    ),
    // 制品（批次 4a）：详情、修改、版本、绑定、分享、评论
    route(Method::GET, "/api/v1/artifacts/{artifact_id}", || {
        get(artifacts::get_artifact)
    }),
    route(Method::PATCH, "/api/v1/artifacts/{artifact_id}", || {
        patch(artifacts::patch_artifact)
    }),
    route(
        Method::GET,
        "/api/v1/artifacts/{artifact_id}/versions",
        || get(artifacts::list_versions),
    ),
    route(
        Method::PUT,
        "/api/v1/artifacts/{artifact_id}/binding",
        || put(artifacts::put_binding),
    ),
    route(
        Method::DELETE,
        "/api/v1/artifacts/{artifact_id}/binding",
        || delete(artifacts::delete_binding),
    ),
    route(
        Method::POST,
        "/api/v1/artifacts/{artifact_id}/publish",
        || post(artifacts::publish),
    ),
    route(
        Method::POST,
        "/api/v1/artifacts/{artifact_id}/unshare",
        || post(artifacts::unshare),
    ),
    route(
        Method::GET,
        "/api/v1/artifacts/{artifact_id}/comments",
        || get(artifacts::list_comments),
    ),
    route(
        Method::POST,
        "/api/v1/artifacts/{artifact_id}/comments",
        || post(artifacts::create_comment),
    ),
    route(
        Method::PATCH,
        "/api/v1/artifacts/{artifact_id}/comments/{comment_id}",
        || patch(artifacts::update_comment),
    ),
    route(
        Method::DELETE,
        "/api/v1/artifacts/{artifact_id}/comments/{comment_id}",
        || delete(artifacts::delete_comment),
    ),
    route(
        Method::POST,
        "/api/v1/artifacts/{artifact_id}/comments/read",
        || post(artifacts::mark_comments_read),
    ),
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
