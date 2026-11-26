//! 内部事件的出口。
//!
//! 与线上 `EventSink` 的区别：这里收的是 `AgentEventRecord`（语义事件），
//! 不是前端帧。实现方负责落库 / 转发 / 映射，但**不能反过来影响回合**。

use std::sync::{Arc, Mutex};

use crate::event::{AgentEvent, AgentEventRecord};

/// 事件消费者。实现方**不应阻塞**，失败自己记日志，不向引擎抛错。
pub trait AgentSink: Send + Sync {
    fn emit(&self, record: AgentEventRecord);
}

/// 扇出到多个 sink（例：一边落库、一边推给 SSE 连接）。
#[derive(Clone)]
pub struct FanoutSink {
    sinks: Arc<Vec<Arc<dyn AgentSink>>>,
}

impl std::fmt::Debug for FanoutSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FanoutSink")
            .field("sinks", &self.sinks.len())
            .finish()
    }
}

impl FanoutSink {
    #[must_use]
    pub fn new(sinks: Vec<Arc<dyn AgentSink>>) -> Self {
        Self {
            sinks: Arc::new(sinks),
        }
    }
}

impl AgentSink for FanoutSink {
    fn emit(&self, record: AgentEventRecord) {
        for sink in self.sinks.iter() {
            sink.emit(record.clone());
        }
    }
}

/// 丢弃一切。
#[derive(Debug, Default, Clone, Copy)]
pub struct NullSink;

impl AgentSink for NullSink {
    fn emit(&self, _record: AgentEventRecord) {}
}

/// 收集到内存（测试与对拍用）。
#[derive(Debug, Default)]
pub struct MemorySink {
    events: Mutex<Vec<AgentEvent>>,
}

impl MemorySink {
    #[must_use]
    pub fn events(&self) -> Vec<AgentEvent> {
        self.events.lock().expect("锁未被毒化").clone()
    }
}

impl AgentSink for MemorySink {
    fn emit(&self, record: AgentEventRecord) {
        self.events.lock().expect("锁未被毒化").push(record.event);
    }
}
