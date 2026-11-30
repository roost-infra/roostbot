//! 摘要压缩器：**一次**模型调用，产出被丢弃历史的一段摘要。
//!
//! 刻意不在这里做超时/降级：那些属于 [`crate::CompressionHook`] 的编排
//! （超时后用预算压缩兜底）。这里只回答"给定这些消息，摘要是什么"，
//! 失败就返回 `Err`，由调用方决定下一步。
//!
//! **T8b：摘要请求复用对话的热前缀。**
//!
//! 对齐 DSH `dsh-compaction-basic` 的实际实现：
//!
//! > The replayed system prompt, tools, and shadowed-region messages match the
//! > conversation's last routed request byte-for-byte, so the provider's warm
//! > prefix cache is reused up to the trailing instruction.
//!
//! 也就是说摘要调用**不是**"把历史揉成一段文本塞进新 prompt"，而是：
//!
//! ```text
//! [会话的 system][会话的 tools][被压缩段原文……][最后一条：压缩指令]
//! ```
//!
//! 前四段与上一次主请求逐字节相同 → 服务端前缀缓存直接命中；只有最后一条
//! 指令（以及摘要输出）是冷 token。旧实现自造 system（"你是一个上下文压缩器…"）
//! 且 `tools: []`，等于每次压缩都整段冷启动。

use std::sync::Arc;

use async_trait::async_trait;
use roostbot_agent::message::Message;
use roostbot_agent::model::{Model, ModelRequest};

use crate::{CompactionError, CompactionOutcome, CompactionRequest, Compactor};

/// 摘要的默认目标长度（token 估算值）。摘要本身太贵就失去了压缩的意义。
pub const DEFAULT_SUMMARY_TOKENS: u32 = 1_500;

/// 压缩指令：附在**重放的历史之后**的最后一条 user 消息。
///
/// 与旧实现的区别：指令不再内嵌对话转录（转录就是重放的消息本身）。
/// 只有这一段是冷 token，其余全部命中热前缀。
#[must_use]
pub fn compaction_instruction(target_tokens: u32) -> String {
    format!(
        "把上面这段对话压缩成不超过 {target_tokens} token 的摘要，作为后续回合的背景材料。\n\
         要求：\n\
         1. 保留：任务目标、已确认的事实与结论、改过的文件/路径、未完成的待办、用户的明确偏好；\n\
         2. 丢弃：寒暄、重复的工具输出、已经失效的中间尝试；\n\
         3. 不要编造原文没有的信息，不要输出任何 Markdown 代码块围栏；\n\
         4. 不要调用任何工具，只输出摘要正文，不要写“以下是摘要”之类的前缀。"
    )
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
        // 顺序就是线上请求的顺序：会话 system（消息）→ 会话 tools → 被压缩段
        // 原文 → 压缩指令。`system_messages` / `tools` / `system` 原样透传，
        // 不做任何重排或改写——字节一致是命中缓存的前提。
        let replaced = request.messages.len();
        let mut messages =
            Vec::with_capacity(request.system_messages.len() + request.messages.len() + 1);
        messages.extend(request.system_messages);
        messages.extend(request.messages);
        messages.push(Message::user(compaction_instruction(target)));
        let prompt = ModelRequest {
            system: request.system,
            messages,
            tools: request.tools,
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
        // issue #229：摘要调用的 usage 不能丢——它和主调用同价，漏记就是少算。
        // 这里只搬运 provider 上报的原值，模型身份由引擎按主模型接线。
        Ok(CompactionOutcome {
            summary,
            replaced,
            usage: Some(response.usage),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use roostbot_agent::message::{Message, Role};
    use roostbot_agent::model::{Model, ModelError, ModelResponse, Usage};
    use roostbot_agent::tool::ToolSpec;

    use super::*;
    use crate::CompactionMode;

    #[test]
    fn instruction_states_target_and_forbids_tools() {
        let prompt = compaction_instruction(800);
        assert!(prompt.contains("不超过 800 token"));
        assert!(prompt.contains("不要调用任何工具"));
        // 指令里不再内嵌转录：转录由重放的消息承担。
        assert!(!prompt.contains("对话转录"));
    }

    /// 捕获请求的假模型：只回一段摘要。
    #[derive(Debug, Default)]
    struct CapturingModel {
        requests: Mutex<Vec<ModelRequest>>,
    }

    impl CapturingModel {
        fn requests(&self) -> Vec<ModelRequest> {
            self.requests.lock().expect("锁未被毒化").clone()
        }
    }

    #[async_trait]
    impl Model for CapturingModel {
        async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
            self.requests
                .lock()
                .expect("锁未被毒化")
                .push(request.clone());
            Ok(ModelResponse {
                text: Some("摘要正文".to_owned()),
                usage: Usage {
                    input_tokens: 100,
                    output_tokens: 20,
                    ..Usage::default()
                },
                ..ModelResponse::default()
            })
        }
    }

    fn system_message(text: &str) -> Message {
        Message::system(text)
    }

    fn request() -> CompactionRequest {
        CompactionRequest {
            system: Some("会话 system 字段".to_owned()),
            system_messages: vec![system_message("会话级系统提示")],
            tools: vec![ToolSpec {
                name: "read_file".to_owned(),
                description: "读文件".to_owned(),
                parameters: serde_json::json!({ "type": "object" }),
            }],
            messages: vec![
                Message::user("旧问题"),
                Message::assistant("旧回答", Vec::new()),
            ],
            target_tokens: 800,
            mode: CompactionMode::Inline,
        }
    }

    /// 摘要请求 = 会话的 system + 会话的 tools + 被压缩段原文 + 一条指令。
    #[tokio::test]
    async fn compactor_replays_session_header_and_messages_verbatim() {
        let model = Arc::new(CapturingModel::default());
        let source = request();
        let expected_system = source.system.clone();
        let expected_tools = source.tools.clone();
        let expected_messages = source.system_messages.clone();
        let expected_segment = source.messages.clone();

        let outcome = ModelCompactor::new(model.clone())
            .compact(source)
            .await
            .expect("摘要应成功");
        assert_eq!(outcome.summary, "摘要正文");
        assert_eq!(outcome.replaced, 2, "替换的是被压缩段原文");
        // issue #229：摘要调用的 usage 必须原样带出（否则计价会少算这次调用）。
        assert_eq!(
            outcome.usage,
            Some(Usage {
                input_tokens: 100,
                output_tokens: 20,
                ..Usage::default()
            })
        );

        let sent = model.requests().pop().expect("应有一次摘要请求");
        assert_eq!(sent.system, expected_system, "system 字段必须原样透传");
        assert_eq!(sent.tools, expected_tools, "tools 必须原样透传");
        assert_eq!(
            &sent.messages[..expected_messages.len()],
            expected_messages.as_slice(),
            "会话级 system 消息必须原样重放"
        );
        assert_eq!(
            &sent.messages
                [expected_messages.len()..expected_messages.len() + expected_segment.len()],
            expected_segment.as_slice(),
            "被压缩段原文必须原样重放（逐字节，不渲染成转录）"
        );
        let instruction = sent.messages.last().expect("最后一条是指令");
        assert_eq!(instruction.role, Role::User);
        assert!(instruction.content.contains("不超过 800 token"));
        assert_eq!(
            sent.messages.len(),
            expected_messages.len() + expected_segment.len() + 1,
            "除最后一条指令外与对话请求的消息完全一致"
        );
    }

    #[tokio::test]
    async fn empty_segment_is_rejected() {
        let model = Arc::new(CapturingModel::default());
        let mut source = request();
        source.messages.clear();
        let err = ModelCompactor::new(model)
            .compact(source)
            .await
            .unwrap_err();
        assert!(matches!(err, CompactionError::Empty));
    }
}
