//! 真实审批 broker：**数据库是真相**（契约 `approvals.md` §5/§6）。
//!
//! ## 两条路径
//!
//! 产品路径是 [`DbApprovalBroker::open`]：**只落 pending 行、立刻返回**。
//! `ApprovalGate` 随后返回 `Flow::Interrupt`，回合以 `Interrupted` 终态结束，
//! 不占 run 槽位 / 准入 / SSE 订阅。作答与**续跑**在
//! `POST /approvals/{id}/answer` 里完成（见 `routes::approvals`）。
//!
//! 保留 [`DbApprovalBroker::request`] 作为"同步问一句"的宿主入口（命令行 / 脚本 /
//! 测试）：落行 + 短轮询等答案。产品路径已经不再调用它——回合挂在这里等 300 秒
//! 会把槽位占死（实测停止要等 301.6s 才生效）。
//!
//! 多副本：答案可以先落到 B 实例，A 实例轮询数据库就能看到（`request` 路径）；
//! `open` 路径干脆不等待，终态在数据库与 items 里，谁都能读。
//!
//! 生命周期（`open`）：线程级规则命中 → 不建；否则 `create_pending`
//! （`expires_at = now + timeout`）。过期由 worker 的 sweep 落库（`decision = "timeout"`），
//! **不再有"等待超时"的引擎路径**。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{TimeDelta, Utc};
use roostbot_agent::approval::{
    ApprovalBroker, ApprovalDecision, ApprovalError, ApprovalPreferences, ApprovalRequest,
    TIMEOUT_REASON,
};
use roostbot_agent::builtin::ApprovalExemption;
use roostbot_agent::message::ToolCall;
use roostbot_core::{ActionKind, ItemId, RunId, ThreadId, TurnId};
use roostbot_store::{ApprovalStatus, ApprovalStore, ApprovalStoreError, NewApproval};

/// 契约 §5：默认 300 秒。
pub const DEFAULT_APPROVAL_TIMEOUT_SECS: u64 = 300;
/// 契约 §6：多副本下 A 实例靠 1 秒一次的短轮询发现答案。
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);
pub const APPROVAL_TIMEOUT_ENV: &str = "ROOSTBOT_APPROVAL_TIMEOUT_SECS";
/// 需要人工确认的工具（逗号分隔）。默认只有 `publish_artifact`。
pub const GUARDED_TOOLS_ENV: &str = "ROOSTBOT_GUARDED_TOOLS";
/// 默认弹卡的**工具**名单。
///
/// 收敛原则（方案 §2/§9）：日常命令与写文件不弹卡，边界交给 sandbox policy；
/// 只有 `publish_artifact` 这种"跨出工作区 / 生成对外链接"的动作默认要问。
///
/// 例外是**本地执行面**：命令直接作用在宿主上、没有隔离边界，所以
/// [`LOCAL_GUARDED_TOOLS`] 会被加回来（`ROOSTBOT_ALLOW_LOCAL_EXEC=1` 生效时）。
pub const DEFAULT_GUARDED_TOOLS: &[&str] = &["publish_artifact"];
/// 本地执行面额外加回的工具（`roostbot-sandbox` 的 local provider 没有隔离）。
pub const LOCAL_GUARDED_TOOLS: &[&str] = &["run_command", "execute_code"];
/// 需要人工确认的**动作分类**（逗号分隔，方案 §2 的 `ROOSTBOT_GUARDED_ACTIONS`）。
pub const GUARDED_ACTIONS_ENV: &str = "ROOSTBOT_GUARDED_ACTIONS";

/// `ROOSTBOT_APPROVAL_TIMEOUT_SECS`，非法值回退默认，避免一个手滑的环境变量把审批变成秒拒。
#[must_use]
pub fn approval_timeout_secs() -> u64 {
    std::env::var(APPROVAL_TIMEOUT_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .unwrap_or(DEFAULT_APPROVAL_TIMEOUT_SECS)
}

/// `ROOSTBOT_GUARDED_TOOLS`：逗号分隔；未配置（或全空）时用默认集合。
///
/// `local_exec = true`（执行面直接落在宿主上）时，默认集合会**加回**
/// `run_command` / `execute_code`：本地命令没有沙箱边界，必须逐次点头。
/// 显式配置了 env 时以 env 为准（配置即意图，不再自动追加）。
#[must_use]
pub fn guarded_tools_from_env(local_exec: bool) -> Vec<String> {
    if let Some(tools) = guarded_tools_override() {
        return tools;
    }
    guarded_tools_from_config(std::env::var(GUARDED_TOOLS_ENV).ok().as_deref(), local_exec)
}

/// 集成测试用的守卫名单覆盖。
///
/// 为什么需要它：默认名单会随产品收敛（现在只剩 `publish_artifact`），
/// 而审批机制的集成测试要一个"确定会弹卡"的工具；用环境变量在测试进程里
/// 改 `ROOSTBOT_GUARDED_TOOLS` 要走 `unsafe set_var`，本仓 `unsafe_code=forbid`。
/// 所以留一个只给测试用的进程级覆盖点，生产路径永远不调用。
static GUARDED_TOOLS_OVERRIDE: std::sync::RwLock<Option<Vec<String>>> =
    std::sync::RwLock::new(None);

/// 只给集成测试：把守卫名单固定成给定集合。
#[doc(hidden)]
pub fn set_guarded_tools_override(tools: Vec<String>) {
    let mut slot = GUARDED_TOOLS_OVERRIDE
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *slot = Some(tools);
}

fn guarded_tools_override() -> Option<Vec<String>> {
    GUARDED_TOOLS_OVERRIDE
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// [`guarded_tools_from_env`] 的纯函数核心（配置 → 集合）。
///
/// 抽出来是为了能离线测"沙箱面 vs 本地执行面"的两份集合，不依赖测试进程的
/// 环境变量（并行测试里改 env 会互相污染）。
#[must_use]
pub fn guarded_tools_from_config(configured: Option<&str>, local_exec: bool) -> Vec<String> {
    let configured: Vec<String> = configured
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if !configured.is_empty() {
        return configured;
    }
    let mut tools = DEFAULT_GUARDED_TOOLS
        .iter()
        .map(|name| (*name).to_owned())
        .collect::<Vec<_>>();
    if local_exec {
        tools.extend(LOCAL_GUARDED_TOOLS.iter().map(|name| (*name).to_owned()));
    }
    tools
}

/// `ROOSTBOT_GUARDED_ACTIONS` 的严格解析（逗号分隔；空 = 默认五个 kind）。
///
/// **非法值返回 `Err`**：这是配置错误，不是"回退默认"的场景——静默回退会让
/// 运维以为某类动作仍然弹卡，实际却没有。启动路径（`apps/server`）与装配
/// （[`guarded_actions`]）都用这个解析结果：前者启动失败，后者记 error 后
/// 回退默认（防御性兜底，正常启动不会走到）。
pub fn guarded_actions_from_env() -> Result<Vec<ActionKind>, String> {
    match std::env::var(GUARDED_ACTIONS_ENV) {
        Ok(raw) => parse_guarded_actions(&raw),
        Err(_) => Ok(ActionKind::DEFAULT_GUARDED.to_vec()),
    }
}

/// [`guarded_actions_from_env`] 的纯函数核心：逗号分隔的 kind → 严格解析。
///
/// 空白配置 = 没配置（与 guarded tools 同口径），不表示"什么都不问"。
pub fn parse_guarded_actions(raw: &str) -> Result<Vec<ActionKind>, String> {
    let mut actions: Vec<ActionKind> = Vec::new();
    for token in raw
        .split(',')
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        let kind = ActionKind::parse(token).ok_or_else(|| {
            format!(
                "{GUARDED_ACTIONS_ENV} 含非法动作分类 {token:?}（合法值：{}）",
                ActionKind::ALL
                    .iter()
                    .map(|kind| kind.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            )
        })?;
        if !actions.contains(&kind) {
            actions.push(kind);
        }
    }
    if actions.is_empty() {
        return Ok(ActionKind::DEFAULT_GUARDED.to_vec());
    }
    Ok(actions)
}

/// 装配期取守卫动作集合：配置坏了记 error 并回退默认。
///
/// 正常启动路径已经在 `apps/server` 用 [`guarded_actions_from_env`] 快速失败，
/// 这里只是"库被别的入口直接装配"时的安全兜底。
#[must_use]
pub fn guarded_actions() -> Vec<ActionKind> {
    guarded_actions_from_env().unwrap_or_else(|err| {
        tracing::error!(
            error = %err,
            "ROOSTBOT_GUARDED_ACTIONS 配置非法，回退默认集合（启动路径应当已拒绝）"
        );
        ActionKind::DEFAULT_GUARDED.to_vec()
    })
}

/// 用户偏好里"永久允许"的键（严格布尔；缺省/非 bool = 每次问）。
///
/// 只有两类动作有用户级开关（方案 §3.5）：结构化、可解释、用户主动打开；
/// 其余 kind 每次都要问。
#[must_use]
pub const fn auto_approve_preference_key(kind: ActionKind) -> Option<&'static str> {
    // 键名与前端设置页（`useAutoApprove`）和 dsalpha 的 `other_preference` 一致：
    // 它们的写入点在 `preferences.other_preference.<key>`。
    match kind {
        ActionKind::Delegate => Some("auto_approve_handoffs"),
        ActionKind::WorkspaceCreate => Some("auto_approve_workspace_creation"),
        ActionKind::ToolApproval | ActionKind::WorkspaceDelete | ActionKind::ThreadDelete => None,
    }
}

/// 用户级永久允许的读取点：`pending` 判定**提出调用时**读一次。
///
/// 严格布尔：`payload[key] == true` 才算允许；缺省、`false`、字符串 `"yes"`、
/// 数字 `1` 全部按"每次问"处理（不猜用户意图）。
#[derive(Debug)]
pub struct UserPreferenceApprovals {
    users: Arc<dyn roostbot_store::UserStore>,
}

impl UserPreferenceApprovals {
    #[must_use]
    pub const fn new(users: Arc<dyn roostbot_store::UserStore>) -> Self {
        Self { users }
    }

    /// 纯函数版本（路由落库前的 `/answer`、测试都用它，保证读取语义只有一处）。
    #[must_use]
    pub fn payload_allows(payload: &serde_json::Value, kind: ActionKind) -> bool {
        let Some(key) = auto_approve_preference_key(kind) else {
            return false;
        };
        // 主路径：`other_preference.<key>`（前端 / dsalpha 的形状）；
        // 兼容早期顶层键（P1 落地时用过，存量数据可能还在）。
        let nested = payload
            .get("other_preference")
            .and_then(|other| other.get(key));
        matches!(nested, Some(serde_json::Value::Bool(true)))
            || matches!(payload.get(key), Some(serde_json::Value::Bool(true)))
    }
}

#[async_trait]
impl ApprovalPreferences for UserPreferenceApprovals {
    async fn auto_approved(&self, user_id: &str, kind: ActionKind) -> bool {
        // 没有对应键的 kind 不必读库。
        if auto_approve_preference_key(kind).is_none() {
            return false;
        }
        // 读失败按"每次问"（preferences 的语义是放行，不能因存储抖动而默认放行）。
        match self.users.get_preferences(user_id).await {
            Ok(payload) => Self::payload_allows(&payload, kind),
            Err(err) => {
                tracing::warn!(%user_id, error = %err, "读用户偏好失败，按每次询问处理");
                false
            }
        }
    }
}

/// `publish_artifact`：只有目标路径**跨出当前工作区**才需要审批。
///
/// 判定复用 `roostbot-tools` 的 [`roostbot_tools::is_within_workspace`]
/// （唯一一套路径边界实现：先拒绝绝对路径/`..`/NUL，再 canonicalize 校验前缀）。
/// 工作区内发布是 agent 的日常产出，不弹卡（方案 §2 / §12 的第 2 个未决点的答案）。
#[derive(Debug)]
pub struct PublishArtifactBoundary {
    workspace_root: PathBuf,
}

impl PublishArtifactBoundary {
    /// 契约 `artifacts.md` §5 的工具名（`publish_artifact {path, name, title?}`）。
    pub const TOOL: &'static str = "publish_artifact";

    #[must_use]
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
        }
    }

    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// 这次调用要发布的路径（契约里的 `path`；缺省/非字符串 = 不豁免）。
    #[must_use]
    fn target(call: &ToolCall) -> Option<&str> {
        call.args.get("path").and_then(serde_json::Value::as_str)
    }
}

impl ApprovalExemption for PublishArtifactBoundary {
    fn exempt(&self, call: &ToolCall) -> bool {
        if call.name != Self::TOOL {
            return false;
        }
        Self::target(call)
            .is_some_and(|target| roostbot_tools::is_within_workspace(&self.workspace_root, target))
    }
}

/// 数据库驱动的审批 broker。**每个 run 一个**：它知道 thread/run/turn，
/// 所以 `create_pending` 能补齐审批行的归属（`ApprovalRequest` 本身只有动作与参数）。
/// 取消时写进审批行的作答人。
pub const CANCEL_DECISION_BY: &str = "cancelled";
/// 取消带来的拒绝理由（`ApprovalGate` 据此把文案说成"已取消"而不是"用户拒绝"）。
pub const CANCELLED_REASON: &str = "cancelled";

#[derive(Debug)]
pub struct DbApprovalBroker {
    approvals: Arc<dyn ApprovalStore>,
    thread_id: ThreadId,
    run_id: RunId,
    turn_id: TurnId,
    poll_interval: Duration,
    timeout: Duration,
    /// 取消标记：**等审批的时候也要能停**。
    ///
    /// 之前只有引擎在"检查点"看这面 flag，而阻塞在 `before_tool` 等审批的那段
    /// 不是检查点——用户点停止后要等满 300s 超时才收尾（实测一轮 301s）。
    cancel: Option<Arc<dyn roostbot_agent::cancel::Cancellation>>,
}

impl DbApprovalBroker {
    #[must_use]
    pub fn new(
        approvals: Arc<dyn ApprovalStore>,
        thread_id: ThreadId,
        run_id: RunId,
        turn_id: TurnId,
        timeout: Duration,
    ) -> Self {
        Self {
            approvals,
            thread_id,
            run_id,
            turn_id,
            poll_interval: DEFAULT_POLL_INTERVAL,
            timeout,
            cancel: None,
        }
    }

    /// 让"等审批"可被取消打断。取消时把 pending 行结算成 deny（reason
    /// `cancelled`），这样前端不会留一条永远 pending 的审批。
    #[must_use]
    pub fn with_cancellation(
        mut self,
        cancel: Arc<dyn roostbot_agent::cancel::Cancellation>,
    ) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// 测试用：把 1 秒的轮询缩短，避免用例真的等一秒。
    #[must_use]
    pub const fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    /// 落一条 pending（`expires_at = now + timeout`）。同 id 重放时数据库回原行
    /// （`create_pending` 幂等），所以 `open` 重复调用不会产生第二条。
    async fn create(
        &self,
        request: &ApprovalRequest,
    ) -> Result<roostbot_store::Approval, ApprovalError> {
        let id = request.id.as_uuid();
        let timeout_secs = i64::try_from(self.timeout.as_secs()).unwrap_or(i64::MAX);
        self.approvals
            .create_pending(NewApproval {
                id,
                thread_id: self.thread_id,
                run_id: self.run_id,
                turn_id: self.turn_id,
                // 不变量：审批 id 就是 approval_request item 的 id（见 roostbot-wire）。
                item_id: ItemId::from_uuid(id),
                tool: request.action.clone(),
                action_kind: request.kind,
                tool_call_id: request.tool_call_id.clone(),
                arguments: request.payload.clone(),
                risk: None,
                expires_at: Utc::now() + TimeDelta::seconds(timeout_secs),
            })
            .await
            .map_err(|err| unavailable(&err))
    }

    /// 把已决的存储行翻成引擎看得懂的决定。
    async fn resolve(
        &self,
        approval: &roostbot_store::Approval,
    ) -> Result<ApprovalDecision, ApprovalError> {
        match approval.status {
            ApprovalStatus::Approved => {
                let always = approval.decision.as_deref() == Some("approve_always");
                if always {
                    // 冗余但安全：HTTP 作答时已经写过一次（幂等 upsert）。
                    // 这样即使答案来自别的实例/别的入口，规则也不会漏。
                    self.approvals
                        .add_rule(self.thread_id, &approval.tool, "approval-broker")
                        .await
                        .map_err(|err| unavailable(&err))?;
                }
                Ok(if always {
                    ApprovalDecision::ApproveAlways
                } else {
                    ApprovalDecision::Approve
                })
            }
            ApprovalStatus::Denied => Ok(ApprovalDecision::Deny {
                // 用户填的理由落 `decision_message`（迁移 0037）；没有就空串，
                // 让 gate 输出"用户拒绝执行 X"而不是"…：deny"。
                reason: approval.decision_message.clone().unwrap_or_default(),
            }),
            ApprovalStatus::Expired => Ok(ApprovalDecision::Deny {
                reason: TIMEOUT_REASON.to_owned(),
            }),
            ApprovalStatus::Pending => Err(ApprovalError::Unavailable(
                "pending 的审批还不能翻成决定".to_owned(),
            )),
        }
    }
}

fn unavailable(err: &ApprovalStoreError) -> ApprovalError {
    ApprovalError::Unavailable(err.to_string())
}

#[async_trait]
impl ApprovalBroker for DbApprovalBroker {
    async fn request(&self, request: ApprovalRequest) -> Result<ApprovalDecision, ApprovalError> {
        // 1) 线程级规则命中：不再询问，也不产生 pending 行。
        if self.is_preapproved(&request.action).await {
            return Ok(ApprovalDecision::Approve);
        }

        let id = request.id.as_uuid();
        let record = self.create(&request).await?;

        // 2) 创建时可能带回一条已决记录（同 id 幂等重放）。
        if record.status != ApprovalStatus::Pending {
            return self.resolve(&record).await;
        }

        // 3) 短轮询：数据库是真相，答案可能来自另一个实例。
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            match self
                .approvals
                .get(id)
                .await
                .map_err(|err| unavailable(&err))?
            {
                Some(approval) if approval.status != ApprovalStatus::Pending => {
                    return self.resolve(&approval).await;
                }
                // 行被删（线程级联删除）或仍是 pending：继续等。
                Some(_) | None => {}
            }

            // 取消：先结算 pending 行，再按"拒绝"返回，让引擎立刻收尾。
            if self
                .cancel
                .as_ref()
                .is_some_and(|cancel| cancel.is_cancelled())
            {
                let _ = self
                    .approvals
                    .decide(
                        id,
                        roostbot_store::ApprovalDecision::Deny,
                        CANCEL_DECISION_BY,
                        // 取消不是"用户填的理由"：不写 decision_message。
                        None,
                    )
                    .await;
                return Ok(ApprovalDecision::Deny {
                    reason: CANCELLED_REASON.to_owned(),
                });
            }

            let now = tokio::time::Instant::now();
            if now >= deadline {
                // 契约 §5：超时 = 拒绝，但 reason 固定为 "timeout" 以便区分。
                return Ok(ApprovalDecision::Deny {
                    reason: TIMEOUT_REASON.to_owned(),
                });
            }
            tokio::time::sleep(self.poll_interval.min(deadline - now)).await;
        }
    }

    /// 终态中断路径：落 pending 行后**立刻**返回（不轮询、不等待）。
    async fn open(&self, request: &ApprovalRequest) -> Result<(), ApprovalError> {
        // 规则命中时连行都不建（调用方在 `is_preapproved` 处已经短路，这里兜底）。
        if self.is_preapproved(&request.action).await {
            return Ok(());
        }
        self.create(request).await.map(|_| ())
    }

    async fn is_preapproved(&self, action: &str) -> bool {
        // 查询失败按"没规则"处理：宁可多问一次，也不要默默放行。
        self.approvals
            .has_rule(self.thread_id, action)
            .await
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use roostbot_agent::approval::{ApprovalDecision, ApprovalId, ApprovalRequest};
    use roostbot_core::{RunId, ThreadId, TurnId};
    use roostbot_store::{
        ApprovalDecision as StoreDecision, ApprovalStatus, ApprovalStore, MemoryApprovalStore,
    };
    use serde_json::json;

    use super::*;

    /// P1 名单收敛：默认只留 `publish_artifact`；本地执行面加回命令/代码工具。
    ///
    /// 断言的是**纯函数**（显式传配置与 `local_exec`），不依赖测试进程的环境变量。
    #[test]
    fn default_guarded_tools_only_publish_artifact_and_local_adds_exec_tools() {
        assert_eq!(
            DEFAULT_GUARDED_TOOLS,
            &["publish_artifact"],
            "默认名单必须只剩 publish_artifact（日常写文件/沙箱命令不弹卡）"
        );
        let sandbox = guarded_tools_from_config(None, false);
        assert_eq!(sandbox, vec!["publish_artifact".to_owned()]);
        assert!(!sandbox.iter().any(|tool| tool == "write_file"));
        assert!(!sandbox.iter().any(|tool| tool == "run_command"));

        let local = guarded_tools_from_config(None, true);
        for name in LOCAL_GUARDED_TOOLS {
            assert!(
                local.iter().any(|tool| tool == name),
                "{name} 必须加回本地面"
            );
        }
        assert!(!local.iter().any(|tool| tool == "write_file"));

        // 显式配置即意图：不再自动追加（运维可以精确控制）。
        let explicit = guarded_tools_from_config(Some("write_file, publish_artifact"), true);
        assert_eq!(
            explicit,
            vec!["write_file".to_owned(), "publish_artifact".to_owned()]
        );
    }

    /// `ROOSTBOT_GUARDED_ACTIONS`：缺省 = 五个 kind；可覆盖；非法值 = `Err`（不猜）。
    #[test]
    fn guarded_actions_env_parses_strictly_and_rejects_unknown_kinds() {
        assert_eq!(
            guarded_actions_from_env().expect("缺省不能被判成非法"),
            ActionKind::DEFAULT_GUARDED.to_vec()
        );
        assert!(!guarded_actions().is_empty());

        // 覆盖：只留两类（空白项忽略、重复项去重）。
        assert_eq!(
            parse_guarded_actions("delegate, workspace_create, ,delegate").expect("合法覆盖"),
            vec![ActionKind::Delegate, ActionKind::WorkspaceCreate]
        );
        // 空白 = 没配置（不能变成"什么都不问"）。
        assert_eq!(
            parse_guarded_actions("  ,  ").expect("空白按缺省"),
            ActionKind::DEFAULT_GUARDED.to_vec()
        );
        // 非法值：明确的 Err，消息里列出合法值，方便运维修配置。
        let err = parse_guarded_actions("delegate,order").expect_err("非法值必须报错");
        assert!(err.contains("order"), "错误必须点名非法值: {err}");
        assert!(
            err.contains("workspace_create"),
            "错误必须列出合法值: {err}"
        );
    }

    /// 偏好读取是**严格布尔**：只有 JSON `true` 放行，其它一律每次问。
    #[test]
    fn preference_payload_requires_a_strict_boolean() {
        let true_payload = json!({"other_preference": {"auto_approve_handoffs": true}});
        assert!(UserPreferenceApprovals::payload_allows(
            &true_payload,
            ActionKind::Delegate
        ));
        for not_bool in [
            json!({"other_preference": {"auto_approve_handoffs": "yes"}}),
            json!({"other_preference": {"auto_approve_handoffs": 1}}),
            json!({"other_preference": {"auto_approve_handoffs": false}}),
            json!({}),
        ] {
            assert!(
                !UserPreferenceApprovals::payload_allows(&not_bool, ActionKind::Delegate),
                "非严格 true 必须按每次问处理: {not_bool}"
            );
        }
        // 没有用户级开关的 kind 永远不放行。
        assert!(!UserPreferenceApprovals::payload_allows(
            &json!({"other_preference": {
                "auto_approve_workspace_creation": true,
                "auto_approve_handoffs": true,
            }}),
            ActionKind::WorkspaceDelete
        ));
        assert_eq!(
            auto_approve_preference_key(ActionKind::WorkspaceCreate),
            Some("auto_approve_workspace_creation")
        );
    }

    /// `publish_artifact` 的边界：工作区内的相对路径不弹卡，跨出工作区才弹。
    #[test]
    fn publish_artifact_boundary_only_covers_paths_inside_the_workspace() {
        let root = std::env::temp_dir().join(format!("rb-publish-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(root.join("reports")).expect("建工作区目录");
        let boundary = PublishArtifactBoundary::new(root.clone());
        let call = |name: &str, args: serde_json::Value| ToolCall {
            id: "call_00_pub".to_owned(),
            name: name.to_owned(),
            args,
        };

        assert!(boundary.exempt(&call(
            PublishArtifactBoundary::TOOL,
            json!({"path": "reports/光模块.md"})
        )));
        // 不存在的文件也按"在工作区内"：publish 的目标是即将写出的路径。
        assert!(boundary.exempt(&call(
            PublishArtifactBoundary::TOOL,
            json!({"path": "reports/还没写.md"})
        )));
        // 跨出工作区的三种写法都要弹卡。
        for outside in ["/tmp/outside.md", "../outside.md", "./../../etc/passwd"] {
            assert!(
                !boundary.exempt(&call(
                    PublishArtifactBoundary::TOOL,
                    json!({"path": outside})
                )),
                "{outside} 跨出工作区，必须弹卡"
            );
        }
        // 别的工具不归这条规则管。
        assert!(!boundary.exempt(&call("write_file", json!({"path": "inside.txt"}))));
        // 没有 path 参数：不豁免（不猜）。
        assert!(!boundary.exempt(&call(PublishArtifactBoundary::TOOL, json!({}))));
        let _ = std::fs::remove_dir_all(&root);
    }

    fn request() -> ApprovalRequest {
        ApprovalRequest {
            id: ApprovalId::now(),
            kind: ActionKind::ToolApproval,
            action: "publish_artifact".to_owned(),
            tool_call_id: Some("call_00_pub".to_owned()),
            reason: "工具 publish_artifact 需要确认".to_owned(),
            payload: json!({"path": "/tmp/outside.md"}),
            timeout_secs: 1,
        }
    }

    fn broker(
        store: Arc<MemoryApprovalStore>,
        timeout: Duration,
        poll: Duration,
    ) -> DbApprovalBroker {
        DbApprovalBroker::new(store, ThreadId::now(), RunId::now(), TurnId::now(), timeout)
            .with_poll_interval(poll)
    }

    /// 终态中断路径：`open` 只落 pending 行、**立刻**返回。
    ///
    /// 旧路径 `request` 会在同一个 timeout（这里 300s）上等到有人作答；
    /// 回合因此挂 300 秒，用户点停止也要等满。这条断言是那个 bug 的回归守卫。
    #[tokio::test]
    async fn open_returns_immediately_and_leaves_the_row_pending() {
        let store = Arc::new(MemoryApprovalStore::new());
        let broker = broker(
            store.clone(),
            Duration::from_secs(300),
            Duration::from_secs(1),
        );
        let request = request();
        let id = request.id.as_uuid();

        let started = std::time::Instant::now();
        broker.open(&request).await.expect("落行成功");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(100),
            "open 不能等待：实测 {elapsed:?}"
        );

        let stored = store.get(id).await.unwrap().expect("pending 行已建");
        assert_eq!(stored.status, ApprovalStatus::Pending);
        assert_eq!(stored.tool, "publish_artifact");
        assert_eq!(stored.action_kind, ActionKind::ToolApproval);
        assert_eq!(stored.tool_call_id.as_deref(), Some("call_00_pub"));
        // 规则命中时连行都不建（这里没有规则，所以有一行）。
        assert!(
            !store
                .has_rule(broker.thread_id, "publish_artifact")
                .await
                .unwrap()
        );
    }

    /// 没人作答 → 自身 deadline 到达后返回 deny/timeout；
    /// 数据库里的行仍是 pending（过期由 worker 的 sweep 落库，进程内不做判定）。
    #[tokio::test]
    async fn broker_times_out_to_deny() {
        let store = Arc::new(MemoryApprovalStore::new());
        let broker = broker(
            store.clone(),
            Duration::from_millis(30),
            Duration::from_millis(5),
        );
        let request = request();
        let id = request.id.as_uuid();

        let decision = broker.request(request).await.expect("超时不是 broker 错误");
        match decision {
            ApprovalDecision::Deny { reason } => assert_eq!(reason, "timeout"),
            other => panic!("超时应是 Deny，得到 {other:?}"),
        }

        let stored = store.get(id).await.unwrap().expect("pending 行已建");
        assert_eq!(
            stored.status,
            ApprovalStatus::Pending,
            "broker 不替 worker 标记过期"
        );
    }

    /// 后台 100ms 后作答 → 轮询看到状态变化并返回对应决定。
    #[tokio::test]
    async fn broker_returns_when_decided() {
        let store = Arc::new(MemoryApprovalStore::new());
        let broker = broker(
            store.clone(),
            Duration::from_secs(5),
            Duration::from_millis(10),
        );
        let request = request();
        let id = request.id.as_uuid();

        let decider = store.clone();
        let background = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            // 等 broker 先把 pending 行建出来。
            loop {
                if decider.get(id).await.unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(
                decider
                    .decide(id, StoreDecision::Approve, "user-1", None)
                    .await
                    .unwrap(),
                "后台作答应赢下 CAS"
            );
        });

        let decision = broker.request(request).await.expect("应拿到决定");
        background.await.unwrap();
        assert_eq!(decision, ApprovalDecision::Approve);

        let stored = store.get(id).await.unwrap().unwrap();
        assert_eq!(stored.status, ApprovalStatus::Approved);
        assert_eq!(stored.decided_by.as_deref(), Some("user-1"));
    }

    /// deny + `decision_message` → broker 翻成 `Deny { reason }`（续跑文案的输入）。
    #[tokio::test]
    async fn denial_message_flows_into_the_deny_reason() {
        let store = Arc::new(MemoryApprovalStore::new());
        let broker = broker(
            store.clone(),
            Duration::from_secs(5),
            Duration::from_millis(5),
        );
        let request = request();
        let id = request.id.as_uuid();

        let decider = store.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            loop {
                if decider.get(id).await.unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            decider
                .decide(
                    id,
                    StoreDecision::Deny,
                    "user-1",
                    Some("这个制品还没准备好"),
                )
                .await
                .unwrap();
        });

        let decision = broker.request(request).await.expect("应拿到决定");
        assert_eq!(
            decision,
            ApprovalDecision::Deny {
                reason: "这个制品还没准备好".to_owned()
            }
        );
        let stored = store.get(id).await.unwrap().unwrap();
        assert_eq!(
            stored.decision_message.as_deref(),
            Some("这个制品还没准备好"),
            "审计字段终态保留"
        );
    }

    /// `approve_always` → 引擎拿到 `ApproveAlways`，且规则落库（后续直接短路）。
    #[tokio::test]
    async fn approve_always_returns_always_and_persists_rule() {
        let store = Arc::new(MemoryApprovalStore::new());
        let broker = broker(
            store.clone(),
            Duration::from_secs(5),
            Duration::from_millis(5),
        );
        let request = request();
        let id = request.id.as_uuid();

        let decider = store.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            loop {
                if decider.get(id).await.unwrap().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            decider
                .decide(id, StoreDecision::ApproveAlways, "user-1", None)
                .await
                .unwrap();
        });

        let decision = broker.request(request).await.expect("应拿到决定");
        assert_eq!(decision, ApprovalDecision::ApproveAlways);

        let second = broker.request(ApprovalRequest {
            id: ApprovalId::now(),
            kind: ActionKind::ToolApproval,
            action: "publish_artifact".to_owned(),
            tool_call_id: Some("call_00_pub2".to_owned()),
            reason: "再问一次".to_owned(),
            payload: json!({}),
            timeout_secs: 1,
        });
        let decision = second.await.expect("规则命中应直接返回");
        assert_eq!(
            decision,
            ApprovalDecision::Approve,
            "规则命中走短路，不再等作答"
        );
        assert!(
            store
                .has_rule(broker.thread_id, "publish_artifact")
                .await
                .unwrap(),
            "approve_always 必须落库"
        );
    }

    /// 偏好读取点真的落库读：命中严格 true 才放行；非 bool / 缺省都按每次问。
    #[tokio::test]
    async fn user_preference_reader_hits_the_store() {
        use roostbot_store::{MemoryUserStore, UserStore};

        let users = Arc::new(MemoryUserStore::new());
        users.get_or_create("u1").await.expect("建用户");
        users
            .put_preferences(
                "u1",
                &json!({"other_preference": {"auto_approve_handoffs": true}}),
            )
            .await
            .expect("写偏好");
        let reader = UserPreferenceApprovals::new(users.clone());
        assert!(reader.auto_approved("u1", ActionKind::Delegate).await);
        assert!(
            !reader
                .auto_approved("u1", ActionKind::WorkspaceCreate)
                .await,
            "workspace_create 没配 = 每次问"
        );
        assert!(
            !reader.auto_approved("u2", ActionKind::Delegate).await,
            "别人的偏好不生效"
        );

        users
            .put_preferences(
                "u1",
                &json!({"other_preference": {"auto_approve_handoffs": "yes"}}),
            )
            .await
            .expect("改写偏好");
        assert!(
            !reader.auto_approved("u1", ActionKind::Delegate).await,
            "字符串不是严格 true"
        );
    }
}
