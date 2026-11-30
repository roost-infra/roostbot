//! 子代理用量归集（issue #229）：父 run 收口时把子代理的逐模型用量并入父 run。
//!
//! # 为什么在父 run 收口时做
//!
//! `wait_agent` 可能把父回合 **park** 掉（父 run 先以 `interrupted` 收口），
//! 续跑再开一个新 run。子 run 结束的那个时点不一定存在"正在跑的父 run"可写，
//! 所以归集放在父 run 的**终态落库之前**：读「本回合派生、已结束的子代理」的
//! 用量事实，把条目搬进父 run 的 [`Usage`]。
//!
//! 只在终态（completed / failed / cancelled）的 run 归集：park / 审批中断的
//! `interrupted` run 后面还会续跑，提前归集会让同一批子代理用量在多个 run 上
//! 重复出现。同一回合最终只会有一个终态 run。
//!
//! # 结构
//!
//! 子代理在存储上是**独立 run**（ADR 0006）：子 run 保留自己的 `model_usage`
//! 原始副本，父 run 里的条目是同一批调用（`call_id` 相同）的归集。父 run 的
//! 聚合 token 因此等于「父自己的调用 + 子代理调用」，逐模型求和与聚合值仍然
//! 一致；计价侧按 `call_id` 去重就不会对同一笔调用收两次钱。
//!
//! 已知限制（写进 ADR 0038）：
//! - 父 run 在子代理**结束前**就收口（spawn 之后不 wait 直接结束回合）时，
//!   那部分子代理用量留在子 run 上，不会追补到父 run；
//! - 只归集 `parent_turn_id == 本回合` 的直接子代理；更早回合派生的子代理
//!   （`send` / `resume` 复用的线程）不会重复归集。

use roostbot_core::{ThreadId, TurnId, Usage};
use roostbot_store::thread::ThreadUsageFacts;

use crate::state::AppState;

/// 父 run 终态落库前调用：把本回合派生的已结束子代理用量并入 `usage`。
///
/// 返回并入的子代理 run 数（仅用于日志 / 测试断言）。任何存储错误都只告警、
/// 不阻断回合收口——子 run 上仍保留原始用量，归集是计价侧的优化而不是正确性前提。
pub(crate) async fn merge_subagent_usage(
    state: &AppState,
    thread_id: ThreadId,
    turn_id: TurnId,
    usage: &mut Usage,
) -> u32 {
    let owner = match state.stores.thread.owner(thread_id).await {
        Ok(Some(owner)) => owner,
        // legacy / 测试线程没有 owner：无法按归属列子代理，跳过。
        Ok(None) => return 0,
        Err(err) => {
            tracing::warn!(
                %thread_id,
                %turn_id,
                error = %err,
                "读线程归属失败，跳过子代理用量归集"
            );
            return 0;
        }
    };
    let records = match state
        .stores
        .subagent
        .list_by_parent(thread_id, &owner)
        .await
    {
        Ok(records) => records,
        Err(err) => {
            tracing::warn!(
                %thread_id,
                %turn_id,
                error = %err,
                "读子代理登记失败，跳过子代理用量归集"
            );
            return 0;
        }
    };

    let mut merged_runs = 0usize;
    for record in &records {
        if record.parent_turn_id != turn_id || !record.status.is_terminal() {
            continue;
        }
        match state.stores.thread.usage_facts(record.thread_id).await {
            Ok(facts) => merged_runs = merged_runs.saturating_add(merge_facts(usage, &facts)),
            Err(err) => {
                tracing::warn!(
                    child_thread = %record.thread_id,
                    error = %err,
                    "读子代理用量失败，跳过这一条归集"
                );
            }
        }
    }
    if merged_runs > 0 {
        tracing::info!(
            %thread_id,
            %turn_id,
            merged_runs,
            model_usage_entries = usage.model_usage.len(),
            "子代理逐模型用量已并入父 run"
        );
    }
    u32::try_from(merged_runs).unwrap_or(u32::MAX)
}

/// 把一个子线程所有 run 的逐模型条目并入父 run；返回并入的 run 数。
///
/// 没有条目的 run（旧数据 / 没有模型调用）不并入：父 run 的顶层 token 因此
/// 不会出现"多了 token 却没有对应条目"的破口。
fn merge_facts(into: &mut Usage, facts: &ThreadUsageFacts) -> usize {
    facts
        .usages
        .iter()
        .flatten()
        .filter(|child| into.absorb_model_usage(child))
        .count()
}

#[cfg(test)]
mod tests {
    use roostbot_core::ModelUsage;
    use roostbot_store::thread::ThreadUsageFacts;

    use super::*;

    fn entry(call_id: &str, input: u64, output: u64) -> ModelUsage {
        ModelUsage {
            call_id: Some(call_id.to_owned()),
            model: "deepseek-chat".to_owned(),
            provider: Some("deepseek".to_owned()),
            input_tokens: input,
            output_tokens: output,
            source: Some("subagent".to_owned()),
            ..ModelUsage::default()
        }
    }

    /// issue #229：子线程多个 run 的条目并入父 run，token 与条目一起走，
    /// 来源标记与 `call_id` 保持原样，父 run 自己的步数 / 模型不被污染。
    #[test]
    fn facts_merge_entries_and_keep_consistency() {
        let mut parent = Usage {
            input_tokens: 5,
            output_tokens: 1,
            steps: 1,
            model: Some("deepseek-reasoner".to_owned()),
            model_usage: vec![ModelUsage {
                call_id: Some("call-parent".to_owned()),
                model: "deepseek-reasoner".to_owned(),
                input_tokens: 5,
                output_tokens: 1,
                ..ModelUsage::default()
            }],
            ..Usage::default()
        };
        let facts = ThreadUsageFacts {
            turns: 2,
            usages: vec![
                // 第一条子 run：两次成功调用。
                Some(Usage {
                    input_tokens: 100,
                    output_tokens: 20,
                    steps: 2,
                    model: Some("deepseek-chat".to_owned()),
                    model_usage: vec![entry("call-child-1", 40, 8), entry("call-child-2", 60, 12)],
                    ..Usage::default()
                }),
                // 失败回合：没有用量。
                None,
                // 旧数据 / 没有模型调用的 run：不并入（不能只有 token 没有条目）。
                Some(Usage {
                    input_tokens: 999,
                    ..Usage::default()
                }),
            ],
        };

        assert_eq!(merge_facts(&mut parent, &facts), 1);
        assert_eq!(parent.input_tokens, 105);
        assert_eq!(parent.output_tokens, 21);
        assert_eq!(parent.steps, 1, "步数是父 run 自己的");
        assert_eq!(
            parent.model.as_deref(),
            Some("deepseek-reasoner"),
            "实际服务模型仍是父 run 自己的"
        );
        assert_eq!(parent.model_usage.len(), 3);
        assert_eq!(
            parent.model_usage[1].call_id.as_deref(),
            Some("call-child-1")
        );
        assert_eq!(
            parent.model_usage[1].source.as_deref(),
            Some("subagent"),
            "子代理来源标记必须保留"
        );
        assert!(parent.model_usage_is_consistent());
    }

    #[test]
    fn empty_facts_are_a_noop() {
        let mut parent = Usage {
            input_tokens: 5,
            ..Usage::default()
        };
        let before = parent.clone();
        assert_eq!(
            merge_facts(
                &mut parent,
                &ThreadUsageFacts {
                    turns: 0,
                    usages: Vec::new(),
                }
            ),
            0
        );
        assert_eq!(parent, before);
    }
}
