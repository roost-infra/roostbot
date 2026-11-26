//! 计划（回合级）。字段与线上 `roostbot-protocol::PlanStep` 一一对应。
//!
//! 为什么在 agent 里再定义一个：agent 不依赖 protocol（ADR 0007），
//! 映射在 `roostbot-wire`。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub step: String,
    pub status: PlanStepStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStepStatus {
    Pending,
    InProgress,
    Completed,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_serializes_snake_case() {
        let step = PlanStep {
            step: "读财报".to_owned(),
            status: PlanStepStatus::InProgress,
        };
        let json = serde_json::to_string(&step).unwrap();
        assert!(json.contains("in_progress"));
    }
}
