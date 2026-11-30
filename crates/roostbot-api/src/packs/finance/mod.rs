//! 金融 pack（阶段 0）：行情/看板/推送路由。
//!
//! 数据适配仍在 `roostbot-market` / `roostbot-market-stream`；本模块只拥有 HTTP 面。
//! 后续阶段把 tools / prompts / web 也搬进来，再由 Cargo crate 强制边界。

pub mod routes;

use crate::routes::Module;

/// 金融 pack 拥有的路由模块，顺序与原 `routes::modules` 一致。
#[must_use]
pub fn modules() -> Vec<Module> {
    routes::modules()
}
