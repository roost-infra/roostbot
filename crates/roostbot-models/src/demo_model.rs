//! 默认模型：本地无 provider 时的回声实现。
//!
//! 只用于演示与契约测试：它按最后一条 user 消息生成回复，**不携带状态**，
//! 所以同一个 `AppState` 可以连续跑多个回合（第二轮能看到第一轮历史）。
//! 接真实模型时替换 `AppState` 里的 `model` 即可，循环与存储都不用动。

use async_trait::async_trait;
use roostbot_agent::message::Role;
use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse, Usage};

#[derive(Debug, Default, Clone, Copy)]
pub struct EchoModel;

#[async_trait]
impl Model for EchoModel {
    /// 演示回声模型没有多模态能力：工具图片只走文字提示（issue #191）。
    fn supports_images(&self) -> bool {
        false
    }

    async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        let prompt = request
            .messages
            .iter()
            .rev()
            .find(|message| message.role == Role::User)
            .map_or("", |message| message.content.as_str());
        Ok(ModelResponse {
            text: Some(format!("收到：{prompt}")),
            usage: Usage {
                input_tokens: u64::try_from(prompt.chars().count()).unwrap_or(u64::MAX),
                output_tokens: 8,
                ..Usage::default()
            },
            ..ModelResponse::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_agent::message::Message;

    #[tokio::test]
    async fn echo_uses_the_last_user_message() {
        let request = ModelRequest {
            system: None,
            messages: vec![
                Message::user("你好"),
                Message::assistant("收到：你好", vec![]),
                Message::user("再说一次"),
            ],
            tools: vec![],
            temperature: None,
            max_output_tokens: None,
        };
        let response = EchoModel.complete(&request).await.unwrap();
        assert_eq!(response.text.as_deref(), Some("收到：再说一次"));
    }
}
