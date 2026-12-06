//! 映射层：内部 `AgentEvent` → 线上 `Notification`（thread / turn / item）。
//!
//! 为什么需要这一层、为什么它是有状态的：
//!
//! - 引擎按"发生了什么"发事件（`TextDelta` 一条一条），
//!   前端按"渲染单元"消费（一个 `agent_message` item 从 started 到 completed）；
//! - item 有稳定 id 与累积文本，所以映射器必须记住"当前打开的 item 是哪个"。
//!   这也正是 Codex 的 `item_builders.rs` 做的事。
//!
//! 一个 `WireMapper` 只服务一个回合（run）。跨回合共享会串味。

pub mod history;

use roostbot_agent::event::{
    AgentEvent, AgentEventRecord, AgentScope, AgentStatus, ProvenanceRecord,
};
use roostbot_core::TurnId;
use roostbot_protocol::item::{ActionKind, Item, ItemId, ItemKind, ItemStatus, TurnStatus};
use roostbot_protocol::notification::{Frame, Notification, ProvenanceRecord as WireProvenance};

/// 流式正文 item 的线上类型名（`item_delta.kind`）。
///
/// 与 `ItemKind::AgentMessage{…}.type_name()` 逐字同值（由
/// `item_delta_carries_the_streamed_item_kind` 测试绑住）。写成常量是因为
/// `type_name` 取 `&self`，不能出现在常量表达式里；改协议判别值必须同时改这里。
const STREAMED_TEXT_KIND: &str = "agent_message";

/// 正在流式输出的文本 item。
///
/// 映射器**知道**当前打开的是哪个 item（它是从 `ItemKind` 建出来的），所以
/// `item_delta.kind` 由这里给，客户端不必自己维护"item_id → 类型"的映射
/// ——乱序或重连后那份映射会错。
#[derive(Debug)]
struct OpenText {
    id: ItemId,
    text: String,
    /// 这个 item 的线上类型名（`item_delta.kind` 原样用它）。
    kind: &'static str,
}

/// 把内部事件流映射成帧流。
#[derive(Debug)]
pub struct WireMapper {
    scope: AgentScope,
    turn_id: TurnId,
    seq: u64,
    /// 正在流式输出的文本 item。
    open_text: Option<OpenText>,
    /// 计划 item 的 id：同一回合内反复更新同一个 item。
    plan_item: Option<ItemId>,
    /// 尚未作答的审批 item：id → 原件。
    ///
    /// `ApprovalResolved` 只带 decision/message，`item_updated` 要交完整快照
    /// （落库时整条 payload 会被替换），所以得在这里记住原件。
    /// `action`（工具名）与 `tool_call_id` 也在原件里：作答帧必须与请求帧给同一份，
    /// 否则前端会在作答时把卡片判成另一种、或丢掉与真实调用配对的 id。
    open_approvals: std::collections::BTreeMap<ItemId, OpenApproval>,
    /// 回合边界是否取到了 queued prompt（进 `turn_completed.next_turn_queued`）。
    ///
    /// 由 `InboxSpliced { disposition: Claimed }` 置位；`TurnCompleted` 读取。
    next_turn_queued: bool,
    /// 本回合是否发过可重试失败帧（issue #122）。
    ///
    /// 由 [`AgentEvent::Retry`] 置位；紧跟着的 `TurnCompleted` 据此带
    /// `recovery: "retry"`。一个 mapper 只服务一个 run，不需要清位。
    retryable_failure: bool,
}

/// 一条尚未作答的审批 item 的原件。
#[derive(Debug, Clone)]
struct OpenApproval {
    reason: String,
    action: String,
    kind: ActionKind,
    tool_call_id: Option<String>,
    payload: serde_json::Value,
}

impl WireMapper {
    #[must_use]
    pub fn new(scope: AgentScope, turn_id: TurnId) -> Self {
        Self {
            scope,
            turn_id,
            seq: 0,
            open_text: None,
            plan_item: None,
            open_approvals: std::collections::BTreeMap::new(),
            next_turn_queued: false,
            retryable_failure: false,
        }
    }

    #[must_use]
    pub const fn turn_id(&self) -> TurnId {
        self.turn_id
    }

    /// 处理一条内部事件，产出 0..n 条通知。
    pub fn push(&mut self, record: &AgentEventRecord) -> Vec<Frame> {
        let mut out = Vec::new();
        match &record.event {
            AgentEvent::RunStarted => {
                out.push(self.frame(Notification::TurnStarted {
                    turn_id: self.turn_id,
                }));
            }
            AgentEvent::TextDelta { text } => {
                if self.open_text.is_none() {
                    let id = ItemId::now();
                    self.open_text = Some(OpenText {
                        id,
                        text: String::new(),
                        kind: STREAMED_TEXT_KIND,
                    });
                    out.push(self.frame(Notification::ItemStarted {
                        item: self.item(
                            id,
                            ItemStatus::Started,
                            ItemKind::AgentMessage {
                                text: String::new(),
                            },
                        ),
                    }));
                }
                let (item_id, kind) = {
                    let open = self.open_text.as_mut().expect("上面刚保证有打开的 item");
                    open.text.push_str(text);
                    (open.id, open.kind)
                };
                out.push(self.frame(Notification::ItemDelta {
                    item_id,
                    delta: text.clone(),
                    // 类型名来自这条 item 本身，不是客户端的猜测。
                    kind: kind.to_owned(),
                }));
            }
            AgentEvent::Reasoning { text } => {
                // 推理是一次性快照：started + completed 两条，避免和正文抢同一个流。
                let id = ItemId::now();
                let kind = ItemKind::Reasoning { text: text.clone() };
                out.push(self.frame(Notification::ItemStarted {
                    item: self.item(id, ItemStatus::Started, kind.clone()),
                }));
                out.push(self.frame(Notification::ItemCompleted {
                    item: self.item(id, ItemStatus::Completed, kind),
                }));
            }
            AgentEvent::ProviderOpaque { blocks } => {
                // 内部事实：不投影成任何前端事件（`projectFrame` 的 default
                // 分支会忽略未知 item 类型），但必须落库——下一回合的历史投影
                // 靠它恢复 thinking 签名。`item_completed` 一条就够（一次性快照）。
                out.push(self.frame(Notification::ItemCompleted {
                    item: self.item(
                        ItemId::now(),
                        ItemStatus::Completed,
                        ItemKind::ProviderOpaque {
                            blocks: blocks.clone(),
                        },
                    ),
                }));
            }
            AgentEvent::ToolCallStarted {
                call_id,
                name,
                args,
            } => {
                out.extend(self.close_text());
                let id = ItemId::now();
                out.push(self.frame(Notification::ItemStarted {
                    item: self.item(
                        id,
                        ItemStatus::Started,
                        ItemKind::ToolCall {
                            call_id: call_id.clone(),
                            name: name.clone(),
                            args: args.clone(),
                        },
                    ),
                }));
            }
            AgentEvent::ToolCallFinished(outcome) => {
                let id = ItemId::now();
                out.push(self.frame(Notification::ItemCompleted {
                    item: self.item(
                        id,
                        ItemStatus::Completed,
                        ItemKind::ToolResult {
                            call_id: outcome.call_id.clone(),
                            ok: outcome.ok,
                            preview: outcome.preview.clone(),
                            artifact: outcome.artifact.clone(),
                        },
                    ),
                }));
            }
            // issue #325：来源是传输层事实，一条内部事件可展开成多条前端事件；
            // 不生成 item（不污染历史，也不进模型上下文）。
            AgentEvent::Provenance { records } => {
                for record in records {
                    out.push(self.frame(Notification::Provenance(self.provenance_record(record))));
                }
            }
            AgentEvent::PlanUpdated { steps } => {
                let steps: Vec<roostbot_protocol::PlanStep> = steps
                    .iter()
                    .map(|step| roostbot_protocol::PlanStep {
                        step: step.step.clone(),
                        status: match step.status {
                            roostbot_agent::plan::PlanStepStatus::Pending => {
                                roostbot_protocol::PlanStepStatus::Pending
                            }
                            roostbot_agent::plan::PlanStepStatus::InProgress => {
                                roostbot_protocol::PlanStepStatus::InProgress
                            }
                            roostbot_agent::plan::PlanStepStatus::Completed => {
                                roostbot_protocol::PlanStepStatus::Completed
                            }
                        },
                    })
                    .collect();
                // 计划是**同一个 item 反复更新**：有则更新，无则新建。
                let item_id = if let Some(id) = self.plan_item {
                    id
                } else {
                    let id = ItemId::now();
                    self.plan_item = Some(id);
                    out.push(self.frame(Notification::ItemStarted {
                        item: self.item(
                            id,
                            ItemStatus::Started,
                            ItemKind::Plan {
                                steps: steps.clone(),
                            },
                        ),
                    }));
                    id
                };
                out.push(self.frame(Notification::ItemUpdated {
                    item: self.item(item_id, ItemStatus::Started, ItemKind::Plan { steps }),
                }));
            }
            AgentEvent::Artifact {
                artifact_type,
                artifact_id,
                payload,
            } => {
                // 一条 artifact 是独立 item（同一次工具调用可能产出多条），
                // 形状与前端 `events.ts` 的 artifact 事件逐字段一致。
                out.push(self.frame(Notification::ItemCompleted {
                    item: self.item(
                        ItemId::now(),
                        ItemStatus::Completed,
                        ItemKind::Artifact {
                            artifact_type: artifact_type.clone(),
                            artifact_id: artifact_id.clone(),
                            payload: payload.clone(),
                        },
                    ),
                }));
            }
            AgentEvent::ApprovalRequested {
                approval_id,
                kind,
                action,
                tool_call_id,
                payload,
            } => {
                out.extend(self.close_text());
                // 不变量：approval_request item 的 id **就是** approval id。
                // DB 里 `approvals.item_id` 与作答接口的 `{approval_id}` 因此能对齐，
                // `ApprovalResolved` 也能直接命中同一个 item，不需要额外映射。
                let id = ItemId::from_uuid(approval_id.as_uuid());
                let reason = format!("需要确认 {action}");
                self.open_approvals.insert(
                    id,
                    OpenApproval {
                        reason: reason.clone(),
                        action: action.clone(),
                        kind: *kind,
                        tool_call_id: tool_call_id.clone(),
                        payload: payload.clone(),
                    },
                );
                out.push(self.frame(Notification::ItemStarted {
                    item: self.item(
                        id,
                        ItemStatus::Started,
                        ItemKind::ApprovalRequest {
                            kind: *kind,
                            reason,
                            action: action.clone(),
                            payload: payload.clone(),
                            decision: None,
                            message: None,
                            tool_call_id: tool_call_id.clone(),
                        },
                    ),
                }));
            }
            AgentEvent::ApprovalResolved {
                approval_id,
                decision,
                message,
            } => {
                let id = ItemId::from_uuid(approval_id.as_uuid());
                let original = self
                    .open_approvals
                    .remove(&id)
                    .unwrap_or_else(|| OpenApproval {
                        reason: String::new(),
                        action: String::new(),
                        kind: ActionKind::ToolApproval,
                        tool_call_id: None,
                        payload: serde_json::Value::Null,
                    });
                // 同一个 item id 的 `item_updated`，不新建 item（契约 §7）。
                out.push(self.frame(Notification::ItemUpdated {
                    item: self.item(
                        id,
                        ItemStatus::Completed,
                        ItemKind::ApprovalRequest {
                            kind: original.kind,
                            reason: original.reason,
                            action: original.action,
                            payload: original.payload,
                            decision: Some(decision.clone()),
                            message: message.clone(),
                            tool_call_id: original.tool_call_id,
                        },
                    ),
                }));
            }
            AgentEvent::Interrupted { reason, payload } => {
                // 审批中断（payload 里带 `action_requests`）**不**再落一条 item：
                // 前面每个 `ApprovalRequested` 已经是 id = approval_id 的
                // `approval_request` item（前端按它投影成 interrupt 卡片，
                // `interrupt_id` 就是作答用的 approval id）。再落一条
                // `action: ""` 的重复卡片没人能答，只会遮住真正的卡片。
                if payload.get("action_requests").is_some() {
                    out.extend(self.close_text());
                    return out;
                }
                out.extend(self.close_text());
                let id = ItemId::now();
                out.push(
                    self.frame(Notification::ItemStarted {
                        item: self.item(
                            id,
                            ItemStatus::Started,
                            ItemKind::ApprovalRequest {
                                kind: payload
                                    .get("kind")
                                    .and_then(serde_json::Value::as_str)
                                    .and_then(ActionKind::parse)
                                    .unwrap_or(ActionKind::ToolApproval),
                                reason: reason.clone(),
                                // 打断不是工具审批：没有工具名，显式空串。
                                action: String::new(),
                                payload: payload.clone(),
                                decision: None,
                                message: None,
                                tool_call_id: None,
                            },
                        ),
                    }),
                );
            }
            AgentEvent::RequestSeriesStarted {
                series_id,
                reason,
                step,
            } => {
                // 前缀缓存归因：新序列起点落一条内部 item（不进模型上下文，
                // 见 `roostbot_history::project`）。它在模型调用之前发出，回放顺序正确。
                out.push(self.frame(Notification::ItemCompleted {
                    item: self.item(
                        ItemId::now(),
                        ItemStatus::Completed,
                        ItemKind::SeriesMarker {
                            series_id: *series_id,
                            reason: reason.clone(),
                            step: *step,
                        },
                    ),
                }));
            }
            AgentEvent::InboxSpliced {
                item_id,
                kind,
                disposition,
                text,
            } => {
                // steering 已追加进本步上下文：**先落 UserMessage item**（历史真相），
                // 再发回执。item id 用收件箱行 id，202 的 `inbox_id` 因此能对上。
                if *disposition == roostbot_agent::inbox::InboxDisposition::Steered {
                    let kind = ItemKind::UserMessage {
                        text: text.clone(),
                        images: Vec::new(),
                    };
                    out.push(self.frame(Notification::ItemCompleted {
                        item: self.item(*item_id, ItemStatus::Completed, kind),
                    }));
                }
                if *disposition == roostbot_agent::inbox::InboxDisposition::Claimed {
                    self.next_turn_queued = true;
                }
                out.push(self.frame(Notification::InboxSpliced {
                    inbox_id: *item_id,
                    kind: kind.as_str().to_owned(),
                    disposition: disposition.as_str().to_owned(),
                    // steer 的正文就是乐观行要显示的那一句话；回合边界的
                    // queued 取走时引擎给的是空串（正文由新回合自己落 item）。
                    text: text.clone(),
                }));
            }
            AgentEvent::ContextCompacted {
                strategy,
                tokens_before,
                tokens_after,
                dropped_turns,
                summary,
            } => {
                // 先落摘要（如果这次是摘要压缩），再落账本并让账本指向它：
                // 前端按顺序渲染时，"压成了什么"在"压缩了"之前出现。
                let summary_item_id = summary.as_ref().map(|text| {
                    let id = ItemId::now();
                    let kind = ItemKind::Summary { text: text.clone() };
                    out.push(self.frame(Notification::ItemCompleted {
                        item: self.item(id, ItemStatus::Completed, kind),
                    }));
                    id
                });
                out.push(self.frame(Notification::ItemCompleted {
                    item: self.item(
                        ItemId::now(),
                        ItemStatus::Completed,
                        ItemKind::Compaction {
                            strategy: strategy.as_str().to_owned(),
                            tokens_before: *tokens_before,
                            tokens_after: *tokens_after,
                            dropped_turns: *dropped_turns,
                            summary_item_id,
                        },
                    ),
                }));
            }
            AgentEvent::Retry {
                error_type,
                message,
                auto_retry,
                retry_count,
                max_retries,
            } => {
                // issue #122：独立的线上类型 `retry`（与 `turn_completed` 分开）。
                // 旧客户端忽略未知类型；新客户端据此决定自动重试。
                self.retryable_failure = true;
                out.push(self.frame(Notification::Retry {
                    error_type: error_type.clone(),
                    message: message.clone(),
                    auto_retry: *auto_retry,
                    retry_count: *retry_count,
                    max_retries: *max_retries,
                    recovery: "retry".to_owned(),
                }));
            }
            // issue #187：降级是**回合内**的事——只发一条瞬时帧，不落 item，
            // 也不影响 `turn_completed` 的终态 / `recovery`（那两条只由整条链的
            // 最终结果决定，语义与降级引入前逐字一致）。
            AgentEvent::ModelFallback {
                from_model,
                to_model,
                from_is_primary,
                error,
                attempts_on_from,
                to_provider,
            } => {
                out.push(self.frame(Notification::ModelFallback {
                    from_model: from_model.clone(),
                    to_model: to_model.clone(),
                    from_is_primary: *from_is_primary,
                    error: Some(error.clone()),
                    attempts_on_from: *attempts_on_from,
                    to_provider: to_provider.clone(),
                }));
            }
            AgentEvent::RunFinished {
                status,
                error,
                usage,
            } => {
                out.extend(self.close_text());
                if let (AgentStatus::Failed, Some(message)) = (status, error) {
                    let id = ItemId::now();
                    out.push(self.frame(Notification::ItemCompleted {
                        item: self.item(
                            id,
                            ItemStatus::Failed,
                            ItemKind::Error {
                                message: message.clone(),
                            },
                        ),
                    }));
                }
                out.push(self.frame(Notification::TurnCompleted {
                    turn_id: self.turn_id,
                    status: match status {
                        AgentStatus::Completed => TurnStatus::Completed,
                        AgentStatus::Failed => TurnStatus::Failed,
                        AgentStatus::Cancelled => TurnStatus::Cancelled,
                        AgentStatus::Interrupted => TurnStatus::Interrupted,
                    },
                    error: error.clone(),
                    // 缓存读/写跟着回合结束帧走：前端/计费不必再拉一次 run。
                    usage: Some(usage.clone()),
                    // 派生字段：与 `Usage::cache_hit_ratio` 同源。
                    cache_hit_ratio: usage.cache_hit_ratio(),
                    // 回合边界取到了排队消息：本帧之后会自动开新回合。
                    next_turn_queued: self.next_turn_queued,
                    // 前端 `run_end` 读的两个数：从同一个 `usage` 派生，
                    // 不另记一套计数（两套数字迟早对不上）。
                    token_totals: Some(roostbot_protocol::TokenTotals::from_usage(usage)),
                    // issue #122：发过 `retry` 帧的失败带恢复动作，客户端据此
                    // 把「手动 Retry」接到 `POST /threads/{id}/retry`。
                    recovery: self.retryable_failure.then(|| "retry".to_owned()),
                }));
            }
        }
        out
    }

    fn close_text(&mut self) -> Vec<Frame> {
        let Some(open) = self.open_text.take() else {
            return Vec::new();
        };
        vec![self.frame(Notification::ItemCompleted {
            item: self.item(
                open.id,
                ItemStatus::Completed,
                ItemKind::AgentMessage { text: open.text },
            ),
        })]
    }

    fn item(&self, id: ItemId, status: ItemStatus, kind: ItemKind) -> Item {
        Item {
            seq: None,
            id,
            turn_id: self.turn_id,
            status,
            kind,
        }
    }

    /// 内部来源记录 → 线上形状。
    ///
    /// `agent` 由 mapper 的 scope 补：根回合是 `main`；子代理的 `task:{id}` 由
    /// 子线程自己的 sink 决定，这里不猜（`None` 时前端按缺省处理）。
    fn provenance_record(&self, record: &ProvenanceRecord) -> WireProvenance {
        WireProvenance {
            record_id: record.record_id.clone(),
            agent: self
                .scope
                .parent_thread_id
                .is_none()
                .then(|| "main".to_owned()),
            timestamp: record.timestamp.clone(),
            source_type: record.source_type.clone(),
            identifier: record.identifier.clone(),
            title: record.title.clone(),
            url: record.url.clone(),
            detail: record.detail.clone(),
            provider: record.provider.clone(),
            tool_call_id: record.tool_call_id.clone(),
            args_fingerprint: record.args_fingerprint.clone(),
            args: record.args.clone(),
            result_sha256: record.result_sha256.clone(),
            result_size: record.result_size,
            result_snippet: record.result_snippet.clone(),
            sha256: record.sha256.clone(),
            retrieved_at: record.retrieved_at.clone(),
        }
    }

    fn frame(&mut self, notification: Notification) -> Frame {
        self.seq += 1;
        Frame::new(
            self.scope.run_id,
            self.scope.thread_id,
            self.seq,
            notification,
        )
    }
}

#[cfg(test)]
mod tests {
    use roostbot_agent::event::ToolOutcome;
    use roostbot_core::{RunId, ThreadId};
    use roostbot_protocol::notification::Notification;

    use super::*;

    pub(super) fn mapper() -> WireMapper {
        WireMapper::new(
            AgentScope::root(ThreadId::now(), RunId::now()),
            TurnId::now(),
        )
    }

    fn names(frames: &[Frame]) -> Vec<&'static str> {
        frames.iter().map(|f| f.notification.type_name()).collect()
    }

    /// T8/B：series 边界落成内部 `series_marker` item（不进模型上下文）。
    #[test]
    fn request_series_start_becomes_a_series_marker_item() {
        let mut m = mapper();
        let frames = m.push(&AgentEventRecord::new(
            1,
            AgentEvent::RequestSeriesStarted {
                series_id: 2,
                reason: "tools_changed".to_owned(),
                step: 3,
            },
        ));
        assert_eq!(names(&frames), ["item_completed"]);
        let Notification::ItemCompleted { item } = &frames[0].notification else {
            panic!("期望 item_completed");
        };
        assert!(matches!(
            item.kind,
            ItemKind::SeriesMarker {
                series_id: 2,
                ref reason,
                step: 3,
            } if reason == "tools_changed"
        ));
    }

    /// provider 不透明内容落成内部 item：前端忽略未知类型，但历史投影靠它
    /// 恢复 thinking 签名（ADR 0041）。
    #[test]
    fn provider_opaque_event_becomes_an_internal_item() {
        let blocks = vec![roostbot_core::ProviderOpaqueBlock::Thinking {
            index: 0,
            thinking: "先看盘口".into(),
            signature: Some("sig-1".into()),
        }];
        let mut m = mapper();
        let frames = m.push(&AgentEventRecord::new(
            1,
            AgentEvent::ProviderOpaque {
                blocks: blocks.clone(),
            },
        ));
        assert_eq!(names(&frames), ["item_completed"]);
        let Notification::ItemCompleted { item } = &frames[0].notification else {
            panic!("期望 item_completed");
        };
        assert!(matches!(
            &item.kind,
            ItemKind::ProviderOpaque { blocks: got } if *got == blocks
        ));
        assert_eq!(item.kind.type_name(), "provider_opaque");
        assert_eq!(
            serde_json::to_value(&item.kind).unwrap()["type"],
            "provider_opaque"
        );
    }

    /// 图表标注等制品：工具捎带的 `Artifact` 事件落成 `artifact` item，
    /// 前端 `projectFrame` 据此投影成 `event: artifact`（字段名保持不变）。
    #[test]
    fn artifact_event_becomes_an_artifact_item() {
        let mut m = mapper();
        let payload = serde_json::json!({
            "op": "add",
            "workspace_id": "ws-1",
            "chart_id": "GOOGL:1day",
            "symbol": "GOOGL",
            "timeframe": "1day",
            "annotation_id": "ann-1",
            "annotation": {"annotation_id": "ann-1", "symbol": "GOOGL", "type": "price_line", "price": 205.0},
        });
        let frames = m.push(&AgentEventRecord::new(
            1,
            AgentEvent::Artifact {
                artifact_type: "chart_annotation".to_owned(),
                artifact_id: "ann-1".to_owned(),
                payload: payload.clone(),
            },
        ));
        assert_eq!(names(&frames), ["item_completed"]);
        let Notification::ItemCompleted { item } = &frames[0].notification else {
            panic!("期望 item_completed");
        };
        let ItemKind::Artifact {
            artifact_type,
            artifact_id,
            payload: got,
        } = &item.kind
        else {
            panic!("期望 ItemKind::Artifact，得到 {:?}", item.kind);
        };
        assert_eq!(artifact_type, "chart_annotation");
        assert_eq!(artifact_id, "ann-1");
        assert_eq!(got, &payload);
        assert_eq!(item.kind.type_name(), "artifact");
        assert_eq!(
            serde_json::to_value(&item.kind).unwrap()["type"],
            "artifact"
        );
    }

    /// 工具制品的**同一条数据**落到 `tool_result` item 的 `artifact` 字段；
    /// 前端 `projectFrame` 的 `tool_call_result.artifact` 就是从这条 item 读的。
    #[test]
    fn tool_call_finished_carries_artifact_on_the_result_item() {
        let artifact = serde_json::json!({
            "type": "quote",
            "symbol": "AAPL",
            "price": 205.5,
        });
        let mut m = mapper();
        let frames = m.push(&AgentEventRecord::new(
            1,
            AgentEvent::ToolCallFinished(ToolOutcome {
                call_id: "c1".into(),
                ok: true,
                preview: "AAPL 205.5".into(),
                artifact: Some(artifact.clone()),
            }),
        ));
        assert_eq!(names(&frames), ["item_completed"]);
        let Notification::ItemCompleted { item } = &frames[0].notification else {
            panic!("期望 item_completed");
        };
        let ItemKind::ToolResult { artifact: got, .. } = &item.kind else {
            panic!("期望 ToolResult，得到 {:?}", item.kind);
        };
        assert_eq!(got.as_ref(), Some(&artifact));

        // 线上 JSON 与 item 同源（不存在第二份 artifact 编码）。
        let json = serde_json::to_value(&item.kind).unwrap();
        assert_eq!(json["type"], "tool_result");
        assert_eq!(json["artifact"], artifact);
    }

    /// 没有制品的普通工具不写这个键：旧形状保持不变。
    #[test]
    fn tool_call_finished_without_artifact_keeps_the_old_shape() {
        let mut m = mapper();
        let frames = m.push(&AgentEventRecord::new(
            1,
            AgentEvent::ToolCallFinished(ToolOutcome {
                call_id: "c1".into(),
                ok: true,
                preview: "ok".into(),
                artifact: None,
            }),
        ));
        let Notification::ItemCompleted { item } = &frames[0].notification else {
            panic!("期望 item_completed");
        };
        let json = serde_json::to_value(&item.kind).unwrap();
        assert!(json.get("artifact").is_none(), "None 不应写 artifact 键");
    }

    /// issue #122 / ADR 0023：`Retry` 事件落成独立 `retry` 帧；紧跟着的
    /// `turn_completed` 带 `recovery: "retry"`。不可重试的失败两者都没有。
    #[test]
    fn retry_event_becomes_a_retry_frame_and_marks_the_failure() {
        let mut m = mapper();
        let frames = m.push(&AgentEventRecord::new(
            1,
            AgentEvent::Retry {
                error_type: "upstream_error".to_owned(),
                message: "模型调用失败: 连接超时".to_owned(),
                auto_retry: true,
                retry_count: 1,
                max_retries: 3,
            },
        ));
        assert_eq!(names(&frames), ["retry"]);
        let Notification::Retry {
            auto_retry,
            retry_count,
            max_retries,
            recovery,
            ..
        } = &frames[0].notification
        else {
            panic!("期望 retry 帧");
        };
        assert!(*auto_retry);
        assert_eq!(*retry_count, 1);
        assert_eq!(*max_retries, 3);
        assert_eq!(recovery, "retry");

        let frames = m.push(&AgentEventRecord::new(
            2,
            AgentEvent::RunFinished {
                status: AgentStatus::Failed,
                error: Some("模型调用失败: 连接超时".to_owned()),
                usage: roostbot_agent::model::Usage::default(),
            },
        ));
        let completed = frames
            .iter()
            .find_map(|frame| match &frame.notification {
                Notification::TurnCompleted {
                    status, recovery, ..
                } => Some((*status, recovery.clone())),
                _ => None,
            })
            .expect("应有 turn_completed");
        assert_eq!(completed.0, roostbot_protocol::TurnStatus::Failed);
        assert_eq!(completed.1.as_deref(), Some("retry"));
    }

    /// 没有 `Retry` 事件的失败：`turn_completed` 不写 `recovery` 字段。
    #[test]
    fn non_retryable_failure_has_no_recovery() {
        let mut m = mapper();
        let frames = m.push(&AgentEventRecord::new(
            1,
            AgentEvent::RunFinished {
                status: AgentStatus::Failed,
                error: Some("模型拒绝".to_owned()),
                usage: roostbot_agent::model::Usage::default(),
            },
        ));
        let recovery = frames.iter().find_map(|frame| match &frame.notification {
            Notification::TurnCompleted { recovery, .. } => Some(recovery.clone()),
            _ => None,
        });
        assert_eq!(recovery, Some(None));
        // 线上 JSON 不写这个键（不是写 null）。失败还会先落一条 error item，
        // 所以按类型找 `turn_completed`，不能假设它是第一帧。
        let completed = frames
            .iter()
            .find(|frame| matches!(frame.notification, Notification::TurnCompleted { .. }))
            .expect("应有 turn_completed");
        let json = serde_json::to_value(&completed.notification).unwrap();
        assert!(json.get("recovery").is_none());
    }

    #[test]
    fn text_turn_becomes_one_streaming_item() {
        let mut m = mapper();
        let mut frames = m.push(&AgentEventRecord::new(1, AgentEvent::RunStarted));
        frames.extend(m.push(&AgentEventRecord::new(
            2,
            AgentEvent::TextDelta { text: "你".into() },
        )));
        frames.extend(m.push(&AgentEventRecord::new(
            3,
            AgentEvent::TextDelta { text: "好".into() },
        )));
        frames.extend(m.push(&AgentEventRecord::new(
            4,
            AgentEvent::RunFinished {
                status: AgentStatus::Completed,
                error: None,
                usage: roostbot_agent::model::Usage::default(),
            },
        )));

        assert_eq!(
            names(&frames),
            [
                "turn_started",
                "item_started",
                "item_delta",
                "item_delta",
                "item_completed",
                "turn_completed"
            ]
        );
        // 两个 delta 属于同一个 item
        let ids: Vec<_> = frames
            .iter()
            .filter_map(|f| match &f.notification {
                Notification::ItemDelta { item_id, .. } => Some(*item_id),
                _ => None,
            })
            .collect();
        assert_eq!(ids[0], ids[1]);
        // 结束时的 item 带完整文本
        let done = frames
            .iter()
            .find_map(|f| match &f.notification {
                Notification::ItemCompleted { item } => Some(item.clone()),
                _ => None,
            })
            .expect("有 completed");
        assert!(matches!(done.kind, ItemKind::AgentMessage { ref text } if text == "你好"));
        // seq 单调
        let seqs: Vec<u64> = frames.iter().map(|f| f.seq).collect();
        assert_eq!(seqs, [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn tool_call_closes_open_text_first() {
        let mut m = mapper();
        let mut frames = m.push(&AgentEventRecord::new(1, AgentEvent::RunStarted));
        frames.extend(m.push(&AgentEventRecord::new(
            2,
            AgentEvent::TextDelta {
                text: "查一下".into(),
            },
        )));
        frames.extend(m.push(&AgentEventRecord::new(
            3,
            AgentEvent::ToolCallStarted {
                call_id: "c1".into(),
                name: "search".into(),
                args: serde_json::json!({"q": "x"}),
            },
        )));
        frames.extend(m.push(&AgentEventRecord::new(
            4,
            AgentEvent::ToolCallFinished(ToolOutcome {
                call_id: "c1".into(),
                ok: true,
                preview: "3 条".into(),
                artifact: None,
            }),
        )));

        assert_eq!(
            names(&frames),
            [
                "turn_started",
                "item_started", // agent_message
                "item_delta",
                "item_completed", // 正文先收尾
                "item_started",   // tool_call
                "item_completed"  // tool_result
            ]
        );
    }

    #[test]
    fn interrupt_leaves_an_approval_item_open() {
        let mut m = mapper();
        let mut frames = m.push(&AgentEventRecord::new(1, AgentEvent::RunStarted));
        frames.extend(m.push(&AgentEventRecord::new(
            2,
            AgentEvent::Interrupted {
                reason: "需要确认下单".into(),
                payload: serde_json::json!({"order": 1}),
            },
        )));
        assert_eq!(names(&frames), ["turn_started", "item_started"]);
        assert!(matches!(
            frames[1].notification,
            Notification::ItemStarted { ref item } if matches!(item.kind, ItemKind::ApprovalRequest { .. })
        ));
    }

    /// 工具审批中断**不再**落一条 `action: ""` 的重复卡片：卡片已经由
    /// `ApprovalRequested`（id = approval id）发过了，多出来的那条没人能作答。
    #[test]
    fn tool_approval_interrupt_does_not_duplicate_the_card() {
        let mut m = mapper();
        let approval_id = roostbot_agent::approval::ApprovalId::now();
        let mut frames = m.push(&AgentEventRecord::new(1, AgentEvent::RunStarted));
        frames.extend(m.push(&AgentEventRecord::new(
            2,
            AgentEvent::ApprovalRequested {
                approval_id,
                kind: ActionKind::ToolApproval,
                action: "write_file".into(),
                tool_call_id: Some("call_00_real".into()),
                payload: serde_json::json!({"path": "a.txt"}),
            },
        )));
        frames.extend(m.push(&AgentEventRecord::new(
            3,
            AgentEvent::Interrupted {
                reason: "tool_approval".into(),
                payload: serde_json::json!({
                    "kind": "tool_approval",
                    "approval_id": approval_id.to_string(),
                    "action_requests": [],
                }),
            },
        )));
        assert_eq!(
            names(&frames),
            ["turn_started", "item_started"],
            "中断本身不再产生 item（也没有帧）"
        );
        let Notification::ItemStarted { item } = &frames[1].notification else {
            panic!("第二帧应是 item_started");
        };
        assert_eq!(item.id.as_uuid(), approval_id.as_uuid());
        assert!(matches!(
            &item.kind,
            ItemKind::ApprovalRequest { action, decision: None, .. } if action == "write_file"
        ));
    }

    #[test]
    fn approval_resolution_updates_the_same_item() {
        let mut m = mapper();
        let approval_id = roostbot_agent::approval::ApprovalId::now();
        let mut frames = m.push(&AgentEventRecord::new(1, AgentEvent::RunStarted));
        frames.extend(m.push(&AgentEventRecord::new(
            2,
            AgentEvent::ApprovalRequested {
                approval_id,
                kind: ActionKind::ToolApproval,
                action: "write_file".into(),
                tool_call_id: Some("call_00_real".into()),
                payload: serde_json::json!({"path": "a.txt"}),
            },
        )));
        frames.extend(m.push(&AgentEventRecord::new(
            3,
            AgentEvent::ApprovalResolved {
                approval_id,
                decision: "approve".into(),
                message: None,
            },
        )));

        assert_eq!(
            names(&frames),
            ["turn_started", "item_started", "item_updated"],
            "作答只更新同一个 item，不新建"
        );

        let started = frames.iter().find_map(|frame| match &frame.notification {
            Notification::ItemStarted { item } => Some(item.clone()),
            _ => None,
        });
        let updated = frames.iter().find_map(|frame| match &frame.notification {
            Notification::ItemUpdated { item } => Some(item.clone()),
            _ => None,
        });
        let started = started.expect("有 item_started");
        let updated = updated.expect("有 item_updated");
        assert_eq!(started.id, updated.id, "必须是同一个 item id");
        assert_eq!(
            started.id.as_uuid(),
            approval_id.as_uuid(),
            "item id 就是 approval id"
        );
        assert_eq!(updated.status, ItemStatus::Completed);
        assert!(matches!(
            updated.kind,
            ItemKind::ApprovalRequest {
                decision: Some(ref decision),
                ref reason,
                tool_call_id: Some(ref tool_call_id),
                ..
            } if decision == "approve"
                && reason == "需要确认 write_file"
                && tool_call_id == "call_00_real"
        ));
    }

    /// P1：审批 item 带走 `kind` / `tool_call_id` / 拒绝理由 `message`。
    ///
    /// 这三条是前端卡片与续跑配对的依据：`kind` 选卡片分支，`tool_call_id`
    /// 是模型那次调用的真实 id，`message` 是用户拒绝时填的理由。
    #[test]
    fn approval_item_carries_kind_tool_call_id_and_deny_message() {
        let mut m = mapper();
        let approval_id = roostbot_agent::approval::ApprovalId::now();
        let mut frames = m.push(&AgentEventRecord::new(
            1,
            AgentEvent::ApprovalRequested {
                approval_id,
                kind: ActionKind::WorkspaceCreate,
                action: "manage_workspaces".to_owned(),
                tool_call_id: Some("call_00_ws".to_owned()),
                payload: serde_json::json!({"name": "research"}),
            },
        ));
        frames.extend(m.push(&AgentEventRecord::new(
            2,
            AgentEvent::ApprovalResolved {
                approval_id,
                decision: "deny".to_owned(),
                message: Some("先别建".to_owned()),
            },
        )));

        let started = frames
            .iter()
            .find_map(|frame| match &frame.notification {
                Notification::ItemStarted { item } => Some(item),
                _ => None,
            })
            .expect("有 item_started");
        let updated = frames
            .iter()
            .find_map(|frame| match &frame.notification {
                Notification::ItemUpdated { item } => Some(item),
                _ => None,
            })
            .expect("有 item_updated");

        let ItemKind::ApprovalRequest {
            kind,
            action,
            tool_call_id,
            decision,
            message,
            ..
        } = &updated.kind
        else {
            panic!("期望 approval_request，得到 {:?}", updated.kind);
        };
        assert_eq!(*kind, ActionKind::WorkspaceCreate);
        assert_eq!(action, "manage_workspaces");
        assert_eq!(tool_call_id.as_deref(), Some("call_00_ws"));
        assert_eq!(decision.as_deref(), Some("deny"));
        assert_eq!(message.as_deref(), Some("先别建"));

        // 请求帧与作答帧必须给同一个 kind / tool_call_id（前端按 id upsert）。
        assert!(matches!(
            &started.kind,
            ItemKind::ApprovalRequest {
                kind: ActionKind::WorkspaceCreate,
                tool_call_id: Some(id),
                message: None,
                ..
            } if id == "call_00_ws"
        ));
        let json = serde_json::to_value(updated).unwrap();
        assert_eq!(json["kind"], "workspace_create");
        assert_eq!(json["tool_call_id"], "call_00_ws");
        assert_eq!(json["message"], "先别建");
    }

    #[test]
    fn failure_emits_error_item_then_turn_completed() {
        let mut m = mapper();
        let mut frames = m.push(&AgentEventRecord::new(1, AgentEvent::RunStarted));
        frames.extend(m.push(&AgentEventRecord::new(
            2,
            AgentEvent::RunFinished {
                status: AgentStatus::Failed,
                error: Some("boom".into()),
                usage: roostbot_agent::model::Usage::default(),
            },
        )));
        assert_eq!(
            names(&frames),
            ["turn_started", "item_completed", "turn_completed"]
        );
    }

    // ------------------------------------------------------ 收件箱（T9）

    /// 验收 7 的映射半边：steer 收件箱行落成 UserMessage item（item id = inbox id），
    /// 同时发一条 `inbox_spliced` 回执。
    #[test]
    fn steering_splice_maps_to_a_user_message_item_and_an_ack() {
        let scope = AgentScope::root(ThreadId::now(), RunId::now());
        let turn_id = TurnId::now();
        let mut mapper = WireMapper::new(scope, turn_id);
        let inbox_id = ItemId::now();

        let frames = mapper.push(&AgentEventRecord::new(
            3,
            AgentEvent::InboxSpliced {
                item_id: inbox_id,
                kind: roostbot_agent::inbox::InboxKind::Steer,
                disposition: roostbot_agent::inbox::InboxDisposition::Steered,
                text: "再去看看资产负债表".to_owned(),
            },
        ));
        assert_eq!(frames.len(), 2, "先落 item，再发回执");
        let Notification::ItemCompleted { item } = &frames[0].notification else {
            panic!(
                "第一条必须是 item_completed，得到 {:?}",
                frames[0].notification
            );
        };
        assert_eq!(item.id, inbox_id, "item id 必须等于收件箱 id");
        assert_eq!(item.turn_id, turn_id);
        assert_eq!(item.status, ItemStatus::Completed);
        assert!(matches!(
            &item.kind,
            ItemKind::UserMessage { text, .. } if text == "再去看看资产负债表"
        ));
        // 落库由 `roostbot-api` 的 HubSink 完成（它对 ItemCompleted 一律入队）；
        // 这里只断言映射层产出的 item 形状正确。

        let Notification::InboxSpliced {
            inbox_id: ack_id,
            kind,
            disposition,
            text,
        } = &frames[1].notification
        else {
            panic!(
                "第二条必须是 inbox_spliced，得到 {:?}",
                frames[1].notification
            );
        };
        assert_eq!(ack_id, &inbox_id);
        assert_eq!(kind, "steer");
        assert_eq!(disposition, "steered");
        assert_eq!(text, "再去看看资产负债表", "P1.5 #3：回执带 steer 正文");

        // 没有队列 → turn_completed 的 next_turn_queued 为假。
        let frames = mapper.push(&AgentEventRecord::new(
            4,
            AgentEvent::RunFinished {
                status: AgentStatus::Completed,
                error: None,
                usage: roostbot_core::Usage::default(),
            },
        ));
        let Notification::TurnCompleted {
            next_turn_queued, ..
        } = &frames[0].notification
        else {
            panic!("必须是 turn_completed");
        };
        assert!(!next_turn_queued);
    }

    /// 验收 2 的映射半边：边界 claim 后，`turn_completed.next_turn_queued = true`。
    #[test]
    fn boundary_claim_sets_next_turn_queued_on_turn_completed() {
        let scope = AgentScope::root(ThreadId::now(), RunId::now());
        let mut mapper = WireMapper::new(scope, TurnId::now());
        mapper.push(&AgentEventRecord::new(
            1,
            AgentEvent::InboxSpliced {
                item_id: ItemId::now(),
                kind: roostbot_agent::inbox::InboxKind::Queue,
                disposition: roostbot_agent::inbox::InboxDisposition::Claimed,
                text: String::new(),
            },
        ));
        let frames = mapper.push(&AgentEventRecord::new(
            2,
            AgentEvent::RunFinished {
                status: AgentStatus::Completed,
                error: None,
                usage: roostbot_core::Usage::default(),
            },
        ));
        let Notification::TurnCompleted {
            next_turn_queued, ..
        } = &frames[0].notification
        else {
            panic!("必须是 turn_completed");
        };
        assert!(next_turn_queued, "边界 claim 后必须告诉前端要开新回合");
    }
}

#[cfg(test)]
mod compaction_tests {
    use roostbot_agent::compression::CompactionStrategy;
    use roostbot_agent::event::{
        AgentEvent, AgentEventRecord, AgentScope, AgentStatus, ProvenanceRecord,
    };
    use roostbot_agent::model::Usage;
    use roostbot_core::{RunId, ThreadId, TurnId};
    use roostbot_protocol::item::{ActionKind, ItemId, ItemKind};
    use roostbot_protocol::notification::{Frame, Notification};

    use crate::WireMapper;
    use crate::tests::mapper;

    #[test]
    fn compaction_with_summary_emits_summary_then_ledger() {
        let mut m = mapper();
        let frames = m.push(&AgentEventRecord::new(
            1,
            AgentEvent::ContextCompacted {
                strategy: CompactionStrategy::Summary,
                tokens_before: 90_000,
                tokens_after: 12_000,
                dropped_turns: 7,
                summary: Some("用户在做上下文压缩，改了 compaction crate。".into()),
            },
        ));
        assert_eq!(
            frames
                .iter()
                .map(|f| f.notification.type_name())
                .collect::<Vec<_>>(),
            ["item_completed", "item_completed"]
        );

        let summary_id = match &frames[0].notification {
            Notification::ItemCompleted { item } => {
                assert!(matches!(item.kind, ItemKind::Summary { .. }));
                item.id
            }
            other => panic!("期望摘要 item，得到 {other:?}"),
        };
        match &frames[1].notification {
            Notification::ItemCompleted { item } => match &item.kind {
                ItemKind::Compaction {
                    strategy,
                    tokens_before,
                    tokens_after,
                    dropped_turns,
                    summary_item_id,
                } => {
                    assert_eq!(strategy, "summary");
                    assert_eq!(*tokens_before, 90_000);
                    assert_eq!(*tokens_after, 12_000);
                    assert_eq!(*dropped_turns, 7);
                    assert_eq!(*summary_item_id, Some(summary_id), "账本必须指向摘要 item");
                }
                other => panic!("期望 compaction，得到 {other:?}"),
            },
            other => panic!("期望 compaction item，得到 {other:?}"),
        }
    }

    #[test]
    fn budget_compaction_has_no_summary_item() {
        let mut m = mapper();
        let frames = m.push(&AgentEventRecord::new(
            1,
            AgentEvent::ContextCompacted {
                strategy: CompactionStrategy::Budget,
                tokens_before: 50_000,
                tokens_after: 3_000,
                dropped_turns: 3,
                summary: None,
            },
        ));
        assert_eq!(frames.len(), 1);
        match &frames[0].notification {
            Notification::ItemCompleted { item } => match &item.kind {
                ItemKind::Compaction {
                    strategy,
                    summary_item_id,
                    ..
                } => {
                    assert_eq!(strategy, "budget");
                    assert_eq!(*summary_item_id, None);
                }
                other => panic!("期望 compaction，得到 {other:?}"),
            },
            other => panic!("期望 compaction item，得到 {other:?}"),
        }
    }

    #[test]
    fn turn_completed_reports_cache_usage() {
        let mut m = mapper();
        let frames = m.push(&AgentEventRecord::new(
            1,
            AgentEvent::RunFinished {
                status: AgentStatus::Completed,
                error: None,
                usage: Usage {
                    input_tokens: 1_000,
                    output_tokens: 200,
                    cache_read_tokens: 768,
                    cache_write_tokens: 64,
                    estimated: false,
                    ..Usage::default()
                },
            },
        ));
        let Notification::TurnCompleted { usage, .. } = &frames[0].notification else {
            panic!("期望 turn_completed，得到 {:?}", frames[0].notification);
        };
        let usage = usage.clone().expect("turn_completed 必须带用量");
        assert_eq!(usage.cache_read_tokens, 768);
        assert_eq!(usage.cache_write_tokens, 64);
        let json = serde_json::to_value(&frames[0]).unwrap();
        assert_eq!(json["usage"]["cache_read_tokens"], 768);
        assert_eq!(json["usage"]["cache_write_tokens"], 64);
    }

    // ------------------------------------------------------ P1.5 协议缺口

    /// #1 的前半：流式正文的 `kind` 就是该 item 的类型名。
    #[test]
    fn item_delta_carries_the_streamed_item_kind() {
        let mut m = mapper();
        let frames = m.push(&AgentEventRecord::new(
            1,
            AgentEvent::TextDelta {
                text: "你".to_owned(),
            },
        ));
        let Notification::ItemDelta { kind, delta, .. } = &frames[1].notification else {
            panic!("第二帧必须是 item_delta，得到 {:?}", frames[1].notification);
        };
        assert_eq!(delta, "你");
        assert_eq!(kind, "agent_message", "正文增量的 kind 是 item 类型名");
        assert_eq!(
            kind,
            ItemKind::AgentMessage {
                text: String::new()
            }
            .type_name(),
            "映射器写的常量必须与协议的判别值同源"
        );

        // 序列化后客户端能直接读，不需要先看 item_started。
        let json = serde_json::to_value(&frames[1]).unwrap();
        assert_eq!(json["type"], "item_delta");
        assert_eq!(json["kind"], "agent_message");
    }

    /// #1 的另一半：推理增量的 `kind` 是 `reasoning`（前端据此走"思考"分支）。
    ///
    /// 映射器目前把推理作为**快照**发（started + completed），不发 delta；
    /// 所以这里断言的是线上词汇本身：`ItemKind::Reasoning.type_name()` 是前端
    /// 需要认的第二个值。将来若改成流式，`kind` 直接取同一个 `type_name`。
    #[test]
    fn reasoning_delta_kind_is_reasoning() {
        assert_eq!(
            ItemKind::Reasoning {
                text: String::new()
            }
            .type_name(),
            "reasoning"
        );
        let delta = Notification::ItemDelta {
            item_id: ItemId::now(),
            delta: "想一想".to_owned(),
            kind: ItemKind::Reasoning {
                text: String::new(),
            }
            .type_name()
            .to_owned(),
        };
        assert_eq!(serde_json::to_value(delta).unwrap()["kind"], "reasoning");
    }

    /// #2：审批 item 的 `action` 是工具名；请求帧与作答帧给同一个名字。
    #[test]
    fn approval_item_action_comes_from_the_requested_tool() {
        let mut m = mapper();
        let approval_id = roostbot_agent::approval::ApprovalId::now();
        let mut frames = m.push(&AgentEventRecord::new(
            1,
            AgentEvent::ApprovalRequested {
                approval_id,
                kind: ActionKind::ToolApproval,
                action: "write_file".to_owned(),
                tool_call_id: Some("call_00_real".to_owned()),
                payload: serde_json::json!({"path": "a.txt"}),
            },
        ));
        frames.extend(m.push(&AgentEventRecord::new(
            2,
            AgentEvent::ApprovalResolved {
                approval_id,
                decision: "approve".to_owned(),
                message: None,
            },
        )));

        let started = frames
            .iter()
            .find_map(|frame| match &frame.notification {
                Notification::ItemStarted { item } => Some(item),
                _ => None,
            })
            .expect("有 item_started");
        let updated = frames
            .iter()
            .find_map(|frame| match &frame.notification {
                Notification::ItemUpdated { item } => Some(item),
                _ => None,
            })
            .expect("有 item_updated");
        for item in [started, updated] {
            let ItemKind::ApprovalRequest { reason, action, .. } = &item.kind else {
                panic!("期望 approval_request，得到 {:?}", item.kind);
            };
            assert_eq!(action, "write_file", "action 必须是工具名");
            assert_eq!(reason, "需要确认 write_file", "reason 保持人读的句子");
            assert_ne!(action, reason, "action 不能退化成中文 reason");
        }
        // 落库/回放走的是序列化后的形状：`action` 必须在 JSON 顶层。
        let json = serde_json::to_value(updated).unwrap();
        assert_eq!(json["action"], "write_file");
    }

    /// #3：`inbox_spliced.text` 透传 steer 正文；回合边界的 queued 是空串。
    #[test]
    fn inbox_spliced_forwards_the_steer_text() {
        let mut m = mapper();
        let frames = m.push(&AgentEventRecord::new(
            1,
            AgentEvent::InboxSpliced {
                item_id: ItemId::now(),
                kind: roostbot_agent::inbox::InboxKind::Steer,
                disposition: roostbot_agent::inbox::InboxDisposition::Steered,
                text: "再去看看资产负债表".to_owned(),
            },
        ));
        let Notification::InboxSpliced {
            text, disposition, ..
        } = &frames[1].notification
        else {
            panic!(
                "第二帧必须是 inbox_spliced，得到 {:?}",
                frames[1].notification
            );
        };
        assert_eq!(disposition, "steered");
        assert_eq!(text, "再去看看资产负债表", "steer 的回执要带正文");
        assert_eq!(
            serde_json::to_value(&frames[1]).unwrap()["text"],
            "再去看看资产负债表"
        );

        // 回合边界取走 queued：正文是空串（由新回合自己的 user item 落）。
        let frames = m.push(&AgentEventRecord::new(
            2,
            AgentEvent::InboxSpliced {
                item_id: ItemId::now(),
                kind: roostbot_agent::inbox::InboxKind::Queue,
                disposition: roostbot_agent::inbox::InboxDisposition::Claimed,
                text: String::new(),
            },
        ));
        let Notification::InboxSpliced { text, .. } = &frames[0].notification else {
            panic!("必须是 inbox_spliced，得到 {:?}", frames[0].notification);
        };
        assert!(text.is_empty(), "queued 边界没有正文");
    }

    /// issue #187：降级事件映射成 `event: model_fallback`，且**不**污染终态语义
    /// （不发 retry、不让 turn_completed 带 recovery）。
    #[test]
    fn model_fallback_is_a_transient_frame_and_does_not_mark_a_retryable_failure() {
        let mut m = mapper();
        let frames = m.push(&AgentEventRecord::new(
            1,
            AgentEvent::ModelFallback {
                from_model: "deepseek-chat".to_owned(),
                to_model: "deepseek-reasoner".to_owned(),
                from_is_primary: true,
                error: "429: 额度用尽".to_owned(),
                attempts_on_from: 4,
                to_provider: Some("deepseek".to_owned()),
            },
        ));
        assert_eq!(frames.len(), 1, "瞬时帧：不落 item");
        assert_eq!(frames[0].notification.type_name(), "model_fallback");
        let json = serde_json::to_value(&frames[0]).unwrap();
        assert_eq!(json["type"], "model_fallback");
        assert_eq!(json["from_model"], "deepseek-chat");
        assert_eq!(json["to_model"], "deepseek-reasoner");

        // 降级之后回合仍然成功：终态帧不该带 recovery（那只是 retry 的语义）。
        let frames = m.push(&AgentEventRecord::new(
            2,
            AgentEvent::RunFinished {
                status: AgentStatus::Completed,
                error: None,
                usage: Usage::default(),
            },
        ));
        let completed = frames
            .iter()
            .find_map(|frame| match &frame.notification {
                Notification::TurnCompleted { recovery, .. } => Some(recovery.clone()),
                _ => None,
            })
            .expect("应有 turn_completed");
        assert_eq!(completed, None, "降级成功不是失败，不带 recovery");
    }

    /// #4：`turn_completed.token_totals` 与 `usage` 同源（输入/输出两个数）。
    #[test]
    fn turn_completed_carries_token_totals_from_usage() {
        let usage = Usage {
            input_tokens: 1_000,
            output_tokens: 200,
            cache_read_tokens: 768,
            cache_write_tokens: 64,
            estimated: false,
            ..Usage::default()
        };
        let mut m = mapper();
        let frames = m.push(&AgentEventRecord::new(
            1,
            AgentEvent::RunFinished {
                status: AgentStatus::Completed,
                error: None,
                usage,
            },
        ));
        let Notification::TurnCompleted {
            usage: reported,
            token_totals,
            ..
        } = &frames[0].notification
        else {
            panic!("期望 turn_completed，得到 {:?}", frames[0].notification);
        };
        let reported = reported.clone().expect("turn_completed 必须带用量");
        let totals = token_totals.expect("turn_completed 必须带 token 汇总");
        assert_eq!(
            totals.input_tokens, reported.input_tokens,
            "汇总的输入必须与 usage 一致"
        );
        assert_eq!(
            totals.output_tokens, reported.output_tokens,
            "汇总的输出必须与 usage 一致"
        );

        let json = serde_json::to_value(&frames[0]).unwrap();
        assert_eq!(json["token_totals"]["input_tokens"], 1_000);
        assert_eq!(json["token_totals"]["output_tokens"], 200);
        assert_eq!(
            json["token_totals"]["input_tokens"], json["usage"]["input_tokens"],
            "两个字段必须同源"
        );
    }

    #[test]
    fn compaction_ledger_round_trips_and_tolerates_partial_frames() {
        let ledger = ItemKind::Compaction {
            strategy: "summary".into(),
            tokens_before: 10,
            tokens_after: 3,
            dropped_turns: 1,
            summary_item_id: Some(ItemId::now()),
        };
        let json = serde_json::to_value(&ledger).unwrap();
        assert_eq!(json["type"], "compaction");
        assert_eq!(serde_json::from_value::<ItemKind>(json).unwrap(), ledger);

        // 只有 type 的最小子集（旧实例 / 将来缩减字段）也要能读。
        let partial: ItemKind =
            serde_json::from_value(serde_json::json!({"type": "compaction"})).expect("部分帧可读");
        assert!(matches!(
            partial,
            ItemKind::Compaction {
                tokens_before: 0,
                dropped_turns: 0,
                summary_item_id: None,
                ..
            }
        ));

        let summary: ItemKind =
            serde_json::from_value(serde_json::json!({"type": "summary"})).expect("部分帧可读");
        assert!(matches!(summary, ItemKind::Summary { ref text } if text.is_empty()));
    }

    #[test]
    fn provenance_expands_to_flat_frames_without_items() {
        let thread = ThreadId::now();
        let run = RunId::now();
        let mut mapper = WireMapper::new(AgentScope::root(thread, run), TurnId::now());
        let record = ProvenanceRecord {
            record_id: "rec-1".into(),
            timestamp: "2026-12-01T00:00:00.000Z".into(),
            source_type: "web_search".into(),
            identifier: "https://example.com/a".into(),
            title: Some("Example".into()),
            url: Some("https://example.com/a".into()),
            detail: None,
            provider: Some("tavily".into()),
            tool_call_id: Some("call-1".into()),
            args_fingerprint: Some(serde_json::json!({"sha256": "fp"})),
            args: None,
            result_sha256: Some("abc123".into()),
            result_size: Some(42),
            result_snippet: Some("snippet".into()),
            sha256: Some("abc123".into()),
            retrieved_at: Some("2026-12-01T00:00:00.000Z".into()),
        };
        let frames = mapper.push(&AgentEventRecord::new(
            1,
            AgentEvent::Provenance {
                records: vec![record],
            },
        ));
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].notification.type_name(), "provenance");

        let json = serde_json::to_value(&frames[0]).unwrap();
        // 前端事件是平铺的：字段与 `type` 同层，不是包在 `record` 里。
        assert_eq!(json["type"], "provenance");
        assert_eq!(json["record_id"], "rec-1");
        assert_eq!(json["agent"], "main");
        assert_eq!(json["source_type"], "web_search");
        assert_eq!(json["identifier"], "https://example.com/a");
        assert_eq!(json["url"], "https://example.com/a");
        assert_eq!(json["result_sha256"], "abc123");
        assert_eq!(json["sha256"], "abc123");
        assert_eq!(json["retrieved_at"], "2026-12-01T00:00:00.000Z");
        // 帧必须可反序列化（SSE 回放 / 测试替身会读回它）。
        let back: Frame = serde_json::from_value(json).expect("provenance 帧可读回");
        assert_eq!(back, frames[0]);
    }
}
