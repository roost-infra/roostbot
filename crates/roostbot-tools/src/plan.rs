//! `update_plan`：回合级计划工具。
//!
//! 形状对齐 Codex 的 `protocol/src/plan_tool.rs`：**整表替换**，没有 plan id，
//! 每一步只有 `pending / in_progress / completed` 三态。
//!
//! 与 Codex 的差异：它把 plan 直接写进 UI 事件；我们让工具把事件**捎带在
//! `ToolOutput.events` 里**，由引擎按顺序发出——这样工具仍然不需要认识 sink。

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use roostbot_agent::event::AgentEvent;
use roostbot_agent::plan::{PlanStep, PlanStepStatus};
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolSpec};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct PlanItemArg {
    /// 一步要做什么（动宾短语，不要写方法名）。
    pub step: String,
    pub status: PlanStepStatusArg,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanStepStatusArg {
    Pending,
    InProgress,
    Completed,
}

impl From<PlanStepStatusArg> for PlanStepStatus {
    fn from(value: PlanStepStatusArg) -> Self {
        match value {
            PlanStepStatusArg::Pending => Self::Pending,
            PlanStepStatusArg::InProgress => Self::InProgress,
            PlanStepStatusArg::Completed => Self::Completed,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct UpdatePlanArgs {
    /// 可选的变更说明（给用户看的）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
    pub plan: Vec<PlanItemArg>,
}

/// 回合级计划的持有者。一个回合一个实例，回合结束即丢弃。
#[derive(Debug, Default, Clone)]
pub struct PlanState {
    steps: Arc<Mutex<Vec<PlanStep>>>,
}

impl PlanState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn steps(&self) -> Vec<PlanStep> {
        self.steps.lock().expect("计划锁未被毒化").clone()
    }

    fn replace(&self, steps: Vec<PlanStep>) {
        *self.steps.lock().expect("计划锁未被毒化") = steps;
    }
}

#[derive(Debug)]
pub struct UpdatePlan {
    state: PlanState,
}

impl UpdatePlan {
    #[must_use]
    pub fn new(state: PlanState) -> Self {
        Self { state }
    }
}

#[async_trait]
impl Tool for UpdatePlan {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<UpdatePlanArgs>(
            "update_plan",
            "更新本回合的计划/待办清单（整表替换）。多步任务开始时先列计划，\
             每完成一步就更新状态；不要用它写长篇解释。",
        )
    }

    /// 同回合共享 `PlanState`，且"后一次整表替换"依赖调用顺序：必须串行。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: UpdatePlanArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;

        if parsed.plan.len() > 20 {
            return Err(ToolError::InvalidArgs("计划最多 20 步".to_owned()));
        }
        let steps: Vec<PlanStep> = parsed
            .plan
            .into_iter()
            .map(|item| PlanStep {
                step: item.step,
                status: item.status.into(),
            })
            .collect();

        self.state.replace(steps.clone());
        let done = steps
            .iter()
            .filter(|step| step.status == PlanStepStatus::Completed)
            .count();
        let summary = parsed
            .explanation
            .unwrap_or_else(|| format!("计划已更新（{done}/{} 完成）", steps.len()));

        Ok(ToolOutput::text(summary).with_event(AgentEvent::PlanUpdated { steps }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> ToolCtx {
        ToolCtx {
            thread_id: roostbot_core::ThreadId::now(),
            run_id: roostbot_core::RunId::now(),
            call_id: "c1".to_owned(),
            turn_id: None,
            preapproved: false,
        }
    }

    #[tokio::test]
    async fn updates_state_and_carries_an_event() {
        let state = PlanState::new();
        let tool = UpdatePlan::new(state.clone());

        let output = tool
            .call(
                &ctx(),
                serde_json::json!({
                    "explanation": "先看财报",
                    "plan": [
                        {"step": "拉取最近四个季度财报", "status": "in_progress"},
                        {"step": "对比毛利率变化", "status": "pending"}
                    ]
                }),
            )
            .await
            .expect("应成功");

        assert_eq!(state.steps().len(), 2);
        assert_eq!(state.steps()[0].status, PlanStepStatus::InProgress);
        assert_eq!(output.events.len(), 1);
        assert!(matches!(
            &output.events[0],
            AgentEvent::PlanUpdated { steps } if steps.len() == 2
        ));
    }

    #[tokio::test]
    async fn rejects_oversized_plan() {
        let state = PlanState::new();
        let tool = UpdatePlan::new(state);
        let plan: Vec<serde_json::Value> = (0..21)
            .map(|i| serde_json::json!({"step": format!("s{i}"), "status": "pending"}))
            .collect();
        let err = tool
            .call(&ctx(), serde_json::json!({ "plan": plan }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArgs(_)));
    }

    #[tokio::test]
    async fn replacement_is_whole_table() {
        let state = PlanState::new();
        let tool = UpdatePlan::new(state.clone());
        tool.call(
            &ctx(),
            serde_json::json!({"plan": [
                {"step":"a","status":"completed"},
                {"step":"b","status":"pending"}
            ]}),
        )
        .await
        .unwrap();
        tool.call(
            &ctx(),
            serde_json::json!({"plan": [
                {"step":"a","status":"completed"}
            ]}),
        )
        .await
        .unwrap();
        assert_eq!(state.steps().len(), 1, "整表替换而不是追加");
    }
}
