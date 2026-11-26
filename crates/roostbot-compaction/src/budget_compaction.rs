//! 预算压缩：**不调模型**，按 turn 丢旧历史。
//!
//! 它与摘要压缩（[`crate::Compactor`]）是并列的两种压缩，不是替代关系：
//! 预算压缩便宜、永远可执行、会丢语义；摘要压缩贵、可能失败/超时、保语义。
//! 兜底路径上只能用前者——模型不可用、摘要超时、上下文到顶时，
//! 预算压缩仍然能把上下文塞回窗口。

use std::collections::{BTreeMap, BTreeSet};

use roostbot_agent::message::{Message, Role};

use crate::TokenBudget;
use crate::estimate::{estimate_message_tokens, estimate_messages_tokens};

/// 预算压缩的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct BudgetCompaction {
    /// 压缩后的消息，**原始顺序不变**。
    pub messages: Vec<Message>,
    /// 丢掉的消息条数。
    pub dropped_messages: usize,
    /// 至少丢掉一条消息的 turn 数（被 tool 对牵连而部分保留的 turn 也算）。
    pub dropped_turns: usize,
    /// 压缩后的估算 token。估算，不能用于计费（见 [`crate::estimate_tokens`]）。
    pub estimated_tokens_after: u32,
    /// 压完仍然超预算（例如单个 turn 就超过窗口）。
    pub still_over_budget: bool,
}

/// 一个 turn：从一条 `user` 消息到下一个 `user` 消息之前。
#[derive(Debug, Clone, Copy)]
struct Turn {
    start: usize,
    end: usize,
}

/// 预算压缩：把历史丢到 `budget.keep_recent` 的估算 token 以内。
///
/// 五条规则，都不可协商：
///
/// 1. `system` 消息永远保留，原顺序不变；
/// 2. 只在 `user` 消息处切 turn（第一条 `user` 之前的内容不是 turn，不动）；
/// 3. tool_call 与 tool_result 成对丢：`tool_result.tool_call_id` 指向的
///    `tool_call` 若被丢，两者一起丢（反向同理）。跨 turn 的伙伴按"连通组件"整体处理；
/// 4. 当前回合（最后一条 `user` 消息及其之后）永远保留，哪怕它自己就超预算；
/// 5. 从最老的 turn 开始丢，丢到保留量 ≤ `budget.keep_recent`，或只剩当前回合。
///
/// 注意这是"压缩到目标"，不是"该不该压缩"：是否触发由
/// [`TokenBudget::compact_if_needed`] / [`TokenBudget::plan`] 决定。
/// 函数本身不碰模型、不碰 IO，输入输出都是 `Vec<Message>`，任何情况下都能执行。
#[must_use]
pub fn compact_to_budget(messages: Vec<Message>, budget: &TokenBudget) -> BudgetCompaction {
    let tokens: Vec<u32> = messages.iter().map(estimate_message_tokens).collect();
    let turns = turn_ranges(&messages);
    let current_start = messages
        .iter()
        .rposition(|message| message.role == Role::User);

    let mut dropped = BTreeSet::new();
    let mut kept_tokens = tokens.iter().copied().fold(0u32, u32::saturating_add);

    if let Some(current_start) = current_start {
        let pairs = PairIndex::new(&messages);
        // 最后一轮是当前回合，永远保留；它之前的每一轮都可以丢。
        for turn in turns.iter().take(turns.len().saturating_sub(1)) {
            if kept_tokens <= budget.keep_recent {
                break;
            }
            let seeds: BTreeSet<usize> = (turn.start..turn.end)
                .filter(|&idx| messages[idx].role != Role::System && !dropped.contains(&idx))
                .collect();
            if seeds.is_empty() {
                continue;
            }
            let group = droppable_group(&pairs, &messages, &seeds, current_start);
            if group.is_empty() {
                continue;
            }
            let group_tokens = group
                .iter()
                .map(|&idx| tokens[idx])
                .fold(0u32, u32::saturating_add);
            dropped.extend(group);
            kept_tokens = kept_tokens.saturating_sub(group_tokens);
        }
    }

    let dropped_messages = dropped.len();
    let dropped_turns = turns
        .iter()
        .take(turns.len().saturating_sub(1))
        .filter(|turn| (turn.start..turn.end).any(|idx| dropped.contains(&idx)))
        .count();
    let messages: Vec<Message> = messages
        .into_iter()
        .enumerate()
        .filter_map(|(idx, message)| (!dropped.contains(&idx)).then_some(message))
        .collect();
    let estimated_tokens_after = estimate_messages_tokens(&messages);
    BudgetCompaction {
        messages,
        dropped_messages,
        dropped_turns,
        estimated_tokens_after,
        still_over_budget: estimated_tokens_after > budget.usable(),
    }
}

/// 把种子扩展成完整的 tool 对组件，再剔除受保护的组件。
///
/// 受保护 = `system` 消息，或当前回合里的消息（规则 1 / 规则 4 优先于规则 3）。
/// 例如 tool_call 在旧 turn、tool_result 恰好在当前回合：组件碰到当前回合，
/// 整个组件都不丢——否则就成了"有 result 没 call"。
fn droppable_group(
    pairs: &PairIndex<'_>,
    messages: &[Message],
    seeds: &BTreeSet<usize>,
    current_start: usize,
) -> BTreeSet<usize> {
    let mut group = pairs.component(seeds);
    let protected: Vec<usize> = group
        .iter()
        .copied()
        .filter(|&idx| messages[idx].role == Role::System || idx >= current_start)
        .collect();
    for idx in protected {
        for linked in pairs.component_of(idx) {
            group.remove(&linked);
        }
    }
    group
}

/// `tool_call.id` ↔ `tool_result.tool_call_id` 的双向索引。
struct PairIndex<'a> {
    /// call id → 引用它的消息下标（assistant 的 `tool_calls` 与 tool 的 `tool_call_id`）。
    by_id: BTreeMap<&'a str, Vec<usize>>,
    /// 每条消息引用了哪些 call id。
    ids_of: Vec<Vec<&'a str>>,
}

impl<'a> PairIndex<'a> {
    fn new(messages: &'a [Message]) -> Self {
        let mut by_id: BTreeMap<&'a str, Vec<usize>> = BTreeMap::new();
        let mut ids_of: Vec<Vec<&'a str>> = Vec::with_capacity(messages.len());
        for (idx, message) in messages.iter().enumerate() {
            let mut ids = Vec::with_capacity(message.tool_calls.len() + 1);
            for call in &message.tool_calls {
                by_id.entry(call.id.as_str()).or_default().push(idx);
                ids.push(call.id.as_str());
            }
            if let Some(call_id) = &message.tool_call_id {
                by_id.entry(call_id.as_str()).or_default().push(idx);
                ids.push(call_id.as_str());
            }
            ids_of.push(ids);
        }
        Self { by_id, ids_of }
    }

    /// 从种子出发，取整个 tool 对连通组件（含跨 turn 的伙伴）。
    fn component(&self, seeds: &BTreeSet<usize>) -> BTreeSet<usize> {
        let mut component: BTreeSet<usize> = seeds.clone();
        let mut stack: Vec<usize> = seeds.iter().copied().collect();
        while let Some(idx) = stack.pop() {
            for id in &self.ids_of[idx] {
                let Some(linked) = self.by_id.get(*id) else {
                    continue;
                };
                for &other in linked {
                    if component.insert(other) {
                        stack.push(other);
                    }
                }
            }
        }
        component
    }

    fn component_of(&self, seed: usize) -> BTreeSet<usize> {
        self.component(&BTreeSet::from([seed]))
    }
}

fn turn_ranges(messages: &[Message]) -> Vec<Turn> {
    let mut turns = Vec::new();
    let mut start = None;
    for (idx, message) in messages.iter().enumerate() {
        if message.role == Role::User {
            if let Some(previous) = start {
                turns.push(Turn {
                    start: previous,
                    end: idx,
                });
            }
            start = Some(idx);
        }
    }
    if let Some(previous) = start {
        turns.push(Turn {
            start: previous,
            end: messages.len(),
        });
    }
    turns
}

#[cfg(test)]
mod tests {
    use roostbot_agent::message::ToolCall;
    use serde_json::json;

    use super::*;

    /// 恰好 `tokens` 个估算 token 的 ASCII 文本，`label` 前缀用来辨认消息。
    fn padded(label: &str, tokens: u32) -> String {
        assert!(label.is_ascii());
        let width = (tokens * 4) as usize;
        assert!(label.len() <= width, "label 比目标 token 还长");
        let mut text = String::from(label);
        text.push_str(&"a".repeat(width - label.len()));
        text
    }

    /// 两消息的 turn：user + assistant。
    fn turn(label: &str, user_tokens: u32, reply_tokens: u32) -> Vec<Message> {
        vec![
            Message::user(padded(&format!("{label}-user"), user_tokens)),
            Message::assistant(padded(&format!("{label}-reply"), reply_tokens), Vec::new()),
        ]
    }

    fn budget_for(usable: u32, keep_recent: u32) -> TokenBudget {
        TokenBudget {
            context_window: usable + 10,
            reserve_output: 10,
            keep_recent,
            warn_permille: 150,
        }
    }

    fn has_prefix(messages: &[Message], prefix: &str) -> bool {
        messages
            .iter()
            .any(|message| message.content.starts_with(prefix))
    }

    fn tool_call(id: &str, name: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            args,
        }
    }

    #[test]
    fn empty_messages_is_noop() {
        let result = compact_to_budget(Vec::new(), &TokenBudget::default());
        assert!(result.messages.is_empty());
        assert_eq!(result.dropped_messages, 0);
        assert_eq!(result.dropped_turns, 0);
        assert_eq!(result.estimated_tokens_after, 0);
        assert!(!result.still_over_budget);
        assert!(
            TokenBudget::default()
                .compact_if_needed(Vec::new())
                .is_none()
        );
    }

    #[test]
    fn system_messages_survive() {
        let messages = vec![
            Message::system(padded("s0", 10)),
            Message::user(padded("old-user", 100)),
            Message::system(padded("s1", 5)),
            Message::assistant(padded("old-reply", 10), Vec::new()),
            Message::user(padded("now-user", 10)),
        ];
        let budget = budget_for(100, 20);
        let result = compact_to_budget(messages, &budget);

        // old turn 里的 user/assistant 被丢，但两条 system 与当前回合都在。
        assert_eq!(result.dropped_messages, 2);
        assert_eq!(result.dropped_turns, 1);
        assert_eq!(result.messages.len(), 3);
        assert_eq!(result.messages[0].role, Role::System);
        assert_eq!(result.messages[1].role, Role::System);
        assert_eq!(result.messages[2].role, Role::User);
        assert!(result.messages[1].content.starts_with("s1"));
        assert!(result.messages[2].content.starts_with("now-user"));
        assert_eq!(result.estimated_tokens_after, 25);
        assert!(!result.still_over_budget);
    }

    #[test]
    fn last_user_turn_is_always_kept() {
        // 当前回合自己就 200 token，超过 usable。
        let messages = [turn("t1", 100, 100), turn("t2", 100, 100)].concat();
        let budget = budget_for(100, 0);
        let result = compact_to_budget(messages, &budget);

        assert_eq!(result.dropped_messages, 2);
        assert_eq!(result.dropped_turns, 1);
        assert_eq!(result.messages.len(), 2);
        assert!(result.messages[0].content.starts_with("t2-user"));
        assert!(result.messages[1].content.starts_with("t2-reply"));
        assert_eq!(result.estimated_tokens_after, 200);
        // 只剩当前回合仍然超：如实上报，交给摘要压缩或换窗口。
        assert!(result.still_over_budget);
    }

    #[test]
    fn drops_oldest_turns_first() {
        let messages = [turn("t1", 50, 50), turn("t2", 50, 50), turn("t3", 50, 50)].concat();
        // 总量 300 > keep_recent 200：丢一轮（t1）就够。
        let budget = budget_for(250, 200);
        let result = compact_to_budget(messages, &budget);

        assert_eq!(result.dropped_turns, 1);
        assert_eq!(result.dropped_messages, 2);
        assert!(!has_prefix(&result.messages, "t1-"));
        assert!(has_prefix(&result.messages, "t2-user"));
        assert!(has_prefix(&result.messages, "t3-user"));
        assert_eq!(result.estimated_tokens_after, 200);
        assert!(!result.still_over_budget);
        // 顺序保持：t2 在前，t3（当前回合）在后。
        assert_eq!(result.messages[0].content[..7], *"t2-user");
        assert_eq!(result.messages[2].content[..7], *"t3-user");
    }

    #[test]
    fn never_splits_tool_pairs() {
        let messages = vec![
            Message::user(padded("old-user", 100)),
            Message::assistant("", vec![tool_call("call-1", "read", json!({ "p": "x" }))]),
            Message::tool_result("call-1", padded("old-result", 100)),
            Message::assistant(padded("old-reply", 50), Vec::new()),
            Message::user(padded("now-user", 60)),
        ];
        let budget = budget_for(200, 40);
        let result = compact_to_budget(messages, &budget);

        let calls = result
            .messages
            .iter()
            .filter(|message| message.tool_calls.iter().any(|call| call.id == "call-1"))
            .count();
        let results = result
            .messages
            .iter()
            .filter(|message| message.tool_call_id.as_deref() == Some("call-1"))
            .count();
        assert_eq!(calls, results, "tool_call 与 tool_result 必须同生同死");
        assert_eq!(calls, 0);
        assert!(!has_prefix(&result.messages, "old-user"));
        assert!(has_prefix(&result.messages, "now-user"));
    }

    #[test]
    fn tool_pair_dropped_when_tool_call_dropped() {
        // tool_result 在自己的 turn 里，但它的 tool_call 在更老的 turn。
        // 丢老 turn 时必须把这条 result 一起带走，否则 transcript 不合法。
        let messages = vec![
            Message::user(padded("t1-user", 100)),
            Message::assistant("", vec![tool_call("call-1", "read", json!({ "p": "x" }))]),
            Message::user(padded("t2-user", 100)),
            Message::tool_result("call-1", padded("t2-result", 100)),
            Message::assistant(padded("t2-reply", 100), Vec::new()),
            Message::user(padded("t3-user", 100)),
        ];
        // 总量 508；丢了 t1（106）后 402 ≤ keep_recent 410，t2 本身保留。
        let budget = budget_for(500, 410);
        let result = compact_to_budget(messages, &budget);

        assert!(!has_prefix(&result.messages, "t1-user"));
        assert!(!has_prefix(&result.messages, "t2-result"));
        assert!(has_prefix(&result.messages, "t2-user"));
        assert!(has_prefix(&result.messages, "t2-reply"));
        // 反向也成立：没有 tool_call 时不能留下孤立的 result。
        assert!(
            result
                .messages
                .iter()
                .all(|message| message.tool_call_id.as_deref() != Some("call-1"))
        );
        assert!(
            result
                .messages
                .iter()
                .all(|message| !message.tool_calls.iter().any(|call| call.id == "call-1"))
        );
        assert_eq!(result.dropped_messages, 3);
        // t1 整轮 + t2 因 tool 对丢掉 result（部分丢失也算丢弃的 turn）。
        assert_eq!(result.dropped_turns, 2);
        assert_eq!(result.messages.len(), 3);
        assert!(!result.still_over_budget);
    }

    #[test]
    fn keeps_recent_within_keep_recent() {
        let messages = [
            turn("t1", 50, 50),
            turn("t2", 50, 50),
            turn("t3", 50, 50),
            turn("t4", 50, 50),
            turn("t5", 50, 50),
        ]
        .concat();
        // 总量 500 > keep_recent 200：丢 t1/t2/t3，保留最近两轮。
        let budget = budget_for(400, 200);
        let result = compact_to_budget(messages, &budget);

        assert_eq!(result.estimated_tokens_after, 200);
        assert!(result.estimated_tokens_after <= budget.keep_recent);
        assert!(result.estimated_tokens_after < 500);
        assert_eq!(result.dropped_turns, 3);
        assert_eq!(result.dropped_messages, 6);
        assert!(has_prefix(&result.messages, "t4-user"));
        assert!(has_prefix(&result.messages, "t5-user"));
        assert!(!has_prefix(&result.messages, "t3-user"));
        assert!(!result.still_over_budget);
    }

    #[test]
    fn single_huge_turn_sets_still_over_budget() {
        let messages = vec![
            Message::user(padded("huge-user", 2_000)),
            Message::assistant(padded("huge-reply", 200), Vec::new()),
        ];
        let budget = budget_for(100, 10);
        let result = compact_to_budget(messages, &budget);

        assert_eq!(result.messages.len(), 2);
        assert_eq!(result.dropped_messages, 0);
        assert_eq!(result.dropped_turns, 0);
        assert_eq!(result.estimated_tokens_after, 2_200);
        assert!(result.still_over_budget);
    }

    #[test]
    fn compact_if_needed_only_when_over_budget() {
        let budget = budget_for(100, 20);

        // 85 token：usable 100 - 85 = 15 ≤ keep_recent 20 → 触发。
        let messages = vec![
            Message::user(padded("old", 70)),
            Message::user(padded("now", 15)),
        ];
        let result = budget.compact_if_needed(messages).expect("应当触发压缩");
        assert_eq!(result.dropped_messages, 1);
        assert!(result.estimated_tokens_after <= budget.keep_recent);
        assert!(!result.still_over_budget);

        // 50 token：剩余 50 > warn_at 40 → 还够用，不动。
        let roomy = vec![Message::user(padded("now", 50))];
        assert!(budget.compact_if_needed(roomy).is_none());
    }
}
