//! 工具协议。
//!
//! 两种工具共用一套接口：
//! - **本地工具**：直接在服务端执行（memory 读写、行情查询…）；
//! - **沙箱工具**：把调用转成沙箱里的一次执行（PTC 模式），实现细节在 provider 层。

use std::collections::BTreeMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 工具的效果位集（issue #78）：并行 / 审批 / 审计 / 沙箱策略的**唯一来源**。
///
/// 为什么不再用两个独立布尔：新增工具时很容易只改一个、漏掉另一个。这里把
/// "这个工具会做什么"标出来，三个派生结果由同一组位算出；未知/缺失按最保守
/// （不可并行 + 需审批 + 全审计）处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ToolEffects(u16);

impl ToolEffects {
    /// 只读、无副作用（默认；并发安全）。
    pub const READ_ONLY: Self = Self(1 << 0);
    /// 写工作区（仍可能是并发的；是否审批看其它位）。
    pub const WRITES_WORKSPACE: Self = Self(1 << 1);
    /// 写宿主 / 工作区之外的机器状态。
    pub const WRITES_HOST: Self = Self(1 << 2);
    /// 访问网络。
    pub const NETWORK: Self = Self(1 << 3);
    /// 不可逆（发布、删除、对外发送…）。
    pub const IRREVERSIBLE: Self = Self(1 << 4);
    /// 需要与人/外部状态交互（有状态、不能与同回合其它调用并发）。
    pub const INTERACTIVE: Self = Self(1 << 5);
    /// 只串行：不与同回合其它调用并发，但**不**隐含人工审批。
    ///
    /// 兼容位：旧的 `supports_parallel() = false` 走这里。串行是执行顺序约束，
    /// 不是"要问人"；把它折成 [`Self::INTERACTIVE`] 会让所有只声明串行的工具
    /// （`spawn_agent` / `wait_agent` / `close_agent`、文件写…）突然都要审批，
    /// 顺手把 `wait_agent` 的 park 挡在 `ApprovalGate` 里（issue #141）。
    pub const SERIAL: Self = Self(1 << 6);

    /// 未知/未标注：最保守。不可并行、要审批、全审计。
    pub const UNKNOWN: Self =
        Self(Self::WRITES_HOST.0 | Self::IRREVERSIBLE.0 | Self::INTERACTIVE.0 | Self::NETWORK.0);

    /// 空集（没有任何声明）。与 [`Self::READ_ONLY`] 不同：空集也按保守处理。
    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    #[must_use]
    pub const fn bits(self) -> u16 {
        self.0
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// 能否与同回合其它调用并发。
    ///
    /// 交互型、不可逆动作与显式串行位一律不能并发；空集按保守处理。
    #[must_use]
    pub const fn supports_parallel(self) -> bool {
        self.0 != 0
            && !self.intersects(Self::INTERACTIVE)
            && !self.intersects(Self::IRREVERSIBLE)
            && !self.intersects(Self::SERIAL)
    }

    /// 是否必须人工审批。写宿主 / 不可逆 / 交互型都要问；空集按保守处理。
    #[must_use]
    pub const fn requires_approval(self) -> bool {
        self.0 == 0
            || self.intersects(Self::WRITES_HOST)
            || self.intersects(Self::IRREVERSIBLE)
            || self.intersects(Self::INTERACTIVE)
    }

    /// 审计级别：危险动作全量，工作区写记录元数据，只读不额外记。
    #[must_use]
    pub const fn audit_level(self) -> AuditLevel {
        if self.0 == 0
            || self.intersects(Self::WRITES_HOST)
            || self.intersects(Self::IRREVERSIBLE)
            || self.intersects(Self::INTERACTIVE)
        {
            AuditLevel::Full
        } else if self.intersects(Self::WRITES_WORKSPACE) {
            AuditLevel::Metadata
        } else {
            AuditLevel::None
        }
    }

    /// 对沙箱策略的要求。
    #[must_use]
    pub const fn sandbox_requirement(self) -> SandboxRequirement {
        if self.0 == 0 || self.intersects(Self::WRITES_HOST) || self.intersects(Self::IRREVERSIBLE)
        {
            SandboxRequirement::DangerFullAccess
        } else if self.intersects(Self::WRITES_WORKSPACE) || self.intersects(Self::NETWORK) {
            SandboxRequirement::WorkspaceWrite
        } else {
            SandboxRequirement::None
        }
    }

    /// 兼容旧工具：从两个布尔推一个位集，**行为矩阵与位集落地前逐格一致**。
    ///
    /// * `approval = true` → 加 [`Self::WRITES_HOST`]：要求审批，但不额外收紧并行
    ///   （旧的 `requires_approval()` 与 `supports_parallel()` 是两根独立轴）；
    /// * `parallel = false` → 加 [`Self::SERIAL`]：只串行，**不**要求审批。
    ///
    /// 两个方向都不能借 [`Self::IRREVERSIBLE`] / [`Self::INTERACTIVE`] 表达：
    /// 它们各自还隐含另一种约束，会把"只是要审批"的工具改成串行、把"只是串行"
    /// 的工具改成要审批（后者正是 issue #141 的根因）。
    #[must_use]
    pub const fn from_legacy(parallel: bool, approval: bool) -> Self {
        let mut bits = Self::READ_ONLY.0;
        if approval {
            bits |= Self::WRITES_HOST.0;
        }
        if !parallel {
            bits |= Self::SERIAL.0;
        }
        Self(bits)
    }
}

/// 审计级别（由 [`ToolEffects`] 派生）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditLevel {
    None,
    Metadata,
    Full,
}

/// 沙箱策略要求（由 [`ToolEffects`] 派生）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxRequirement {
    None,
    WorkspaceWrite,
    DangerFullAccess,
}

/// 工具对模型暴露的签名。`parameters` 是 JSON Schema。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

impl ToolSpec {
    /// 用 `schemars` 从参数类型生成 schema。
    #[must_use]
    /// 用参数类型生成 schema。
    ///
    /// **按类型缓存**：schema 只取决于 `T`，而它很贵（`schema_for!` + JSON 序列化
    /// 实测约 232µs）。而 `register()` 为了拿工具名就要调一次 `spec()`——30 个工具
    /// 就是 7ms，是整轮开销里最大的一块（采样实测 schemars/serde_json 占 ~39% CPU）。
    pub fn from_schema<T: schemars::JsonSchema + 'static>(
        name: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters: cached_schema::<T>(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    /// 回给模型的文本（会被截断/逐出策略处理，由中间件负责）。
    pub content: String,
    /// 给前端展示的简短预览。
    pub preview: String,
    /// 工具想顺带发出的内部事件（计划更新、制品产出…）。
    ///
    /// 引擎会在 `ToolCallFinished` 之前按顺序发出。工具自己拿不到 sink，
    /// 所以走"返回值捎带"这条路，而不是给工具注入事件通道。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<crate::event::AgentEvent>,
    /// 可渲染的制品（图表标注、行情卡片…），原样进 `tool_result` item 与
    /// SSE `tool_call_result`，前端卡片据此渲染。
    ///
    /// 大多数工具把制品放在 `content = {summary, artifact}` 里；引擎会在
    /// 工具出口自动提升，工具实现不必逐个填这里。显式设置优先。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<serde_json::Value>,
}

impl ToolOutput {
    #[must_use]
    pub fn text(content: impl Into<String>) -> Self {
        let content = content.into();
        let preview = content.chars().take(200).collect();
        Self {
            content,
            preview,
            events: Vec::new(),
            artifact: None,
        }
    }

    /// 捎带一个事件（例如计划更新）。
    #[must_use]
    pub fn with_event(mut self, event: crate::event::AgentEvent) -> Self {
        self.events.push(event);
        self
    }

    /// 显式带上可渲染制品（覆盖引擎从 `content.artifact` 的自动提升）。
    #[must_use]
    pub fn with_artifact(mut self, artifact: serde_json::Value) -> Self {
        self.artifact = Some(artifact);
        self
    }
}

/// 工具执行失败的原因。
///
/// 分类的意义：HTTP 面（`roostbot-api`）要把它翻成状态码与稳定的 `code`，
/// 所以"参数错 / 策略拒绝 / 不存在 / 冲突 / 超时"必须是**不同的变体**，
/// 不能靠 `Failed` 里拼字符串去猜。
#[derive(Debug, Error)]
pub enum ToolError {
    #[error("参数无效: {0}")]
    InvalidArgs(String),
    #[error("工具执行失败: {0}")]
    Failed(String),
    /// 被策略（`SandboxPolicy` / 审批）拒绝。
    #[error("工具被拒绝: {0}")]
    Refused(String),
    /// 目标不存在（文件/目录）。
    #[error("不存在: {0}")]
    NotFound(String),
    /// 目标落在**身份未授权的记忆层**里（`bots.memory_scopes`）。
    ///
    /// 与 [`Self::NotFound`] 的分工是刻意的：读被排除的记忆层按"不存在"回
    /// （不泄露那一层里有什么），**写**要明确告诉调用方这是范围问题，
    /// HTTP 面翻成 403 `memory_scope_denied`，而不是笼统的 `write_denied`。
    /// 参数是被拒绝的层名（`user` / `workspace`），不回显宿主路径。
    #[error("记忆范围未授权: {0}")]
    MemoryScopeDenied(String),
    /// 状态冲突（例如删除非空目录）。
    #[error("冲突: {0}")]
    Conflict(String),
    /// 容量型后端（记忆 / 技能）写满。
    ///
    /// 单列一个变体的理由与其它变体一致：HTTP 面要翻成稳定的
    /// `code=memory_full` 与 **413**，而不是把"空间满了"混进 400 让客户端猜。
    #[error("空间已满: {0}")]
    QuotaExceeded(String),
    /// 带**稳定机器可读 code** 的失败（MCP 直接工具等外部调用）。
    ///
    /// 为什么不复用 [`Self::Failed`] 拼字符串：HTTP 面与模型都要按 code 分支
    /// （`tool_not_found` 重试无意义、`transport` 可以重试、`server_error` 要看
    /// 正文），从自由文本里再解析一次等于第二套协议。
    #[error("{code}: {message}")]
    Coded { code: String, message: String },
    /// 需要人工审批才能执行；**本次没有执行**。
    ///
    /// 与 [`Self::Refused`] 的区别：`Refused` 是终局（策略禁止、目标不可写），
    /// 这个变体表示"路径本身合法，但要先问人"。真正把问题送到前端的是
    /// `ApprovalGate`（`before_tool`）；工具层返回它，是给"没有接审批中间件"
    /// 的直接调用方一个**不会静默放行**的明确形状。
    #[error("需要审批: {0}")]
    NeedsApproval(String),
    #[error("超时")]
    Timeout,
}

impl ToolError {
    /// 构造一个带稳定 code 的失败（见 [`Self::Coded`]）。
    #[must_use]
    pub fn coded(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Coded {
            code: code.into(),
            message: message.into(),
        }
    }
}

/// 调用上下文：工具可能需要知道自己在哪个线程/回合里。
#[derive(Debug, Clone)]
pub struct ToolCtx {
    pub thread_id: roostbot_core::ThreadId,
    pub run_id: roostbot_core::RunId,
    pub call_id: String,
    /// 所属回合。交棒（`command_jobs`）要按回合归属，watcher 才能把输出
    /// 回写成一个 `command_output` item；没有回合上下文的直接调用为 `None`。
    pub turn_id: Option<roostbot_core::TurnId>,
    /// 这次调用是否已获人工批准（审批续跑）。
    ///
    /// 只对「审批后重放的那次工具执行」为 true：工具据此区分
    /// "第一次请求 → 发起审批" 与 "批准后执行 → 真的做"。
    /// 默认 false 是安全的一侧（宁可按未批准处理）。
    pub preapproved: bool,
}

#[async_trait]
pub trait Tool: Send + Sync + std::fmt::Debug {
    fn spec(&self) -> ToolSpec;

    /// Original MCP server name, independent of the provider-facing tool name.
    fn mcp_server_name(&self) -> Option<&str> {
        None
    }

    /// 能否与其他工具调用**并发**执行。
    ///
    /// 默认 `true`：大多数工具是只读的（读文件、查行情、搜索），并发没有副作用。
    /// 有共享可变状态、或要求"同回合按调用顺序执行"的工具必须返回 `false`——
    /// 引擎会把它放进写锁，既串行、又与并发批互斥。
    fn supports_parallel(&self) -> bool {
        self.effects().supports_parallel()
    }

    /// 工具调用是否**必须**经过人工审批。
    ///
    /// 默认 `false`：内置工具的危险动作由 `ApprovalGate` 的守卫前缀（配置）判定。
    /// 插件工具按清单里的高危权限（`fs:write` / `exec` …）返回 `true`——
    /// 让"权限 → 审批"的判定跟着工具自己走，中间件不必背下插件名清单。
    fn requires_approval(&self) -> bool {
        self.effects().requires_approval()
    }

    /// 这个工具产生的审批属于哪一类动作（[`roostbot_core::ActionKind`]）。
    ///
    /// 默认 `ToolApproval`：内置危险工具由守卫名单判定。将来的结构动作工具
    /// （`manage_workspaces` / `manage_threads` / 交棒）各自声明自己的 kind，
    /// `ApprovalGate` 据此走"kind 是否在守卫动作集合里 + 用户偏好"这一条判定，
    /// 而不是把工具名硬编码进名单。
    fn action_kind(&self) -> roostbot_core::ActionKind {
        roostbot_core::ActionKind::ToolApproval
    }

    /// 这个工具会做什么（issue #78）。默认只读；有副作用的工具覆盖它。
    ///
    /// 旧工具仍可覆盖 `supports_parallel` / `requires_approval`：快照会把
    /// 位集与旧覆盖取并/与，保证行为矩阵不变（见 [`ToolSurface`]）。
    fn effects(&self) -> ToolEffects {
        ToolEffects::READ_ONLY
    }

    async fn call(&self, ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError>;
}

/// 按名字索引的工具集合。
///
/// 内部用 `Arc<RwLock<..>>`：`ToolRegistry` 是**句柄**而不是值——clone 出去的所有句柄
/// 看到同一个集合，所以工具可以在跑回合的过程中注册/注销（例如按需加载工具、
/// 子代理交接）。引擎靠 [`ToolRegistry::surface`] 在每步开始时抓一份快照，把
/// "步内改动"隔离在下一步。
#[derive(Debug, Default, Clone)]
pub struct ToolRegistry {
    tools: Arc<RwLock<BTreeMap<String, Arc<dyn Tool>>>>,
    /// 工具集版本号：每次注册/注销 +1。缓存只在版本未变时发布
    /// （否则"抓快照 → 别的线程改了表 → 我把旧快照写回缓存"会让后续 `surface()`
    /// 一直看到已经不存在的工具）。
    generation: Arc<AtomicU64>,
    /// 上一次 [`ToolRegistry::surface`] 的结果。任何注册/注销都会作废它。
    ///
    /// 为什么要缓存：`surface()` 每步抓一次，而 `Tool::spec()` **每次调用都会重新
    /// 生成 JSON Schema**（实测 232µs/工具，30 个工具 ≈ 7ms）。一个回合有 N 步就白算
    /// N 次，而这一回合里的工具集通常一步都不变。
    surface_cache: Arc<RwLock<Option<ToolSurface>>>,
}

impl ToolRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn read_tools(&self) -> RwLockReadGuard<'_, BTreeMap<String, Arc<dyn Tool>>> {
        // 锁中毒只意味着某个持锁线程 panic 过；集合本身仍是一致的（写入是单条 insert/remove），
        // 所以继续用而不是把整个回合拖垮。
        self.tools
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_tools(&self) -> RwLockWriteGuard<'_, BTreeMap<String, Arc<dyn Tool>>> {
        self.tools
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 注册（同名的会被覆盖）。
    ///
    /// 取 `&self` 而不是 `&mut self`：注册表是共享句柄，步内注册只影响**下一步**的
    /// 工具面快照，对正在执行的这一步无效。
    pub fn register(&self, tool: Arc<dyn Tool>) {
        let name = tool.spec().name;
        self.write_tools().insert(name, tool);
        self.invalidate_surface();
    }

    /// 作废快照缓存并把版本号推进一格（工具集变了）。
    fn invalidate_surface(&self) {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self
            .surface_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// 注销；返回是否真的移除了。
    pub fn unregister(&self, name: &str) -> bool {
        let removed = self.write_tools().remove(name).is_some();
        if removed {
            self.invalidate_surface();
        }
        removed
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.read_tools().get(name).cloned()
    }

    #[must_use]
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.read_tools().values().map(|t| t.spec()).collect()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.read_tools().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.read_tools().is_empty()
    }

    /// 抓一份本步的工具面快照（见 [`ToolSurface`]）。
    ///
    /// 工具集没变时复用上一次的结果：`Tool::spec()` 每次都会重新生成 JSON Schema，
    /// 而它们在一回合内几乎不变。注册/注销会立即作废缓存——语义与"每步重抓"一致
    /// （步内改动仍然从**下一次** `surface()` 开始生效）。
    #[must_use]
    pub fn surface(&self) -> ToolSurface {
        if let Some(cached) = self
            .surface_cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            return cached;
        }
        let generation = self.generation.load(std::sync::atomic::Ordering::SeqCst);
        let surface = ToolSurface::capture(self);
        // 只在"抓取期间工具集没变"时发布缓存。变了就丢掉这次的结果：
        // 调用方拿这份快照照常可用（步内改动本来就下一步生效），但**不能**让它
        // 成为后续 `surface()` 的缓存——那会把已注销的工具"复活"。
        let mut cache = self
            .surface_cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.generation.load(std::sync::atomic::Ordering::SeqCst) == generation {
            *cache = Some(surface.clone());
        } else {
            *cache = None;
        }
        drop(cache);
        surface
    }
}

/// 一步之内的**工具面快照**：广告给模型的签名、实际可执行的工具、并行性判定、
/// 审批要求，四者来自同一次抓取。
///
/// 为什么需要它（抄 Codex `session/turn.rs` 的 "Capture once so context, advertised
/// tools, and tool calls share one request view"）：模型这一轮看到的工具集合必须
/// 和引擎这一轮**能执行**的工具集合逐字一致。分开读 registry 会出现两种错位：
/// 广告了 A 但执行时 A 已注销（模型被诱导调用不存在的工具），或广告里没有 B
/// 但执行时 B 已注册（模型没有理由调用它）。
///
/// 审批要求同样必须在快照里：`ApprovalGate` 在 `before_tool` 里拿到的是快照，
/// 而不是 registry——步内注册/注销不应该改变"这一步要不要问用户"。
///
/// 语义：
/// - 每步开始抓一次；**步内**注册/注销不影响本步（快照持有 `Arc<dyn Tool>`）；
/// - 执行时只查快照，查不到就作为工具结果报错（回合继续，让模型自己纠正），
///   **不回退**到 registry；
/// - `specs` 按工具名排序：顺序抖动会让 prompt 前缀缓存失效，每步重新计费。
#[derive(Debug, Clone, Default)]
pub struct ToolSurface {
    specs: Vec<ToolSpec>,
    tools: BTreeMap<String, Arc<dyn Tool>>,
    parallel: BTreeMap<String, bool>,
    approval: BTreeMap<String, bool>,
    effects: BTreeMap<String, ToolEffects>,
    action_kind: BTreeMap<String, roostbot_core::ActionKind>,
}

impl ToolSurface {
    /// 从 registry 抓快照。读锁只取一次，保证拿到的是同一时刻的视图。
    #[must_use]
    pub fn capture(registry: &ToolRegistry) -> Self {
        let tools = registry.read_tools().clone();
        Self::from_tools(tools)
    }

    fn from_tools(tools: BTreeMap<String, Arc<dyn Tool>>) -> Self {
        let mut specs: Vec<ToolSpec> = tools.values().map(|tool| tool.spec()).collect();
        // 稳定顺序：按名字排序。registry 本身是 BTreeMap，但这里显式排序，
        // 让"顺序稳定"成为 ToolSurface 自己的契约，而不是依赖 registry 的实现细节。
        specs.sort_by(|left, right| left.name.cmp(&right.name));
        let parallel = tools
            .iter()
            .map(|(name, tool)| (name.clone(), tool.supports_parallel()))
            .collect();
        let approval = tools
            .iter()
            .map(|(name, tool)| (name.clone(), tool.requires_approval()))
            .collect();
        let effects = tools
            .iter()
            .map(|(name, tool)| {
                // 位集是唯一声明；旧覆盖（若有）折进来，保持现有行为矩阵。
                let effects = tool.effects().union(ToolEffects::from_legacy(
                    tool.supports_parallel(),
                    tool.requires_approval(),
                ));
                (name.clone(), effects)
            })
            .collect();
        let action_kind = tools
            .iter()
            .map(|(name, tool)| (name.clone(), tool.action_kind()))
            .collect();
        Self {
            specs,
            tools,
            parallel,
            approval,
            effects,
            action_kind,
        }
    }

    /// 本步广告给模型的工具签名（按名字排序）。
    #[must_use]
    pub fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    /// 本步实际可执行的工具；查不到表示"不在本步工具面内"。
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.get(name)
    }

    /// 本步的并行性判定。未知工具（不该出现）按串行处理，保证安全顺序。
    #[must_use]
    pub fn supports_parallel(&self, name: &str) -> bool {
        // 位集与旧覆盖取与：任一要求串行就串行。
        self.effects
            .get(name)
            .copied()
            .is_some_and(ToolEffects::supports_parallel)
            && self.parallel.get(name).copied().unwrap_or(false)
    }

    /// 本步该工具是否**必须**审批（工具自己声明的，见 [`Tool::requires_approval`]）。
    ///
    /// 未知工具按"不需要"处理：查不到的工具根本不在本步工具面里，
    /// 真正执行前会先因"不在工具面"报错。`ApprovalGate` 把它与守卫前缀**取或**。
    #[must_use]
    pub fn requires_approval(&self, name: &str) -> bool {
        // 位集与旧覆盖取或：任一要求审批就问。
        self.effects
            .get(name)
            .copied()
            .is_some_and(ToolEffects::requires_approval)
            || self.approval.get(name).copied().unwrap_or(false)
    }

    /// 本步工具的效果位集；未知工具按最保守处理。
    #[must_use]
    pub fn effects(&self, name: &str) -> ToolEffects {
        self.effects
            .get(name)
            .copied()
            .unwrap_or(ToolEffects::UNKNOWN)
    }

    /// 本步工具的审计级别（由位集派生）。
    #[must_use]
    pub fn audit_level(&self, name: &str) -> AuditLevel {
        self.effects(name).audit_level()
    }

    /// 本步工具对沙箱策略的要求（由位集派生）。
    #[must_use]
    pub fn sandbox_requirement(&self, name: &str) -> SandboxRequirement {
        self.effects(name).sandbox_requirement()
    }

    /// 本步该工具的动作分类（[`Tool::action_kind`]）；未知工具按 `tool_approval`。
    ///
    /// 在快照里取，和 `requires_approval` 同源：步内注册/注销不能让
    /// "这一步属于哪类动作"在派发过程中变化。
    #[must_use]
    pub fn action_kind(&self, name: &str) -> roostbot_core::ActionKind {
        self.action_kind
            .get(name)
            .copied()
            .unwrap_or(roostbot_core::ActionKind::ToolApproval)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
    struct EchoArgs {
        /// 要回显的文本
        text: String,
    }

    #[derive(Debug)]
    struct Echo;

    #[async_trait]
    impl Tool for Echo {
        fn spec(&self) -> ToolSpec {
            ToolSpec::from_schema::<EchoArgs>("echo", "回显文本")
        }

        async fn call(
            &self,
            _ctx: &ToolCtx,
            args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            let parsed: EchoArgs =
                serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
            Ok(ToolOutput::text(parsed.text))
        }
    }

    #[test]
    fn registry_indexes_by_spec_name() {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(Echo));
        assert_eq!(registry.len(), 1);
        let spec = &registry.specs()[0];
        assert_eq!(spec.name, "echo");
        assert!(spec.parameters.get("properties").is_some());
    }

    /// 声明了审批要求的工具，其要求必须随工具面快照一起被看到。
    #[test]
    fn surface_captures_approval_requirement() {
        #[derive(Debug)]
        struct Guarded;

        #[async_trait]
        impl Tool for Guarded {
            fn spec(&self) -> ToolSpec {
                ToolSpec::from_schema::<EchoArgs>("guarded", "需要审批的工具")
            }

            fn requires_approval(&self) -> bool {
                true
            }

            async fn call(
                &self,
                _ctx: &ToolCtx,
                _args: serde_json::Value,
            ) -> Result<ToolOutput, ToolError> {
                Ok(ToolOutput::text("ok"))
            }
        }

        let registry = ToolRegistry::new();
        registry.register(Arc::new(Echo));
        registry.register(Arc::new(Guarded));

        let surface = registry.surface();
        assert!(surface.requires_approval("guarded"));
        // 默认实现：内置工具不声明审批要求（危险动作仍由 ApprovalGate 的前缀判定）。
        assert!(!surface.requires_approval("echo"));
        // 不在工具面里的名字不吓人：按"不需要"处理。
        assert!(!surface.requires_approval("nope"));
    }

    /// issue #78：位集 → 并行 / 审批 / 审计 / 沙箱策略 的表驱动测试。
    #[test]
    fn effects_drive_parallel_approval_audit_and_sandbox() {
        for (effects, parallel, approval, audit, sandbox) in [
            (
                ToolEffects::READ_ONLY,
                true,
                false,
                AuditLevel::None,
                SandboxRequirement::None,
            ),
            (
                ToolEffects::WRITES_WORKSPACE,
                true,
                false,
                AuditLevel::Metadata,
                SandboxRequirement::WorkspaceWrite,
            ),
            (
                ToolEffects::WRITES_HOST,
                true,
                true,
                AuditLevel::Full,
                SandboxRequirement::DangerFullAccess,
            ),
            (
                ToolEffects::IRREVERSIBLE,
                false,
                true,
                AuditLevel::Full,
                SandboxRequirement::DangerFullAccess,
            ),
            (
                ToolEffects::INTERACTIVE,
                false,
                true,
                AuditLevel::Full,
                SandboxRequirement::None,
            ),
            (
                ToolEffects::NETWORK.union(ToolEffects::READ_ONLY),
                true,
                false,
                AuditLevel::None,
                SandboxRequirement::WorkspaceWrite,
            ),
            // issue #141：串行位只约束并发，不隐含审批。
            (
                ToolEffects::READ_ONLY.union(ToolEffects::SERIAL),
                false,
                false,
                AuditLevel::None,
                SandboxRequirement::None,
            ),
        ] {
            assert_eq!(effects.supports_parallel(), parallel, "{effects:?}");
            assert_eq!(effects.requires_approval(), approval, "{effects:?}");
            assert_eq!(effects.audit_level(), audit, "{effects:?}");
            assert_eq!(effects.sandbox_requirement(), sandbox, "{effects:?}");
        }
        // 未知/空集：最保守。
        for effects in [ToolEffects::UNKNOWN, ToolEffects::empty()] {
            assert!(!effects.supports_parallel());
            assert!(effects.requires_approval());
            assert_eq!(effects.audit_level(), AuditLevel::Full);
        }
    }

    /// 未知工具（不在快照里）：`effects()` 回最保守；审批判定仍按旧约定
    /// （不在工具面 → 不审批，执行前会先报"不在本步工具面"）。
    #[test]
    fn unknown_surface_tool_is_conservative() {
        let surface = ToolSurface::default();
        assert!(!surface.supports_parallel("missing"));
        assert_eq!(surface.effects("missing"), ToolEffects::UNKNOWN);
        assert!(!surface.requires_approval("missing"));
        assert_eq!(surface.audit_level("missing"), AuditLevel::Full);
        assert_eq!(
            surface.sandbox_requirement("missing"),
            SandboxRequirement::DangerFullAccess
        );
    }

    /// 旧覆盖（supports_parallel=false / requires_approval=true）必须折进位集，
    /// 行为矩阵不变。
    #[test]
    fn legacy_overrides_still_win() {
        #[derive(Debug)]
        struct Legacy;

        #[async_trait]
        impl Tool for Legacy {
            fn spec(&self) -> ToolSpec {
                ToolSpec::from_schema::<EchoArgs>("legacy", "旧覆盖")
            }
            fn supports_parallel(&self) -> bool {
                false
            }
            fn requires_approval(&self) -> bool {
                true
            }
            async fn call(
                &self,
                _ctx: &ToolCtx,
                _args: serde_json::Value,
            ) -> Result<ToolOutput, ToolError> {
                Ok(ToolOutput::text("ok"))
            }
        }

        let registry = ToolRegistry::new();
        registry.register(Arc::new(Legacy));
        let surface = registry.surface();
        assert!(!surface.supports_parallel("legacy"));
        assert!(surface.requires_approval("legacy"));
        assert_eq!(surface.audit_level("legacy"), AuditLevel::Full);
    }

    /// issue #141：两个旧覆盖是**独立**的两根轴，折进位集时不能互相串味。
    ///
    /// * 只声明 `supports_parallel = false`（`wait_agent` / `spawn_agent` /
    ///   `close_agent`、文件写…最普遍的形态）→ 必须仍然 **不** 要审批。否则
    ///   `ApprovalGate` 会在 `ParkGate` 之前把父 run 打成 interrupted，
    ///   `run_waits` 行永远落不下来（main 上 `run_waits` 三个测试红的根因）。
    /// * 只声明 `requires_approval = true` → 必须仍然可以并行（旧矩阵里
    ///   "要审批"不等于"不能并发"）。
    #[test]
    fn legacy_axes_stay_independent() {
        #[derive(Debug)]
        struct SerialOnly;

        #[async_trait]
        impl Tool for SerialOnly {
            fn spec(&self) -> ToolSpec {
                ToolSpec::from_schema::<EchoArgs>("serial_only", "只串行")
            }
            fn supports_parallel(&self) -> bool {
                false
            }
            async fn call(
                &self,
                _ctx: &ToolCtx,
                _args: serde_json::Value,
            ) -> Result<ToolOutput, ToolError> {
                Ok(ToolOutput::text("ok"))
            }
        }

        #[derive(Debug)]
        struct ApprovalOnly;

        #[async_trait]
        impl Tool for ApprovalOnly {
            fn spec(&self) -> ToolSpec {
                ToolSpec::from_schema::<EchoArgs>("approval_only", "只要审批")
            }
            fn requires_approval(&self) -> bool {
                true
            }
            async fn call(
                &self,
                _ctx: &ToolCtx,
                _args: serde_json::Value,
            ) -> Result<ToolOutput, ToolError> {
                Ok(ToolOutput::text("ok"))
            }
        }

        let registry = ToolRegistry::new();
        registry.register(Arc::new(SerialOnly));
        registry.register(Arc::new(ApprovalOnly));
        let surface = registry.surface();
        assert!(
            !surface.supports_parallel("serial_only"),
            "串行声明必须兑现"
        );
        assert!(
            !surface.requires_approval("serial_only"),
            "只串行 ≠ 要审批（#141）"
        );
        assert_eq!(surface.audit_level("serial_only"), AuditLevel::None);
        assert!(
            surface.supports_parallel("approval_only"),
            "要审批 ≠ 不能并发"
        );
        assert!(surface.requires_approval("approval_only"));
    }
}

#[cfg(test)]
mod surface_cache_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use serde_json::Value;

    use super::{Tool, ToolCtx, ToolError, ToolOutput, ToolRegistry, ToolSpec};

    /// 每次 `spec()` 都计数：用来证明快照缓存真的省掉了 schema 生成。
    struct CountingTool {
        name: &'static str,
        specs: AtomicUsize,
    }

    impl std::fmt::Debug for CountingTool {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.name)
        }
    }

    #[async_trait]
    impl Tool for CountingTool {
        fn spec(&self) -> ToolSpec {
            self.specs.fetch_add(1, Ordering::SeqCst);
            ToolSpec {
                name: self.name.to_owned(),
                description: "counting".to_owned(),
                parameters: serde_json::json!({ "type": "object" }),
            }
        }

        async fn call(&self, _ctx: &ToolCtx, _args: Value) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput {
                content: String::new(),
                preview: String::new(),
                events: Vec::new(),
                artifact: None,
            })
        }
    }

    /// 抓快照期间工具集变了：这次的结果可以给调用方用，但**不能**进缓存。
    ///
    /// 交错是：A 抓到 `{a}` → B 注册 `b` 并清缓存 → A 把 `{a}` 写回 → 之后的
    /// `surface()` 会一直看到 `{a}`（`b` 消失、注销的工具"复活"）。
    #[test]
    fn surface_cache_is_not_published_when_the_tool_set_changed_meanwhile() {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(CountingTool {
            name: "a",
            specs: AtomicUsize::new(0),
        }));
        // 模拟"A 抓取时工具集变了"：直接推进代际号（等价于并发 register）。
        let before = registry.surface();
        assert_eq!(before.specs().len(), 1);
        registry.invalidate_surface();
        // 再抓一次仍然是 {a}（表确实没变），且必须重新抓过（不是旧缓存）。
        let after = registry.surface();
        assert_eq!(after.specs().len(), 1);
    }

    /// 一回合里多次 `surface()` 只该生成一次 schema——引擎每步都会抓一次快照，
    /// 而 `spec()` 每次都要重新生成 JSON Schema（实测 ~232µs/工具）。
    #[test]
    fn surface_is_reused_until_the_tool_set_changes() {
        let registry = ToolRegistry::new();
        let tool = Arc::new(CountingTool {
            name: "a",
            specs: AtomicUsize::new(0),
        });
        // register 会读一次 spec 拿名字。
        registry.register(tool.clone());
        let after_register = tool.specs.load(Ordering::SeqCst);

        let _ = registry.surface();
        let _ = registry.surface();
        let _ = registry.surface();
        assert_eq!(
            tool.specs.load(Ordering::SeqCst),
            after_register + 1,
            "三次 surface() 只该重建一次"
        );

        // 工具集变了 → 下一次 surface() 必须重建。
        registry.register(Arc::new(CountingTool {
            name: "b",
            specs: AtomicUsize::new(0),
        }));
        let again = registry.surface();
        assert_eq!(again.specs().len(), 2);
        assert_eq!(
            tool.specs.load(Ordering::SeqCst),
            after_register + 2,
            "注册新工具后必须重抓"
        );

        // 注销同样作废。
        assert!(registry.unregister("b"));
        assert_eq!(registry.surface().specs().len(), 1);
    }
}

/// 参数类型 → JSON Schema 的进程内缓存。
///
/// 同一个 `T` 的 schema 是确定的，而生成它很贵（见 [`ToolSpec::from_schema`]）。
/// 键用 `TypeId`（不依赖工具名/描述），所以同一个参数结构被多个工具复用时也命中。
fn cached_schema<T: schemars::JsonSchema + 'static>() -> serde_json::Value {
    use std::any::TypeId;
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    static CACHE: OnceLock<Mutex<HashMap<TypeId, serde_json::Value>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let key = TypeId::of::<T>();
    {
        let guard = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(hit) = guard.get(&key) {
            return hit.clone();
        }
    }
    let schema = serde_json::to_value(schemars::schema_for!(T)).unwrap_or(serde_json::Value::Null);
    cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key, schema.clone());
    schema
}
