//! 真实 HTTP 传输（`feature = "http"`）。
//!
//! 两条原则：
//!
//! 1. **传输层不解释状态码**：非 2xx 也原样返回 [`RawResponse`]，由上层
//!    `Client::decode` 统一翻译成 `ClientError::Http`。否则 404/409/429 的
//!    `detail` 会在传输层丢掉。
//! 2. **SSE 按 UTF-8 边界切块**：网络块边界与字符边界无关，一个汉字可能被切成
//!    两半。用 [`Utf8Chunker`] 保留不完整尾部，等下一块拼回来再解码。
//!
//! 网络错误（连接失败、超时、body 读取失败）统一映射成 [`TransportError::Network`]；
//! 目前没有"传输层自己的"错误类型，`Unsupported` 只留给骨架实现。

use async_trait::async_trait;
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use reqwest::header::HeaderMap;

use crate::client::Client;
use crate::transport::{RawResponse, Transport, TransportError};

/// 基于 `reqwest` 的传输。
///
/// 路径拼接规则：`base_url` 去掉末尾 `/`，再加 `path`（`paths::*` 保证以 `/` 开头）。
#[derive(Debug, Clone)]
pub struct ReqwestTransport {
    base_url: String,
    client: reqwest::Client,
}

impl ReqwestTransport {
    /// 用默认 `reqwest::Client` 构造。
    ///
    /// `base_url` 例如 `http://127.0.0.1:8000`。
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        Self::with_client(base_url, reqwest::Client::new())
    }

    /// 注入自定义 `reqwest::Client`（超时、代理、连接池都在那里配）。
    #[must_use]
    pub fn with_client(base_url: impl Into<String>, client: reqwest::Client) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            client,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        bearer: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let builder = self.client.request(method, self.url(path));
        match bearer {
            Some(token) => builder.bearer_auth(token),
            None => builder,
        }
    }
}

impl Client<ReqwestTransport> {
    /// 便捷构造：`Client::with_base("http://localhost:8000", Some(token))`。
    #[must_use]
    pub fn with_base(base_url: impl Into<String>, token: Option<String>) -> Self {
        Self::new(token, ReqwestTransport::new(base_url))
    }
}

#[async_trait]
impl Transport for ReqwestTransport {
    async fn get(&self, path: &str, bearer: Option<&str>) -> Result<RawResponse, TransportError> {
        let response = self
            .request(reqwest::Method::GET, path, bearer)
            .send()
            .await
            .map_err(|err| network(&err))?;
        to_raw(response).await
    }

    async fn post(
        &self,
        path: &str,
        bearer: Option<&str>,
        body: Option<&serde_json::Value>,
    ) -> Result<RawResponse, TransportError> {
        let mut builder = self.request(reqwest::Method::POST, path, bearer);
        if let Some(body) = body {
            builder = builder.json(body);
        }
        let response = builder.send().await.map_err(|err| network(&err))?;
        to_raw(response).await
    }

    fn open_stream(
        &self,
        path: &str,
        bearer: Option<&str>,
    ) -> BoxStream<'static, Result<String, TransportError>> {
        let request = self.request(reqwest::Method::GET, path, bearer);
        Box::pin(async_stream::stream! {
            let response = match request.send().await {
                Ok(response) => response,
                Err(err) => {
                    yield Err(network(&err));
                    return;
                }
            };

            let status = response.status();
            if !status.is_success() {
                // SSE 的 `Result<String, _>` 表达不了"HTTP 状态码 + 头"，
                // 这里把状态与错误体塞进 Network 文案；上层会结束帧流。
                let body = response.text().await.unwrap_or_default();
                yield Err(TransportError::Network(format!("HTTP {status}: {body}")));
                return;
            }

            let mut chunks = response.bytes_stream();
            let mut chunker = Utf8Chunker::default();
            while let Some(chunk) = chunks.next().await {
                match chunk {
                    Ok(bytes) => {
                        for text in chunker.push(&bytes) {
                            yield Ok(text);
                        }
                    }
                    Err(err) => {
                        yield Err(network(&err));
                        return;
                    }
                }
            }
            // 服务端最后一块可能停在多字节字符中间；宽松解码收尾，不丢连接。
            if let Some(text) = chunker.finish() {
                yield Ok(text);
            }
        })
    }
}

async fn to_raw(response: reqwest::Response) -> Result<RawResponse, TransportError> {
    let status = response.status().as_u16();
    let headers = flatten_headers(response.headers());
    let body = response.text().await.map_err(|err| network(&err))?;
    Ok(RawResponse {
        status,
        body,
        headers,
    })
}

/// header 名统一小写（`HeaderName` 本身大小写不敏感），值非 UTF-8 时跳过。
fn flatten_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_owned(), value.to_owned()))
        })
        .collect()
}

fn network(err: &reqwest::Error) -> TransportError {
    TransportError::Network(err.to_string())
}

/// 把任意切分的字节块重新拼成 UTF-8 文本。
///
/// **为什么必须自己处理**：`bytes_stream()` 只保证"字节顺序"，不保证块边界落在
/// 字符边界上。一个 3 字节的汉字完全可能前 2 字节在上一块、最后 1 字节在下一块。
/// 如果对每块直接 `String::from_utf8_lossy`，被切断的尾部会变成 `�`，写进 SSE
/// 帧后内容就永久损坏（且无法从后续块恢复）。所以这里保留不完整尾部。
#[derive(Debug, Default)]
struct Utf8Chunker {
    /// 等待后续字节的、不完整的 UTF-8 尾部。
    pending: Vec<u8>,
}

impl Utf8Chunker {
    /// 吃进一块字节，吐出当前能完整解码的文本。
    fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.pending.extend_from_slice(chunk);
        let mut out = Vec::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(text) => {
                    if !text.is_empty() {
                        out.push(text.to_owned());
                        self.pending.clear();
                    }
                    break;
                }
                Err(err) => {
                    let valid = err.valid_up_to();
                    if valid > 0 {
                        // `valid_up_to` 一定是字符边界，前段可以安全解码。
                        let text = String::from_utf8_lossy(&self.pending[..valid]).into_owned();
                        self.pending.drain(..valid);
                        out.push(text);
                        continue;
                    }
                    // `error_len() == None`：只是尾部不完整，必须保留等下一块。
                    // `Some(_)`：真正非法字节，丢掉一个避免永远卡住（文本协议容错优先）。
                    if err.error_len().is_some() {
                        self.pending.drain(..1);
                        continue;
                    }
                    break;
                }
            }
        }
        out
    }

    /// 流结束时把剩余不完整字节宽松解码（`�`），保证不静默丢数据。
    fn finish(&mut self) -> Option<String> {
        if self.pending.is_empty() {
            return None;
        }
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multibyte_char_split_across_chunks_is_preserved() {
        let text = "你好，世界";
        let bytes = text.as_bytes();
        // "你" 3 字节 + "好" 的首字节：切点故意落在字符内部。
        let split = 4;
        let mut chunker = Utf8Chunker::default();
        let first = chunker.push(&bytes[..split]);
        let second = chunker.push(&bytes[split..]);
        let joined: String = first.into_iter().chain(second).collect();
        assert_eq!(joined, text);
    }

    #[test]
    fn incomplete_tail_waits_for_next_chunk() {
        let mut chunker = Utf8Chunker::default();
        let bytes = "好".as_bytes();
        assert!(chunker.push(&bytes[..2]).is_empty());
        assert_eq!(chunker.push(&bytes[2..]), vec!["好".to_owned()]);
    }

    #[test]
    fn stray_invalid_byte_does_not_stall_the_stream() {
        let mut chunker = Utf8Chunker::default();
        assert_eq!(chunker.push(b"\xffok"), vec!["ok".to_owned()]);
    }

    #[test]
    fn finish_flushes_incomplete_tail_lossily() {
        let mut chunker = Utf8Chunker::default();
        assert!(chunker.push(&"好".as_bytes()[..1]).is_empty());
        assert_eq!(chunker.finish().as_deref(), Some("\u{FFFD}"));
        assert_eq!(chunker.finish(), None);
    }
}
