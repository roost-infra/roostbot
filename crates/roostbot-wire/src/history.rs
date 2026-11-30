//! 历史 items → 前端 replay 事件（`{event, data}`）。
//!
//! 与 [`WireMapper`](crate::WireMapper) 同一张形状表：实时帧与历史**共用**
//! 前端那一套事件词汇（`session/stream/processStreamEvent.ts` +
//! `lib/roostbot/events.ts`），历史回放只是把 items 合成同一批事件再喂回同一个
//! handler 链。子代理任务面板的 `GET …/tasks/{task_id}/history` 原样把
//! `event` / `data` 交给前端 `hydrateTaskTranscript`（它做
//! `{...item.data, event: item.event}`），所以这里：
//!
//! - **只读**：不写存储、不产生副作用；
//! - **不补偿**：缺字段就是缺，宁可少画一条，也不在这里造数据；
//! - **顺序按 `seq`**：存储读出来的 item 正常已按 seq 升序，这里再稳定排序一次，
//!   内存实现 / PG 实现 / 未来分页拼接都不会让顺序漂移。
//!
//! 只映射子代理 transcript 会展示的四类内容（正文 / 推理 / 工具调用 / 工具结果）
//! 与 `user_message`。`approval_request`（子代理没有 HITL）、`plan`、
//! `sub_agent_result`、`system_message`、`summary`、`compaction`、`series_marker`
//! 不是子代理详情里的对话内容，跳过——前端 `projectSubagentHistory` 对未知事件
//! 只会 warn，多发一种只是噪音。

use roostbot_protocol::item::{Item, ItemKind};
use serde_json::{Map, Value, json};

/// 一条历史回放事件。形状就是前端要的 `{event, data}`（路由层负责序列化）。
#[derive(Debug, Clone, PartialEq)]
pub struct ReplayEvent {
    /// 前端事件名（`user_message` / `message_chunk` / `tool_calls` / …）。
    pub event: &'static str,
    /// 事件字段。前端会把它展开到事件对象上（`{...data, event}`）。
    pub data: Value,
}

/// 一个 turn 的 items → 前端 replay 事件（按 `seq` 升序）。
///
/// 不按 turn 分组：子代理 transcript 是"这一次任务"的连续对话，前端
/// `projectSubagentHistory` 只按事件顺序累加，不读 `turn_index`。
#[must_use]
pub fn replay_events(items: &[Item]) -> Vec<ReplayEvent> {
    let mut ordered: Vec<&Item> = items.iter().collect();
    ordered.sort_by_key(|item| item.seq.unwrap_or(u64::MAX));
    ordered.into_iter().flat_map(project_item).collect()
}

/// 一条 item → 0..n 条回放事件。
fn project_item(item: &Item) -> Vec<ReplayEvent> {
    match &item.kind {
        ItemKind::UserMessage { text, images } => {
            let mut data = json!({ "content": text, "role": "user", "metadata": {} });
            // 历史回放也要能重新显示图片：`images` 是引用（不含 base64），
            // 前端按 `images[].url` 拉原图。没有图片时不写这个键（旧形状不变）。
            if !images.is_empty() {
                data["images"] = json!(images);
            }
            vec![ReplayEvent {
                event: "user_message",
                data,
            }]
        }
        ItemKind::AgentMessage { text } => {
            if text.is_empty() {
                return Vec::new();
            }
            vec![ReplayEvent {
                event: "message_chunk",
                data: json!({ "content_type": "text", "content": text, "role": "assistant" }),
            }]
        }
        ItemKind::Reasoning { text } => {
            // 推理是快照：start → 正文 → complete。与前端 `events.ts` 的
            // `reasoningSignal` / `reasoningChunk` 逐字段一致。
            let mut events = vec![ReplayEvent {
                event: "message_chunk",
                data: json!({
                    "content_type": "reasoning_signal",
                    "content": "start",
                    "role": "assistant",
                }),
            }];
            if !text.is_empty() {
                events.push(ReplayEvent {
                    event: "message_chunk",
                    data: json!({
                        "content_type": "reasoning",
                        "content": text,
                        "role": "assistant",
                    }),
                });
            }
            events.push(ReplayEvent {
                event: "message_chunk",
                data: json!({
                    "content_type": "reasoning_signal",
                    "content": "complete",
                    "role": "assistant",
                }),
            });
            events
        }
        ItemKind::ToolCall {
            call_id,
            name,
            args,
        } => {
            if call_id.is_empty() || name.is_empty() {
                return Vec::new();
            }
            // 前端 `toolCalls()` 用 `asRecord(item.args)`：非对象参数落成 `{}`。
            let args = match args {
                Value::Object(_) => args.clone(),
                _ => Value::Object(Map::new()),
            };
            vec![ReplayEvent {
                event: "tool_calls",
                data: json!({
                    "tool_calls": [{ "id": call_id, "name": name, "args": args }],
                    "role": "assistant",
                }),
            }]
        }
        ItemKind::ToolResult {
            call_id,
            ok,
            preview,
            artifact,
        } => {
            if call_id.is_empty() {
                return Vec::new();
            }
            let mut data = json!({
                "tool_call_id": call_id,
                "content": preview,
                "content_type": "text",
                // 前端 `isToolResultFailure` 先看 `status`：`ok=false` 一律
                // 失败（取消 / 超时合成的结果也走这条）。
                "status": if *ok { "success" } else { "error" },
                "role": "tool",
            });
            // 只在新 item 有制品时写这个键：旧数据的回放形状逐字节不变。
            if let Some(artifact) = artifact {
                data["artifact"] = artifact.clone();
            }
            vec![ReplayEvent {
                event: "tool_call_result",
                data,
            }]
        }
        // 以下都不是子代理详情里的对话内容：
        // - `ApprovalRequest`：子代理不接 HITL，前端 replay 也没有对应分支；
        // - `Plan` / `CommandOutput` / `SubAgentResult`：属于父线程的制品 / 结案
        //   provider 不透明内容（thinking 签名）是模型上下文事实，不展示；
        //   通知，不是这个子线程自己的 transcript；
        // - `SystemMessage` / `Summary` / `Compaction` / `SeriesMarker`：内部账本。
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use roostbot_core::TurnId;
    use roostbot_protocol::item::{ImageRef, ItemId, ItemStatus};

    use super::*;

    fn item(seq: u64, kind: ItemKind) -> Item {
        Item {
            id: ItemId::now(),
            turn_id: TurnId::now(),
            status: ItemStatus::Completed,
            seq: Some(seq),
            kind,
        }
    }

    #[test]
    fn text_and_reasoning_map_to_frontend_events() {
        let items = vec![
            item(
                2,
                ItemKind::Reasoning {
                    text: "想想".into(),
                },
            ),
            item(
                1,
                ItemKind::UserMessage {
                    text: "查一下".into(),
                    images: Vec::new(),
                },
            ),
            item(3, ItemKind::AgentMessage { text: "好".into() }),
        ];
        let events = replay_events(&items);
        let names: Vec<&str> = events.iter().map(|event| event.event).collect();
        assert_eq!(
            names,
            [
                "user_message",
                "message_chunk",
                "message_chunk",
                "message_chunk",
                "message_chunk"
            ],
            "按 seq 升序，推理展开成 start / 正文 / complete"
        );
        assert_eq!(events[0].data["content"], "查一下");
        assert_eq!(events[0].data["role"], "user");
        assert_eq!(events[1].data["content_type"], "reasoning_signal");
        assert_eq!(events[1].data["content"], "start");
        assert_eq!(events[2].data["content_type"], "reasoning");
        assert_eq!(events[2].data["content"], "想想");
        assert_eq!(events[3].data["content_type"], "reasoning_signal");
        assert_eq!(events[3].data["content"], "complete");
        assert_eq!(events[4].data["content_type"], "text");
        assert_eq!(events[4].data["content"], "好");
    }

    /// 历史回放带图片**引用**（不是 base64）：前端据此重新显示原图。
    #[test]
    fn user_message_replay_carries_image_refs() {
        let image = ImageRef {
            id: "019a-image".into(),
            media_type: "image/png".into(),
            path: ".agents/uploads/019a-image.png".into(),
            url: "/api/v1/workspaces/ws/files/download?path=.agents/uploads/019a-image.png".into(),
            description: "GOOGL 1D 图表".into(),
            width: Some(1280),
            height: Some(720),
        };
        let events = replay_events(&[item(
            1,
            ItemKind::UserMessage {
                text: "看这张图".into(),
                images: vec![image],
            },
        )]);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event, "user_message");
        assert_eq!(events[0].data["content"], "看这张图");
        assert_eq!(events[0].data["images"][0]["media_type"], "image/png");
        assert_eq!(
            events[0].data["images"][0]["path"],
            ".agents/uploads/019a-image.png"
        );
        assert_eq!(events[0].data["images"][0]["description"], "GOOGL 1D 图表");
        assert!(
            events[0].data["images"][0].get("data").is_none(),
            "回放里不能出现 base64 / data URL"
        );

        // 没有图片时 JSON 形状与以前一致（不出现 `images: []`）。
        let plain = replay_events(&[item(
            2,
            ItemKind::UserMessage {
                text: "纯文本".into(),
                images: Vec::new(),
            },
        )]);
        assert!(plain[0].data.get("images").is_none(), "旧形状不变");
    }

    #[test]
    fn tool_call_and_result_keep_the_pairing_id() {
        let items = vec![
            item(
                1,
                ItemKind::ToolCall {
                    call_id: "c1".into(),
                    name: "search".into(),
                    args: json!({ "q": "x" }),
                },
            ),
            item(
                2,
                ItemKind::ToolResult {
                    call_id: "c1".into(),
                    ok: false,
                    preview: "boom".into(),
                    artifact: None,
                },
            ),
        ];
        let events = replay_events(&items);
        assert_eq!(events[0].event, "tool_calls");
        assert_eq!(events[0].data["tool_calls"][0]["id"], "c1");
        assert_eq!(events[0].data["tool_calls"][0]["args"]["q"], "x");
        assert_eq!(events[1].event, "tool_call_result");
        assert_eq!(events[1].data["tool_call_id"], "c1");
        assert_eq!(events[1].data["status"], "error");
        assert_eq!(events[1].data["content"], "boom");
    }

    /// 历史回放的 `tool_call_result` 与实时 item 同源：有 artifact 就带上，
    /// 旧 item（没有字段）的事件形状逐字节不变。
    #[test]
    fn tool_call_result_replays_the_artifact_when_present() {
        let artifact = json!({
            "type": "chart_annotation",
            "op": "add",
            "chart_id": "GOOGL:1day",
            "annotations": [{"annotation_id": "ann-1", "type": "price_line", "price": 205.0}],
        });
        let events = replay_events(&[item(
            1,
            ItemKind::ToolResult {
                call_id: "c1".into(),
                ok: true,
                preview: "已画 1 条".into(),
                artifact: Some(artifact.clone()),
            },
        )]);
        assert_eq!(events[0].event, "tool_call_result");
        assert_eq!(events[0].data["artifact"], artifact);
        assert_eq!(events[0].data["content"], "已画 1 条");

        let old = replay_events(&[item(
            1,
            ItemKind::ToolResult {
                call_id: "c1".into(),
                ok: true,
                preview: "3 条".into(),
                artifact: None,
            },
        )]);
        assert!(
            old[0].data.get("artifact").is_none(),
            "旧数据的回放不能凭空多出 artifact 键"
        );
    }

    #[test]
    fn empty_text_and_unmapped_kinds_emit_nothing() {
        let items = vec![
            item(
                1,
                ItemKind::AgentMessage {
                    text: String::new(),
                },
            ),
            item(2, ItemKind::SystemMessage { text: "sys".into() }),
            item(3, ItemKind::Summary { text: "sum".into() }),
        ];
        assert!(replay_events(&items).is_empty());
    }
}
