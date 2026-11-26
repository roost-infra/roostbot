//! 路径构造。**唯一**允许拼 URL 的地方 —— 路由变了只改这里。
//!
//! 与 `roostbot-api::contract` 的路由表必须一致；两者由一个契约测试兜底。

use roostbot_core::{RunId, ThreadId};

#[must_use]
pub fn health() -> String {
    "/health".to_owned()
}

#[must_use]
pub fn health_ready() -> String {
    "/health/ready".to_owned()
}

#[must_use]
pub fn thread_messages(thread_id: ThreadId) -> String {
    format!("/api/v1/threads/{thread_id}/messages")
}

#[must_use]
pub fn thread_events(thread_id: ThreadId) -> String {
    format!("/api/v1/threads/{thread_id}/events")
}

#[must_use]
pub fn run(run_id: RunId) -> String {
    format!("/api/v1/runs/{run_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_absolute_and_versioned() {
        let thread = ThreadId::now();
        let run_id = RunId::now();
        for path in [
            health(),
            health_ready(),
            thread_messages(thread),
            thread_events(thread),
            run(run_id),
        ] {
            assert!(path.starts_with('/'), "路径必须绝对: {path}");
        }
        assert_eq!(
            thread_messages(thread),
            format!("/api/v1/threads/{thread}/messages")
        );
    }
}
