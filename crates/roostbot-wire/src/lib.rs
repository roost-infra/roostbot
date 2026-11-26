//! 映射层：`AgentEvent` → `roostbot_protocol::Event`。
//!
//! 存在理由（照搬 Codex 的分层，见 `docs/design/codex-notes.md`）：
//! 内部事件描述"发生了什么"，线上事件描述"用户看到什么"。两者会分叉：
//!
//! - 内部会有 `ToolCallFinished { ok, preview }`，线上可能要拆成多个 UI 项；
//! - 线上有 `KeepAlive` 与游标，内部完全不需要；
//! - 将来做"历史分页/线程列表"时，线上还会有大量内部不存在的事件。
//!
//! 所以映射必须是一个**显式的、可单测的**函数，而不是在引擎里 `match`。

use roostbot_agent::event::{AgentEvent, AgentEventRecord, AgentScope, AgentStatus};
use roostbot_protocol::{Event, Frame, Lane, RunStatus};

/// 把一个回合的内部事件映射成线上帧。
#[derive(Debug, Clone, Copy)]
pub struct FrameMapper {
    scope: AgentScope,
    lane: Lane,
}

impl FrameMapper {
    #[must_use]
    pub fn new(scope: AgentScope) -> Self {
        // lane 是从"有没有父线程"推出来的，agent 自己不需要知道 lane 这个概念。
        let lane = match scope.parent_thread_id {
            Some(parent) => Lane::Task(parent.as_uuid()),
            None => Lane::Root,
        };
        Self { scope, lane }
    }

    #[must_use]
    pub const fn lane(&self) -> Lane {
        self.lane
    }

    #[must_use]
    pub fn to_frame(&self, record: &AgentEventRecord) -> Frame {
        Frame::new(
            self.scope.run_id,
            record.seq,
            self.lane,
            map_event(&self.scope, &record.event),
        )
    }
}

fn map_event(scope: &AgentScope, event: &AgentEvent) -> Event {
    match event {
        AgentEvent::RunStarted => Event::RunStart {
            thread_id: scope.thread_id,
            run_id: scope.run_id,
        },
        AgentEvent::TextDelta { text } => Event::TextDelta { text: text.clone() },
        AgentEvent::Reasoning { text } => Event::Reasoning { text: text.clone() },
        AgentEvent::ToolCallStarted {
            call_id,
            name,
            args,
        } => Event::ToolCall {
            call_id: call_id.clone(),
            name: name.clone(),
            args: args.clone(),
        },
        AgentEvent::ToolCallFinished(outcome) => Event::ToolResult {
            call_id: outcome.call_id.clone(),
            ok: outcome.ok,
            preview: outcome.preview.clone(),
        },
        AgentEvent::Interrupted { reason, payload } => Event::Interrupt {
            reason: reason.clone(),
            payload: payload.clone(),
        },
        AgentEvent::RunFinished { status, error } => Event::RunEnd {
            status: match status {
                AgentStatus::Completed => RunStatus::Completed,
                AgentStatus::Failed => RunStatus::Failed,
                AgentStatus::Cancelled => RunStatus::Cancelled,
            },
            error: error.clone(),
        },
    }
}

#[cfg(test)]
mod tests {
    use roostbot_agent::event::ToolOutcome;
    use roostbot_core::{RunId, ThreadId};
    use serde_json::json;

    use super::*;

    fn root() -> AgentScope {
        AgentScope::root(ThreadId::now(), RunId::now())
    }

    #[test]
    fn root_scope_maps_to_root_lane() {
        let scope = root();
        let mapper = FrameMapper::new(scope);
        assert_eq!(mapper.lane(), Lane::Root);

        let frame = mapper.to_frame(&AgentEventRecord::new(1, AgentEvent::RunStarted));
        assert_eq!(frame.seq, 1);
        assert_eq!(frame.run_id, scope.run_id);
        assert!(
            matches!(frame.event, Event::RunStart { thread_id, .. } if thread_id == scope.thread_id)
        );
    }

    #[test]
    fn subagent_scope_maps_to_task_lane_keyed_by_parent() {
        let parent = ThreadId::now();
        let scope = AgentScope {
            thread_id: ThreadId::now(),
            run_id: RunId::now(),
            parent_thread_id: Some(parent),
        };
        let mapper = FrameMapper::new(scope);
        assert_eq!(mapper.lane(), Lane::Task(parent.as_uuid()));
    }

    #[test]
    fn every_agent_event_maps_and_keeps_seq() {
        let scope = root();
        let mapper = FrameMapper::new(scope);
        let events = [
            AgentEvent::RunStarted,
            AgentEvent::TextDelta { text: "hi".into() },
            AgentEvent::Reasoning { text: "why".into() },
            AgentEvent::ToolCallStarted {
                call_id: "c1".into(),
                name: "echo".into(),
                args: json!({"text": "x"}),
            },
            AgentEvent::ToolCallFinished(ToolOutcome {
                call_id: "c1".into(),
                ok: true,
                preview: "x".into(),
            }),
            AgentEvent::Interrupted {
                reason: "approve".into(),
                payload: json!({"order": 1}),
            },
            AgentEvent::RunFinished {
                status: AgentStatus::Completed,
                error: None,
            },
        ];
        for (index, event) in events.into_iter().enumerate() {
            let seq = u64::try_from(index).unwrap() + 1;
            let frame = mapper.to_frame(&AgentEventRecord::new(seq, event));
            assert_eq!(frame.seq, seq);
            // 关键不变量：内部事件不会变成 KeepAlive（那是传输层专属）。
            assert!(!matches!(frame.event, Event::KeepAlive));
        }
    }

    #[test]
    fn failed_run_carries_error_text() {
        let mapper = FrameMapper::new(root());
        let frame = mapper.to_frame(&AgentEventRecord::new(
            9,
            AgentEvent::RunFinished {
                status: AgentStatus::Failed,
                error: Some("boom".into()),
            },
        ));
        assert!(matches!(
            frame.event,
            Event::RunEnd { status: RunStatus::Failed, error: Some(ref e) } if e == "boom"
        ));
    }
}
