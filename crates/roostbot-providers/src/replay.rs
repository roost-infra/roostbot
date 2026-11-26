//! 测试用：从 fixture 回放 SSE 事件，**不碰网络**。
//!
//! 回放不绕过真实映射：每个事件按 SDK 的 chunk DTO 反序列化，再喂给
//! `OpenAiCompatModel::stream` 用的**同一个** `Accumulator`，
//! 所以 fixture 测到的就是线上跑的那段逻辑。
//!
//! fixture 格式：每行一个 SSE `data:` 事件（也接受裸 JSON 行），
//! 末尾一行通常是 `data: [DONE]`。

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use roostbot_agent::model::{
    Model, ModelError, ModelRequest, ModelResponse, PieceSink, StreamPiece,
};

use crate::openai::Accumulator;

#[derive(Debug, Clone, Default)]
pub struct ReplayModel {
    /// 已剥掉 `data:` 前缀的事件载荷，按文件顺序保存。
    events: Vec<String>,
}

impl ReplayModel {
    /// 从 JSONL 文本构造。
    #[must_use]
    pub fn from_jsonl(jsonl: &str) -> Self {
        let events = jsonl
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with(':'))
            .map(|line| line.strip_prefix("data:").unwrap_or(line).trim().to_owned())
            .filter(|event| !event.is_empty())
            .collect();
        Self { events }
    }

    pub fn from_path(path: impl AsRef<Path>) -> std::io::Result<Self> {
        Ok(Self::from_jsonl(&std::fs::read_to_string(path)?))
    }

    /// 读 `fixtures/openai/<name>`（相对 crate 根，编译期定位，不依赖 cwd）。
    pub fn from_fixture(name: &str) -> std::io::Result<Self> {
        Self::from_path(Self::fixture_dir().join(name))
    }

    #[must_use]
    pub fn fixture_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/openai")
    }

    #[must_use]
    pub fn events(&self) -> &[String] {
        &self.events
    }

    /// 逐事件喂给解码器，边回放边回调 `sink`。
    pub fn replay(
        &self,
        request: &ModelRequest,
        sink: PieceSink<'_>,
    ) -> Result<ModelResponse, ModelError> {
        let _ = request;
        let mut acc = Accumulator::default();
        for event in &self.events {
            // `[DONE]` 是 SSE 终止标记，不是 JSON。
            if event.trim() == "[DONE]" {
                continue;
            }
            let chunk: crate::openai::ChatChunk = serde_json::from_str(event)
                .map_err(|err| ModelError::Config(format!("fixture 解析失败: {err}; {event}")))?;
            for piece in acc.push(&chunk) {
                sink(piece);
            }
        }
        Ok(acc.finish())
    }
}

#[async_trait]
impl Model for ReplayModel {
    async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        let mut discard = |_piece: StreamPiece| {};
        self.replay(request, &mut discard)
    }

    async fn stream(
        &self,
        request: &ModelRequest,
        sink: PieceSink<'_>,
    ) -> Result<ModelResponse, ModelError> {
        self.replay(request, sink)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_agent::message::Message;

    fn request() -> ModelRequest {
        ModelRequest {
            system: None,
            messages: vec![Message::user("hi")],
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: None,
        }
    }

    #[test]
    fn jsonl_accepts_data_prefix_and_bare_json() {
        let model =
            ReplayModel::from_jsonl("\n: keep-alive\ndata: {\"a\":1}\n{\"b\":2}\ndata: [DONE]\n");
        assert_eq!(model.events(), ["{\"a\":1}", "{\"b\":2}", "[DONE]"]);
    }

    #[test]
    fn from_fixture_is_relative_to_the_crate() {
        let model = ReplayModel::from_fixture("text.jsonl").expect("fixture 应存在");
        assert!(model.events().len() >= 3);
        assert_eq!(model.events().last().map(String::as_str), Some("[DONE]"));
    }

    #[test]
    fn replay_implements_model_complete_and_stream() {
        let model = ReplayModel::from_fixture("text.jsonl").unwrap();
        let mut pieces = Vec::new();
        let response = model
            .replay(&request(), &mut |piece| pieces.push(piece))
            .unwrap();
        assert_eq!(response.text.as_deref(), Some("你好，世界"));
        assert!(!pieces.is_empty());
    }
}
