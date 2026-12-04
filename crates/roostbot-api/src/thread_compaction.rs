//! 手动上下文压缩：`POST /threads/{id}/summarize` 与 `…/offload`（issue #203）。
//!
//! 两者写的是**同一类事实**：一条 `ItemKind::Summary` 历史边界 + 一条
//! `ItemKind::Compaction` 账本。下一轮 `roostbot_history::project` 会先保留会话级
//! system，再用摘要替换更早的消息，只留下最后一个 user 回合的原文——
//! 这正是自动压缩在内存里做的事，手动入口因此不需要第二套协议。
//!
//! 四个约束：
//!
//! 1. **幂等**：item id 由 `(thread, kind, 历史尾部)` 确定性派生，配合
//!    `items (thread_id, item_id)` 主键上的 upsert；并发重复请求落到同一行。
//!    若最后一次压缩之后没有新的对话（只有账本），直接回读旧摘要，不追加。
//! 2. **失败不破坏线程**：摘要正文先在内存里算完，两个 item 用一次
//!    `append_compaction` 批量写（PG 一个事务）。失败时历史里不会留下半条边界。
//! 3. **快照校验与写在同一个事务里**：`latest_run` / 历史尾部令牌在读取历史
//!    **之前**采集，历史用 `load_page` 分页读到最早一页（`load` 有 5000 条上限，
//!    长线程上会漏掉中间历史）。写入前确认线程未软删、没有 running run、最新 run
//!    与历史尾部仍是快照时的值；任一不满足就整批拒绝（409
//!    `compaction_in_progress`）。否则旧摘要可能排在新 run 的内容之后落库，
//!    投影会把新内容当成"更早的历史"丢掉。
//! 4. **不新增依赖 / 不调模型**：摘要是对当前上下文的确定性抽取（用户与助手的
//!    可见文本），不依赖 provider 可用性；因此它是"总能成功"的压缩路径。
//!
//! 线程正在跑时返回 409 `compaction_in_progress`：追加的摘要不能和正在写同一
//! 回合的 writer 抢历史边界。

use roostbot_agent::message::{Message, Role, summary_message};
use roostbot_core::{ItemId, RunId, ThreadId, TurnId};
use roostbot_history::ProjectionPolicy;
use roostbot_protocol::item::{Item, ItemKind, ItemStatus};
use roostbot_store::{StoreError, StoredThread};
use serde_json::json;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::ApiError;
use crate::state::AppState;

/// 手动压缩的两种入口。策略字符串与 `CompactionStrategy::as_str` 一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionKind {
    /// `/summarize`：抽取式摘要。
    Summarize,
    /// `/offload`：预算式转存（摘要正文更短，同时回报工具参数 / 读取数量）。
    Offload,
}

impl CompactionKind {
    const fn strategy(self) -> &'static str {
        match self {
            Self::Summarize => "summary",
            Self::Offload => "budget",
        }
    }
}

/// 一次手动压缩的结果（HTTP 响应由路由层拼）。
#[derive(Debug, Clone)]
pub struct CompactionResult {
    pub summary_text: String,
    /// 被摘要替换掉的可见消息条数。
    pub original_message_count: u64,
    /// 被转存的工具调用参数条数（`/offload` 用；`/summarize` 也给，便于观测）。
    pub offloaded_args: u64,
    /// 被转存的工具读取结果条数（`/offload` 用）。
    pub offloaded_reads: u64,
    pub summary_item_id: Option<ItemId>,
    /// `true` = 没有可压缩的新内容，未写历史。
    pub noop: bool,
}

/// 摘要正文上限（字符）。够长到保留上下文，短到不会再次撑爆窗口。
const MAX_SUMMARY_CHARS: usize = 4_000;
/// 单条消息进入摘要的片段上限。
const MAX_SNIPPET_CHARS: usize = 240;

/// 入口：校验线程状态，生成摘要并一次性写入历史边界。
pub async fn compact(
    state: &AppState,
    thread_id: ThreadId,
    kind: CompactionKind,
) -> Result<CompactionResult, ApiError> {
    // 不存在的 / 已软删的线程一律 404。这里刻意不读整条历史：快照令牌
    // 必须先于历史采集（见下）。
    if state.stores.thread.load_thread(thread_id).await?.is_none() {
        return Err(crate::turn::thread_not_found(thread_id));
    }

    // 正在跑：不和 writer 抢历史边界。409 是前端已经认识的
    // `compaction_in_progress`（ChatView 的重复点击保护也按这个口径）。
    if state.stores.thread.running_run(thread_id).await?.is_some() {
        return Err(compaction_in_progress(thread_id));
    }

    // 快照令牌**先于**历史采集：摘要正文与 `append_compaction` 校验的
    // `(latest_run, 历史尾部)` 必须来自同一快照。采集之后若历史又变了，
    // 事务里的最终校验会用这些令牌拒绝写入（409），而不是把基于旧快照的
    // 摘要排到新内容后面、让投影把新内容当成"更早的历史"丢掉。
    let latest = state.stores.thread.latest_run(thread_id).await?;
    let expected_tail = latest_item_id(state, thread_id).await?;

    // 摘要要覆盖**整条线程**；`ThreadStore::load` 在 PG 侧只读 5000 条，
    // 长线程上会漏掉中间历史。这里分页读完整历史。
    let items = full_history(state, thread_id).await?;
    let stored = StoredThread {
        items,
        ..StoredThread::default()
    };

    if let Some(existing) = idempotent_result(&stored, kind) {
        return Ok(existing);
    }

    let turn_id = latest
        .and_then(|run| run.turn_id)
        .or_else(|| stored.items.last().map(|item| item.turn_id));
    let (Some(latest), Some(turn_id)) = (latest, turn_id) else {
        // 还没有任何回合：没有可压缩的历史，也没有能挂 item 的 run。
        return Ok(empty_result());
    };

    // 投影到**完整**历史（不按窗口裁剪）：摘要要覆盖整条线程，
    // 而不是引擎默认的最近 2000 条。
    let messages = full_projection(&stored.items);
    let older = older_messages(&messages);
    let visible: Vec<&Message> = older
        .iter()
        .filter(|message| message.role != Role::System)
        .collect();
    if visible.is_empty() {
        return Ok(empty_result());
    }

    let (original_message_count, offloaded_args, offloaded_reads) = older_item_counts(&stored);

    let digest = summarize(&visible);
    let summary_text = match kind {
        CompactionKind::Summarize => digest,
        CompactionKind::Offload => format!(
            "{digest}\n\n（上文由手动转存压缩；工具参数 {offloaded_args} 条、工具读取 {offloaded_reads} 条不再回放。）"
        ),
    };
    let tokens_before = roostbot_compaction::estimate_messages_tokens(&messages);
    let tokens_after =
        roostbot_compaction::estimate_messages_tokens(&[summary_message(summary_text.clone())]);
    let dropped_turns = dropped_turn_count(&stored, turn_id);

    // 确定性 id：同一线程 + 同一历史尾部 + 同一入口 → 同一行。
    let seed = expected_tail.map_or_else(|| "empty".to_owned(), |id| id.to_string());
    let summary_item_id = deterministic_id(thread_id, latest.run_id, kind, "summary", &seed);
    let compaction_item_id = deterministic_id(thread_id, latest.run_id, kind, "ledger", &seed);

    let summary_item = Item {
        id: summary_item_id,
        turn_id,
        status: ItemStatus::Completed,
        seq: None,
        kind: ItemKind::Summary {
            text: summary_text.clone(),
        },
    };
    let ledger = Item {
        id: compaction_item_id,
        turn_id,
        status: ItemStatus::Completed,
        seq: None,
        kind: ItemKind::Compaction {
            strategy: kind.strategy().to_owned(),
            tokens_before,
            tokens_after,
            dropped_turns,
            summary_item_id: Some(summary_item_id),
        },
    };
    // 一个批次 = 一个事务（PG），而且**校验与写入在同一事务里**：
    // 只要快照之后起了新 run / 历史尾部变了 / 线程正在跑，就整批拒绝。
    // 否则基于旧快照的摘要可能排在新 run 的内容之后落库，投影会把它当成
    // "更早的历史"直接丢掉。
    // 内容指纹：摘要基于哪一份历史生成，提交时数据库里就必须还是同一份内容
    // （id / 尾部不变、但 item 被原地更新的场景只有它能挡住）。
    let expected_fingerprint = roostbot_store::history_fingerprint(&stored.items);
    match state
        .stores
        .thread
        .append_compaction(
            thread_id,
            latest.run_id,
            expected_tail,
            expected_fingerprint,
            vec![summary_item, ledger],
        )
        .await
    {
        Ok(()) => {}
        Err(StoreError::Conflict(_)) => {
            // 两个并发压缩可能基于同一快照：先到的那次写的是一组确定性 id，
            // 重读完整历史就能按幂等语义返回同样的结果；其余冲突（起了新 run /
            // 历史变了）照旧 409。
            let items = full_history(state, thread_id).await?;
            let stored = StoredThread {
                items,
                ..StoredThread::default()
            };
            if let Some(existing) = idempotent_result(&stored, kind) {
                return Ok(existing);
            }
            return Err(compaction_in_progress(thread_id));
        }
        Err(err) => return Err(err.into()),
    }

    Ok(CompactionResult {
        summary_text,
        original_message_count,
        offloaded_args,
        offloaded_reads,
        summary_item_id: Some(summary_item_id),
        noop: false,
    })
}

/// 历史尾部（最新一条 item 的 id）。`load_page` 的默认游标读的是"最新一页"。
async fn latest_item_id(state: &AppState, thread_id: ThreadId) -> Result<Option<ItemId>, ApiError> {
    Ok(state
        .stores
        .thread
        .load_page(thread_id, roostbot_store::thread::PageCursor::default(), 1)
        .await?
        .items
        .last()
        .map(|item| item.id))
}

/// 分页读取整条线程的 items（按 `seq` 升序）。
///
/// `ThreadStore::load` 有 5000 条上限，长线程上只覆盖前面一段；摘要必须覆盖
/// 它实际替换的区域，所以从最新一页开始用 `before` 游标一直往更旧翻，读完再
/// 把页序倒回来拼成升序。
const HISTORY_PAGE_SIZE: usize = 500;

async fn full_history(state: &AppState, thread_id: ThreadId) -> Result<Vec<Item>, ApiError> {
    let mut pages: Vec<Vec<Item>> = Vec::new();
    let mut cursor = roostbot_store::thread::PageCursor::default();
    loop {
        let page = state
            .stores
            .thread
            .load_page(thread_id, cursor, HISTORY_PAGE_SIZE)
            .await?;
        let older = page.prev_cursor;
        let empty = page.items.is_empty();
        pages.push(page.items);
        let Some(before) = older else {
            break;
        };
        if empty {
            // 防御：空页没有可翻的起点，避免死循环。
            break;
        }
        cursor = roostbot_store::thread::PageCursor {
            after: None,
            before: Some(before),
        };
    }
    let mut items = Vec::with_capacity(pages.iter().map(Vec::len).sum());
    for page in pages.into_iter().rev() {
        items.extend(page);
    }
    Ok(items)
}

/// 线程正在跑 / 快照失效时给前端的 409（前端已认识这个码）。
fn compaction_in_progress(thread_id: ThreadId) -> ApiError {
    ApiError::conflict_with(json!({
        "code": "compaction_in_progress",
        "message": "线程正在跑或历史已变化，等这一回合结束后再压缩",
        "thread_id": thread_id.to_string(),
    }))
}

/// 最后一次压缩之后没有新对话 → 直接回读旧摘要（幂等）。
fn idempotent_result(stored: &StoredThread, kind: CompactionKind) -> Option<CompactionResult> {
    let summary_index = stored
        .items
        .iter()
        .rposition(|item| matches!(item.kind, ItemKind::Summary { .. }))?;
    let has_new_conversation = stored.items[summary_index + 1..].iter().any(|item| {
        matches!(
            item.kind,
            ItemKind::UserMessage { .. } | ItemKind::AgentMessage { .. }
        )
    });
    if has_new_conversation {
        return None;
    }
    let summary = &stored.items[summary_index];
    let ItemKind::Summary { text } = &summary.kind else {
        return None;
    };
    let strategy_matches = stored.items.iter().rev().find_map(|item| match &item.kind {
        ItemKind::Compaction { strategy, .. } => Some(strategy == kind.strategy()),
        _ => None,
    });
    if strategy_matches != Some(true) {
        return None;
    }
    // 幂等响应必须与第一次一致：用同一套 item 口径重算，而不是数整条 item 表
    // （最后一次摘要之后可能还有本回合的工具结果，投影也已丢掉了被压缩区）。
    let (original_message_count, offloaded_args, offloaded_reads) = older_item_counts(stored);
    Some(CompactionResult {
        summary_text: text.clone(),
        original_message_count,
        offloaded_args,
        offloaded_reads,
        summary_item_id: Some(summary.id),
        noop: true,
    })
}

/// 投影整条线程（不做窗口裁剪）。
fn full_projection(items: &[Item]) -> Vec<Message> {
    roostbot_history::project(
        items,
        &ProjectionPolicy {
            max_turns: usize::MAX,
            max_messages: usize::MAX,
            sticky: false,
            sticky_block_turns: ProjectionPolicy::default().sticky_block_turns,
        },
    )
}

/// 摘要要替换的区域：最后一个 user 回合**之前**的消息。
fn older_messages(messages: &[Message]) -> &[Message] {
    let keep_from = messages
        .iter()
        .rposition(|message| message.role == Role::User)
        .unwrap_or(messages.len());
    &messages[..keep_from]
}

/// 被压缩区域的 `(消息条数, 工具调用数, 工具结果数)`，按 **item** 口径。
///
/// 用 item 而不是投影后的消息：投影遇到已有的 Summary 会把被压缩区折成一条
/// 摘要消息，导致幂等重算与实际被丢掉的工具数对不上。item 口径在第一次与
/// 重复调用时都能看到同一段历史，响应因此稳定。
fn older_item_counts(stored: &StoredThread) -> (u64, u64, u64) {
    let end = stored
        .items
        .iter()
        .rposition(|item| matches!(item.kind, ItemKind::UserMessage { .. }))
        .unwrap_or(stored.items.len());
    let older = &stored.items[..end];
    let messages = older
        .iter()
        .filter(|item| {
            matches!(
                item.kind,
                ItemKind::UserMessage { .. } | ItemKind::AgentMessage { .. }
            )
        })
        .count();
    let args = older
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::ToolCall { .. }))
        .count();
    let reads = older
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::ToolResult { .. }))
        .count();
    (
        u64::try_from(messages).unwrap_or(u64::MAX),
        u64::try_from(args).unwrap_or(u64::MAX),
        u64::try_from(reads).unwrap_or(u64::MAX),
    )
}

fn empty_result() -> CompactionResult {
    CompactionResult {
        summary_text: String::new(),
        original_message_count: 0,
        offloaded_args: 0,
        offloaded_reads: 0,
        summary_item_id: None,
        noop: true,
    }
}

/// 被摘要丢掉的 turn 数：最后一个 user 回合之前的 item 里出现的不同
/// `turn_id`。`turn_id` 与 `GET /threads/{id}/turns` 同源（items 分组）。
fn dropped_turn_count(stored: &StoredThread, kept_turn: TurnId) -> u32 {
    let mut seen = std::collections::BTreeSet::new();
    for item in &stored.items {
        if item.turn_id == kept_turn {
            continue;
        }
        seen.insert(item.turn_id);
    }
    u32::try_from(seen.len()).unwrap_or(u32::MAX)
}

/// 确定性的 item id：sha256 的前 16 字节。
///
/// 不用 `Uuid::now_v7`：并发重复请求必须落到同一个 `(thread_id, item_id)`，
/// 幂等性才有数据库层保证（AGENTS.md 第 4 条）。
fn deterministic_id(
    thread_id: ThreadId,
    run_id: RunId,
    kind: CompactionKind,
    role: &str,
    seed: &str,
) -> ItemId {
    let mut hasher = Sha256::new();
    hasher.update(thread_id.as_uuid().as_bytes());
    hasher.update(run_id.as_uuid().as_bytes());
    hasher.update(kind.strategy().as_bytes());
    hasher.update(role.as_bytes());
    hasher.update(seed.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    ItemId::from_uuid(Uuid::from_bytes(bytes))
}

/// 抽取式摘要：按原顺序保留用户与助手的可见文本片段。
fn summarize(messages: &[&Message]) -> String {
    let mut out = String::new();
    for message in messages {
        let text = normalize_whitespace(&message.content);
        if text.is_empty() {
            continue;
        }
        let snippet = truncate_chars(&text, MAX_SNIPPET_CHARS);
        let label = match message.role {
            Role::User => "用户",
            Role::Assistant => "助手",
            Role::Tool => "工具",
            Role::System => continue,
        };
        let line = format!("- {label}: {snippet}\n");
        if out.chars().count() + line.chars().count() > MAX_SUMMARY_CHARS {
            out.push_str(&format!(
                "- …（更早的 {} 条消息未展开）\n",
                messages.len().saturating_sub(out.lines().count())
            ));
            break;
        }
        out.push_str(&line);
    }
    out.trim_end().to_owned()
}

fn normalize_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(limit).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_ids_differ_by_role_and_kind() {
        let thread = ThreadId::now();
        let run = RunId::now();
        let a = deterministic_id(thread, run, CompactionKind::Summarize, "summary", "s");
        let b = deterministic_id(thread, run, CompactionKind::Summarize, "ledger", "s");
        let c = deterministic_id(thread, run, CompactionKind::Offload, "summary", "s");
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_eq!(
            a,
            deterministic_id(thread, run, CompactionKind::Summarize, "summary", "s"),
            "同样的输入必须得到同样的 id"
        );
    }

    #[test]
    fn summary_is_bounded_and_whitespace_normalized() {
        let messages: Vec<Message> = (0..100)
            .map(|index| Message::user(format!("  line {index}\n\n with   space ")))
            .collect();
        let refs: Vec<&Message> = messages.iter().collect();
        let text = summarize(&refs);
        assert!(text.chars().count() <= MAX_SUMMARY_CHARS + 64);
        assert!(text.starts_with("- 用户: line 0 with space"));
        assert!(text.lines().count() > 1, "多条消息应当各占一行");
    }
}
