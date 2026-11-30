//! 领域 pack 注册表（阶段 0：逻辑归属，行为不变）。
//!
//! 目标边界见 `docs/design/harness-business-split.md`：
//! harness（agent/protocol/core）→ platform（billing/identity/settings）→ packs。
//! 当前只把金融路由从 `routes` 移出，Cargo 级拆分留到阶段 2。

pub mod core;
pub mod finance;

use crate::routes::Module;

/// 全部启用 pack 的路由，顺序必须与重构前 `routes::modules` 完全一致。
#[must_use]
pub fn modules() -> Vec<Module> {
    let mut modules = core::modules_before_finance();
    modules.extend(finance::modules());
    modules.extend(core::modules_after_finance());
    modules
}
