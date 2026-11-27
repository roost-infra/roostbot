//! 键布局与线上编码。
//!
//! 键（`rb:` = roostbot）：
//!
//! ```text
//! rb:run:{run_id}              Stream  帧：字段 seq（十进制）与 frame（Frame JSON）
//! rb:run:{run_id}:thread       String  run → thread（存在性标记；清理 latest 时用来比对）
//! rb:thread:{thread_id}:latest String  该线程最近的 run id
//! ```
//!
//! **流条目 ID 就是序号**：`XADD rb:run:{id} {seq}-0 seq {seq} frame {json}`。
//! Redis 只要求 ID 严格递增，毫秒段存 seq 完全合法；这样 `XRANGE (after +` 可以直接
//! 用 `after + 1`（闭区间）表达"只发 seq > after"，不需要额外的 seq 索引，也不会出现
//! "INCR 分配的值和引擎帧里 seq 漂移"的第二真相。

use redis::streams::StreamId;
use roostbot_core::{RunId, ThreadId};
use roostbot_protocol::Frame;

/// `rb:run:` + run uuid。
pub(crate) fn stream_key(run_id: RunId) -> String {
    format!("rb:run:{run_id}")
}

/// `rb:run:` + run uuid + `:thread`。
pub(crate) fn marker_key(run_id: RunId) -> String {
    format!("rb:run:{run_id}:thread")
}

/// `rb:thread:` + thread uuid + `:latest`。
pub(crate) fn latest_key(thread_id: ThreadId) -> String {
    format!("rb:thread:{thread_id}:latest")
}

/// 帧序号 → stream ID。零号不存在（序号从 1 起）。
pub(crate) fn stream_id(seq: u64) -> String {
    format!("{seq}-0")
}

/// 回放的起始 ID（**闭区间**）。`after` 为空时从最小 ID 开始。
pub(crate) fn replay_start(after: Option<u64>) -> String {
    after.map_or_else(|| "-".to_owned(), |seq| stream_id(seq.saturating_add(1)))
}

/// 实时 `XREAD` 的起点（**开区间**：只返回比它大的 ID）。
pub(crate) fn live_start(after: Option<u64>) -> String {
    after.map_or_else(|| "0-0".to_owned(), stream_id)
}

/// 帧 → JSON。序列化失败（理论上不会）由调用方记日志并丢帧。
pub(crate) fn encode_frame(frame: &Frame) -> Result<String, serde_json::Error> {
    serde_json::to_string(frame)
}

/// stream 条目 → 帧。坏数据只记日志、跳过：传输层不是真相，不能因为一条脏数据断开 SSE。
pub(crate) fn decode_frame(entry: &StreamId) -> Option<Frame> {
    let raw: String = entry.get("frame")?;
    let frame: Frame = match serde_json::from_str(&raw) {
        Ok(frame) => frame,
        Err(error) => {
            tracing::warn!(id = %entry.id, %error, "Redis 里的帧 JSON 解析失败，跳过");
            return None;
        }
    };
    if let Some(seq) = entry.get::<u64>("seq")
        && seq != frame.seq
    {
        tracing::warn!(
            id = %entry.id,
            field = seq,
            parsed = frame.seq,
            "帧的 seq 字段与 JSON 不一致，以 JSON 为准"
        );
    }
    Some(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_use_the_documented_layout() {
        let run = RunId::now();
        let thread = ThreadId::now();
        assert_eq!(stream_key(run), format!("rb:run:{run}"));
        assert_eq!(marker_key(run), format!("rb:run:{run}:thread"));
        assert_eq!(latest_key(thread), format!("rb:thread:{thread}:latest"));
    }

    #[test]
    fn stream_ids_are_the_frame_seq() {
        assert_eq!(stream_id(1), "1-0");
        assert_eq!(stream_id(u64::MAX), "18446744073709551615-0");
    }

    #[test]
    fn cursors_translate_after_into_redis_ranges() {
        assert_eq!(replay_start(None), "-");
        assert_eq!(replay_start(Some(2)), "3-0");
        assert_eq!(replay_start(Some(u64::MAX)), "18446744073709551615-0");

        assert_eq!(live_start(None), "0-0");
        assert_eq!(live_start(Some(2)), "2-0");
    }
}
