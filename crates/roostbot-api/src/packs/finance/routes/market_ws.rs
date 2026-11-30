//! 行情 WebSocket：`GET /ws/v1/market-data/{market}?symbols=a,b`（+ `status`）。
//!
//! 这是 `roostbot-market-stream` 的传输层：兴趣集合、分片 poller、快照与
//! tick 的产生都在那个 crate 里，这里只做「鉴权之外的握手 + 帧收发 + 释放」。
//!
//! ## 协议（v1，单向为主）
//!
//! 服务端 → 客户端：
//!
//! | `type` | 何时 | 字段 |
//! |---|---|---|
//! | `snapshot` | 建连后第一帧；客户端 `subscribe` 新 symbol 时补一帧 | `{market, as_of, symbols: [MarketSnapshot]}` |
//! | `tick` | 增量（每个 symbol 每次刷出一条） | `{symbol, market, price, change, change_pct, previous_close, open, high, low, volume, amount, vwap, bids, asks, ts, seq}` |
//! | `ping` | 心跳（默认 20s） | `{ts}` |
//! | `error` | 致命错误，发完即关 | `{code, message}` |
//!
//! 客户端 → 服务端（可选）：
//!
//! | 形状 | 含义 |
//! |---|---|
//! | `{"action":"subscribe","symbols":["AAPL"]}` | 追加订阅（已订阅的忽略） |
//! | `{"action":"unsubscribe","symbols":["AAPL"]}` | 退订并释放兴趣计数 |
//! | `{"type":"pong"}` | 心跳回执（只看作"客户端还活着"） |
//!
//! `?symbols=` 是**首帧订阅集合**；连上后还可以用 `subscribe` 追加。同一
//! symbol 在一条连接里只算一次 watcher，所以 URL 与 `subscribe` 里的重复不会
//! 放大上游负载。
//!
//! ## 降级
//!
//! `AppState::market_stream == None`（开关没开 / Redis 连不上）→ **503
//! `market_ws_unavailable`**，刻意不是 404：路由存在，只是这台部署没有推送。
//! 前端据此继续 HTTP 轮询（见 `docs/design/market-streaming.md`）。
//!
//! ## 为什么 `{market}` 只接受 `stock`
//!
//! poller 只拉 `SnapshotKind::Stocks`（指数快照是另一个上游形状，见设计文档
//! "已知限制"）。接受 `index` 却不给它数据比 400 更糟，所以 v1 明确拒绝。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, Path, Query, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use axum::routing::get;
use futures_util::{Sink, SinkExt, Stream, StreamExt};
use roostbot_market_stream::{
    ClientMessage, MarketStream, PendingTicks, error_frame, normalize_symbols, parse_symbol_list,
    ping_frame, snapshot_frame, tick_frame,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;
use tokio::time::MissedTickBehavior;

use crate::error::ApiError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    // 静态段优先于 `{market}`（matchit 的静态优先）。
    route(Method::GET, "/ws/v1/market-data/status", || get(status)),
    // 旧前端的行情聚合入口（issue #203）：与 `/{market}` 是**同一条流**，
    // 复用同一份分片 / 兴趣集合 / 首帧快照与 tick 协议，只是路径多一段
    // `aggregates`（`apps/web/.../MarketView/utils/api.ts`）。
    route(
        Method::GET,
        "/ws/v1/market-data/aggregates/{market}",
        || get(stream_market_data),
    ),
    route(Method::GET, "/ws/v1/market-data/{market}", || {
        get(stream_market_data)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 查询参数：`?symbols=a,b`（首帧订阅集合）。
#[derive(Debug, Deserialize)]
pub struct StreamQuery {
    symbols: Option<String>,
}

/// 这条部署的推送是否可用（`features.market_ws` 的能力位与 `/status` 共用）。
#[must_use]
pub fn available(state: &AppState) -> bool {
    state.market_stream.is_some()
}

fn unavailable() -> ApiError {
    ApiError::service_unavailable_with(json!({
        "code": "market_ws_unavailable",
        "message": "行情实时推送未启用（需要 ROOSTBOT_MARKET_WS=1 且 Redis 可达）；请继续使用 HTTP 轮询",
    }))
}

/// `{market}` 的 v1 取值：只支持 `stock`（见模块文档）。
fn normalize_market(raw: &str) -> Result<&'static str, ApiError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "stock" | "stocks" | "equity" => Ok("stock"),
        other => Err(ApiError::bad_request_with(json!({
            "code": "unsupported_market",
            "message": format!("行情推送 v1 只支持 stock，收到 {other:?}"),
            "supported": ["stock"],
        }))),
    }
}

/// `GET /ws/v1/market-data/status` —— 推送能力探测。
///
/// 老前端用它做握手前预检（`enabled !== false`）；新前端（`useMarketDataWS`）
/// 不再预检，直接连、失败按重连退避。这个接口保留给运维与测试：
/// **不是**行情读接口，不要求鉴权（与行情 HTTP 面一致）。
async fn status(State(state): State<AppState>) -> Json<Value> {
    let stream = state.market_stream.as_ref();
    Json(json!({
        "enabled": stream.is_some(),
        "connections": stream.map_or(0, |service| service.connections()),
        "shards": stream.map_or(0, |service| service.config().shards),
        "max_symbols": stream.map_or(0, |service| service.config().max_symbols),
        // 写缓冲满丢掉的帧（latest-wins 的正常代价，不是错误）。
        "dropped_frames": stream.map_or(0, |service| service.dropped_frames()),
    }))
}

/// `GET /ws/v1/market-data/{market}?symbols=a,b`。
async fn stream_market_data(
    State(state): State<AppState>,
    Path(market): Path<String>,
    Query(query): Query<StreamQuery>,
    request: Request,
) -> Result<Response, ApiError> {
    // 先校验部署能力与参数，**再**做 WebSocket 握手提取。
    //
    // 不把 `WebSocketUpgrade` 放进签名，是因为提取器在 handler 之前运行：
    // 一个普通 GET 会先拿到提取器的 426，永远看不到这里更准确的 503
    // `market_ws_unavailable` / 400 `symbols_required`。降级路径必须是
    // "路由存在、部署没有推送"，而不是一个握手错误的泛化回应。
    let Some(service) = state.market_stream.clone() else {
        return Err(unavailable());
    };
    let market = normalize_market(&market)?;
    let max = service.config().max_symbols;
    let symbols = parse_symbol_list(query.symbols.as_deref(), max).map_err(|_| {
        ApiError::bad_request_with(json!({
            "code": "too_many_symbols",
            "message": format!("单条连接最多订阅 {max} 个 symbol"),
            "max_symbols": max,
        }))
    })?;
    if symbols.is_empty() {
        return Err(ApiError::bad_request_with(json!({
            "code": "symbols_required",
            "message": "缺少 ?symbols=a,b（首帧订阅集合不能为空）",
        })));
    }
    let (mut parts, _body) = request.into_parts();
    let upgrade = WebSocketUpgrade::from_request_parts(&mut parts, &state)
        .await
        .map_err(|rejection| ApiError::Structured {
            status: StatusCode::UPGRADE_REQUIRED,
            message: "WebSocket 握手无效".to_owned(),
            detail: json!({
                "code": "upgrade_required",
                "message": "需要 WebSocket Upgrade 握手（Connection: Upgrade / Upgrade: websocket）",
                "reason": rejection.to_string(),
            }),
        })?;
    Ok(upgrade.on_upgrade(move |socket| run_session(socket, service, market, symbols)))
}

/// 一条连接的生命周期：登记连接数 → 跑会话 → **一定释放兴趣计数**。
///
/// 释放放在这里（而不是只在正常分支）：进程内 panic / 写失败 / 客户端拔线都
/// 会走到 `session` 返回，否则 poller 会为一个没人看的 symbol 永远打上游。
async fn run_session(
    socket: WebSocket,
    service: Arc<MarketStream>,
    market: &'static str,
    symbols: Vec<String>,
) {
    service.connection_opened();
    let (mut sink, mut stream) = socket.split();
    let held = session(&mut sink, &mut stream, &service, market, symbols).await;
    if !held.is_empty()
        && let Err(err) = service.unsubscribe_symbols(&held).await
    {
        tracing::warn!(error = %err, "行情 WS 断开时释放兴趣失败（宽限期过后会自动清理）");
    }
    service.connection_closed();
}

/// 会话主体（不依赖真实 WebSocket：单测用 channel 适配 `Sink` / `Stream`）。
///
/// 返回断开时仍持有的 symbol（调用方负责释放）。
async fn session<S, R>(
    sink: &mut S,
    stream: &mut R,
    service: &Arc<MarketStream>,
    market: &str,
    initial: Vec<String>,
) -> Vec<String>
where
    S: Sink<Message, Error = axum::Error> + Unpin,
    R: Stream<Item = Result<Message, axum::Error>> + Unpin,
{
    let config = service.config().clone();
    let mut known: HashSet<String> = HashSet::new();
    let mut held: Vec<String> = Vec::new();

    // 先登记兴趣：poller 下一轮就会为这些 symbol 拉上游。
    if let Err(err) = service.subscribe_symbols(&initial).await {
        tracing::warn!(error = %err, "行情 WS 订阅兴趣失败");
        let _ = send_error(
            sink,
            "market_ws_unavailable",
            "行情推送后端不可用（Redis）",
            config.write_timeout,
        )
        .await;
        return Vec::new();
    }
    known.extend(initial.iter().cloned());
    held.extend(initial);

    // 首帧：现有快照；缺的由 `first_snapshot` 等 poller 一小会儿或补占位行。
    match service.first_snapshot(&held).await {
        Ok(rows) => {
            match write_frame(sink, snapshot_frame(market, &rows), config.write_timeout).await {
                FrameWrite::Sent => {}
                // 连首帧都写不进写缓冲：这个客户端已经不读了，不要占着会话。
                FrameWrite::Dropped => {
                    service.frame_dropped(1);
                    return held;
                }
                FrameWrite::Closed => return held,
            }
        }
        Err(err) => {
            tracing::warn!(error = %err, "行情 WS 首帧快照读取失败");
            let _ = send_error(
                sink,
                "market_ws_unavailable",
                "首帧快照读取失败",
                config.write_timeout,
            )
            .await;
            return held;
        }
    }

    let mut ticks = service.subscribe_ticks();
    let mut pending = PendingTicks::default();
    let mut flush = tokio::time::interval_at(
        tokio::time::Instant::now() + config.flush_interval,
        config.flush_interval,
    );
    flush.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut heartbeat = tokio::time::interval_at(
        tokio::time::Instant::now() + config.heartbeat,
        config.heartbeat,
    );
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_seen = Instant::now();

    loop {
        tokio::select! {
            // 客户端消息。
            message = stream.next() => {
                let Some(message) = message else { break };
                let Ok(message) = message else { break };
                last_seen = Instant::now();
                match message {
                    Message::Text(text) => {
                        let Ok(client) = serde_json::from_str::<ClientMessage>(text.as_str()) else {
                            // 未知 / 非法上行消息忽略：v1 只认 subscribe / unsubscribe / pong。
                            continue;
                        };
                        match client.action.as_deref() {
                            Some("subscribe") => {
                                let wanted = normalize_symbols(&client.symbols);
                                let fresh: Vec<String> =
                                    wanted.into_iter().filter(|symbol| !known.contains(symbol)).collect();
                                if fresh.is_empty() {
                                    continue;
                                }
                                if known.len() + fresh.len() > config.max_symbols {
                                    let _ = send_error(
                                        sink,
                                        "too_many_symbols",
                                        &format!("单条连接最多订阅 {} 个 symbol", config.max_symbols),
                                        config.write_timeout,
                                    )
                                    .await;
                                    return held;
                                }
                                if let Err(err) = service.subscribe_symbols(&fresh).await {
                                    tracing::warn!(error = %err, "行情 WS 追订失败");
                                    let _ = send_error(
                                        sink,
                                        "market_ws_unavailable",
                                        "订阅失败（Redis）",
                                        config.write_timeout,
                                    )
                                    .await;
                                    return held;
                                }
                                known.extend(fresh.iter().cloned());
                                // 追订的 symbol 立刻给一帧快照，前端不必等下一轮 poll。
                                match service.first_snapshot(&fresh).await {
                                    Ok(rows) => {
                                        match write_frame(
                                            sink,
                                            snapshot_frame(market, &rows),
                                            config.write_timeout,
                                        )
                                        .await
                                        {
                                            FrameWrite::Sent => {}
                                            // 慢客户端：这一帧没了，tick 会带同样的当日字段补上。
                                            FrameWrite::Dropped => service.frame_dropped(1),
                                            FrameWrite::Closed => return held,
                                        }
                                    }
                                    Err(err) => tracing::warn!(error = %err, "追订首帧失败"),
                                }
                                held.extend(fresh);
                            }
                            Some("unsubscribe") => {
                                let wanted = normalize_symbols(&client.symbols);
                                let gone: Vec<String> = wanted
                                    .into_iter()
                                    .filter(|symbol| known.remove(symbol))
                                    .collect();
                                if gone.is_empty() {
                                    continue;
                                }
                                held.retain(|symbol| !gone.contains(symbol));
                                for symbol in &gone {
                                    pending.remove(symbol);
                                }
                                if let Err(err) = service.unsubscribe_symbols(&gone).await {
                                    tracing::warn!(error = %err, "行情 WS 退订释放失败");
                                }
                            }
                            // `pong` 等：last_seen 已经刷新，无状态变化。
                            _ => {}
                        }
                    }
                    Message::Ping(payload) => {
                        // 浏览器不会发 ping；代理/客户端库会。回 pong 保持连接。
                        // 同样按写预算来：写不出去就丢掉这一帧，不让控制帧把会话挂住。
                        match tokio::time::timeout(
                            config.write_timeout,
                            sink.send(Message::Pong(payload)),
                        )
                        .await
                        {
                            Ok(Ok(())) => {}
                            Ok(Err(_)) => break,
                            Err(_) => service.frame_dropped(1),
                        }
                    }
                    Message::Pong(_) | Message::Binary(_) | Message::Close(_) => {}
                }
            }
            // 节点内广播（Redis Pub/Sub → broadcast）。
            tick = ticks.recv() => {
                match tick {
                    Ok(tick) => {
                        if known.contains(&tick.symbol) {
                            pending.insert(tick);
                        }
                    }
                    // 慢连接：丢掉积压，只保留之后的最新值（latest-wins）。
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => break,
                }
            }
            // 合并刷出：同 symbol 的多次更新只发最新一条。
            _ = flush.tick() => {
                let drained = pending.drain();
                let total = drained.len();
                let mut written = 0usize;
                for tick in drained {
                    match write_frame(sink, tick_frame(&tick), config.write_timeout).await {
                        FrameWrite::Sent => written += 1,
                        // 写缓冲满：本轮剩下的帧一起丢掉。下一个刷出周期带的是
                        // 更新的值（latest-wins），逐个重试只会让慢客户端更慢。
                        FrameWrite::Dropped => break,
                        FrameWrite::Closed => {
                            service.frame_dropped((total - written) as u64);
                            return held;
                        }
                    }
                }
                if written < total {
                    service.frame_dropped((total - written) as u64);
                }
            }
            _ = heartbeat.tick() => {
                if last_seen.elapsed() > config.client_timeout {
                    let _ = send_error(
                        sink,
                        "idle_timeout",
                        "客户端长时间未响应心跳",
                        config.write_timeout,
                    )
                    .await;
                    break;
                }
                match write_frame(sink, ping_frame(), config.write_timeout).await {
                    FrameWrite::Sent => {}
                    // 心跳都写不出去：客户端不读了，但连接先留着，让 idle_timeout 收口。
                    FrameWrite::Dropped => service.frame_dropped(1),
                    FrameWrite::Closed => break,
                }
            }
        }
    }
    held
}

/// 一帧写 socket 的结果。
enum FrameWrite {
    /// 写进缓冲。
    Sent,
    /// 写预算用完（写缓冲满 / 客户端不读）：这一帧没了，连接可能还活着。
    Dropped,
    /// socket 写失败：连接已坏。
    Closed,
}

/// 在 `budget` 内把一帧写进 sink。
///
/// 超时不是错误：说明这个客户端读得比我们发得慢，丢帧（latest-wins）比阻塞
/// 会话好。取消 `SinkExt::send` 是安全的——帧在 `start_send` 里整体交给底层
/// （tungstenite 自己维护半写缓冲），await 点被取消不会留下半个 JSON 帧。
async fn write_frame<S>(sink: &mut S, frame: String, budget: Duration) -> FrameWrite
where
    S: Sink<Message, Error = axum::Error> + Unpin,
{
    match tokio::time::timeout(budget, sink.send(Message::Text(frame.into()))).await {
        Ok(Ok(())) => FrameWrite::Sent,
        Ok(Err(_)) => FrameWrite::Closed,
        Err(_) => FrameWrite::Dropped,
    }
}

async fn send_error<S>(sink: &mut S, code: &str, message: &str, budget: Duration) -> FrameWrite
where
    S: Sink<Message, Error = axum::Error> + Unpin,
{
    write_frame(sink, error_frame(code, message), budget).await
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use axum::response::IntoResponse;
    use http_body_util::BodyExt;
    use roostbot_core::{Env, Settings};
    use roostbot_market_stream::{MarketSnapshot, StreamConfig, Tick};
    use tokio::sync::mpsc;
    use tower::ServiceExt;

    use super::*;

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir()
                .join(format!("roostbot-market-ws-{}", uuid::Uuid::now_v7())),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn config() -> StreamConfig {
        StreamConfig {
            shards: 1,
            // 没有快照时首帧不要等 800ms；单测里"等一小会儿"就是 10ms。
            first_snapshot_wait: std::time::Duration::from_millis(10),
            ..StreamConfig::default()
        }
    }

    fn state_with_stream(stream: Option<Arc<MarketStream>>) -> AppState {
        let mut state = AppState::builder(settings(), None).build();
        state.market_stream = stream;
        state
    }

    fn snapshot(symbol: &str, price: f64) -> MarketSnapshot {
        MarketSnapshot {
            symbol: symbol.to_owned(),
            market: "us".to_owned(),
            name: Some(format!("{symbol} Inc.")),
            price: Some(price),
            change: Some(1.0),
            change_pct: Some(0.5),
            previous_close: Some(price - 1.0),
            ..MarketSnapshot::default()
        }
    }

    fn tick(symbol: &str, price: f64, seq: u64) -> Tick {
        Tick {
            symbol: symbol.to_owned(),
            market: "us".to_owned(),
            price,
            change: Some(0.5),
            change_pct: Some(0.25),
            previous_close: Some(price - 0.5),
            open: Some(price - 1.0),
            high: Some(price + 1.0),
            low: Some(price - 2.0),
            volume: Some(1_000),
            amount: Some(price * 1_000.0),
            vwap: Some(price),
            bids: None,
            asks: None,
            ts: 1_700_000_000_000,
            seq,
        }
    }

    // ---- 会话单测：channel 适配 Sink / Stream，不需要真 WebSocket ----

    struct ChannelSink(mpsc::UnboundedSender<Message>);

    impl Sink<Message> for ChannelSink {
        type Error = axum::Error;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn start_send(self: Pin<&mut Self>, item: Message) -> Result<(), Self::Error> {
            self.0
                .send(item)
                .map_err(|_| axum::Error::new(std::io::Error::other("测试通道已关闭")))
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    struct ChannelStream(mpsc::UnboundedReceiver<Message>);

    impl Stream for ChannelStream {
        type Item = Result<Message, axum::Error>;

        fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let this = self.get_mut();
            this.0.poll_recv(cx).map(|message| message.map(Ok))
        }
    }

    /// 写缓冲满的客户端：前 `stall_after` 帧能写出去（首帧 snapshot），
    /// 之后 `poll_ready` 永远 `Pending`——与"TCP 发送窗口满、客户端不读"
    /// 同形，且**不注册 waker**，只有写预算的超时能把它打断。
    struct StallingSink {
        sent: usize,
        stall_after: usize,
    }

    impl Sink<Message> for StallingSink {
        type Error = axum::Error;

        fn poll_ready(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            if self.sent >= self.stall_after {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        }

        fn start_send(self: Pin<&mut Self>, _item: Message) -> Result<(), Self::Error> {
            self.get_mut().sent += 1;
            Ok(())
        }

        fn poll_flush(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_close(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<(), Self::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    struct SessionHandle {
        frames: mpsc::UnboundedReceiver<Message>,
        input: mpsc::UnboundedSender<Message>,
        task: tokio::task::JoinHandle<Vec<String>>,
    }

    fn start_session(service: Arc<MarketStream>, symbols: Vec<String>) -> SessionHandle {
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let mut sink = ChannelSink(out_tx);
            let mut stream = ChannelStream(in_rx);
            session(&mut sink, &mut stream, &service, "stock", symbols).await
        });
        SessionHandle {
            frames: out_rx,
            input: in_tx,
            task,
        }
    }

    /// 与 `run_session` 一样在断开时释放兴趣（生产路径：会话返回 held →
    /// unsubscribe → connection_closed）。用于连接生命周期用例。
    fn start_managed_session(service: Arc<MarketStream>, symbols: Vec<String>) -> SessionHandle {
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let mut sink = ChannelSink(out_tx);
            let mut stream = ChannelStream(in_rx);
            let held = session(&mut sink, &mut stream, &service, "stock", symbols).await;
            service.unsubscribe_symbols(&held).await.unwrap();
            Vec::new()
        });
        SessionHandle {
            frames: out_rx,
            input: in_tx,
            task,
        }
    }

    async fn next_frame(handle: &mut SessionHandle) -> Value {
        let message = tokio::time::timeout(std::time::Duration::from_secs(1), handle.frames.recv())
            .await
            .expect("1s 内应收到一帧")
            .expect("通道不应关闭");
        let text = message.to_text().expect("WS 文本帧");
        serde_json::from_str(text).expect("帧是合法 JSON")
    }

    #[tokio::test]
    async fn first_frame_is_the_snapshot_and_ticks_follow_incrementally() {
        let service = MarketStream::memory(config());
        service
            .store_snapshot(&snapshot("AAPL", 190.0))
            .await
            .unwrap();
        let mut handle = start_session(service.clone(), vec!["AAPL".to_owned()]);

        let first = next_frame(&mut handle).await;
        assert_eq!(first["type"], "snapshot");
        assert_eq!(first["market"], "stock");
        assert_eq!(first["symbols"][0]["symbol"], "AAPL");
        assert_eq!(first["symbols"][0]["price"], 190.0);
        assert_eq!(service.watchers("AAPL").await.unwrap(), 1);

        service.publish_tick(&tick("AAPL", 191.5, 7)).await.unwrap();
        let next = next_frame(&mut handle).await;
        assert_eq!(next["type"], "tick");
        assert_eq!(next["symbol"], "AAPL");
        assert_eq!(next["price"], 191.5);
        assert_eq!(next["change_pct"], 0.25);
        assert_eq!(next["seq"], 7);
        // tick 自带当日 OHLC / 量额 / VWAP，前端不必依赖首帧是否到过。
        assert_eq!(next["open"], 190.5);
        assert_eq!(next["high"], 192.5);
        assert_eq!(next["volume"], 1_000);
        assert_eq!(next["amount"], 191_500.0);
        assert_eq!(next["vwap"], 191.5);

        // 客户端断开 → 会话结束，把"仍持有的 symbol"交回调用方释放
        // （`run_session` 负责 unsubscribe；会话自己不重复做）。
        drop(handle.input);
        let held = handle.task.await.expect("会话任务不 panic");
        assert_eq!(held, vec!["AAPL".to_owned()]);
    }

    #[tokio::test]
    async fn subscribe_unsubscribe_move_the_interest_count() {
        let service = MarketStream::memory(config());
        let mut handle = start_session(service.clone(), vec!["AAPL".to_owned()]);
        assert_eq!(next_frame(&mut handle).await["type"], "snapshot");

        handle
            .input
            .send(Message::Text(
                json!({"action":"subscribe","symbols":["msft","MSFT","AAPL"]})
                    .to_string()
                    .into(),
            ))
            .unwrap();
        // 追订的 symbol 立刻拿到一帧快照（占位行也算）。
        let frame = next_frame(&mut handle).await;
        assert_eq!(frame["type"], "snapshot");
        assert_eq!(frame["symbols"][0]["symbol"], "MSFT");
        assert_eq!(service.watchers("MSFT").await.unwrap(), 1);
        assert_eq!(service.watchers("AAPL").await.unwrap(), 1, "重复订阅不 +1");

        handle
            .input
            .send(Message::Text(
                json!({"action":"unsubscribe","symbols":["MSFT"]})
                    .to_string()
                    .into(),
            ))
            .unwrap();
        // 让会话处理那条消息后再断言（buffer 里可能还有 ping/snapshot）。
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(service.watchers("MSFT").await.unwrap(), 0, "退订归零");
        assert_eq!(
            service.watchers("AAPL").await.unwrap(),
            1,
            "其它 symbol 不受影响"
        );

        // 退订后不再转发该 symbol 的 tick。
        service.publish_tick(&tick("MSFT", 1.0, 1)).await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(200), handle.frames.recv())
                .await
                .is_err(),
            "退订后不该再收到 MSFT 的 tick"
        );
    }

    #[tokio::test]
    async fn a_reconnect_gets_a_fresh_snapshot_and_releases_on_close() {
        let service = MarketStream::memory(config());
        service
            .store_snapshot(&snapshot("AAPL", 100.0))
            .await
            .unwrap();

        let mut first = start_managed_session(service.clone(), vec!["AAPL".to_owned()]);
        assert_eq!(next_frame(&mut first).await["symbols"][0]["price"], 100.0);
        drop(first.input);
        first.task.await.unwrap();
        assert_eq!(service.watchers("AAPL").await.unwrap(), 0, "断开后释放");

        // 行情走了：重连的首帧必须是新值，不是旧快照。
        service
            .store_snapshot(&snapshot("AAPL", 120.0))
            .await
            .unwrap();
        let mut second = start_managed_session(service.clone(), vec!["AAPL".to_owned()]);
        let frame = next_frame(&mut second).await;
        assert_eq!(frame["type"], "snapshot");
        assert_eq!(frame["symbols"][0]["price"], 120.0);
        assert_eq!(service.watchers("AAPL").await.unwrap(), 1);
        drop(second.input);
        second.task.await.unwrap();
        assert_eq!(service.watchers("AAPL").await.unwrap(), 0, "再次断开也释放");
    }

    #[tokio::test]
    async fn unknown_upstream_messages_are_ignored() {
        let service = MarketStream::memory(config());
        let mut handle = start_session(service.clone(), vec!["AAPL".to_owned()]);
        assert_eq!(next_frame(&mut handle).await["type"], "snapshot");
        handle.input.send(Message::Text("not-json".into())).unwrap();
        handle
            .input
            .send(Message::Text(json!({"type":"pong"}).to_string().into()))
            .unwrap();
        service.publish_tick(&tick("AAPL", 5.0, 2)).await.unwrap();
        let frame = next_frame(&mut handle).await;
        assert_eq!(frame["type"], "tick");
        assert_eq!(frame["price"], 5.0);
    }

    #[tokio::test]
    async fn a_slow_client_drops_frames_without_blocking_anyone() {
        // 写预算 10ms、心跳 20ms、60ms 没上行就收口：整个用例亚秒级结束。
        let service = MarketStream::memory(StreamConfig {
            shards: 1,
            first_snapshot_wait: std::time::Duration::from_millis(5),
            flush_interval: std::time::Duration::from_millis(10),
            write_timeout: std::time::Duration::from_millis(10),
            heartbeat: std::time::Duration::from_millis(20),
            client_timeout: std::time::Duration::from_millis(60),
            ..StreamConfig::default()
        });

        // 一个正常客户端：慢客户端不能影响它的帧。
        let mut healthy = start_session(service.clone(), vec!["AAPL".to_owned()]);
        assert_eq!(next_frame(&mut healthy).await["type"], "snapshot");

        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let slow_service = service.clone();
        let slow = tokio::spawn(async move {
            // 首帧写得出去，之后写缓冲满。
            let mut sink = StallingSink {
                sent: 0,
                stall_after: 1,
            };
            let mut stream = ChannelStream(in_rx);
            session(
                &mut sink,
                &mut stream,
                &slow_service,
                "stock",
                vec!["AAPL".to_owned()],
            )
            .await
        });

        service.publish_tick(&tick("AAPL", 191.0, 1)).await.unwrap();
        // 正常客户端照常收到 tick（慢客户端没有拖住广播 / 会话）。
        let frame = next_frame(&mut healthy).await;
        assert_eq!(frame["type"], "tick");
        assert_eq!(frame["price"], 191.0);

        // 慢客户端：写超时 → 丢帧；心跳写不出去 → 静默超时后会话自己结束，
        // 而不是把任务永久挂在 `sink.send` 上。
        let held = tokio::time::timeout(std::time::Duration::from_secs(2), slow)
            .await
            .expect("慢客户端会话必须写预算/超时收口，不能挂住")
            .expect("会话任务不 panic");
        assert_eq!(held, vec!["AAPL".to_owned()]);
        assert!(
            service.dropped_frames() > 0,
            "写不出去的帧要计入 dropped_frames（/status 可观测）"
        );
        drop(in_tx);
    }

    #[tokio::test]
    async fn status_counts_connections_and_dropped_frames() {
        let service = MarketStream::memory(config());
        service.connection_opened();
        service.frame_dropped(3);
        let app = crate::router::router(state_with_stream(Some(service)));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/ws/v1/market-data/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(response).await;
        assert_eq!(body["connections"], 1);
        assert_eq!(body["dropped_frames"], 3);
    }

    // ---- 路由单测：握手前的能力与参数校验 ----

    fn upgrade_request(uri: &str) -> Request<Body> {
        Request::builder()
            .method("GET")
            .uri(uri)
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .body(Body::empty())
            .expect("构造握手请求")
    }

    async fn body_json(response: axum::response::Response) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    }

    #[tokio::test]
    async fn without_a_stream_the_route_answers_503_market_ws_unavailable() {
        let app = crate::router::router(state_with_stream(None));
        let response = app
            .oneshot(upgrade_request("/ws/v1/market-data/stock?symbols=AAPL"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = body_json(response).await;
        assert_eq!(body["detail"]["code"], "market_ws_unavailable");
        assert!(
            body["detail"]["message"]
                .as_str()
                .is_some_and(|text| text.contains("轮询")),
            "降级文案要告诉调用方继续轮询：{body}"
        );
    }

    #[tokio::test]
    async fn status_reports_whether_push_is_available() {
        let app = crate::router::router(state_with_stream(None));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/ws/v1/market-data/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["enabled"], false);

        let service = MarketStream::memory(config());
        let app = crate::router::router(state_with_stream(Some(service)));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/ws/v1/market-data/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = body_json(response).await;
        assert_eq!(body["enabled"], true);
        assert_eq!(body["shards"], 1);
    }

    #[tokio::test]
    async fn unsupported_markets_and_missing_symbol_lists_are_400s() {
        let service = MarketStream::memory(config());
        let app = crate::router::router(state_with_stream(Some(service)));
        let response = app
            .clone()
            .oneshot(upgrade_request("/ws/v1/market-data/crypto?symbols=BTC"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_json(response).await["detail"]["code"],
            "unsupported_market"
        );

        let response = app
            .oneshot(upgrade_request("/ws/v1/market-data/stock"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_json(response).await["detail"]["code"],
            "symbols_required"
        );
    }

    #[tokio::test]
    async fn the_symbol_list_is_capped_by_config() {
        let service = MarketStream::memory(StreamConfig {
            max_symbols: 2,
            ..config()
        });
        let app = crate::router::router(state_with_stream(Some(service)));
        let response = app
            .oneshot(upgrade_request(
                "/ws/v1/market-data/stock?symbols=AAPL,MSFT,TSLA",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = body_json(response).await;
        assert_eq!(body["detail"]["code"], "too_many_symbols");
        assert_eq!(body["detail"]["max_symbols"], 2);
    }

    /// issue #203：旧前端的 `/aggregates/{market}` 是同一条流，不是另一个协议。
    #[tokio::test]
    async fn aggregates_path_is_an_alias_of_the_market_stream() {
        // 能力关闭：同样 503（证明路由存在并走进同一个 handler，而不是 404）。
        let app = crate::router::router(state_with_stream(None));
        let response = app
            .oneshot(upgrade_request(
                "/ws/v1/market-data/aggregates/stock?symbols=AAPL",
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body_json(response).await["detail"]["code"],
            "market_ws_unavailable"
        );

        // 能力开启：参数校验与 `/{market}` 完全一致。
        let service = MarketStream::memory(config());
        let app = crate::router::router(state_with_stream(Some(service)));
        let response = app
            .oneshot(upgrade_request("/ws/v1/market-data/aggregates/stock"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_json(response).await["detail"]["code"],
            "symbols_required"
        );
    }

    #[tokio::test]
    async fn unavailable_is_also_a_response_not_a_panic() {
        // 走一次 IntoResponse：503 的 detail 形状与前面的断言保持一致。
        let response = unavailable().into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
