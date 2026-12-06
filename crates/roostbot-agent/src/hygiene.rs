//! 工具卫生（issue #189）：重复调用守卫 + 大结果逐出 + 中途提问。
//!
//! 三个能力都挂在**已有**的接缝上，不新增钩子、不新增 HTTP 接口、不改 wire 契约：
//!
//! - **重复调用守卫**（[`RepeatCallGuard`]）：中间件，`before_tool` 判定。
//!   同一回合内同一工具以**相同参数**连续出现到 [`REPEAT_LIMIT`] 次时，
//!   从这一次起拒绝执行（返回 [`crate::middleware::Flow::Refuse`]），
//!   把"你已经用一模一样的参数问过 N 次"作为工具结果回给模型。
//!   选 `before_tool` 而不是 `after_model`：`after_model` 拿到的是
//!   `&mut ModelResponse`，但派发用的是引擎里的 `tool_calls` 快照，
//!   改 response 改不掉"这一步要跑哪些调用"。
//! - **大结果逐出**（[`LargeResultEvictor`]）：引擎在**唯一**的工具出口
//!   （[`crate::engine`] 的 `execute_tool`）判定，超过
//!   [`LARGE_RESULT_BYTES`] 就交给执行方注入的 evictor 落盘，上下文里只留
//!   预览 + 路径 + 行数。落盘实现需要工作区根目录，所以以 trait 注入
//!   （`roostbot-api` 的实现见 `tool_results.rs`）；`roostbot-agent` 不碰文件系统。
//!
//! - **中途提问**（[`AskUserGate`]）：`ask_user` 抬成一次中断，复用审批那条
//!   interrupt / resume 通道（落 pending 行 → `ApprovalRequested` → `Flow::Interrupt`）。
//!   卡片靠 payload 的 `type = ask_user_question` 被前端认成问题卡；
//!   答案由 `roostbot-api` 的 `hitl` 模块结算并续跑。
//!
//! 为什么逐出不在 `after_tool`：逐出是**工具出口**的卫生规则——不管有没有
//! 装配中间件链都要生效，而且需要执行方注入的 [`LargeResultEvictor`]。
//! 需要"往 tool result 里追加内容"的中间件（如 verify）走
//! `after_tool(&mut ToolOutput)`：引擎在调用它**之后**才发 `ToolCallFinished`
//! 并写 `Message::tool_result`，所以追加段模型看得到。

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::message::ToolCall;
use crate::middleware::{Flow, Middleware, TurnCtx};
use crate::tool::{ToolOutput, ToolSurface};

/// 同一（工具，参数）连续调用到第几次开始拒绝。
///
/// 读法：前 2 次照常执行，**第 3 次起**拒绝。留 2 次是因为"重试一次"
/// 是正常行为（抖动、临时失败）；第 3 次原样重呼基本只会拿到同样的结果。
pub const REPEAT_LIMIT: usize = 3;

/// `ask_user` 的工具名。前端契约相关：卡片由中断（`approval_request` item 的
/// `payload.type`）画，工具调用本身不画卡。
pub const ASK_USER_TOOL: &str = "ask_user";

/// 提问中断 payload 的 `type` 值 = 前端 `QUESTION_TYPES` 里的分支词汇。
///
/// **不能改**：`apps/web/src/lib/roostbot/events.ts` 用它决定"这是一张问题卡
/// 还是一次工具审批"，`pages/ChatAgent/session/interrupts/fromLiveEvent.ts`
/// 用同一个字符串分支。
pub const ASK_USER_INTERRUPT_TYPE: &str = "ask_user_question";

/// `ask_user` 参数里 options 的个数上限（与 `roostbot-tools` 的 schema 说明一致）。
pub const MAX_ASK_USER_OPTIONS: usize = 8;

/// 重复调用被拒绝时的稳定 code（进 `ToolError::Coded`，前端/指标可按它分支）。
pub const REPEAT_CALL_REFUSED: &str = "repeat_call_refused";

/// 单次工具结果的字节上限：超过就落盘，上下文只留预览 + 路径 + 行数。
///
/// 32 KiB 与 `mcp_direct::RESULT_MAX_BYTES`（256 KiB）不同层级：MCP 那个是
/// "别把 SSE 单帧撑爆"的硬上限，这里是"别把上下文预算烧在一个工具结果上"的
/// 卫生线。两者互不替代，MCP 工具先过 256 KiB 那道，再过这道。
pub const LARGE_RESULT_BYTES: usize = 32 * 1024;

/// 逐出时保留给模型的预览字数（按字符，不是字节——中文不能被切半个）。
const EVICTED_PREVIEW_CHARS: usize = 1_000;

// ---------------------------------------------------------------- 重复调用守卫

/// 重复调用守卫（中间件）。
///
/// 计数是**连续**语义：中间夹了任何别的（工具，参数）就重新计数，
/// 所以"读文件 → 改文件 → 再读同一个文件"不会被误伤。
#[derive(Debug)]
pub struct RepeatCallGuard {
    limit: usize,
    state: Mutex<RepeatState>,
}

#[derive(Debug, Default)]
struct RepeatState {
    /// 上一次调用的指纹；`None` = 本回合还没调用过。
    last: Option<Fingerprint>,
    /// 与 `last` 连续相同的次数（第一次就记 1）。
    streak: usize,
}

/// 一次调用的指纹：工具名 + 参数的规范化 JSON。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fingerprint {
    name: String,
    /// 参数的规范化序列化（`serde_json` 的对象键有序，同一份逻辑参数逐字节相同）。
    args: String,
}

impl Fingerprint {
    fn of(call: &ToolCall) -> Self {
        Self {
            name: call.name.clone(),
            // 序列化失败（不该发生：`args` 已经是从 JSON 解析出来的）时退回
            // 空串，宁可少拦一次也不要 panic 掉整个回合。
            args: serde_json::to_string(&call.args).unwrap_or_default(),
        }
    }
}

impl Default for RepeatCallGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl RepeatCallGuard {
    #[must_use]
    pub fn new() -> Self {
        Self::with_limit(REPEAT_LIMIT)
    }

    /// 换阈值（测试与将来的配置用）。`limit < 2` 会被夹到 2：
    /// 拦第 1 次调用没有意义，那不是"重复"。
    #[must_use]
    pub fn with_limit(limit: usize) -> Self {
        Self {
            limit: limit.max(2),
            state: Mutex::new(RepeatState::default()),
        }
    }

    #[must_use]
    pub const fn limit(&self) -> usize {
        self.limit
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RepeatState> {
        // 锁中毒只意味着某个线程 panic 过；计数器本身仍是一致的。
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// 拒绝时回给模型的话。**必须给出下一步怎么办**，否则模型只会换参数再试一次。
fn repeat_reason(name: &str, streak: usize, limit: usize) -> String {
    format!(
        "重复调用已被拒绝：工具 `{name}` 以完全相同的参数连续调用了 {streak} 次（上限 {limit} 次）。\
         同样的输入不会得到不同的结果——请直接使用已有的结果。\
         如果确实需要重试，先说明前一次的结果为什么不够，并改变参数（范围/偏移/过滤条件）。"
    )
}

#[async_trait]
impl Middleware for RepeatCallGuard {
    fn name(&self) -> &'static str {
        "repeat_call_guard"
    }

    /// 每个回合重新计数：跨回合的"重复"是用户又问了同一句，不该拦。
    async fn before_turn(&self, _ctx: &mut TurnCtx<'_>) -> Flow {
        let mut state = self.lock();
        state.last = None;
        state.streak = 0;
        Flow::Continue
    }

    async fn before_tool(
        &self,
        _ctx: &mut TurnCtx<'_>,
        call: &ToolCall,
        _surface: &ToolSurface,
    ) -> Flow {
        let fingerprint = Fingerprint::of(call);
        let (streak, limit) = {
            let mut state = self.lock();
            if state.last.as_ref() == Some(&fingerprint) {
                state.streak = state.streak.saturating_add(1);
            } else {
                state.streak = 1;
                state.last = Some(fingerprint);
            }
            (state.streak, self.limit)
        };
        if streak >= limit {
            return Flow::Refuse {
                reason: repeat_reason(&call.name, streak, limit),
            };
        }
        Flow::Continue
    }
}

// ---------------------------------------------------------------- 大结果逐出

/// 落盘后的事实（回给模型的定位信息）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpilledResult {
    /// 相对工作区根的路径（模型用 `read_file` 能直接读）。
    pub path: String,
    /// 落盘内容的总字节数。
    pub bytes: usize,
    /// 落盘内容的总行数。
    pub lines: usize,
}

/// 大结果落盘的执行方（由装配方注入，`roostbot-agent` 不碰文件系统）。
///
/// 契约：
/// - **不要**返回 `Err` 来表达"写不了"——用 `None`。逐出失败绝不能把一次
///   成功的工具调用变成失败（与 `mcp_direct::spill_result` 同口径）。
/// - `path` 必须是**相对工作区根**的路径：模型没有宿主路径的概念。
pub trait LargeResultEvictor: Send + Sync + std::fmt::Debug {
    fn spill(&self, call_id: &str, tool: &str, content: &str) -> Option<SpilledResult>;
}

/// 超过 [`LARGE_RESULT_BYTES`] 就逐出，返回替换后的输出。
///
/// 不逐出的情况（原样返回）：没接 evictor / 没超阈值 / 落盘失败。
#[must_use]
pub fn evict_large_result(
    evictor: Option<&dyn LargeResultEvictor>,
    call_id: &str,
    tool: &str,
    mut output: ToolOutput,
) -> ToolOutput {
    if output.content.len() <= LARGE_RESULT_BYTES {
        return output;
    }
    let Some(evictor) = evictor else {
        return output;
    };
    let Some(spilled) = evictor.spill(call_id, tool, &output.content) else {
        return output;
    };
    // **`preview` 也要换**：`ItemKind::ToolResult` 只持久化 `preview`，
    // `roostbot_history::project` 回放历史时用的也是它。只改 `content` 的话，下一回合
    // 的模型只看得到原始 200 字预览，路径丢了 —— 全文就再也取不回来了。
    output.preview = evicted_preview(&spilled);
    output.content = evicted_notice(&spilled, &output.content);
    output
}

/// 逐出后**持久化**进 `ToolResult.preview` 的那一行。
///
/// 这是下一回合模型唯一能看到的定位信息（历史里没有 `content`），所以路径必须
/// 在这里；长度压在 300 字以内，前端 tool card 也读它。
fn evicted_preview(spilled: &SpilledResult) -> String {
    let bytes = spilled.bytes;
    let lines = spilled.lines;
    let path = spilled.path.as_str();
    format!("结果过大已落盘：{bytes} 字节 / {lines} 行 → {path}（用 read_file/grep 取回）")
}

/// 逐出后的模型可见正文：预览 + 路径 + 行数 + 怎么取回。
fn evicted_notice(spilled: &SpilledResult, original: &str) -> String {
    let preview: String = original.chars().take(EVICTED_PREVIEW_CHARS).collect();
    let total_chars = original.chars().count();
    let preview_chars = preview.chars().count();
    let truncated = if total_chars > EVICTED_PREVIEW_CHARS {
        "（已截断）"
    } else {
        ""
    };
    let bytes = spilled.bytes;
    let lines = spilled.lines;
    let path = spilled.path.as_str();
    format!(
        "结果过大，已落盘：原始结果 {bytes} 字节 / {lines} 行，超过 {LARGE_RESULT_BYTES} 字节上限。\n\
         完整内容：{path}\n\
         取回方式：`read_file` 分段读该路径，或 `grep` 在该路径里检索。\n\
         {truncated}前 {preview_chars} 个字符：\n{preview}"
    )
}

// ---------------------------------------------------------------- 提问（ask_user）

/// `ask_user` 的**中断**中间件（issue #189）。
///
/// 复用审批那条 interrupt / resume 通道：落一条 pending 审批行（所以回答能
/// 跨实例、能 CAS、能过期），发一条 `ApprovalRequested` item，然后返回
/// `Flow::Interrupt` 让回合停在"等你回答"。
///
/// 前端为什么能画成问题卡（而不是工具审批卡）：
/// `apps/web/src/lib/roostbot/events.ts` 的 `approvalInterrupt` 先看 item 的
/// `payload.type` 是否在前端的 `QUESTION_TYPES` 里；`ask_user_question` 在里面，
/// 于是它把 payload 原样当成 action request（`question` / `options` /
/// `allow_multiple` 都在顶层），`interrupt_id` 就是 item id = 审批 id。
///
/// 回答怎么回来：前端的问题卡走 `POST /api/v1/threads/{id}/messages` 的
/// `hitl_response`（不是 `/approvals/{id}/answer`），由 `roostbot-api` 的
/// `hitl` 模块翻成"结算这条审批 + 续跑"，续跑用
/// `ResumeCall::completed("User answered: …")` 补结果。
#[derive(Debug)]
pub struct AskUserGate {
    broker: Arc<dyn crate::approval::ApprovalBroker>,
    timeout_secs: u64,
}

impl AskUserGate {
    #[must_use]
    pub fn new(broker: Arc<dyn crate::approval::ApprovalBroker>) -> Self {
        Self {
            broker,
            timeout_secs: 300,
        }
    }

    #[must_use]
    pub const fn with_timeout_secs(mut self, timeout_secs: u64) -> Self {
        self.timeout_secs = timeout_secs;
        self
    }
}

/// 解析后的提问（也是 item payload 的形状）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct AskUserEnvelope {
    question: String,
    options: Vec<String>,
    allow_multiple: bool,
}

impl AskUserEnvelope {
    /// 参数不合法返回 `None`：**不中断**，让工具自己报 `InvalidArgs`
    /// （模型看得到"哪一项填错了"，比一次莫名中断有用）。
    fn parse(args: &serde_json::Value) -> Option<Self> {
        let question = args.get("question")?.as_str()?.trim().to_owned();
        if question.is_empty() {
            return None;
        }
        let options = match args.get("options") {
            None | Some(serde_json::Value::Null) => Vec::new(),
            Some(serde_json::Value::Array(items)) => items
                .iter()
                .map(|item| item.as_str().map(|raw| raw.trim().to_owned()))
                .collect::<Option<Vec<_>>>()?,
            // 给了但类型不对 = 参数错，交给工具报。
            Some(_) => return None,
        };
        let options: Vec<String> = options
            .into_iter()
            .filter(|option| !option.is_empty())
            .take(MAX_ASK_USER_OPTIONS)
            .collect();
        let allow_multiple = args
            .get("allow_multiple")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
            && options.len() > 1;
        Some(Self {
            question,
            options,
            allow_multiple,
        })
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "type": ASK_USER_INTERRUPT_TYPE,
            "question": self.question,
            "options": self.options,
            "allow_multiple": self.allow_multiple,
        })
    }
}

#[async_trait]
impl Middleware for AskUserGate {
    fn name(&self) -> &'static str {
        "ask_user_gate"
    }

    /// 把本步**所有** `ask_user` 调用一起落成待决提问，然后把整批交出去。
    ///
    /// 为什么必须收整批（而不是只管当前 `call`）：引擎在 `before_tool` 第一次
    /// 返回 `Flow::Interrupt` 时就结束本步调度（`engine.rs` 的派发循环），本步
    /// 其余调用既不会进 `before_tool`、也不会有 `ToolCallStarted`。只管当前调用
    /// 的写法会让第二个问题**无声丢失**——模型以为问了，用户永远看不到，历史里
    /// 也没有这次调用。审批门（`ApprovalGate`）出于同样的理由收整批。
    ///
    /// 每个问题一条 `ApprovalRequested` item（= 一张问题卡 + 一个作答 key），
    /// 所以 N 个问题 = N 张卡、N 次作答；`action_requests` 保留整批的对应关系。
    async fn before_tool(
        &self,
        ctx: &mut TurnCtx<'_>,
        call: &ToolCall,
        surface: &ToolSurface,
    ) -> Flow {
        // 本步工具面里没有 `ask_user`（身份 `tools_deny` / 窄化掉了）就**不提问**：
        // 引擎先跑 `before_tool`、后查快照，所以这里不挡的话，"被禁的 ask_user"
        // 仍会落审批行 + 中断回合，等于绕过了 deny。放行给引擎，它会按既有路径
        // 回"工具不在本步工具面内"（可恢复的失败结果，回合继续）。
        if call.name != ASK_USER_TOOL || surface.get(&call.name).is_none() {
            return Flow::Continue;
        }
        // 本步的全部提问（含自己）。快照里没有自己时（防御，不该发生）退化成
        // 只问当前这一个。
        let mut batch: Vec<(ToolCall, AskUserEnvelope)> = Vec::new();
        for candidate in ctx.step_tool_calls() {
            if candidate.name != ASK_USER_TOOL {
                continue;
            }
            if let Some(envelope) = AskUserEnvelope::parse(&candidate.args) {
                batch.push((candidate.clone(), envelope));
            }
        }
        if !batch.iter().any(|(candidate, _)| candidate.id == call.id) {
            let Some(envelope) = AskUserEnvelope::parse(&call.args) else {
                // 参数错：放行给工具，由它回可恢复的 `InvalidArgs`。
                return Flow::Continue;
            };
            batch.push((call.clone(), envelope));
        }

        let mut requests: Vec<serde_json::Value> = Vec::with_capacity(batch.len());
        for (candidate, envelope) in &batch {
            let payload = envelope.to_json();
            let request = crate::approval::ApprovalRequest {
                id: crate::approval::ApprovalId::now(),
                // 复用 `tool_approval`：动作分类是封闭枚举（线上取值），问题卡靠
                // payload 的 `type` 区分，不需要新的 kind，也就不动 wire 契约。
                kind: roostbot_core::ActionKind::ToolApproval,
                action: ASK_USER_TOOL.to_owned(),
                // 续跑按真实 tool_call id 物化这次调用（与审批同一条不变量）。
                tool_call_id: Some(candidate.id.clone()),
                reason: envelope.question.clone(),
                // 落库参数 = 问题信封：item 被裁剪后仍能从审批行重建出问题卡。
                payload: payload.clone(),
                timeout_secs: self.timeout_secs,
            };
            // 先落行、再发 item：用户看到卡片时，回答一定能查到这一行。
            if let Err(err) = self.broker.open(&request).await {
                return Flow::Stop {
                    reason: format!("提问落库失败：{err}"),
                };
            }
            let approval_id = request.id.to_string();
            ctx.emit(crate::event::AgentEvent::ApprovalRequested {
                approval_id: request.id,
                kind: request.kind,
                action: request.action.clone(),
                tool_call_id: request.tool_call_id.clone(),
                payload: payload.clone(),
            });
            let mut action_request = payload;
            action_request["approval_id"] = serde_json::json!(approval_id);
            action_request["tool_call_id"] = serde_json::json!(candidate.id);
            requests.push(action_request);
        }

        // 中断 payload 以**第一个**问题为主体（旧前端只读第一个），
        // `action_requests` 带整批；带了这个键 `roostbot-wire` 就**不再**落一条
        // 重复的 `approval_request` item（卡片都在上面的 `ApprovalRequested`）。
        let mut payload = requests[0].clone();
        payload["kind"] = serde_json::json!(roostbot_core::ActionKind::ToolApproval.as_str());
        payload["action"] = serde_json::json!(ASK_USER_TOOL);
        payload["index"] = serde_json::json!(0);
        payload["count"] = serde_json::json!(requests.len());
        payload["action_requests"] = serde_json::json!(requests);
        Flow::Interrupt {
            // 与审批同值：`tool_approval` 对旧前端逐字不变（问题卡靠 payload 的
            // `type` 分支，`apps/web/src/lib/roostbot/events.ts`）。
            reason: roostbot_core::ActionKind::ToolApproval.as_str().to_owned(),
            payload,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::event::AgentScope;
    use crate::message::Message;
    use crate::sink::MemorySink;
    use crate::tool::{Tool, ToolRegistry, ToolSpec};
    use roostbot_core::{RunId, ThreadId};

    #[derive(Debug)]
    struct Echo;

    #[async_trait]
    impl Tool for Echo {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "echo".to_owned(),
                description: "回显".to_owned(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }

        async fn call(
            &self,
            _ctx: &crate::tool::ToolCtx,
            args: serde_json::Value,
        ) -> Result<ToolOutput, crate::tool::ToolError> {
            Ok(ToolOutput::text(args.to_string()))
        }
    }

    fn surface() -> ToolSurface {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(Echo));
        registry.surface()
    }

    fn scope() -> AgentScope {
        AgentScope::root(ThreadId::now(), RunId::now())
    }

    fn call(id: &str, args: serde_json::Value) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            name: "echo".to_owned(),
            args,
        }
    }

    async fn blocked(guard: &RepeatCallGuard, calls: &[ToolCall]) -> Vec<Option<String>> {
        let sink = MemorySink::default();
        let mut ctx = TurnCtx::new(scope(), Vec::<Message>::new(), &sink);
        guard.before_turn(&mut ctx).await;
        let surface = surface();
        let mut out = Vec::with_capacity(calls.len());
        for call in calls {
            out.push(match guard.before_tool(&mut ctx, call, &surface).await {
                Flow::Continue => None,
                Flow::Refuse { reason } => Some(reason),
                other => panic!("不该出现的 Flow: {other:?}"),
            });
        }
        out
    }

    #[tokio::test]
    async fn third_identical_call_is_refused() {
        let guard = RepeatCallGuard::new();
        let args = serde_json::json!({"path": "a.txt"});
        let verdicts = blocked(
            &guard,
            &[
                call("1", args.clone()),
                call("2", args.clone()),
                call("3", args),
            ],
        )
        .await;
        assert_eq!(verdicts[0], None);
        assert_eq!(verdicts[1], None);
        let reason = verdicts[2].as_deref().expect("第 3 次应被拒绝");
        assert!(reason.contains("echo"), "{reason}");
        assert!(reason.contains("连续调用了 3 次"), "{reason}");
        // 提示必须给出下一步怎么办。
        assert!(reason.contains("改变参数"), "{reason}");
    }

    #[tokio::test]
    async fn refusal_persists_for_further_identical_calls() {
        let guard = RepeatCallGuard::new();
        let args = serde_json::json!({"path": "a.txt"});
        let verdicts = blocked(
            &guard,
            &[
                call("1", args.clone()),
                call("2", args.clone()),
                call("3", args.clone()),
                call("4", args.clone()),
                call("5", args),
            ],
        )
        .await;
        assert!(verdicts[2].is_some(), "第 3 次被拒");
        assert!(verdicts[3].is_some(), "第 4 次继续拒绝");
        assert!(verdicts[4].is_some(), "第 5 次继续拒绝");
        let last = verdicts[4].as_deref().unwrap();
        assert!(last.contains("连续调用了 5 次"), "{last}");
        assert!(last.contains("上限 3 次"), "{last}");
    }

    #[tokio::test]
    async fn different_args_reset_the_streak() {
        let guard = RepeatCallGuard::new();
        let a = serde_json::json!({"path": "a.txt"});
        let b = serde_json::json!({"path": "b.txt"});
        let verdicts = blocked(
            &guard,
            &[
                call("1", a.clone()),
                call("2", a.clone()),
                // 换参数 = 新的一次调用，计数从 1 开始。
                call("3", b.clone()),
                call("4", a.clone()),
                call("5", a),
            ],
        )
        .await;
        assert!(verdicts.iter().all(Option::is_none), "{verdicts:?}");
    }

    #[tokio::test]
    async fn different_tool_with_same_args_is_not_a_repeat() {
        let guard = RepeatCallGuard::new();
        let sink = MemorySink::default();
        let mut ctx = TurnCtx::new(scope(), Vec::<Message>::new(), &sink);
        guard.before_turn(&mut ctx).await;
        let surface = surface();
        let args = serde_json::json!({"x": 1});
        let mut other = call("2", args.clone());
        other.name = "other".to_owned();
        // `other` 不在工具面里也不影响判定：守卫只看（名字，参数）。
        for c in [call("1", args.clone()), other, call("3", args.clone())] {
            assert!(
                guard
                    .before_tool(&mut ctx, &c, &surface)
                    .await
                    .is_continue()
            );
        }
    }

    #[test]
    fn limit_below_two_is_clamped() {
        assert_eq!(RepeatCallGuard::with_limit(0).limit(), 2);
        assert_eq!(RepeatCallGuard::with_limit(1).limit(), 2);
        assert_eq!(RepeatCallGuard::with_limit(5).limit(), 5);
    }

    // ---------------------------------------------------------- 提问（ask_user）

    /// 记下 `open` 收到了什么；`request` 不会被调用（终态中断路径）。
    #[derive(Debug, Default)]
    struct RecordingBroker {
        opened: Mutex<Vec<crate::approval::ApprovalRequest>>,
    }

    impl RecordingBroker {
        fn opened(&self) -> Vec<crate::approval::ApprovalRequest> {
            self.opened.lock().expect("锁未被毒化").clone()
        }
    }

    #[async_trait]
    impl crate::approval::ApprovalBroker for RecordingBroker {
        async fn request(
            &self,
            _request: crate::approval::ApprovalRequest,
        ) -> Result<crate::approval::ApprovalDecision, crate::approval::ApprovalError> {
            Err(crate::approval::ApprovalError::NoApprover(
                "只走 open".to_owned(),
            ))
        }

        async fn open(
            &self,
            request: &crate::approval::ApprovalRequest,
        ) -> Result<(), crate::approval::ApprovalError> {
            self.opened
                .lock()
                .expect("锁未被毒化")
                .push(request.clone());
            Ok(())
        }
    }

    /// 只注册 `ask_user` 的工具面（判断"本步有没有这个工具"）。
    fn ask_user_surface() -> ToolSurface {
        let registry = ToolRegistry::new();
        registry.register(Arc::new(AskUserStub));
        registry.surface()
    }

    #[derive(Debug)]
    struct AskUserStub;

    #[async_trait]
    impl Tool for AskUserStub {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: ASK_USER_TOOL.to_owned(),
                description: "提问".to_owned(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }

        async fn call(
            &self,
            _ctx: &crate::tool::ToolCtx,
            _args: serde_json::Value,
        ) -> Result<ToolOutput, crate::tool::ToolError> {
            Err(crate::tool::ToolError::Failed("stub".to_owned()))
        }
    }

    fn ask_call(id: &str) -> ToolCall {
        ToolCall {
            id: id.to_owned(),
            name: ASK_USER_TOOL.to_owned(),
            args: serde_json::json!({"question": "用哪个云厂商？", "options": ["A", "B"]}),
        }
    }

    async fn gate_flow(
        gate: &AskUserGate,
        surface: &ToolSurface,
        step: Vec<ToolCall>,
        call: &ToolCall,
    ) -> (Flow, MemorySink) {
        let sink = MemorySink::default();
        let mut ctx = TurnCtx::new(scope(), Vec::<Message>::new(), &sink);
        ctx.set_step_tool_calls(step);
        let flow = gate.before_tool(&mut ctx, call, surface).await;
        (flow, sink)
    }

    /// 一次提问：落一行 + 一条 item + 中断；payload 带前端认的问题卡字段。
    #[tokio::test]
    async fn ask_user_opens_one_row_and_interrupts_with_a_question_card() {
        let recorder = Arc::new(RecordingBroker::default());
        let broker: Arc<dyn crate::approval::ApprovalBroker> = recorder.clone();
        let gate = AskUserGate::new(broker);
        let surface = ask_user_surface();
        let call = ask_call("q1");
        let (flow, sink) = gate_flow(&gate, &surface, vec![call.clone()], &call).await;

        let rows = recorder.opened();
        assert_eq!(rows.len(), 1, "一次提问落一行");
        assert_eq!(rows[0].tool_call_id.as_deref(), Some("q1"));
        assert_eq!(rows[0].action, ASK_USER_TOOL);
        assert_eq!(rows[0].payload["type"], ASK_USER_INTERRUPT_TYPE);
        assert_eq!(rows[0].payload["question"], "用哪个云厂商？");

        let item = sink
            .events()
            .into_iter()
            .find_map(|event| match event {
                crate::event::AgentEvent::ApprovalRequested { payload, .. } => Some(payload),
                _ => None,
            })
            .expect("要发一条 ApprovalRequested（前端据此画问题卡）");
        assert_eq!(item["type"], ASK_USER_INTERRUPT_TYPE);

        let Flow::Interrupt { payload, .. } = flow else {
            panic!("提问必须中断回合，得到 {flow:?}");
        };
        assert_eq!(payload["count"], 1);
        assert_eq!(payload["action_requests"][0]["tool_call_id"], "q1");
    }

    /// 同一步两个提问：**两个都要登记**（否则第二个问题无声丢失）。
    #[tokio::test]
    async fn two_questions_in_one_step_are_both_registered() {
        let recorder = Arc::new(RecordingBroker::default());
        let broker: Arc<dyn crate::approval::ApprovalBroker> = recorder.clone();
        let gate = AskUserGate::new(broker);
        let surface = ask_user_surface();
        let first = ask_call("q1");
        let second = ask_call("q2");
        let (flow, sink) = gate_flow(&gate, &surface, vec![first.clone(), second], &first).await;

        let rows = recorder.opened();
        assert_eq!(rows.len(), 2, "两个问题两条待决行");
        let call_ids: Vec<&str> = rows
            .iter()
            .filter_map(|row| row.tool_call_id.as_deref())
            .collect();
        assert_eq!(call_ids, vec!["q1", "q2"]);

        let items = sink
            .events()
            .into_iter()
            .filter(|event| matches!(event, crate::event::AgentEvent::ApprovalRequested { .. }))
            .count();
        assert_eq!(items, 2, "每个问题一条 item = 一张问题卡");

        let Flow::Interrupt { payload, .. } = flow else {
            panic!("应该中断");
        };
        assert_eq!(payload["count"], 2);
        assert_eq!(payload["action_requests"].as_array().unwrap().len(), 2);
    }

    /// 本步工具面里没有 `ask_user`（被 deny / 窄化）：不落行、不中断。
    #[tokio::test]
    async fn ask_user_outside_the_step_surface_does_not_open_a_row() {
        let recorder = Arc::new(RecordingBroker::default());
        let broker: Arc<dyn crate::approval::ApprovalBroker> = recorder.clone();
        let gate = AskUserGate::new(broker);
        // `surface()` 里只有 echo：ask_user 不在本步工具面。
        let surface = surface();
        let call = ask_call("q1");
        let (flow, sink) = gate_flow(&gate, &surface, vec![call.clone()], &call).await;

        assert!(flow.is_continue(), "被禁的 ask_user 不能被门放行成中断");
        assert!(recorder.opened().is_empty(), "不能落审批行");
        assert!(sink.events().is_empty(), "不能发 item");
    }

    // ------------------------------------------------------------ 大结果逐出

    #[derive(Debug)]
    struct FixedEvictor {
        path: String,
    }

    impl LargeResultEvictor for FixedEvictor {
        fn spill(&self, call_id: &str, tool: &str, content: &str) -> Option<SpilledResult> {
            assert_eq!(call_id, "call-1");
            assert_eq!(tool, "echo");
            Some(SpilledResult {
                path: self.path.clone(),
                bytes: content.len(),
                lines: content.lines().count(),
            })
        }
    }

    #[derive(Debug)]
    struct FailingEvictor;

    impl LargeResultEvictor for FailingEvictor {
        fn spill(&self, _call_id: &str, _tool: &str, _content: &str) -> Option<SpilledResult> {
            None
        }
    }

    fn big_output() -> ToolOutput {
        let content = "行\n".repeat(LARGE_RESULT_BYTES); // 远超阈值
        ToolOutput::text(content)
    }

    #[test]
    fn oversize_result_is_replaced_by_a_locator() {
        let original = big_output();
        let bytes = original.content.len();
        let evictor = FixedEvictor {
            path: ".roostbot/tool-results/call-1.txt".to_owned(),
        };
        let output = evict_result(&evictor, original);
        assert!(output.content.contains(".roostbot/tool-results/call-1.txt"));
        assert!(output.content.contains(&bytes.to_string()), "要报字节数");
        assert!(output.content.contains("read_file"), "要告诉模型怎么取回");
        assert!(output.content.len() < 5_000, "逐出后必须远小于原文");
        // 预览是逐字前缀（模型据此判断要不要读全文）。
        assert!(output.content.starts_with("结果过大，已落盘"));
        // 历史只持久化 preview：路径必须也在那里，否则下一回合取不回全文。
        assert!(
            output.preview.contains(".roostbot/tool-results/call-1.txt"),
            "preview 必须带定位信息: {}",
            output.preview
        );
        assert!(
            output.preview.len() < 300,
            "preview 要短: {}",
            output.preview
        );
    }

    #[test]
    fn small_result_is_left_alone() {
        let original = ToolOutput::text("小结果");
        let output = evict_result(
            &FixedEvictor {
                path: "不该用到".to_owned(),
            },
            original.clone(),
        );
        assert_eq!(output.content, original.content);
    }

    #[test]
    fn eviction_failure_keeps_the_original_content() {
        let original = big_output();
        let output = evict_large_result(Some(&FailingEvictor), "call-1", "echo", original.clone());
        assert_eq!(output.content, original.content, "落盘失败不能动正文");
        assert_eq!(output.content.len(), original.content.len());
    }

    #[test]
    fn no_evictor_means_no_eviction() {
        let original = big_output();
        let output = evict_large_result(None, "call-1", "echo", original.clone());
        assert_eq!(output.content, original.content);
    }

    fn evict_result(evictor: &dyn LargeResultEvictor, original: ToolOutput) -> ToolOutput {
        evict_large_result(Some(evictor), "call-1", "echo", original)
    }
}
