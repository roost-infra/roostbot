//! SSE 编码：把 `Frame` 变成浏览器能直接消费的字面量。
//!
//! ```text
//! id: run:<run_id>#<seq>
//! event: <type>
//! data: {json}
//!
//! ```

use crate::notification::Frame;

/// 游标：`run:<run_id>#<seq>`。重连时前端原样带回 `Last-Event-ID`。
#[must_use]
pub fn frame_id(frame: &Frame) -> String {
    format!("run:{}#{}", frame.run_id, frame.seq)
}

/// 编码一帧 SSE（以空行结尾）。
#[must_use]
pub fn encode_frame(frame: &Frame) -> String {
    let data = serde_json::to_string(frame).expect("帧总能序列化");
    let event_name = frame.notification.type_name();
    format!(
        "id: {}\nevent: {}\ndata: {}\n\n",
        frame_id(frame),
        event_name,
        data
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::{Item, ItemId, ItemKind, ItemStatus};
    use crate::notification::Notification;
    use roostbot_core::{RunId, ThreadId, TurnId};

    #[test]
    fn encodes_id_event_and_data() {
        let run_id = RunId::now();
        let thread_id = ThreadId::now();
        let item = Item {
            id: ItemId::now(),
            turn_id: TurnId::now(),
            status: ItemStatus::Started,
            kind: ItemKind::AgentMessage {
                text: "a\nb".into(),
            },
        };
        let frame = Frame::new(run_id, thread_id, 1, Notification::ItemStarted { item });
        let encoded = encode_frame(&frame);
        assert!(encoded.starts_with(&format!("id: run:{run_id}#1\n")));
        assert!(encoded.contains("event: item_started\n"));
        let data_line = encoded
            .lines()
            .find(|l| l.starts_with("data: "))
            .expect("有 data 行");
        // data 必须是单行 JSON（换行被转义，不能破坏帧边界）
        assert!(!data_line[6..].contains('\n'));
        assert!(encoded.ends_with("\n\n"));
    }

    #[test]
    fn cursor_is_stable() {
        let run_id = RunId::now();
        let frame = Frame::new(
            run_id,
            ThreadId::now(),
            42,
            Notification::TurnStarted {
                turn_id: TurnId::now(),
            },
        );
        assert_eq!(frame_id(&frame), format!("run:{run_id}#42"));
    }
}
