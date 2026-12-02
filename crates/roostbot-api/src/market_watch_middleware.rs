//! Ambient `<market-watch>` injection for `watch_market`.
//!
//! The tool only registers symbols. This middleware reads them before each
//! model call and appends a tail message with the latest quote block, throttled
//! to roughly one update per 25 seconds. It is deliberately ephemeral: the
//! block is not written to items, so history replay does not accumulate stale
//! prices.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use roostbot_agent::message::Message;
use roostbot_agent::middleware::{Flow, Middleware, TurnCtx};
use roostbot_agent::model::ModelRequest;
use roostbot_core::ThreadId;
use roostbot_finance_tools::{MarketKind, MarketRequest};

use crate::state::AppState;

const STAMP: &str = "<market-watch>";
const THROTTLE: Duration = Duration::from_secs(25);

#[derive(Debug)]
pub(crate) struct MarketWatchMiddleware {
    state: AppState,
    thread_id: ThreadId,
    user_id: String,
    last: Mutex<Option<Instant>>,
}

impl MarketWatchMiddleware {
    pub(crate) fn new(state: AppState, thread_id: ThreadId, user_id: String) -> Self {
        Self {
            state,
            thread_id,
            user_id,
            last: Mutex::new(None),
        }
    }
}

#[async_trait]
impl Middleware for MarketWatchMiddleware {
    fn name(&self) -> &'static str {
        "market_watch"
    }

    async fn before_model(&self, _ctx: &mut TurnCtx<'_>, request: &mut ModelRequest) -> Flow {
        let now = Instant::now();
        if self
            .last
            .lock()
            .ok()
            .and_then(|slot| *slot)
            .is_some_and(|last| now.duration_since(last) < THROTTLE)
        {
            return Flow::Continue;
        }
        let symbols = match self
            .state
            .stores
            .thread_meta
            .market_watch(self.thread_id, &self.user_id)
            .await
        {
            Ok(symbols) if !symbols.is_empty() => symbols,
            _ => return Flow::Continue,
        };
        let Some(gateway) = crate::market_tools::deps(&self.state).gateway() else {
            return Flow::Continue;
        };
        let Ok(reply) = gateway
            .fetch(MarketRequest::Snapshots {
                kind: MarketKind::Stocks,
                symbols,
            })
            .await
        else {
            return Flow::Continue;
        };
        let data = reply.data.to_string();
        let data: String = data.chars().take(4_000).collect();
        let text = format!(
            "{STAMP}\n{}\nstale={} source={}\n{data}\n</market-watch>",
            reply.as_of, reply.stale, reply.source
        );
        request.messages.push(Message::user(text));
        if let Ok(mut slot) = self.last.lock() {
            *slot = Some(now);
        }
        Flow::Continue
    }
}
