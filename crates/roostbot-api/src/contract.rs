//! 路由清单聚合器：**唯一真相**来自各模块的 `routes::<module>::ROUTES`。
//!
//! [`crate::router::router`] 与 `--dump-routes` 都从 [`crate::routes::modules`] 展开，
//! 所以"实现了哪些接口"与"CI 校验的清单"不可能漂移 —— 不需要解析源码。
//!
//! 与前端契约的关系见 `contract/README.md`：前端调用清单在 `contract/api-contract.json`，
//! CI 用 `scripts/check-contract.mjs` 比对两张表。

pub use crate::routes::{Module, Route, modules, route};

/// 全部已实现的路由，按模块顺序展开。
///
/// 供 `--dump-routes` 与测试使用。
#[must_use]
pub fn declared() -> Vec<(&'static str, &'static str)> {
    crate::routes::all_routes()
        .map(|route| (route.method.as_str(), route.path))
        .collect()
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
            // 通配只允许以 axum 0.8 的参数形式出现（`{*path}`，对应契约里的
            // `{path:path}`），不允许裸 `*` 这种不受契约校验的花样。
            for segment in path.split('/') {
                if segment.contains('*') {
                    assert!(
                        segment.starts_with("{*") && segment.ends_with('}'),
                        "通配必须写成 {{*path}} 形式: {path}"
                    );
                }
            }
        }
    }
}
