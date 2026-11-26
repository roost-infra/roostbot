//! client ↔ api 路径一致性。
//!
//! `client::paths` 与 `roostbot_api::contract::declared()` 是两份独立的路径定义，
//! 会随改动漂移。这里用**已声明的路由表**当唯一真相，逐条校验客户端构造出的
//! `(方法, 路径)` 都在服务端路由里。
//!
//! 归一化规则：路径参数（固定 UUID 与 `{thread_id}` / `{run_id}` 模板）统一折叠成 `{}`，
//! 否则 `/threads/<uuid>/messages` 永远对不上 `/threads/{thread_id}/messages`。

use std::collections::BTreeSet;

use roostbot_client::paths;
use roostbot_core::{RunId, ThreadId};

/// 固定 UUID，避免测试依赖随机值；也保证归一化不靠"猜"。
const THREAD: &str = "018f0000-0000-7000-8000-000000000000";
const RUN: &str = "018f0000-0000-7000-8000-000000000001";

/// 已知 client 有、api 未声明（或故意不实现）的路径。
///
/// **不要为了让测试变绿去改 api 的路由表凑数**：新增一条就写明原因。
/// 目前为空 —— client 的 5 条路径 api 都已实现。
const KNOWN_UNIMPLEMENTED: &[(&str, &str)] = &[];

fn thread() -> ThreadId {
    THREAD.parse().expect("测试用 UUID 合法")
}

fn run() -> RunId {
    RUN.parse().expect("测试用 UUID 合法")
}

/// 客户端实际会发出的全部 `(方法, 路径)`。
///
/// 新增 `paths::*` 用法时必须同步这里，否则一致性测试覆盖不到。
fn client_routes() -> Vec<(&'static str, String)> {
    vec![
        ("GET", paths::health()),
        ("GET", paths::health_ready()),
        ("POST", paths::thread_messages(thread())),
        ("GET", paths::thread_events(thread())),
        ("GET", paths::run(run())),
    ]
}

/// 把路径参数折叠成 `{}`：模板参数与真实 UUID 都能归一化。
fn normalize(path: &str) -> String {
    path.split('/')
        .map(|segment| {
            let is_template = segment.starts_with('{') && segment.ends_with('}');
            let is_uuid = segment.parse::<ThreadId>().is_ok() || segment.parse::<RunId>().is_ok();
            if is_template || is_uuid {
                "{}".to_owned()
            } else {
                segment.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn declared_pairs() -> BTreeSet<(&'static str, String)> {
    roostbot_api::contract::declared()
        .into_iter()
        .map(|(method, path)| (method, normalize(path)))
        .collect()
}

fn whitelisted_pairs() -> BTreeSet<(&'static str, String)> {
    KNOWN_UNIMPLEMENTED
        .iter()
        .map(|(method, path)| (*method, normalize(path)))
        .collect()
}

#[test]
fn every_client_route_is_declared_by_api() {
    let declared = declared_pairs();
    let whitelist = whitelisted_pairs();
    let routes = client_routes();

    // 覆盖性：上面列出的路由数量必须等于 paths 的全部用法，防止漏测。
    assert_eq!(routes.len(), 5, "新增 paths 用法后请同步 client_routes()");

    for (method, path) in routes {
        let normalized = normalize(&path);
        let declared_hit = declared.contains(&(method, normalized.clone()));
        let whitelist_hit = whitelist.contains(&(method, normalized.clone()));
        assert!(
            declared_hit ^ whitelist_hit,
            "client 路径与 api 不一致：{method} {path}\n\
             （归一化 {normalized}；已声明={declared_hit}，白名单={whitelist_hit}）"
        );
    }
}

#[test]
fn whitelist_is_not_stale() {
    let declared = declared_pairs();
    let whitelist = whitelisted_pairs();
    let client: BTreeSet<(&'static str, String)> = client_routes()
        .into_iter()
        .map(|(method, path)| (method, normalize(&path)))
        .collect();

    for entry in &whitelist {
        assert!(
            client.contains(entry),
            "白名单里的路径 client 并不使用：{} {}",
            entry.0,
            entry.1
        );
        assert!(
            !declared.contains(entry),
            "白名单条目其实已被 api 实现，删掉它：{} {}",
            entry.0,
            entry.1
        );
    }
}

#[test]
fn normalization_folds_templates_and_uuids() {
    // 归一化本身是测试的基础，先证明它没坏。
    assert_eq!(
        normalize("/api/v1/threads/{thread_id}/messages"),
        "/api/v1/threads/{}/messages"
    );
    assert_eq!(
        normalize("/api/v1/threads/018f0000-0000-7000-8000-000000000000/events"),
        "/api/v1/threads/{}/events"
    );
    assert_eq!(normalize("/health"), "/health");
}
