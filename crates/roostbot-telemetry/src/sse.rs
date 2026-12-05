//! SSE 连接的生命周期指标。
//!
//! SSE 是**长连接**：`http_request_duration_seconds` 不记它（见 [`crate::http`]），
//! 连接数、存活时长、慢消费者与断开原因各自有指标：
//!
//! | 指标 | 何时打点 |
//! |---|---|
//! | `sse_connections{stream}` | [`SseGuard::new`]（+1）/ `Drop`（-1）|
//! | `sse_connection_seconds{stream}` | `Drop` 时记一条存活时长 |
//! | `sse_slow_consumers_total{stream}` | 广播 `RecvError::Lagged` 分支 |
//! | `sse_disconnects_total{reason}` | 显式 `disconnect(reason)` 或 `Drop` 兜底 |
//!
//! # 为什么用 RAII
//!
//! 客户端断连时 axum 直接丢弃 body stream，**不会**调用任何收尾代码。把递减放在
//! `Drop` 里，`sse_connections` 才不会随着断连一路涨到天上去——这是排查"连接泄漏"
//! 的唯一可行口径（真实维护者：`routes/threads.rs`、`routes/rooms.rs`、
//! `routes/computers.rs`）。
//!
//! `reason` 只允许三个值（有限集合）：
//!
//! - `turn_completed`：收到终态帧、正常收尾；
//! - `channel_closed`：广播发送端关闭（run 已退休）；
//! - `client_closed`：没有显式原因就被丢弃（客户端断连 / 服务端取消）。

use std::time::Instant;

use crate::metrics::Telemetry;

/// 一条 SSE 连接的守卫。**必须**在流生成器里持有到结束。
#[derive(Debug)]
pub struct SseGuard {
    telemetry: Telemetry,
    stream: &'static str,
    started: Instant,
    /// 已经记过断开原因（避免 `disconnect` + `Drop` 双计）。
    disconnected: bool,
}

impl SseGuard {
    /// 连接建立：`sse_connections{stream}` +1，开始计时。
    #[must_use]
    pub fn new(telemetry: Telemetry, stream: &'static str) -> Self {
        telemetry.sse_connection_inc(stream);
        Self {
            telemetry,
            stream,
            started: Instant::now(),
            disconnected: false,
        }
    }

    /// 广播通道 `Lagged`：客户端跟不上，帧被跳过。
    pub fn slow_consumer(&self) {
        self.telemetry.sse_slow_consumer(self.stream);
    }

    /// 记断开原因（只生效一次；之后 `Drop` 不再兜底计 `client_closed`）。
    pub fn disconnect(&mut self, reason: &str) {
        if self.disconnected {
            return;
        }
        self.disconnected = true;
        self.telemetry.sse_disconnect(reason);
    }
}

impl Drop for SseGuard {
    fn drop(&mut self) {
        self.telemetry.sse_connection_dec(self.stream);
        self.telemetry
            .sse_connection_seconds(self.stream, self.started.elapsed().as_secs_f64());
        if !self.disconnected {
            self.telemetry.sse_disconnect("client_closed");
        }
    }
}

/// 是否是 SSE 长连接路由（与 `roostbot-api::router::is_timeout_excluded` 同一条规则）。
///
/// 放在 K 面是因为调用方是控制面（`roostbot-api::router`）而判定本身是纯字符串逻辑；
/// 留在 D 面的 `http` 模块会让 api 为了一个字符串判断去依赖整个导出器。
#[must_use]
pub fn is_sse_route(route: &str) -> bool {
    let route = route.trim_end_matches('/');
    route.ends_with("/events") || route.ends_with("/stream") || route.ends_with("/watch")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::tests::{render, test_telemetry};

    #[test]
    fn explicit_disconnect_counts_once_and_reconnects_balance() {
        let (telemetry, registry, _provider) = test_telemetry();
        {
            let mut guard = SseGuard::new(telemetry.clone(), "threads");
            guard.slow_consumer();
            guard.slow_consumer();
            guard.disconnect("turn_completed");
            // 重复调用不应双计。
            guard.disconnect("channel_closed");
        }
        let text = render(&registry);
        assert!(
            text.contains("sse_connections{stream=\"threads\"} 0"),
            "{text}"
        );
        assert!(
            text.contains("sse_disconnects_total{reason=\"turn_completed\"} 1"),
            "{text}"
        );
        assert!(
            !text.contains("sse_disconnects_total{reason=\"client_closed\"}"),
            "显式断开后 Drop 不该再兜底: {text}"
        );
        assert!(
            text.contains("sse_slow_consumers_total{stream=\"threads\"} 2"),
            "{text}"
        );
        assert!(
            text.contains("sse_connection_seconds_count{stream=\"threads\"} 1"),
            "{text}"
        );
    }

    /// 没显式收尾就被丢弃（客户端断连）：兜底记 `client_closed`，连接数归零。
    #[test]
    fn dropped_without_reason_counts_as_client_closed() {
        let (telemetry, registry, _provider) = test_telemetry();
        drop(SseGuard::new(telemetry, "rooms"));
        let text = render(&registry);
        assert!(
            text.contains("sse_connections{stream=\"rooms\"} 0"),
            "{text}"
        );
        assert!(
            text.contains("sse_disconnects_total{reason=\"client_closed\"} 1"),
            "{text}"
        );
    }
}
