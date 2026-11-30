//! token 估算：纯启发式，只服务压缩决策，**不能用于计费**。
//!
//! 计费只认 provider 上报的用量（`roostbot_core::Usage`，`estimated == false`）。
//! 这里刻意不引 tokenizer（tiktoken 之类）：压缩是兜底路径，兜底里不能再多一个
//! 可能 panic、需要下载词表、跨模型还要换词表的依赖。公式偏保守（中文按 1 token/字），
//! 目的是"宁可早一点丢旧历史"，而不是"算准"。

use roostbot_agent::message::Message;

/// 每 4 个 ASCII 字符估算为 1 个 token。
const ASCII_CHARS_PER_TOKEN: u32 = 4;

/// 估算一段文本的 token 数：`ceil(ASCII 字符数 / 4) + 非 ASCII 字符数`。
///
/// 中文按 1 token/字（多数 BPE 词表对中文比这更省，这里偏保守）。
///
/// **这是估算，不能用于计费。** 计费只认 provider 上报的 usage
/// （`roostbot_core::Usage.estimated == false`）。估算没有词表，
/// 对英文代码通常偏高、对某些语言会偏低，只适合回答"历史大概多长"。
#[must_use]
pub fn estimate_tokens(text: &str) -> u32 {
    let mut ascii = 0u32;
    let mut non_ascii = 0u32;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii = ascii.saturating_add(1);
        } else {
            non_ascii = non_ascii.saturating_add(1);
        }
    }
    ascii
        .div_ceil(ASCII_CHARS_PER_TOKEN)
        .saturating_add(non_ascii)
}

/// 估算一条消息的 token 数：正文 + reasoning + 工具调用（`id` / `name` /
/// `args` 序列化）+ `tool_call_id`。
///
/// 为什么要算 `args` 的序列化长度：工具参数是模型自己写出来的，往往比正文更长
/// （一整段代码补丁就是一个 `args`），漏算会让压缩晚一步触发。
#[must_use]
pub fn estimate_message_tokens(message: &Message) -> u32 {
    let mut total = estimate_tokens(&message.content);
    if let Some(reasoning) = &message.reasoning {
        // reasoning 在需要回放给模型时会真的进请求，保守计入。
        total = total.saturating_add(estimate_tokens(reasoning));
    }
    for block in &message.opaque {
        // provider 不透明内容（thinking 正文 / 签名）也真的进请求体。
        total = total.saturating_add(estimate_tokens(block.text()));
    }
    for call in &message.tool_calls {
        total = total
            .saturating_add(estimate_tokens(&call.id))
            .saturating_add(estimate_tokens(&call.name))
            .saturating_add(estimate_tokens(&call.args.to_string()));
    }
    if let Some(call_id) = &message.tool_call_id {
        total = total.saturating_add(estimate_tokens(call_id));
    }
    total
}

/// 估算整条历史（模型请求里消息序列）的 token 数。
#[must_use]
pub fn estimate_messages_tokens(messages: &[Message]) -> u32 {
    messages
        .iter()
        .map(estimate_message_tokens)
        .fold(0u32, u32::saturating_add)
}

#[cfg(test)]
mod tests {
    use roostbot_agent::message::ToolCall;
    use serde_json::json;

    use super::*;

    #[test]
    fn estimate_tokens_ascii_vs_cjk() {
        // 4 个 ASCII 字符 ≈ 1 token；4 个汉字 ≈ 4 token。
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("中文中文"), 4);
        assert_eq!(estimate_tokens(""), 0);
        // 不足一个"4 字符块"也要算 1 个 token（向上取整）。
        assert_eq!(estimate_tokens("ab"), 1);
        assert_eq!(estimate_tokens("abcdefgh"), 2);
        // 同样 4 个字符，中文更贵。
        assert!(estimate_tokens("中文中文") > estimate_tokens("abcd"));
        // 混排：2 个汉字 + 4 个 ASCII = 2 + 1。
        assert_eq!(estimate_tokens("中文abcd"), 3);
    }

    #[test]
    fn estimate_message_tokens_counts_tool_calls() {
        let plain = Message::assistant("", Vec::new());
        assert_eq!(estimate_message_tokens(&plain), 0);

        let calls = Message::assistant(
            "",
            vec![ToolCall {
                id: "call-1".to_owned(),
                name: "read".to_owned(),
                args: json!({ "path": "crates/roostbot-compaction/src/lib.rs" }),
            }],
        );
        // id（6 字符 → 2）+ name（4 → 1）+ args 序列化（>0）。
        assert!(estimate_message_tokens(&calls) >= 3);

        let result = Message::tool_result("call-1", "");
        // tool_call_id 6 字符 → 2。
        assert_eq!(estimate_message_tokens(&result), 2);

        assert_eq!(
            estimate_messages_tokens(&[Message::user("abcd"), Message::user("中文中文")]),
            5
        );
    }
}
