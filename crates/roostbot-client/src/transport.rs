//! 传输层。测试替身与"不可用"骨架实现；真实 HTTP 在 `reqwest_transport`（feature `http`）。
//!
//! 为什么把传输抽出来：客户端的所有逻辑（路径、DTO、SSE 解码、错误映射）
//! 都能在没有网络的情况下被测试；换实现（reqwest / hyper / 测试替身）不影响上层。

use std::sync::Mutex;

use async_trait::async_trait;
use futures_util::stream::BoxStream;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawResponse {
    pub status: u16,
    pub body: String,
    pub headers: Vec<(String, String)>,
}

impl RawResponse {
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("网络错误: {0}")]
    Network(String),
    #[error("不支持的传输: {0}")]
    Unsupported(String),
}

#[async_trait]
pub trait Transport: Send + Sync + std::fmt::Debug {
    async fn get(&self, path: &str, bearer: Option<&str>) -> Result<RawResponse, TransportError>;

    async fn post(
        &self,
        path: &str,
        bearer: Option<&str>,
        body: Option<&serde_json::Value>,
    ) -> Result<RawResponse, TransportError>;

    /// 打开一条文本流（SSE）。每项是一段原始文本，由上层用 `FrameDecoder` 切帧。
    fn open_stream(
        &self,
        path: &str,
        bearer: Option<&str>,
    ) -> BoxStream<'static, Result<String, TransportError>>;
}

/// 骨架默认：任何调用都报"未接入"。
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableTransport;

#[async_trait]
impl Transport for UnavailableTransport {
    async fn get(&self, _path: &str, _bearer: Option<&str>) -> Result<RawResponse, TransportError> {
        Err(TransportError::Unsupported("未接入 HTTP 客户端".to_owned()))
    }

    async fn post(
        &self,
        _path: &str,
        _bearer: Option<&str>,
        _body: Option<&serde_json::Value>,
    ) -> Result<RawResponse, TransportError> {
        Err(TransportError::Unsupported("未接入 HTTP 客户端".to_owned()))
    }

    fn open_stream(
        &self,
        _path: &str,
        _bearer: Option<&str>,
    ) -> BoxStream<'static, Result<String, TransportError>> {
        Box::pin(futures_util::stream::once(async {
            Err(TransportError::Unsupported("未接入 HTTP 客户端".to_owned()))
        }))
    }
}

/// 记录请求、回放预设响应的替身。测试用。
#[derive(Debug, Default)]
pub struct RecordingTransport {
    pub calls: Mutex<Vec<Call>>,
    responses: Mutex<Vec<RawResponse>>,
    stream_chunks: Mutex<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub method: String,
    pub path: String,
    pub bearer: Option<String>,
    pub body: Option<serde_json::Value>,
}

impl RecordingTransport {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_responses(self, responses: Vec<RawResponse>) -> Self {
        *self.responses.lock().unwrap() = responses;
        self
    }

    #[must_use]
    pub fn with_stream(self, chunks: Vec<String>) -> Self {
        *self.stream_chunks.lock().unwrap() = chunks;
        self
    }

    #[must_use]
    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn next_response(&self) -> Result<RawResponse, TransportError> {
        let mut responses = self.responses.lock().unwrap();
        if responses.is_empty() {
            return Err(TransportError::Network("没有预设响应".to_owned()));
        }
        Ok(responses.remove(0))
    }
}

#[async_trait]
impl Transport for RecordingTransport {
    async fn get(&self, path: &str, bearer: Option<&str>) -> Result<RawResponse, TransportError> {
        self.calls.lock().unwrap().push(Call {
            method: "GET".to_owned(),
            path: path.to_owned(),
            bearer: bearer.map(ToOwned::to_owned),
            body: None,
        });
        self.next_response()
    }

    async fn post(
        &self,
        path: &str,
        bearer: Option<&str>,
        body: Option<&serde_json::Value>,
    ) -> Result<RawResponse, TransportError> {
        self.calls.lock().unwrap().push(Call {
            method: "POST".to_owned(),
            path: path.to_owned(),
            bearer: bearer.map(ToOwned::to_owned),
            body: body.cloned(),
        });
        self.next_response()
    }

    fn open_stream(
        &self,
        path: &str,
        bearer: Option<&str>,
    ) -> BoxStream<'static, Result<String, TransportError>> {
        self.calls.lock().unwrap().push(Call {
            method: "STREAM".to_owned(),
            path: path.to_owned(),
            bearer: bearer.map(ToOwned::to_owned),
            body: None,
        });
        let chunks = self.stream_chunks.lock().unwrap().clone();
        Box::pin(futures_util::stream::iter(chunks.into_iter().map(Ok)))
    }
}
