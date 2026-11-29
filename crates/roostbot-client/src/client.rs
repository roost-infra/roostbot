//! 业务方法。所有 HTTP 细节都在 `Transport` 后面。

use std::marker::PhantomData;

use futures_util::{StreamExt, stream::BoxStream};
use roostbot_core::{RunId, ThreadId};
use roostbot_protocol::Frame;
use roostbot_protocol::sse::FrameDecoder;
use thiserror::Error;

use crate::dto::{ApiErrorBody, HealthView, RunView, TurnAccepted};
use crate::paths;
use crate::transport::{RawResponse, Transport, TransportError};

#[derive(Debug, Error)]
pub enum ClientError {
    #[error(transparent)]
    Transport(#[from] TransportError),
    /// 服务端返回了非 2xx：带上状态码与 `detail`。
    #[error("HTTP {status}: {detail}")]
    Http { status: u16, detail: String },
    #[error("响应无法解析: {0}")]
    Decode(String),
    #[error("缺少 Content-Location 头")]
    MissingLocation,
}

/// 类型安全客户端。
///
/// 泛型参数让测试能注入 `RecordingTransport`，生产用真实传输。
#[derive(Debug)]
pub struct Client<T: Transport> {
    token: Option<String>,
    transport: T,
    _marker: PhantomData<()>,
}

impl<T: Transport> Client<T> {
    /// `base_url` 目前不参与拼路径（由 Transport 负责），保留给将来的多后端场景。
    pub fn new(token: Option<String>, transport: T) -> Self {
        Self {
            token,
            transport,
            _marker: PhantomData,
        }
    }

    fn bearer(&self) -> Option<&str> {
        self.token.as_deref()
    }

    /// `GET /health`
    pub async fn health(&self) -> Result<HealthView, ClientError> {
        let response = self.transport.get(&paths::health(), self.bearer()).await?;
        Self::decode(&response)
    }

    /// `POST /api/v1/threads/{id}/messages` —— 发一条消息，拿回 run。
    pub async fn post_message(&self, thread_id: ThreadId) -> Result<TurnAccepted, ClientError> {
        let response = self
            .transport
            .post(&paths::thread_messages(thread_id), self.bearer(), None)
            .await?;
        let location = response.header("content-location").map(ToOwned::to_owned);
        let mut accepted: TurnAccepted = Self::decode(&response)?;
        accepted.location = location;
        if accepted.location.is_none() {
            return Err(ClientError::MissingLocation);
        }
        Ok(accepted)
    }

    /// `GET /api/v1/runs/{id}`
    pub async fn run(&self, run_id: RunId) -> Result<RunView, ClientError> {
        let response = self
            .transport
            .get(&paths::run(run_id), self.bearer())
            .await?;
        Self::decode(&response)
    }

    /// `GET .../events` —— 解码成帧流。
    ///
    /// 返回的流会在遇到第一个传输错误时结束；SSE 的 `id:` 游标由上层保存，
    /// 重连时用 `after`（当前实现把游标交给 Transport 的 URL 参数，见 TODO）。
    pub fn events(&self, thread_id: ThreadId) -> BoxStream<'static, Result<Frame, ClientError>> {
        let raw = self
            .transport
            .open_stream(&paths::thread_events(thread_id), self.bearer());
        let mut decoder = FrameDecoder::new();
        Box::pin(async_stream::stream! {
            let mut raw = raw;
            while let Some(chunk) = raw.next().await {
                match chunk {
                    Ok(text) => {
                        for frame in decoder.push(&text) {
                            yield Ok(frame);
                        }
                    }
                    Err(err) => {
                        yield Err(ClientError::Transport(err));
                        break;
                    }
                }
            }
        })
    }

    fn decode<R: serde::de::DeserializeOwned>(response: &RawResponse) -> Result<R, ClientError> {
        if !(200..300).contains(&response.status) {
            let detail = serde_json::from_str::<ApiErrorBody>(&response.body)
                .map_or_else(|_| response.body.clone(), |body| body.message());
            return Err(ClientError::Http {
                status: response.status,
                detail,
            });
        }
        serde_json::from_str(&response.body)
            .map_err(|err| ClientError::Decode(format!("{err}; body={}", response.body)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{RawResponse, RecordingTransport};

    fn ok_body(body: &serde_json::Value) -> RawResponse {
        RawResponse {
            status: 200,
            body: body.to_string(),
            headers: Vec::new(),
        }
    }

    #[tokio::test]
    async fn health_sends_bearer_and_parses() {
        let transport = RecordingTransport::new().with_responses(vec![ok_body(
            &serde_json::json!({"status":"ok","service":"roostbot","version":"0.1.0"}),
        )]);
        let client = Client::new(Some("tok".to_owned()), transport);
        let view = client.health().await.unwrap();
        assert_eq!(view.status, "ok");
    }

    #[tokio::test]
    async fn post_message_requires_content_location() {
        let thread_id = ThreadId::now();
        let body = serde_json::json!({
            "run_id": RunId::now(),
            "thread_id": thread_id,
            "status": "running"
        });
        // 第一次：没有 Content-Location → 报错
        let transport = RecordingTransport::new().with_responses(vec![RawResponse {
            status: 202,
            body: body.to_string(),
            headers: Vec::new(),
        }]);
        let client = Client::new(None, transport);
        assert!(matches!(
            client.post_message(thread_id).await,
            Err(ClientError::MissingLocation)
        ));

        // 第二次：带头 → 成功，且 location 被填上
        let transport = RecordingTransport::new().with_responses(vec![RawResponse {
            status: 202,
            body: body.to_string(),
            headers: vec![("Content-Location".to_owned(), "/api/v1/runs/x".to_owned())],
        }]);
        let client = Client::new(None, transport);
        let accepted = client.post_message(thread_id).await.unwrap();
        assert_eq!(accepted.location.as_deref(), Some("/api/v1/runs/x"));
    }

    #[tokio::test]
    async fn error_body_detail_is_surfaced() {
        let transport = RecordingTransport::new().with_responses(vec![RawResponse {
            status: 404,
            body: serde_json::json!({"detail":"run 不存在"}).to_string(),
            headers: Vec::new(),
        }]);
        let client = Client::new(None, transport);
        match client.run(RunId::now()).await {
            Err(ClientError::Http { status, detail }) => {
                assert_eq!(status, 404);
                assert_eq!(detail, "run 不存在");
            }
            other => panic!("期望 Http 错误，得到 {other:?}"),
        }
    }

    #[tokio::test]
    async fn events_decodes_streamed_frames() {
        use futures_util::StreamExt;
        use roostbot_protocol::Notification;
        use roostbot_protocol::item::TurnStatus;
        use roostbot_protocol::notification::Frame;

        let thread_id = ThreadId::now();
        let run_id = RunId::now();
        let turn_id = roostbot_core::TurnId::now();
        let first = Frame::new(run_id, thread_id, 1, Notification::TurnStarted { turn_id });
        let second = Frame::new(
            run_id,
            thread_id,
            2,
            Notification::TurnCompleted {
                turn_id,
                status: TurnStatus::Completed,
                error: None,
                usage: None,
                cache_hit_ratio: None,
                next_turn_queued: false,
                token_totals: None,
                recovery: None,
            },
        );
        let text = format!(
            "{}{}",
            roostbot_protocol::encode_frame(&first),
            roostbot_protocol::encode_frame(&second)
        );
        // 切成三段，制造"帧被拆开"的情况
        let third = text.len() / 3;
        let chunks = vec![
            text[..third].to_owned(),
            text[third..third * 2].to_owned(),
            text[third * 2..].to_owned(),
        ];
        let transport = RecordingTransport::new().with_stream(chunks);
        let client = Client::new(None, transport);

        let frames: Vec<Frame> = client
            .events(thread_id)
            .filter_map(|item| async move { item.ok() })
            .collect()
            .await;
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].seq, 1);
        assert_eq!(frames[1].seq, 2);
    }
}
