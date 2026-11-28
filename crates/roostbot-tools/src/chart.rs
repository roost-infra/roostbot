//! 图表标注工具：`draw_chart_annotation` / `manage_chart_annotations`。
//!
//! 两个工具把 agent 想画的标注落进工作区的 `chart_annotations` 表（迁移
//! `0040_chart_annotations.sql`），并在成功后发一条 `artifact` 事件，前端
//! （`apps/web/src/pages/MarketView/stores/chartAnnotationStore.ts`）据此实时
//! 增删。
//!
//! ## 图表实例
//!
//! `chart_id = "{SYMBOL}:{timeframe}"`（symbol 大写）。同 symbol + timeframe
//! 再画 = 在同一张图上追加；换 ticker 或周期就是另一张图。
//!
//! ## 标注形状
//!
//! 与 dsalpha `src/tools/chart_annotation/schemas.py` 的 8 种变体一致，字段名与
//! 前端 `StoredAnnotation`（`chartAnnotationStore.ts`）逐字段相同：
//! `price_line` / `trendline` / `marker` / `vertical_line` / `rectangle` /
//! `text` / `event` / `fib_retracement`。
//!
//! 校验靠 serde 的 internally-tagged enum：未知 `type`、缺必填字段、非法的
//! `shape` / `position` / `style` 都是**参数错误**（`ToolError::InvalidArgs`），
//! 不会 panic；字符串长度/数值边界在 [`Annotation::validate`] 里再卡一遍。
//!
//! ## 失败语义：先落库、后发事件
//!
//! `draw` 的顺序是**先写库、成功后才把事件放进 [`ToolOutput::events`](roostbot_agent::tool::ToolOutput::events)**。
//! 写库失败 → 工具错误且没有事件（不出现"聊天气泡说画好了、图上却没有"的幽灵标注）。
//!
//! ## 事件通道
//!
//! 不另造 SSE：工具把 `AgentEvent::Artifact` 捎在返回值里，引擎在
//! `ToolCallFinished` 之前发出，`roostbot-wire` 把它映射成
//! `ItemKind::Artifact`，前端投影成 `event: artifact`（与 `todo_update` /
//! `command_output` 同一条 item → 通知通道）。payload 就是 dsalpha
//! `chart_annotation` artifact 的 `{op, workspace_id, chart_id, symbol,
//! timeframe, annotation_id, annotation}`。

use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use roostbot_agent::ToolRegistry;
use roostbot_agent::event::AgentEvent;
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolSpec};
use roostbot_core::ThreadId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

// ---------------------------------------------------------------- 常量

/// 画一条标注。
pub const DRAW_CHART_ANNOTATION_TOOL: &str = "draw_chart_annotation";
/// 查看 / 删除标注。
pub const MANAGE_CHART_ANNOTATIONS_TOOL: &str = "manage_chart_annotations";

/// 两个工具名（注册 / 断言共用一处）。
pub const CHART_ANNOTATION_TOOL_NAMES: &[&str] =
    &[DRAW_CHART_ANNOTATION_TOOL, MANAGE_CHART_ANNOTATIONS_TOOL];

/// 默认周期：与前端 / 行情接口一致（日线）。
pub const DEFAULT_TIMEFRAME: &str = "1day";

/// 图表周期白名单（与前端 `VALID_TIMEFRAMES` 一致）。
pub const TIMEFRAMES: &[&str] = &["1min", "5min", "15min", "30min", "1hour", "4hour", "1day"];

/// 字符串上限：与 dsalpha `schemas.py` 的 `_MAX_*` 对齐（纯展示字段，截短无损）。
const MAX_TIME_CHARS: usize = 40;
const MAX_LABEL_CHARS: usize = 200;
const MAX_COLOR_CHARS: usize = 64;
const MAX_DETAIL_CHARS: usize = 600;
/// 一次 remove 最多删多少条（防止 runaway agent 生成巨型 SQL 参数）。
const MAX_REMOVE_IDS: usize = 100;

/// artifact 事件 / 工具返回值里的制品类型。
const CHART_ANNOTATION_ARTIFACT: &str = "chart_annotation";

// ---------------------------------------------------------------- 标注形状

/// 线型（`price_line` / `vertical_line` 的 `style`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum LineStyle {
    /// 实线。
    #[default]
    Solid,
    /// 虚线。
    Dashed,
    /// 点线。
    Dotted,
}

fn dashed() -> LineStyle {
    LineStyle::Dashed
}

/// 标记形状（lightweight-charts 的 `shape`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum MarkerShape {
    /// 向上箭头。
    ArrowUp,
    /// 向下箭头。
    ArrowDown,
    /// 圆点。
    Circle,
    /// 方块。
    Square,
}

/// 标记相对 K 线的位置。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum MarkerPosition {
    /// K 线上方（默认）。
    #[default]
    AboveBar,
    /// K 线下方。
    BelowBar,
    /// K 线内部。
    InBar,
}

/// 一个 (time, price) 锚点。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TimePricePoint {
    /// ISO8601 时间（对齐到图表上的一根 K 线）。
    pub time: String,
    /// 价格（y 轴）。
    pub price: f64,
}

/// 8 种标注。`type` 是判别字段（`serde` 的 internally-tagged enum）。
///
/// 未知变体 / 缺字段在反序列化时就失败；可选字段的默认值与 dsalpha 一致。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Annotation {
    /// 水平价线（支撑 / 阻力 / 目标）。
    PriceLine {
        /// 价格水平。
        price: f64,
        /// 线上短标签。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// CSS 颜色。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
        /// 线型，默认实线。
        #[serde(default)]
        style: LineStyle,
    },
    /// 两点趋势线。
    Trendline {
        /// 起点。
        point1: TimePricePoint,
        /// 终点。
        point2: TimePricePoint,
        /// 线旁短标签。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// CSS 颜色。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
    },
    /// 单根 K 线上的图标标记。
    Marker {
        /// ISO8601 时间。
        time: String,
        /// 形状。
        shape: MarkerShape,
        /// 相对 K 线的位置，默认 `aboveBar`。
        #[serde(default)]
        position: MarkerPosition,
        /// 标记旁的短文字。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// CSS 颜色。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
    },
    /// 整张图的垂直时间线。
    VerticalLine {
        /// ISO8601 时间。
        time: String,
        /// 顶部短标签。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// CSS 颜色。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
        /// 线型，默认虚线。
        #[serde(default = "dashed")]
        style: LineStyle,
    },
    /// 时间 × 价格的矩形区间（供需区 / 盘整区）。
    Rectangle {
        /// 一角。
        point1: TimePricePoint,
        /// 对角。
        point2: TimePricePoint,
        /// 框内短标签。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// CSS 颜色（边框 + 半透明填充）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
    },
    /// 锚在 (time, price) 的自由文本。
    Text {
        /// ISO8601 时间。
        time: String,
        /// 价格（y 轴）。
        price: f64,
        /// 显示的文字。
        text: String,
        /// CSS 颜色。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
    },
    /// 新闻 / 事件徽标：短标题常显，长正文悬浮展示。
    Event {
        /// ISO8601 时间。
        time: String,
        /// 价格（y 轴）。
        price: f64,
        /// 短标题。
        title: String,
        /// 几句话的上下文（悬浮 / 点击展示）。
        detail: String,
        /// CSS 颜色。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
    },
    /// 斐波那契回撤（两点锚定一段行情）。
    FibRetracement {
        /// 一段行情的起点。
        point1: TimePricePoint,
        /// 终点。
        point2: TimePricePoint,
        /// 短标签。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        /// CSS 颜色。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color: Option<String>,
    },
}

impl Annotation {
    /// 线上 `type` 字符串。
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::PriceLine { .. } => "price_line",
            Self::Trendline { .. } => "trendline",
            Self::Marker { .. } => "marker",
            Self::VerticalLine { .. } => "vertical_line",
            Self::Rectangle { .. } => "rectangle",
            Self::Text { .. } => "text",
            Self::Event { .. } => "event",
            Self::FibRetracement { .. } => "fib_retracement",
        }
    }

    /// 字段级校验：字符串长度上限 + 数值有限性。
    ///
    /// serde 已经保证了"变体存在 + 必填字段在 + 枚举值合法"；这里只补 sed 的
    /// 上限，避免 runaway agent 把几十 KB 的文本写进 jsonb。
    ///
    /// # Errors
    ///
    /// 任一字段越界时返回可读原因。
    pub fn validate(&self) -> Result<(), String> {
        let finite = |value: f64, field: &str| {
            if value.is_finite() {
                Ok(())
            } else {
                Err(format!("{field} 必须是有限数字"))
            }
        };
        let short = |value: &Option<String>, max: usize, field: &str| match value {
            Some(value) if value.chars().count() > max => Err(format!("{field} 最多 {max} 个字符")),
            _ => Ok(()),
        };
        let time = |value: &str| {
            if value.trim().is_empty() {
                Err("time 不能为空".to_owned())
            } else if value.chars().count() > MAX_TIME_CHARS {
                Err(format!("time 最多 {MAX_TIME_CHARS} 个字符"))
            } else {
                Ok(())
            }
        };
        let point = |point: &TimePricePoint| {
            time(&point.time).and_then(|()| {
                if point.price.is_finite() {
                    Ok(())
                } else {
                    Err("point.price 必须是有限数字".to_owned())
                }
            })
        };
        match self {
            Self::PriceLine {
                price,
                label,
                color,
                ..
            } => finite(*price, "price")
                .and_then(|()| short(label, MAX_LABEL_CHARS, "label"))
                .and_then(|()| short(color, MAX_COLOR_CHARS, "color")),
            Self::Trendline {
                point1,
                point2,
                label,
                color,
            } => point(point1)
                .and_then(|()| point(point2))
                .and_then(|()| short(label, MAX_LABEL_CHARS, "label"))
                .and_then(|()| short(color, MAX_COLOR_CHARS, "color")),
            Self::Marker {
                time: at,
                text,
                color,
                ..
            } => time(at)
                .and_then(|()| short(text, MAX_LABEL_CHARS, "text"))
                .and_then(|()| short(color, MAX_COLOR_CHARS, "color")),
            Self::VerticalLine {
                time: at,
                label,
                color,
                ..
            } => time(at)
                .and_then(|()| short(label, MAX_LABEL_CHARS, "label"))
                .and_then(|()| short(color, MAX_COLOR_CHARS, "color")),
            Self::Rectangle {
                point1,
                point2,
                label,
                color,
            } => point(point1)
                .and_then(|()| point(point2))
                .and_then(|()| short(label, MAX_LABEL_CHARS, "label"))
                .and_then(|()| short(color, MAX_COLOR_CHARS, "color")),
            Self::Text {
                time: at,
                price,
                text,
                color,
            } => time(at)
                .and_then(|()| finite(*price, "price"))
                .and_then(|()| short(&Some(text.clone()), MAX_LABEL_CHARS, "text"))
                .and_then(|()| short(color, MAX_COLOR_CHARS, "color")),
            Self::Event {
                time: at,
                price,
                title,
                detail,
                color,
            } => time(at)
                .and_then(|()| finite(*price, "price"))
                .and_then(|()| short(&Some(title.clone()), MAX_LABEL_CHARS, "title"))
                .and_then(|()| short(&Some(detail.clone()), MAX_DETAIL_CHARS, "detail"))
                .and_then(|()| short(color, MAX_COLOR_CHARS, "color")),
            Self::FibRetracement {
                point1,
                point2,
                label,
                color,
            } => point(point1)
                .and_then(|()| point(point2))
                .and_then(|()| short(label, MAX_LABEL_CHARS, "label"))
                .and_then(|()| short(color, MAX_COLOR_CHARS, "color")),
        }
    }

    /// 序列化成落库 / 前端消费的完整标注（补上实例元数据）。
    ///
    /// 字段名与前端 `StoredAnnotation` 逐字一致：`annotation_id` / `symbol` /
    /// `timeframe` / `chart_id` + 变体自己的字段 + `type`。
    #[must_use]
    pub fn to_stored(
        &self,
        annotation_id: Uuid,
        symbol: &str,
        timeframe: &str,
        chart_id: &str,
    ) -> Value {
        let mut object = match serde_json::to_value(self) {
            Ok(Value::Object(object)) => object,
            _ => Map::new(),
        };
        object.insert("annotation_id".to_owned(), json!(annotation_id));
        object.insert("symbol".to_owned(), json!(symbol));
        object.insert("timeframe".to_owned(), json!(timeframe));
        object.insert("chart_id".to_owned(), json!(chart_id));
        Value::Object(object)
    }
}

// ---------------------------------------------------------------- 参数

fn default_timeframe() -> String {
    DEFAULT_TIMEFRAME.to_owned()
}

/// `draw_chart_annotation` 参数。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct DrawChartAnnotationArgs {
    /// 标的代码（如 `GOOGL`）。大小写不敏感，落库为大写。
    #[schemars(length(min = 1, max = 32))]
    pub symbol: String,
    /// 图表周期，默认 `1day`。
    #[serde(default = "default_timeframe")]
    pub timeframe: String,
    /// 标注内容；`type` 判别 8 种变体。
    pub annotation: Annotation,
}

/// `manage_chart_annotations` 的 action。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ManageAction {
    /// 列出这张图上的全部标注。
    List,
    /// 删除指定 id。
    Remove,
    /// 清空整张图。
    ClearAll,
}

/// `manage_chart_annotations` 参数。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ManageChartAnnotationsArgs {
    /// 标的代码（大小写不敏感，落库为大写）。
    #[schemars(length(min = 1, max = 32))]
    pub symbol: String,
    /// 图表周期，默认 `1day`。
    #[serde(default = "default_timeframe")]
    pub timeframe: String,
    /// 要做什么。
    pub action: ManageAction,
    /// `remove` 必填的标注 id（`list` / `clear_all` 不接受）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 100))]
    pub ids: Option<Vec<String>>,
}

// ---------------------------------------------------------------- 服务接口

/// 待落库的一条标注。`workspace_id` 由适配层从 thread 解析后补上。
#[derive(Debug, Clone, PartialEq)]
pub struct NewChartAnnotation {
    pub annotation_id: Uuid,
    /// `{SYMBOL}:{timeframe}`（大写）。
    pub chart_id: String,
    /// 大写标的。
    pub symbol: String,
    pub timeframe: String,
    /// 完整标注（`Annotation::to_stored` 的结果）。
    pub payload: Value,
}

/// 服务错误：跨工作区 / 线程不存在一律 `NotOwned`（不泄露存在性）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ChartAnnotationError {
    /// 线程不存在、没 owner，或工作区不属于该用户。
    #[error("图表标注不属于当前线程的工作区")]
    NotOwned,
    /// 存储不可用。
    #[error("图表标注存储不可用：{0}")]
    Unavailable(String),
}

/// 一次读取的图表实例快照。
#[derive(Debug, Clone, PartialEq)]
pub struct ChartSnapshot {
    /// 工作区 id（SSE / artifact 都要带上，前端按它分桶）。
    pub workspace_id: String,
    /// 标注 payload（完整、与前端 `StoredAnnotation` 同形）。
    pub annotations: Vec<Value>,
}

/// 一次删除的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChartMutation {
    pub workspace_id: String,
    /// 实际删除行数。
    pub removed: u64,
}

/// 图表标注的持久化接口。
///
/// 工具层不直接碰数据库：实现方（`roostbot-api::chart_tools`）负责
/// **thread → workspace → 归属校验**；校验失败返回 [`ChartAnnotationError::NotOwned`]，
/// 工具层翻成工具错误。
#[async_trait]
pub trait ChartAnnotationService: Send + Sync + std::fmt::Debug {
    /// 先落库，再返回该图当前的全部标注。
    async fn add(
        &self,
        thread_id: ThreadId,
        annotation: NewChartAnnotation,
    ) -> Result<ChartSnapshot, ChartAnnotationError>;

    /// 列出该图当前的全部标注。
    async fn list(
        &self,
        thread_id: ThreadId,
        chart_id: &str,
    ) -> Result<ChartSnapshot, ChartAnnotationError>;

    /// 删除指定 id。
    async fn remove(
        &self,
        thread_id: ThreadId,
        chart_id: &str,
        ids: &[Uuid],
    ) -> Result<ChartMutation, ChartAnnotationError>;

    /// 清空整张图。
    async fn clear(
        &self,
        thread_id: ThreadId,
        chart_id: &str,
    ) -> Result<ChartMutation, ChartAnnotationError>;
}

// ---------------------------------------------------------------- 装配

/// 把两个图表标注工具注册进 registry。
#[must_use]
pub fn with_chart_annotation_tools(
    registry: ToolRegistry,
    service: Arc<dyn ChartAnnotationService>,
) -> ToolRegistry {
    for tool in chart_annotation_tools(service) {
        registry.register(tool);
    }
    registry
}

/// 构造两个图表标注工具。
#[must_use]
pub fn chart_annotation_tools(service: Arc<dyn ChartAnnotationService>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(DrawChartAnnotation {
            service: Arc::clone(&service),
        }),
        Arc::new(ManageChartAnnotations { service }),
    ]
}

// ---------------------------------------------------------------- 内部助手

fn invalid_args(message: impl Into<String>) -> ToolError {
    ToolError::InvalidArgs(message.into())
}

/// 归一化标的：去空白、转大写；非空。
fn normalize_symbol(raw: &str) -> Result<String, ToolError> {
    let symbol = raw.trim().to_ascii_uppercase();
    if symbol.is_empty() {
        return Err(invalid_args(
            "symbol 不能为空：给一个标的代码，如 GOOGL / 600519.SH",
        ));
    }
    if symbol.chars().count() > 32 {
        return Err(invalid_args("symbol 最多 32 个字符"));
    }
    Ok(symbol)
}

/// 校验周期并返回规范值。
fn normalize_timeframe(raw: &str) -> Result<String, ToolError> {
    let timeframe = raw.trim().to_lowercase();
    if TIMEFRAMES.contains(&timeframe.as_str()) {
        Ok(timeframe)
    } else {
        Err(invalid_args(format!(
            "timeframe 不支持 {raw:?}；可用值：{}",
            TIMEFRAMES.join(" / ")
        )))
    }
}

/// `{SYMBOL}:{timeframe}`（symbol 已大写）。
#[must_use]
pub fn make_chart_id(symbol: &str, timeframe: &str) -> String {
    format!("{symbol}:{timeframe}")
}

/// 服务错误 → 工具错误（给模型稳定 code，可据此决定要不要重试）。
fn service_error(err: ChartAnnotationError) -> ToolError {
    match err {
        ChartAnnotationError::NotOwned => ToolError::coded(
            "chart_annotation_not_owned",
            "这个线程没有可写的图表工作区（线程不存在或工作区不属于当前用户），标注未保存。",
        ),
        ChartAnnotationError::Unavailable(message) => ToolError::coded(
            "chart_annotation_unavailable",
            format!("图表标注存储暂时不可用（{message}）；标注未保存，稍后重试。"),
        ),
    }
}

/// 一条标注的人类可读摘要（工具 content 的 `summary`）。
fn summarize(annotation: &Annotation, symbol: &str, timeframe: &str) -> String {
    let kind = annotation.type_name();
    let base = match annotation {
        Annotation::PriceLine { price, .. } => format!("在 ${price} 画了一条水平价线"),
        Annotation::Trendline { point1, point2, .. } => format!(
            "画了一条趋势线（{} ${} → {} ${}）",
            point1.time, point1.price, point2.time, point2.price
        ),
        Annotation::Marker { time, shape, .. } => {
            format!("在 {time} 放了一个 {shape:?} 标记")
        }
        Annotation::VerticalLine { time, .. } => format!("在 {time} 画了一条垂直线"),
        Annotation::Rectangle { point1, point2, .. } => format!(
            "画了一个区间（{} ${} → {} ${}）",
            point1.time, point1.price, point2.time, point2.price
        ),
        Annotation::Text {
            time, price, text, ..
        } => {
            format!("在 ({time}, ${price}) 写了「{text}」")
        }
        Annotation::Event {
            time, price, title, ..
        } => format!("在 {time}（${price}）标了事件「{title}」"),
        Annotation::FibRetracement { point1, point2, .. } => format!(
            "画了斐波那契回撤（{} ${} → {} ${}）",
            point1.time, point1.price, point2.time, point2.price
        ),
    };
    format!("{base}（{kind}）于 {symbol} {timeframe} 图。")
}

/// 当前时刻（微秒）——给前端聊天卡片排序"哪次读取更新"。
fn read_at_us() -> i64 {
    Utc::now().timestamp_micros()
}

/// 事件 payload 的公共字段。
fn event_base(
    op: &str,
    workspace_id: &str,
    chart_id: &str,
    symbol: &str,
    timeframe: &str,
) -> Value {
    json!({
        "op": op,
        "workspace_id": workspace_id,
        "chart_id": chart_id,
        "symbol": symbol,
        "timeframe": timeframe,
    })
}

// ---------------------------------------------------------------- draw

/// `draw_chart_annotation`。
#[derive(Debug)]
pub struct DrawChartAnnotation {
    service: Arc<dyn ChartAnnotationService>,
}

impl DrawChartAnnotation {
    /// 用给定服务构造。
    #[must_use]
    pub fn new(service: Arc<dyn ChartAnnotationService>) -> Self {
        Self { service }
    }
}

#[async_trait]
impl Tool for DrawChartAnnotation {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<DrawChartAnnotationArgs>(
            DRAW_CHART_ANNOTATION_TOOL,
            "在用户正在看的行情图上画一条标注（会实时出现在图上，并生成一张聊天卡片）。\
             8 种变体：price_line（水平价线）/ trendline（两点趋势线）/ marker（单根 K 线标记）/ \
             vertical_line（垂直时间线）/ rectangle（时间×价格区间）/ text（自由文本）/ \
             event（新闻事件徽标，带 title + detail）/ fib_retracement（斐波那契回撤）。\
             图表身份是 SYMBOL:timeframe（默认 1day）：同一组合再画会追加到同一张图。\
             先按用户想表达的分析选变体，不要自己画一张静态图。",
        )
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: DrawChartAnnotationArgs =
            serde_json::from_value(args).map_err(|err| invalid_args(err.to_string()))?;
        let symbol = normalize_symbol(&parsed.symbol)?;
        let timeframe = normalize_timeframe(&parsed.timeframe)?;
        parsed
            .annotation
            .validate()
            .map_err(|reason| invalid_args(format!("annotation 不合法：{reason}")))?;

        let chart_id = make_chart_id(&symbol, &timeframe);
        let annotation_id = Uuid::now_v7();
        let payload = parsed
            .annotation
            .to_stored(annotation_id, &symbol, &timeframe, &chart_id);
        let summary = summarize(&parsed.annotation, &symbol, &timeframe);

        // 先落库：失败就返回工具错误，**不**构造事件（不留幽灵标注）。
        let snapshot = self
            .service
            .add(
                ctx.thread_id,
                NewChartAnnotation {
                    annotation_id,
                    chart_id: chart_id.clone(),
                    symbol: symbol.clone(),
                    timeframe: timeframe.clone(),
                    payload: payload.clone(),
                },
            )
            .await
            .map_err(service_error)?;

        let mut event_payload = event_base(
            "add",
            &snapshot.workspace_id,
            &chart_id,
            &symbol,
            &timeframe,
        );
        if let Value::Object(object) = &mut event_payload {
            object.insert("annotation_id".to_owned(), json!(annotation_id));
            object.insert("annotation".to_owned(), payload);
        }

        let artifact = json!({
            "type": CHART_ANNOTATION_ARTIFACT,
            "op": "add",
            "workspace_id": snapshot.workspace_id,
            "chart_id": chart_id,
            "symbol": symbol,
            "timeframe": timeframe,
            "annotation_id": annotation_id,
            "annotations": snapshot.annotations,
            "read_at_us": read_at_us(),
        });
        // 制品的**同一份数据**同时给模型（content）和前端（artifact 字段）：
        // 前端卡片不需要再从 content 里解析 JSON，`tool_result.artifact` 直接可渲染。
        let content = json!({ "summary": summary, "artifact": artifact.clone() });
        Ok(ToolOutput {
            content: content.to_string(),
            preview: summary,
            events: vec![AgentEvent::Artifact {
                artifact_type: CHART_ANNOTATION_ARTIFACT.to_owned(),
                artifact_id: annotation_id.to_string(),
                payload: event_payload,
            }],
            artifact: Some(artifact),
        })
    }
}

// ---------------------------------------------------------------- manage

/// `manage_chart_annotations`。
#[derive(Debug)]
pub struct ManageChartAnnotations {
    service: Arc<dyn ChartAnnotationService>,
}

impl ManageChartAnnotations {
    /// 用给定服务构造。
    #[must_use]
    pub fn new(service: Arc<dyn ChartAnnotationService>) -> Self {
        Self { service }
    }
}

#[async_trait]
impl Tool for ManageChartAnnotations {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ManageChartAnnotationsArgs>(
            MANAGE_CHART_ANNOTATIONS_TOOL,
            "查看或删除行情图上的标注（图表身份 SYMBOL:timeframe，默认 1day）。\
             action='list' 返回这张图的全部标注；action='remove' 按 ids 删（ids 必填且非空，\
             先用 list 拿 id）；action='clear_all' 清空整张图。",
        )
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: ManageChartAnnotationsArgs =
            serde_json::from_value(args).map_err(|err| invalid_args(err.to_string()))?;
        let symbol = normalize_symbol(&parsed.symbol)?;
        let timeframe = normalize_timeframe(&parsed.timeframe)?;
        let chart_id = make_chart_id(&symbol, &timeframe);

        match parsed.action {
            ManageAction::List => {
                if parsed.ids.is_some() {
                    return Err(invalid_args(
                        "'list' 不接受 ids：直接调用 manage_chart_annotations(action='list')。",
                    ));
                }
                let snapshot = self
                    .service
                    .list(ctx.thread_id, &chart_id)
                    .await
                    .map_err(service_error)?;
                let summary = format!("{chart_id} 上有 {} 条标注。", snapshot.annotations.len());
                let artifact = json!({
                    "type": CHART_ANNOTATION_ARTIFACT,
                    "op": "list",
                    "workspace_id": snapshot.workspace_id,
                    "chart_id": chart_id,
                    "symbol": symbol,
                    "timeframe": timeframe,
                    "annotations": snapshot.annotations,
                });
                let content = json!({ "summary": summary, "artifact": artifact });
                Ok(ToolOutput::text(content.to_string()))
            }
            ManageAction::Remove => {
                let raw_ids = parsed.ids.unwrap_or_default();
                if raw_ids.is_empty() {
                    return Err(invalid_args(
                        "'remove' 需要非空的 ids：先 list 拿 id，或用 clear_all 清空整张图。",
                    ));
                }
                if raw_ids.len() > MAX_REMOVE_IDS {
                    return Err(invalid_args(format!(
                        "一次最多删除 {MAX_REMOVE_IDS} 条标注"
                    )));
                }
                let mut ids = Vec::with_capacity(raw_ids.len());
                for raw in &raw_ids {
                    let id = Uuid::parse_str(raw.trim()).map_err(|_| {
                        invalid_args(format!("ids 里的 {raw:?} 不是合法的标注 id（UUID）"))
                    })?;
                    ids.push(id);
                }
                let mutation = self
                    .service
                    .remove(ctx.thread_id, &chart_id, &ids)
                    .await
                    .map_err(service_error)?;
                let mut event_payload = event_base(
                    "remove",
                    &mutation.workspace_id,
                    &chart_id,
                    &symbol,
                    &timeframe,
                );
                if let Value::Object(object) = &mut event_payload {
                    object.insert("ids".to_owned(), json!(raw_ids));
                }
                let summary = format!("已从 {chart_id} 删除 {} 条标注。", mutation.removed);
                let artifact = json!({
                    "type": CHART_ANNOTATION_ARTIFACT,
                    "op": "remove",
                    "workspace_id": mutation.workspace_id,
                    "chart_id": chart_id,
                    "symbol": symbol,
                    "timeframe": timeframe,
                    "removed": mutation.removed,
                    "ids": raw_ids,
                });
                let content = json!({ "summary": summary, "artifact": artifact });
                Ok(ToolOutput {
                    content: content.to_string(),
                    preview: summary,
                    events: vec![AgentEvent::Artifact {
                        artifact_type: CHART_ANNOTATION_ARTIFACT.to_owned(),
                        artifact_id: format!("remove:{chart_id}"),
                        payload: event_payload,
                    }],
                    artifact: None,
                })
            }
            ManageAction::ClearAll => {
                if parsed.ids.is_some() {
                    return Err(invalid_args(
                        "'clear_all' 不接受 ids：要部分删除请用 action='remove'。",
                    ));
                }
                let mutation = self
                    .service
                    .clear(ctx.thread_id, &chart_id)
                    .await
                    .map_err(service_error)?;
                // 前端 `applyAnnotationArtifact` 认的 op 是 `clear`（见
                // `chartAnnotationStore.ts` 的 `op === 'clear'` 分支）。
                let event_payload = event_base(
                    "clear",
                    &mutation.workspace_id,
                    &chart_id,
                    &symbol,
                    &timeframe,
                );
                let summary = format!("已清空 {chart_id} 上的 {} 条标注。", mutation.removed);
                let artifact = json!({
                    "type": CHART_ANNOTATION_ARTIFACT,
                    "op": "clear",
                    "workspace_id": mutation.workspace_id,
                    "chart_id": chart_id,
                    "symbol": symbol,
                    "timeframe": timeframe,
                    "cleared": mutation.removed,
                });
                let content = json!({ "summary": summary, "artifact": artifact });
                Ok(ToolOutput {
                    content: content.to_string(),
                    preview: summary,
                    events: vec![AgentEvent::Artifact {
                        artifact_type: CHART_ANNOTATION_ARTIFACT.to_owned(),
                        artifact_id: format!("clear:{chart_id}"),
                        payload: event_payload,
                    }],
                    artifact: None,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use roostbot_core::{RunId, ThreadId};
    use serde_json::json;

    use super::*;

    // ------------------------------------------------------------ 假服务

    #[derive(Debug, Default)]
    struct FakeService {
        inner: Mutex<HashMap<String, Vec<Value>>>,
        fail: AtomicBool,
        not_owned: AtomicBool,
    }

    impl FakeService {
        fn new() -> Self {
            Self::default()
        }

        fn failing() -> Self {
            let service = Self::default();
            service.fail.store(true, Ordering::SeqCst);
            service
        }

        fn foreign() -> Self {
            let service = Self::default();
            service.not_owned.store(true, Ordering::SeqCst);
            service
        }

        fn seed(&self, chart_id: &str, value: Value) {
            self.inner
                .lock()
                .expect("fake 锁")
                .entry(chart_id.to_owned())
                .or_default()
                .push(value);
        }

        fn rows(&self, chart_id: &str) -> Vec<Value> {
            self.inner
                .lock()
                .expect("fake 锁")
                .get(chart_id)
                .cloned()
                .unwrap_or_default()
        }

        fn check(&self) -> Result<(), ChartAnnotationError> {
            if self.not_owned.load(Ordering::SeqCst) {
                return Err(ChartAnnotationError::NotOwned);
            }
            if self.fail.load(Ordering::SeqCst) {
                return Err(ChartAnnotationError::Unavailable(
                    "注入的存储错误".to_owned(),
                ));
            }
            Ok(())
        }
    }

    #[async_trait]
    impl ChartAnnotationService for FakeService {
        async fn add(
            &self,
            _thread_id: ThreadId,
            annotation: NewChartAnnotation,
        ) -> Result<ChartSnapshot, ChartAnnotationError> {
            self.check()?;
            self.seed(&annotation.chart_id, annotation.payload);
            Ok(ChartSnapshot {
                workspace_id: "ws-1".to_owned(),
                annotations: self.rows(&annotation.chart_id),
            })
        }

        async fn list(
            &self,
            _thread_id: ThreadId,
            chart_id: &str,
        ) -> Result<ChartSnapshot, ChartAnnotationError> {
            self.check()?;
            Ok(ChartSnapshot {
                workspace_id: "ws-1".to_owned(),
                annotations: self.rows(chart_id),
            })
        }

        async fn remove(
            &self,
            _thread_id: ThreadId,
            chart_id: &str,
            ids: &[Uuid],
        ) -> Result<ChartMutation, ChartAnnotationError> {
            self.check()?;
            let mut inner = self.inner.lock().expect("fake 锁");
            let rows = inner.entry(chart_id.to_owned()).or_default();
            let before = rows.len();
            rows.retain(|value| {
                !ids.iter().any(|id| {
                    value
                        .get("annotation_id")
                        .and_then(Value::as_str)
                        .is_some_and(|stored| stored == id.to_string())
                })
            });
            Ok(ChartMutation {
                workspace_id: "ws-1".to_owned(),
                removed: u64::try_from(before - rows.len()).unwrap_or(0),
            })
        }

        async fn clear(
            &self,
            _thread_id: ThreadId,
            chart_id: &str,
        ) -> Result<ChartMutation, ChartAnnotationError> {
            self.check()?;
            let mut inner = self.inner.lock().expect("fake 锁");
            let removed = inner.remove(chart_id).map_or(0, |rows| rows.len());
            Ok(ChartMutation {
                workspace_id: "ws-1".to_owned(),
                removed: u64::try_from(removed).unwrap_or(0),
            })
        }
    }

    fn ctx() -> ToolCtx {
        ToolCtx {
            thread_id: ThreadId::now(),
            run_id: RunId::now(),
            call_id: "call-1".to_owned(),
            turn_id: None,
            preapproved: false,
        }
    }

    async fn draw(service: &Arc<FakeService>, args: Value) -> Result<ToolOutput, ToolError> {
        let tool = DrawChartAnnotation::new(Arc::clone(service) as Arc<dyn ChartAnnotationService>);
        tool.call(&ctx(), args).await
    }

    async fn manage(service: &Arc<FakeService>, args: Value) -> Result<ToolOutput, ToolError> {
        let tool =
            ManageChartAnnotations::new(Arc::clone(service) as Arc<dyn ChartAnnotationService>);
        tool.call(&ctx(), args).await
    }

    fn content(output: &ToolOutput) -> Value {
        serde_json::from_str(&output.content).expect("工具 content 是 JSON")
    }

    // ------------------------------------------------------------ 8 种变体

    fn valid_cases() -> Vec<(&'static str, Value)> {
        vec![
            (
                "price_line",
                json!({"type": "price_line", "price": 205.5, "label": "Resistance", "style": "dashed"}),
            ),
            (
                "trendline",
                json!({"type": "trendline", "point1": {"time": "2024-10-16T00:00:00Z", "price": 180.0}, "point2": {"time": "2024-12-02T00:00:00Z", "price": 210.0}}),
            ),
            (
                "marker",
                json!({"type": "marker", "time": "2024-11-14T00:00:00Z", "shape": "arrowUp", "position": "belowBar", "text": "Earnings"}),
            ),
            (
                "vertical_line",
                json!({"type": "vertical_line", "time": "2024-11-14T00:00:00Z", "label": "FOMC"}),
            ),
            (
                "rectangle",
                json!({"type": "rectangle", "point1": {"time": "2024-10-01T00:00:00Z", "price": 180.0}, "point2": {"time": "2024-11-01T00:00:00Z", "price": 200.0}, "label": "Demand"}),
            ),
            (
                "text",
                json!({"type": "text", "time": "2024-10-16T00:00:00Z", "price": 200.0, "text": "watch this"}),
            ),
            (
                "event",
                json!({"type": "event", "time": "2024-11-14T00:00:00Z", "price": 205.0, "title": "Q3 beat", "detail": "Revenue came in 8% above consensus."}),
            ),
            (
                "fib_retracement",
                json!({"type": "fib_retracement", "point1": {"time": "2024-09-01T00:00:00Z", "price": 160.0}, "point2": {"time": "2024-11-01T00:00:00Z", "price": 210.0}, "label": "Sep-Nov"}),
            ),
        ]
    }

    #[test]
    fn all_eight_variants_parse_and_validate() {
        for (name, raw) in valid_cases() {
            let parsed: Annotation = serde_json::from_value(raw.clone())
                .unwrap_or_else(|err| panic!("{name} 应能反序列化: {err}"));
            assert_eq!(parsed.type_name(), name);
            parsed
                .validate()
                .unwrap_or_else(|err| panic!("{name} 应通过校验: {err}"));
        }
    }

    #[test]
    fn every_variant_rejects_a_missing_required_field() {
        // 每个变体摘掉一个必填字段（price / point1 / time / shape / text / title / detail）。
        let missing = [
            ("price_line", "price"),
            ("trendline", "point1"),
            ("marker", "shape"),
            ("vertical_line", "time"),
            ("rectangle", "point2"),
            ("text", "text"),
            ("event", "title"),
            ("fib_retracement", "point1"),
        ];
        let cases = valid_cases();
        for (name, field) in missing {
            let mut value = cases
                .iter()
                .find(|(variant, _)| *variant == name)
                .expect("变体存在")
                .1
                .clone();
            value.as_object_mut().expect("对象").remove(field);
            assert!(
                serde_json::from_value::<Annotation>(value).is_err(),
                "{name} 缺 {field} 应失败"
            );
        }
    }

    #[test]
    fn unknown_type_is_rejected() {
        let err = serde_json::from_value::<Annotation>(json!({"type": "bogus", "price": 1.0}))
            .expect_err("未知 type 应失败");
        assert!(err.to_string().contains("bogus"));
    }

    #[test]
    fn invalid_enum_values_are_rejected() {
        for raw in [
            json!({"type": "marker", "time": "2024-01-01T00:00:00Z", "shape": "triangle"}),
            json!({"type": "marker", "time": "2024-01-01T00:00:00Z", "shape": "circle", "position": "left"}),
            json!({"type": "price_line", "price": 1.0, "style": "wavy"}),
        ] {
            assert!(serde_json::from_value::<Annotation>(raw).is_err());
        }
    }

    #[test]
    fn overlong_strings_are_rejected() {
        let long = "x".repeat(MAX_DETAIL_CHARS + 1);
        let value = json!({"type": "event", "time": "2024-11-14T00:00:00Z", "price": 1.0, "title": "t", "detail": long});
        let parsed: Annotation = serde_json::from_value(value).expect("结构合法");
        assert!(parsed.validate().is_err());
    }

    // ------------------------------------------------------------ draw

    #[tokio::test]
    async fn draw_persists_and_emits_exactly_one_artifact_event() {
        let service = Arc::new(FakeService::new());
        let output = draw(
            &service,
            json!({
                "symbol": "googl",
                "annotation": {"type": "price_line", "price": 205.0, "label": "Resistance"}
            }),
        )
        .await
        .expect("画图成功");

        // 落库一次，chart_id 大写化 + 默认 1day。
        let rows = service.rows("GOOGL:1day");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["symbol"], "GOOGL");
        assert_eq!(rows[0]["timeframe"], "1day");
        assert_eq!(rows[0]["chart_id"], "GOOGL:1day");
        assert_eq!(rows[0]["type"], "price_line");

        // 事件恰好一条，类型 / id / payload 都对。
        assert_eq!(output.events.len(), 1);
        let AgentEvent::Artifact {
            artifact_type,
            artifact_id,
            payload,
        } = &output.events[0]
        else {
            panic!("应发 Artifact 事件");
        };
        assert_eq!(artifact_type, "chart_annotation");
        assert_eq!(payload["op"], "add");
        assert_eq!(payload["workspace_id"], "ws-1");
        assert_eq!(payload["chart_id"], "GOOGL:1day");
        assert_eq!(payload["symbol"], "GOOGL");
        assert_eq!(payload["timeframe"], "1day");
        assert_eq!(payload["annotation_id"], rows[0]["annotation_id"]);
        assert_eq!(artifact_id, rows[0]["annotation_id"].as_str().unwrap());
        // 前端 StoredAnnotation 的字段逐字段在 annotation 里。
        let stored = &payload["annotation"];
        for field in [
            "annotation_id",
            "symbol",
            "timeframe",
            "chart_id",
            "type",
            "price",
            "label",
            "style",
        ] {
            assert!(stored.get(field).is_some(), "annotation 缺 {field}");
        }
        assert_eq!(stored["type"], "price_line");
        assert_eq!(stored["style"], "solid");
    }

    #[tokio::test]
    async fn draw_returns_the_whole_chart_in_the_artifact() {
        let service = Arc::new(FakeService::new());
        service.seed(
            "GOOGL:1day",
            json!({"annotation_id": "old", "type": "text"}),
        );
        let output = draw(
            &service,
            json!({
                "symbol": "GOOGL",
                "timeframe": "1hour",
                "annotation": {"type": "marker", "time": "2024-11-14T00:00:00Z", "shape": "circle"}
            }),
        )
        .await
        .expect("画图成功");

        // 1hour 是独立实例，不带 1day 的旧标注。
        let artifact = &content(&output)["artifact"];
        assert_eq!(artifact["chart_id"], "GOOGL:1hour");
        assert_eq!(artifact["timeframe"], "1hour");
        assert_eq!(artifact["annotations"].as_array().map(Vec::len), Some(1));
        assert_eq!(artifact["type"], "chart_annotation");
        // 同一份制品也放在 `ToolOutput.artifact`：引擎不必再解析 content，
        // `tool_result.artifact` 直接有数据可渲染。
        let direct = output.artifact.as_ref().expect("draw 应显式带 artifact");
        assert_eq!(direct, artifact);
        assert_eq!(direct["annotations"].as_array().map(Vec::len), Some(1));
    }

    #[tokio::test]
    async fn draw_failure_emits_no_event_and_persists_nothing() {
        let service = Arc::new(FakeService::failing());
        let err = draw(
            &service,
            json!({
                "symbol": "GOOGL",
                "annotation": {"type": "price_line", "price": 205.0}
            }),
        )
        .await
        .expect_err("存储失败应是工具错误");
        assert!(matches!(err, ToolError::Coded { .. }));
        assert!(service.rows("GOOGL:1day").is_empty());
    }

    #[tokio::test]
    async fn draw_rejects_unknown_timeframe() {
        let service = Arc::new(FakeService::new());
        let err = draw(
            &service,
            json!({
                "symbol": "GOOGL",
                "timeframe": "1week",
                "annotation": {"type": "price_line", "price": 1.0}
            }),
        )
        .await
        .expect_err("未知周期应失败");
        assert!(matches!(err, ToolError::InvalidArgs(_)));
        assert!(service.rows("GOOGL:1week").is_empty());
    }

    #[tokio::test]
    async fn draw_rejects_not_owned_workspace() {
        let service = Arc::new(FakeService::foreign());
        let err = draw(
            &service,
            json!({
                "symbol": "GOOGL",
                "annotation": {"type": "price_line", "price": 1.0}
            }),
        )
        .await
        .expect_err("跨工作区应失败");
        assert!(matches!(err, ToolError::Coded { .. }));
    }

    // ------------------------------------------------------------ manage

    /// 前端 `applyAnnotationArtifact` 逐字段读这些键；缺一个就不画 / 不删。
    #[tokio::test]
    async fn artifact_event_payloads_match_the_frontend_contract() {
        let service = Arc::new(FakeService::new());
        let add = draw(
            &service,
            json!({
                "symbol": "GOOGL",
                "annotation": {"type": "price_line", "price": 205.0}
            }),
        )
        .await
        .expect("add");
        #[allow(clippy::items_after_statements)] // 只服务本用例的 payload 键集合断言
        fn keys(value: &Value) -> Vec<&str> {
            let mut keys: Vec<&str> = value
                .as_object()
                .expect("payload 对象")
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            keys
        }
        let AgentEvent::Artifact { payload, .. } = &add.events[0] else {
            panic!("add 应发 Artifact 事件");
        };
        assert_eq!(
            keys(payload),
            [
                "annotation",
                "annotation_id",
                "chart_id",
                "op",
                "symbol",
                "timeframe",
                "workspace_id"
            ]
        );
        // 前端 `applyAnnotationArtifact` 只认这三个 op：add / remove / clear。
        assert_eq!(payload["op"], "add");

        // remove：ids 是数组（前端 `remove(workspace, chart, ids)`）。
        let id = Uuid::now_v7();
        let remove = manage(
            &service,
            json!({"symbol": "GOOGL", "action": "remove", "ids": [id.to_string()]}),
        )
        .await
        .expect("remove");
        let AgentEvent::Artifact { payload, .. } = &remove.events[0] else {
            panic!("remove 应发 Artifact 事件");
        };
        assert_eq!(payload["op"], "remove");
        assert!(payload["ids"].is_array());

        // clear：前端的 clear 分支只读 op（payload 里不能再夹 ids）。
        let clear = manage(&service, json!({"symbol": "GOOGL", "action": "clear_all"}))
            .await
            .expect("clear");
        let AgentEvent::Artifact { payload, .. } = &clear.events[0] else {
            panic!("clear 应发 Artifact 事件");
        };
        assert_eq!(payload["op"], "clear");
        assert!(payload.get("ids").is_none());
    }

    #[tokio::test]
    async fn manage_list_returns_annotations_without_event() {
        let service = Arc::new(FakeService::new());
        service.seed("GOOGL:1day", json!({"annotation_id": "a", "type": "text"}));
        service.seed(
            "GOOGL:1day",
            json!({"annotation_id": "b", "type": "marker"}),
        );
        let output = manage(&service, json!({"symbol": "googl", "action": "list"}))
            .await
            .expect("list 成功");
        assert!(output.events.is_empty());
        assert_eq!(
            content(&output)["artifact"]["annotations"]
                .as_array()
                .map(Vec::len),
            Some(2)
        );
    }

    #[tokio::test]
    async fn manage_remove_emits_remove_with_ids() {
        let service = Arc::new(FakeService::new());
        let id = Uuid::now_v7();
        service.seed(
            "GOOGL:1day",
            json!({"annotation_id": id.to_string(), "type": "text"}),
        );
        let output = manage(
            &service,
            json!({"symbol": "GOOGL", "action": "remove", "ids": [id.to_string()]}),
        )
        .await
        .expect("remove 成功");
        assert!(service.rows("GOOGL:1day").is_empty());
        assert_eq!(output.events.len(), 1);
        let AgentEvent::Artifact { payload, .. } = &output.events[0] else {
            panic!("应发 Artifact 事件");
        };
        assert_eq!(payload["op"], "remove");
        assert_eq!(payload["ids"], json!([id.to_string()]));
    }

    #[tokio::test]
    async fn manage_remove_requires_non_empty_ids() {
        let service = Arc::new(FakeService::new());
        for ids in [json!([]), json!(null)] {
            let err = manage(
                &service,
                json!({"symbol": "GOOGL", "action": "remove", "ids": ids}),
            )
            .await
            .expect_err("空 ids 应失败");
            assert!(matches!(err, ToolError::InvalidArgs(_)));
        }
    }

    #[tokio::test]
    async fn manage_clear_all_emits_clear() {
        let service = Arc::new(FakeService::new());
        service.seed("GOOGL:1day", json!({"annotation_id": "a"}));
        service.seed("GOOGL:1day", json!({"annotation_id": "b"}));
        let output = manage(&service, json!({"symbol": "GOOGL", "action": "clear_all"}))
            .await
            .expect("clear 成功");
        assert!(service.rows("GOOGL:1day").is_empty());
        let AgentEvent::Artifact { payload, .. } = &output.events[0] else {
            panic!("应发 Artifact 事件");
        };
        // 前端的 `applyAnnotationArtifact` 只认 `op === 'clear'`。
        assert_eq!(payload["op"], "clear");
    }

    #[tokio::test]
    async fn manage_rejects_ids_for_list_and_clear() {
        let service = Arc::new(FakeService::new());
        for action in ["list", "clear_all"] {
            let err = manage(
                &service,
                json!({"symbol": "GOOGL", "action": action, "ids": ["x"]}),
            )
            .await
            .expect_err("list/clear_all 不接受 ids");
            assert!(matches!(err, ToolError::InvalidArgs(_)));
        }
    }

    #[tokio::test]
    async fn manage_rejects_malformed_ids() {
        let service = Arc::new(FakeService::new());
        let err = manage(
            &service,
            json!({"symbol": "GOOGL", "action": "remove", "ids": ["not-a-uuid"]}),
        )
        .await
        .expect_err("非法 id 应失败");
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }

    #[test]
    fn chart_id_is_uppercase_and_timeframe_defaults_to_one_day() {
        let parsed: DrawChartAnnotationArgs = serde_json::from_value(json!({
            "symbol": "googl",
            "annotation": {"type": "price_line", "price": 1.0}
        }))
        .expect("默认周期");
        assert_eq!(parsed.timeframe, DEFAULT_TIMEFRAME);
        assert_eq!(
            make_chart_id(
                &normalize_symbol(&parsed.symbol).unwrap(),
                &parsed.timeframe
            ),
            "GOOGL:1day"
        );
    }

    #[test]
    fn timeframe_matching_is_case_insensitive() {
        assert_eq!(normalize_timeframe("1DAY").unwrap(), "1day");
        assert_eq!(normalize_timeframe(" 4Hour ").unwrap(), "4hour");
    }

    #[test]
    fn draw_spec_exposes_all_eight_variants() {
        let service = Arc::new(FakeService::new()) as Arc<dyn ChartAnnotationService>;
        let spec = DrawChartAnnotation::new(service).spec();
        let schema = serde_json::to_string(&spec.parameters).expect("schema 是 JSON");
        for variant in [
            "price_line",
            "trendline",
            "marker",
            "vertical_line",
            "rectangle",
            "text",
            "event",
            "fib_retracement",
        ] {
            assert!(schema.contains(variant), "工具 schema 缺变体 {variant}");
        }
        assert_eq!(spec.name, DRAW_CHART_ANNOTATION_TOOL);
    }

    #[test]
    fn both_tool_names_are_registered() {
        let service = Arc::new(FakeService::new());
        let registry = with_chart_annotation_tools(
            ToolRegistry::new(),
            Arc::clone(&service) as Arc<dyn ChartAnnotationService>,
        );
        for name in CHART_ANNOTATION_TOOL_NAMES {
            assert!(registry.get(name).is_some(), "缺工具 {name}");
        }
    }
}
