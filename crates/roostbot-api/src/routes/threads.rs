//! 线程与回合的 HTTP 面。
//!
//! 三段职责分得很清：
//! 1. `POST …/messages` 只做**准入 + 组装历史 + 起跑**：占一个回合槽、把 items 投影成
//!    模型消息、建广播通道、把引擎扔到后台，立刻回 202 与 `Content-Location`；
//! 2. `GET …/events` 只做**订阅**：从 `RunHub` 拿广播接收端，把帧转成 SSE；
//! 3. 引擎只发内部事件，映射成前端帧是 `roostbot-wire` 的事；同一路事件顺手落 items
//!    （模型上下文的真相），所以下一轮能看到这一轮。

use std::convert::Infallible;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use roostbot_core::{ItemId, RunId, ThreadId, TurnId};
use roostbot_protocol::item::Item;
use roostbot_protocol::{Frame, Turn, TurnStatus, frame_id};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::broadcast;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::frame_bus::FrameSubscription;
use crate::state::AppState;
use axum::http::Method;
use axum::routing::{delete, get, post};

use crate::routes::{Module, Route, route};

pub const ROUTES: &[Route] = &[
    route(Method::POST, "/api/v1/threads/{thread_id}/messages", || {
        post(post_message)
    }),
    // 旧前端的发送入口（issue #203）：body 里带 `thread_id`，语义与
    // `POST /threads/{thread_id}/messages` 完全相同（静态段优先于 `{thread_id}`）。
    route(Method::POST, "/api/v1/threads/messages", || {
        post(post_legacy_message)
    }),
    // retry（issue #122，ADR 0023）：新 turn 从失败 turn 的历史继续跑。
    route(Method::POST, "/api/v1/threads/{thread_id}/retry", || {
        post(post_retry)
    }),
    route(Method::GET, "/api/v1/threads/{thread_id}", || {
        get(get_thread)
    }),
    // 收件箱（T9）：UI 显示"还有 2 条待发送"，并允许撤销尚未消费的消息。
    route(Method::GET, "/api/v1/threads/{thread_id}/inbox", || {
        get(list_inbox)
    }),
    route(
        Method::DELETE,
        "/api/v1/threads/{thread_id}/inbox/{item_id}",
        || delete(delete_inbox_item),
    ),
    route(Method::GET, "/api/v1/threads/{thread_id}/events", || {
        get(stream_events)
    }),
    // 旧前端的实时尾部（issue #203）：`/events` 的同一套帧与游标，不新协议。
    route(
        Method::GET,
        "/api/v1/threads/{thread_id}/messages/stream",
        || get(stream_events),
    ),
    // 多路复用入口（旧前端 `?contract=v2`）：游标仍是 `run:<id>#<seq>`，
    // 复用 `/events` 的回放 + 实时语义。
    route(Method::GET, "/api/v1/threads/{thread_id}/stream", || {
        get(stream_events)
    }),
    // 报告回传订阅（issue #203）：SSE。首帧 `watch_snapshot`，线程出现新 run 时
    // 发 `workflow_started`；与其它长连接共用准入槽 / keepalive / 头。
    route(Method::GET, "/api/v1/threads/{thread_id}/watch", || {
        get(stream_watch)
    }),
    // 手动压缩（issue #203）：幂等；写 Summary + Compaction 历史边界。
    route(
        Method::POST,
        "/api/v1/threads/{thread_id}/summarize",
        || post(post_summarize),
    ),
    route(Method::POST, "/api/v1/threads/{thread_id}/offload", || {
        post(post_offload)
    }),
    // 输入框上方的用量状态栏（issue #39）：轮 / 步 / tok·s / 缓存命中 / 上下文占用。
    route(Method::GET, "/api/v1/threads/{thread_id}/usage", || {
        get(get_thread_usage)
    }),
    route(Method::GET, "/api/v1/runs/{run_id}", || get(get_run)),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

#[derive(Debug, Deserialize, Default)]
pub struct SendBody {
    /// 骨架阶段：直接当成用户消息。真实实现里这是一个请求 DTO（附件、设置、幂等键…）。
    #[serde(default)]
    pub message: Option<String>,
    /// 可选模型 key。显式给出且与线程当前不同时 = 切换线程模型（issue #30）；
    /// 重复发送相同模型保持原行为。bot 身份带模型时仍以身份为准。
    #[serde(default)]
    pub model: Option<String>,
    /// 投递方式（T9）：`auto`（默认）/ `steer` / `queue` / `interrupt`。
    ///
    /// 空闲时一律直接开回合（`queue` 排队没有意义）；有 running run 时见
    /// [`crate::inbox`]。
    #[serde(default)]
    pub mode: Option<String>,
    /// 附件。v1 只接受空数组：真实上传走 artifact 链（见设计文档"不做"）。
    #[serde(default)]
    pub attachments: Option<Vec<serde_json::Value>>,
    /// 发送方随消息附带的上下文（前端契约）。
    ///
    /// 认识的只有 `{"type":"image","data":"data:<mime>;base64,…","description":…}`；
    /// `chart_selection` / 未知类型整项忽略（不能因为多了一个类型就拒掉整条消息）。
    /// **未知字段容忍**：结构体只取自己认识的键。
    ///
    /// 注意 `{"type":"skills","name":…}` 这个上下文类型仍然**不处理**：消息级技能
    /// 走下面独立的 `skills` 字段（带解析、校验与 400），不走上下文数组。
    #[serde(default)]
    pub additional_context: Option<Vec<serde_json::Value>>,
    /// 本条消息要点名使用的技能（最多 3 个，见 [`crate::message_skills`]）。
    ///
    /// 解析顺序：工作区 `.agents/skills/<name>/SKILL.md` → 内置资产；两个地方都
    /// 没有 → 400 `unknown_skill`。存在的技能正文会以一条**临时消息**追加在本轮
    /// 历史尾部（不进 items、不进 prefix 缓存）。
    ///
    /// 缺省 / 空数组 = 不带技能：请求体与历史形状与从前完全一致。
    #[serde(default)]
    pub skills: Option<Vec<String>>,
    /// 前端**问题卡**的作答（issue #189，`ask_user`）。
    ///
    /// 形状是前端契约（`apps/web/src/types/api.ts` 的 `HitlResponseBody`）：
    /// `{ "<interrupt_id>": { "decisions": [ { "type": "approve", "message": "答案" } ] } }`。
    /// 给出时这条请求**不是**一次用户发言：它结算中断对应的审批行，再起一个
    /// 续跑回合（`prompt = None`，不伪造用户消息）。处理见 [`crate::hitl`]。
    ///
    /// 未知字段容忍的老行为不变：不发这个键的旧客户端逐字不受影响。
    #[serde(default)]
    pub hitl_response: Option<crate::hitl::HitlResponse>,
    /// 本次 send 点名投递的文件评论（issue #239，前端 `ArtifactCommentSendFields`）。
    ///
    /// 最多 50 条、去重后按 UUID 校验；给了它就必须给 `reading`。领取在
    /// `turn::start_turn` 里和排队评论同一个落点（历史尾部临时消息），并把它们
    /// 置成 `sent`。线程在跑时收件箱存不下评论 → 409 `comments_unavailable`。
    #[serde(default)]
    pub artifact_comment_ids: Option<Vec<String>>,
    /// 用户发送这批评论时在读哪里（前端 `ArtifactReading`）：`chat` / `file`。
    /// 前端的 `auto` 已在客户端解析成这两个值；没有评论时忽略。
    #[serde(default)]
    pub reading: Option<String>,
}

/// 一次 send 最多点名多少条评论（前端 `MAX_COMMENTS_PER_SEND`）。
const MAX_COMMENT_IDS_PER_SEND: usize = 50;

/// 解析 `artifact_comment_ids` + `reading`（issue #239）。
///
/// 空数组 / 只有 `reading` = 没有点名评论（旧客户端逐字不受影响）；给了非空
/// 名单就必须带合法的 `reading`。id 去重后仍按原顺序。
fn parse_named_comments(
    raw_ids: Option<Vec<String>>,
    raw_reading: Option<String>,
) -> Result<Option<crate::inbox::NamedComments>, ApiError> {
    let Some(raw_ids) = raw_ids.filter(|ids| !ids.is_empty()) else {
        return Ok(None);
    };
    let raw_reading = raw_reading
        .as_deref()
        .map(str::trim)
        .filter(|reading| !reading.is_empty())
        .ok_or_else(|| {
            ApiError::bad_request_with(json!({
                "code": "reading_required",
                "message": "带 artifact_comment_ids 时必须给 reading（chat|file）",
            }))
        })?;
    let reading = crate::message_comments::CommentReading::parse(raw_reading).ok_or_else(|| {
        ApiError::bad_request_with(json!({
            "code": "invalid_reading",
            "allowed": ["chat", "file"],
        }))
    })?;
    if raw_ids.len() > MAX_COMMENT_IDS_PER_SEND {
        return Err(ApiError::bad_request_with(json!({
            "code": "comments_too_many",
            "limit": MAX_COMMENT_IDS_PER_SEND,
        })));
    }
    let mut seen = std::collections::HashSet::new();
    let mut ids = Vec::with_capacity(raw_ids.len());
    for raw in &raw_ids {
        let id = raw.trim().parse::<uuid::Uuid>().map_err(|_| {
            ApiError::bad_request_with(json!({
                "code": "invalid_comment_id",
                "comment_id": raw,
            }))
        })?;
        if seen.insert(id) {
            ids.push(id);
        }
    }
    if ids.is_empty() {
        return Ok(None);
    }
    Ok(Some(crate::inbox::NamedComments { ids, reading }))
}

/// `Idempotency-Key` 头的长度上限（防止一个头把唯一索引撑爆）。
const MAX_IDEMPOTENCY_KEY_LEN: usize = 200;

fn parse_thread_id(raw: &str) -> Result<ThreadId, ApiError> {
    raw.parse::<ThreadId>()
        .map_err(|_| ApiError::BadRequest("thread_id 不是合法 UUID".to_owned()))
}

/// `POST /api/v1/threads/{thread_id}/messages`
///
/// 202 + `Content-Location: /api/v1/runs/{run_id}`；槽位满时 429 + `Retry-After`。
pub async fn post_message(
    State(state): State<AppState>,
    principal: Principal,
    Path(thread_id): Path<String>,
    headers: HeaderMap,
    body: Option<Json<SendBody>>,
) -> Result<Response, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;
    let body = body.map_or_else(SendBody::default, |Json(body)| body);
    send_message_body(state, principal, thread_id, headers, body).await
}

/// 旧前端的 `POST /api/v1/threads/messages`（issue #203）。
///
/// body 里带 `thread_id`（同时也接受 `id`），其余字段与
/// `POST /threads/{thread_id}/messages` 完全相同。这个路径在旧契约里
/// 被标注为"替换为 POST /v1/threads"，但前端仍可能调用，所以保留为别名。
#[derive(Debug, Default, Deserialize)]
pub struct LegacySendBody {
    #[serde(default, alias = "id")]
    pub thread_id: Option<String>,
    #[serde(flatten)]
    pub send: SendBody,
}

pub async fn post_legacy_message(
    State(state): State<AppState>,
    principal: Principal,
    headers: HeaderMap,
    body: Option<Json<LegacySendBody>>,
) -> Result<Response, ApiError> {
    let LegacySendBody { thread_id, send } =
        body.map_or_else(LegacySendBody::default, |Json(body)| body);
    let raw = thread_id
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
        .ok_or_else(|| {
            ApiError::bad_request_with(json!({
                "code": "thread_id_required",
                "message": "POST /threads/messages 需要 thread_id；新入口是 POST /threads/{id}/messages",
            }))
        })?;
    let thread_id = parse_thread_id(raw)?;
    send_message_body(state, principal, thread_id, headers, send).await
}

/// 两条发送路径共用的主体（准入、图片/技能校验、起回合或进收件箱）。
async fn send_message_body(
    state: AppState,
    principal: Principal,
    thread_id: ThreadId,
    headers: HeaderMap,
    body: SendBody,
) -> Result<Response, ApiError> {
    let SendBody {
        message,
        model,
        mode,
        attachments,
        additional_context,
        skills,
        hitl_response,
        artifact_comment_ids,
        reading,
    } = body;

    // 问题卡的作答（issue #189）：**不是**一次用户发言，走中断的续跑路径。
    // 必须放在最前面——否则空的 `message` 会退化成 "hello" 占位，往历史里塞
    // 一句话都不该有的用户消息。
    if let Some(response) = hitl_response {
        // 键在但空 map：这是一次**坏掉的作答**，不是一条用户消息。不能放它
        // 掉进下面的普通路径——那里空的 `message` 会退化成 "hello" 占位，
        // 往历史里塞一句用户没说过的话。
        if response.is_empty() {
            return Err(ApiError::bad_request_with(json!({
                "code": "empty_hitl_response",
                "message": "hitl_response 不能是空对象",
            })));
        }
        // 归属 / 存在性与发消息一致：别人的线程与已删线程一律 404。
        let stored = state.stores.thread.load_thread(thread_id).await?;
        if stored.is_none()
            || state.stores.thread.deleted(thread_id).await?
            || state.stores.thread.owner(thread_id).await?.as_deref()
                != Some(principal.user_id.as_str())
        {
            return Err(crate::turn::thread_not_found(thread_id));
        }
        return crate::hitl::answer(&state, &principal, thread_id, response).await;
    }

    // 技能名在**准入之前**归一化：4 个技能 / 非法名字直接 400，不建线程、不占槽位。
    let skills = crate::message_skills::normalize_names(skills.as_deref())?;

    // 图片在**准入之前**解析/校验：坏图片直接 400，不建线程、不占回合槽位。
    // 字节先留在内存，真正落盘要等工作区解析出来（在 `turn::start_turn` 里）。
    let images = crate::images::parse_additional_context(additional_context.as_deref())?;

    // 纯文本没写正文 = 老的 "hello" 占位；**只带图片**的消息不能塞 "hello"
    // （模型会把占位当用户说的话），留空正文，图片就是这条消息的内容。
    let prompt = message
        .filter(|message| !message.trim().is_empty())
        .unwrap_or_else(|| {
            if images.is_empty() {
                "hello".to_owned()
            } else {
                String::new()
            }
        });

    let mode = match mode.as_deref() {
        Some(raw) => crate::inbox::MessageMode::parse(raw).ok_or_else(|| {
            ApiError::bad_request_with(json!({
                "code": "invalid_message_mode",
                "mode": raw,
                "allowed": ["auto", "steer", "queue", "interrupt"],
            }))
        })?,
        None => crate::inbox::MessageMode::Auto,
    };
    if attachments.is_some_and(|attachments| !attachments.is_empty()) {
        return Err(ApiError::bad_request_with(json!({
            "code": "attachments_unsupported",
            "message": "v1 只接受空 attachments；文件请走 artifact 上传",
        })));
    }
    let idempotency_key = idempotency_key(&headers)?;
    // 点名的文件评论（issue #239）在**准入之前**解析：坏 id / 缺 reading 直接
    // 400，不建线程、不占槽位、不消费评论。
    let named_comments = parse_named_comments(artifact_comment_ids, reading)?;

    // 收件箱路径（线程在跑）与开回合路径都在 `inbox::accept` 里决定；
    // 起回合的能力与 automation_fire 共用一套实现。
    let outcome = crate::inbox::accept(
        &state,
        &principal,
        thread_id,
        prompt,
        model,
        mode,
        idempotency_key.as_deref(),
        images,
        skills,
        named_comments,
    )
    .await?;

    let body = crate::inbox::inboxed_body(thread_id, &outcome);
    let mut response = (StatusCode::ACCEPTED, Json(body)).into_response();
    if let crate::inbox::AcceptOutcome::Started(started) = outcome {
        response.headers_mut().insert(
            header::CONTENT_LOCATION,
            HeaderValue::from_str(&format!("/api/v1/runs/{}", started.run_id))
                .expect("location 是合法头值"),
        );
    }
    Ok(response)
}

/// `POST /api/v1/threads/{thread_id}/retry` 的请求体（issue #122，ADR 0023）。
///
/// `run_id` 可选：给了就必须是线程**最新**一次 run（过期的点击回 409
/// `retry_stale`）；省略时用最新一次。前端旧 body 里的 `workspace_id` /
/// `llm_model` / `additional_context` 等字段不认识就忽略（serde 默认行为），
/// 其中附件 / widget 上下文 P0 不收（ADR 0023「代价」）。
#[derive(Debug, Default, Deserialize)]
pub struct RetryBody {
    #[serde(default)]
    pub run_id: Option<String>,
}

/// retry 的 409：稳定 code + 定位信息。
fn retry_conflict(thread_id: ThreadId, code: &str, extra: serde_json::Value) -> ApiError {
    let mut detail = json!({
        "code": code,
        "thread_id": thread_id.to_string(),
    });
    if let (Some(detail), Some(extra)) = (detail.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            detail.insert(key.clone(), value.clone());
        }
    }
    ApiError::conflict_with(detail)
}

/// `POST /api/v1/threads/{thread_id}/retry`
///
/// 202 + `Content-Location: /api/v1/runs/{run_id}`。新 turn **不写** user item：
/// 模型从失败 turn 已落库的历史继续跑（ADR 0023）。
pub async fn post_retry(
    State(state): State<AppState>,
    principal: Principal,
    Path(thread_id): Path<String>,
    body: Option<Json<RetryBody>>,
) -> Result<Response, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;
    let requested_run = body
        .and_then(|Json(body)| body.run_id)
        .map(|raw| {
            raw.trim()
                .parse::<RunId>()
                .map_err(|_| ApiError::BadRequest(format!("run_id 不是合法 UUID: {raw}")))
        })
        .transpose()?;

    // 归属 / 存在性：与 messages 一致，别人的线程与已删线程一律 404。
    let stored = state.stores.thread.load_thread(thread_id).await?;
    if stored.is_none() || state.stores.thread.deleted(thread_id).await? {
        return Err(crate::turn::thread_not_found(thread_id));
    }
    if state.stores.thread.owner(thread_id).await?.as_deref() != Some(principal.user_id.as_str()) {
        return Err(crate::turn::thread_not_found(thread_id));
    }

    // 线程正忙：retry 不和正在跑的回合抢（也不进收件箱——它是失败之后的动作）。
    if state.stores.thread.running_run(thread_id).await?.is_some() {
        return Err(ApiError::TurnInProgress { thread_id });
    }

    let latest = state
        .stores
        .thread
        .latest_run(thread_id)
        .await?
        .ok_or_else(|| retry_conflict(thread_id, "retry_no_run", json!({})))?;
    if let Some(requested) = requested_run
        && requested != latest.run_id
    {
        return Err(retry_conflict(
            thread_id,
            "retry_stale",
            json!({
                "run_id": requested.to_string(),
                "latest_run_id": latest.run_id.to_string(),
            }),
        ));
    }
    if latest.status != TurnStatus::Failed {
        return Err(retry_conflict(
            thread_id,
            "retry_not_failed",
            json!({
                "run_id": latest.run_id.to_string(),
                "status": match latest.status {
                    TurnStatus::Running => "running",
                    TurnStatus::Completed => "completed",
                    TurnStatus::Failed => "failed",
                    TurnStatus::Cancelled => "cancelled",
                    TurnStatus::Interrupted => "interrupted",
                },
            }),
        ));
    }
    let retried_turn = latest.turn_id.ok_or_else(|| {
        retry_conflict(
            thread_id,
            "retry_no_turn",
            json!({ "run_id": latest.run_id.to_string() }),
        )
    })?;
    // 失败 turn 必须有一条可回放的 user 输入；retry 自己的 turn 没有 user item，
    // 由 `retry_of_turn_id` 放行（否则一条重试链只能重试一次）。
    let has_prompt = state
        .stores
        .thread
        .turn_prompt(thread_id, retried_turn)
        .await?
        .is_some();
    if !has_prompt && latest.retry_of_turn_id.is_none() {
        return Err(retry_conflict(
            thread_id,
            "retry_no_prompt",
            json!({
                "run_id": latest.run_id.to_string(),
                "turn_id": retried_turn.to_string(),
            }),
        ));
    }

    let started = crate::turn::start_turn(
        &state,
        crate::turn::StartTurn::retry(thread_id, principal.user_id.clone(), retried_turn),
    )
    .await;
    let started = match started {
        Ok(started) => started,
        Err(ApiError::TurnInProgress { thread_id: tid }) => {
            // 并发区分：撞 `runs_retry_of_turn` = 同一个 turn 已经被另一个请求
            // 重试（回已存在的 run_id）；否则就是线程忙。
            match state
                .stores
                .thread
                .retry_run_for_turn(thread_id, retried_turn)
                .await?
            {
                Some(existing) => {
                    return Err(retry_conflict(
                        thread_id,
                        "retry_already_started",
                        json!({
                            "run_id": existing.to_string(),
                            "retry_of": retried_turn.to_string(),
                        }),
                    ));
                }
                None => return Err(ApiError::TurnInProgress { thread_id: tid }),
            }
        }
        Err(err) => return Err(err),
    };

    let body = json!({
        "run_id": started.run_id.to_string(),
        "turn_id": started.turn_id.to_string(),
        "retry_of": retried_turn.to_string(),
    });
    let mut response = (StatusCode::ACCEPTED, Json(body)).into_response();
    response.headers_mut().insert(
        header::CONTENT_LOCATION,
        HeaderValue::from_str(&format!("/api/v1/runs/{}", started.run_id))
            .expect("location 是合法头值"),
    );
    Ok(response)
}

/// 读取并校验 `Idempotency-Key`。空白/缺失 = 不去重；超长/非 ASCII = 400。
fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, ApiError> {
    let Some(value) = headers.get("idempotency-key") else {
        return Ok(None);
    };
    let raw = value.to_str().map_err(|_| {
        ApiError::bad_request_with(json!({
            "code": "invalid_idempotency_key",
            "message": "Idempotency-Key 必须是 ASCII",
        }))
    })?;
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    if raw.len() > MAX_IDEMPOTENCY_KEY_LEN {
        return Err(ApiError::bad_request_with(json!({
            "code": "invalid_idempotency_key",
            "message": format!("Idempotency-Key 不能超过 {MAX_IDEMPOTENCY_KEY_LEN} 字节"),
        })));
    }
    Ok(Some(raw.to_owned()))
}

/// `GET /api/v1/threads/{id}/inbox`：pending 列表（按到达顺序）。
pub async fn list_inbox(
    State(state): State<AppState>,
    principal: Principal,
    Path(thread_id): Path<String>,
) -> Result<Response, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;
    ensure_existing_thread(&state, thread_id, &principal.user_id).await?;
    let items = state.stores.inbox.list_pending(thread_id).await?;
    let items: Vec<serde_json::Value> = items.iter().map(crate::inbox::pending_json).collect();
    Ok(Json(json!({ "items": items })).into_response())
}

/// `DELETE /api/v1/threads/{id}/inbox/{item_id}`：撤销一条 pending（204）。
///
/// 只能撤销 pending：已被取走的行返回 404（前端应当已收到 `inbox_spliced` 帧）。
pub async fn delete_inbox_item(
    State(state): State<AppState>,
    principal: Principal,
    Path((thread_id, item_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;
    let item_id: ItemId = item_id.parse().map_err(|_| {
        ApiError::bad_request_with(json!({
            "code": "invalid_inbox_id",
            "inbox_id": item_id,
        }))
    })?;
    ensure_existing_thread(&state, thread_id, &principal.user_id).await?;
    if state.stores.inbox.cancel(thread_id, item_id).await? {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    Err(ApiError::not_found_with(json!({
        "code": "inbox_item_not_found",
        "inbox_id": item_id,
        "thread_id": thread_id,
    })))
}

/// GET/DELETE 收件箱要求线程**已经存在**（首次发消息的"线程还不存在"语义只适用于发送）。
async fn ensure_existing_thread(
    state: &AppState,
    thread_id: ThreadId,
    user_id: &str,
) -> Result<(), ApiError> {
    match state.stores.thread.owner(thread_id).await? {
        Some(owner) if owner == user_id => Ok(()),
        _ => Err(crate::turn::thread_not_found(thread_id)),
    }
}

/// `GET /api/v1/threads/{thread_id}`
///
/// 历史即 items：`{ thread, turns, items, next_cursor, prev_cursor }`，items 按
/// `seq` **升序**。默认返回**最新一页**；`before` 往更旧翻、`after` 往更新翻，
/// 两个游标都是排他 seq。`turns` 由本页 items 派生（PG 没有 turns 表）。
///
/// 也接受 `before_turn=N`（dsalpha 的翻旧页写法）：返回 `turn_index < N` 的
/// **最后 `limit` 条** item（升序）。`before_turn` 与 `before` / `after` 是同一
/// 维度的不同坐标，同时给回 400 `cursor_conflict`（绝不静默忽略——那正是
/// 前端翻旧页看似成功、实际原地不动的成因）。
pub async fn get_thread(
    State(state): State<AppState>,
    principal: Principal,
    Path(thread_id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> Result<Response, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;
    // `after` / `before` 是同一维度的两个方向，同时给没有确定语义。
    if query.after.is_some() && query.before.is_some() {
        return Err(cursor_conflict(
            "after 与 before 不能同时使用：一次只朝一个方向翻页",
        ));
    }
    // `before_turn` 是"翻旧页"的另一种坐标（回合序号而不是 seq）。两者同时给
    // 无法判断以哪个为准，不能挑一个用（旧行为就是忽略前者，前端翻页无效）。
    if query.before_turn.is_some() && (query.before.is_some() || query.after.is_some()) {
        return Err(cursor_conflict(
            "before_turn 与 before/after 不能同时使用：回合序号与 seq 游标只取一个",
        ));
    }
    // 归属与软删：别人的、已删的、从未存在的都回同一个 404 对象，
    // 不区分「不存在」与「无权查看」（避免被当成存在性探针）。
    match state.stores.thread.owner(thread_id).await? {
        Some(owner) if owner == principal.user_id => {}
        _ => return Err(crate::turn::thread_not_found(thread_id)),
    }
    // SQL 侧游标分页：只读需要的一页（`limit + 1` 行封顶），不再全量加载后切片。
    let page_request = roostbot_core::PageRequest::normalized(query.limit, query.after);
    let before = match query.before_turn {
        Some(turn_index) => turn_before_cursor(&state, thread_id, turn_index).await?,
        None => query.before,
    };
    let stored = state
        .stores
        .thread
        .load_page(
            thread_id,
            roostbot_store::thread::PageCursor {
                after: page_request.after,
                before,
            },
            page_request.limit as usize,
        )
        .await
        .map_err(|err| match err {
            roostbot_store::StoreError::NotFound(_) => crate::turn::thread_not_found(thread_id),
            other => other.into(),
        })?;
    let Some(thread) = stored.thread else {
        return Err(crate::turn::thread_not_found(thread_id));
    };
    let items = stored.items;

    // turns 由 items 派生：不建 turns 表（ADR 0013），按 turn_id 分组、
    // 顺序取组内首条 item 的位置。分页后只有本页的 turn，不再回读整条线程。
    let turns = derive_turns(&[], &items);
    // 前端 `getThread` 把响应**本身**当 `Thread` 读，所以调优字段也要在顶层
    // （`thread.settings` 里那份保留给旧消费方，见 issue #30）。
    let settings = thread.settings.clone();

    Ok(Json(json!({
        // P0.0 形状契约：dsalpha 的 `getThread` 把响应**本身**当 `Thread`
        // 读（`data.workspace_id`）。这里在顶层补三个必需键（`thread_id` /
        // `workspace_id` / `title`），`thread` 包装与 items 原样保留——纯加
        // 字段，旧消费方不受影响。P2.2 再决定是否整体改成扁平形状。
        "thread_id": thread.id.to_string(),
        "workspace_id": thread.workspace_id.to_string(),
        "title": thread.title,
        "llm_model": settings.model,
        "subagents_allowed": settings.subagents_allowed,
        "reasoning_effort": settings.reasoning_effort,
        "fast_mode": settings.fast_mode,
        "is_pinned": stored.pinned,
        // 与 `thread_json()` 同口径：没有跨 provider 的加密摘要交棒。
        "summary_handoff": false,
        "thread": thread,
        "turns": turns,
        "items": items,
        "next_cursor": stored.next_cursor,
        "prev_cursor": stored.prev_cursor,
    }))
    .into_response())
}

/// `GET /api/v1/threads/{thread_id}/usage`
///
/// 输入框上方状态栏的数据源（issue #39）：轮数 / 步数 / token 汇总 / 缓存命中率 /
/// 模型耗时（tok/s）/ 上下文占用。只读一次存储，不做任何流式 / metrics 查询。
///
/// 归属：别人的、已删的、从未存在的线程一律 404（`thread_not_found`），
/// 与 `GET /threads/{id}` 同一个对象，不区分"不存在"与"无权查看"。
///
/// `model` 取线程设置，缺省跟随目录默认模型；`context_window` 查目录。
/// 目录里没有这个 key（旧线程 / 模型已下架）时窗口为 0、占比为 `null`，
/// 但历史 token 汇总照常返回——状态栏显示的是事实，不因为模型下架而清空。
pub async fn get_thread_usage(
    State(state): State<AppState>,
    principal: Principal,
    Path(thread_id): Path<String>,
) -> Result<Json<crate::thread_usage::ThreadUsageView>, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;
    ensure_existing_thread(&state, thread_id, &principal.user_id).await?;

    let thread = state.stores.thread.load_thread(thread_id).await?;
    let facts = state.stores.thread.usage_facts(thread_id).await?;
    let model = thread
        .as_ref()
        .and_then(|thread| thread.settings.model.clone())
        .or_else(|| {
            let default = state.catalog.default_key().trim();
            (!default.is_empty()).then(|| default.to_owned())
        });
    let context_window = model
        .as_deref()
        .and_then(|model| state.catalog.context_window(model))
        .unwrap_or(0);
    Ok(Json(crate::thread_usage::aggregate(
        &facts,
        model,
        context_window,
    )))
}

/// `GET /v1/threads/{id}` 的查询参数。
#[derive(Debug, Deserialize, Default)]
pub struct HistoryQuery {
    /// 每页条数（默认 50，上限 200）。
    #[serde(default)]
    pub limit: Option<u32>,
    /// 只返回 `seq > after` 的 item（向更新方向翻页）。
    #[serde(default)]
    pub after: Option<u64>,
    /// 只返回 `seq < before` 的 item（向更旧方向翻页，聊天界面向上加载）。
    #[serde(default)]
    pub before: Option<u64>,
    /// 只返回 `turn_index < before_turn` 的最后 `limit` 条 item（dsalpha 的翻旧页写法）。
    ///
    /// `turn_index` 是 `GET /threads/{id}/turns` 的编号（1 起、按回合首条 item
    /// 的 seq 排序）。与 `before` / `after` 同时给是 400 `cursor_conflict`
    /// （以前被静默忽略，前端翻旧页因此"成功但没动"）。
    #[serde(default)]
    pub before_turn: Option<u32>,
}

/// 一次翻页请求里两个坐标（seq 游标 / 回合序号）冲突时的唯一错误。
fn cursor_conflict(message: &str) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "cursor_conflict",
        "message": message,
    }))
}

/// `before_turn=N` → `before` 游标（排他 seq）。
///
/// 第 N 个回合的首条 item 的 seq 就是上界：`seq < 首 seq` 恰好是第 N 个回合
/// 之前的**全部** item（首 seq 属于第 N 回合，所以不会把它带进来）。
///
/// 找不到第 N 个回合（`N = 0`，或 N 超过末回合）时给 `Some(0)`：没有 item 的
/// seq 小于 0，于是得到**空页**（200）。这里刻意不把"拿不到锚点"解释成
/// "整条线程都算第 N 回合之前"——前端只有在拿到真实 `turn_index` 时才会用它
/// 翻页，猜错时回空页比回全量更能暴露问题。
async fn turn_before_cursor(
    state: &AppState,
    thread_id: ThreadId,
    turn_index: u32,
) -> Result<Option<u64>, ApiError> {
    let starts = state.stores.thread.turn_start_seqs(thread_id).await?;
    Ok(Some(turn_anchor(&starts, turn_index).unwrap_or(0)))
}

/// 纯函数：`turn_index`（1 起）→ 该回合首条 item 的 seq。
fn turn_anchor(starts: &[(TurnId, u64)], turn_index: u32) -> Option<u64> {
    let position = usize::try_from(turn_index).ok()?.checked_sub(1)?;
    starts.get(position).map(|(_, seq)| *seq)
}

/// 由 items 派生出 turn 列表。
///
/// 内存实现本来就有 turns；PG 没有表，所以以 items 的 `turn_id` 为准。
/// 结果按"组内首条 item 的 seq"排序，保证与阅读顺序一致。
///
/// `pub(crate)`：`GET /threads/{id}/turns`（`routes/thread_lifecycle.rs`）复用
/// 同一份分组逻辑，不另写一份（两份迟早对不上）。
pub(crate) fn derive_turns(existing: &[Turn], items: &[Item]) -> Vec<Turn> {
    let mut derived: Vec<Turn> = Vec::new();
    for item in items {
        if derived.iter().any(|turn| turn.id == item.turn_id) {
            continue;
        }
        if let Some(turn) = existing.iter().find(|turn| turn.id == item.turn_id) {
            derived.push(turn.clone());
        } else {
            derived.push(Turn {
                id: item.turn_id,
                thread_id: ThreadId::default(),
                run_id: RunId::default(),
                index: u32::try_from(derived.len() + 1).unwrap_or(u32::MAX),
                status: TurnStatus::Completed,
            });
        }
    }
    derived
}

#[derive(Debug, Deserialize, Default)]
pub struct EventsQuery {
    /// 不传就用该线程最近的一个 run。
    #[serde(default)]
    pub run_id: Option<String>,
    /// 回放游标：只发 `seq > after` 的帧。等价于 `Last-Event-ID` 头。
    #[serde(default)]
    pub after: Option<u64>,
    /// 旧前端 `/messages/stream` 的游标名（数字 seq）。
    #[serde(default)]
    pub last_event_id: Option<u64>,
    /// 旧前端 `/stream?contract=v2` 的游标：`run:<run_id>#<seq>`，可能逗号分隔。
    ///
    /// 只取第一组能解析的游标；多路复用的"每个 run 一个游标"在单 run SSE 上
    /// 退化成"这个 run 的回放起点"——与既有 `/events` 语义一致，不新造协议。
    #[serde(default)]
    pub cursors: Option<String>,
}

/// 从 `Last-Event-ID`（`run:<run_id>#<seq>`）里解出 seq。
///
/// 旧多路复用客户端的 entry id 可能带后缀（`#2-0`），只取 `-` 前的数字。
fn seq_from_last_event_id(raw: &str) -> Option<u64> {
    raw.rsplit_once('#')
        .and_then(|(_, seq)| seq.split('-').next())
        .and_then(|seq| seq.parse::<u64>().ok())
}

/// 解析旧多路复用游标 `run:<run_id>#<seq>`（逗号分隔时取第一组）。
fn parse_mux_cursor(raw: &str) -> Option<(RunId, u64)> {
    raw.split(',').find_map(|part| {
        let (run, seq) = part.trim().rsplit_once('#')?;
        let run = run.strip_prefix("run:").unwrap_or(run);
        let seq = seq.split('-').next()?.parse::<u64>().ok()?;
        Some((run.parse::<RunId>().ok()?, seq))
    })
}

/// `GET /api/v1/threads/{thread_id}/events[?run_id=…]`
///
/// SSE。游标 `run:<run_id>#<seq>`；run 结束（宽限期过后）流自然结束，
/// 晚到的客户端会拿到 404 —— 此时应当去 `GET /threads/{id}` 取历史。
pub async fn stream_events(
    State(state): State<AppState>,
    principal: Principal,
    Path(thread_id): Path<String>,
    Query(query): Query<EventsQuery>,
    headers: axum::http::HeaderMap,
) -> Result<Response, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;
    // 与 `GET /threads/{id}` 同一口径：别人的 / 已软删的线程连事件流都不给。
    match state.stores.thread.owner(thread_id).await? {
        Some(owner) if owner == principal.user_id => {}
        _ => return Err(crate::turn::thread_not_found(thread_id)),
    }

    let mux_cursor = query.cursors.as_deref().and_then(parse_mux_cursor);
    let run_id = match query.run_id.as_deref() {
        Some(raw) => raw
            .parse::<RunId>()
            .map_err(|_| ApiError::BadRequest("run_id 不是合法 UUID".to_owned()))?,
        None => mux_cursor
            .map(|(run_id, _)| run_id)
            .or_else(|| state.runs.latest_for_thread(thread_id))
            .ok_or_else(|| ApiError::NotFound("该线程没有在跑的回合".to_owned()))?,
    };

    // 归属校验：线程 owner 检查只证明"你能看这个线程"，不证明
    // `cursors` / `?run_id=` 选中的 run 属于它。run id 是可猜的 UUID 之外的
    // 稳定标识（日志 / 分享链接里会出现），不比对就能订阅别的线程的帧。
    // 与 `GET /runs/{id}` 同一口径：run → thread 以持久化的 `runs` 行为准。
    if state.stores.thread.run_thread(run_id).await? != Some(thread_id) {
        return Err(ApiError::NotFound("run 不存在".to_owned()));
    }

    // SSE 与回合共享同一个预算：连接也要占槽（断开即归还）。
    let permit = state.admission.try_acquire_stream()?;

    // 游标优先级：`?after=` > `?last_event_id=` > `Last-Event-ID` 头 > 多路复用游标。
    //
    // mux 游标只对**同一个 run** 有意义：`?run_id=A&cursors=run:B#100` 时
    // B 的序号不能拿去跳过 A 的前 100 帧（A 的回放会被整段吞掉）。RunId 不
    // 匹配就忽略该游标，而不是把两个 run 的游标混用。
    let after = query
        .after
        .or(query.last_event_id)
        .or_else(|| {
            headers
                .get("last-event-id")
                .and_then(|value| value.to_str().ok())
                .and_then(seq_from_last_event_id)
        })
        .or_else(|| {
            mux_cursor
                .filter(|(cursor_run, _)| *cursor_run == run_id)
                .map(|(_, seq)| seq)
        });

    let FrameSubscription { replay, live } = state
        .runs
        .subscribe(run_id, after)
        .ok_or_else(|| ApiError::NotFound("run 不存在或已结束".to_owned()))?;

    // SSE 连接指标：RAII 递减（客户端断连时 axum 直接丢 body，不会调任何收尾代码）。
    let guard = roostbot_telemetry::SseGuard::new(state.telemetry.clone(), "threads");
    let stream = async_stream::stream! {
        let _permit = permit;
        let mut guard = guard;

        // 1) 先补历史（回放），然后 2) 转实时。
        let mut rx = live;
        for frame in replay {
            let terminal = is_terminal(&frame);
            yield Ok::<_, Infallible>(sse_event(&frame));
            if terminal {
                guard.disconnect("turn_completed");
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
                        guard.disconnect("turn_completed");
                        break;
                    }
                }
                // 客户端跟不上：跳过丢失的帧，继续发最新的。
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(%run_id, skipped, "SSE 订阅者落后，已跳过若干帧");
                    guard.slow_consumer();
                }
                Err(broadcast::error::RecvError::Closed) => {
                    guard.disconnect("channel_closed");
                    break;
                }
            }
        }
    };

    // SSE 头：少了这两个，部署在 nginx 后面时整段流会被**缓冲到结束**才吐出去
    // （用户看到的就是"模型已经说完，页面还在一个字一个字地出"）。
    // `X-Accel-Buffering: no` 关掉 nginx 的响应缓冲；`no-cache` 防止任何中间层缓存。
    let mut response = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keepalive"),
        )
        .into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    Ok(response)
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

#[derive(Debug, Deserialize, Default)]
pub struct WatchQuery {
    /// 保留的旧参数；报告回传没有事件回放（pub/sub 语义），收到即忽略。
    #[serde(default)]
    pub after: Option<u64>,
}

/// `GET /api/v1/threads/{thread_id}/watch` —— 报告回传订阅（issue #203）。
///
/// 与旧前端的约定（`watchThread`）保持一致：
/// - 每个订阅先发一次 `event: watch_snapshot`，data 是报告回传状态切片；
/// - 线程出现新的 running run 时发 `event: workflow_started`，带 `run_id`
///   （前端的 watch 循环据此 attach 到那一轮的事件流）。
///
/// 实现用 1s 轮询存储里的权威 run 账本（`latest_run`），不新增 pub/sub 通道：
/// watch 是低频信号，轮询换来的是"多实例也一致"，不依赖进程内广播。
/// 轮询 `latest_run` 而不是 `running_run`：两次 tick 之间**起跑并结束**的 run
/// 不会从账本里消失，因此它的 `workflow_started` 仍能补发；正在跑的 run 照旧
/// 在下一个 tick 通知一次。长连接与其它 SSE 共用准入槽、keepalive（15s）与
/// 反缓冲响应头。
pub async fn stream_watch(
    State(state): State<AppState>,
    principal: Principal,
    Path(thread_id): Path<String>,
    Query(_query): Query<WatchQuery>,
) -> Result<Response, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;
    ensure_existing_thread(&state, thread_id, &principal.user_id).await?;

    let permit = state.admission.try_acquire_stream()?;
    // 先读账本、再读 running：两步之间起跑并结束的 run 仍会在账本里出现，
    // 不会被"连接建立时的最新 run"错误地记为已通知。
    let latest = state.stores.thread.latest_run(thread_id).await?;
    let running = state.stores.thread.running_run(thread_id).await?;
    // 连接建立时**已经结束**的 run 不补发（那是历史通知，不是"新 run"）；
    // 正在跑的那个留空，让首个 tick 照旧发一次 workflow_started。
    let mut last_woken = if running.is_some() {
        None
    } else {
        latest.map(|run| run.run_id)
    };
    let snapshot = watch_snapshot(&state, thread_id, running).await?;
    let guard = roostbot_telemetry::SseGuard::new(state.telemetry.clone(), "threads_watch");

    let stream = async_stream::stream! {
        let _permit = permit;
        let _guard = guard;
        let data = serde_json::to_string(&snapshot).unwrap_or_else(|_| "{}".to_owned());
        yield Ok::<_, Infallible>(SseEvent::default().event("watch_snapshot").data(data));

        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            match state.stores.thread.latest_run(thread_id).await {
                // 账本里出现新的 run（无论此刻是否还在跑）→ 通知前端 attach。
                Ok(Some(latest)) if last_woken != Some(latest.run_id) => {
                    last_woken = Some(latest.run_id);
                    let payload = json!({
                        "run_id": latest.run_id.to_string(),
                        "needs_input": null,
                        "cleared": false,
                    });
                    yield Ok::<_, Infallible>(
                        SseEvent::default()
                            .event("workflow_started")
                            .data(payload.to_string()),
                    );
                }
                Ok(_) => {}
                Err(err) => tracing::warn!(%thread_id, error = %err, "watch 轮询线程状态失败"),
            }
        }
    };

    let mut response = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keepalive"),
        )
        .into_response();
    add_stream_headers(&mut response);
    Ok(response)
}

/// watch 首帧的状态切片：报告回传字段 + 线程状态。
///
/// 本部署没有独立的后台报告回传队列，`pending_report_back` 如实为 `false`
/// （没有待回传），而不是 `null`（null 在契约里表示"后端读失败"）。
async fn watch_snapshot(
    state: &AppState,
    thread_id: ThreadId,
    running: Option<RunId>,
) -> Result<serde_json::Value, ApiError> {
    let thread = state
        .stores
        .thread
        .load_thread(thread_id)
        .await?
        .ok_or_else(|| crate::turn::thread_not_found(thread_id))?;
    let stats = state.stores.thread.stats(thread_id).await?;
    Ok(json!({
        "thread_id": thread_id.to_string(),
        "status": if running.is_some() { "running" } else { "idle" },
        "running_run_id": running.map(|run_id| run_id.to_string()),
        "pending_report_back": false,
        "owed_threads": [],
        "owed_report_kinds": [],
        "item_count": stats.item_count,
        "last_activity_at": stats.last_activity_at.unwrap_or_else(|| thread.updated_at.clone()),
    }))
}

/// `POST /api/v1/threads/{thread_id}/summarize` —— 手动摘要压缩（issue #203）。
///
/// 200 + `{thread_id, summary_text, original_message_count, summary_item_id, noop}`。
/// 幂等：重复调用在最后一次摘要之后没有新对话时原样返回，不追加历史。
pub async fn post_summarize(
    State(state): State<AppState>,
    principal: Principal,
    Path(thread_id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;
    ensure_existing_thread(&state, thread_id, &principal.user_id).await?;
    let result = crate::thread_compaction::compact(
        &state,
        thread_id,
        crate::thread_compaction::CompactionKind::Summarize,
    )
    .await?;
    Ok(Json(json!({
        "thread_id": thread_id.to_string(),
        "summary_text": result.summary_text,
        "original_message_count": result.original_message_count,
        "summary_item_id": result.summary_item_id.map(|id| id.to_string()),
        "noop": result.noop,
    })))
}

/// `POST /api/v1/threads/{thread_id}/offload` —— 手动预算式转存（issue #203）。
///
/// 与 summarize 共用历史边界；额外回报被转存的工具参数 / 读取数量
/// （前端通知文案用）。`next_summary` 如实为 `null`：下一次发送不做冷启动摘要。
pub async fn post_offload(
    State(state): State<AppState>,
    principal: Principal,
    Path(thread_id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let thread_id = parse_thread_id(&thread_id)?;
    ensure_existing_thread(&state, thread_id, &principal.user_id).await?;
    let result = crate::thread_compaction::compact(
        &state,
        thread_id,
        crate::thread_compaction::CompactionKind::Offload,
    )
    .await?;
    Ok(Json(json!({
        "thread_id": thread_id.to_string(),
        "offloaded_args": result.offloaded_args,
        "offloaded_reads": result.offloaded_reads,
        "next_summary": serde_json::Value::Null,
        "summary_item_id": result.summary_item_id.map(|id| id.to_string()),
        "noop": result.noop,
    })))
}

/// SSE 通用的反缓冲 / 禁缓存响应头。
fn add_stream_headers(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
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
        Some(run) => Ok(Json(run_view(&run)).into_response()),
        None => Err(ApiError::NotFound("run 不存在".to_owned())),
    }
}

/// `GET /runs/{id}` 的响应形状。
///
/// 单独一个函数是为了可测：路由要数据库，而 `turn_id` 的映射（NULL → `null`，
/// 有值 → 字符串）不需要数据库就能断言。
fn run_view(run: &roostbot_db::Run) -> serde_json::Value {
    json!({
        "run_id": &run.id,
        "thread_id": &run.thread_id,
        // 这个 run 服务的回合（`runs.turn_id`，`TurnStarted` 落库时补齐）。
        //
        // 取消流程拿它直接 `POST /threads/{id}/turns/{turn_id}/interrupt`，
        // 省掉一次"先 GET …/turns 找最新回合"的往返——那个往返有竞态（两次
        // 读之间可能又开了一回合）。旧行 / 刚准入还没落 turn 时是 `null`。
        "turn_id": run
            .turn_id
            .map(|turn_id| TurnId::from_uuid(turn_id).to_string()),
        "status": &run.status,
        "error": &run.error,
        // 回合用量（含 cache_read_tokens / cache_write_tokens）。旧库没有这一列时
        // 是 null；有就是 `Usage` 的完整形状，与 `turn_completed.usage` 同源。
        "usage": &run.usage,
        // 前缀缓存命中率（`cache_read / input`）；旧库没有用量时是 null。
        "cache_hit_ratio": run.usage.as_ref().and_then(cache_hit_ratio_from_json),
    })
}

/// 从 `runs.usage` 的 JSON 形状派生前缀缓存命中率。
///
/// 读**存储里的原值**而不是反序列化整个 `Usage`：旧库可能只有部分字段，
/// 缺 `input_tokens` 时按"未知"（`None`）处理，不凭空造 0。
#[allow(clippy::cast_precision_loss)] // 观察值，f64 精度足够
fn cache_hit_ratio_from_json(usage: &serde_json::Value) -> Option<f64> {
    let input = usage.get("input_tokens")?.as_u64()?;
    if input == 0 {
        return None;
    }
    let cached = usage
        .get("cache_read_tokens")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    Some(cached as f64 / input as f64)
}

#[cfg(test)]
mod seq_tests {
    use super::*;
    use roostbot_core::TurnId;
    use roostbot_protocol::item::{ItemId, ItemKind, ItemStatus};

    fn item(turn_id: TurnId, seq: Option<u64>) -> Item {
        Item {
            id: ItemId::now(),
            turn_id,
            status: ItemStatus::Completed,
            seq,
            kind: ItemKind::UserMessage {
                text: "x".to_owned(),
                images: Vec::new(),
            },
        }
    }

    #[test]
    fn cache_hit_ratio_is_derived_from_the_stored_usage_json() {
        let value = serde_json::json!({"input_tokens": 100, "cache_read_tokens": 64});
        let ratio = cache_hit_ratio_from_json(&value).expect("有分子分母就有比值");
        assert!((ratio - 0.64).abs() < 1e-9, "{ratio}");

        // 旧库缺字段：能算就算，缺分母按"未知"处理（不是 0）。
        assert_eq!(
            cache_hit_ratio_from_json(&serde_json::json!({"input_tokens": 10})),
            Some(0.0)
        );
        assert_eq!(
            cache_hit_ratio_from_json(&serde_json::json!({"cache_read_tokens": 10})),
            None
        );
        assert_eq!(
            cache_hit_ratio_from_json(&serde_json::json!({"input_tokens": 0})),
            None
        );
    }

    #[test]
    fn derive_turns_follows_item_order() {
        let first = TurnId::now();
        let second = TurnId::now();
        let items = vec![
            item(first, Some(1)),
            item(first, Some(2)),
            item(second, Some(3)),
        ];
        let turns = derive_turns(&[], &items);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].id, first);
        assert_eq!(turns[1].id, second);
        assert_eq!(turns[1].index, 2);
    }

    /// P1.5 #6：`before_turn=N` 的锚点是第 N 个回合的**首条 seq**。
    ///
    /// `turn_index` 与 `GET /threads/{id}/turns` 同源（1 起、按首 seq 排序）；
    /// 0 / 超出末回合没有锚点（调用方把 `None` 变成空页，不是全量）。
    #[test]
    fn before_turn_anchor_is_the_first_seq_of_that_turn() {
        let starts = [
            (TurnId::now(), 1_u64),
            (TurnId::now(), 5),
            (TurnId::now(), 9),
        ];
        assert_eq!(turn_anchor(&starts, 1), Some(1));
        assert_eq!(turn_anchor(&starts, 2), Some(5));
        assert_eq!(turn_anchor(&starts, 3), Some(9));

        // 不存在的回合：0 与超出末回合都没有锚点。
        assert_eq!(turn_anchor(&starts, 0), None);
        assert_eq!(turn_anchor(&starts, 4), None);
        assert_eq!(turn_anchor(&[], 1), None);
    }

    /// P1.5 #5：`GET /runs/{id}` 的响应带 `turn_id`（`runs.turn_id` 原样透出）。
    ///
    /// 路由要数据库（无库 503），所以这里断言的是响应构造函数：`turn_id`
    /// 有值 → 字符串，旧行（NULL）→ `null`。`DATABASE_URL` 存在时
    /// `apps/server/tests/runs_turn_id.rs` 还走一次真路由（含 SQL 选列）。
    #[test]
    fn run_view_exposes_turn_id() {
        let turn_id = TurnId::now();
        let run = roostbot_db::Run {
            id: uuid::Uuid::now_v7(),
            thread_id: uuid::Uuid::now_v7(),
            turn_id: Some(turn_id.as_uuid()),
            status: "running".to_owned(),
            error: None,
            started_at: chrono::Utc::now(),
            finished_at: None,
            usage: None,
            retry_of_turn_id: None,
        };
        let view = run_view(&run);
        assert_eq!(
            view["turn_id"].as_str(),
            Some(turn_id.to_string().as_str()),
            "turn_id 必须是这个 run 的回合"
        );
        assert_eq!(view["status"], "running");

        // 准入后、TurnStarted 落库前：列是 NULL → JSON null（不是空串）。
        let pending = roostbot_db::Run {
            turn_id: None,
            ..run
        };
        let view = run_view(&pending);
        assert_eq!(view["turn_id"], serde_json::Value::Null);
    }

    /// issue #39：`GET /runs/{id}.usage` 原样透出 `steps` / `model_ms`。
    ///
    /// `run_view` 直接把 `runs.usage` 的 JSON 放进响应，所以这里断言的是
    /// "新增字段不会被响应构造函数吃掉"——持久化 → 读取 → 透出这条链的形状。
    /// 真实 SQL 往返另由 `DATABASE_URL` 存在时的集成测试守（本机默认跳过）。
    #[test]
    fn run_view_exposes_steps_and_model_ms() {
        let usage = roostbot_core::Usage {
            input_tokens: 1_000,
            output_tokens: 200,
            cache_read_tokens: 768,
            cache_write_tokens: 64,
            steps: 7,
            model_ms: 2_500,
            ..roostbot_core::Usage::default()
        };
        let run = roostbot_db::Run {
            id: uuid::Uuid::now_v7(),
            thread_id: uuid::Uuid::now_v7(),
            turn_id: None,
            status: "completed".to_owned(),
            error: None,
            started_at: chrono::Utc::now(),
            finished_at: None,
            usage: Some(roostbot_db::repo::runs::usage_json(&usage)),
            retry_of_turn_id: None,
        };
        let view = run_view(&run);
        assert_eq!(view["usage"]["steps"], 7);
        assert_eq!(view["usage"]["model_ms"], 2_500);
        assert_eq!(view["usage"]["input_tokens"], 1_000);
        // 命中率只认 JSON 原值，新字段不影响它。
        assert!((view["cache_hit_ratio"].as_f64().unwrap() - 0.768).abs() < 1e-9);
    }
}

/// 图片入口的路由级验收：`POST /messages` 的 `additional_context` 真的进 item，
/// 历史回放（`GET /threads/{id}`）原样带回引用；坏图片 400 且不留下线程。
#[cfg(test)]
mod image_tests {
    use std::sync::Arc;

    use axum::extract::{Path, Query, State};
    use axum::http::StatusCode;
    use roostbot_core::{Env, Settings};
    use roostbot_protocol::item::ItemKind;
    use uuid::Uuid;

    use super::*;
    use crate::catalog::{FixedModelFactory, ModelCatalog};
    use crate::demo_model::EchoModel;

    const CATALOG: &str = r#"
    {
      "default": "echo",
      "providers": {
        "local": {"base_url": "", "api_key_env": "UNUSED"}
      },
      "models": [
        {"key":"echo","display_name":"Echo","provider":"local","model_id":"echo",
         "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
      ]
    }
    "#;

    fn state() -> AppState {
        let settings = Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-images-{}", Uuid::now_v7())),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        };
        AppState::builder(settings, None)
            .with_catalog(Arc::new(
                ModelCatalog::from_json(CATALOG).expect("测试目录合法"),
            ))
            .with_model_factory(Arc::new(FixedModelFactory::new(Arc::new(EchoModel))))
            .build()
    }

    fn principal() -> Principal {
        Principal {
            user_id: "user-a".to_owned(),
        }
    }

    /// 最小 PNG 头（签名 + IHDR + 宽高）。
    fn png_bytes(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes
    }

    fn png_data_url() -> String {
        use base64::Engine as _;
        format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png_bytes(800, 600))
        )
    }

    fn body(additional_context: Option<Vec<serde_json::Value>>) -> Json<SendBody> {
        Json(SendBody {
            message: Some("看这张图".to_owned()),
            model: None,
            mode: None,
            attachments: None,
            additional_context,
            skills: None,
            hitl_response: None,
            artifact_comment_ids: None,
            reading: None,
        })
    }

    async fn post(
        state: &AppState,
        thread_id: ThreadId,
        body: Json<SendBody>,
    ) -> Result<Response, ApiError> {
        post_message(
            State(state.clone()),
            principal(),
            Path(thread_id.to_string()),
            HeaderMap::new(),
            Some(body),
        )
        .await
    }

    /// 202 + item 里是 `ImageRef`（不是 base64）；GET 历史能原样回放；文件真的落了盘。
    #[tokio::test]
    async fn post_message_with_image_persists_and_replays_an_image_ref() {
        let state = state();
        let thread_id = ThreadId::now();
        let response = post(
            &state,
            thread_id,
            body(Some(vec![json!({
                "type": "image",
                "data": png_data_url(),
                "description": "GOOGL 1D 图表",
            })])),
        )
        .await
        .expect("带图片的消息应被接受");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(response.headers().contains_key(header::CONTENT_LOCATION));

        let page = get_thread(
            State(state.clone()),
            principal(),
            Path(thread_id.to_string()),
            Query(HistoryQuery::default()),
        )
        .await
        .expect("读历史");
        let bytes = axum::body::to_bytes(page.into_body(), 1 << 20)
            .await
            .expect("读响应体");
        let history: serde_json::Value = serde_json::from_slice(&bytes).expect("历史是 JSON");
        let user_item = history["items"]
            .as_array()
            .expect("items")
            .iter()
            .find(|item| item["type"] == "user_message")
            .expect("有 user_message item");
        assert_eq!(user_item["text"], "看这张图");
        assert_eq!(user_item["images"][0]["media_type"], "image/png");
        assert_eq!(user_item["images"][0]["description"], "GOOGL 1D 图表");
        assert_eq!(user_item["images"][0]["width"], 800);
        assert_eq!(user_item["images"][0]["height"], 600);
        let path = user_item["images"][0]["path"].as_str().expect("图片路径");
        assert!(path.starts_with(".agents/uploads/"), "{path}");
        assert!(path.ends_with(".png"), "{path}");
        assert!(
            user_item["images"][0].get("data").is_none(),
            "item 里不能存 base64: {user_item}"
        );
        assert!(
            !user_item.to_string().contains("base64"),
            "历史响应里不能出现 base64"
        );

        // 引用对应的文件真的在工作区里。
        let stored = state.stores.thread.load(thread_id).await.expect("线程");
        let workspace_id = stored.thread.expect("线程存在").workspace_id;
        let root = state.workspace_root_for_id(workspace_id).await;
        assert!(
            root.join(path).is_file(),
            "{} 应存在于工作区",
            root.join(path).display()
        );
    }

    /// 坏图片在**写任何东西之前** 400：不建线程、不落文件。
    #[tokio::test]
    async fn invalid_image_is_400_and_leaves_no_thread() {
        let state = state();
        let thread_id = ThreadId::now();
        let err = post(
            &state,
            thread_id,
            body(Some(vec![json!({
                "type": "image",
                "data": "data:image/png;base64,!!!not-base64!!!",
            })])),
        )
        .await
        .expect_err("坏 base64 应 400");
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        assert_eq!(err.detail_json()["code"], "invalid_image");
        assert_eq!(err.detail_json()["reason"], "invalid_base64");
        assert!(
            matches!(
                state.stores.thread.load(thread_id).await,
                Err(roostbot_store::StoreError::NotFound(_))
            ),
            "被拒的请求不应留下线程"
        );
    }

    /// `skills` 等其它上下文类型整项忽略：消息照常接受，item 上没有图片。
    #[tokio::test]
    async fn non_image_context_is_ignored_not_rejected() {
        let state = state();
        let thread_id = ThreadId::now();
        let response = post(
            &state,
            thread_id,
            body(Some(vec![
                json!({ "type": "skills", "name": "chart-annotation", "instruction": "…" }),
                json!({ "type": "chart_selection", "symbol": "GOOGL" }),
            ])),
        )
        .await
        .expect("非图片上下文不应导致失败");
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        let stored = state.stores.thread.load(thread_id).await.expect("线程");
        let user_item = stored
            .items
            .iter()
            .find(|item| matches!(item.kind, ItemKind::UserMessage { .. }))
            .expect("有 user item");
        assert!(matches!(
            &user_item.kind,
            ItemKind::UserMessage { images, .. } if images.is_empty()
        ));
        // 线程表本身没问题（首次发消息即创建）。
        assert!(stored.thread.is_some());
    }
}

/// 消息级技能（`SendBody.skills`）的路由级验收：解析、400、以及"没有技能时不多一块"。
#[cfg(test)]
mod message_skill_tests {
    use std::sync::Arc;

    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use roostbot_core::{Env, Settings};
    use roostbot_protocol::item::ItemKind;
    use uuid::Uuid;

    use super::*;
    use crate::catalog::{FixedModelFactory, ModelCatalog};
    use crate::demo_model::EchoModel;

    const CATALOG: &str = r#"
    {
      "default": "echo",
      "providers": {
        "local": {"base_url": "", "api_key_env": "UNUSED"}
      },
      "models": [
        {"key":"echo","display_name":"Echo","provider":"local","model_id":"echo",
         "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
      ]
    }
    "#;

    fn state() -> AppState {
        let settings = Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-skills-{}", Uuid::now_v7())),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        };
        AppState::builder(settings, None)
            .with_catalog(Arc::new(
                ModelCatalog::from_json(CATALOG).expect("测试目录合法"),
            ))
            .with_model_factory(Arc::new(FixedModelFactory::new(Arc::new(EchoModel))))
            .build()
    }

    fn principal() -> Principal {
        Principal {
            user_id: "user-a".to_owned(),
        }
    }

    fn body(skills: Option<Vec<&str>>) -> Json<SendBody> {
        Json(SendBody {
            message: Some("标一下 205".to_owned()),
            model: None,
            mode: None,
            attachments: None,
            additional_context: None,
            skills: skills.map(|names| names.into_iter().map(str::to_owned).collect()),
            hitl_response: None,
            artifact_comment_ids: None,
            reading: None,
        })
    }

    async fn post(
        state: &AppState,
        thread_id: ThreadId,
        body: Json<SendBody>,
    ) -> Result<Response, ApiError> {
        post_message(
            State(state.clone()),
            principal(),
            Path(thread_id.to_string()),
            HeaderMap::new(),
            Some(body),
        )
        .await
    }

    /// 线上形状：`skills: ["chart-annotation"]` 被解析，缺省是 `None`（加性）。
    #[test]
    fn send_body_parses_the_skills_field() {
        let parsed: SendBody = serde_json::from_value(json!({
            "message": "hi",
            "skills": ["chart-annotation", "morning-note"],
        }))
        .expect("解析请求体");
        assert_eq!(
            parsed.skills.as_deref(),
            Some(&["chart-annotation".to_owned(), "morning-note".to_owned()][..])
        );

        let parsed: SendBody = serde_json::from_value(json!({ "message": "hi" })).expect("解析");
        assert_eq!(parsed.skills, None, "缺省 = 不带技能");

        // 未知字段仍然容忍：多一个键不能拒掉整条消息。
        let parsed: SendBody = serde_json::from_value(json!({
            "message": "hi",
            "future_field": { "x": 1 },
        }))
        .expect("未知字段容忍");
        assert_eq!(parsed.skills, None);
    }

    /// 未知技能：400 `unknown_skill`，且**不建线程**（被拒的发送不留写入）。
    #[tokio::test]
    async fn unknown_skill_is_400_and_leaves_no_thread() {
        let state = state();
        let thread_id = ThreadId::now();
        let err = post(&state, thread_id, body(Some(vec!["no-such-skill"])))
            .await
            .expect_err("未知技能应 400");
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        assert_eq!(err.detail_json()["code"], "unknown_skill");
        assert_eq!(err.detail_json()["skill"], "no-such-skill");
        assert!(
            matches!(
                state.stores.thread.load(thread_id).await,
                Err(roostbot_store::StoreError::NotFound(_))
            ),
            "被拒的请求不应留下线程"
        );
    }

    /// 超过 3 个技能：400 `too_many_skills`。
    #[tokio::test]
    async fn more_than_three_skills_is_400() {
        let state = state();
        let err = post(
            &state,
            ThreadId::now(),
            body(Some(vec![
                "chart-annotation",
                "morning-note",
                "market-watch",
                "company-profile",
            ])),
        )
        .await
        .expect_err("4 个技能应 400");
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        assert_eq!(err.detail_json()["code"], "too_many_skills");
        assert_eq!(err.detail_json()["limit"], 3);
    }

    /// 新迁进来的两个技能名（`dcf-model` / `sec-filing-review`）在 `SendBody.skills`
    /// 里被接受：路由层只校验可解析，正文注入由 `conversation` 的尾部消息负责。
    #[tokio::test]
    async fn newly_migrated_skills_are_accepted_by_send() {
        let state = state();
        let thread_id = ThreadId::now();
        let response = post(
            &state,
            thread_id,
            body(Some(vec!["dcf-model", "sec-filing-review"])),
        )
        .await
        .expect("新技能应被接受");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(
            state.stores.thread.load(thread_id).await.is_ok(),
            "合法发送要建线程"
        );
    }

    /// 合法技能：202、线程建起来，item 里只有用户这句话（技能正文不落 items）。
    #[tokio::test]
    async fn known_skill_is_accepted_and_not_persisted() {
        let state = state();
        let thread_id = ThreadId::now();
        let response = post(
            &state,
            thread_id,
            // 重复名字（大小写不同）去重后只剩一个，不触发 400。
            body(Some(vec!["chart-annotation", "CHART-ANNOTATION"])),
        )
        .await
        .expect("合法技能应被接受");
        assert_eq!(response.status(), StatusCode::ACCEPTED);

        let stored = state.stores.thread.load(thread_id).await.expect("线程");
        let user_text = stored
            .items
            .iter()
            .find_map(|item| match &item.kind {
                ItemKind::UserMessage { text, .. } => Some(text.clone()),
                _ => None,
            })
            .expect("user item");
        assert_eq!(user_text, "标一下 205");
        assert!(
            !stored.items.iter().any(|item| match &item.kind {
                ItemKind::SystemMessage { text } => text.contains("<skill"),
                ItemKind::UserMessage { text, .. } => text.contains("<skill"),
                _ => false,
            }),
            "技能正文不进历史"
        );
    }

    /// `GET /threads/{id}` 是历史真相：`tool_result` item 带 `artifact`（前端
    /// 卡片靠它渲染）；没有 artifact 的旧 item 不凭空多出字段。
    #[tokio::test]
    async fn history_returns_tool_result_artifact_and_keeps_old_items_lean() {
        use roostbot_protocol::item::{ItemStatus, Thread, ThreadSettings};
        use roostbot_store::ThreadEvent;

        let state = state();
        let owner = principal();
        let thread_id = ThreadId::now();
        let workspace_id = roostbot_core::WorkspaceId::now();
        state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_id,
                    workspace_id,
                    title: Some("标一下 205".to_owned()),
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                &owner.user_id,
            )
            .await
            .expect("建线程");

        let turn = TurnId::now();
        let artifact = serde_json::json!({
            "type": "chart_annotation",
            "op": "add",
            "chart_id": "GOOGL:1day",
            "annotations": [{"annotation_id": "ann-1", "type": "price_line", "price": 205.0}],
        });
        let artifact_item = Item {
            id: ItemId::now(),
            turn_id: turn,
            status: ItemStatus::Completed,
            seq: Some(1),
            kind: ItemKind::ToolResult {
                call_id: "c1".into(),
                ok: true,
                preview: "已画 1 条".into(),
                artifact: Some(artifact.clone()),
            },
        };
        // 第二条是修复前落库的旧形状（没有 artifact 字段）。
        let old_item = Item {
            id: ItemId::now(),
            turn_id: turn,
            status: ItemStatus::Completed,
            seq: Some(2),
            kind: ItemKind::ToolResult {
                call_id: "c2".into(),
                ok: true,
                preview: "3 条".into(),
                artifact: None,
            },
        };
        // 模拟旧库读出的 JSON：字段真的不存在，而不是反序列化出的 None。
        let mut legacy_json = serde_json::to_value(&old_item).expect("序列化");
        legacy_json
            .as_object_mut()
            .expect("对象")
            .remove("artifact");
        let legacy_item: Item = serde_json::from_value(legacy_json).expect("旧 item 可读");

        state
            .stores
            .thread
            .append(
                thread_id,
                ThreadEvent::ItemsUpserted {
                    run_id: RunId::now(),
                    items: vec![artifact_item, legacy_item],
                },
            )
            .await
            .expect("写 items");

        let page = get_thread(
            State(state.clone()),
            owner,
            Path(thread_id.to_string()),
            Query(HistoryQuery::default()),
        )
        .await
        .expect("读历史");
        let bytes = axum::body::to_bytes(page.into_body(), 1 << 20)
            .await
            .expect("读响应体");
        let history: serde_json::Value = serde_json::from_slice(&bytes).expect("历史是 JSON");
        let items = history["items"].as_array().expect("items");

        let with_artifact = items
            .iter()
            .find(|item| item["call_id"] == "c1")
            .expect("新 item");
        assert_eq!(with_artifact["type"], "tool_result");
        assert_eq!(with_artifact["artifact"], artifact);
        assert_eq!(
            with_artifact["artifact"]["annotations"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );

        let old = items
            .iter()
            .find(|item| item["call_id"] == "c2")
            .expect("旧 item");
        assert!(
            old.get("artifact").is_none(),
            "旧数据无字段时响应不能补 null: {old}"
        );
    }

    /// 不带技能：接受，历史里也没有技能块（与改动前一致）。
    #[tokio::test]
    async fn a_message_without_skills_is_unchanged() {
        let state = state();
        let thread_id = ThreadId::now();
        let response = post(&state, thread_id, body(None))
            .await
            .expect("无技能消息应被接受");
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let stored = state.stores.thread.load(thread_id).await.expect("线程");
        assert!(stored.items.iter().any(
            |item| matches!(&item.kind, ItemKind::UserMessage { text, .. } if text == "标一下 205")
        ));
    }
}

/// `GET /threads/{id}/usage` 的路由级验收（issue #39）。
///
/// 用内存线程存储（与生产同一套 `ThreadStore` 语义），不碰数据库：
/// - 多回合聚合 + 缓存命中率 + tok/s + 上下文占比；
/// - 最近一次 input_tokens 取最后一个**有用量**的 run；
/// - 无 run：全 0 / 比率 null；
/// - 旧 run（没有 `steps` / `model_ms`）：可读、它们按 0 参与；
/// - 非 owner / 不存在：同一个 404。
#[cfg(test)]
mod usage_route_tests {
    use std::sync::Arc;

    use roostbot_core::{Env, RunId, Settings, TurnId, Usage, WorkspaceId};
    use roostbot_protocol::item::ThreadSettings;
    use roostbot_protocol::{Thread, Turn, TurnStatus};
    use roostbot_store::{MemoryThreadStore, ThreadEvent, ThreadStore};

    use super::*;
    use crate::catalog::ModelCatalog;

    const OWNER: &str = "user-alice";
    const CATALOG: &str = r#"
    {
      "default": "deepseek-chat",
      "providers": {
        "local": {"base_url": "", "api_key_env": "UNUSED"}
      },
      "models": [
        {"key":"deepseek-chat","display_name":"DeepSeek Chat","provider":"local",
         "model_id":"deepseek-chat","tier":0,"visible":true,
         "context_window":65536,"reasoning_efforts":[]}
      ]
    }
    "#;

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir()
                .join(format!("roostbot-thread-usage-{}", ThreadId::now())),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn state() -> (AppState, Arc<MemoryThreadStore>) {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(settings(), None)
            .with_thread_store(store.clone())
            .with_catalog(Arc::new(
                ModelCatalog::from_json(CATALOG).expect("测试目录"),
            ))
            .build();
        (state, store)
    }

    async fn create_thread(store: &MemoryThreadStore, thread_id: ThreadId) {
        store
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: WorkspaceId::now(),
                    title: Some("用量状态栏".to_owned()),
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings {
                        model: Some("deepseek-chat".to_owned()),
                        ..ThreadSettings::default()
                    },
                    updated_at: String::new(),
                },
                OWNER,
            )
            .await
            .expect("建线程");
    }

    async fn append_turn(
        store: &MemoryThreadStore,
        thread_id: ThreadId,
        index: u32,
        usage: Option<Usage>,
    ) {
        let run_id = RunId::now();
        let turn_id = TurnId::now();
        store
            .append(
                thread_id,
                ThreadEvent::TurnStarted(Turn {
                    id: turn_id,
                    thread_id,
                    run_id,
                    index,
                    status: TurnStatus::Running,
                }),
            )
            .await
            .expect("落回合");
        store
            .append(
                thread_id,
                ThreadEvent::TurnFinished {
                    run_id,
                    turn_id,
                    status: TurnStatus::Completed,
                    usage,
                },
            )
            .await
            .expect("落回合终态");
    }

    fn usage(input: u64, output: u64, cache_read: u64, steps: u32, model_ms: u64) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            cache_read_tokens: cache_read,
            steps,
            model_ms,
            ..Usage::default()
        }
    }

    async fn get(
        state: &AppState,
        thread_id: ThreadId,
        user_id: &str,
    ) -> Result<crate::thread_usage::ThreadUsageView, ApiError> {
        get_thread_usage(
            State(state.clone()),
            Principal {
                user_id: user_id.to_owned(),
            },
            Path(thread_id.to_string()),
        )
        .await
        .map(|Json(view)| view)
    }

    #[tokio::test]
    async fn aggregates_turns_steps_cache_and_context() {
        let (state, store) = state();
        let thread_id = ThreadId::now();
        create_thread(&store, thread_id).await;
        append_turn(&store, thread_id, 1, Some(usage(1_000, 100, 900, 2, 500))).await;
        append_turn(
            &store,
            thread_id,
            2,
            Some(usage(2_000, 200, 1_500, 3, 1_000)),
        )
        .await;

        let view = get(&state, thread_id, OWNER).await.expect("owner 可读");
        assert_eq!(view.turns, 2);
        assert_eq!(view.steps, 5);
        assert_eq!(view.input_tokens, 3_000);
        assert_eq!(view.output_tokens, 300);
        assert_eq!(view.cache_read_tokens, 2_400);
        assert_eq!(view.cache_write_tokens, 0);
        // 2400 / 3000
        assert!((view.cache_hit_ratio.expect("命中率") - 0.8).abs() < 1e-9);
        // 300 output / 1.5s
        assert!((view.tokens_per_sec.expect("tok/s") - 200.0).abs() < 1e-9);
        // 目录里的窗口 + 最后一个 run 的 input。
        assert_eq!(view.context_window, 65_536);
        assert_eq!(view.context_used_tokens, 2_000);
        assert!((view.context_used_pct.expect("占比") - 2_000.0 / 65_536.0).abs() < 1e-12);
        assert_eq!(view.model.as_deref(), Some("deepseek-chat"));
    }

    #[tokio::test]
    async fn a_failed_turn_keeps_its_place_but_contributes_no_usage() {
        let (state, store) = state();
        let thread_id = ThreadId::now();
        create_thread(&store, thread_id).await;
        append_turn(&store, thread_id, 1, Some(usage(1_000, 100, 800, 2, 500))).await;
        append_turn(&store, thread_id, 2, None).await;

        let view = get(&state, thread_id, OWNER).await.expect("owner 可读");
        assert_eq!(view.turns, 2, "失败回合也是一轮");
        assert_eq!(view.steps, 2);
        assert_eq!(view.input_tokens, 1_000);
        // 最近一次**有用量**的 run 仍是第一轮：失败回合不把上下文清零。
        assert_eq!(view.context_used_tokens, 1_000);
    }

    #[tokio::test]
    async fn no_runs_is_all_zero_and_null() {
        let (state, store) = state();
        let thread_id = ThreadId::now();
        create_thread(&store, thread_id).await;

        let view = get(&state, thread_id, OWNER).await.expect("owner 可读");
        assert_eq!(view.turns, 0);
        assert_eq!(view.steps, 0);
        assert_eq!(view.input_tokens, 0);
        assert_eq!(view.cache_hit_ratio, None);
        assert_eq!(view.tokens_per_sec, None);
        assert_eq!(view.context_used_tokens, 0);
        assert_eq!(view.context_used_pct, None);
        // 窗口仍来自目录：它是模型属性，不是 run 的统计。
        assert_eq!(view.context_window, 65_536);
    }

    #[tokio::test]
    async fn other_users_and_missing_threads_are_404() {
        let (state, store) = state();
        let thread_id = ThreadId::now();
        create_thread(&store, thread_id).await;

        // `thread_not_found` is the same structured 404 object the history
        // route returns; the handler never leaks whether the thread exists.
        let other = get(&state, thread_id, "user-bob").await;
        assert_eq!(
            other.expect_err("别人的线程必须 404").status(),
            StatusCode::NOT_FOUND
        );

        let missing = get(&state, ThreadId::now(), OWNER).await;
        assert_eq!(
            missing.expect_err("不存在的线程必须 404").status(),
            StatusCode::NOT_FOUND
        );
    }

    /// 旧 run 的 `runs.usage` 没有 `steps` / `model_ms`：读成 0，接口不报错。
    #[tokio::test]
    async fn legacy_usage_without_new_fields_still_aggregates() {
        let (state, store) = state();
        let thread_id = ThreadId::now();
        create_thread(&store, thread_id).await;
        let legacy: Usage = serde_json::from_value(serde_json::json!({
            "input_tokens": 1_200,
            "output_tokens": 340,
            "cache_read_tokens": 900,
            "cache_write_tokens": 50,
            "estimated": false,
        }))
        .expect("旧 usage 可读");
        append_turn(&store, thread_id, 1, Some(legacy)).await;

        let view = get(&state, thread_id, OWNER).await.expect("旧数据不 500");
        assert_eq!(view.turns, 1);
        assert_eq!(view.steps, 0);
        assert_eq!(view.input_tokens, 1_200);
        assert_eq!(view.output_tokens, 340);
        assert_eq!(view.tokens_per_sec, None, "没有计时就没有速率");
        assert!((view.cache_hit_ratio.expect("命中率") - 0.75).abs() < 1e-9);
        assert_eq!(view.context_used_tokens, 1_200);
    }
}
