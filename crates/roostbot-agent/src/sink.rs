//! 事件出口。引擎只认识这个 trait，不认识 SSE / WebSocket / 数据库。

use roostbot_protocol::Event;

/// 事件消费者：SSE 连接、事件表写入、测试替身都实现它。
///
/// 约定：实现方**不应阻塞**；落库/广播失败由实现方自己记日志，不向引擎抛错
/// （回合不能因为一次广播失败而失败）。
pub trait EventSink: Send + Sync {
    fn emit(&self, event: Event);
}

/// 丢弃一切（测试用）。
#[derive(Debug, Default, Clone, Copy)]
pub struct NullSink;

impl EventSink for NullSink {
    fn emit(&self, _event: Event) {}
}

/// 收集到内存（测试用）。
#[derive(Debug, Default)]
pub struct MemorySink {
    events: std::sync::Mutex<Vec<Event>>,
}

impl MemorySink {
    #[must_use]
    pub fn events(&self) -> Vec<Event> {
        self.events.lock().expect("锁未被毒化").clone()
    }
}

impl EventSink for MemorySink {
    fn emit(&self, event: Event) {
        self.events.lock().expect("锁未被毒化").push(event);
    }
}
