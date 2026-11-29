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

/// 增量解码器：喂字节块，吐出完整帧。
///
/// 服务端 `encode_frame` 与这个解码器是一对：任何客户端（我们的 `roostbot-client`、
/// 前端、将来的 CLI）都必须按同一套规则切帧。
///
/// 规则：
/// - 一帧以**空行**结束；`\n\n` 与 `\r\n\r\n` 都接受。
/// - `:` 开头是注释（心跳 `: ping`），丢弃。
/// - 只认识 `id:` / `event:` / `data:`；其它字段忽略（SSE 规范允许）。
/// - `data:` 可以多行，按规范用 `\n` 拼接。
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buffer: String,
}

impl FrameDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 喂一段文本，返回其中已经完整的帧。
    pub fn push(&mut self, chunk: &str) -> Vec<Frame> {
        self.buffer.push_str(chunk);
        let mut frames = Vec::new();
        loop {
            let Some((raw, rest)) = split_frame(&self.buffer) else {
                break;
            };
            let consumed = self.buffer.len() - rest.len();
            self.buffer.drain(..consumed);
            if let Some(frame) = parse_frame(&raw) {
                frames.push(frame);
            }
        }
        frames
    }
}

/// 找第一个空行边界，返回（帧文本，剩余文本）。
fn split_frame(buffer: &str) -> Option<(String, String)> {
    let lf = buffer.find("\n\n").map(|idx| (idx, 2));
    let crlf = buffer.find("\r\n\r\n").map(|idx| (idx, 4));
    let (idx, width) = match (lf, crlf) {
        (Some(a), Some(b)) => {
            if a.0 <= b.0 {
                a
            } else {
                b
            }
        }
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    Some((buffer[..idx].to_owned(), buffer[idx + width..].to_owned()))
}

fn parse_frame(raw: &str) -> Option<Frame> {
    let mut data = String::new();
    let mut has_data = false;
    for line in raw.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let Some((field, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.strip_prefix(' ').unwrap_or(value);
        if field == "data" {
            if has_data {
                data.push('\n');
            }
            data.push_str(value);
            has_data = true;
        }
    }
    if !has_data {
        return None;
    }
    serde_json::from_str(&data).ok()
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
            seq: None,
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

    #[test]
    fn decoder_handles_split_and_multiple_frames() {
        let run_id = RunId::now();
        let thread_id = ThreadId::now();
        let a = Frame::new(
            run_id,
            thread_id,
            1,
            Notification::TurnStarted {
                turn_id: TurnId::now(),
            },
        );
        let b = Frame::new(
            run_id,
            thread_id,
            2,
            Notification::TurnCompleted {
                turn_id: TurnId::now(),
                status: crate::item::TurnStatus::Completed,
                error: None,
                usage: None,
                cache_hit_ratio: None,
                next_turn_queued: false,
                token_totals: None,
                recovery: None,
            },
        );
        let text = format!("{}{}", encode_frame(&a), encode_frame(&b));

        // 故意在帧中间切断
        let split = text.len() / 2;
        let mut decoder = FrameDecoder::new();
        let first = decoder.push(&text[..split]);
        let second = decoder.push(&text[split..]);
        let mut all = first;
        all.extend(second);
        assert_eq!(all, vec![a, b]);
    }

    #[test]
    fn decoder_ignores_keepalive_comments() {
        let mut decoder = FrameDecoder::new();
        assert!(decoder.push(": ping\n\n").is_empty());
        assert!(decoder.push(":\n\n").is_empty());
    }

    /// issue #196：心跳帧要足够小、频率可控，才不会让长回合的传输开销变成噪声。
    /// 默认 10s 一拍，一帧约 250 字节 → 15 分钟回合不到 25KB。
    #[test]
    fn heartbeat_frame_is_small_and_decodes() {
        let frame = Frame::new(
            RunId::now(),
            ThreadId::now(),
            7,
            Notification::Heartbeat {
                turn_id: TurnId::now(),
                ts: 1_700_000_000_000,
            },
        );
        let encoded = encode_frame(&frame);
        assert!(encoded.contains("event: heartbeat\n"));
        assert!(encoded.ends_with("\n\n"));
        assert!(
            encoded.len() < 400,
            "心跳帧必须保持很小（实际 {} 字节）",
            encoded.len()
        );

        let mut decoder = FrameDecoder::new();
        assert_eq!(decoder.push(&encoded), vec![frame]);
    }

    #[test]
    fn decoder_accepts_crlf_and_multiline_data() {
        let payload = r#"{"run_id":"018f0000-0000-7000-8000-000000000000","thread_id":"018f0000-0000-7000-8000-000000000001","seq":1,"type":"turn_started","turn_id":"018f0000-0000-7000-8000-000000000002"}"#;
        let raw = format!("id: run:x#1\r\nevent: turn_started\r\ndata: {payload}\r\n\r\n");
        let mut decoder = FrameDecoder::new();
        let frames = decoder.push(&raw);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].seq, 1);
    }
}
