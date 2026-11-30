//! HTTP 路由抽象。
//!
//! 这里只放与具体应用状态无关的类型：`Route<S>` / `Module<S>`。
//! `roostbot-api` 用 `AppState` 实例化，pack 用各自的 state trait 实例化；
//! 这样路由表可以搬出 API 而不形成循环依赖。

use axum::http::Method;
use axum::routing::MethodRouter;

/// 一条路由：方法 + 路径 + 构造 `MethodRouter<S>` 的闭包。
///
/// 用 `fn` 指针而不是 `MethodRouter` 值，是为了让各模块的表是 `const`，
/// 也方便同一路径的多个方法在组装时合并。
pub struct Route<S: 'static> {
    pub method: Method,
    pub path: &'static str,
    pub make: fn() -> MethodRouter<S>,
}

/// 一个模块拥有的路由集合。
#[derive(Clone, Copy)]
pub struct Module<S: 'static> {
    routes: &'static [Route<S>],
}

impl<S: 'static> Module<S> {
    #[must_use]
    pub const fn new(routes: &'static [Route<S>]) -> Self {
        Self { routes }
    }

    #[must_use]
    pub const fn routes(self) -> &'static [Route<S>] {
        self.routes
    }
}

/// 构造一条路由（`const` 上下文可用）。
pub const fn route<S: 'static>(
    method: Method,
    path: &'static str,
    make: fn() -> MethodRouter<S>,
) -> Route<S> {
    Route { method, path, make }
}
