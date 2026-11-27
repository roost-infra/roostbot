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

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{TimeDelta, Utc};
use roostbot_agent::approval::{
    ApprovalBroker, ApprovalDecision, ApprovalError, ApprovalRequest, TIMEOUT_REASON,
};
use roostbot_core::{ItemId, RunId, ThreadId, TurnId};
use roostbot_store::{ApprovalStatus, ApprovalStore, ApprovalStoreError, NewApproval};

/// 契约 §5：默认 300 秒。
pub const DEFAULT_APPROVAL_TIMEOUT_SECS: u64 = 300;
/// 契约 §6：多副本下 A 实例靠 1 秒一次的短轮询发现答案。
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(1);
pub const APPROVAL_TIMEOUT_ENV: &str = "ROOSTBOT_APPROVAL_TIMEOUT_SECS";
/// 需要人工确认的工具（逗号分隔）。默认覆盖三个"会改外部状态"的工具。
pub const GUARDED_TOOLS_ENV: &str = "ROOSTBOT_GUARDED_TOOLS";
pub const DEFAULT_GUARDED_TOOLS: &[&str] = &[
    "write_file",
    "run_command",
    "execute_code",
    "publish_artifact",
];

/// `ROOSTBOT_APPROVAL_TIMEOUT_SECS`，非法值回退默认，避免一个手滑的环境变量把审批变成秒拒。
#[must_use]
pub fn approval_timeout_secs() -> u64 {
    std::env::var(APPROVAL_TIMEOUT_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .unwrap_or(DEFAULT_APPROVAL_TIMEOUT_SECS)
}

/// `ROOSTBOT_GUARDED_TOOLS`：逗号分隔；未配置（或全空）时用 [`DEFAULT_GUARDED_TOOLS`]。
#[must_use]
pub fn guarded_tools_from_env() -> Vec<String> {
    let configured: Vec<String> = std::env::var(GUARDED_TOOLS_ENV)
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if configured.is_empty() {
        DEFAULT_GUARDED_TOOLS
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    } else {
        configured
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
                // 用户填的 reason 没有落库（契约 §2 的表没有该列），
                // 空串让 gate 输出"用户拒绝执行 X"而不是"…：deny"。
                reason: String::new(),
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

    /// 15：`run_command` 必须在**默认** guarded 集合里（审批先行）。
    ///
    /// 断言常量而不是 `guarded_tools_from_env()`：测试进程的环境变量不受控，
    /// 而"默认集合里有什么"是代码事实。默认集合为空时 `guarded_tools_from_env`
    /// 才回退到它，这条不变量由 `default_guarded_tools_cover_run_command` 守住。
    #[test]
    fn default_guarded_tools_cover_run_command() {
        assert!(
            DEFAULT_GUARDED_TOOLS.contains(&"run_command"),
            "run_command 必须在默认审批集合里，否则 agent 可以静默跑任意命令"
        );
        assert!(DEFAULT_GUARDED_TOOLS.contains(&"write_file"));
        assert!(DEFAULT_GUARDED_TOOLS.contains(&"publish_artifact"));
        assert!(
            DEFAULT_GUARDED_TOOLS.contains(&"execute_code"),
            "execute_code 跑的是模型写的代码，必须在默认审批集合里（批次 13）"
        );
        // 集合非空 → `guarded_tools_from_env()` 在没有覆盖时必须返回它。
        assert!(!guarded_tools_from_env().is_empty());
    }

    fn request() -> ApprovalRequest {
        ApprovalRequest {
            id: ApprovalId::now(),
            action: "write_file".to_owned(),
            reason: "工具 write_file 需要确认".to_owned(),
            payload: json!({"path": "a.txt"}),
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
        assert_eq!(stored.tool, "write_file");
        // 规则命中时连行都不建（这里没有规则，所以有一行）。
        assert!(
            !store
                .has_rule(broker.thread_id, "write_file")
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
                    .decide(id, StoreDecision::Approve, "user-1")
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
                .decide(id, StoreDecision::ApproveAlways, "user-1")
                .await
                .unwrap();
        });

        let decision = broker.request(request).await.expect("应拿到决定");
        assert_eq!(decision, ApprovalDecision::ApproveAlways);

        let second = broker.request(ApprovalRequest {
            id: ApprovalId::now(),
            action: "write_file".to_owned(),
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
                .has_rule(broker.thread_id, "write_file")
                .await
                .unwrap(),
            "approve_always 必须落库"
        );
    }
}
