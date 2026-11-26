//! SSE 编码：把 `Frame` 变成前端能直接消费的字面量。
//!
//! 格式固定为
//! ```text
//! id: run:<uuid>#<seq>\n
//! event: <type>\n
//! data: {json}\n
//! \n
//! ```
//! 其中 `event:` 行给依赖 EventSource 的旧客户端用，`data:` 里的 `type` 字段是新客户端用的。

use crate::event::Frame;

/// 游标：`run:<run_id>#<seq>`。重连时前端原样带回 `Last-Event-ID`。
#[must_use]
pub fn frame_id(frame: &Frame) -> String {
    format!("run:{}#{}", frame.run_id, frame.seq)
}

/// 编码一帧 SSE。返回的字符串以空行结尾（一帧的完整边界）。
#[must_use]
pub fn encode_frame(frame: &Frame) -> String {
    let data = serde_json::to_string(frame).expect("帧总能序列化");
    let event_name = frame.event.type_name();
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
    use crate::event::{Event, Lane};
    use roostbot_core::RunId;

    #[test]
    fn encodes_id_event_and_data() {
        let run_id = RunId::now();
        let frame = Frame::new(
            run_id,
            1,
            Lane::Root,
            Event::TextDelta {
                text: "a\nb".into(),
            },
        );
        let encoded = encode_frame(&frame);
        assert!(encoded.starts_with(&format!("id: run:{run_id}#1\n")));
        assert!(encoded.contains("event: text_delta\n"));
        // data 必须是单行 JSON（换行由 JSON 转义，不能破坏帧边界）
        let data_line = encoded
            .lines()
            .find(|l| l.starts_with("data: "))
            .expect("有 data 行");
        assert!(!data_line[6..].contains('\n'));
        assert!(encoded.ends_with("\n\n"));
    }

    #[test]
    fn cursor_is_stable() {
        let run_id = RunId::now();
        let frame = Frame::new(run_id, 42, Lane::Root, Event::KeepAlive);
        assert_eq!(frame_id(&frame), format!("run:{run_id}#42"));
    }
}
