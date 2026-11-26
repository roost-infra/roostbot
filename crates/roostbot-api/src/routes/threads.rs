//! 线程与回合的 HTTP 面（骨架）。
//!
//! 这里演示三件与前端契约有关的事：
//! 1. `POST …/messages` 返回 **202 + `Content-Location`**，前端靠这个头拿到 run_id；
//! 2. `GET …/events` 是 SSE，用 `id: run:<run_id>#<seq>` 做游标；
//! 3. **引擎只发内部事件**，映射成前端帧是 `roostbot-wire` 的职责 ——
//!    HTTP 层不 `match` 引擎的枚举，引擎也不知道 `KeepAlive` 的存在。

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use roostbot_agent::MiddlewareChain;
use roostbot_agent::engine::{Engine, EngineOutcome};
use roostbot_agent::event::AgentScope;
use roostbot_agent::message::Message;
use roostbot_agent::middleware::TurnCtx;
use roostbot_agent::model::{ModelResponse, ScriptedModel};
use roostbot_agent::sink::AgentSink;
use roostbot_agent::tool::ToolRegistry;
use roostbot_core::TurnId;
use roostbot_core::{RunId, ThreadId};
use roostbot_protocol::{Frame, frame_id};
use roostbot_wire::WireMapper;
use serde_json::json;
use tokio::sync::mpsc;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::state::AppState;

/// 把内部事件映射成帧并推给 SSE 连接。
struct ChannelSink {
    mapper: std::sync::Mutex<WireMapper>,
    tx: mpsc::Sender<Frame>,
}

impl AgentSink for ChannelSink {
    fn emit(&self, record: roostbot_agent::event::AgentEventRecord) {
        // 映射器有状态（记住当前打开的 item），所以包了一层锁；
        // 引擎是单任务驱动的，锁不会竞争，只是为了让 `emit(&self)` 成立。
        let frames = self.mapper.lock().expect("映射器锁未被毒化").push(&record);
        // 广播失败只意味着客户端走了：引擎不该因此失败。
        for frame in frames {
            let _ = self.tx.try_send(frame);
        }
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
    State(state): State<AppState>,
    principal: Principal,
    Path(thread_id): Path<String>,
) -> Result<Response, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;
    let run_id = RunId::now();
    // 背压：占不到回合槽就 429，不进入"已接受"状态（也不生成 run）。
    state.admission.try_acquire_turn(run_id)?;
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

/// `GET /api/v1/threads/{thread_id}/events`
///
/// 演示：跑一个脚本化的回合，把事件实时转成 SSE。真实实现里 run 由 worker 驱动，
/// 这里只是把"引擎 → 内部事件 → 映射 → 帧 → SSE"这条链路接通。
pub async fn stream_events(
    State(state): State<AppState>,
    principal: Principal,
    Path(thread_id): Path<String>,
) -> Result<Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;
    // 背压：SSE 连接也占预算；拿不到立刻 429，绝不 `acquire().await` 挂住连接。
    let permit = state.admission.try_acquire_stream()?;
    let run_id = RunId::now();
    let (tx, rx) = mpsc::channel::<Frame>(64);

    let engine = Engine::new(
        Arc::new(ScriptedModel::new(vec![ModelResponse {
            text: Some(format!("你好，{}。", principal.user_id)),
            ..ModelResponse::default()
        }])),
        Arc::new(ToolRegistry::new()),
        MiddlewareChain::new(),
        4,
    );

    let turn_id = TurnId::now();
    let mapper = WireMapper::new(AgentScope::root(thread_id, run_id), turn_id);
    tokio::spawn(async move {
        let sink = ChannelSink {
            mapper: std::sync::Mutex::new(mapper),
            tx,
        };
        let mut ctx = TurnCtx::new(
            AgentScope::root(thread_id, run_id),
            vec![Message::user("hello")],
            &sink,
        );
        match engine.run(&mut ctx).await {
            Ok(EngineOutcome::Completed { .. }) => {}
            Ok(other) => tracing::info!(?other, "演示回合未正常完成"),
            Err(err) => tracing::warn!(error = %err, "演示回合失败"),
        }
    });

    let stream = async_stream::stream! {
        // permit 随流存活：客户端断开或流结束时 drop，槽位自动归还。
        let _permit = permit;
        let mut rx = rx;
        while let Some(frame) = rx.recv().await {
            let data = serde_json::to_string(&frame).unwrap_or_else(|_| "{}".to_owned());
            yield Ok::<_, Infallible>(
                SseEvent::default()
                    .id(frame_id(&frame))
                    .event(frame.notification.type_name())
                    .data(data),
            );
        }
    };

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
