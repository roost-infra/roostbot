//! 路由模块表：每个模块自己拥有并注册路由。
//!
//! 新模块只需要：
//! 1. 新建 `routes/<module>.rs`，暴露 `pub const ROUTES: &[Route]` 与 `module()`；
//! 2. 在 [`modules`] 里加一行。
//!
//! `contract::declared()`（`--dump-routes`）与 [`crate::router::router`] 都只从
//! 这张表展开，**不存在第二份路由清单**——否则接口实现与契约校验会漂移。

pub mod approvals;
pub mod artifacts;
pub mod auth_aliases;
pub mod automations;
pub mod billing;
pub mod bots;
pub mod browser;
pub mod browser_stream;
pub mod calendar;
pub mod chart_annotations;
pub mod computers;
pub mod connected_apps;
pub mod content_desk;
pub mod dm;
pub mod features;
pub mod files;
pub mod health;
pub mod insights;
pub mod keys;
pub mod knowledge;
pub mod marketplace;
pub mod mcp;
pub mod mcp_oauth;
pub mod mcp_vault;
pub mod memo;
pub mod memory;
pub mod models;
pub mod news;
pub mod oauth;
pub mod orders;
pub mod page_plugins;
pub mod plugins;
pub mod providers;
pub mod ptc;
pub mod public;
pub mod research;
pub mod reviews;
pub mod rooms;
pub mod sandbox;
pub mod sec_proxy;
pub mod share_links;
pub mod skills;
pub mod subagent_tasks;
pub mod subagents;
pub mod thread_lifecycle;
pub mod threads;
pub mod user_center;
pub mod users;
pub mod wechat;
pub mod workspace_moves;
pub mod workspace_ops;
pub mod workspace_tool_surface;
pub mod workspaces;

use axum::http::Method;
use axum::routing::MethodRouter;

use crate::state::AppState;

/// 一条路由：方法 + 路径 + 构造 `MethodRouter` 的闭包。
///
/// 用 `fn` 指针而不是 `MethodRouter` 值，是为了让各模块的表是 `const`，
/// 也方便同一路径的多个方法在组装时合并。
pub struct Route {
    pub method: Method,
    pub path: &'static str,
    pub make: fn() -> MethodRouter<AppState>,
}

/// 构造一条路由（`const` 上下文可用）。
pub const fn route(
    method: Method,
    path: &'static str,
    make: fn() -> MethodRouter<AppState>,
) -> Route {
    Route { method, path, make }
}

/// 一个模块拥有的路由集合。
#[derive(Clone, Copy)]
pub struct Module {
    routes: &'static [Route],
}

impl Module {
    #[must_use]
    pub const fn new(routes: &'static [Route]) -> Self {
        Self { routes }
    }

    #[must_use]
    pub const fn routes(self) -> &'static [Route] {
        self.routes
    }
}

/// 全部模块，**顺序即路由顺序**（`--dump-routes` 逐字节依赖它）。
///
/// 新增模块只在这里加一行。
#[must_use]
pub fn modules() -> Vec<Module> {
    crate::packs::modules()
}

/// 按模块顺序展开的全部路由。
pub fn all_routes() -> impl Iterator<Item = &'static Route> {
    modules().into_iter().flat_map(Module::routes)
}
