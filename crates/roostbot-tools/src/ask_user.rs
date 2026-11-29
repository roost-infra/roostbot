//! `ask_user`：在回合**中途**向用户提问并等待回答（issue #189）。
//!
//! 它不是一个"真的执行"的工具：真正的提问是 `AskUserGate` 中间件在
//! `before_tool` 里抬起来的一次**中断**（复用审批的 interrupt / resume 通道，
//! 不新造协议）。这个结构体的职责只有两个：
//!
//! 1. 把签名（`question` / `options` / `allow_multiple`）广告给模型——没有注册
//!    它，模型就不知道该能力存在；
//! 2. 在**没有接中间件**的调用方（直接调 `Tool::call`）给出一个不会静默通过的
//!    失败形状，与 `ToolError::NeedsApproval` 的既有约定一致。
//!
//! 回答怎么回到历史：审批行被作答后，续跑回合用
//! `ResumeCall::completed("User answered: …")` 把结果补进历史
//! （见 `roostbot-api` 的 `hitl` 模块）。**正文前缀是前端契约**
//! （`session/history/resumeSettlement.ts` 只认 `User answered:` / `User skipped`），
//! 不要改。

use async_trait::async_trait;
use roostbot_agent::hygiene::ASK_USER_TOOL;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use roostbot_agent::tool::{Tool, ToolCtx, ToolEffects, ToolError, ToolOutput, ToolSpec};

/// 单个提问最多给几个选项。给太多会把用户的注意力摊薄，也会把卡片撑爆。
pub const MAX_ASK_USER_OPTIONS: usize = 8;
/// 问题正文上限（字符）。问题应该是一句话，不是一段散文。
pub const MAX_ASK_USER_QUESTION_CHARS: usize = 500;

/// `ask_user` 的参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AskUserArgs {
    /// 要问用户的问题。必须自包含（不要写"上面提到的那个文件"）。
    pub question: String,
    /// 可选项。给出时用户从里面挑；不给（或空数组）时用户自由输入。
    #[serde(default)]
    pub options: Vec<String>,
    /// `options` 非空时是否允许多选（默认单选）。
    #[serde(default)]
    pub allow_multiple: bool,
}

const DESCRIPTION: &str = "\
向用户提一个必须由人回答的问题，并等待回答（回合会停在「等你回答」，你答完自动续跑）。

什么时候用：
- 缺少一个只有用户知道的信息，且**猜错代价很高**（用哪个账号、发到哪个频道、选哪份数据）；
- 需要在几个明确方案之间做产品决策，你不该替用户拍板。

什么时候不要用：
- 能从文件/工具/历史里查到的，先去查；
- 只是不确定措辞或格式，挑一个合理默认继续做，并在回复里说明你的选择。

传 `options` 时用户只能从选项里挑（最多 8 个，一句话一个）；不传则让用户自由输入。\
";

/// `ask_user` 工具（见模块文档：真正的提问答在中间件里）。
#[derive(Debug, Default)]
pub struct AskUser;

impl AskUser {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for AskUser {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<AskUserArgs>(ASK_USER_TOOL, DESCRIPTION)
    }

    /// 串行、不并行：同时问两个问题只会让用户困惑（也走不了两个中断）。
    /// 不要求审批：**提问本身**不是危险动作，走审批会变成"批准我问你"。
    fn effects(&self) -> ToolEffects {
        ToolEffects::READ_ONLY.union(ToolEffects::SERIAL)
    }

    async fn call(
        &self,
        _ctx: &ToolCtx,
        _args: serde_json::Value,
    ) -> Result<ToolOutput, ToolError> {
        Err(ToolError::NeedsApproval(
            "ask_user 需要提问中间件（AskUserGate）才能生效；本次调用没有接中间件，因此没有执行"
                .to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_matches_the_tool_name_and_arguments() {
        let spec = AskUser::new().spec();
        assert_eq!(spec.name, ASK_USER_TOOL);
        let properties = spec.parameters["properties"]
            .as_object()
            .expect("参数是对象 schema");
        assert!(properties.contains_key("question"));
        assert!(properties.contains_key("options"));
        assert!(properties.contains_key("allow_multiple"));
    }

    #[test]
    fn it_is_serial_but_does_not_ask_for_approval() {
        let effects = AskUser::new().effects();
        assert!(!effects.supports_parallel(), "提问必须串行");
        assert!(
            !effects.requires_approval(),
            "提问本身不是危险动作，走审批会变成「批准我问你」"
        );
    }

    #[tokio::test]
    async fn direct_call_refuses_instead_of_silently_passing() {
        let ctx = ToolCtx {
            thread_id: roostbot_core::ThreadId::now(),
            run_id: roostbot_core::RunId::now(),
            call_id: "call-1".to_owned(),
            turn_id: None,
            preapproved: true,
        };
        let error = AskUser::new()
            .call(&ctx, serde_json::json!({"question": "选哪个？"}))
            .await
            .expect_err("没有中间件时不能静默通过");
        assert!(matches!(error, ToolError::NeedsApproval(_)), "{error:?}");
    }
}
