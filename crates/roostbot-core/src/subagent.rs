//! 子代理的**结案报告**与**断点**（issue #190）。
//!
//! 两个形状放在 `roostbot-core` 而不是某个上层 crate，是因为它们要跨三层：
//!
//! - 存储层（`roostbot-store`：`subagent_checkpoints` 表）要把报告落库；
//! - 工具层（`roostbot-tools`：`report_to` 写、`wait_agent` 读）要收发它；
//! - 运行层（`roostbot-api`：watcher 收口时写断点）要构造它。
//!
//! 谁都不该为了一个结构体去依赖别人的实现细节，所以它落在唯一"所有人都在下层"
//! 的 crate 里。
//!
//! ## 为什么断点里没有 messages
//!
//! ADR 0006 / 0008：子代理**就是另一个 thread**，对话历史已经在 `items` 里，
//! 而且是唯一的真相。把 messages 再复制进断点会出现两份必然漂移的事实。
//! 断点记的是**水位**（`turn_id` + `item_seq`：这段历史读到哪）与**产物路径**，
//! `resume` 时靠水位把"上次到哪儿"告诉子代理，历史本身仍从 items 投影。

use serde::{Deserialize, Serialize};

use crate::id::TurnId;

/// 子代理独立工作目录的父目录（相对工作区根）：`.subagents/`（issue #190 第 5 条）。
///
/// 点号开头与 `.agents` / `.roostbot` 一致：平台自己的命名空间，不占用户的
/// 正常文件名。放在工作区里面而不是新开 `workspaces` 行——用户在一个工作区里
/// 就能看到子代理的产出，也不占工作区配额、不进工作区列表。
pub const SUBAGENTS_DIR: &str = ".subagents";

/// 一个子代理的工作目录（相对工作区根）：`.subagents/<sa-xxxxxxxx>`。
#[must_use]
pub fn subagent_work_dir(name: &str) -> String {
    format!("{SUBAGENTS_DIR}/{name}")
}

/// 子代理交给父代理的结案报告（结构化，不是整段 transcript）。
///
/// 字段是 issue #190 的第 3 条：`{summary, artifacts, findings, status}`。
/// 全部有 `serde(default)`：旧调用方（只给 `summary`）与将来的部分帧都能读。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubAgentReport {
    /// 结论正文（人可以直接读的那一段）。
    #[serde(default)]
    pub summary: String,
    /// 产物路径（相对工作区根；子代理自己写出的文件）。
    #[serde(default)]
    pub artifacts: Vec<String>,
    /// 关键发现（一行一条），父代理据此决定要不要自己复核。
    #[serde(default)]
    pub findings: Vec<String>,
    /// 结案状态：`completed` / `failed` / `cancelled` / `running`。
    ///
    /// 用字符串而不是枚举：这是**跨进程**的形状（落库 + 工具输出），
    /// 新增一个状态不该让旧读者的反序列化整条失败。
    #[serde(default)]
    pub status: String,
}

impl SubAgentReport {
    /// 只有结论的报告（绝大多数父代理只需要这个）。
    #[must_use]
    pub fn new(summary: impl Into<String>) -> Self {
        Self {
            summary: summary.into(),
            artifacts: Vec::new(),
            findings: Vec::new(),
            status: String::new(),
        }
    }

    /// 补上状态（消费方是 spawner 的收口路径与 `wait_agent` 的输出）。
    #[must_use]
    pub fn with_status(mut self, status: impl Into<String>) -> Self {
        self.status = status.into();
        self
    }

    /// 三个列表全空 = 只有一句结论。
    #[must_use]
    pub fn is_bare(&self) -> bool {
        self.artifacts.is_empty() && self.findings.is_empty()
    }
}

/// 一个子代理的断点（迁移 `0050_subagent_checkpoint.sql`，一名字一行）。
///
/// 三种写入者共用这一行：
///
/// - `report_to`：写 `report`（+ 顺带 `artifacts`）；
/// - watcher 收口：写 `turn_id` / `item_seq`（水位）；
/// - `update_agent` 打在已结束的子代理上：写 `goal` / `constraints`，
///   让下一次 `resume` 带着新目标起跑。
///
/// 因此读出来的行永远是这三者的**并集**，而不是某一次写入的快照。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubAgentCheckpoint {
    #[serde(default)]
    pub name: String,
    /// 水位所在的回合（子代理最后一次真正跑完的回合）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    /// 水位所在的 item seq（`0` = 还没记过）。
    #[serde(default)]
    pub item_seq: i64,
    /// 产物路径（`report.artifacts` 的投影，方便列表页直接用）。
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<SubAgentReport>,
    /// 目标（`update_agent` 改的就是它）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// 约束（一行一条）。
    #[serde(default)]
    pub constraints: Vec<String>,
    /// RFC 3339。
    #[serde(default)]
    pub updated_at: String,
}

impl SubAgentCheckpoint {
    #[must_use]
    pub fn empty(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    /// 有没有值得在 `resume` 里说的东西。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.turn_id.is_none()
            && self.item_seq == 0
            && self.artifacts.is_empty()
            && self.report.is_none()
            && self.goal.is_none()
            && self.constraints.is_empty()
    }
}

/// 一次断点写入（部分字段；`None` = 不动这一列）。
///
/// 为什么是 patch 而不是整行覆盖：三个写入者各管一列，整行覆盖会让后写的
/// 把先写的抹掉（`report_to` 之后 watcher 收口，报告就没了）。
#[derive(Debug, Clone, Copy, Default)]
pub struct CheckpointWrite<'a> {
    pub turn_id: Option<TurnId>,
    pub item_seq: Option<i64>,
    pub artifacts: Option<&'a [String]>,
    pub report: Option<&'a SubAgentReport>,
    pub goal: Option<&'a str>,
    pub constraints: Option<&'a [String]>,
}

impl<'a> CheckpointWrite<'a> {
    /// 什么都不写 = 只刷 `updated_at`（调用方自己判断要不要这么干）。
    #[must_use]
    pub const fn is_noop(&self) -> bool {
        self.turn_id.is_none()
            && self.item_seq.is_none()
            && self.artifacts.is_none()
            && self.report.is_none()
            && self.goal.is_none()
            && self.constraints.is_none()
    }

    #[must_use]
    pub const fn watermark(turn_id: TurnId, item_seq: i64) -> Self {
        Self {
            turn_id: Some(turn_id),
            item_seq: Some(item_seq),
            artifacts: None,
            report: None,
            goal: None,
            constraints: None,
        }
    }

    #[must_use]
    pub fn report(report: &'a SubAgentReport) -> Self {
        Self {
            turn_id: None,
            item_seq: None,
            artifacts: Some(report.artifacts.as_slice()),
            report: Some(report),
            goal: None,
            constraints: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_round_trips_and_tolerates_a_bare_summary() {
        let report = SubAgentReport {
            summary: "PE 24x".to_owned(),
            artifacts: vec!["reports/600519.md".to_owned()],
            findings: vec!["毛利率下滑".to_owned()],
            status: "completed".to_owned(),
        };
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["artifacts"][0], "reports/600519.md");
        assert_eq!(
            serde_json::from_value::<SubAgentReport>(json).unwrap(),
            report
        );

        // 只有 summary 的旧形状：其余字段缺省，不能整条失败。
        let partial: SubAgentReport =
            serde_json::from_value(serde_json::json!({ "summary": "done" })).unwrap();
        assert_eq!(partial.summary, "done");
        assert!(partial.is_bare());
        assert_eq!(partial.status, "");
    }

    #[test]
    fn checkpoint_defaults_are_empty_not_missing() {
        let checkpoint: SubAgentCheckpoint =
            serde_json::from_value(serde_json::json!({ "name": "sa-1" })).unwrap();
        assert!(checkpoint.is_empty());
        assert_eq!(checkpoint.item_seq, 0);
        assert!(checkpoint.turn_id.is_none());
    }

    #[test]
    fn patch_helpers_only_touch_what_they_name() {
        let report = SubAgentReport::new("x");
        assert!(CheckpointWrite::default().is_noop());
        let watermark = CheckpointWrite::watermark(TurnId::now(), 42);
        assert_eq!(watermark.item_seq, Some(42));
        assert!(watermark.report.is_none());
        let patch = CheckpointWrite::report(&report);
        assert!(patch.report.is_some());
        assert!(patch.turn_id.is_none());
    }
}
