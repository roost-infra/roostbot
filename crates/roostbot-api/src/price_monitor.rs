//! 价格触发监控（B 批）：常驻评估器，行情变动时触发自动化。
//!
//! 与 cron 调度的分工：cron 由 `automation_sweep` 按 `next_run_at` 认领；价格触发
//! 没有"下一次到期时间"，由 worker 每 30 秒跑一轮 [`tick`]，用**当前行情**评估
//! `trigger_type = 'price'` 的自动化。三条边界：
//!
//! - **本模块不拥有行情数据**：所有报价都经 [`crate::market::proxy::forward`] 走上游 +
//!   缓存，路径与 `/api/v1/market-data/snapshots/*` 一致；一个 tick 内按
//!   `market`（stock / index）各发**一次**批量请求，不按自动化逐条打上游；
//! - **本模块不拥有自动化表**：按 A 批约定的列读 `trigger_type` / `trigger_config` /
//!   `metadata`，读不到（列还没迁到、没有数据库）就当作没有候选，不 panic；
//! - **触发只走一个入口**：命中后调 `crate::automations::execute_fire(id, None, false)`，
//!   起回合的校验 / 准入 / 落库全部在那边，这里不复制。
//!
//! 去重与冷却存在 `automations.metadata.price_monitor.last_trigger_at`：
//! 认领发生在起回合之前，冷却判定不读执行记录。`execute_fire(.., None, ..)`
//! 会补一条执行记录用来结算回合，不替代这份去重状态。写回用 CAS
//! （`claim`：只有存储里的值仍等于读到的值才写），多副本同时命中时只有一个
//! 能拿到触发权。语义见 `docs/design/automations.md`。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::Method;
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row as _;
use uuid::Uuid;

use crate::market::{Forward, encode_segment, proxy, ttl};
use crate::state::AppState;

/// 股票批量快照的上游路径（与前端 / 代理层一致）。
pub const SNAPSHOT_STOCKS_PATH: &str = "/api/v1/market-data/snapshots/stocks";
/// 指数批量快照的上游路径。
pub const SNAPSHOT_INDEXES_PATH: &str = "/api/v1/market-data/snapshots/indexes";

/// `recurring` 没写 `cooldown_seconds` 时的默认冷却：1 小时。
///
/// dsalpha 的默认是"到下一个交易日开盘"，本服务没有交易日历，退化成固定窗口；
/// 需要更长的窗口由创建方显式写 `cooldown_seconds`。
pub const DEFAULT_COOLDOWN_SECONDS: i64 = 3600;

/// 一个 tick 最多评估多少条价格自动化，避免一条脏数据卡住整轮。
const CANDIDATE_LIMIT: i64 = 500;
/// 目标线程忙时，下一次 `automation_fire` 的间隔。与 worker 的等待轮询相同。
const WAIT_POLL: TimeDelta = TimeDelta::seconds(5);
/// 批量快照响应的大小上限（只防上游返回异常大的响应，不是业务限制）。
const MAX_SNAPSHOT_BYTES: usize = 4 * 1024 * 1024;

// ------------------------------------------------------------ 触发配置

/// 行情市场。决定批量快照打哪个端点，也决定 symbol 的拼写。
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum MarketKind {
    /// 股票（`/snapshots/stocks`）。
    #[default]
    Stock,
    /// 指数（`/snapshots/indexes`，symbol 去前导 `^`）。
    Index,
}

impl MarketKind {
    /// 稳定字符串：日志与 `metadata` 里用。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stock => "stock",
            Self::Index => "index",
        }
    }
}

impl std::fmt::Display for MarketKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 价格条件类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConditionType {
    /// 最新价严格高于阈值。
    PriceAbove,
    /// 最新价严格低于阈值。
    PriceBelow,
    /// 相对参考价的涨幅严格高于阈值（百分点）。
    PctChangeAbove,
    /// 相对参考价的跌幅严格超过阈值（`pct < -value`，`value` 是正数）。
    PctChangeBelow,
}

/// `pct_change_*` 的参考价来源。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reference {
    /// 昨收（快照里的 `previous_close`）。
    #[default]
    PreviousClose,
    /// 今开（快照里的 `open`）。
    DayOpen,
}

impl Reference {
    /// 稳定字符串：日志里用。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreviousClose => "previous_close",
            Self::DayOpen => "day_open",
        }
    }
}

impl std::fmt::Display for Reference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一个价格条件。多条条件是 **AND**：全部满足才算命中。
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct PriceCondition {
    /// 条件类型（wire 上是 `type`；`type` 是 Rust 关键字）。
    #[serde(rename = "type")]
    pub kind: ConditionType,
    /// 阈值。价格类条件是绝对价格；`pct_change_*` 是百分点（正数）。
    pub value: f64,
    /// 仅 `pct_change_*` 用；缺省 `previous_close`。
    #[serde(default)]
    pub reference: Reference,
}

/// 触发后的重触发策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RetriggerMode {
    /// 只触发一次，之后不再评估（除非改了配置 / 重新启用）。
    #[default]
    OneShot,
    /// 冷却窗口结束后可以再次触发。
    Recurring,
}

impl RetriggerMode {
    /// 稳定字符串：日志里用。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OneShot => "one_shot",
            Self::Recurring => "recurring",
        }
    }
}

impl std::fmt::Display for RetriggerMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 重触发配置。`cooldown_seconds` 只在 `recurring` 下有意义。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
pub struct Retrigger {
    /// 模式，缺省 `one_shot`（最保守：不会意外重复触发）。
    #[serde(default)]
    pub mode: RetriggerMode,
    /// `recurring` 的冷却秒数；缺省 [`DEFAULT_COOLDOWN_SECONDS`]。
    #[serde(default)]
    pub cooldown_seconds: Option<i64>,
}

/// `automations.trigger_config` 的价格触发配置（A 批约定的 wire 形状）。
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct PriceTriggerConfig {
    /// 标的（bare symbol，例如 `NVDA` / `GSPC`）。
    #[serde(default)]
    pub symbol: String,
    /// 股票还是指数，缺省 `stock`。
    #[serde(default)]
    pub market: MarketKind,
    /// 条件列表，至少一条；全部满足才触发。
    #[serde(default)]
    pub conditions: Vec<PriceCondition>,
    /// 重触发策略，缺省 `one_shot`。
    #[serde(default)]
    pub retrigger: Retrigger,
}

impl PriceTriggerConfig {
    /// 校验配置。非法配置只跳过这一条自动化，不影响同一 tick 的其他条。
    ///
    /// # Errors
    /// 缺 `symbol`、`conditions` 为空、阈值不是正数、冷却为负时返回原因。
    pub fn validate(&self) -> Result<(), String> {
        if self.symbol.trim().is_empty() {
            return Err("缺 symbol".to_owned());
        }
        if self.conditions.is_empty() {
            return Err("conditions 为空".to_owned());
        }
        for (index, condition) in self.conditions.iter().enumerate() {
            if !condition.value.is_finite() || condition.value <= 0.0 {
                return Err(format!("conditions[{index}].value 必须是正数"));
            }
        }
        if let Some(cooldown) = self.retrigger.cooldown_seconds
            && cooldown < 0
        {
            return Err("cooldown_seconds 不能为负".to_owned());
        }
        Ok(())
    }

    /// 冷却时长。`recurring` 且没写 `cooldown_seconds` 时用默认 1 小时；
    /// `one_shot` 的冷却由 [`should_trigger`] 直接短路，不会用到这个值。
    #[must_use]
    pub fn cooldown(&self) -> Duration {
        let seconds = self
            .retrigger
            .cooldown_seconds
            .unwrap_or(DEFAULT_COOLDOWN_SECONDS)
            .max(0);
        Duration::from_secs(u64::try_from(seconds).unwrap_or_default())
    }

    /// 上游要的 `(market, symbol)`：去掉首尾空白、转大写；指数再去前导 `^`。
    #[must_use]
    pub fn listing(&self) -> (MarketKind, String) {
        (self.market, normalize_symbol(self.market, &self.symbol))
    }
}

/// 标的拼写归一：与前端 `normalizeIndexKey` 一致（trim + 大写 + 指数去 `^`）。
fn normalize_symbol(market: MarketKind, symbol: &str) -> String {
    let trimmed = symbol.trim().to_uppercase();
    match market {
        MarketKind::Stock => trimmed,
        MarketKind::Index => trimmed.trim_start_matches('^').to_owned(),
    }
}

// ------------------------------------------------------------ 行情与评估

/// 一次批量快照里的一行报价，只保留评估需要的三个价。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quote {
    /// 最新价。
    pub price: f64,
    /// 昨收。
    pub previous_close: Option<f64>,
    /// 今开。
    pub open: Option<f64>,
}

impl Quote {
    /// 取参考价；缺失或非正数都当作"没有参考价"（不能拿 0 当分母）。
    #[must_use]
    pub fn reference(&self, reference: Reference) -> Option<f64> {
        let value = match reference {
            Reference::PreviousClose => self.previous_close,
            Reference::DayOpen => self.open,
        }?;
        (value > 0.0).then_some(value)
    }
}

/// 一次评估的结论。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Evaluation {
    /// 所有条件都满足；带命中时的最新价（写进 `metadata` 便于排障）。
    Hit {
        /// 命中时的最新价。
        price: f64,
    },
    /// 至少一条条件不满足。
    Miss,
    /// `pct_change_*` 需要的参考价不在快照里；本轮不触发，等下一次行情。
    MissingReference(Reference),
}

/// 单条条件的结论。
enum ConditionOutcome {
    Met,
    NotMet,
    MissingReference(Reference),
}

/// 评估一条自动化：多条条件是 **AND**，遇到不满足立即短路。
#[must_use]
pub fn evaluate(config: &PriceTriggerConfig, quote: &Quote) -> Evaluation {
    let mut missing_reference = None;
    for condition in &config.conditions {
        match condition_met(condition, quote) {
            ConditionOutcome::Met => {}
            ConditionOutcome::NotMet => return Evaluation::Miss,
            ConditionOutcome::MissingReference(reference) => missing_reference = Some(reference),
        }
    }
    match missing_reference {
        Some(reference) => Evaluation::MissingReference(reference),
        None => Evaluation::Hit { price: quote.price },
    }
}

fn condition_met(condition: &PriceCondition, quote: &Quote) -> ConditionOutcome {
    match condition.kind {
        ConditionType::PriceAbove => verdict(quote.price > condition.value),
        ConditionType::PriceBelow => verdict(quote.price < condition.value),
        ConditionType::PctChangeAbove | ConditionType::PctChangeBelow => {
            let Some(reference) = quote.reference(condition.reference) else {
                return ConditionOutcome::MissingReference(condition.reference);
            };
            let pct = (quote.price - reference) / reference * 100.0;
            let met = match condition.kind {
                ConditionType::PctChangeAbove => pct > condition.value,
                // `pct_change_below` 的 `value` 是正的跌幅幅度：跌超 5% 写成 5。
                _ => pct < -condition.value,
            };
            verdict(met)
        }
    }
}

fn verdict(met: bool) -> ConditionOutcome {
    if met {
        ConditionOutcome::Met
    } else {
        ConditionOutcome::NotMet
    }
}

/// 去重与冷却的纯判定（不碰存储，冷却窗口边界可直接单测）。
///
/// - 从未触发过 → 触发；
/// - `one_shot` → 触发过就不再触发；
/// - `recurring` → 距上次触发不足 `cooldown` 不触发。
#[must_use]
pub fn should_trigger(
    mode: RetriggerMode,
    cooldown: Duration,
    last_trigger_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> bool {
    let Some(last_trigger_at) = last_trigger_at else {
        return true;
    };
    match mode {
        RetriggerMode::OneShot => false,
        RetriggerMode::Recurring => {
            let elapsed = now.signed_duration_since(last_trigger_at);
            elapsed.num_seconds() >= i64::try_from(cooldown.as_secs()).unwrap_or(i64::MAX)
        }
    }
}

// ------------------------------------------------------------ 存储与触发入口

/// 一条价格触发候选（存储层的读模型）。
#[derive(Debug, Clone)]
pub struct PriceCandidate {
    /// 自动化 id。
    pub id: Uuid,
    /// 自动化名字，只用于日志。
    pub name: String,
    /// 原始 `trigger_config`：解析失败只跳过这一条，不拖垮整轮。
    pub config: Value,
    /// `metadata.price_monitor.last_trigger_at`：上一次触发时间；`None` = 从未触发。
    pub last_trigger_at: Option<DateTime<Utc>>,
}

/// 价格监控需要的存储读写。抽成 trait 是为了让测试注入内存实现（不依赖数据库）。
#[async_trait]
pub trait PriceMonitorStore: Send + Sync + std::fmt::Debug {
    /// 读 `trigger_type = 'price' AND enabled` 的候选。
    ///
    /// # Errors
    /// 存储不可用、或约定的列还没迁到时返回原因。调用方会记 warn 并按
    /// "本轮没有候选"处理，不会 panic、不会反复重试。
    async fn candidates(&self) -> Result<Vec<PriceCandidate>, String>;

    /// 原子认领一次触发（CAS）：只有存储里的 `last_trigger_at` 仍等于 `expected`
    /// 时才写入 `at`。多副本同时命中时只有一个 `claim` 返回 `true`。
    ///
    /// # Errors
    /// 存储不可用。
    async fn claim(
        &self,
        id: Uuid,
        expected: Option<DateTime<Utc>>,
        at: DateTime<Utc>,
        price: f64,
    ) -> Result<bool, String>;
}

/// 触发入口。价格监控永远传 `(None, false)`：不预排执行记录、不是用户手动触发。
///
/// 抽成 trait 是为了测试能注入假执行器，断言"触发的是哪一条、参数是什么"。
#[async_trait]
pub trait PriceFire: Send + Sync + std::fmt::Debug {
    /// 触发一次命中。返回 `Ok(true)` = 真的起了回合；`Ok(false)` = 被跳过
    /// （已停用 / 已删除），不算失败。
    ///
    /// # Errors
    /// 起回合失败（线程忙、模型不可用…）时返回原因；调用方记日志，不重试。
    async fn fire(
        &self,
        state: &AppState,
        automation_id: Uuid,
        execution_id: Option<Uuid>,
        manual: bool,
    ) -> Result<bool, String>;
}

/// 生产实现：读 `automations`，写 `metadata.price_monitor`（A 批约定的列）。
#[derive(Debug, Clone)]
pub struct PgPriceMonitorStore {
    db: Option<sqlx::PgPool>,
}

impl PgPriceMonitorStore {
    /// 没有数据库时（本地内存模式 / 未接线）落成"没有候选"，不报错。
    #[must_use]
    pub fn new(db: Option<sqlx::PgPool>) -> Self {
        Self { db }
    }
}

const CANDIDATES_SQL: &str = "\
select id, coalesce(name, '') as name, trigger_config, \
       metadata -> 'price_monitor' ->> 'last_trigger_at' as last_trigger_at \
from automations \
where trigger_type = 'price' and enabled \
order by created_at \
limit $1";

const CLAIM_SQL: &str = "\
update automations \
set metadata = jsonb_set( \
        coalesce(metadata, '{}'::jsonb), \
        '{price_monitor}', \
        coalesce(metadata -> 'price_monitor', '{}'::jsonb) || $2::jsonb, \
        true) \
where id = $1 \
  and enabled \
  and trigger_type = 'price' \
  and coalesce(metadata -> 'price_monitor' ->> 'last_trigger_at', '') = $3";

#[async_trait]
impl PriceMonitorStore for PgPriceMonitorStore {
    async fn candidates(&self) -> Result<Vec<PriceCandidate>, String> {
        let Some(db) = &self.db else {
            return Ok(Vec::new());
        };
        let rows = sqlx::query(CANDIDATES_SQL)
            .bind(CANDIDATE_LIMIT)
            .fetch_all(db)
            .await
            .map_err(|err| format!("读取价格自动化失败: {err}"))?;
        let mut candidates = Vec::with_capacity(rows.len());
        for row in rows {
            let id: Uuid = row
                .try_get("id")
                .map_err(|err| format!("automations.id 读取失败: {err}"))?;
            let name: String = row
                .try_get("name")
                .map_err(|err| format!("automations.name 读取失败: {err}"))?;
            let config: Value = row
                .try_get("trigger_config")
                .map_err(|err| format!("automations.trigger_config 读取失败: {err}"))?;
            let last_trigger_at: Option<String> = row
                .try_get("last_trigger_at")
                .map_err(|err| format!("metadata.price_monitor 读取失败: {err}"))?;
            candidates.push(PriceCandidate {
                id,
                name,
                config,
                last_trigger_at: last_trigger_at.as_deref().and_then(parse_rfc3339),
            });
        }
        Ok(candidates)
    }

    async fn claim(
        &self,
        id: Uuid,
        expected: Option<DateTime<Utc>>,
        at: DateTime<Utc>,
        price: f64,
    ) -> Result<bool, String> {
        let Some(db) = &self.db else {
            // 没有数据库时没有候选，正常情况下走不到这里；当作认领失败，
            // 宁可少触发一次，也不要在没有去重记录的情况下触发。
            return Ok(false);
        };
        let state = json!({
            "last_trigger_at": rfc3339(at),
            "last_price": price,
        });
        let expected = expected.map(rfc3339).unwrap_or_default();
        let affected = sqlx::query(CLAIM_SQL)
            .bind(id)
            .bind(state)
            .bind(expected)
            .execute(db)
            .await
            .map_err(|err| format!("认领价格触发失败: {err}"))?
            .rows_affected();
        Ok(affected > 0)
    }
}

/// 默认触发实现：委托给自动化 API 的 [`crate::automations::execute_fire`]。
#[derive(Debug, Default, Clone, Copy)]
pub struct ExecuteFire;

#[async_trait]
impl PriceFire for ExecuteFire {
    async fn fire(
        &self,
        state: &AppState,
        automation_id: Uuid,
        execution_id: Option<Uuid>,
        manual: bool,
    ) -> Result<bool, String> {
        let outcome =
            crate::automations::execute_fire(state, automation_id, execution_id, manual).await?;
        match outcome {
            crate::automations::FireOutcome::Fired { .. } => Ok(true),
            crate::automations::FireOutcome::Waiting { execution_id, .. } => {
                // 命中是在 tick 里同步起的回合，没有外层 job 会来轮询等待。
                // 线程忙时补排一条与 cron 相同的 `automation_fire`，空出来再起。
                requeue_waiting(state, automation_id, execution_id, manual).await?;
                Ok(true)
            }
            crate::automations::FireOutcome::Failed { .. } => Err("价格触发起回合失败".to_owned()),
            crate::automations::FireOutcome::Skipped | crate::automations::FireOutcome::Missing => {
                Ok(false)
            }
        }
    }
}

/// 线程忙时把同一条执行再排进 `jobs`。没有数据库（内存模式）就只留 waiting 行，
/// 由 abandoned 清扫收口——生产 worker 一定有库。
async fn requeue_waiting(
    state: &AppState,
    automation_id: Uuid,
    execution_id: Uuid,
    manual: bool,
) -> Result<(), String> {
    let Some(pool) = state.db.as_ref() else {
        tracing::warn!(
            %automation_id,
            %execution_id,
            "价格触发在等线程，但没有 jobs 队列可重排"
        );
        return Ok(());
    };
    roostbot_db::JobRepo::enqueue(
        pool,
        roostbot_db::AUTOMATION_FIRE_JOB,
        &json!({
            "automation_id": automation_id,
            "execution_id": execution_id,
            "manual": manual,
        }),
        Some(Utc::now() + WAIT_POLL),
    )
    .await
    .map_err(|err| format!("重排等待中的价格触发失败: {err}"))?;
    Ok(())
}

// ------------------------------------------------------------ tick

/// 本轮为什么没做任何评估。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// 没配置 `ROOSTBOT_MARKET_BASE_URL`：不报错、不重试，等配置好再来。
    Unconfigured,
    /// 没有 `trigger_type = 'price' AND enabled` 的自动化。
    NoCandidates,
    /// 存储读不到（没有数据库 / 列还没迁到）。
    StoreUnavailable,
    /// 上游请求失败或退避中：本轮不触发，下一轮再看。
    UpstreamUnavailable,
}

impl SkipReason {
    /// 稳定字符串：日志与序列化后的 `skipped` 字段用。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unconfigured => "unconfigured",
            Self::NoCandidates => "no_candidates",
            Self::StoreUnavailable => "store_unavailable",
            Self::UpstreamUnavailable => "upstream_unavailable",
        }
    }
}

impl std::fmt::Display for SkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一轮 tick 的观测摘要。worker 只打日志，不据此改状态。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TickSummary {
    /// 读到的候选条数（含配置非法的）。
    pub candidates: usize,
    /// 真正拿到行情并评估过的条数。
    pub evaluated: usize,
    /// 成功起回合的条数。
    pub triggered: usize,
    /// `trigger_config` 解析 / 校验失败的条数。
    pub invalid: usize,
    /// 参考价缺失、本轮无法判定的条数。
    pub missing_reference: usize,
    /// 快照里没有这个标的的条数。
    pub no_quote: usize,
    /// 被其他副本抢先认领（或冷却窗口内）的条数。
    pub claim_skipped: usize,
    /// 认领成功但起回合失败的条数。
    pub fire_failed: usize,
    /// 本轮整体跳过的原因。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped: Option<SkipReason>,
}

/// 生产入口：读库 → 批量取行情 → 评估 → 认领 → 触发。
///
/// # Errors
/// 目前只把"不可恢复的实现错误"留给调用方；上游故障、存储缺列、配置非法都
/// 只是本轮跳过（返回 `Ok` 并带 `skipped`），不触发 job 退避重试。
pub async fn tick(state: &AppState) -> Result<TickSummary, String> {
    let store = PgPriceMonitorStore::new(state.db.clone());
    tick_with(state, &store, &ExecuteFire).await
}

/// 同 [`tick`]，但存储与触发入口可注入（测试用内存实现，全部离网）。
///
/// # Errors
/// 见 [`tick`]。
pub async fn tick_with(
    state: &AppState,
    store: &dyn PriceMonitorStore,
    fire: &dyn PriceFire,
) -> Result<TickSummary, String> {
    if !market_configured(state) {
        // 未配置就什么都不做：不读库、不打上游、不报错、不重试。
        return Ok(TickSummary {
            skipped: Some(SkipReason::Unconfigured),
            ..TickSummary::default()
        });
    }

    let candidates = match store.candidates().await {
        Ok(candidates) => candidates,
        Err(err) => {
            tracing::warn!(error = %err, "价格监控：读取候选自动化失败，本轮跳过");
            return Ok(TickSummary {
                skipped: Some(SkipReason::StoreUnavailable),
                ..TickSummary::default()
            });
        }
    };
    let mut summary = TickSummary {
        candidates: candidates.len(),
        ..TickSummary::default()
    };
    let plans = parse_plans(candidates, &mut summary);
    if plans.is_empty() {
        summary.skipped = Some(SkipReason::NoCandidates);
        return Ok(summary);
    }

    let wanted = collect_symbols(&plans);
    let (quotes, upstream_failed) = fetch_quotes(state, &wanted).await;
    if upstream_failed {
        summary.skipped = Some(SkipReason::UpstreamUnavailable);
    }
    run_plans(state, store, fire, &plans, &quotes, &mut summary).await;
    Ok(summary)
}

/// 一条已通过解析 + 校验的评估计划。原始候选留在里面（触发时还要用 id / 上次时间）。
struct Plan {
    candidate: PriceCandidate,
    config: PriceTriggerConfig,
}

fn parse_plans(candidates: Vec<PriceCandidate>, summary: &mut TickSummary) -> Vec<Plan> {
    let mut plans = Vec::with_capacity(candidates.len());
    let mut seen = BTreeSet::new();
    for candidate in candidates {
        // 同一自动化在一个 tick 内只评估一次（存储层正常不会给重复行，防一手）。
        if !seen.insert(candidate.id) {
            continue;
        }
        let config = match serde_json::from_value::<PriceTriggerConfig>(candidate.config.clone()) {
            Ok(config) => config,
            Err(err) => {
                summary.invalid += 1;
                tracing::warn!(
                    automation_id = %candidate.id,
                    name = %candidate.name,
                    error = %err,
                    "价格监控：trigger_config 解析失败，跳过该自动化"
                );
                continue;
            }
        };
        if let Err(err) = config.validate() {
            summary.invalid += 1;
            tracing::warn!(
                automation_id = %candidate.id,
                name = %candidate.name,
                error = %err,
                "价格监控：trigger_config 非法，跳过该自动化"
            );
            continue;
        }
        plans.push(Plan { candidate, config });
    }
    plans
}

/// 收集本轮要请求的标的：按 `market` 分组，同一标的只请求一次。
fn collect_symbols(plans: &[Plan]) -> BTreeMap<MarketKind, BTreeSet<String>> {
    let mut wanted: BTreeMap<MarketKind, BTreeSet<String>> = BTreeMap::new();
    for plan in plans {
        let (market, symbol) = plan.config.listing();
        wanted.entry(market).or_default().insert(symbol);
    }
    wanted
}

/// 一个 tick 内每个 `market` 只发一次批量请求（最多 2 次：股票 + 指数）。
async fn fetch_quotes(
    state: &AppState,
    wanted: &BTreeMap<MarketKind, BTreeSet<String>>,
) -> (HashMap<(MarketKind, String), Quote>, bool) {
    let mut quotes = HashMap::new();
    let mut failed = false;
    for (market, symbols) in wanted {
        match fetch_market(state, *market, symbols).await {
            Ok(fetched) => {
                for (symbol, quote) in fetched {
                    quotes.insert((*market, symbol), quote);
                }
            }
            Err(err) => {
                failed = true;
                tracing::warn!(market = %market, error = %err, "价格监控：批量取行情失败，本轮跳过该市场");
            }
        }
    }
    (quotes, failed)
}

async fn fetch_market(
    state: &AppState,
    market: MarketKind,
    symbols: &BTreeSet<String>,
) -> Result<HashMap<String, Quote>, String> {
    let path = match market {
        MarketKind::Stock => SNAPSHOT_STOCKS_PATH,
        MarketKind::Index => SNAPSHOT_INDEXES_PATH,
    };
    let encoded = symbols
        .iter()
        .map(|symbol| encode_segment(symbol))
        .collect::<Vec<_>>()
        .join(",");
    let query = format!("symbols={encoded}");
    let response = proxy::forward(
        state,
        Forward {
            method: Method::GET,
            path,
            query: Some(&query),
            body: None,
            // 与 `/snapshots/*` 同款 TTL：5 秒。tick 间隔 30 秒，正常情况下
            // 每轮都打上游；同一次 tick 内所有自动化共享这一份响应。
            ttl: Some(ttl::SNAPSHOT),
            authorization: None,
            // 与 `/market-data/snapshots/*` 同款信封：price monitor 只读 `data`。
            shape: crate::market::proxy::Shape::Envelope,
        },
    )
    .await
    .map_err(|err| format!("行情代理失败: {}", err.detail_json()))?;
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), MAX_SNAPSHOT_BYTES)
        .await
        .map_err(|err| format!("读取行情响应失败: {err}"))?;
    if !status.is_success() {
        return Err(format!("行情上游返回 {status}"));
    }
    let envelope: Value =
        serde_json::from_slice(&bytes).map_err(|err| format!("行情响应不是 JSON: {err}"))?;
    Ok(parse_quotes(&envelope))
}

/// 从代理层信封里取快照行。上游可能给 `{snapshots}` / `{results}` / `{data}`
/// 或裸数组，全部兼容（代理层只做透传，不重排字段）。
fn snapshot_rows(envelope: &Value) -> &[Value] {
    let data = envelope.get("data").unwrap_or(envelope);
    for key in ["snapshots", "results", "data"] {
        if let Some(rows) = data.get(key).and_then(Value::as_array) {
            return rows.as_slice();
        }
    }
    data.as_array().map_or(&[], Vec::as_slice)
}

/// 快照行 → `symbol → Quote`。`requested` 里的别名也建索引，避免上游换拼写后
/// 同一只标的匹配不上。没有 `price` 的行跳过（不拿 0 当价格）。
fn parse_quotes(envelope: &Value) -> HashMap<String, Quote> {
    let mut quotes = HashMap::new();
    for row in snapshot_rows(envelope) {
        let Some(symbol) = row
            .get("symbol")
            .and_then(Value::as_str)
            .map(|symbol| symbol.trim().to_uppercase())
            .filter(|symbol| !symbol.is_empty())
        else {
            continue;
        };
        let Some(price) = row.get("price").and_then(Value::as_f64) else {
            continue;
        };
        let quote = Quote {
            price,
            previous_close: row.get("previous_close").and_then(Value::as_f64),
            open: row.get("open").and_then(Value::as_f64),
        };
        if let Some(requested) = row.get("requested").and_then(Value::as_array) {
            for alias in requested {
                let Some(alias) = alias
                    .as_str()
                    .map(|alias| alias.trim().to_uppercase())
                    .filter(|alias| !alias.is_empty())
                else {
                    continue;
                };
                quotes.entry(alias).or_insert(quote);
            }
        }
        // 上游用 `I:SPX` 这种前缀标记指数时，bare 拼写也要能查到。
        if let Some(bare) = symbol.strip_prefix("I:") {
            quotes.entry(bare.to_owned()).or_insert(quote);
        }
        quotes.insert(symbol, quote);
    }
    quotes
}

async fn run_plans(
    state: &AppState,
    store: &dyn PriceMonitorStore,
    fire: &dyn PriceFire,
    plans: &[Plan],
    quotes: &HashMap<(MarketKind, String), Quote>,
    summary: &mut TickSummary,
) {
    let now = Utc::now();
    for plan in plans {
        let (market, symbol) = plan.config.listing();
        let Some(quote) = quotes.get(&(market, symbol.clone())) else {
            summary.no_quote += 1;
            tracing::warn!(
                automation_id = %plan.candidate.id,
                market = %market,
                %symbol,
                "价格监控：快照里没有该标的，本轮跳过"
            );
            continue;
        };
        summary.evaluated += 1;
        match evaluate(&plan.config, quote) {
            Evaluation::Miss => {}
            Evaluation::MissingReference(reference) => {
                summary.missing_reference += 1;
                tracing::warn!(
                    automation_id = %plan.candidate.id,
                    %symbol,
                    reference = %reference,
                    "价格监控：参考价缺失，本轮跳过该自动化"
                );
            }
            Evaluation::Hit { price } => {
                let cooldown = plan.config.cooldown();
                if !should_trigger(
                    plan.config.retrigger.mode,
                    cooldown,
                    plan.candidate.last_trigger_at,
                    now,
                ) {
                    // 冷却窗口内 / `one_shot` 已用过：静默跳过，不打日志噪音。
                    continue;
                }
                match store
                    .claim(
                        plan.candidate.id,
                        plan.candidate.last_trigger_at,
                        now,
                        price,
                    )
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        summary.claim_skipped += 1;
                        continue;
                    }
                    Err(err) => {
                        // 没有去重记录就不触发：宁可晚一轮，也不重复起回合。
                        summary.fire_failed += 1;
                        tracing::warn!(
                            automation_id = %plan.candidate.id,
                            error = %err,
                            "价格监控：触发认领失败，本轮跳过"
                        );
                        continue;
                    }
                }
                match fire.fire(state, plan.candidate.id, None, false).await {
                    Ok(true) => {
                        summary.triggered += 1;
                        tracing::info!(
                            automation_id = %plan.candidate.id,
                            name = %plan.candidate.name,
                            %symbol,
                            price,
                            mode = %plan.config.retrigger.mode,
                            "价格监控：已触发自动化"
                        );
                    }
                    Ok(false) => {}
                    Err(err) => {
                        summary.fire_failed += 1;
                        tracing::warn!(
                            automation_id = %plan.candidate.id,
                            error = %err,
                            "价格监控：触发失败"
                        );
                    }
                }
            }
        }
    }
}

fn market_configured(state: &AppState) -> bool {
    state
        .settings
        .market_base_url
        .as_deref()
        .map(str::trim)
        .is_some_and(|base| !base.is_empty())
}

fn rfc3339(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_rfc3339(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quote(price: f64, previous_close: Option<f64>, open: Option<f64>) -> Quote {
        Quote {
            price,
            previous_close,
            open,
        }
    }

    fn config(conditions: Vec<PriceCondition>, mode: RetriggerMode) -> PriceTriggerConfig {
        PriceTriggerConfig {
            symbol: "NVDA".to_owned(),
            market: MarketKind::Stock,
            conditions,
            retrigger: Retrigger {
                mode,
                cooldown_seconds: Some(60),
            },
        }
    }

    fn cond(kind: ConditionType, value: f64, reference: Reference) -> PriceCondition {
        PriceCondition {
            kind,
            value,
            reference,
        }
    }

    #[test]
    fn all_conditions_must_hold() {
        let config = config(
            vec![
                cond(ConditionType::PriceAbove, 100.0, Reference::PreviousClose),
                cond(ConditionType::PriceAbove, 200.0, Reference::PreviousClose),
            ],
            RetriggerMode::OneShot,
        );
        assert_eq!(
            evaluate(&config, &quote(150.0, None, None)),
            Evaluation::Miss,
            "AND 语义：一条不满足就不命中"
        );
    }

    #[test]
    fn pct_change_below_uses_positive_magnitude() {
        let config = config(
            vec![cond(
                ConditionType::PctChangeBelow,
                5.0,
                Reference::PreviousClose,
            )],
            RetriggerMode::OneShot,
        );
        assert!(matches!(
            evaluate(&config, &quote(94.0, Some(100.0), None)),
            Evaluation::Hit { .. }
        ));
        assert_eq!(
            evaluate(&config, &quote(96.0, Some(100.0), None)),
            Evaluation::Miss
        );
    }

    #[test]
    fn missing_reference_is_not_a_hit() {
        let config = config(
            vec![cond(ConditionType::PctChangeAbove, 1.0, Reference::DayOpen)],
            RetriggerMode::OneShot,
        );
        assert_eq!(
            evaluate(&config, &quote(150.0, Some(100.0), None)),
            Evaluation::MissingReference(Reference::DayOpen)
        );
    }

    #[test]
    fn cooldown_boundary_is_inclusive() {
        let now = Utc::now();
        assert!(should_trigger(
            RetriggerMode::Recurring,
            Duration::from_secs(60),
            Some(now - chrono::Duration::seconds(60)),
            now
        ));
        assert!(!should_trigger(
            RetriggerMode::Recurring,
            Duration::from_secs(60),
            Some(now - chrono::Duration::seconds(59)),
            now
        ));
    }

    #[test]
    fn invalid_configs_are_rejected() {
        let missing_symbol = PriceTriggerConfig {
            symbol: "  ".to_owned(),
            conditions: vec![cond(
                ConditionType::PriceAbove,
                1.0,
                Reference::PreviousClose,
            )],
            ..PriceTriggerConfig::default()
        };
        assert!(missing_symbol.validate().is_err());

        let no_conditions = PriceTriggerConfig {
            symbol: "NVDA".to_owned(),
            ..PriceTriggerConfig::default()
        };
        assert!(no_conditions.validate().is_err());

        let negative = config(
            vec![cond(
                ConditionType::PriceAbove,
                -1.0,
                Reference::PreviousClose,
            )],
            RetriggerMode::OneShot,
        );
        assert!(negative.validate().is_err());
    }
}
