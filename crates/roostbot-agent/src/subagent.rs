//! 子代理：模型、生命周期与协作协议。
//!
//! 设计取自 Codex 的多 agent 模型（`codex-rs/core/src/agent/`、
//! `core/src/tools/handlers/multi_agents/`）：
//!
//! - **一个 agent 就是一个 thread**，子代理是从父 thread 派生出来的另一个 thread，
//!   有自己的 run、自己的事件 lane（`Lane::Task`），而不是父回合里的一段内联逻辑；
//! - 协作只有四个动作：`spawn` / `send` / `wait` / `close`，对应四个工具；
//! - 角色（role）在 spawn 时确定，影响提示词、工具面与模型，之后不可变。
//!
//! 这一层只定义协议；真正跑引擎的实现放在 `roostbot-runtime`（待建），
//! 工具实现放在 `roostbot-tools`。这样循环 crate 不认识数据库、也不认识 HTTP。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use roostbot_core::{BotId, RunId, SubAgentCheckpoint, SubAgentReport, ThreadId, TurnId};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubAgentSpec {
    /// 交给子代理的第一条任务描述。
    pub task: String,
    /// 角色名（对应提示词 / 工具面 / 模型的预设）。`None` 用默认角色。
    pub role: Option<String>,
    /// 是否把父线程的历史一起带过去。
    ///
    /// Codex 的语义：`fork_context: true` 时子代理继承父会话的 rollout；
    /// 否则只拿到 `task` 这一条消息，上下文干净、成本低。
    pub fork_context: bool,
    /// 以哪个**持久身份**跑（`None` = 继承父线程的 `bot_id`）。
    ///
    /// 交棒（`delegate_to_analyst`）要的是「以目标分析师的身份起一条子线程」，
    /// 而不是「用父线程的身份」：模型、工具面、审批档、记忆范围都挂在身份上
    /// （见 `bot_resolver`），所以身份必须随 spec 一起传进去，由 spawner 落到
    /// `threads.bot_id` 上。
    pub bot_id: Option<BotId>,
    /// 触发这次 spawn 的模型工具调用 id（issue #306 的 `subagent_started` 帧）。
    ///
    /// 前端用它把子代理卡片挂到父会话里那张 `spawn_agent` 工具卡上。非工具路径
    /// （交棒 / workflow）留空；空串在线上就是"没有可对齐的调用"。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tool_call_id: String,
}

impl SubAgentSpec {
    #[must_use]
    pub fn new(task: impl Into<String>) -> Self {
        Self {
            task: task.into(),
            role: None,
            fork_context: false,
            bot_id: None,
            tool_call_id: String::new(),
        }
    }

    #[must_use]
    pub fn with_role(mut self, role: impl Into<String>) -> Self {
        self.role = Some(role.into());
        self
    }

    #[must_use]
    pub const fn with_fork_context(mut self, fork: bool) -> Self {
        self.fork_context = fork;
        self
    }

    /// 指定子代理的身份（省略 = 继承父线程）。
    #[must_use]
    pub const fn with_bot_id(mut self, bot_id: BotId) -> Self {
        self.bot_id = Some(bot_id);
        self
    }

    /// 记下触发这次 spawn 的工具调用 id（前端按它对齐卡片，issue #306）。
    #[must_use]
    pub fn with_tool_call_id(mut self, tool_call_id: impl Into<String>) -> Self {
        self.tool_call_id = tool_call_id.into();
        self
    }
}

/// 子代理的稳定标识。`id` 是给模型和工具用的短 id（不暴露 UUID 细节）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubAgentHandle {
    pub id: String,
    pub thread_id: ThreadId,
    pub run_id: RunId,
    pub parent_thread_id: ThreadId,
    pub parent_turn_id: TurnId,
    pub role: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitOutcome {
    /// 子代理结束并给出结论。
    Completed { summary: String },
    /// 子代理失败。
    Failed { error: String },
    /// 等超时了，子代理还在跑。
    TimedOut,
}

#[derive(Debug, Error)]
pub enum SubAgentError {
    #[error("未知的子代理: {0}")]
    Unknown(String),
    #[error("子代理已结束，不能再收消息: {0}")]
    Finished(String),
    #[error("启动子代理失败: {0}")]
    Spawn(String),
    #[error("子代理通信失败: {0}")]
    Transport(String),
    /// 同一父线程的在跑子代理已达上限（`limit` 同时回给模型和 HTTP 面）。
    #[error("子代理并发已达上限（limit={limit}）")]
    Limit { limit: usize },
    /// 递归深度超限：子代理**不能再派生**超过 `max_depth` 层。
    #[error("子代理递归深度已达上限（max_depth={max_depth}）")]
    Depth { max_depth: u32 },
    /// 子代理**还在跑**：不能再起一个回合（`resume` / `update` 的撞墙情形）。
    #[error("子代理仍在运行: {0}")]
    Running(String),
}

/// 一次 `update`：改目标与约束（issue #190 的第 2 条）。
///
/// 与 `send` 的分工是刻意的：
/// - `send` = **追加对话**（给子代理加一句话，它自己决定怎么理解）；
/// - `update` = **改任务契约**（目标 / 约束）。子代理还在跑 → steer 进当前回合；
///   已经结束 → 落进断点，下一次 `resume` 带着新契约起跑。
///
/// 两个字段都可省：只改目标的调用方不该被迫重述一遍约束。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubAgentDirective {
    /// 新目标（`None` = 不改）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// 新约束（一行一条）。空 = 不改约束。
    ///
    /// 用"空 = 不改"而不是 `Option<Vec<String>>`：调用方要么带着约束来，要么
    /// 不提它；"把约束清空"这种意图在工具面没有表达需求，多一个 `Option` 只会
    /// 让三个实现各判一次。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub constraints: Vec<String>,
}

impl SubAgentDirective {
    /// 只有目标。
    #[must_use]
    pub fn goal(goal: impl Into<String>) -> Self {
        Self {
            goal: Some(goal.into()),
            constraints: Vec::new(),
        }
    }

    /// 什么都没改（`update` 的空调用应当被拒绝，不是静默 no-op）。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.goal.is_none() && self.constraints.is_empty()
    }

    /// 渲染成给子代理看的一段文字（steer 的正文 / `resume` 的提示块）。
    #[must_use]
    pub fn render(&self) -> String {
        let mut text = String::new();
        if let Some(goal) = self.goal.as_deref().map(str::trim)
            && !goal.is_empty()
        {
            text.push_str("目标：");
            text.push_str(goal);
            text.push('\n');
        }
        if !self.constraints.is_empty() {
            text.push_str("约束：");
            for constraint in &self.constraints {
                let constraint = constraint.trim();
                if constraint.is_empty() {
                    continue;
                }
                text.push_str("\n- ");
                text.push_str(constraint);
            }
            text.push('\n');
        }
        text
    }
}

/// 谁来真正跑子代理。由 runtime 实现（引擎 + 数据库 + 事件转发）。
#[async_trait]
pub trait SubAgentSpawner: Send + Sync + std::fmt::Debug {
    async fn spawn(
        &self,
        parent: ParentScope,
        spec: SubAgentSpec,
    ) -> Result<SubAgentHandle, SubAgentError>;

    async fn send(&self, handle: &SubAgentHandle, message: String) -> Result<(), SubAgentError>;

    async fn wait(
        &self,
        handle: &SubAgentHandle,
        timeout: Option<Duration>,
    ) -> Result<WaitOutcome, SubAgentError>;

    /// 请求停止。已结束视为成功（幂等）。
    async fn close(&self, handle: &SubAgentHandle) -> Result<(), SubAgentError>;

    /// 取最终回复。仍在跑时返回 [`WaitOutcome::TimedOut`]（不阻塞）。
    ///
    /// 没有默认实现是刻意的：真实实现必须能回答"现在的结果是什么"，
    /// 否则 `GET /subagents/{name}` 之类只能编一个答案。
    async fn result(&self, handle: &SubAgentHandle) -> Result<WaitOutcome, SubAgentError>;

    /// 该父线程派生的全部子代理（按创建时间排序）。
    async fn list(&self, parent_thread_id: ThreadId) -> Result<Vec<SubAgentHandle>, SubAgentError>;

    /// **续跑**：从断点继续一个已结束的子代理（issue #190）。
    ///
    /// 与 `send` 的区别是语义而不是实现：`send` 追加一句对话；`resume` 恢复
    /// **上次的工作现场**（目标、约束、产物、结论）再继续。子代理的历史本来
    /// 就在它自己的 thread items 里（ADR 0006 / 0008），所以"恢复上下文"不需要
    /// 复制 messages——断点记的水位与产物就是"上次到哪儿"。
    ///
    /// 仍在跑 → [`SubAgentError::Running`]；已结束但什么都没记 →
    /// [`SubAgentError::Finished`]。
    async fn resume(&self, handle: &SubAgentHandle) -> Result<SubAgentHandle, SubAgentError> {
        let _ = handle;
        Err(SubAgentError::Transport(
            "这个运行层不支持 resume".to_owned(),
        ))
    }

    /// **改任务契约**：目标 / 约束（issue #190 的第 2 条）。
    ///
    /// 在跑 → steer 进当前回合（下一个步骤边界生效）；已结束 → 落进断点，
    /// 交给下一次 `resume`。
    async fn update(
        &self,
        handle: &SubAgentHandle,
        directive: SubAgentDirective,
    ) -> Result<(), SubAgentError> {
        let _ = (handle, directive);
        Err(SubAgentError::Transport(
            "这个运行层不支持 update".to_owned(),
        ))
    }

    /// 读结构化报告（issue #190 的第 3 条）。没写过 → `None`。
    async fn report(
        &self,
        handle: &SubAgentHandle,
    ) -> Result<Option<SubAgentReport>, SubAgentError> {
        let _ = handle;
        Ok(None)
    }

    /// 读断点（`GET /subagents/{name}` 的面板字段 + `resume` 的前置检查）。
    async fn checkpoint(
        &self,
        handle: &SubAgentHandle,
    ) -> Result<Option<SubAgentCheckpoint>, SubAgentError> {
        let _ = handle;
        Ok(None)
    }
}

/// 发起 spawn 的上下文：工具只知道自己所在的线程/回合。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParentScope {
    pub thread_id: ThreadId,
    pub turn_id: TurnId,
}

/// 子代理登记表：把模型给的短 id 映射到真实 handle。
///
/// Codex 把这张表放在 `AgentRegistry` 里（`core/src/agent/registry.rs`）；
/// 我们的规模还不需要单独的 registry crate，先和协议放一起。
#[derive(Debug)]
pub struct SubAgentHub {
    spawner: Arc<dyn SubAgentSpawner>,
    agents: Mutex<BTreeMap<String, SubAgentHandle>>,
}

impl SubAgentHub {
    #[must_use]
    pub fn new(spawner: Arc<dyn SubAgentSpawner>) -> Self {
        Self {
            spawner,
            agents: Mutex::new(BTreeMap::new()),
        }
    }

    /// 登记 `SubAgentHub` 自己。供测试与 runtime 注入。
    #[must_use]
    pub fn with_agents(spawner: Arc<dyn SubAgentSpawner>) -> Self {
        Self::new(spawner)
    }

    pub async fn spawn(
        &self,
        parent: ParentScope,
        spec: SubAgentSpec,
    ) -> Result<SubAgentHandle, SubAgentError> {
        let handle = self.spawner.spawn(parent, spec).await?;
        self.agents
            .lock()
            .expect("登记表锁未被毒化")
            .insert(handle.id.clone(), handle.clone());
        Ok(handle)
    }

    /// 把持久层里已登记的子代理补回本回合的 hub。
    ///
    /// hub 是每回合新建的内存表；跨回合 `read_agent_report` / `wait_agent` 不能
    /// 只看这张表，否则上一回合 spawn 的子代理会在下一回合变成 Unknown。
    pub fn register_handle(&self, handle: SubAgentHandle) {
        self.agents
            .lock()
            .expect("登记表锁未被毒化")
            .insert(handle.id.clone(), handle);
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<SubAgentHandle> {
        self.agents
            .lock()
            .expect("登记表锁未被毒化")
            .get(id)
            .cloned()
    }

    /// 当前登记的子代理（按 id 排序，输出稳定）。
    #[must_use]
    pub fn list(&self) -> Vec<SubAgentHandle> {
        self.agents
            .lock()
            .expect("登记表锁未被毒化")
            .values()
            .cloned()
            .collect()
    }

    pub async fn send(&self, id: &str, message: String) -> Result<(), SubAgentError> {
        let handle = self
            .get(id)
            .ok_or_else(|| SubAgentError::Unknown(id.to_owned()))?;
        self.spawner.send(&handle, message).await
    }

    pub async fn wait(
        &self,
        id: &str,
        timeout: Option<Duration>,
    ) -> Result<WaitOutcome, SubAgentError> {
        let handle = self
            .get(id)
            .ok_or_else(|| SubAgentError::Unknown(id.to_owned()))?;
        self.spawner.wait(&handle, timeout).await
    }

    pub async fn close(&self, id: &str) -> Result<(), SubAgentError> {
        let handle = self
            .get(id)
            .ok_or_else(|| SubAgentError::Unknown(id.to_owned()))?;
        self.spawner.close(&handle).await
    }

    /// 续跑：把子代理从断点接着跑起来。
    ///
    /// 登记表里换一份新 handle（run/turn 都变了），这样同一进程里的后续
    /// `wait` / `close` 打在**新的**回合上，而不是已经收口的旧回合。
    pub async fn resume(&self, id: &str) -> Result<SubAgentHandle, SubAgentError> {
        let handle = self
            .get(id)
            .ok_or_else(|| SubAgentError::Unknown(id.to_owned()))?;
        let resumed = self.spawner.resume(&handle).await?;
        self.agents
            .lock()
            .expect("登记表锁未被毒化")
            .insert(resumed.id.clone(), resumed.clone());
        Ok(resumed)
    }

    /// 改目标 / 约束。
    pub async fn update(
        &self,
        id: &str,
        directive: SubAgentDirective,
    ) -> Result<(), SubAgentError> {
        let handle = self
            .get(id)
            .ok_or_else(|| SubAgentError::Unknown(id.to_owned()))?;
        self.spawner.update(&handle, directive).await
    }

    /// 读结构化报告（父代理据此决定要不要自己复核）。
    pub async fn report(&self, id: &str) -> Result<Option<SubAgentReport>, SubAgentError> {
        let handle = self
            .get(id)
            .ok_or_else(|| SubAgentError::Unknown(id.to_owned()))?;
        self.spawner.report(&handle).await
    }

    /// 读断点（水位 / 产物 / 目标约束）。
    pub async fn checkpoint(&self, id: &str) -> Result<Option<SubAgentCheckpoint>, SubAgentError> {
        let handle = self
            .get(id)
            .ok_or_else(|| SubAgentError::Unknown(id.to_owned()))?;
        self.spawner.checkpoint(&handle).await
    }

    /// 生成给模型的短 id：`sa-<8 hex>`。短、可读、无歧义。
    ///
    /// 取 UUIDv7 的**尾部**：前 48 位是毫秒时间戳，同一毫秒内生成的 id 前缀相同，
    /// 只有尾部是随机的。取前缀会让并发 spawn 撞 id。
    #[must_use]
    pub fn next_id() -> String {
        let raw = Uuid::now_v7().simple().to_string();
        format!("sa-{}", &raw[raw.len() - 8..])
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[derive(Debug, Default)]
    struct FakeSpawner {
        spawned: AtomicUsize,
        sent: Mutex<Vec<String>>,
        closed: AtomicUsize,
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
                id: SubAgentHub::next_id(),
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
            self.sent.lock().expect("锁未被毒化").push(message);
            Ok(())
        }

        async fn wait(
            &self,
            _handle: &SubAgentHandle,
            _timeout: Option<Duration>,
        ) -> Result<WaitOutcome, SubAgentError> {
            Ok(WaitOutcome::Completed {
                summary: "done".to_owned(),
            })
        }

        async fn close(&self, _handle: &SubAgentHandle) -> Result<(), SubAgentError> {
            self.closed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn result(&self, _handle: &SubAgentHandle) -> Result<WaitOutcome, SubAgentError> {
            Ok(WaitOutcome::Completed {
                summary: "done".to_owned(),
            })
        }

        async fn list(
            &self,
            _parent_thread_id: ThreadId,
        ) -> Result<Vec<SubAgentHandle>, SubAgentError> {
            Ok(Vec::new())
        }
    }

    fn parent() -> ParentScope {
        ParentScope {
            thread_id: ThreadId::now(),
            turn_id: TurnId::now(),
        }
    }

    #[tokio::test]
    async fn spawn_registers_and_routes_actions() {
        let spawner = Arc::new(FakeSpawner::default());
        let hub = SubAgentHub::new(spawner.clone());
        let parent = parent();

        let handle = hub
            .spawn(
                parent,
                SubAgentSpec::new("find the bug").with_role("research"),
            )
            .await
            .expect("spawn 应成功");
        assert_eq!(handle.parent_thread_id, parent.thread_id);
        assert_eq!(handle.role.as_deref(), Some("research"));
        assert!(handle.id.starts_with("sa-"));
        assert_eq!(hub.list().len(), 1);

        hub.send(&handle.id, "also check tests".to_owned())
            .await
            .expect("send 应成功");
        assert_eq!(
            spawner.sent.lock().unwrap().as_slice(),
            ["also check tests"]
        );

        let outcome = hub
            .wait(&handle.id, Some(Duration::from_secs(1)))
            .await
            .unwrap();
        assert!(matches!(outcome, WaitOutcome::Completed { .. }));

        hub.close(&handle.id).await.unwrap();
        assert_eq!(spawner.closed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn unknown_agent_is_an_error_not_a_panic() {
        let hub = SubAgentHub::new(Arc::new(FakeSpawner::default()));
        let err = hub.send("sa-missing", "hi".to_owned()).await.unwrap_err();
        assert!(matches!(err, SubAgentError::Unknown(_)));
    }

    #[test]
    fn ids_are_short_and_unique() {
        let a = SubAgentHub::next_id();
        let b = SubAgentHub::next_id();
        assert_eq!(a.len(), 11);
        assert_ne!(a, b);
    }
}
