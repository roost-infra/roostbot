//! 每日市场洞察（#202，P2 of #199）：`/api/v1/insights/{today,generate,{id}}`。
//!
//! 前端 Dashboard 的洞察卡（`web/src/pages/Dashboard/utils/api.ts:474-489`）：
//! - `GET /insights/today` → `{insights: [卡片], count}`；
//! - `GET /insights/{market_insight_id}` → 详情（含 `content` / `sources`）；
//! - `POST /insights/generate` → 返回生成结果，前端按 `market_insight_id` 轮询详情。
//!
//! ## 幂等与缓存
//!
//! 生成权由存储层的 `unique (user_id, generation_key)` 抢（迁移 0050，
//! ADR 0033）。`generation_key = personalized:<UTC 日期>`，所以：
//! - 当天已生成 → 直接返回缓存，不调模型；
//! - 另一个请求正在生成 → 409（前端显示"正在生成"），不并发烧钱；
//! - 失败 / 超时未完成 → 下一次 generate 接管重试。
//!
//! ## 内容
//!
//! 模型请求的 user 消息带 `<runtime_context>`（与 #188 的 runtime context 同口径）：
//! 时钟、用户持仓、自选股，以及这些标的的实时行情（`MarketProvider::snapshots`）。
//! 行情拿不到时不伪造数字：把 `market_data_error` 一并交给模型，生成仍可完成。

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::Method;
use axum::routing::{get, post};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use roostbot_agent::message::Message;
use roostbot_agent::model::ModelRequest;
use roostbot_market::SnapshotKind;
use roostbot_store::{
    ClaimOutcome, GENERATION_STALE_SECS, InsightCompletion, InsightRecord, InsightStoreError,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::{Principal, plan_tier};
use crate::error::ApiError;
use crate::error::insight::InsightError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/insights/today", || get(today)),
    route(Method::POST, "/api/v1/insights/generate", || post(generate)),
    route(Method::GET, "/api/v1/insights/{market_insight_id}", || {
        get(detail)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

const KIND_PERSONALIZED: &str = "personalized";
const MAX_TODAY_INSIGHTS: usize = 20;
/// 一次请求最多取这么多标的的行情，避免 prompt 随持仓数量无限增长。
const MAX_CONTEXT_SYMBOLS: usize = 25;

const SYSTEM_PROMPT: &str = "\
你是一名严谨的投研助手。请基于用户持仓、自选股和给定的实时行情，写一篇今日个性化市场洞察。\n\
只输出一个 JSON 对象，不要 markdown、不要代码围栏、不要额外解释。JSON 字段：\n\
{\n\
  \"headline\": \"一句话标题（非空）\",\n\
  \"summary\": \"2-4 句摘要（非空）\",\n\
  \"topics\": [{\"text\": \"主题词\", \"trend\": \"up|down|neutral\"}],\n\
  \"content\": [{\"title\": \"小节标题\", \"body\": \"正文\", \"url\": \"可选链接\"}],\n\
  \"sources\": [{\"url\": \"给定数据中可验证的链接\", \"title\": \"可选来源名\"}]\n\
}\n\
要求：引用行情时只能使用 <runtime_context> 里给出的数字，不得编造价格、新闻或链接；\n\
没有把握的字段给空数组。用中文写作。";

// ---------------------------------------------------------------- handlers

/// `GET /api/v1/insights/today` —— 当前用户今天的完成洞察，最新在前。
pub async fn today(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, InsightError> {
    let rows = state
        .stores
        .insight
        .list_since(&principal.user_id, day_start(), MAX_TODAY_INSIGHTS)
        .await?;
    let insights: Vec<Value> = rows.iter().map(card_json).collect();
    Ok(Json(json!({
        "insights": insights,
        "count": insights.len(),
    })))
}

/// `GET /api/v1/insights/{market_insight_id}` —— 详情（越权 / 不存在同形 404）。
pub async fn detail(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(insight_id): AxumPath<String>,
) -> Result<Json<Value>, InsightError> {
    let Some(row) = state
        .stores
        .insight
        .get(&principal.user_id, &insight_id)
        .await?
    else {
        return Err(InsightError::NotFound);
    };
    Ok(Json(detail_json(&row)))
}

/// `POST /api/v1/insights/generate` —— 生成 / 复用今天这条个性化洞察。
pub async fn generate(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, InsightError> {
    // 用户行先存在：与其它写接口一致（PG 侧 users 外键 / 偏好读取都靠它）。
    state
        .stores
        .user
        .get_or_create(&principal.user_id)
        .await
        .map_err(ApiError::from)?;

    // 模型选择放在抢占之前：配置错误不该在库里留一条失败记录。
    let model_key = state.catalog.default_key().to_owned();
    let plan = plan_tier(state.stores.user.as_ref(), &principal).await;
    let resolved = state
        .catalog
        .resolve_for(&model_key, plan)
        .map_err(|err| crate::turn::model_unavailable(&model_key, &err))?;
    let model = state.model_factory.build(&resolved).map_err(|err| {
        tracing::error!(model = %model_key, error = %err, "洞察模型构造失败");
        state.mark_model_unavailable(&model_key);
        ApiError::ModelInitFailed {
            model: model_key.clone(),
            reason: err.to_string(),
        }
    })?;

    let generation_key = generation_key();
    let stale_before = Utc::now() - Duration::seconds(GENERATION_STALE_SECS);
    let claimed = state
        .stores
        .insight
        .claim(
            &principal.user_id,
            KIND_PERSONALIZED,
            &generation_key,
            stale_before,
        )
        .await?;

    let claimed = match claimed {
        ClaimOutcome::Completed(row) => return Ok(Json(detail_json(&row))),
        ClaimOutcome::InProgress(row) => {
            return Err(InsightError::InProgress { insight_id: row.id });
        }
        ClaimOutcome::Claimed(row) => row,
    };

    let insight_id = claimed.id.clone();
    let outcome = generate_content(&state, &principal.user_id, &model, &model_key).await;
    let completion = match outcome {
        Ok(completion) => completion,
        Err(GenerationError::Model(message)) => {
            tracing::warn!(insight_id = %insight_id, error = %message, "洞察模型调用失败");
            let _ = state.stores.insight.fail(&insight_id, &message).await;
            return Err(InsightError::GenerationFailed {
                insight_id,
                message: "洞察生成失败，请稍后重试".to_owned(),
            });
        }
        Err(GenerationError::InvalidOutput(message)) => {
            tracing::warn!(insight_id = %insight_id, error = %message, "洞察模型输出无法解析");
            let _ = state.stores.insight.fail(&insight_id, &message).await;
            return Err(InsightError::InvalidOutput {
                insight_id,
                message: "模型输出不是合法的洞察 JSON".to_owned(),
            });
        }
        Err(GenerationError::Store(err)) => {
            let _ = state
                .stores
                .insight
                .fail(&insight_id, &err.to_string())
                .await;
            return Err(InsightError::Store(err));
        }
    };

    let row = state
        .stores
        .insight
        .complete(&insight_id, completion)
        .await
        .map_err(|err| {
            tracing::warn!(insight_id = %insight_id, error = %err, "洞察落库失败");
            InsightError::Store(err)
        })?;
    Ok(Json(detail_json(&row)))
}

// ---------------------------------------------------------------- 生成

enum GenerationError {
    Model(String),
    InvalidOutput(String),
    Store(InsightStoreError),
}

/// 收集 runtime context、调模型、解析成结构化洞察。
async fn generate_content(
    state: &AppState,
    user_id: &str,
    model: &std::sync::Arc<dyn roostbot_agent::model::Model>,
    model_key: &str,
) -> Result<InsightCompletion, GenerationError> {
    let context = gather_context(state, user_id).await?;
    let request = ModelRequest {
        system: Some(SYSTEM_PROMPT.to_owned()),
        messages: vec![Message::user(render_prompt(&context))],
        tools: Vec::new(),
        temperature: Some(0.3),
        max_output_tokens: Some(1200),
    };
    let response = model
        .complete(&request)
        .await
        .map_err(|err| GenerationError::Model(err.to_string()))?;
    let Some(text) = response.text else {
        return Err(GenerationError::Model("模型没有返回文本".to_owned()));
    };
    let parsed = parse_output(&text).map_err(GenerationError::InvalidOutput)?;
    Ok(InsightCompletion {
        headline: parsed.headline,
        summary: parsed.summary,
        topics: Value::Array(parsed.topics),
        content: Value::Array(parsed.content),
        sources: Value::Array(parsed.sources),
        model: Some(model_key.to_owned()),
    })
}

/// 用户持仓 / 自选 + 行情。行情失败只记录，不拦生成。
struct RuntimeContext {
    holdings: Vec<Value>,
    watchlist: Vec<Value>,
    market: Vec<Value>,
    market_error: Option<String>,
}

async fn gather_context(
    state: &AppState,
    user_id: &str,
) -> Result<RuntimeContext, GenerationError> {
    let holdings = state
        .stores
        .user_center
        .list_holdings(user_id)
        .await
        .map_err(|err| {
            GenerationError::Store(InsightStoreError::Unavailable(format!(
                "读取持仓失败: {err}"
            )))
        })?
        .into_iter()
        .map(|holding| {
            json!({
                "symbol": holding.symbol,
                "shares": holding.shares,
                "cost_basis": holding.cost_basis,
                "currency": holding.currency,
            })
        })
        .collect::<Vec<_>>();

    // 与前端 `watchlistItems.ts` 的 `default` 同口径：列表第一条。
    let watchlists = state
        .stores
        .user_center
        .list_watchlists(user_id)
        .await
        .map_err(|err| {
            GenerationError::Store(InsightStoreError::Unavailable(format!(
                "读取自选股失败: {err}"
            )))
        })?;
    let mut watchlist = Vec::new();
    if let Some(first) = watchlists.first() {
        watchlist = state
            .stores
            .user_center
            .list_watchlist_items(user_id, &first.id)
            .await
            .map_err(|err| {
                GenerationError::Store(InsightStoreError::Unavailable(format!(
                    "读取自选股条目失败: {err}"
                )))
            })?
            .into_iter()
            .map(|item| json!({ "symbol": item.symbol, "note": item.note }))
            .collect();
    }

    let mut symbols: Vec<String> = holdings
        .iter()
        .chain(watchlist.iter())
        .filter_map(|row| row.get("symbol").and_then(Value::as_str))
        .map(str::trim)
        .filter(|symbol| !symbol.is_empty())
        .map(str::to_owned)
        .collect();
    symbols.sort();
    symbols.dedup();
    symbols.truncate(MAX_CONTEXT_SYMBOLS);

    let mut market = Vec::new();
    let mut market_error = None;
    if !symbols.is_empty() {
        match state.market_provider.as_ref() {
            None => market_error = Some("行情数据源未配置".to_owned()),
            Some(provider) => match provider.snapshots(SnapshotKind::Stocks, &symbols).await {
                Ok(envelope) => {
                    market = envelope
                        .get("snapshots")
                        .and_then(Value::as_array)
                        .map(|rows| rows.iter().map(snapshot_summary).collect())
                        .unwrap_or_default();
                }
                Err(err) => market_error = Some(err.to_string()),
            },
        }
    }

    Ok(RuntimeContext {
        holdings,
        watchlist,
        market,
        market_error,
    })
}

/// 只把与洞察相关、且模型不会误读的字段交给模型。
fn snapshot_summary(row: &Value) -> Value {
    json!({
        "symbol": row.get("symbol").cloned().unwrap_or(Value::Null),
        "name": row.get("name").cloned().unwrap_or(Value::Null),
        "price": row.get("price").cloned().unwrap_or(Value::Null),
        "change_percent": row.get("change_percent").cloned().unwrap_or(Value::Null),
        "previous_close": row.get("previous_close").cloned().unwrap_or(Value::Null),
        "currency": row.get("currency").cloned().unwrap_or(Value::Null),
        "as_of_iso": row.get("as_of_iso").cloned().unwrap_or(Value::Null),
    })
}

fn render_prompt(context: &RuntimeContext) -> String {
    let runtime = json!({
        "clock": now_rfc3339(),
        "portfolio": context.holdings,
        "watchlist": context.watchlist,
        "market_data": context.market,
        "market_data_error": context.market_error,
    });
    let body = serde_json::to_string_pretty(&runtime)
        .unwrap_or_else(|_| "{\"portfolio\":[],\"watchlist\":[],\"market_data\":[]}".to_owned());
    format!(
        "<runtime_context>\n{body}\n</runtime_context>\n\n\
         请基于以上 runtime context 生成今日个性化市场洞察。若 market_data 为空，\
         不要编造行情数字，只基于持仓 / 自选与市场常识写作，并在摘要里说明数据不可用。"
    )
}

// ---------------------------------------------------------------- 输出解析

#[derive(Debug, Deserialize)]
struct RawInsight {
    #[serde(default)]
    headline: String,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    topics: Vec<RawTopic>,
    #[serde(default)]
    content: Vec<RawContent>,
    #[serde(default)]
    sources: Vec<RawSource>,
}

#[derive(Debug, Deserialize)]
struct RawTopic {
    #[serde(default)]
    text: String,
    #[serde(default)]
    trend: String,
}

#[derive(Debug, Deserialize)]
struct RawContent {
    #[serde(default)]
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawSource {
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Debug)]
struct ParsedInsight {
    headline: String,
    summary: String,
    topics: Vec<Value>,
    content: Vec<Value>,
    sources: Vec<Value>,
}

fn parse_output(text: &str) -> Result<ParsedInsight, String> {
    let slice = json_slice(text);
    let raw: RawInsight =
        serde_json::from_str(slice).map_err(|err| format!("JSON 解析失败: {err}"))?;
    let headline = raw.headline.trim().to_owned();
    let summary = raw.summary.trim().to_owned();
    if headline.is_empty() || summary.is_empty() {
        return Err("headline / summary 不能为空".to_owned());
    }

    let topics = raw
        .topics
        .into_iter()
        .filter_map(|topic| {
            let text = topic.text.trim();
            if text.is_empty() {
                return None;
            }
            let trend = match topic.trend.trim().to_ascii_lowercase().as_str() {
                "up" => "up",
                "down" => "down",
                _ => "neutral",
            };
            Some(json!({ "text": text, "trend": trend }))
        })
        .collect();
    let content = raw
        .content
        .into_iter()
        .filter_map(|item| {
            let title = item.title.trim();
            let body = item.body.trim();
            if title.is_empty() || body.is_empty() {
                return None;
            }
            let mut value = json!({ "title": title, "body": body });
            if let Some(url) = item.url.filter(|url| !url.trim().is_empty()) {
                value["url"] = Value::String(url);
            }
            Some(value)
        })
        .collect();
    let sources = raw
        .sources
        .into_iter()
        .filter_map(|source| {
            let url = source.url.trim();
            if url.is_empty() {
                return None;
            }
            let mut value = json!({ "url": url });
            if let Some(title) = source.title.filter(|title| !title.trim().is_empty()) {
                value["title"] = Value::String(title);
            }
            Some(value)
        })
        .collect();

    Ok(ParsedInsight {
        headline,
        summary,
        topics,
        content,
        sources,
    })
}

/// 模型可能包一层 markdown 代码围栏；取第一个 `{` 到最后一个 `}`。
fn json_slice(text: &str) -> &str {
    match (text.find('{'), text.rfind('}')) {
        (Some(start), Some(end)) if start < end => &text[start..=end],
        _ => text.trim(),
    }
}

// ---------------------------------------------------------------- 序列化

fn card_json(row: &InsightRecord) -> Value {
    json!({
        "market_insight_id": row.id,
        "type": row.kind,
        "status": row.status,
        "headline": row.headline,
        "summary": row.summary,
        "topics": row.topics,
        "model": row.model,
        "created_at": fmt_time(row.created_at),
        "completed_at": row.completed_at.map(fmt_time),
    })
}

fn detail_json(row: &InsightRecord) -> Value {
    let mut value = card_json(row);
    if let Value::Object(map) = &mut value {
        map.insert("content".to_owned(), row.content.clone());
        map.insert("sources".to_owned(), row.sources.clone());
        map.insert(
            "error".to_owned(),
            row.error.clone().map_or(Value::Null, Value::String),
        );
    }
    value
}

fn fmt_time(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn now_rfc3339() -> String {
    fmt_time(Utc::now())
}

/// 幂等键：同一用户同一 UTC 日只有一条。
fn generation_key() -> String {
    format!("{KIND_PERSONALIZED}:{}", Utc::now().format("%Y-%m-%d"))
}

/// 今日起点（UTC）。前端没有用户时区配置，按 UTC 日与生成键保持一致。
fn day_start() -> DateTime<Utc> {
    let now = Utc::now();
    now.date_naive()
        .and_hms_opt(0, 0, 0)
        .map_or(now - Duration::days(1), |date| date.and_utc())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_json_inside_code_fence() {
        let raw = "```json\n{\"headline\":\"标题\",\"summary\":\"摘要\",\
                   \"topics\":[{\"text\":\"半导体\",\"trend\":\"UP\"}],\
                   \"content\":[{\"title\":\"要点\",\"body\":\"因为…\"}],\
                   \"sources\":[{\"url\":\"https://example.com\"}]}\n```";
        let parsed = parse_output(raw).expect("应能解析");
        assert_eq!(parsed.headline, "标题");
        assert_eq!(parsed.topics[0]["trend"], "up");
        assert_eq!(parsed.content[0]["title"], "要点");
        assert_eq!(parsed.sources[0]["url"], "https://example.com");
    }

    #[test]
    fn rejects_empty_headline() {
        let err = parse_output("{\"headline\":\"\",\"summary\":\"摘要\"}").unwrap_err();
        assert!(err.contains("headline"));
    }
}
