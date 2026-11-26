//! 线程与回合的 HTTP 面（骨架）。
//!
//! 这里演示三件与前端契约有关的事：
//! 1. `POST …/messages` 返回 **202 + `Content-Location`**，前端靠这个头拿到 run_id；
//! 2. `GET …/events` 是 SSE，用 `id: run:<run_id>#<seq>` 做游标；
//! 3. 引擎 → 事件 → SSE 是单向的：引擎不认识 HTTP。

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use roostbot_agent::message::Message;
use roostbot_agent::middleware::TurnCtx;
use roostbot_agent::model::{ModelResponse, ScriptedModel};
use roostbot_agent::sink::EventSink;
use roostbot_agent::tool::ToolRegistry;
use roostbot_agent::{Engine, MiddlewareChain};
use roostbot_core::{RunId, ThreadId};
use roostbot_protocol::{Event, Frame, Lane};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::state::AppState;

/// 把引擎事件转成 SSE 的 sink。
struct ChannelSink {
    tx: mpsc::Sender<Event>,
}

impl EventSink for ChannelSink {
    fn emit(&self, event: Event) {
        // 广播失败只意味着客户端走了：引擎不该因此失败。
        let _ = self.tx.try_send(event);
    }
}

fn parse_thread_id(raw: &str) -> Result<ThreadId, ApiError> {
    raw.parse::<ThreadId>()
        .map_err(|_| ApiError::BadRequest("thread_id 不是合法 UUID".to_owned()))
}

/// `POST /api/v1/threads/{thread_id}/messages`
///
/// 响应：`202 Accepted`，头里带 `Content-Location: /api/v1/runs/{run_id}`。
pub async fn post_message(
    State(_state): State<AppState>,
    principal: Principal,
    Path(thread_id): Path<String>,
) -> Result<Response, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;
    let run_id = RunId::now();
    tracing::info!(%thread_id, %run_id, user = %principal.user_id, "接受回合");

    let location = format!("/api/v1/runs/{run_id}");
    let mut response = (
        StatusCode::ACCEPTED,
        Json(json!({ "run_id": run_id, "thread_id": thread_id, "status": "running" })),
    )
        .into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(&location).expect("location 是合法头值"),
    );
    Ok(response)
}

/// `GET /api/v1/threads/{thread_id}/events?run_id=…`
///
/// 演示：跑一个脚本化的回合，把事件实时转成 SSE。真实实现里 run 由 worker 驱动，
/// 这里只是把"引擎 → sink → SSE"这条链路接通，证明形状对了。
pub async fn stream_events(
    State(_state): State<AppState>,
    principal: Principal,
    Path(thread_id): Path<String>,
) -> Result<Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;
    let run_id = RunId::now();
    let (tx, rx) = mpsc::channel::<Event>(64);

    let engine = Engine::new(
        Arc::new(ScriptedModel::new(vec![ModelResponse {
            text: Some(format!("你好，{}。", principal.user_id)),
            ..ModelResponse::default()
        }])),
        Arc::new(ToolRegistry::new()),
        MiddlewareChain::new(),
        4,
    );

    tokio::spawn(async move {
        let sink = ChannelSink { tx };
        let mut ctx = TurnCtx::new(
            thread_id,
            run_id,
            Lane::Root,
            vec![Message::user("hello")],
            &sink,
        );
        if let Err(err) = engine.run(&mut ctx).await {
            tracing::warn!(error = %err, "演示回合失败");
        }
    });

    let stream = ReceiverStream::new(rx)
        .enumerate()
        .map(move |(index, event)| {
            let seq = u64::try_from(index).unwrap_or(u64::MAX) + 1;
            let frame = Frame::new(run_id, seq, Lane::Root, event);
            let data = serde_json::to_string(&frame).unwrap_or_else(|_| "{}".to_owned());
            Ok::<_, Infallible>(
                SseEvent::default()
                    .id(format!("run:{run_id}#{seq}"))
                    .event(frame.event.type_name())
                    .data(data),
            )
        });

    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    ))
}

/// `GET /api/v1/runs/{run_id}`：查回合状态（骨架，未接数据库时返回 503）。
pub async fn get_run(
    State(state): State<AppState>,
    Path(run_id): Path<String>,
) -> Result<Response, ApiError> {
    let run_id = run_id
        .parse::<RunId>()
        .map_err(|_| ApiError::BadRequest("run_id 不是合法 UUID".to_owned()))?;
    let db = state.db()?;
    let run = roostbot_db::RunRepo::get(db, run_id).await?;
    match run {
        Some(run) => Ok(Json(json!({
            "run_id": run.id,
            "thread_id": run.thread_id,
            "status": run.status,
            "error": run.error,
        }))
        .into_response()),
        None => Err(ApiError::NotFound("run 不存在".to_owned())),
    }
}
