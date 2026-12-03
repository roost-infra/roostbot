//! 核心 agent 工具：自唤醒、看自己的状态、知识笔记、房间、制品发布。
//!
//! ## 为什么是"薄包装"
//!
//! 这些能力的权威实现都在后端（HTTP 路由 / service 函数 / store），工具层**只**
//! 做三件事：参数 schema、调用后端、把错误翻成模型能读懂的形状。判定与写库逻辑
//! 一律落在 `roostbot-api` 的适配层（[`AgentToolDeps`] 的各个 trait 实现），工具
//! 里没有第二套业务规则。
//!
//! 后端能力以 trait 注入而不是把 `AppState` 搬进本 crate：`roostbot-tools` 不认识
//! HTTP 状态、数据库或工作区路径解析；这也让每个工具可以用 fake service 做单测。
//!
//! ## 能力门禁
//!
//! 知识 / 房间 / 制品各自是一个能力族（[`AgentToolFamily`]）。适配层没有提供
//! 对应 service，或部署用 [`DISABLED_ENV`] 关掉这一族时，工具**不注册**——模型
//! 不会看到一个必然失败的工具。`update_plan` 没有后端依赖，永远注册。

use std::collections::BTreeSet;
use std::fmt::Debug;
use std::path::{Component, Path};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Utc};
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolRegistry, ToolSpec};
use roostbot_core::{RunId, ThreadId, TurnId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::plan::{PlanState, UpdatePlan};

// ------------------------------------------------------------------ 错误

/// 后端 service 返回的错误。工具把它翻译成 [`ToolError`]：
///
/// - 归属失败 → `NotFound`（不回显"别人的资源存在"），模型能读懂且不泄露存在性；
/// - 参数 / 拒绝 / 需要审批各自有稳定变体，不靠字符串猜；
/// - 内部失败统一 `Failed`，由模型转述给用户。
#[derive(Debug, thiserror::Error)]
pub enum AgentToolError {
    /// 线程 / 工作区 / 房间不属于当前用户（或不存在——两者对外不区分）。
    #[error("{0}")]
    NotOwned(String),
    /// 目标不存在（当前用户可见的范围内）。
    #[error("{0}")]
    NotFound(String),
    /// 参数非法。
    #[error("{0}")]
    InvalidArgs(String),
    /// 被策略拒绝。
    #[error("{0}")]
    Forbidden(String),
    /// 需要人工审批才能继续（本次没有执行）。
    #[error("{0}")]
    ApprovalRequired(String),
    /// 后端暂时不可用（存储 / 文件系统）。
    #[error("{0}")]
    Unavailable(String),
    /// 其它失败。
    #[error("{0}")]
    Failed(String),
}

impl AgentToolError {
    /// 翻译成引擎认识的工具错误。
    #[must_use]
    pub fn into_tool_error(self) -> ToolError {
        match self {
            Self::NotOwned(message) | Self::NotFound(message) => ToolError::NotFound(message),
            Self::InvalidArgs(message) => ToolError::InvalidArgs(message),
            Self::Forbidden(message) => ToolError::Refused(message),
            Self::ApprovalRequired(message) => ToolError::NeedsApproval(message),
            Self::Unavailable(message) | Self::Failed(message) => ToolError::Failed(message),
        }
    }
}

// ------------------------------------------------------------ 后端 service

/// 线程状态与自唤醒。一个 trait：两者都以"当前线程 + 当前用户"为键。
#[async_trait]
pub trait ThreadStatusService: Send + Sync + Debug {
    /// 回合状态、待处理消息、模型、上下文 token 估算、运行中的 run。
    async fn thread_status(
        &self,
        user_id: &str,
        thread_id: ThreadId,
    ) -> Result<Value, AgentToolError>;

    /// 落一条定时唤醒，返回 `{id, fire_at, message}`。到点由 worker sweep 起回合。
    async fn schedule_wakeup(
        &self,
        user_id: &str,
        thread_id: ThreadId,
        fire_at: DateTime<Utc>,
        message: &str,
    ) -> Result<Value, AgentToolError>;
}

/// 知识库（home 工作区的 `knowledge/` 目录）。
#[async_trait]
pub trait KnowledgeService: Send + Sync + Debug {
    async fn list_notes(
        &self,
        user_id: &str,
        path: Option<&str>,
        depth: u32,
    ) -> Result<Value, AgentToolError>;
    async fn read_note(&self, user_id: &str, path: &str) -> Result<Value, AgentToolError>;
    async fn write_note(
        &self,
        user_id: &str,
        path: &str,
        content: &str,
    ) -> Result<Value, AgentToolError>;
    async fn search(
        &self,
        user_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Value, AgentToolError>;
    /// 在 `from` 笔记末尾插入指向 `to` 的 wikilink（已存在则不重复写）。
    async fn link_notes(
        &self,
        user_id: &str,
        from: &str,
        to: &str,
    ) -> Result<Value, AgentToolError>;
    /// 按 frontmatter 的 `symbols` / `sectors` 查相关笔记。
    async fn related(
        &self,
        user_id: &str,
        symbol: Option<&str>,
        sector: Option<&str>,
        limit: usize,
    ) -> Result<Value, AgentToolError>;
}

/// 房间：列表、读日志、发消息。
#[async_trait]
pub trait RoomService: Send + Sync + Debug {
    async fn list_rooms(&self, user_id: &str) -> Result<Value, AgentToolError>;
    /// `room_id=None` = 当前线程所属的房间。
    async fn read_room(
        &self,
        user_id: &str,
        thread_id: ThreadId,
        room_id: Option<&str>,
        limit: usize,
    ) -> Result<Value, AgentToolError>;
    /// 发一条消息。实现方必须把消息**绑定到当前回合的 run**（消息来源可审计）。
    async fn post_to_room(
        &self,
        user_id: &str,
        thread_id: ThreadId,
        run_id: RunId,
        turn_id: Option<TurnId>,
        room_id: Option<&str>,
        content: &str,
    ) -> Result<Value, AgentToolError>;
}

/// 制品发布。
#[async_trait]
pub trait ArtifactService: Send + Sync + Debug {
    /// 从工作区路径发布。跨出当前工作区的目标必须返回
    /// [`AgentToolError::ApprovalRequired`]（**只负责发起**，执行由审批链决定）。
    #[allow(clippy::too_many_arguments)]
    async fn publish(
        &self,
        user_id: &str,
        thread_id: ThreadId,
        path: &str,
        name: Option<&str>,
        title: Option<&str>,
        label: Option<&str>,
        workspace_id: Option<&str>,
    ) -> Result<Value, AgentToolError>;
}

// ---------------------------------------------------------------- 能力门禁

/// 可独立开关的能力族。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentToolFamily {
    Knowledge,
    Rooms,
    Artifacts,
}

impl AgentToolFamily {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Knowledge => "knowledge",
            Self::Rooms => "rooms",
            Self::Artifacts => "artifacts",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "knowledge" | "kb" => Some(Self::Knowledge),
            "rooms" | "room" => Some(Self::Rooms),
            "artifacts" | "artifact" => Some(Self::Artifacts),
            _ => None,
        }
    }
}

/// 部署级关停开关：`ROOSTBOT_AGENT_TOOLS_DISABLED`（逗号分隔的能力族）。
///
/// 默认全开。关掉一族 = 该族工具**不注册**：模型看不到，也就不会调用一个必然
/// 失败的工具（例如运维把知识库目录挂到只读卷上）。
pub const DISABLED_ENV: &str = "ROOSTBOT_AGENT_TOOLS_DISABLED";

/// 关停了哪些能力族。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentToolGates {
    disabled: BTreeSet<AgentToolFamily>,
}

impl AgentToolGates {
    /// 全部开启。
    #[must_use]
    pub fn all() -> Self {
        Self::default()
    }

    /// 从环境变量读；未知取值忽略（打日志，不影响其它族）。
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_config(std::env::var(DISABLED_ENV).ok().as_deref())
    }

    /// [`Self::from_env`] 的纯函数核心（测试不依赖进程环境变量）。
    #[must_use]
    pub fn from_config(configured: Option<&str>) -> Self {
        let mut disabled = BTreeSet::new();
        if let Some(raw) = configured {
            for token in raw.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                if let Some(family) = AgentToolFamily::parse(token) {
                    disabled.insert(family);
                } else {
                    tracing::warn!(
                        token,
                        env = DISABLED_ENV,
                        "未知的能力族，忽略（可用：knowledge / rooms / artifacts）"
                    );
                }
            }
        }
        Self { disabled }
    }

    /// 显式关掉一族（链式，便于测试与适配层组合）。
    #[must_use]
    pub fn disable(mut self, family: AgentToolFamily) -> Self {
        self.disabled.insert(family);
        self
    }

    #[must_use]
    pub fn allows(&self, family: AgentToolFamily) -> bool {
        !self.disabled.contains(&family)
    }
}

// ------------------------------------------------------------------ deps

/// 一回合一次的工具装配输入。
///
/// `user_id` 是归属判定的主体（由适配层从线程所有者解析，不由模型提供）。
#[derive(Debug, Clone)]
pub struct AgentToolDeps {
    pub user_id: String,
    /// 回合级计划（`update_plan` 共享同一份，跨调用整表替换）。
    pub plan: PlanState,
    pub gates: AgentToolGates,
    pub thread_status: Option<Arc<dyn ThreadStatusService>>,
    pub knowledge: Option<Arc<dyn KnowledgeService>>,
    pub rooms: Option<Arc<dyn RoomService>>,
    pub artifacts: Option<Arc<dyn ArtifactService>>,
    /// 交付工具（`show_widget` / `get_preview_url`）的后端。
    ///
    /// 与 `artifacts` 分开是因为两者的后端不同：`publish_artifact` 要工作区
    /// 文件面，`get_preview_url` 要端口预览能力。合成一个 `Option` 会让"有工作区
    /// 但没有预览"的部署多出一个必然失败的工具。
    pub widget: crate::widget::WidgetToolDeps,
}

impl AgentToolDeps {
    #[must_use]
    pub fn new(user_id: impl Into<String>) -> Self {
        Self {
            user_id: user_id.into(),
            plan: PlanState::new(),
            gates: AgentToolGates::all(),
            thread_status: None,
            knowledge: None,
            rooms: None,
            artifacts: None,
            widget: crate::widget::WidgetToolDeps::default(),
        }
    }

    #[must_use]
    pub fn with_gates(mut self, gates: AgentToolGates) -> Self {
        self.gates = gates;
        self
    }

    #[must_use]
    pub fn with_thread_status(mut self, service: Arc<dyn ThreadStatusService>) -> Self {
        self.thread_status = Some(service);
        self
    }

    #[must_use]
    pub fn with_knowledge(mut self, service: Arc<dyn KnowledgeService>) -> Self {
        self.knowledge = Some(service);
        self
    }

    #[must_use]
    pub fn with_rooms(mut self, service: Arc<dyn RoomService>) -> Self {
        self.rooms = Some(service);
        self
    }

    #[must_use]
    pub fn with_artifacts(mut self, service: Arc<dyn ArtifactService>) -> Self {
        self.artifacts = Some(service);
        self
    }

    /// 交付工具的后端（工作区文件面 + 端口预览能力）。两个都是可选的。
    #[must_use]
    pub fn with_widget(mut self, widget: crate::widget::WidgetToolDeps) -> Self {
        self.widget = widget;
        self
    }

    /// 计划状态的句柄（测试与后续读取用）。
    #[must_use]
    pub fn plan_state(&self) -> PlanState {
        self.plan.clone()
    }
}

/// 把核心工具注册进一个 registry。
///
/// 装配顺序无关紧要（registry 按名字索引）；**能力缺失的一族整体跳过**。
#[must_use]
pub fn with_agent_tools(registry: ToolRegistry, deps: AgentToolDeps) -> ToolRegistry {
    // 计划工具没有后端依赖：永远注册。
    registry.register(Arc::new(UpdatePlan::new(deps.plan.clone())));

    if let Some(service) = deps.thread_status.clone() {
        let user = deps.user_id.clone();
        registry.register(Arc::new(ThreadStatus {
            service: Arc::clone(&service),
            user_id: user.clone(),
        }));
        registry.register(Arc::new(ScheduleWakeup {
            service,
            user_id: user,
        }));
    }

    if deps.gates.allows(AgentToolFamily::Knowledge)
        && let Some(service) = deps.knowledge.clone()
    {
        let user = deps.user_id.clone();
        registry.register(Arc::new(ListKnowledgeNotes {
            service: service.clone(),
            user_id: user.clone(),
        }));
        registry.register(Arc::new(ReadKnowledgeNote {
            service: service.clone(),
            user_id: user.clone(),
        }));
        registry.register(Arc::new(WriteKnowledgeNote {
            service: service.clone(),
            user_id: user.clone(),
        }));
        registry.register(Arc::new(SearchKnowledgeBase {
            service: service.clone(),
            user_id: user.clone(),
        }));
        registry.register(Arc::new(LinkKnowledgeNotes {
            service: service.clone(),
            user_id: user.clone(),
        }));
        registry.register(Arc::new(FindRelatedNotes {
            service,
            user_id: user,
        }));
    }

    if deps.gates.allows(AgentToolFamily::Rooms)
        && let Some(service) = deps.rooms.clone()
    {
        let user = deps.user_id.clone();
        registry.register(Arc::new(ListRooms {
            service: service.clone(),
            user_id: user.clone(),
        }));
        registry.register(Arc::new(ReadRoom {
            service: service.clone(),
            user_id: user.clone(),
        }));
        registry.register(Arc::new(PostToRoom {
            service,
            user_id: user,
        }));
    }

    if deps.gates.allows(AgentToolFamily::Artifacts) {
        if let Some(service) = deps.artifacts {
            registry.register(Arc::new(PublishArtifact {
                service,
                user_id: deps.user_id.clone(),
            }));
        }
        // 交付制品（内联 widget / 预览地址）同属制品族：关掉 `artifacts` 时
        // 它们一起消失，模型不会看到半个交付能力。
        return crate::widget::with_widget_tools(registry, deps.widget);
    }

    registry
}

// ------------------------------------------------------------------ 工具集

fn parse_args<T: for<'de> Deserialize<'de>>(args: Value) -> Result<T, ToolError> {
    serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))
}

/// service 返回值 → 给模型看的文本（JSON，字段名就是后端契约的字段名）。
fn json_output(value: &Value) -> ToolOutput {
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    ToolOutput::text(text)
}

// ------------------------------------------------------------ thread_status

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ThreadStatusArgs {
    // 预留：v1 没有可筛的维度。空对象保持 schema 稳定（"没有参数"也是一份契约）。
}

#[derive(Debug)]
pub struct ThreadStatus {
    service: Arc<dyn ThreadStatusService>,
    user_id: String,
}

#[async_trait]
impl Tool for ThreadStatus {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ThreadStatusArgs>(
            "thread_status",
            "查看当前线程的状态：回合是否在跑、待处理消息数、当前模型、上下文 token 估算、\
             运行中的 run_id、待触发的定时唤醒。回答「现在在干什么 / 之前排的唤醒还在不在」\
             之前先看一眼，不要凭记忆猜。",
        )
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        parse_args::<ThreadStatusArgs>(args)?;
        let value = self
            .service
            .thread_status(&self.user_id, ctx.thread_id)
            .await
            .map_err(AgentToolError::into_tool_error)?;
        Ok(json_output(&value))
    }
}

// --------------------------------------------------------- schedule_wakeup

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ScheduleWakeupArgs {
    /// 触发时刻。RFC 3339（带时区偏移，如 `2026-12-01T09:00:00+08:00`）；
    /// 本地时间（不带偏移）必须同时给 `time_zone`。
    pub when: String,
    /// 到点后发给自己的消息（会成为新回合的用户消息）。写清"醒来看什么 / 做什么"。
    pub message: String,
    /// 可选的 IANA 时区名（`Asia/Shanghai`）。`when` 已带偏移时忽略。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
}

/// 唤醒消息的长度上限（与房间消息一致：别让一条唤醒撑爆下回合的上下文）。
const MAX_WAKEUP_MESSAGE_CHARS: usize = 4_000;

/// 把 `when` 解析成一个时刻。
///
/// 只接受两种写法（**不发明** "in 30m" 之类的简写）：
/// 1. RFC 3339，例如 `2026-12-01T09:00:00+08:00`；
/// 2. 本地时间 + `time_zone`（IANA），例如 `2026-12-01 09:00` + `Asia/Shanghai`。
pub fn parse_fire_at(when: &str, time_zone: Option<&str>) -> Result<DateTime<Utc>, String> {
    let raw = when.trim();
    if raw.is_empty() {
        return Err("when 不能为空".to_owned());
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(raw) {
        return Ok(parsed.with_timezone(&Utc));
    }
    let Some(zone_name) = time_zone.map(str::trim).filter(|zone| !zone.is_empty()) else {
        return Err(format!(
            "when 必须是 RFC 3339（带时区偏移，如 2026-12-01T09:00:00+08:00）；\
             本地时间请同时提供 time_zone。收到的是 {raw:?}"
        ));
    };
    let zone: chrono_tz::Tz = zone_name
        .parse()
        .map_err(|_| format!("未知时区 {zone_name:?}（需要 IANA 名称，如 Asia/Shanghai）"))?;
    let naive = parse_local(raw).ok_or_else(|| {
        format!(
            "when 不是可解析的本地时间（如 2026-12-01 09:00 或 2026-12-01T09:00:00）。\
             收到的是 {raw:?}"
        )
    })?;
    match zone.from_local_datetime(&naive) {
        LocalResult::Single(at) => Ok(at.with_timezone(&Utc)),
        // 夏令时回拨的重复时刻：取较早的那个（可预测，且一定已经存在）。
        LocalResult::Ambiguous(earlier, _) => Ok(earlier.with_timezone(&Utc)),
        LocalResult::None => Err(format!(
            "{raw} 在 {zone_name} 不存在（夏令时跳变），请换一个时刻"
        )),
    }
}

fn parse_local(raw: &str) -> Option<NaiveDateTime> {
    const FORMATS: &[&str] = &[
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ];
    for format in FORMATS {
        if let Ok(value) = NaiveDateTime::parse_from_str(raw, format) {
            return Some(value);
        }
    }
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
}

#[derive(Debug)]
pub struct ScheduleWakeup {
    service: Arc<dyn ThreadStatusService>,
    user_id: String,
}

#[async_trait]
impl Tool for ScheduleWakeup {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ScheduleWakeupArgs>(
            "schedule_wakeup",
            "给自己排一条定时唤醒：到点由服务端起一个新回合，把 `message` 作为用户消息交给你。\
             适合「明天开盘前提醒我看自选」「30 分钟后回来检查任务」。`when` 只收 RFC 3339 \
             （或本地时间 + time_zone），不要写 “in 30m”。",
        )
    }

    /// 写库操作：串行（同一回合内多次排程按模型给出的顺序落库）。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: ScheduleWakeupArgs = parse_args(args)?;
        let message = parsed.message.trim();
        if message.is_empty() {
            return Err(ToolError::InvalidArgs("message 不能为空".to_owned()));
        }
        if message.chars().count() > MAX_WAKEUP_MESSAGE_CHARS {
            return Err(ToolError::InvalidArgs(format!(
                "message 超过 {MAX_WAKEUP_MESSAGE_CHARS} 字符上限"
            )));
        }
        let fire_at = parse_fire_at(&parsed.when, parsed.time_zone.as_deref())
            .map_err(ToolError::InvalidArgs)?;
        // 过去的时刻会被 worker 立刻认领：不是"排程"，是"马上再起一回合"。
        // 明确拒绝，避免模型以为排好了。
        if fire_at <= Utc::now() {
            return Err(ToolError::InvalidArgs(
                "when 必须晚于当前时间（过去的时刻会立即触发）".to_owned(),
            ));
        }
        let value = self
            .service
            .schedule_wakeup(&self.user_id, ctx.thread_id, fire_at, message)
            .await
            .map_err(AgentToolError::into_tool_error)?;
        Ok(json_output(&value))
    }
}

// ------------------------------------------------------------ publish_artifact

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct PublishArtifactArgs {
    /// 工作区内、相对工作区根目录的路径（如 `artifacts/report.html`）。
    /// 绝对路径或含 `..` 的目标属于跨工作区发布，需要人工审批。
    pub path: String,
    /// 制品展示名；省略时用路径最后一段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 卡片标题。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 版本标签。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// 目标工作区；省略 = 当前线程的工作区。跨工作区需要审批。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
}

/// 路径是否**跨出工作区**（绝对路径 / 含 `..` / 含 NUL）。
///
/// 只做词法判定，不访问文件系统：真正的边界由工作区文件系统与审批中间件
/// （`publish_artifact` 的守卫）兜底。这里的作用是"不要静默跨出去"。
fn escapes_workspace(path: &str) -> bool {
    if path.contains('\0') {
        return true;
    }
    let path = Path::new(path);
    path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::RootDir))
}

#[derive(Debug)]
pub struct PublishArtifact {
    service: Arc<dyn ArtifactService>,
    user_id: String,
}

#[async_trait]
impl Tool for PublishArtifact {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<PublishArtifactArgs>(
            "publish_artifact",
            "把工作区里的文件发布成制品（版本快照 + 分享码 + 前端卡片）。\
             先写文件再发布；`path` 是工作区内相对路径。\
             目标是工作区内 → 直接发布；跨出当前工作区 → 只发起审批，不会自行执行。",
        )
    }

    /// 发布要写版本与分享码：串行。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: PublishArtifactArgs = parse_args(args)?;
        let path = parsed.path.trim();
        if path.is_empty() {
            return Err(ToolError::InvalidArgs("path 不能为空".to_owned()));
        }
        // 跨工作区：工具只负责"发起审批"，不发布。审批中间件（守卫名单）通常
        // 会在工具执行前就拦下；这条分支是没有中间件时的安全形状。
        // 跨出工作区：第一次调用只发起审批（NeedsApproval）；批准后的续跑
        // `ToolCtx::preapproved = true`，这时才真的发布。否则用户点了批准，
        // 重放时又被工具自身拒一次，永远发不出去。
        if escapes_workspace(path) && !ctx.preapproved {
            return Err(ToolError::NeedsApproval(format!(
                "发布目标 {path:?} 跨出当前工作区，需要人工审批；批准后将按此路径发布"
            )));
        }
        let value = self
            .service
            .publish(
                &self.user_id,
                ctx.thread_id,
                path,
                parsed.name.as_deref(),
                parsed.title.as_deref(),
                parsed.label.as_deref(),
                parsed.workspace_id.as_deref(),
            )
            .await
            .map_err(AgentToolError::into_tool_error)?;
        Ok(json_output(&value))
    }
}

// ------------------------------------------------------------- 知识库

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ListKnowledgeNotesArgs {
    /// 相对知识库根目录的路径；省略 = 根目录。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// 列目录深度（1–5，默认 2）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
}

#[derive(Debug)]
pub struct ListKnowledgeNotes {
    service: Arc<dyn KnowledgeService>,
    user_id: String,
}

#[async_trait]
impl Tool for ListKnowledgeNotes {
    fn spec(&self) -> ToolSpec {
        spec_of::<ListKnowledgeNotesArgs>(
            "list_knowledge_notes",
            "列出知识库里的笔记（我的长期笔记，通常是 Markdown）。先用它看有什么，\
             再用 read_knowledge_note 读正文；不要凭记忆编造笔记内容。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: ListKnowledgeNotesArgs = parse_args(args)?;
        let depth = parsed.depth.unwrap_or(2).clamp(1, 5);
        let value = self
            .service
            .list_notes(&self.user_id, parsed.path.as_deref(), depth)
            .await
            .map_err(AgentToolError::into_tool_error)?;
        Ok(json_output(&value))
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ReadKnowledgeNoteArgs {
    /// 相对知识库根目录的路径（`list_knowledge_notes` 返回的 `path`）。
    pub path: String,
}

#[derive(Debug)]
pub struct ReadKnowledgeNote {
    service: Arc<dyn KnowledgeService>,
    user_id: String,
}

#[async_trait]
impl Tool for ReadKnowledgeNote {
    fn spec(&self) -> ToolSpec {
        spec_of::<ReadKnowledgeNoteArgs>(
            "read_knowledge_note",
            "读一篇知识库笔记的正文。路径用 list_knowledge_notes / search_knowledge_base \
             返回的 `path`。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: ReadKnowledgeNoteArgs = parse_args(args)?;
        let path = parsed.path.trim();
        if path.is_empty() {
            return Err(ToolError::InvalidArgs("path 不能为空".to_owned()));
        }
        let value = self
            .service
            .read_note(&self.user_id, path)
            .await
            .map_err(AgentToolError::into_tool_error)?;
        Ok(json_output(&value))
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct WriteKnowledgeNoteArgs {
    /// 相对知识库根目录的路径（`.md` 结尾更合适）。已存在则覆盖。
    pub path: String,
    /// 结构化 frontmatter（`type` / `symbols` / `sectors` / `tags` …）。
    /// 给了它就校验并渲染，正文用 `body`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frontmatter: Option<Value>,
    /// frontmatter 之后的正文（不含 `---` 围栏）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// 整篇 markdown（兼容旧调用：自己带 frontmatter 时用它，不再校验）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

/// 单篇笔记的字节上限（与工作区文件写入的 1 MiB 上限一致）。
const MAX_NOTE_BYTES: usize = 1024 * 1024;

#[derive(Debug)]
pub struct WriteKnowledgeNote {
    service: Arc<dyn KnowledgeService>,
    user_id: String,
}

#[async_trait]
impl Tool for WriteKnowledgeNote {
    fn spec(&self) -> ToolSpec {
        spec_of::<WriteKnowledgeNoteArgs>(
            "write_knowledge_note",
            "写一篇知识库笔记（整文件覆盖）。推荐传 frontmatter + body：type 必须是 \
             entity / sector / concept / regime / causal_chain / daily / note 之一；\
             entity 必须有 symbols，sector 必须有 sectors。已有整篇 markdown 时用 content。\
             用于把值得长期记住的结论沉淀下来；一次写完整篇，不要用它记流水账。",
        )
    }

    /// 写文件：串行（同一篇笔记的两次写入必须按模型给出的顺序落盘）。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: WriteKnowledgeNoteArgs = parse_args(args)?;
        let path = parsed.path.trim();
        if path.is_empty() {
            return Err(ToolError::InvalidArgs("path 不能为空".to_owned()));
        }
        let content = match (parsed.frontmatter, parsed.body, parsed.content) {
            (Some(frontmatter), body, None) => {
                let Some(map) = frontmatter.as_object() else {
                    return Err(ToolError::InvalidArgs(
                        "frontmatter 必须是 JSON 对象".to_owned(),
                    ));
                };
                crate::knowledge_note::compose_note(path, map, body.as_deref().unwrap_or_default())
                    .map_err(ToolError::InvalidArgs)?
            }
            (Some(_), _, Some(_)) => {
                return Err(ToolError::InvalidArgs(
                    "frontmatter 与 content 不能同时给；正文用 body".to_owned(),
                ));
            }
            (None, Some(body), None) => body,
            (None, None, Some(content)) => content,
            (None, Some(_), Some(_)) => {
                return Err(ToolError::InvalidArgs(
                    "body 与 content 只能给一个".to_owned(),
                ));
            }
            (None, None, None) => {
                return Err(ToolError::InvalidArgs(
                    "需要 frontmatter + body，或直接给 content".to_owned(),
                ));
            }
        };
        if content.len() > MAX_NOTE_BYTES {
            return Err(ToolError::InvalidArgs(format!(
                "笔记超过 {} KiB 上限",
                MAX_NOTE_BYTES / 1024
            )));
        }
        let value = self
            .service
            .write_note(&self.user_id, path, &content)
            .await
            .map_err(AgentToolError::into_tool_error)?;
        Ok(json_output(&value))
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct SearchKnowledgeBaseArgs {
    /// 关键词（大小写不敏感的子串）。
    pub query: String,
    /// 最多返回多少条（1–100，默认 20）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug)]
pub struct SearchKnowledgeBase {
    service: Arc<dyn KnowledgeService>,
    user_id: String,
}

#[async_trait]
impl Tool for SearchKnowledgeBase {
    fn spec(&self) -> ToolSpec {
        spec_of::<SearchKnowledgeBaseArgs>(
            "search_knowledge_base",
            "在知识库里按关键词搜索，返回命中的笔记路径与上下文片段。\
             比把整个知识库读一遍便宜，先搜再读。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: SearchKnowledgeBaseArgs = parse_args(args)?;
        let query = parsed.query.trim();
        if query.is_empty() {
            return Err(ToolError::InvalidArgs("query 不能为空".to_owned()));
        }
        let limit = parsed.limit.unwrap_or(20).clamp(1, 100);
        let value = self
            .service
            .search(&self.user_id, query, limit)
            .await
            .map_err(AgentToolError::into_tool_error)?;
        Ok(json_output(&value))
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct LinkKnowledgeNotesArgs {
    /// 源笔记路径（相对知识库根）。双链会追加到它的正文末尾。
    pub from: String,
    /// 目标笔记路径（相对知识库根；`.md` 可带可不带）。
    pub to: String,
}

#[derive(Debug)]
pub struct LinkKnowledgeNotes {
    service: Arc<dyn KnowledgeService>,
    user_id: String,
}

#[async_trait]
impl Tool for LinkKnowledgeNotes {
    fn spec(&self) -> ToolSpec {
        spec_of::<LinkKnowledgeNotesArgs>(
            "link_knowledge_notes",
            "在两篇知识库笔记之间建立 Obsidian 双链：在 from 正文末尾插入 \
             [[to]]。已有同目标链接时不重复写。",
        )
    }

    /// 读改写同一篇文件：必须串行。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: LinkKnowledgeNotesArgs = parse_args(args)?;
        let from = parsed.from.trim();
        let to = parsed.to.trim();
        if from.is_empty() || to.is_empty() {
            return Err(ToolError::InvalidArgs("from 与 to 都不能为空".to_owned()));
        }
        let value = self
            .service
            .link_notes(&self.user_id, from, to)
            .await
            .map_err(AgentToolError::into_tool_error)?;
        Ok(json_output(&value))
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct FindRelatedNotesArgs {
    /// 股票代码（frontmatter `symbols` 精确匹配，如 600519.SH）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// 板块名（frontmatter `sectors` 精确匹配，如 白酒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sector: Option<String>,
    /// 关键词（正文子串搜索）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    /// 最多返回多少条（1–100，默认 20）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug)]
pub struct FindRelatedNotes {
    service: Arc<dyn KnowledgeService>,
    user_id: String,
}

#[async_trait]
impl Tool for FindRelatedNotes {
    fn spec(&self) -> ToolSpec {
        spec_of::<FindRelatedNotesArgs>(
            "find_related_notes",
            "找与某个个股 / 板块 / 关键词相关的知识库笔记。symbol / sector / query \
             三选一；symbol 与 sector 按 frontmatter 精确匹配，query 按正文子串搜索。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: FindRelatedNotesArgs = parse_args(args)?;
        let symbol = parsed
            .symbol
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let sector = parsed
            .sector
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let query = parsed
            .query
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if usize::from(symbol.is_some())
            + usize::from(sector.is_some())
            + usize::from(query.is_some())
            != 1
        {
            return Err(ToolError::InvalidArgs(
                "symbol / sector / query 三选一".to_owned(),
            ));
        }
        let limit = parsed.limit.unwrap_or(20).clamp(1, 100);
        let value = if let Some(query) = query {
            self.service.search(&self.user_id, query, limit).await
        } else {
            self.service
                .related(&self.user_id, symbol, sector, limit)
                .await
        }
        .map_err(AgentToolError::into_tool_error)?;
        Ok(json_output(&value))
    }
}

// ------------------------------------------------------------- 房间

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ListRoomsArgs {
    // 预留：v1 不支持过滤。
}

#[derive(Debug)]
pub struct ListRooms {
    service: Arc<dyn RoomService>,
    user_id: String,
}

#[async_trait]
impl Tool for ListRooms {
    fn spec(&self) -> ToolSpec {
        spec_of::<ListRoomsArgs>(
            "list_rooms",
            "列出我参与的房间（群聊）：名字、room_id、成员。用它确认房间是否存在、\
             拿到 room_id 再读日志。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        parse_args::<ListRoomsArgs>(args)?;
        let value = self
            .service
            .list_rooms(&self.user_id)
            .await
            .map_err(AgentToolError::into_tool_error)?;
        Ok(json_output(&value))
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ReadRoomArgs {
    /// 房间 id；省略 = 当前线程所属的房间。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_id: Option<String>,
    /// 最多读多少条最近消息（1–200，默认 30）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug)]
pub struct ReadRoom {
    service: Arc<dyn RoomService>,
    user_id: String,
}

#[async_trait]
impl Tool for ReadRoom {
    fn spec(&self) -> ToolSpec {
        spec_of::<ReadRoomArgs>(
            "read_room",
            "读房间的最近消息（按时间从旧到新）。省略 room_id 时读当前线程所属的房间；\
             我在别处忙的时候，用它补上错过的讨论。",
        )
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: ReadRoomArgs = parse_args(args)?;
        let limit = parsed.limit.unwrap_or(30).clamp(1, 200);
        let value = self
            .service
            .read_room(
                &self.user_id,
                ctx.thread_id,
                parsed.room_id.as_deref(),
                limit,
            )
            .await
            .map_err(AgentToolError::into_tool_error)?;
        Ok(json_output(&value))
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct PostToRoomArgs {
    /// 消息正文。
    pub content: String,
    /// 房间 id；省略 = 当前线程所属的房间（只支持在当前房间发帖：
    /// 消息来源绑定当前回合的 run，跨房间没有可审计的来源）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_id: Option<String>,
}

/// 房间消息的长度上限（与 HTTP 路由一致）。
const MAX_ROOM_MESSAGE_CHARS: usize = 20_000;

#[derive(Debug)]
pub struct PostToRoom {
    service: Arc<dyn RoomService>,
    user_id: String,
}

#[async_trait]
impl Tool for PostToRoom {
    fn spec(&self) -> ToolSpec {
        spec_of::<PostToRoomArgs>(
            "post_to_room",
            "往当前房间的共享日志里发一条消息（记为当前回合的产物，来源可审计）。\
             只能在本房间线程里调用；父线程刚 create_room 后不能直接调用，             需要进入房间线程再发。回答这一轮不需要调用它，直接回复即可。",
        )
    }

    /// 写消息：串行。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let parsed: PostToRoomArgs = parse_args(args)?;
        let content = parsed.content.trim();
        if content.is_empty() {
            return Err(ToolError::InvalidArgs("content 不能为空".to_owned()));
        }
        if content.chars().count() > MAX_ROOM_MESSAGE_CHARS {
            return Err(ToolError::InvalidArgs(format!(
                "content 超过 {MAX_ROOM_MESSAGE_CHARS} 字符上限"
            )));
        }
        let value = self
            .service
            .post_to_room(
                &self.user_id,
                ctx.thread_id,
                ctx.run_id,
                ctx.turn_id,
                parsed.room_id.as_deref(),
                content,
            )
            .await
            .map_err(AgentToolError::into_tool_error)?;
        Ok(json_output(&value))
    }
}

/// 构造工具签名（与 [`ToolSpec::from_schema`] 同源：都用 `schemars` 从参数类型
/// 生成 schema）。单列出来是因为下面的调用点把名字 / 描述写成了常量。
fn spec_of<T: JsonSchema>(name: &str, description: &str) -> ToolSpec {
    ToolSpec {
        name: name.to_owned(),
        description: description.to_owned(),
        parameters: serde_json::to_value(schemars::schema_for!(T)).unwrap_or(Value::Null),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    fn ctx() -> ToolCtx {
        ToolCtx {
            thread_id: ThreadId::now(),
            run_id: RunId::now(),
            call_id: "c1".to_owned(),
            turn_id: Some(TurnId::now()),
            preapproved: false,
        }
    }

    /// 记录调用并返回固定结果的假后端。
    #[derive(Debug, Default)]
    struct FakeBackend {
        calls: Mutex<Vec<String>>,
        fail_with: Mutex<Option<AgentToolError>>,
        result: Mutex<Option<Value>>,
    }

    impl FakeBackend {
        fn with_result(value: Value) -> Arc<Self> {
            let fake = Self::default();
            *fake.result.lock().expect("锁未被毒化") = Some(value);
            Arc::new(fake)
        }

        fn failing(error: AgentToolError) -> Arc<Self> {
            let fake = Self::default();
            *fake.fail_with.lock().expect("锁未被毒化") = Some(error);
            Arc::new(fake)
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().expect("锁未被毒化").clone()
        }

        /// 每次调用都返回同一类错误（不消耗）：归属失败在连续调用里也应稳定复现。
        fn take_error(&self) -> Result<(), AgentToolError> {
            let guard = self.fail_with.lock().expect("锁未被毒化");
            let Some(error) = guard.as_ref() else {
                return Ok(());
            };
            let cloned = match error {
                AgentToolError::NotOwned(message) => AgentToolError::NotOwned(message.clone()),
                AgentToolError::NotFound(message) => AgentToolError::NotFound(message.clone()),
                AgentToolError::InvalidArgs(message) => {
                    AgentToolError::InvalidArgs(message.clone())
                }
                AgentToolError::Forbidden(message) => AgentToolError::Forbidden(message.clone()),
                AgentToolError::ApprovalRequired(message) => {
                    AgentToolError::ApprovalRequired(message.clone())
                }
                AgentToolError::Unavailable(message) => {
                    AgentToolError::Unavailable(message.clone())
                }
                AgentToolError::Failed(message) => AgentToolError::Failed(message.clone()),
            };
            Err(cloned)
        }

        fn result(&self) -> Value {
            self.result
                .lock()
                .expect("锁未被毒化")
                .clone()
                .unwrap_or_else(|| serde_json::json!({"ok": true}))
        }
    }

    #[async_trait]
    impl ThreadStatusService for FakeBackend {
        async fn thread_status(
            &self,
            user_id: &str,
            thread_id: ThreadId,
        ) -> Result<Value, AgentToolError> {
            self.calls
                .lock()
                .expect("锁未被毒化")
                .push(format!("thread_status:{user_id}:{thread_id}"));
            self.take_error()?;
            Ok(self.result())
        }

        async fn schedule_wakeup(
            &self,
            user_id: &str,
            thread_id: ThreadId,
            fire_at: DateTime<Utc>,
            message: &str,
        ) -> Result<Value, AgentToolError> {
            self.calls.lock().expect("锁未被毒化").push(format!(
                "schedule_wakeup:{user_id}:{thread_id}:{fire_at}:{message}"
            ));
            self.take_error()?;
            Ok(self.result())
        }
    }

    #[async_trait]
    impl KnowledgeService for FakeBackend {
        async fn list_notes(
            &self,
            user_id: &str,
            path: Option<&str>,
            depth: u32,
        ) -> Result<Value, AgentToolError> {
            self.calls.lock().expect("锁未被毒化").push(format!(
                "list_notes:{user_id}:{}:{depth}",
                path.unwrap_or("")
            ));
            self.take_error()?;
            Ok(self.result())
        }

        async fn read_note(&self, user_id: &str, path: &str) -> Result<Value, AgentToolError> {
            self.calls
                .lock()
                .expect("锁未被毒化")
                .push(format!("read_note:{user_id}:{path}"));
            self.take_error()?;
            Ok(self.result())
        }

        async fn write_note(
            &self,
            user_id: &str,
            path: &str,
            content: &str,
        ) -> Result<Value, AgentToolError> {
            self.calls
                .lock()
                .expect("锁未被毒化")
                .push(format!("write_note:{user_id}:{path}:{content}"));
            self.take_error()?;
            Ok(self.result())
        }

        async fn link_notes(
            &self,
            user_id: &str,
            from: &str,
            to: &str,
        ) -> Result<Value, AgentToolError> {
            self.calls
                .lock()
                .expect("锁未被毒化")
                .push(format!("link_notes:{user_id}:{from}:{to}"));
            self.take_error()?;
            Ok(self.result())
        }

        async fn related(
            &self,
            user_id: &str,
            symbol: Option<&str>,
            sector: Option<&str>,
            limit: usize,
        ) -> Result<Value, AgentToolError> {
            self.calls.lock().expect("锁未被毒化").push(format!(
                "related:{user_id}:{}:{}:{limit}",
                symbol.unwrap_or(""),
                sector.unwrap_or("")
            ));
            self.take_error()?;
            Ok(self.result())
        }

        async fn search(
            &self,
            user_id: &str,
            query: &str,
            limit: usize,
        ) -> Result<Value, AgentToolError> {
            self.calls
                .lock()
                .expect("锁未被毒化")
                .push(format!("search:{user_id}:{query}:{limit}"));
            self.take_error()?;
            Ok(self.result())
        }
    }

    #[async_trait]
    impl RoomService for FakeBackend {
        async fn list_rooms(&self, user_id: &str) -> Result<Value, AgentToolError> {
            self.calls
                .lock()
                .expect("锁未被毒化")
                .push(format!("list_rooms:{user_id}"));
            self.take_error()?;
            Ok(self.result())
        }

        async fn read_room(
            &self,
            user_id: &str,
            thread_id: ThreadId,
            room_id: Option<&str>,
            limit: usize,
        ) -> Result<Value, AgentToolError> {
            self.calls.lock().expect("锁未被毒化").push(format!(
                "read_room:{user_id}:{thread_id}:{}:{limit}",
                room_id.unwrap_or("")
            ));
            self.take_error()?;
            Ok(self.result())
        }

        async fn post_to_room(
            &self,
            user_id: &str,
            thread_id: ThreadId,
            run_id: RunId,
            turn_id: Option<TurnId>,
            room_id: Option<&str>,
            content: &str,
        ) -> Result<Value, AgentToolError> {
            self.calls.lock().expect("锁未被毒化").push(format!(
                "post_to_room:{user_id}:{thread_id}:{run_id}:{}:{}:{content}",
                turn_id.map_or_else(|| "-".to_owned(), |turn| turn.to_string()),
                room_id.unwrap_or("")
            ));
            self.take_error()?;
            Ok(self.result())
        }
    }

    #[async_trait]
    impl ArtifactService for FakeBackend {
        #[allow(clippy::too_many_arguments)]
        async fn publish(
            &self,
            user_id: &str,
            thread_id: ThreadId,
            path: &str,
            name: Option<&str>,
            title: Option<&str>,
            label: Option<&str>,
            workspace_id: Option<&str>,
        ) -> Result<Value, AgentToolError> {
            self.calls.lock().expect("锁未被毒化").push(format!(
                "publish:{user_id}:{thread_id}:{path}:{}:{}:{}:{}",
                name.unwrap_or(""),
                title.unwrap_or(""),
                label.unwrap_or(""),
                workspace_id.unwrap_or("")
            ));
            self.take_error()?;
            Ok(self.result())
        }
    }

    fn deps_with_backend(backend: Arc<FakeBackend>) -> AgentToolDeps {
        AgentToolDeps::new("user-1")
            .with_thread_status(backend.clone())
            .with_knowledge(backend.clone())
            .with_rooms(backend.clone())
            .with_artifacts(backend)
    }

    fn name_of(spec: &ToolSpec) -> String {
        spec.name.clone()
    }

    // ------------------------------------------------------------ specs

    #[test]
    fn thread_status_spec_is_stable() {
        let tool = ThreadStatus {
            service: FakeBackend::with_result(serde_json::json!({})),
            user_id: "user-1".to_owned(),
        };
        let spec = tool.spec();
        assert_eq!(name_of(&spec), "thread_status");
        assert!(!spec.description.is_empty());
        assert_eq!(spec.parameters["type"], "object");
    }

    #[test]
    fn schedule_wakeup_spec_has_when_and_message() {
        let tool = ScheduleWakeup {
            service: FakeBackend::with_result(serde_json::json!({})),
            user_id: "user-1".to_owned(),
        };
        let spec = tool.spec();
        assert_eq!(name_of(&spec), "schedule_wakeup");
        let properties = &spec.parameters["properties"];
        assert!(properties["when"].is_object());
        assert!(properties["message"].is_object());
        assert!(properties["time_zone"].is_object());
    }

    #[test]
    fn publish_artifact_spec_is_stable() {
        let tool = PublishArtifact {
            service: FakeBackend::with_result(serde_json::json!({})),
            user_id: "user-1".to_owned(),
        };
        let spec = tool.spec();
        assert_eq!(name_of(&spec), "publish_artifact");
        assert!(spec.parameters["properties"]["path"].is_object());
        assert!(spec.parameters["properties"]["title"].is_object());
    }

    #[test]
    fn knowledge_specs_are_stable() {
        let service = FakeBackend::with_result(serde_json::json!({}));
        let list = ListKnowledgeNotes {
            service: service.clone(),
            user_id: "u".to_owned(),
        }
        .spec();
        let read = ReadKnowledgeNote {
            service: service.clone(),
            user_id: "u".to_owned(),
        }
        .spec();
        let write = WriteKnowledgeNote {
            service: service.clone(),
            user_id: "u".to_owned(),
        }
        .spec();
        let search = SearchKnowledgeBase {
            service: service.clone(),
            user_id: "u".to_owned(),
        }
        .spec();
        let link = LinkKnowledgeNotes {
            service: service.clone(),
            user_id: "u".to_owned(),
        }
        .spec();
        let related = FindRelatedNotes {
            service,
            user_id: "u".to_owned(),
        }
        .spec();
        assert_eq!(list.name, "list_knowledge_notes");
        assert_eq!(read.name, "read_knowledge_note");
        assert_eq!(write.name, "write_knowledge_note");
        assert_eq!(search.name, "search_knowledge_base");
        assert_eq!(link.name, "link_knowledge_notes");
        assert_eq!(related.name, "find_related_notes");
        assert!(read.parameters["properties"]["path"].is_object());
        assert!(write.parameters["properties"]["frontmatter"].is_object());
        assert!(write.parameters["properties"]["body"].is_object());
        assert!(write.parameters["properties"]["content"].is_object());
        assert!(search.parameters["properties"]["query"].is_object());
        assert!(link.parameters["properties"]["from"].is_object());
        assert!(link.parameters["properties"]["to"].is_object());
        for field in ["symbol", "sector", "query"] {
            assert!(
                related.parameters["properties"][field].is_object(),
                "{field} 应在 schema 里"
            );
        }
    }

    #[test]
    fn room_specs_are_stable() {
        let service = FakeBackend::with_result(serde_json::json!({}));
        let list = ListRooms {
            service: service.clone(),
            user_id: "u".to_owned(),
        }
        .spec();
        let read = ReadRoom {
            service: service.clone(),
            user_id: "u".to_owned(),
        }
        .spec();
        let post = PostToRoom {
            service,
            user_id: "u".to_owned(),
        }
        .spec();
        assert_eq!(list.name, "list_rooms");
        assert_eq!(read.name, "read_room");
        assert_eq!(post.name, "post_to_room");
        assert!(read.parameters["properties"]["room_id"].is_object());
        assert!(post.parameters["properties"]["content"].is_object());
    }

    #[test]
    fn plan_tool_is_registered() {
        let deps = AgentToolDeps::new("user-1");
        let plan = deps.plan_state();
        let registry = with_agent_tools(ToolRegistry::new(), deps);
        assert!(registry.get("update_plan").is_some());

        // 注册后可调用，状态落在 deps 的 PlanState 上。
        let tool = registry.get("update_plan").expect("已注册");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("测试运行时");
        runtime
            .block_on(tool.call(
                &ctx(),
                serde_json::json!({"plan": [{"step": "拉数据", "status": "in_progress"}]}),
            ))
            .expect("调用成功");
        assert_eq!(plan.steps().len(), 1);
    }

    // ------------------------------------------------------- capabilities

    #[test]
    fn disabled_family_is_not_registered() {
        let backend = FakeBackend::with_result(serde_json::json!({}));
        // 知识被关掉：另外两族仍在。
        let deps = deps_with_backend(backend)
            .with_gates(AgentToolGates::all().disable(AgentToolFamily::Knowledge));
        let registry = with_agent_tools(ToolRegistry::new(), deps);
        assert!(registry.get("read_knowledge_note").is_none());
        assert!(registry.get("write_knowledge_note").is_none());
        assert!(registry.get("list_knowledge_notes").is_none());
        assert!(registry.get("search_knowledge_base").is_none());
        assert!(registry.get("list_rooms").is_some());
        assert!(registry.get("publish_artifact").is_some());
        assert!(registry.get("thread_status").is_some());
    }

    #[test]
    fn missing_service_means_no_tools() {
        // 只有线程状态：知识 / 房间 / 制品都不注册（"没有的能力不注册"）。
        let deps = AgentToolDeps::new("user-1")
            .with_thread_status(FakeBackend::with_result(serde_json::json!({})));
        let registry = with_agent_tools(ToolRegistry::new(), deps);
        assert!(registry.get("thread_status").is_some());
        assert!(registry.get("schedule_wakeup").is_some());
        assert!(registry.get("publish_artifact").is_none());
        assert!(registry.get("list_rooms").is_none());
        assert!(registry.get("list_knowledge_notes").is_none());
        assert!(
            registry.get("update_plan").is_some(),
            "无后端依赖的工具恒在"
        );
    }

    #[test]
    fn gates_parse_config() {
        let gates = AgentToolGates::from_config(Some(" knowledge , artifact , nope "));
        assert!(!gates.allows(AgentToolFamily::Knowledge));
        assert!(!gates.allows(AgentToolFamily::Artifacts));
        assert!(gates.allows(AgentToolFamily::Rooms));
        assert!(AgentToolGates::from_config(None).allows(AgentToolFamily::Knowledge));
    }

    // ------------------------------------------------------- success paths

    #[tokio::test]
    async fn thread_status_returns_backend_json() {
        let backend = FakeBackend::with_result(serde_json::json!({
            "status": "idle",
            "pending_messages": 2,
        }));
        let deps = AgentToolDeps::new("user-1").with_thread_status(backend.clone());
        let registry = with_agent_tools(ToolRegistry::new(), deps);
        let output = registry
            .get("thread_status")
            .expect("已注册")
            .call(&ctx(), serde_json::json!({}))
            .await
            .expect("应成功");
        assert!(output.content.contains("\"pending_messages\": 2"));
        assert_eq!(backend.calls().len(), 1);
        assert!(backend.calls()[0].starts_with("thread_status:user-1:"));
    }

    #[tokio::test]
    async fn schedule_wakeup_writes_rfc3339() {
        let backend = FakeBackend::with_result(serde_json::json!({"id": "w-1"}));
        let deps = AgentToolDeps::new("user-1").with_thread_status(backend.clone());
        let registry = with_agent_tools(ToolRegistry::new(), deps);
        let output = registry
            .get("schedule_wakeup")
            .expect("已注册")
            .call(
                &ctx(),
                serde_json::json!({
                    "when": "2099-01-02T03:04:05+08:00",
                    "message": "开盘前看一眼自选"
                }),
            )
            .await
            .expect("应成功");
        assert!(output.content.contains("w-1"));
        let calls = backend.calls();
        // 落库前统一换成 UTC。
        assert!(
            calls[0].contains("2099-01-01 19:04:05"),
            "应按 UTC 落库: {calls:?}"
        );
    }

    #[tokio::test]
    async fn schedule_wakeup_accepts_local_time_with_zone() {
        let backend = FakeBackend::with_result(serde_json::json!({"id": "w-2"}));
        let deps = AgentToolDeps::new("user-1").with_thread_status(backend.clone());
        let registry = with_agent_tools(ToolRegistry::new(), deps);
        registry
            .get("schedule_wakeup")
            .expect("已注册")
            .call(
                &ctx(),
                serde_json::json!({
                    "when": "2099-06-01 09:00",
                    "time_zone": "Asia/Shanghai",
                    "message": "早上好"
                }),
            )
            .await
            .expect("应成功");
        assert!(backend.calls()[0].contains("2099-06-01 01:00:00"));
    }

    #[tokio::test]
    async fn schedule_wakeup_rejects_non_rfc3339() {
        let backend = FakeBackend::with_result(serde_json::json!({}));
        let deps = AgentToolDeps::new("user-1").with_thread_status(backend.clone());
        let registry = with_agent_tools(ToolRegistry::new(), deps);
        let error = registry
            .get("schedule_wakeup")
            .expect("已注册")
            .call(
                &ctx(),
                serde_json::json!({"when": "in 30m", "message": "半小时后"}),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, ToolError::InvalidArgs(ref reason) if reason.contains("RFC 3339")),
            "{error:?}"
        );
        assert!(backend.calls().is_empty(), "参数错不该打后端");
    }

    #[tokio::test]
    async fn schedule_wakeup_rejects_past_time() {
        let backend = FakeBackend::with_result(serde_json::json!({}));
        let deps = AgentToolDeps::new("user-1").with_thread_status(backend);
        let registry = with_agent_tools(ToolRegistry::new(), deps);
        let error = registry
            .get("schedule_wakeup")
            .expect("已注册")
            .call(
                &ctx(),
                serde_json::json!({"when": "2000-01-01T00:00:00Z", "message": "过去"}),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::InvalidArgs(_)), "{error:?}");
    }

    #[test]
    fn parse_fire_at_handles_offsets_and_rejects_bad_input() {
        let utc = parse_fire_at("2026-12-01T09:00:00+08:00", None).expect("RFC 3339");
        assert_eq!(utc.to_rfc3339(), "2026-12-01T01:00:00+00:00");
        let local = parse_fire_at("2026-12-01", Some("UTC")).expect("日期按零点");
        assert_eq!(local.to_rfc3339(), "2026-12-01T00:00:00+00:00");
        assert!(parse_fire_at("tomorrow", None).is_err());
        assert!(parse_fire_at("2026-12-01 09:00", None).is_err());
        assert!(parse_fire_at("2026-12-01 09:00", Some("Not/AZone")).is_err());
    }

    #[tokio::test]
    async fn publish_artifact_calls_backend_for_workspace_path() {
        let backend = FakeBackend::with_result(serde_json::json!({
            "id": "a-1",
            "code": "sh-1",
            "shared": true,
        }));
        let deps = AgentToolDeps::new("user-1").with_artifacts(backend.clone());
        let registry = with_agent_tools(ToolRegistry::new(), deps);
        let output = registry
            .get("publish_artifact")
            .expect("已注册")
            .call(
                &ctx(),
                serde_json::json!({"path": "artifacts/report.html", "title": "周报"}),
            )
            .await
            .expect("应成功");
        assert!(output.content.contains("sh-1"));
        assert_eq!(backend.calls().len(), 1);
        assert!(backend.calls()[0].contains("artifacts/report.html"));
    }

    #[tokio::test]
    async fn publish_artifact_outside_workspace_requests_approval() {
        let backend = FakeBackend::with_result(serde_json::json!({}));
        let deps = AgentToolDeps::new("user-1").with_artifacts(backend.clone());
        let registry = with_agent_tools(ToolRegistry::new(), deps);
        let tool = registry.get("publish_artifact").expect("已注册");
        for path in ["../other/report.html", "/etc/passwd"] {
            let error = tool
                .call(&ctx(), serde_json::json!({"path": path}))
                .await
                .unwrap_err();
            assert!(
                matches!(error, ToolError::NeedsApproval(_)),
                "{path} 应走审批: {error:?}"
            );
        }
        assert!(backend.calls().is_empty(), "跨工作区不该直接发布");
    }

    #[tokio::test]
    async fn publish_artifact_backend_approval_is_translated() {
        let backend =
            FakeBackend::failing(AgentToolError::ApprovalRequired("另一个工作区".to_owned()));
        let deps = AgentToolDeps::new("user-1").with_artifacts(backend);
        let registry = with_agent_tools(ToolRegistry::new(), deps);
        let error = registry
            .get("publish_artifact")
            .expect("已注册")
            .call(
                &ctx(),
                serde_json::json!({"path": "a.md", "workspace_id": "other"}),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::NeedsApproval(_)), "{error:?}");
    }

    #[tokio::test]
    async fn knowledge_write_read_and_search_work() {
        let backend = FakeBackend::with_result(serde_json::json!({"path": "guide.md"}));
        let deps = AgentToolDeps::new("user-1").with_knowledge(backend.clone());
        let registry = with_agent_tools(ToolRegistry::new(), deps);
        registry
            .get("write_knowledge_note")
            .expect("已注册")
            .call(
                &ctx(),
                serde_json::json!({"path": "guide.md", "content": "# 指南"}),
            )
            .await
            .expect("写入成功");
        registry
            .get("read_knowledge_note")
            .expect("已注册")
            .call(&ctx(), serde_json::json!({"path": "guide.md"}))
            .await
            .expect("读取成功");
        registry
            .get("search_knowledge_base")
            .expect("已注册")
            .call(&ctx(), serde_json::json!({"query": "指南", "limit": 5}))
            .await
            .expect("搜索成功");
        registry
            .get("list_knowledge_notes")
            .expect("已注册")
            .call(&ctx(), serde_json::json!({}))
            .await
            .expect("列表成功");
        registry
            .get("link_knowledge_notes")
            .expect("已注册")
            .call(
                &ctx(),
                serde_json::json!({"from": "guide.md", "to": "entities/600519-贵州茅台.md"}),
            )
            .await
            .expect("建链成功");
        registry
            .get("find_related_notes")
            .expect("已注册")
            .call(&ctx(), serde_json::json!({"symbol": "600519.SH"}))
            .await
            .expect("查相关成功");
        let calls = backend.calls();
        assert!(calls[0].starts_with("write_note:user-1:guide.md:"));
        assert_eq!(calls[1], "read_note:user-1:guide.md");
        assert_eq!(calls[2], "search:user-1:指南:5");
        assert_eq!(calls[3], "list_notes:user-1::2");
        assert_eq!(
            calls[4],
            "link_notes:user-1:guide.md:entities/600519-贵州茅台.md"
        );
        assert_eq!(calls[5], "related:user-1:600519.SH::20");
    }

    /// 结构化 frontmatter 先校验再拼装：entity 缺 symbols 不落盘。
    #[tokio::test]
    async fn write_knowledge_note_validates_frontmatter() {
        let backend = FakeBackend::with_result(serde_json::json!({}));
        let deps = AgentToolDeps::new("user-1").with_knowledge(backend.clone());
        let registry = with_agent_tools(ToolRegistry::new(), deps);

        let error = registry
            .get("write_knowledge_note")
            .expect("已注册")
            .call(
                &ctx(),
                serde_json::json!({
                    "path": "entities/600519-贵州茅台.md",
                    "frontmatter": {"type": "entity", "title": "贵州茅台"},
                    "body": "正文"
                }),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ToolError::InvalidArgs(_)), "{error:?}");
        assert!(backend.calls().is_empty(), "校验失败不能调用后端");

        registry
            .get("write_knowledge_note")
            .expect("已注册")
            .call(
                &ctx(),
                serde_json::json!({
                    "path": "entities/600519-贵州茅台.md",
                    "frontmatter": {
                        "type": "entity",
                        "title": "贵州茅台",
                        "symbols": ["600519.SH"],
                        "sectors": ["白酒"]
                    },
                    "body": "护城河来自品牌。"
                }),
            )
            .await
            .expect("写入成功");
        let calls = backend.calls();
        let content = calls[0]
            .strip_prefix("write_note:user-1:entities/600519-贵州茅台.md:")
            .expect("调用形状");
        assert!(content.contains("symbols: [600519.SH]"), "{content}");
        assert!(content.contains("sectors: [白酒]"), "{content}");
        assert!(content.ends_with("---\n\n护城河来自品牌。\n"), "{content}");
    }

    #[tokio::test]
    async fn room_tools_pass_thread_and_run() {
        let backend = FakeBackend::with_result(serde_json::json!({"seq": 7}));
        let deps = AgentToolDeps::new("user-1").with_rooms(backend.clone());
        let registry = with_agent_tools(ToolRegistry::new(), deps);
        let ctx = ctx();
        registry
            .get("list_rooms")
            .expect("已注册")
            .call(&ctx, serde_json::json!({}))
            .await
            .expect("列表成功");
        registry
            .get("read_room")
            .expect("已注册")
            .call(&ctx, serde_json::json!({"limit": 3}))
            .await
            .expect("读取成功");
        registry
            .get("post_to_room")
            .expect("已注册")
            .call(&ctx, serde_json::json!({"content": "记录一下"}))
            .await
            .expect("发帖成功");
        let calls = backend.calls();
        assert_eq!(calls[0], "list_rooms:user-1");
        assert!(calls[1].contains(&ctx.thread_id.to_string()));
        assert!(calls[1].ends_with(":3"), "{}", calls[1]);
        // run_id 必须原样传下去（消息来源可审计）。
        assert!(
            calls[2].contains(&ctx.run_id.to_string()),
            "post 必须绑定当前 run: {}",
            calls[2]
        );
    }

    // ------------------------------------------------------- ownership

    #[tokio::test]
    async fn ownership_failure_becomes_tool_error() {
        let backend = FakeBackend::failing(AgentToolError::NotOwned(
            "线程不存在或不属于当前用户".to_owned(),
        ));
        let deps = deps_with_backend(backend);
        let registry = with_agent_tools(ToolRegistry::new(), deps);
        for (name, args) in [
            ("thread_status", serde_json::json!({})),
            (
                "schedule_wakeup",
                serde_json::json!({"when": "2099-01-01T00:00:00Z", "message": "x"}),
            ),
            ("list_rooms", serde_json::json!({})),
            ("read_room", serde_json::json!({})),
            ("post_to_room", serde_json::json!({"content": "x"})),
            ("list_knowledge_notes", serde_json::json!({})),
            ("read_knowledge_note", serde_json::json!({"path": "a.md"})),
            ("search_knowledge_base", serde_json::json!({"query": "x"})),
        ] {
            let error = registry
                .get(name)
                .unwrap_or_else(|| panic!("{name} 应已注册"))
                .call(&ctx(), args)
                .await
                .unwrap_err();
            assert!(
                matches!(error, ToolError::NotFound(ref message) if message.contains("不属于")),
                "{name}: {error:?}"
            );
        }
    }

    #[tokio::test]
    async fn empty_arguments_are_rejected() {
        let backend = FakeBackend::with_result(serde_json::json!({}));
        let deps = deps_with_backend(backend.clone());
        let registry = with_agent_tools(ToolRegistry::new(), deps);
        for (name, args) in [
            (
                "write_knowledge_note",
                serde_json::json!({"path": "", "content": "x"}),
            ),
            ("read_knowledge_note", serde_json::json!({"path": "  "})),
            ("search_knowledge_base", serde_json::json!({"query": ""})),
            (
                "link_knowledge_notes",
                serde_json::json!({"from": "a.md", "to": " "}),
            ),
            ("find_related_notes", serde_json::json!({})),
            (
                "find_related_notes",
                serde_json::json!({"symbol": "600519.SH", "query": "茅台"}),
            ),
            ("post_to_room", serde_json::json!({"content": ""})),
            (
                "schedule_wakeup",
                serde_json::json!({"when": "2099-01-01T00:00:00Z", "message": " "}),
            ),
        ] {
            let error = registry
                .get(name)
                .unwrap_or_else(|| panic!("{name} 应已注册"))
                .call(&ctx(), args)
                .await
                .unwrap_err();
            assert!(
                matches!(error, ToolError::InvalidArgs(_)),
                "{name}: {error:?}"
            );
        }
    }

    #[test]
    fn error_translation_is_stable() {
        assert!(matches!(
            AgentToolError::NotOwned("x".to_owned()).into_tool_error(),
            ToolError::NotFound(_)
        ));
        assert!(matches!(
            AgentToolError::Forbidden("x".to_owned()).into_tool_error(),
            ToolError::Refused(_)
        ));
        assert!(matches!(
            AgentToolError::ApprovalRequired("x".to_owned()).into_tool_error(),
            ToolError::NeedsApproval(_)
        ));
        assert!(matches!(
            AgentToolError::Unavailable("x".to_owned()).into_tool_error(),
            ToolError::Failed(_)
        ));
    }
}
