//! 多 agent 协作工具：`spawn_agent` / `send_message` / `update_agent` /
//! `resume_agent` / `wait_agent` / `read_agent_report` / `close_agent`（issue #190）。
//!
//! 参数形状对齐 Codex（`core/src/tools/handlers/multi_agents*/`）：
//! - `spawn_agent { message, agent_type?, fork_context? }` → `{ agent_id }`
//! - `send_message { target, message }` —— 追加对话
//! - `update_agent { target, goal?, constraints? }` —— 改任务契约（在跑 → steer）
//! - `resume_agent { target }` —— 从断点续跑
//! - `wait_agent { target, timeout_ms? }` → `{ message, timed_out, report? }`
//! - `read_agent_report { target }` —— 读结构化报告
//! - `close_agent { target }`
//!
//! 与 Codex 的差异（刻意）：我们不暴露 `model` / `reasoning_effort` / `service_tier` 覆盖，
//! 这些由角色（role）决定，避免模型在运行时把自己换成更贵的模型。
//!
//! ## `update` 与 `send` 为什么要分开（issue #190 第 2 条）
//!
//! 两者的**语义**不同，混成一个会让模型永远只会"再补一句话"：
//! - `send_message` = 追加对话：给子代理加一句上下文，它按自己的理解继续；
//! - `update_agent` = 改任务契约：目标 / 约束变了 —— 在跑就 steer 进当前回合，
//!   已经结束就落进断点，等下一次 `resume_agent` 带着新契约起跑。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use roostbot_agent::subagent::{
    ParentScope, SubAgentDirective, SubAgentError, SubAgentHub, SubAgentSpec, WaitOutcome,
};
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolSpec};
use roostbot_core::TurnId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

fn to_tool_error(err: SubAgentError) -> ToolError {
    match err {
        SubAgentError::Unknown(id) => ToolError::InvalidArgs(format!("未知的子代理: {id}")),
        // 「已结束」是正常竞态，回给模型让它决定，不必让回合失败。
        SubAgentError::Finished(id) => ToolError::Refused(format!("子代理已结束: {id}")),
        // 「仍在跑」同理：先 wait，或用 update 的 steer 语义。
        SubAgentError::Running(id) => ToolError::Refused(format!("子代理仍在运行: {id}")),
        SubAgentError::Spawn(reason) | SubAgentError::Transport(reason) => {
            ToolError::Failed(reason)
        }
        // 上限是正常拒绝：模型应当缩小任务或等已有子代理结束，而不是让回合失败。
        SubAgentError::Limit { limit } => {
            ToolError::Refused(format!("子代理并发已达上限（limit={limit}）"))
        }
        SubAgentError::Depth { max_depth } => {
            ToolError::Refused(format!("子代理递归深度已达上限（max_depth={max_depth}）"))
        }
    }
}

// ---------------------------------------------------------------- spawn_agent

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct SpawnAgentArgs {
    /// 交给子代理的任务描述。写清目标、边界与完成标准。
    pub message: String,
    /// 角色名。省略则用默认角色。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    /// 是否把当前线程的历史一起带过去。默认 false（上下文干净、成本低）。
    #[serde(default)]
    pub fork_context: bool,
}

#[derive(Debug)]
pub struct SpawnAgent {
    hub: Arc<SubAgentHub>,
    /// 可用角色清单（一行文字，空 = 不写）。由宿主传入，见
    /// `with_subagent_tools_and_roles` 的文档。
    roles: String,
}

impl SpawnAgent {
    #[must_use]
    pub fn new(hub: Arc<SubAgentHub>) -> Self {
        Self {
            hub,
            roles: String::new(),
        }
    }

    /// 带上可用角色清单（出现在工具描述里，模型据此选 `agent_type`）。
    #[must_use]
    pub fn with_roles(hub: Arc<SubAgentHub>, roles: impl Into<String>) -> Self {
        Self {
            hub,
            roles: roles.into(),
        }
    }
}

#[async_trait]
impl Tool for SpawnAgent {
    fn spec(&self) -> ToolSpec {
        let mut description =
            String::from("派生一个子代理去并行处理任务。返回 agent_id，之后用它 send/wait/close。");
        if !self.roles.trim().is_empty() {
            description.push_str("\n\n可用角色（agent_type）：");
            description.push_str(self.roles.trim());
        }
        ToolSpec::from_schema::<SpawnAgentArgs>("spawn_agent", description)
    }

    /// 会改 hub（登记新 agent）：串行，避免同批调用与 wait/close 乱序。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: SpawnAgentArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        if parsed.message.trim().is_empty() {
            return Err(ToolError::InvalidArgs("message 不能为空".to_owned()));
        }

        let mut spec = SubAgentSpec::new(parsed.message)
            .with_fork_context(parsed.fork_context)
            // issue #306：卡片要挂回父会话里这张 `spawn_agent` 工具卡上。
            .with_tool_call_id(ctx.call_id.clone());
        if let Some(role) = parsed.agent_type {
            spec = spec.with_role(role);
        }

        let parent = ParentScope {
            thread_id: ctx.thread_id,
            // 工具层拿到的就是当前回合；TurnId 与 RunId 一一对应（见 runs 表）。
            turn_id: TurnId::from_uuid(ctx.run_id.as_uuid()),
        };
        let handle = self.hub.spawn(parent, spec).await.map_err(to_tool_error)?;

        Ok(ToolOutput {
            content: json!({
                "agent_id": handle.id,
                "thread_id": handle.thread_id,
                "status": "running",
            })
            .to_string(),
            preview: format!("已派生 {}", handle.id),
            events: Vec::new(),
            // issue #306（刷新恢复）：这是**结构化**关联，前端刷新后靠
            // `artifact.task_id` 把持久化的 tool_result 与 `task:sa-xxx` 卡片
            // 重新对上；`content` 里的 agent_id 不进 ToolResult item。
            artifact: Some(json!({
                "task_id": handle.id,
                "action": "spawned",
            })),
        })
    }
}

// --------------------------------------------------------------- send_message

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct SendMessageArgs {
    /// spawn_agent 返回的 agent_id。
    pub target: String,
    /// 追加给子代理的消息。
    pub message: String,
}

#[derive(Debug)]
pub struct SendMessage {
    hub: Arc<SubAgentHub>,
}

impl SendMessage {
    #[must_use]
    pub fn new(hub: Arc<SubAgentHub>) -> Self {
        Self { hub }
    }
}

#[async_trait]
impl Tool for SendMessage {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<SendMessageArgs>("send_message", "给一个正在跑的子代理追加消息。")
    }

    /// 会改 hub（投递到子代理的输入队列）：串行，保持模型给出的先后顺序。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: SendMessageArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        if parsed.message.trim().is_empty() {
            return Err(ToolError::InvalidArgs("message 不能为空".to_owned()));
        }
        self.hub
            .send(&parsed.target, parsed.message)
            .await
            .map_err(to_tool_error)?;
        Ok(ToolOutput::text("sent"))
    }
}

// --------------------------------------------------------------- update_agent

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct UpdateAgentArgs {
    /// spawn_agent 返回的 agent_id。
    pub target: String,
    /// 新目标。省略 = 不改目标。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// 新约束（一行一条）。省略 = 不改约束。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<String>,
}

/// `update_agent`：改子代理的**任务契约**（issue #190 第 2 条）。
///
/// 与 `send_message` 的分工见模块文档：`send` 是追加对话，`update` 是改目标/约束。
#[derive(Debug)]
pub struct UpdateAgent {
    hub: Arc<SubAgentHub>,
}

impl UpdateAgent {
    #[must_use]
    pub fn new(hub: Arc<SubAgentHub>) -> Self {
        Self { hub }
    }
}

#[async_trait]
impl Tool for UpdateAgent {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<UpdateAgentArgs>(
            "update_agent",
            "改子代理的任务契约（目标 / 约束）。子代理还在跑就 steer 进当前回合；已结束就记下来，之后 resume_agent 时生效。只加一句话用 send_message。",
        )
    }

    /// 会改 hub（steer 进子代理的收件箱）：串行，保持先后顺序。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: UpdateAgentArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let directive = SubAgentDirective {
            goal: parsed
                .goal
                .map(|goal| goal.trim().to_owned())
                .filter(|goal| !goal.is_empty()),
            constraints: parsed
                .constraints
                .into_iter()
                .map(|line| line.trim().to_owned())
                .filter(|line| !line.is_empty())
                .collect(),
        };
        if directive.is_empty() {
            return Err(ToolError::InvalidArgs(
                "goal 与 constraints 至少给一个".to_owned(),
            ));
        }
        self.hub
            .update(&parsed.target, directive)
            .await
            .map_err(to_tool_error)?;
        Ok(ToolOutput::text("updated"))
    }
}

// --------------------------------------------------------------- resume_agent

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ResumeAgentArgs {
    /// spawn_agent 返回的 agent_id。
    pub target: String,
}

/// `resume_agent`：从断点续跑一个**已结束**的子代理（issue #190 第 1 条）。
#[derive(Debug)]
pub struct ResumeAgent {
    hub: Arc<SubAgentHub>,
}

impl ResumeAgent {
    #[must_use]
    pub fn new(hub: Arc<SubAgentHub>) -> Self {
        Self { hub }
    }
}

#[async_trait]
impl Tool for ResumeAgent {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ResumeAgentArgs>(
            "resume_agent",
            "让一个已结束的子代理接着上次的工作继续（它记得上次的结论、产物与目标）。仍在跑的子代理会拒绝。",
        )
    }

    /// 会改 hub（登记新回合）：串行，避免同批 wait/close 打到旧回合。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: ResumeAgentArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let handle = self
            .hub
            .resume(&parsed.target)
            .await
            .map_err(to_tool_error)?;
        Ok(ToolOutput {
            content: json!({
                "agent_id": handle.id,
                "thread_id": handle.thread_id.to_string(),
                "status": "running",
            })
            .to_string(),
            preview: format!("已续跑 {}", handle.id),
            events: Vec::new(),
            artifact: None,
        })
    }
}

// --------------------------------------------------------- read_agent_report

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ReadAgentReportArgs {
    /// spawn_agent 返回的 agent_id。
    pub target: String,
}

/// `read_agent_report`：读子代理的**结构化**结案报告（issue #190 第 3 条）。
///
/// `wait_agent` 已经会把报告带回来一次；这个是"再读一次"的入口（父代理过了几轮
/// 才决定要不要复核时用）。
#[derive(Debug)]
pub struct ReadAgentReport {
    hub: Arc<SubAgentHub>,
}

impl ReadAgentReport {
    #[must_use]
    pub fn new(hub: Arc<SubAgentHub>) -> Self {
        Self { hub }
    }
}

#[async_trait]
impl Tool for ReadAgentReport {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ReadAgentReportArgs>(
            "read_agent_report",
            "读子代理的结构化结案报告（summary / artifacts / findings / status）。没汇报过时返回空。",
        )
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: ReadAgentReportArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let report = self
            .hub
            .report(&parsed.target)
            .await
            .map_err(to_tool_error)?;
        match report {
            Some(report) => Ok(ToolOutput {
                content: serde_json::to_string(&report).unwrap_or_else(|_| "{}".to_owned()),
                preview: report.summary.clone(),
                events: Vec::new(),
                artifact: None,
            }),
            None => Ok(ToolOutput::text("（还没有汇报过）")),
        }
    }
}

// ---------------------------------------------------------------- wait_agent

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct WaitAgentArgs {
    /// spawn_agent 返回的 agent_id。
    pub target: String,
    /// 最多等多久（毫秒）。省略表示用默认值（120 秒）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// `wait_agent` 的工具名（park 中间件与工具实现共用同一个字面量）。
pub const WAIT_AGENT_TOOL: &str = "wait_agent";

/// 默认等待上限（毫秒）。工具省略 `timeout_ms` 时用它；park 的 deadline 同源。
pub const DEFAULT_WAIT_MS: u64 = 120_000;

#[derive(Debug)]
pub struct WaitAgent {
    hub: Arc<SubAgentHub>,
}

impl WaitAgent {
    #[must_use]
    pub fn new(hub: Arc<SubAgentHub>) -> Self {
        Self { hub }
    }
}

#[async_trait]
impl Tool for WaitAgent {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<WaitAgentArgs>(
            "wait_agent",
            "等子代理结束（或超时）。超时不代表失败，可以稍后再等。",
        )
    }

    /// 等待本身不改 hub，但同批里 `spawn_agent → wait_agent` 的顺序有语义：
    /// 若 wait 并发抢在前面执行，会变成"未知子代理"。所以也走写锁。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: WaitAgentArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let timeout = Duration::from_millis(parsed.timeout_ms.unwrap_or(DEFAULT_WAIT_MS));

        let outcome = self
            .hub
            .wait(&parsed.target, Some(timeout))
            .await
            .map_err(to_tool_error)?;

        let (message, timed_out) = match outcome {
            WaitOutcome::Completed { summary } => (summary, false),
            WaitOutcome::Failed { error } => (error, false),
            WaitOutcome::TimedOut => ("子代理仍在运行".to_owned(), true),
        };
        // 收口时顺带把**结构化**报告带回来（issue #190 第 3 条）：父代理拿到的是
        // `{summary, artifacts, findings, status}`，不是一整段 transcript。
        // 读不到（从没汇报过 / 存储抖动）就不带这个字段，不让等待本身失败。
        let report = if timed_out {
            None
        } else {
            self.hub.report(&parsed.target).await.ok().flatten()
        };
        let mut content = json!({ "message": message, "timed_out": timed_out });
        if let Some(report) = report {
            content["report"] = serde_json::to_value(report).unwrap_or(serde_json::Value::Null);
        }
        Ok(ToolOutput {
            content: content.to_string(),
            preview: message,
            events: Vec::new(),
            artifact: None,
        })
    }
}

// --------------------------------------------------------------- close_agent

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct CloseAgentArgs {
    /// spawn_agent 返回的 agent_id。
    pub target: String,
}

#[derive(Debug)]
pub struct CloseAgent {
    hub: Arc<SubAgentHub>,
}

impl CloseAgent {
    #[must_use]
    pub fn new(hub: Arc<SubAgentHub>) -> Self {
        Self { hub }
    }
}

#[async_trait]
impl Tool for CloseAgent {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<CloseAgentArgs>("close_agent", "停止一个子代理并释放它占用的资源。")
    }

    /// 会改 hub（注销 agent）：串行，避免与同批的 send/wait 竞争。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: CloseAgentArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        self.hub
            .close(&parsed.target)
            .await
            .map_err(to_tool_error)?;
        Ok(ToolOutput::text("closed"))
    }
}

/// 协作工具，注册顺序即提示词里的顺序。
///
/// 顺序按"起 → 追加 → 改契约 → 续跑 → 等 → 读报告 → 停"排：模型从上往下读，
/// 正好是它做事的顺序。
#[must_use]
pub fn subagent_tools(hub: Arc<SubAgentHub>) -> Vec<Arc<dyn Tool>> {
    subagent_tools_with_roles(hub, "")
}

/// 同 [`subagent_tools`]，但把可用角色清单写进 `spawn_agent` 的描述。
#[must_use]
pub fn subagent_tools_with_roles(hub: Arc<SubAgentHub>, roles: &str) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(SpawnAgent::with_roles(Arc::clone(&hub), roles)),
        Arc::new(SendMessage::new(Arc::clone(&hub))),
        Arc::new(UpdateAgent::new(Arc::clone(&hub))),
        Arc::new(ResumeAgent::new(Arc::clone(&hub))),
        Arc::new(WaitAgent::new(Arc::clone(&hub))),
        Arc::new(ReadAgentReport::new(Arc::clone(&hub))),
        Arc::new(CloseAgent::new(hub)),
    ]
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use roostbot_agent::subagent::{SubAgentHandle, SubAgentSpawner};
    use roostbot_agent::tool::Tool;
    use roostbot_core::{RunId, ThreadId};

    use super::*;

    #[derive(Debug, Default)]
    struct FakeSpawner {
        spawned: AtomicUsize,
        closed: AtomicUsize,
        sent: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl SubAgentSpawner for FakeSpawner {
        async fn spawn(
            &self,
            parent: ParentScope,
            spec: SubAgentSpec,
        ) -> Result<SubAgentHandle, SubAgentError> {
            self.spawned.fetch_add(1, Ordering::SeqCst);
            Ok(SubAgentHandle {
                id: "sa-00000001".to_owned(),
                thread_id: ThreadId::now(),
                run_id: RunId::now(),
                parent_thread_id: parent.thread_id,
                parent_turn_id: parent.turn_id,
                role: spec.role,
            })
        }

        async fn send(
            &self,
            _handle: &SubAgentHandle,
            message: String,
        ) -> Result<(), SubAgentError> {
            self.sent.lock().unwrap().push(message);
            Ok(())
        }

        async fn wait(
            &self,
            _handle: &SubAgentHandle,
            _timeout: Option<Duration>,
        ) -> Result<WaitOutcome, SubAgentError> {
            Ok(WaitOutcome::Completed {
                summary: "已找到 3 处调用点".to_owned(),
            })
        }

        async fn close(&self, _handle: &SubAgentHandle) -> Result<(), SubAgentError> {
            self.closed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn result(&self, _handle: &SubAgentHandle) -> Result<WaitOutcome, SubAgentError> {
            Ok(WaitOutcome::Completed {
                summary: "已找到 3 处调用点".to_owned(),
            })
        }

        async fn list(
            &self,
            _parent_thread_id: ThreadId,
        ) -> Result<Vec<SubAgentHandle>, SubAgentError> {
            Ok(Vec::new())
        }
    }

    fn ctx() -> ToolCtx {
        ToolCtx {
            thread_id: ThreadId::now(),
            run_id: RunId::now(),
            call_id: "c1".to_owned(),
            turn_id: None,
            preapproved: false,
        }
    }

    #[tokio::test]
    async fn spawn_then_send_then_wait() {
        let spawner = Arc::new(FakeSpawner::default());
        let hub = Arc::new(SubAgentHub::new(spawner.clone()));
        let ctx = ctx();

        let spawn = SpawnAgent::new(Arc::clone(&hub));
        let out = spawn
            .call(
                &ctx,
                serde_json::json!({"message": "找出所有调用点", "agent_type": "research"}),
            )
            .await
            .expect("spawn 应成功");
        let parsed: serde_json::Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(parsed["agent_id"], "sa-00000001");
        // issue #306：结构化关联字段（刷新后前端靠它把 tool_result 与卡片对上）。
        assert_eq!(
            out.artifact,
            Some(serde_json::json!({"task_id": "sa-00000001", "action": "spawned"}))
        );
        assert_eq!(spawner.spawned.load(Ordering::SeqCst), 1);

        SendMessage::new(Arc::clone(&hub))
            .call(
                &ctx,
                serde_json::json!({"target": "sa-00000001", "message": "再看一眼测试"}),
            )
            .await
            .expect("send 应成功");
        assert_eq!(spawner.sent.lock().unwrap().len(), 1);

        let waited = WaitAgent::new(Arc::clone(&hub))
            .call(
                &ctx,
                serde_json::json!({"target": "sa-00000001", "timeout_ms": 500}),
            )
            .await
            .expect("wait 应成功");
        let body: serde_json::Value = serde_json::from_str(&waited.content).unwrap();
        assert_eq!(body["timed_out"], false);

        CloseAgent::new(hub)
            .call(&ctx, serde_json::json!({"target": "sa-00000001"}))
            .await
            .expect("close 应成功");
        assert_eq!(spawner.closed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn spawn_rejects_empty_message() {
        let hub = Arc::new(SubAgentHub::new(Arc::new(FakeSpawner::default())));
        let err = SpawnAgent::new(hub)
            .call(&ctx(), serde_json::json!({"message": "  "}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }

    #[tokio::test]
    async fn wait_without_target_is_invalid() {
        let hub = Arc::new(SubAgentHub::new(Arc::new(FakeSpawner::default())));
        let err = WaitAgent::new(hub)
            .call(&ctx(), serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }

    #[test]
    fn tools_have_distinct_names() {
        let hub = Arc::new(SubAgentHub::new(Arc::new(FakeSpawner::default())));
        let names: Vec<String> = subagent_tools(hub).iter().map(|t| t.spec().name).collect();
        // issue #190：resume / update / 报告读取是三个**独立**能力，各自一个工具
        // （update 与 send 的语义不同，见模块文档）。
        assert_eq!(
            names,
            [
                "spawn_agent",
                "send_message",
                "update_agent",
                "resume_agent",
                "wait_agent",
                "read_agent_report",
                "close_agent",
            ]
        );
    }
}
