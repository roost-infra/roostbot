//! 模型上下文投影（harness 侧）：把"线程里发生了什么"装配成"这一轮发给模型什么"。
//!
//! **为什么它不在 `roostbot-store`。** 投影是上下文经济学的判断——窗口多大、要不要粘性、
//! 哪些 item 类型不进上下文、会话级 system 头放哪、工具对怎么才算自洽。这些都是
//! harness 的判断，不是存储的职责；它也不会读写任何行。
//!
//! 放错位置的代价是可测量的：harness 自己的集成测试（`roostbot-agent/tests/tool_pairing.rs`、
//! `approval_resume.rs`）为了断言"下一回合模型看到什么"，不得不在 dev-dependencies 里
//! 引入 `roostbot-store`——于是一个纯函数测试被拖上 sqlx / postgres。搬过来之后那两个
//! 测试只依赖本 crate。
//!
//! 输入只有 [`roostbot_protocol::item::Item`]，输出只有 [`roostbot_agent::message::Message`]：
//! 两端都是契约层，所以本 crate 属于 H 面，只依赖 K 与 H。
//!
//! - [`project`]：items → 模型消息
//! - [`ProjectionPolicy`]：窗口策略

use std::collections::BTreeSet;

use roostbot_agent::message::{Message, Role, ToolCall, summary_message};

/// 投影窗口：读历史时默认取多少条 item。
///
/// 与 [`ProjectionPolicy::default`] 的 `max_messages`（2000）对齐并留 200 条余量：
/// 投影本来就会把更早的回合裁掉，读 5000 条再丢 3000 条是纯浪费（实测 32ms / 1.6MB）。
///
/// 它跟着策略走，所以和 [`ProjectionPolicy`] 放在一起：改了默认窗口，这里必须一起改。
pub const PROJECTION_WINDOW_ITEMS: usize = 2_200;
use roostbot_protocol::item::{Item, ItemKind, ItemStatus};

/// 模型上下文的窗口策略。
///
/// 两个上限**取先到者**，且只允许在 `user_message` 边界切：
/// 工具调用与它的结果属于同一个 turn，切在中间会让模型看到孤立的 tool 消息。
///
/// T8b 起默认是**粘性**的：窗口起点按 `sticky_block_turns` 个 turn 一块量化，
/// 同一块内起点不变，头每块才动一次（而不是每回合都动）。硬截断只是最后保险，
/// 长历史应当由上下文压缩处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectionPolicy {
    /// 最多保留最近多少个 turn（粘性模式下是"至少保留"，最多多留一块）。
    pub max_turns: usize,
    /// 最多保留最近多少条消息。
    pub max_messages: usize,
    /// 粘性裁剪：窗口起点按块量化，头每 `sticky_block_turns` 轮才动一次。
    ///
    /// `false` = 旧行为（精确保留最近 `max_turns` / `max_messages`，起点每回合
    /// 都可能前移）。保留这个开关是为了能回退与对拍。
    pub sticky: bool,
    /// 粘性模式的块大小（turn 数）。默认 25：300 回合里最多动 12 次头。
    pub sticky_block_turns: usize,
}

impl Default for ProjectionPolicy {
    fn default() -> Self {
        // 硬截断只是**最后保险**：引擎每步先跑上下文压缩（见
        // `roostbot-compaction`），正常路径下不会走到这里。上限从 200/400 放到
        // 1000/2000，是为了让长历史**交给压缩**，而不是每回合移动一次头部；
        // 真到 1000 turn 还被截断，说明压缩完全没生效，那时留 1000 轮也比留
        // 200 轮安全。
        Self {
            max_turns: 1_000,
            max_messages: 2_000,
            sticky: true,
            sticky_block_turns: 25,
        }
    }
}

/// 把 **按 position 升序** 的 items 投影成模型消息。
///
/// 调用方负责保证 items 的顺序（`ItemRepo::list_by_thread` / 内存实现都按
/// position 返回）；投影本身保持输入顺序。
///
/// 丢弃：`plan` / `approval_request` / `error`（不进入模型上下文）。
///
/// `reasoning` 是**有条件保留**：挂回同一步的 assistant，但最后只留给带
/// `tool_calls` 的那条。DeepSeek 思考模式要求"以工具结果结尾"的请求回传
/// `reasoning_content`（缺了整条 400），而纯文本回复带着它只是烧 token。
///
/// `provider_opaque` 同理是例外：它不显示给用户，但必须挂回紧邻的 assistant
/// 消息（Anthropic 工具循环要求回传 thinking 签名，见 ADR 0041）。
///
/// T8b 的头部不变量：
/// - 线程里**第一条** `system_message` 是会话级头部，投影时**置于最前**，
///   且不受窗口裁剪 / 摘要压缩影响（它永远在请求的第 0 条）；
/// - 之后追加的 `system_message`（技能清单变化）留在历史中的原位——这是
///   "追加而不是改写头部"，已经发出的前缀仍然可复用；
/// - 旧数据没有 `system_message` → 投影结果与以前逐字节一致（兼容）。
#[must_use]
pub fn project(items: &[Item], policy: &ProjectionPolicy) -> Vec<Message> {
    // 会话级 system：按传入顺序的第一条 `system_message`。它可能写在线程
    // 中途（老线程第一次装配技能清单），所以不能假设它在数组首位。
    let session_system = items.iter().find_map(|item| match &item.kind {
        ItemKind::SystemMessage { text } => Some((item.id, text.clone())),
        _ => None,
    });

    let mut messages = Vec::with_capacity(items.len());
    // 推理正文先攒着，挂到**紧接着的那条 assistant** 上；回合收尾时再把
    // 没有 `tool_calls` 的去掉（provider 只校验工具续跑那条，留着纯属浪费 token）。
    let mut pending_reasoning: Option<String> = None;
    // 本轮**当前模型步**的推理正文。与 `pending_reasoning` 的差别只有一点：
    // 它在被第一条 assistant 取走之后仍然留在这里，好让同一步的**其余**工具调用
    // （一次响应里 `c1` / `c2` 会被拆成两条 assistant）也能补上。换步时由
    // `Reasoning` 覆盖、换轮时由 `UserMessage` 清空。
    let mut step_reasoning: Option<String> = None;
    // 当前 turn 的第一条消息下标；`tool_call` 只并入**本 turn** 的 assistant。
    // 前导 system 之后才是第一条 user，所以初值取 system 的数量。
    let mut turn_start = 0;

    // 配对自洽的兜底：本段历史里**已经有结果**的 `call_id`。
    //
    // 一个 `ToolCall` 只有在能找到对应 `ToolResult` 时才允许进上下文。旧数据里
    // 被取消/中断的回合可能只留下 `ToolCallStarted`（一条没有结果的 `ToolCall`），
    // 投影出 `assistant.tool_calls` 后面没有 tool 消息的形状，OpenAI 兼容接口
    // 会直接 400：`An assistant message with 'tool_calls' must be followed by
    // tool messages responding to each tool_call_id`。
    //
    // 新数据由引擎在取消收尾时补合成结果（见 `Engine::synthesize_cancelled_result`），
    // 这里的跳过只服务于**上线前写坏的**历史。
    let answered: BTreeSet<&str> = items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::ToolResult { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();

    if let Some((_, text)) = &session_system {
        messages.push(Message::system(text.clone()));
        turn_start = messages.len();
    }

    for item in items {
        // 会话级头部已经放到最前，这里跳过它，避免出现两次。
        if session_system
            .as_ref()
            .is_some_and(|(id, _)| *id == item.id)
        {
            continue;
        }
        match &item.kind {
            ItemKind::SystemMessage { text } => {
                // 追加到历史里的提示更新：留在它在历史中的位置（in-history
                // append）。它不重置 `turn_start`（不是 user 边界）。
                messages.push(Message::system(text.clone()));
            }
            // 图片只带**引用**进消息（path/description）；data URL 由 API 在
            // 真正发请求前解析，并且只解析最近 N 张（见 api 的 `images` 模块）。
            // 投影层不做 IO：这里是纯函数，读文件失败不该让历史投影失败。
            ItemKind::UserMessage { text, images } => {
                let images = images
                    .iter()
                    .map(|image| {
                        roostbot_agent::message::MessageImage::unresolved(
                            image.media_type.clone(),
                            image.path.clone(),
                            image.description.clone(),
                        )
                    })
                    .collect();
                messages.push(Message::user_with_images(text.clone(), images));
                turn_start = messages.len();
                // 推理只属于**同一个 turn 的同一步**：上一轮要是只留下推理
                // （半途被取消 / 模型报错，assistant 没落 Completed），到这里
                // 必须作废，否则会被挂到下一轮某条带 `tool_calls` 的 assistant
                // 上——回传的是别人的推理。
                pending_reasoning = None;
                step_reasoning = None;
            }
            // 只有完成的回复进上下文：started 的快照是空串（正文还在流）。
            ItemKind::Reasoning { text } => {
                // 不单独成消息：它是**同一步**的 assistant 回合的一部分。
                // 新的一条 `Reasoning` 就是新的一步（引擎每步先发推理），所以
                // 这里**覆盖**而不是追加。
                if !text.is_empty() {
                    pending_reasoning = Some(text.clone());
                    step_reasoning = Some(text.clone());
                }
            }
            ItemKind::AgentMessage { text } if item.status == ItemStatus::Completed => {
                let mut message = Message::assistant(text.clone(), Vec::new());
                if let Some(reasoning) = pending_reasoning.take() {
                    message = message.with_reasoning(reasoning);
                }
                messages.push(message);
            }
            // provider 不透明内容属于紧邻的 assistant 回合：有文本就挂到那条
            // 消息上；没有文本（模型只想了再调工具）就先建一条空 assistant，
            // 后续 `ToolCall` 会按既有合并规则并进来。
            //
            // 不重置 `turn_start`：它不是 user 边界。
            ItemKind::ProviderOpaque { blocks } => {
                if let Some(message) = messages
                    .last_mut()
                    .filter(|message| message.role == Role::Assistant)
                {
                    message.opaque.extend(blocks.iter().cloned());
                } else {
                    messages.push(
                        Message::assistant(String::new(), Vec::new())
                            .with_opaque(blocks.clone()),
                    );
                }
            }
            ItemKind::ToolCall {
                call_id,
                name,
                args,
            } => {
                // 悬挂调用：没有结果就不产出（不产出空 assistant，也绝不产出
                // 没有 tool 消息跟着的 tool_calls）。
                if !answered.contains(call_id.as_str()) {
                    continue;
                }
                let call = ToolCall {
                    id: call_id.clone(),
                    name: name.clone(),
                    args: args.clone(),
                };
                let merge_into_current_turn = messages.len() > turn_start
                    && messages.last().is_some_and(|message: &Message| {
                        message.role == Role::Assistant && message.tool_calls.is_empty()
                    });
                if merge_into_current_turn {
                    // 模型同一次响应里既说了话又调了工具：合成一条 assistant 消息。
                    // 正常情况下这条 assistant 已经在上面 `AgentMessage` 分支里
                    // 拿走 `pending_reasoning` 了；这里再补一次是为了对齐引擎的
                    // 续跑合并路径（`Engine::run_resume_calls`），免得某种 item
                    // 顺序下推理悬空、最后被剥掉，回放时变成"缺 reasoning_content"。
                    if let Some(message) = messages.last_mut() {
                        message.tool_calls.push(call);
                        if message.reasoning.is_none()
                            && let Some(reasoning) = pending_reasoning.take()
                        {
                            message.reasoning = Some(reasoning);
                        }
                    }
                } else {
                    let mut message = Message::assistant(String::new(), vec![call]);
                    if let Some(reasoning) = pending_reasoning.take() {
                        message = message.with_reasoning(reasoning);
                    } else if let Some(reasoning) = step_reasoning.clone().filter(|step| {
                        // 同一步的第二次及以后的调用：一次响应里的 `c1` / `c2`
                        // 会被拆成两条 assistant（item 顺序是
                        // `ToolCall(c1) / ToolResult(c1) / ToolCall(c2) / ...`），
                        // 而推理已经被 `c1` 那条 `take` 走了。provider 要求**每
                        // 一条**带 `tool_calls` 的 assistant 都回传
                        // `reasoning_content`，所以这里要给 `c2` 补一份。
                        //
                        // 这里有个**没法从 item 流里消除的歧义**：上面这段顺序
                        // 与"下一步没产生推理、又直接调了一次工具"逐字节相同
                        // （两者之间没有任何标记能区分），所以只能选一个方向。
                        // 选"补上"：少字段是 400（功能坏掉），多字段只是把一个
                        // 字段重复一遍（DeepSeek 不校验内容）。思考模式的模型每
                        // 步都会先发 `Reasoning`，真走到这个分支的绝大多数情况
                        // 就是同一步的并行调用。
                        //
                        // `holds_step_reasoning` 挡的是另一种情形：更早那条带
                        // `tool_calls` 的 assistant 拿着的已经是**别的**推理
                        // （换步但 `pending_reasoning` 为空），这时不补。
                        holds_step_reasoning(&messages, step)
                    }) {
                        message = message.with_reasoning(reasoning);
                    }
                    messages.push(message);
                }
            }
            ItemKind::ToolResult {
                call_id,
                ok,
                preview,
                ..
            } => {
                // 协议里只保存 preview（完整内容在 transcript）；失败保留 ERROR 前缀，
                // 与引擎回给模型的形状一致。
                let content = if *ok {
                    preview.clone()
                } else {
                    format!("ERROR: {preview}")
                };
                messages.push(Message::tool_result(call_id.clone(), content));
            }
            // 压缩摘要 = 持久的**历史边界**：它之前的老消息不再回放，摘要
            // 成为上下文的第一条消息，但**保留摘要所属回合的最后一条
            // user 消息及其之后的内容**（用户这次问的是什么、已经做到哪一步，
            // 不能一起被摘要吃掉）。
            //
            // 下一轮投影因此与压缩当时的内存状态一致：`[摘要] + 当前回合原文`。
            // 摘要消息由 `summary_message` 统一包装，包装前缀只有一份实现，
            // 线上与回放的字节因此相同（前缀缓存的前提）。
            ItemKind::Summary { text } => {
                // 会话级 system 在头部、**不是**被压缩的历史，必须原样保留：
                // 压缩只替换它之后的历史（与线上 `CompressionHook` 跳过前导
                // system 的口径一致）。否则摘要会让请求第 0 条从 system 变成
                // 摘要，头部前缀整段失效。
                let leading = messages
                    .iter()
                    .take_while(|message| message.role == Role::System)
                    .count();
                let keep_from = messages
                    .iter()
                    .rposition(|message| message.role == Role::User)
                    .unwrap_or(leading)
                    .max(leading);
                let mut next = Vec::with_capacity(messages.len().saturating_sub(keep_from) + 2);
                next.extend(messages[..leading].iter().cloned());
                next.push(summary_message(text.clone()));
                next.extend(messages.into_iter().skip(keep_from));
                messages = next;
                // 摘要之后、下一条 user 之前的内容属于被压缩的那个回合。
                turn_start = leading + 1;
            }
            // 未完成的回复与以下类型都不进模型上下文。
            ItemKind::AgentMessage { .. }
            | ItemKind::Plan { .. }
            | ItemKind::ApprovalRequest { .. }
            // 交棒命令的输出是 UI 事实（`command_output`）；工具结果已经以
            // `tool_result` 进过上下文，再注入一次会让同一条命令出现两遍。
            | ItemKind::CommandOutput { .. }
            // 制品事件（图表标注等）是 UI 事实；数据本身已在专用表里，
            // 模型上下文不需要再看到一份。
            | ItemKind::Artifact { .. }
            // 子代理的完成通知是父线程的 UI/审计事实；子代理的结论已经由
            // `wait_agent` 的 tool 结果进过上下文，再注入一次会重复。
            | ItemKind::SubAgentResult { .. }
            // 压缩账本是 UI 事实：tokens 与 dropped_turns 已经在摘要本身里体现，
            // 模型不需要看到"我被压缩了几次"。
            | ItemKind::Compaction { .. }
            // series 边界是**观测/归因事实**（前缀缓存为什么掉命中），不是
            // 对话内容；进上下文只会平白改写前缀。
            | ItemKind::SeriesMarker { .. }
            | ItemKind::Error { .. } => {}
        }
    }

    // 思考模式的校验只针对"带 `tool_calls`、后面跟着工具结果"的 assistant；
    // 其余消息保留 reasoning 纯属烧 token，这里统一剥掉。
    for message in &mut messages {
        if message.role != Role::Assistant || message.tool_calls.is_empty() {
            message.reasoning = None;
        }
    }
    trim_to_window(messages, policy)
}

/// 窗口里"最近那条带 `tool_calls` 的 assistant"是不是正好拿着这段推理。
///
/// 反向只跳过 `tool` 消息（同一步工具调用的结果）：越过它就不是同一步了，
/// `user`（换轮）、`assistant`（换步）或任何别的角色都判否。所以它天然不会
/// 跨 `user` 边界。
///
/// 注意它**不能**区分"同一步的第二个调用"和"下一步的调用"——这两者在 item 流
/// 里完全同形，见调用处的说明。
fn holds_step_reasoning(messages: &[Message], step: &str) -> bool {
    for message in messages.iter().rev() {
        match message.role {
            Role::Tool => {}
            Role::Assistant => {
                return !message.tool_calls.is_empty()
                    && message.reasoning.as_deref() == Some(step);
            }
            _ => return false,
        }
    }
    false
}

/// 在 `user_message` 边界上裁掉过老的 turn。
///
/// 规则：
/// - 最后一个 turn 永远保留（即使它自己超过 `max_messages`，也不能切碎工具对）；
/// - 向前扩展时同时检查两个上限，任一超限就停（"取先到者"）；
/// - 没有 user 消息（理论上不该发生）时不裁，避免切出无主消息。
/// - 前导 `system` 消息**永远保留**：它是会话级头部，裁剪只能动它之后的尾部。
///
/// 粘性（`policy.sticky`）时窗口起点按 `sticky_block_turns` 个 turn 一块量化：
/// 起点向下取整到块边界，同一块内不变，所以头每块才动一次。代价是窗口最多
/// 比 `max_turns` 多留一块——这是"用一点窗口换头部稳定"的刻意选择：硬截断
/// 只是最后保险，长历史应当先被压缩处理。
///
/// `sticky = false` 保留旧行为：精确从最后一轮向前扩，两个上限取先到者。
fn trim_to_window(mut messages: Vec<Message>, policy: &ProjectionPolicy) -> Vec<Message> {
    // 前导 system 不属于"历史窗口"，永远保留，也不计入 max_messages。
    let leading_system = messages
        .iter()
        .take_while(|message| message.role == Role::System)
        .count();
    let boundaries: Vec<usize> = messages
        .iter()
        .enumerate()
        .skip(leading_system)
        .filter(|(_, message)| message.role == Role::User)
        .map(|(index, _)| index)
        .collect();

    let Some(&last) = boundaries.last() else {
        return messages;
    };

    let start = if policy.sticky {
        let total = boundaries.len();
        let keep = total.min(policy.max_turns.max(1));
        let block = policy.sticky_block_turns.max(1);
        // 至少保留最近 `max_turns` 轮；起点向下贴到块边界，因此同一块内不动。
        let mut first = (total - keep) / block * block;
        // `max_messages` 是硬约束：仍然超限时按**整块**前移（不是逐轮）。
        while first + 1 < total && messages.len() - boundaries[first] > policy.max_messages {
            first = (first + block).min(total - 1);
        }
        boundaries[first]
    } else {
        // 旧行为：从最后一轮向前逐轮扩，任一上限超限就停（"取先到者"）。
        let mut start = last;
        let mut turns = 1usize;
        for &boundary in boundaries[..boundaries.len() - 1].iter().rev() {
            let next_turns = turns + 1;
            let next_len = messages.len() - boundary;
            if next_turns > policy.max_turns || next_len > policy.max_messages {
                break;
            }
            start = boundary;
            turns = next_turns;
        }
        start
    };

    if start <= leading_system {
        // 没有可裁的历史（窗口从头开始），保持原样。
        return messages;
    }
    let tail = messages.split_off(start);
    messages.truncate(leading_system);
    messages.extend(tail);
    messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_core::TurnId;
    use roostbot_protocol::item::ItemId;
    use roostbot_protocol::{PlanStep, PlanStepStatus};

    fn item(turn_id: TurnId, kind: ItemKind) -> Item {
        Item {
            seq: Some(0),
            id: ItemId::now(),
            turn_id,
            status: ItemStatus::Completed,
            kind,
        }
    }

    fn user(turn_id: TurnId, text: &str) -> Item {
        item(
            turn_id,
            ItemKind::UserMessage {
                text: text.into(),
                images: Vec::new(),
            },
        )
    }

    fn assistant(turn_id: TurnId, text: &str) -> Item {
        item(turn_id, ItemKind::AgentMessage { text: text.into() })
    }

    fn reasoning(turn_id: TurnId, text: &str) -> Item {
        item(turn_id, ItemKind::Reasoning { text: text.into() })
    }

    fn tool_call(turn_id: TurnId, call_id: &str) -> Item {
        item(
            turn_id,
            ItemKind::ToolCall {
                call_id: call_id.into(),
                name: "search".into(),
                args: serde_json::json!({ "q": "x" }),
            },
        )
    }

    fn tool_result(turn_id: TurnId, call_id: &str, ok: bool) -> Item {
        item(
            turn_id,
            ItemKind::ToolResult {
                call_id: call_id.into(),
                ok,
                preview: "3 条".into(),
                artifact: None,
            },
        )
    }

    fn text_of(message: &Message) -> &str {
        &message.content
    }

    // ------------------------------------------------------- 历史投影

    /// 推理挂在**同一步的 assistant** 上，且只保留给"带 tool_calls"的消息。
    ///
    /// 背景：DeepSeek 思考模式要求"以工具结果结尾"的请求回传 `reasoning_content`；
    /// 纯文本回复不需要，留着只会烧 token。
    #[test]
    fn projection_restores_reasoning_only_for_tool_call_messages() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "查一下"),
            reasoning(turn_id, "先看行情"),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
            reasoning(turn_id, "再总结"),
            assistant(turn_id, "查到了"),
        ];

        let messages = project(&items, &ProjectionPolicy::default());
        let assistant_with_tools = messages
            .iter()
            .find(|m| m.role == Role::Assistant && !m.tool_calls.is_empty())
            .expect("有工具调用的 assistant");
        assert_eq!(
            assistant_with_tools.reasoning.as_deref(),
            Some("先看行情"),
            "工具续跑的那条必须带 reasoning"
        );

        let plain = messages
            .iter()
            .find(|m| m.role == Role::Assistant && m.tool_calls.is_empty())
            .expect("纯文本 assistant");
        assert_eq!(plain.reasoning, None, "纯文本回复不该带 reasoning");
    }

    /// 一次响应里的**多个**工具调用，全部都要带上同一步的推理。
    ///
    /// item 顺序是 `Reasoning(R) / ToolCall(c1) / ToolResult(c1) / ToolCall(c2) /
    /// ToolResult(c2)`（见 `roostbot-wire` 的事件映射），投影会把它们拆成两条
    /// assistant；推理被 `c1` 那条取走之后，`c2` 那条不能是空的——provider 要求
    /// **每一条**带 `tool_calls` 的 assistant 都有 `reasoning_content`。
    #[test]
    fn projection_gives_every_parallel_call_the_step_reasoning() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "查两个"),
            reasoning(turn_id, "先看行情"),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
            tool_call(turn_id, "c2"),
            tool_result(turn_id, "c2", true),
        ];

        let messages = project(&items, &ProjectionPolicy::default());
        let with_tools: Vec<_> = messages
            .iter()
            .filter(|m| m.role == Role::Assistant && !m.tool_calls.is_empty())
            .collect();
        assert_eq!(with_tools.len(), 2, "并行调用仍拆成两条 assistant");
        for message in with_tools {
            assert_eq!(
                message.reasoning.as_deref(),
                Some("先看行情"),
                "同一步的每个调用都要带本步推理，否则工具续跑时整条请求 400"
            );
        }
    }

    /// 换步之后要用**新的**推理，不能沿用上一步的。
    ///
    /// 与上面那个测试在 item 流里几乎一样，区别只在两步之间多了一条新的
    /// `Reasoning`——它标记换步，上一段的推理到此为止。
    #[test]
    fn projection_uses_the_new_step_reasoning() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "查两个"),
            reasoning(turn_id, "先看行情"),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
            reasoning(turn_id, "再看看资金面"),
            tool_call(turn_id, "c2"),
            tool_result(turn_id, "c2", true),
        ];

        let messages = project(&items, &ProjectionPolicy::default());
        let with_tools: Vec<_> = messages
            .iter()
            .filter(|m| m.role == Role::Assistant && !m.tool_calls.is_empty())
            .collect();
        assert_eq!(with_tools.len(), 2);
        assert_eq!(with_tools[0].reasoning.as_deref(), Some("先看行情"));
        assert_eq!(
            with_tools[1].reasoning.as_deref(),
            Some("再看看资金面"),
            "换步之后要用新的推理，不能沿用上一步的"
        );
    }

    /// 兜底方向的钉子：两步之间**没有**新的 `Reasoning` 时（模型这一步没想），
    /// 同形的 item 流无法与"同一步的并行调用"区分，这里**故意**补上上一步的
    /// 推理。
    ///
    /// 想清楚再改：去掉这一条会让并行调用的第二个 assistant 缺
    /// `reasoning_content` → 整条请求 400。多带一个字段没有任何 provider 会拒绝。
    #[test]
    fn projection_backfills_reasoning_when_a_later_tool_step_has_none() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "查两个"),
            reasoning(turn_id, "先看行情"),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
            // 第二步没有 Reasoning：与并行调用在 item 流里同形。
            tool_call(turn_id, "c2"),
            tool_result(turn_id, "c2", true),
        ];

        let messages = project(&items, &ProjectionPolicy::default());
        let with_tools: Vec<_> = messages
            .iter()
            .filter(|m| m.role == Role::Assistant && !m.tool_calls.is_empty())
            .collect();
        assert_eq!(with_tools.len(), 2);
        assert_eq!(with_tools[0].reasoning.as_deref(), Some("先看行情"));
        assert_eq!(
            with_tools[1].reasoning.as_deref(),
            Some("先看行情"),
            "缺字段会 400，多字段不会；拿不准时补上"
        );
    }

    /// 跨轮不补：`user` 是硬边界，即使上一条带 `tool_calls` 的 assistant 仍在
    /// 窗口里，也不把它的推理挂到新轮的 assistant 上。
    #[test]
    fn projection_never_backfills_across_a_user_boundary() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "第一个问题"),
            reasoning(turn_id, "第一轮的推理"),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
            user(turn_id, "第二个问题"),
            tool_call(turn_id, "c2"),
            tool_result(turn_id, "c2", true),
        ];

        let messages = project(&items, &ProjectionPolicy::default());
        let with_tools: Vec<_> = messages
            .iter()
            .filter(|m| m.role == Role::Assistant && !m.tool_calls.is_empty())
            .collect();
        assert_eq!(with_tools.len(), 2);
        assert_eq!(with_tools[1].tool_calls[0].id, "c2");
        assert_eq!(
            with_tools[1].reasoning, None,
            "上一个回合的推理不能跨 user 边界续用"
        );
    }

    /// 上一轮"只留下推理"（半途取消 / 模型报错，assistant 没落 Completed）时，
    /// 这条推理**不能**被下一轮的 assistant 捡走。
    ///
    /// 判据是 user 边界：推理只属于同一个 turn 的同一步。
    #[test]
    fn projection_does_not_carry_reasoning_across_turns() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "第一个问题"),
            reasoning(turn_id, "想了个开头就被打断了"),
            // 这里本该有 assistant，但那一轮被取消，没落 Completed。
            user(turn_id, "第二个问题"),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
        ];

        let messages = project(&items, &ProjectionPolicy::default());
        let assistant_with_tools = messages
            .iter()
            .find(|m| m.role == Role::Assistant && !m.tool_calls.is_empty())
            .expect("有工具调用的 assistant");
        assert_eq!(
            assistant_with_tools.reasoning, None,
            "上一轮的推理不能挂到这一轮的工具续跑消息上"
        );
    }

    #[test]
    fn projection_keeps_tool_pairs() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "查一下"),
            assistant(turn_id, "我来查"),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
            assistant(turn_id, "查到了"),
        ];

        let messages = project(&items, &ProjectionPolicy::default());

        assert_eq!(messages.len(), 4, "文本 + tool_call 合成一条 assistant");
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(text_of(&messages[0]), "查一下");

        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(text_of(&messages[1]), "我来查");
        assert_eq!(messages[1].tool_calls.len(), 1);
        assert_eq!(messages[1].tool_calls[0].id, "c1");

        assert_eq!(messages[2].role, Role::Tool);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(text_of(&messages[2]), "3 条");

        assert_eq!(messages[3].role, Role::Assistant);
        assert_eq!(text_of(&messages[3]), "查到了");
    }

    /// provider 不透明内容（thinking 签名）必须挂回 assistant 消息：
    /// 工具循环续跑时下一轮请求要靠它，但用户可见正文不能变。
    #[test]
    fn projection_reattaches_provider_opaque_content_to_the_assistant() {
        let turn_id = TurnId::now();
        let blocks = vec![roostbot_core::ProviderOpaqueBlock::Thinking {
            index: 0,
            thinking: "先看盘口".into(),
            signature: Some("sig-1".into()),
        }];
        let items = vec![
            user(turn_id, "查一下"),
            assistant(turn_id, "我来查"),
            item(
                turn_id,
                ItemKind::ProviderOpaque {
                    blocks: blocks.clone(),
                },
            ),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
        ];

        let messages = project(&items, &ProjectionPolicy::default());

        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(text_of(&messages[1]), "我来查", "正文不受不透明内容影响");
        assert_eq!(messages[1].tool_calls[0].id, "c1");
        assert_eq!(messages[1].opaque, blocks, "签名块要原样保留");

        // 模型只思考、只调工具（没有文本）时也要有一条可挂载的 assistant。
        let items = vec![
            user(turn_id, "查一下"),
            item(
                turn_id,
                ItemKind::ProviderOpaque {
                    blocks: blocks.clone(),
                },
            ),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
        ];
        let messages = project(&items, &ProjectionPolicy::default());
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(text_of(&messages[1]), "");
        assert_eq!(messages[1].opaque, blocks);
        assert_eq!(messages[1].tool_calls[0].id, "c1");
    }

    /// 同一步里"先推理、再 thinking 签名、再调工具"（引擎的事件顺序就是这样：
    /// `Reasoning` → `ProviderOpaque` → `ToolCallStarted`）时，推理不能被那条
    /// 由 `ProviderOpaque` 提前建出来的空 assistant 挡住而丢掉。
    ///
    /// 丢了的后果不是少显示一段文字，而是工具续跑时这条 assistant 缺
    /// `reasoning_content` → 整条请求 400。
    #[test]
    fn projection_keeps_reasoning_when_opaque_content_precedes_the_tool_call() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "查一下"),
            reasoning(turn_id, "先看盘口"),
            item(
                turn_id,
                ItemKind::ProviderOpaque {
                    blocks: vec![roostbot_core::ProviderOpaqueBlock::Thinking {
                        index: 0,
                        thinking: "先看盘口".into(),
                        signature: Some("sig-1".into()),
                    }],
                },
            ),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
        ];

        let messages = project(&items, &ProjectionPolicy::default());

        let assistant_with_tools = messages
            .iter()
            .find(|message| message.role == Role::Assistant && !message.tool_calls.is_empty())
            .expect("有工具调用的 assistant");
        assert_eq!(assistant_with_tools.tool_calls[0].id, "c1");
        assert_eq!(
            assistant_with_tools.reasoning.as_deref(),
            Some("先看盘口"),
            "推理被 ProviderOpaque 建出来的空 assistant 吞掉了"
        );
        assert_eq!(assistant_with_tools.opaque.len(), 1, "签名块也要在");
        // 不能因此多出一条 assistant（前缀会变，缓存与回放都对不上）。
        assert_eq!(
            messages
                .iter()
                .filter(|message| message.role == Role::Assistant)
                .count(),
            1
        );
    }

    #[test]
    fn projection_synthesizes_assistant_when_tool_call_has_no_text() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "查一下"),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", false),
        ];

        let messages = project(&items, &ProjectionPolicy::default());

        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(text_of(&messages[1]), "");
        assert_eq!(messages[1].tool_calls[0].id, "c1");
        assert_eq!(messages[2].role, Role::Tool);
        assert!(
            text_of(&messages[2]).starts_with("ERROR: "),
            "失败的工具结果要带 ERROR 前缀"
        );
    }

    /// `plan` / `approval_request` / `error` 一律丢弃；`reasoning` 是
    /// **有条件保留**（只给带 `tool_calls` 的 assistant，见下面
    /// `projection_restores_reasoning_only_for_tool_call_messages`），
    /// 纯文本回复上的推理仍然被剥掉。
    #[test]
    fn projection_drops_reasoning_and_plan() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "做个计划"),
            item(
                turn_id,
                ItemKind::Reasoning {
                    text: "思考…".into(),
                },
            ),
            item(
                turn_id,
                ItemKind::Plan {
                    steps: vec![PlanStep {
                        step: "第一步".into(),
                        status: PlanStepStatus::Pending,
                    }],
                },
            ),
            item(
                turn_id,
                ItemKind::ApprovalRequest {
                    kind: roostbot_core::ActionKind::ToolApproval,
                    reason: "要下单".into(),
                    action: "place_order".into(),
                    payload: serde_json::json!({}),
                    decision: None,
                    message: None,
                    tool_call_id: None,
                },
            ),
            item(
                turn_id,
                ItemKind::Error {
                    message: "boom".into(),
                },
            ),
            assistant(turn_id, "计划如下"),
        ];

        let messages = project(&items, &ProjectionPolicy::default());

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(text_of(&messages[1]), "计划如下");
    }

    #[test]
    fn projection_cuts_at_user_boundary() {
        // 每轮 4 条消息：user / tool_call(并入 assistant) / tool_result / assistant。
        // 构造 30 轮，窄策略（20 轮）只应保留最近 20 轮 = 80 条消息。
        // 注意：默认策略是粘性 1000 轮 / 2000 条（压缩先跑，硬截断只是保险），
        // 所以这里显式传一个窄策略，并关掉粘性——这个测试守的是**旧精确行为**
        // （`sticky = false`），粘性行为另有专门测试。
        let twenty_turns = ProjectionPolicy {
            max_turns: 20,
            max_messages: 100,
            sticky: false,
            sticky_block_turns: 25,
        };
        let mut items = Vec::new();
        for index in 0..30 {
            let turn_id = TurnId::now();
            let call_id = format!("c{index}");
            items.push(user(turn_id, &format!("问{index}")));
            items.push(tool_call(turn_id, &call_id));
            items.push(tool_result(turn_id, &call_id, true));
            items.push(assistant(turn_id, &format!("答{index}")));
        }

        let messages = project(&items, &twenty_turns);
        assert_eq!(messages.len(), 80, "20 轮 × 4 条");
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(text_of(&messages[0]), "问10", "从第 10 轮开始保留 20 轮");
        assert_eq!(messages.last().unwrap().role, Role::Assistant);
        // 工具对不能被切散：每个 tool 消息前面必须出现过对应的 call_id。
        let mut seen_calls = std::collections::HashSet::new();
        for message in &messages {
            if message.role == Role::Assistant {
                seen_calls.extend(message.tool_calls.iter().map(|call| call.id.clone()));
            }
            if message.role == Role::Tool {
                let call_id = message
                    .tool_call_id
                    .clone()
                    .expect("tool 消息必须带 call_id");
                assert!(
                    seen_calls.contains(&call_id),
                    "被保留的 tool 消息缺少对应调用"
                );
            }
        }

        // 消息上限先到：10 条只够 2 轮，仍然从 user 边界开始。
        let narrow = ProjectionPolicy {
            max_turns: 100,
            max_messages: 10,
            sticky: false,
            sticky_block_turns: 25,
        };
        let messages = project(&items, &narrow);
        assert_eq!(messages.len(), 8);
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(text_of(&messages[0]), "问28");
    }

    #[test]
    fn projection_default_is_a_last_resort_not_a_hard_cut() {
        let policy = ProjectionPolicy::default();
        assert_eq!(policy.max_turns, 1_000);
        assert_eq!(policy.max_messages, 2_000);
        assert!(policy.sticky, "默认必须粘性：头每块才动一次");
        assert_eq!(policy.sticky_block_turns, 25);
        // 30 轮的对话落在默认窗口内，因此一条都不该被硬截断。
        let items: Vec<Item> = (0..30)
            .flat_map(|index| {
                let turn_id = TurnId::now();
                vec![
                    user(turn_id, &format!("问{index}")),
                    assistant(turn_id, &format!("答{index}")),
                ]
            })
            .collect();
        let messages = project(&items, &policy);
        assert_eq!(messages.len(), 60);
    }

    #[test]
    fn projection_summary_replaces_old_history_but_keeps_current_turn() {
        let old_turn = TurnId::now();
        let current_turn = TurnId::now();
        let mut items = vec![
            user(old_turn, "第一轮的问题"),
            assistant(old_turn, "第一轮的回答"),
            user(current_turn, "第二轮的问题"),
            assistant(current_turn, "第二轮的回答"),
            item(
                current_turn,
                ItemKind::Summary {
                    text: "第一轮聊了什么".into(),
                },
            ),
            // 压缩之后同一个回合里继续产生的 item。
            item(
                current_turn,
                ItemKind::Reasoning {
                    text: "压缩后继续思考".into(),
                },
            ),
            assistant(current_turn, "第二轮的最后回答"),
            user(current_turn, "第三轮的问题"),
        ];
        // 给最后一条 user 之后的回答也补上，避免"最后一轮只有 user"。
        items.push(assistant(current_turn, "第三轮的回答"));

        let messages = project(&items, &ProjectionPolicy::default());

        assert_eq!(messages[0].role, Role::User);
        assert!(
            messages[0]
                .content
                .starts_with(roostbot_agent::SUMMARY_PREFIX)
        );
        assert!(messages[0].content.contains("第一轮聊了什么"));
        // 摘要之前的整个第一轮被替换掉；摘要所属回合的 user 及其之后原样保留。
        assert_eq!(text_of(&messages[1]), "第二轮的问题");
        assert_eq!(text_of(&messages[2]), "第二轮的回答");
        assert_eq!(text_of(&messages[3]), "第二轮的最后回答");
        assert_eq!(text_of(&messages[4]), "第三轮的问题");
        assert_eq!(text_of(&messages[5]), "第三轮的回答");
        assert!(
            messages
                .iter()
                .all(|message| message.content != "第一轮的问题"),
            "摘要之前的历史不能再次进入上下文"
        );
    }

    #[test]
    fn projection_never_starts_with_orphan_tool_message() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "第一轮"),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
            assistant(turn_id, "好了"),
            user(turn_id, "第二轮"),
            assistant(turn_id, "嗯"),
        ];
        let policy = ProjectionPolicy {
            max_turns: 1,
            max_messages: 100,
            // 这个测试守的是"只保留最后一轮"的旧精确语义。
            sticky: false,
            sticky_block_turns: 25,
        };
        let messages = project(&items, &policy);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(text_of(&messages[0]), "第二轮");
    }

    // ------------------------------------------------- T8b：头部不变量

    fn system_message(turn_id: TurnId, text: &str) -> Item {
        item(turn_id, ItemKind::SystemMessage { text: text.into() })
    }

    /// 一条 turn 的两个 item（user + assistant），用于 300 回合模拟。
    fn turn_items(index: u32) -> Vec<Item> {
        let turn_id = TurnId::now();
        vec![
            user(turn_id, &format!("问{index}")),
            assistant(turn_id, &format!("答{index}")),
        ]
    }

    /// 会话级 system 必须置于最前、且只出现一次（即使是写在线程中途的）。
    #[test]
    fn session_system_is_hoisted_to_front_and_appears_once() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "第一轮"),
            assistant(turn_id, "第一轮回答"),
            // 老线程第一次装配技能清单：写点在线程中途，但它是会话级头部。
            system_message(turn_id, "会话级系统提示"),
            user(turn_id, "第二轮"),
            assistant(turn_id, "第二轮回答"),
        ];

        let messages = project(&items, &ProjectionPolicy::default());
        assert_eq!(messages[0].role, Role::System);
        assert_eq!(text_of(&messages[0]), "会话级系统提示");
        assert_eq!(
            messages
                .iter()
                .filter(|message| message.role == Role::System)
                .count(),
            1,
            "会话级 system 只能出现一次"
        );
        // 其它对话顺序不变。
        assert_eq!(text_of(&messages[1]), "第一轮");
        assert_eq!(text_of(&messages[2]), "第一轮回答");
        assert_eq!(text_of(&messages[3]), "第二轮");
    }

    /// 之后追加的提示更新留在历史原位——这是"追加而不是改写头部"的核心断言：
    /// 同一线程第 2 回合的 request 前缀 = 第 1 回合 request 的全部消息。
    #[test]
    fn appended_system_message_keeps_history_position_and_prefix() {
        let one = TurnId::now();
        let two = TurnId::now();
        let mut items = vec![
            system_message(one, "会话级系统提示"),
            user(one, "第一轮"),
            assistant(one, "第一轮回答"),
        ];
        let first_turn: Vec<Message> = project(&items, &ProjectionPolicy::default());
        assert_eq!(first_turn[0].role, Role::System);

        // 技能清单变化：追加一条 in-history system，再继续第二轮。
        items.push(system_message(two, "更新后的技能清单"));
        items.push(user(two, "第二轮"));
        items.push(assistant(two, "第二轮回答"));

        let second_turn = project(&items, &ProjectionPolicy::default());
        assert_eq!(second_turn[0].role, Role::System);
        assert_eq!(text_of(&second_turn[0]), "会话级系统提示");
        assert_eq!(
            second_turn[3].role,
            Role::System,
            "追加的提示必须在历史中的原位"
        );
        assert_eq!(text_of(&second_turn[3]), "更新后的技能清单");
        assert!(
            second_turn.len() > first_turn.len()
                && first_turn
                    .iter()
                    .zip(second_turn.iter())
                    .all(|(a, b)| a.role == b.role && a.content == b.content),
            "第二回合的请求必须以第一回合为前缀"
        );
    }

    /// 兼容：旧数据（没有 `system_message`）的投影与以前完全一样。
    #[test]
    fn legacy_items_without_system_message_project_unchanged() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "问"),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
            assistant(turn_id, "答"),
        ];
        let messages = project(&items, &ProjectionPolicy::default());
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].role, Role::User);
        assert!(messages.iter().all(|message| message.role != Role::System));
    }

    /// 裁剪不能把会话级 system 切掉（它是请求第 0 条）。
    #[test]
    fn trim_always_keeps_the_leading_system_message() {
        let mut items = vec![system_message(TurnId::now(), "会话级系统提示")];
        for index in 0..10 {
            items.extend(turn_items(index));
        }
        for sticky in [true, false] {
            let policy = ProjectionPolicy {
                max_turns: 2,
                max_messages: 4,
                sticky,
                sticky_block_turns: 25,
            };
            let messages = project(&items, &policy);
            assert_eq!(
                messages[0].role,
                Role::System,
                "sticky={sticky} 时头部 system 不能被裁掉"
            );
            assert_eq!(text_of(&messages[0]), "会话级系统提示");
            assert_eq!(
                messages
                    .iter()
                    .filter(|message| message.role == Role::System)
                    .count(),
                1
            );
        }
    }

    /// 摘要压缩不能把会话级 system 吃掉（压缩只替换它之后的历史）。
    #[test]
    fn summary_keeps_the_leading_system_message() {
        let turn_id = TurnId::now();
        let items = vec![
            system_message(turn_id, "会话级系统提示"),
            user(turn_id, "第一轮"),
            assistant(turn_id, "第一轮回答"),
            user(turn_id, "第二轮"),
            item(
                turn_id,
                ItemKind::Summary {
                    text: "第一轮聊了什么".into(),
                },
            ),
            assistant(turn_id, "第二轮回答"),
        ];
        let messages = project(&items, &ProjectionPolicy::default());
        assert_eq!(messages[0].role, Role::System);
        assert_eq!(text_of(&messages[0]), "会话级系统提示");
        assert!(
            messages[1]
                .content
                .starts_with(roostbot_agent::SUMMARY_PREFIX)
        );
        // 摘要之前的第一轮被压掉；system 保留，最后一条 user 及其之后保留
        // （压缩发生时"当前回合"的锚点，与线上 CompressionHook 口径一致）。
        assert!(messages.iter().all(|m| m.content != "第一轮回答"));
        assert_eq!(text_of(&messages[2]), "第二轮");
        assert_eq!(text_of(&messages[3]), "第二轮回答");
    }

    /// 300 回合模拟：粘性窗口下"头变动次数"≤ 回合数 / 25；旧行为每回合都动。
    ///
    /// 这是 T8b 验收 1 的可执行版本：用投影本身（而不是日志）数头部前移次数。
    /// 逐回合追加（每回合 2 条 item）投影，数"头部（第一条消息）变了多少次"。
    fn head_changes(items: &[Item], policy: &ProjectionPolicy) -> (u32, usize) {
        let mut previous: Option<String> = None;
        let mut changes = 0u32;
        let mut kept = 0usize;
        for end in (2..=items.len()).step_by(2) {
            let messages = project(&items[..end], policy);
            let head = messages[0].content.clone();
            if previous.as_ref().is_some_and(|last| last != &head) {
                changes += 1;
            }
            previous = Some(head);
            kept = messages.len();
        }
        (changes, kept)
    }

    #[test]
    fn sticky_trim_moves_head_at_most_once_per_block() {
        let items: Vec<Item> = (0..300).flat_map(turn_items).collect();
        let sticky = ProjectionPolicy {
            // 故意用一个会触发的窗口：若默认 1000 轮，300 回合根本不会裁。
            max_turns: 100,
            max_messages: 1_000,
            sticky: true,
            sticky_block_turns: 25,
        };
        let legacy = ProjectionPolicy {
            max_turns: 100,
            max_messages: 1_000,
            sticky: false,
            sticky_block_turns: 25,
        };

        let (sticky_changes, _) = head_changes(&items, &sticky);
        let (legacy_changes, _) = head_changes(&items, &legacy);
        assert!(
            sticky_changes <= 300 / 25,
            "粘性窗口 300 回合最多动 12 次头，实际 {sticky_changes}"
        );
        assert!(
            legacy_changes >= 100,
            "旧行为应当几乎每回合都动（实际 {legacy_changes}）"
        );
        assert!(
            sticky_changes * 4 < legacy_changes,
            "粘性必须显著减少头部变动（{sticky_changes} vs {legacy_changes}）"
        );
    }
}
