//! 线程与回合的 HTTP 面。
//!
//! 三段职责分得很清：
//! 1. `POST …/messages` 只做**准入 + 起跑**：占一个回合槽、建广播通道、把引擎扔到后台，
//!    立刻回 202 与 `Content-Location`；
//! 2. `GET …/events` 只做**订阅**：从 `RunHub` 拿广播接收端，把帧转成 SSE；
//! 3. 引擎只发内部事件，映射成前端帧是 `roostbot-wire` 的事。

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use roostbot_agent::MiddlewareChain;
use roostbot_agent::engine::Engine;
use roostbot_agent::event::AgentScope;
use roostbot_agent::message::Message;
use roostbot_agent::middleware::TurnCtx;
use roostbot_agent::model::{ModelResponse, ScriptedModel};
use roostbot_agent::sink::AgentSink;
use roostbot_agent::tool::ToolRegistry;
use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_protocol::{Frame, frame_id};
use roostbot_wire::WireMapper;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::broadcast;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::runs::RunHub;
use crate::state::AppState;

/// 把内部事件映射成帧，写进 run 的广播通道。
struct HubSink {
    mapper: std::sync::Mutex<WireMapper>,
    hub: RunHub,
    run_id: RunId,
}

impl AgentSink for HubSink {
    fn emit(&self, record: roostbot_agent::event::AgentEventRecord) {
        let frames = self.mapper.lock().expect("映射器锁未被毒化").push(&record);
        for frame in frames {
            self.hub.emit(self.run_id, frame);
        }
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct SendBody {
    /// 骨架阶段：直接当成用户消息。真实实现里这是一个请求 DTO（附件、设置、幂等键…）。
    #[serde(default)]
    pub message: Option<String>,
}

fn parse_thread_id(raw: &str) -> Result<ThreadId, ApiError> {
    raw.parse::<ThreadId>()
        .map_err(|_| ApiError::BadRequest("thread_id 不是合法 UUID".to_owned()))
}

/// 在后台跑一个回合。骨架用 `ScriptedModel`（回声），接真模型时只换这一行。
fn spawn_run(state: &AppState, thread_id: ThreadId, run_id: RunId, prompt: String) {
    state.runs.create(thread_id, run_id);
    let turn_id = TurnId::now();
    let hub: RunHub = state.runs.clone();
    let admission = state.admission.clone();

    tokio::spawn(async move {
        let engine = Engine::new(
            Arc::new(ScriptedModel::new(vec![ModelResponse {
                text: Some(format!("收到：{prompt}")),
                usage: roostbot_agent::model::Usage {
                    input_tokens: prompt.chars().count() as u32,
                    output_tokens: 8,
                },
                ..ModelResponse::default()
            }])),
            Arc::new(ToolRegistry::new()),
            MiddlewareChain::new(),
            4,
        );

        let sink = HubSink {
            mapper: std::sync::Mutex::new(WireMapper::new(
                AgentScope::root(thread_id, run_id),
                turn_id,
            )),
            hub: hub.clone(),
            run_id,
        };
        let mut ctx = TurnCtx::new(
            AgentScope::root(thread_id, run_id),
            vec![Message::user(prompt)],
            &sink,
        );

        match engine.run(&mut ctx).await {
            Ok(outcome) => tracing::info!(%run_id, ?outcome, "回合结束"),
            Err(err) => tracing::warn!(%run_id, error = %err, "回合失败"),
        }

        // 归还准入槽位，并给在途订阅者一点时间收完尾巴。
        admission.release_turn(run_id);
        hub.retire_later(run_id);
    });
}

/// `POST /api/v1/threads/{thread_id}/messages`
///
/// 202 + `Content-Location: /api/v1/runs/{run_id}`；槽位满时 429 + `Retry-After`。
pub async fn post_message(
    State(state): State<AppState>,
    principal: Principal,
    Path(thread_id): Path<String>,
    body: Option<Json<SendBody>>,
) -> Result<Response, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;
    let run_id = RunId::now();

    state.admission.try_acquire_turn(run_id)?;

    let prompt = body
        .and_then(|Json(body)| body.message)
        .filter(|message| !message.trim().is_empty())
        .unwrap_or_else(|| "hello".to_owned());

    tracing::info!(%thread_id, %run_id, user = %principal.user_id, "接受回合");
    spawn_run(&state, thread_id, run_id, prompt);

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

#[derive(Debug, Deserialize, Default)]
pub struct EventsQuery {
    /// 不传就用该线程最近的一个 run。
    #[serde(default)]
    pub run_id: Option<String>,
    /// 回放游标：只发 `seq > after` 的帧。等价于 `Last-Event-ID` 头。
    #[serde(default)]
    pub after: Option<u64>,
}

/// 从 `Last-Event-ID`（`run:<run_id>#<seq>`）里解出 seq。
fn seq_from_last_event_id(raw: &str) -> Option<u64> {
    raw.rsplit_once('#')
        .and_then(|(_, seq)| seq.parse::<u64>().ok())
}

/// `GET /api/v1/threads/{thread_id}/events[?run_id=…]`
///
/// SSE。游标 `run:<run_id>#<seq>`；run 结束（宽限期过后）流自然结束，
/// 晚到的客户端会拿到 404 —— 此时应当去 `GET /threads/{id}` 取历史。
pub async fn stream_events(
    State(state): State<AppState>,
    _principal: Principal,
    Path(thread_id): Path<String>,
    Query(query): Query<EventsQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;

    let run_id = match query.run_id.as_deref() {
        Some(raw) => raw
            .parse::<RunId>()
            .map_err(|_| ApiError::BadRequest("run_id 不是合法 UUID".to_owned()))?,
        None => state
            .runs
            .latest_for_thread(thread_id)
            .ok_or_else(|| ApiError::NotFound("该线程没有在跑的回合".to_owned()))?,
    };

    // SSE 与回合共享同一个预算：连接也要占槽（断开即归还）。
    let permit = state.admission.try_acquire_stream()?;

    // 游标优先级：`?after=` > `Last-Event-ID` 头。
    let after = query.after.or_else(|| {
        headers
            .get("last-event-id")
            .and_then(|value| value.to_str().ok())
            .and_then(seq_from_last_event_id)
    });

    let (replay, mut rx) = state
        .runs
        .subscribe(run_id, after)
        .ok_or_else(|| ApiError::NotFound("run 不存在或已结束".to_owned()))?;

    let stream = async_stream::stream! {
        let _permit = permit;

        // 1) 先补历史（回放），然后 2) 转实时。
        for frame in replay {
            let terminal = is_terminal(&frame);
            yield Ok::<_, Infallible>(sse_event(&frame));
            if terminal {
                return;
            }
        }

        loop {
            match rx.recv().await {
                Ok(frame) => {
                    let terminal = is_terminal(&frame);
                    yield Ok::<_, Infallible>(sse_event(&frame));
                    // 终态到了：主动收尾，不依赖通道关闭。
                    if terminal {
                        break;
                    }
                }
                // 客户端跟不上：跳过丢失的帧，继续发最新的。
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(%run_id, skipped, "SSE 订阅者落后，已跳过若干帧");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    };

    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keepalive"),
    ))
}

fn is_terminal(frame: &Frame) -> bool {
    matches!(
        frame.notification,
        roostbot_protocol::Notification::TurnCompleted { .. }
    )
}

fn sse_event(frame: &Frame) -> SseEvent {
    let data = serde_json::to_string(frame).unwrap_or_else(|_| "{}".to_owned());
    SseEvent::default()
        .id(frame_id(frame))
        .event(frame.notification.type_name())
        .data(data)
}

/// `GET /api/v1/runs/{run_id}`：查回合状态（未接数据库时 503）。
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
