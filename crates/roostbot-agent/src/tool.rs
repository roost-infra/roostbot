//! 工具协议。
//!
//! 两种工具共用一套接口：
//! - **本地工具**：直接在服务端执行（memory 读写、行情查询…）；
//! - **沙箱工具**：把调用转成沙箱里的一次执行（PTC 模式），实现细节在 provider 层。

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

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
    pub fn from_schema<T: schemars::JsonSchema>(
        name: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        let schema = schemars::schema_for!(T);
        Self {
            name: name.into(),
            description: description.into(),
            parameters: serde_json::to_value(schema).unwrap_or(serde_json::Value::Null),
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

    /// 能否与其他工具调用**并发**执行。
    ///
    /// 默认 `true`：大多数工具是只读的（读文件、查行情、搜索），并发没有副作用。
    /// 有共享可变状态、或要求"同回合按调用顺序执行"的工具必须返回 `false`——
    /// 引擎会把它放进写锁，既串行、又与并发批互斥。
    fn supports_parallel(&self) -> bool {
        true
    }

    /// 工具调用是否**必须**经过人工审批。
    ///
    /// 默认 `false`：内置工具的危险动作由 `ApprovalGate` 的守卫前缀（配置）判定。
    /// 插件工具按清单里的高危权限（`fs:write` / `exec` …）返回 `true`——
    /// 让"权限 → 审批"的判定跟着工具自己走，中间件不必背下插件名清单。
    fn requires_approval(&self) -> bool {
        false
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
    }

    /// 注销；返回是否真的移除了。
    pub fn unregister(&self, name: &str) -> bool {
        self.write_tools().remove(name).is_some()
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
    #[must_use]
    pub fn surface(&self) -> ToolSurface {
        ToolSurface::capture(self)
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
        let action_kind = tools
            .iter()
            .map(|(name, tool)| (name.clone(), tool.action_kind()))
            .collect();
        Self {
            specs,
            tools,
            parallel,
            approval,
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
        self.parallel.get(name).copied().unwrap_or(false)
    }

    /// 本步该工具是否**必须**审批（工具自己声明的，见 [`Tool::requires_approval`]）。
    ///
    /// 未知工具按"不需要"处理：查不到的工具根本不在本步工具面里，
    /// 真正执行前会先因"不在工具面"报错。`ApprovalGate` 把它与守卫前缀**取或**。
    #[must_use]
    pub fn requires_approval(&self, name: &str) -> bool {
        self.approval.get(name).copied().unwrap_or(false)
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
}
