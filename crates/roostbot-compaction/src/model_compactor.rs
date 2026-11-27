//! 摘要压缩器：**一次**模型调用，产出被丢弃历史的一段摘要。
//!
//! 刻意不在这里做超时/降级：那些属于 [`crate::CompressionHook`] 的编排
//! （超时后用预算压缩兜底）。这里只回答"给定这些消息，摘要是什么"，
//! 失败就返回 `Err`，由调用方决定下一步。

use std::fmt::Write as _;
use std::sync::Arc;

use async_trait::async_trait;
use roostbot_agent::message::{Message, Role};
use roostbot_agent::model::{Model, ModelRequest};

use crate::{CompactionError, CompactionOutcome, CompactionRequest, Compactor};

/// 摘要的默认目标长度（token 估算值）。摘要本身太贵就失去了压缩的意义。
pub const DEFAULT_SUMMARY_TOKENS: u32 = 1_500;

/// 摘要指令。正文与转录分开拼，`prompt` 可以单独测。
#[must_use]
pub fn summary_prompt(transcript: &str, target_tokens: u32) -> String {
    format!(
        "把下面这段对话压缩成不超过 {target_tokens} token 的摘要，作为后续回合的背景材料。\n\
         要求：\n\
         1. 保留：任务目标、已确认的事实与结论、改过的文件/路径、未完成的待办、用户的明确偏好；\n\
         2. 丢弃：寒暄、重复的工具输出、已经失效的中间尝试；\n\
         3. 不要编造原文没有的信息，不要输出任何 Markdown 代码块围栏；\n\
         4. 直接输出摘要正文，不要写“以下是摘要”之类的前缀。\n\n\
         对话转录：\n{transcript}"
    )
}

/// 把消息序列渲染成给摘要模型看的转录。
fn render_transcript(messages: &[Message]) -> String {
    let mut out = String::new();
    for message in messages {
        let role = match message.role {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        };
        let _ = writeln!(out, "[{role}]");
        if !message.content.is_empty() {
            let _ = writeln!(out, "{}", message.content);
        }
        for call in &message.tool_calls {
            let _ = writeln!(
                out,
                "[tool_call id={} name={} args={}]",
                call.id, call.name, call.args
            );
        }
        if let Some(call_id) = &message.tool_call_id {
            let _ = writeln!(out, "[tool_call_id={call_id}]");
        }
        out.push('\n');
    }
    out
}

/// 用**同一个** `Arc<dyn Model>`（也就是 `model_factory` 构造出来的那个）做摘要。
///
/// 不另建 provider / 不读环境变量：摘要调用必须与正常回合共享同一套 key、
/// base_url 与 model_id，否则线上会出现"主模型能用、摘要模型 401"的半接状态。
#[derive(Debug)]
pub struct ModelCompactor {
    model: Arc<dyn Model>,
    target_tokens: u32,
}

impl ModelCompactor {
    #[must_use]
    pub fn new(model: Arc<dyn Model>) -> Self {
        Self {
            model,
            target_tokens: DEFAULT_SUMMARY_TOKENS,
        }
    }

    /// 覆盖摘要目标长度（测试用极小值）。
    #[must_use]
    pub const fn with_target_tokens(mut self, target_tokens: u32) -> Self {
        self.target_tokens = target_tokens;
        self
    }
}

#[async_trait]
impl Compactor for ModelCompactor {
    async fn compact(
        &self,
        request: CompactionRequest,
    ) -> Result<CompactionOutcome, CompactionError> {
        if request.messages.is_empty() {
            return Err(CompactionError::Empty);
        }
        let target = self.target_tokens.min(request.target_tokens.max(1));
        let transcript = render_transcript(&request.messages);
        let prompt = ModelRequest {
            system: Some(
                "你是一个上下文压缩器。只输出摘要正文，不输出解释、前言或代码块围栏。".to_owned(),
            ),
            messages: vec![Message::user(summary_prompt(&transcript, target))],
            tools: Vec::new(),
            // 摘要要可复现：温度 0；输出上限就是目标长度（留 1.5 倍余量）。
            temperature: Some(0.0),
            max_output_tokens: Some(target.saturating_mul(3) / 2),
        };
        let response = self
            .model
            .complete(&prompt)
            .await
            .map_err(|err| CompactionError::Unavailable(err.to_string()))?;
        let summary = response.text.unwrap_or_default().trim().to_owned();
        if summary.is_empty() {
            return Err(CompactionError::Empty);
        }
        Ok(CompactionOutcome {
            summary,
            replaced: request.messages.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcript_keeps_tool_calls_and_pair_ids() {
        let messages = vec![
            Message::user("看看磁盘"),
            Message::assistant(
                "查一下",
                vec![roostbot_agent::message::ToolCall {
                    id: "c1".into(),
                    name: "run_command".into(),
                    args: serde_json::json!({"argv": ["df", "-h"]}),
                }],
            ),
            Message::tool_result("c1", "已用 90%"),
        ];
        let transcript = render_transcript(&messages);
        assert!(transcript.contains("[user]"));
        assert!(transcript.contains("[assistant]"));
        assert!(transcript.contains("name=run_command"));
        assert!(transcript.contains("tool_call_id=c1"));
        assert!(transcript.contains("已用 90%"));
    }

    #[test]
    fn prompt_states_target_and_transcript() {
        let prompt = summary_prompt("用户: 你好", 800);
        assert!(prompt.contains("不超过 800 token"));
        assert!(prompt.contains("用户: 你好"));
    }
}
