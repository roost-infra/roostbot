//! Thread / Turn / Item —— 线上对象模型。
//!
//! 取自 Codex（`app-server-protocol` 的三个核心原语）：
//! - **Thread** 一次对话，包含多个 turn；
//! - **Turn** 一次提问到一次回答，包含多个 item；
//! - **Item** 最小持久单元：用户消息、回复、推理、工具调用、工具结果……
//!
//! 为什么用 item 而不是"扁平事件流"：item 有**稳定 id 与生命周期**
//! （started → delta… → completed），前端可以按 id 做 upsert、做撤销、做局部重渲染，
//! 不用靠"事件顺序 + 自己拼状态"。

pub use roostbot_core::ActionKind;
pub use roostbot_core::ItemId;
use roostbot_core::{BotId, RunId, ThreadId, TurnId, WorkspaceId};
use serde::{Deserialize, Serialize};

/// item 的类别与载荷。
///
/// 加类型是**兼容**变更（旧前端忽略未知类型）；改已有类型的字段是破坏性变更。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ItemKind {
    /// 系统提示：会话级的那一条（surface node 0），或历史中追加的提示更新。
    ///
    /// T8b 起系统提示是**线程里的一条普通事实**，不再由中间件每回合
    /// `insert(0, …)` 到内存消息表头：
    ///
    /// - 线程里**第一条** `system_message` 是会话级头部，投影时置于最前，
    ///   后续回合逐字节不变；
    /// - 技能清单等内容变化时，在**历史里追加**一条新的 `system_message`
    ///   （in-history append）：已发出的前缀仍然是新请求的前缀，前缀缓存不失效；
    /// - 旧数据里没有这个变体 → 投影行为与以前完全一样（兼容）。
    ///
    /// 加变体是**兼容**变更（旧前端忽略未知类型）；字段 `serde(default)`，
    /// 将来写出部分帧时读路径也不会整条失败。
    SystemMessage {
        /// 提示正文。
        #[serde(default)]
        text: String,
    },
    /// 用户输入。
    ///
    /// `images` 是**引用**而不是内联字节：item 要落库、要回放、要进
    /// `GET /threads/{id}`，塞 base64 会让历史体积按图片大小膨胀（每次读历史
    /// 都要搬几 MB）。字节落在工作区文件里，见 [`ImageRef`]。
    ///
    /// `serde(default)` + 空数组不写 JSON：**旧 item 没有这个字段**，读路径与
    /// 线上形状都必须不受影响（加性变更）。
    UserMessage {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageRef>,
    },
    /// 助手可见回复（流式）。
    AgentMessage { text: String },
    /// 推理/思考摘要（不保证完整）。
    Reasoning { text: String },
    /// provider 要求**原样回传**的不透明内容（Anthropic thinking + signature）。
    ///
    /// 内部事实，不是用户可见的对话内容：
    /// - 前端按未知 item 类型忽略（与 `system_message` / `series_marker` 同类）；
    /// - `HistoryProjection` 把它挂回紧邻的 assistant 消息，工具循环/审批续跑
    ///   的下一轮请求才能带回签名块。
    ///
    /// 加变体是**兼容**变更；`blocks` 为空时不写这个键。
    ProviderOpaque {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        blocks: Vec<roostbot_core::ProviderOpaqueBlock>,
    },
    /// 模型发起的工具调用。
    ToolCall {
        call_id: String,
        name: String,
        args: serde_json::Value,
    },
    /// 工具结果（预览；完整内容在 transcript 里）。
    ToolResult {
        call_id: String,
        ok: bool,
        preview: String,
        /// 可渲染制品（图表标注 / 行情卡…），与工具 content 里的 `artifact` 同源。
        ///
        /// `serde(default)` + 不写 null：旧 item / 旧帧没有这个字段，读路径与
        /// 线上形状都不受影响（加性变更）；新前端按 `item.artifact` 透传到
        /// `tool_call_result.artifact`，卡片才有数据可渲染。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artifact: Option<serde_json::Value>,
    },
    /// 需要人工确认。
    ApprovalRequest {
        /// 动作分类（`tool_approval` / `workspace_create` / …）。
        ///
        /// 这是审批的**唯一分类维度**（`docs/design/permissions.md` §2）：
        /// 前端据此选卡片分支，后端据此判用户偏好；不再从 `action`/`reason`
        /// 反解。`serde(default)` = `tool_approval`，旧数据/旧帧仍然可读。
        #[serde(default)]
        kind: ActionKind,
        reason: String,
        /// 请求确认的**工具名**（`AgentEvent::ApprovalRequested.action` 的原值）。
        ///
        /// 前端按这个名字判卡片分支，不必再从 `reason` 的中文散文里反解
        /// （"需要确认 {action}" / "工具 {name} 需要确认" 都是人读的写法）。
        /// 非工具审批（如用户打断）没有工具名，是空串。
        ///
        /// `serde(default)` 保证**旧帧**（没有这个字段）仍可反序列化。
        #[serde(default)]
        action: String,
        payload: serde_json::Value,
        /// 作答结论：`approve` / `deny` / `approve_always` / `timeout`。
        ///
        /// 待决时为 `None`；作答后由 `item_updated`（同一 item id）带回。
        /// `serde(default)` 保证**旧帧**（没有这个字段）仍可反序列化。
        #[serde(default)]
        decision: Option<String>,
        /// 用户拒绝时填的理由（≤500 字）。待决 / 同意时为 `None`。
        ///
        /// 加性字段：旧帧没有它，读路径不受影响。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        /// **真实**的 tool_call id（模型那次调用的 `tool_calls[*].id`）。
        ///
        /// 续跑用它物化 `ToolCall`/`ToolResult`，前端用它把卡片与这次调用对上。
        /// 旧数据（P1 之前）没有它 → `None`，续跑回退到审批 id。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
    },
    /// 计划 / 待办清单。每次更新整表替换（前端按 item id upsert）。
    Plan { steps: Vec<PlanStep> },
    /// 错误（回合级）。
    Error { message: String },
    /// 子代理结束的完成通知（写入**父线程**）。
    ///
    /// 子代理本身是另一条 thread（ADR 0006）：它有自己的 item 流，父线程只收到
    /// 这一条"结案摘要"。`serde(default)` 让缺少新字段的旧帧仍然可读
    /// （加变体是兼容变更：旧前端按未知类型忽略）。
    SubAgentResult {
        /// 子代理线程 id（父线程据此跳转 / 关联）。
        child_thread_id: ThreadId,
        /// 短名字（`sa-xxxxxxxx`），前端卡片按 `task:<agent_id>` 建键。
        ///
        /// 旧 item 没有这个字段（`serde(default)`）：读路径回落到线程 id。
        #[serde(default)]
        agent_id: String,
        /// 终态：`completed` / `failed` / `cancelled`。
        status: String,
        /// 最后一次 agent_message 的文本（没有正文时为空串）。
        #[serde(default)]
        summary: String,
    },
    /// 交棒（hand-off）出去的命令的输出。
    ///
    /// `run_command` 超过等待上限时**不杀**命令：它写一行 `command_jobs` 并立刻返回
    /// `{status: "running", job_id}`，worker 的 `command_job_watch` 在命令结束
    /// （或确认失联）后把结果 **upsert 到同一个 item id**（= job id 派生的 `ItemId`）。
    ///
    /// `still_running` 就是"回合已经结束、命令还在跑"的显式标注：回合取消**不杀**
    /// job（与 dsalpha 的 hand-off 一致），前端据此显示"仍在运行"而不是"输出丢了"。
    ///
    /// 加变体是**兼容**变更：旧帧里没有这个类型，前端按未知类型忽略。
    CommandOutput {
        /// `command_jobs.id`。
        job_id: String,
        /// `running` / `done` / `failed` / `killed`。
        status: String,
        /// 结束时的退出码；还在跑时为 `None`。
        #[serde(default)]
        exit_code: Option<i32>,
        /// 输出尾巴（完整输出只在沙箱里，这里按上限截断）。
        #[serde(default)]
        stdout_tail: String,
        /// 回合已经不在了但命令仍在跑。
        #[serde(default)]
        still_running: bool,
    },
    /// 前端 **artifact 事件**（制品的通用载体）。
    ///
    /// 一个工具可以产出对前端有意义的"制品"（图表标注、图片、报告…），
    /// 形状与 dsalpha 的 SSE `artifact` 事件逐字段一致：
    /// `{artifact_type, artifact_id, payload}`。落成 item 而不是单独的 SSE
    /// 协议，是为了复用同一条 item → 通知通道（与 `plan` / `command_output`
    /// 一样由前端投影成 `artifact` 事件），历史回放也能看到它。
    ///
    /// 加变体是**兼容**变更：旧帧里没有这个类型，前端按未知类型忽略。
    Artifact {
        /// `chart_annotation` / `preview_url` / …（前端 `artifact_type`）。
        #[serde(default)]
        artifact_type: String,
        /// 卡片基名：同一个 id 反复更新时前端按它 upsert。
        #[serde(default)]
        artifact_id: String,
        /// 制品数据，形状由 `artifact_type` 决定。
        #[serde(default)]
        payload: serde_json::Value,
    },
    /// 上下文压缩留下的摘要（可读的"被压成了什么"）。
    ///
    /// 语义是**历史边界**：投影时，这条 item 之前的消息不再进模型上下文，
    /// 摘要成为新一轮上下文的第一条消息（见 `HistoryProjection::project`）。
    /// 进 items 而不是只发事件，是因为下一轮 projection 要用它。
    Summary {
        /// 摘要正文（不含给模型的包装前缀）。
        #[serde(default)]
        text: String,
    },
    /// 一次上下文压缩的账本（"上下文被压缩了"）。
    ///
    /// 与 [`ItemKind::Summary`] 成对出现：摘要策略下 `summary_item_id` 指向
    /// 那条 summary item；预算策略下为 `None`（没有摘要，只丢了旧 turn）。
    ///
    /// 所有字段都 `#[serde(default)]`：这是新变体，旧帧里根本不存在；将来缩减
    /// 字段或别的实例写出部分帧时，读路径不能因为缺字段整条失败。
    Compaction {
        /// `summary` / `budget`，与 `CompactionStrategy::as_str` 一致。
        #[serde(default)]
        strategy: String,
        #[serde(default)]
        tokens_before: u32,
        #[serde(default)]
        tokens_after: u32,
        /// 被丢掉的 turn 数。
        #[serde(default)]
        dropped_turns: u32,
        /// 摘要 item 的 id；预算压缩为 `None`。
        #[serde(default)]
        summary_item_id: Option<ItemId>,
    },
    /// 请求序列（series）边界标记：从这一步起模型请求前缀不再与上一步共享。
    ///
    /// 这是**内部归因事实**，不是给用户看的对话内容：落库是为了让"这回合命中率
    /// 怎么掉到 40%"能在回放/审计里定位到具体原因。所有字段 `serde(default)`，
    /// 旧帧里没有这个变体，读路径不能因为缺字段整条失败（加变体是兼容变更）。
    SeriesMarker {
        /// 回合内单调递增的 series 编号。
        #[serde(default)]
        series_id: u64,
        /// `turn_start` / `tools_changed` / `system_changed` /
        /// `messages_rewritten` / `compression`。
        #[serde(default)]
        reason: String,
        /// 触发边界的那一步（0 起）。
        #[serde(default)]
        step: u32,
    },
}

impl ItemKind {
    #[must_use]
    pub const fn type_name(&self) -> &'static str {
        match self {
            Self::SystemMessage { .. } => "system_message",
            Self::UserMessage { .. } => "user_message",
            Self::AgentMessage { .. } => "agent_message",
            Self::Reasoning { .. } => "reasoning",
            Self::ProviderOpaque { .. } => "provider_opaque",
            Self::ToolCall { .. } => "tool_call",
            Self::ToolResult { .. } => "tool_result",
            Self::Plan { .. } => "plan",
            Self::ApprovalRequest { .. } => "approval_request",
            Self::Error { .. } => "error",
            Self::CommandOutput { .. } => "command_output",
            Self::Artifact { .. } => "artifact",
            Self::SubAgentResult { .. } => "sub_agent_result",
            Self::Summary { .. } => "summary",
            Self::Compaction { .. } => "compaction",
            Self::SeriesMarker { .. } => "series_marker",
        }
    }

    /// 是否支持增量（只有文本类才 delta）。
    #[must_use]
    pub const fn is_streamable(&self) -> bool {
        // `ProviderOpaque` 是一次性快照（不回放增量），与 `Reasoning` 不同。
        matches!(self, Self::AgentMessage { .. } | Self::Reasoning { .. })
    }
}

/// 一条用户消息附带的图片**引用**。
///
/// **字节不在 item 里**：图片写到工作区文件（`.agents/uploads/<uuid>.<ext>`），
/// item 只记引用。`path` 是工作区相对路径（服务端生成、不含用户输入的文件名），
/// `url` 是客户端可按 `/api/v1/...` 读回的相对地址。
///
/// 为什么不让客户端传文件名：路径穿越只需要一个 `../`。落盘文件名一律由服务端
/// 用 uuid 生成，`path` 只用于读回，读回前仍要做根目录内校验。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageRef {
    /// 稳定 id（落盘文件名去掉扩展名，即服务端生成的 uuid）。
    pub id: String,
    /// `image/png` / `image/jpeg` / `image/webp`（入口已校验，这里只记录）。
    pub media_type: String,
    /// 工作区相对路径，例如 `.agents/uploads/019a…png`。
    pub path: String,
    /// 可按 `/api/v1/...` 读回的相对地址（便于前端回放时重新显示）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// 用户/前端给的说明（"GOOGL 1D 图表"）；只用于展示，不进模型 prompt 的
    /// 文本部分（图片本身才是给模型的上下文）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// 像素宽高：能识别就填，识别不了是 `None`（不阻塞消息）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

/// 计划里的一步。对齐 Codex 的 `plan_tool.rs`：只有三态，没有优先级/负责人。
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    Started,
    Completed,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: ItemId,
    pub turn_id: TurnId,
    pub status: ItemStatus,
    /// 线程内单调、无空洞的序号，**只有从存储读出来时才有值**。
    ///
    /// 实时 SSE 帧里是 `None`（那时候用帧的 `id: run:<run_id>#<seq>` 做游标）；
    /// `GET /v1/threads/{id}` 读历史时才有值，用作 `?after=` 游标。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    #[serde(flatten)]
    pub kind: ItemKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    pub id: TurnId,
    pub thread_id: ThreadId,
    pub run_id: RunId,
    /// 线程内序号，从 1 开始。
    pub index: u32,
    pub status: TurnStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Thread {
    pub id: ThreadId,
    pub workspace_id: WorkspaceId,
    pub title: Option<String>,
    /// 子代理线程的父线程。
    pub parent_thread_id: Option<ThreadId>,
    /// 这条线程**属于**哪个 bot 身份（批次 6b）。
    ///
    /// `None` 有两种可能：bot 层出现之前的遗留线程（resolver 会在首次使用时
    /// 盖一次，见 `roostbot-api/src/bot_resolver.rs`），或不再是私聊的线程
    /// （房间线程的发送者是每轮的成员，不落在线程上）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<BotId>,
    pub settings: ThreadSettings,
    /// RFC 3339。
    pub updated_at: String,
}

/// 线程级设置。模型是唯一**必须**在线程上确定的项；`skills_hash` 是
/// 前缀缓存头部不变量的簿记（T8b），两者都只为"下一回合"保留事实。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 最近一次写进历史的会话 system 内容 hash（`sha256:<hex>`；
    /// **基础提示 + Bot 身份 + 投资画像 + 技能清单**）。
    ///
    /// **只用于比较**：内容没变就不追加新的 `system_message`（内容本身在
    /// `items` 里，不重复存）。Bot 的 name/role/persona、画像或清单变化都走
    /// 同一条路径：头部不改写，只在历史里追加一条（issue #57 / T8b）。
    /// 老线程没有这个字段 → `None`：第一次加载会补写一次并回填，属于一次性
    /// 头部变化。字段名沿用历史的 `skills_hash`，不改列名以免迁移——它记的
    /// 从来是整条会话 system，不只是技能清单。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills_hash: Option<String>,
    /// 已加载技能（线程级，issue #92）：规范化后的技能名（小写目录名）。
    ///
    /// 触发点是回合内 `read_file` 读到 `.agents/skills/<name>/SKILL.md`：工具成功
    /// 之后由 API 把名字合并进来（`ThreadStore::add_skills_loaded`，JSONB 合并、
    /// 去重，不影响 `model` 等其它字段）。线程级而不是回合级：冷启动 / 重连 /
    /// 后续回合都从这条设置读回。
    ///
    /// 落库顺序是"读到了才记"：首次记录发生在工具返回之后，因此**本回合**的
    /// system 已经写完（头部不改写）；下一回合渲染清单时才标「已加载」，内容
    /// 变化走既有的 in-history 追加路径。老线程没有这个字段 → 空集合：清单
    /// 不标任何「已加载」，与 S1 的行为逐字节一致。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills_loaded: Vec<String>,
    /// 线程来源元数据（自动化触发的线程带 `origin`）。
    ///
    /// 放在 `settings` 里是因为协议 `Thread` 还没有独立的 `metadata` 列；
    /// 线上形状是 `thread.settings.metadata.origin`，与 dsalpha 的
    /// `metadata.origin` 同义。老线程没有这个字段 → `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<ThreadMetadata>,
    /// 线程自己的子代理开关（issue #30）。
    ///
    /// `None` = 跟随用户默认；`Some` = 这条线程显式选择。与 `model` 一样存在
    /// `settings` JSONB 里，不单开列：它只是"下一回合读一次的偏好"，
    /// 没有独立查询 / 索引需求。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagents_allowed: Option<bool>,
    /// 线程自己的推理档位（原样保存，由前端按模型的 `reasoning_efforts` 渲染）。
    ///
    /// 优先级（issue #238）：线程级 PATCH 写入的值 > 用户
    /// `model_preference` 中该模型的 profile > 账户级同名字段。`None` = 这条
    /// 线程没有显式值：回合开始时用偏好补齐并写回（常规路径先
    /// `POST /threads` 建线程再发首条消息，所以判断依据是字段为空，而不是线程
    /// 是否新建）；之后以线程设置为准。PATCH `null` 会删掉这个键，下一次回合
    /// 重新按偏好补齐。模型不提供该档位时服务端忽略并 WARN，不写这个字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// 线程自己的快速模式。`None` = 没有线程级显式设置。
    ///
    /// 与 `reasoning_effort` 同一套优先级与补齐规则：线程级 PATCH >
    /// `model_preference` 的 per-model profile > 账户级字段；`null` 清除后回到
    /// 偏好补齐。profile 里的其它采样参数（temperature/top_p 等）当前没有
    /// provider 映射，服务端忽略并 WARN。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fast_mode: Option<bool>,
}

/// 线程来源：`{"type":"automation","id":"<uuid>","name":"复盘"}`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadOrigin {
    /// 来源类型（目前只有 `automation`）。
    #[serde(rename = "type")]
    pub kind: String,
    /// 来源对象的 id（自动化的 uuid）。
    pub id: String,
    /// 展示名。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
}

/// 线程元数据。只保留协议认识的键，未知键在读写设置时被忽略。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<ThreadOrigin>,
    /// 子代理的可编辑说明（`PUT /api/v1/subagents/{name}`）。
    ///
    /// 线程本身没有 `description` 列，但 dsalpha 的 `SubagentView` 有这个字段；
    /// 放在 `settings.metadata` 里既不用迁移，也不影响回合语义（元数据不参与
    /// 模型请求）。`None` = 没设置，不是空串。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// 子代理的人格设定。位置与语义同上（`None` = 没设置）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<String>,
    /// 这条线程是**子代理**时的身份（issue #190）。`None` = 普通线程。
    ///
    /// 一个嵌套对象而不是散落的三个键：这三个字段总是一起出现、一起被读
    /// （角色 → 提示词与工具面；目录 → 文件工具与执行面），拆开只会让
    /// `sync_session_system` / `spawn_run` / `turn_exec` 各判一次"是不是子代理"。
    ///
    /// 加性字段：老线程没有它 → `None`，行为与引入之前逐字节一致。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<SubAgentThreadMeta>,
}

/// 子代理线程的身份（`settings.metadata.subagent`）。
///
/// 放在 `settings` 里而不是新开列：它不影响任何写入路径的语义，只是"这一回合
/// 该用哪个角色、文件工具该挂在哪儿"的只读事实；`settings` 本来就是 jsonb。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubAgentThreadMeta {
    /// 角色预设名（`crates/roostbot-api/src/subagent_roles.rs`）。
    #[serde(default)]
    pub role: String,
    /// 独立工作目录（相对工作区根），如 `.subagents/sa-1a2b3c4d`。
    ///
    /// 空的语义是"没有独立目录"（老数据 / 交棒路径），此时子代理与父线程共用
    /// 工作区根——与引入这个字段之前完全一致。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub dir: String,
}

impl SubAgentThreadMeta {
    /// 建一份（spawn / 交棒共用）。
    #[must_use]
    pub fn new(role: impl Into<String>, dir: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            dir: dir.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_serializes_kind_inline() {
        let item = Item {
            id: ItemId::now(),
            seq: None,
            turn_id: TurnId::now(),
            status: ItemStatus::Completed,
            kind: ItemKind::AgentMessage { text: "hi".into() },
        };
        let json = serde_json::to_value(&item).unwrap();
        assert_eq!(json["status"], "completed");
        assert_eq!(json["type"], "agent_message");
        assert_eq!(json["text"], "hi");
    }

    /// T8/B：series 边界 marker 往返；缺字段的旧/部分帧也要能读（`serde(default)`）。
    #[test]
    fn series_marker_round_trips_and_tolerates_missing_fields() {
        let marker = ItemKind::SeriesMarker {
            series_id: 3,
            reason: "compression".into(),
            step: 7,
        };
        assert_eq!(marker.type_name(), "series_marker");
        let json = serde_json::to_value(&marker).unwrap();
        assert_eq!(json["type"], "series_marker");
        assert_eq!(json["reason"], "compression");
        assert_eq!(json["step"], 7);
        assert_eq!(json["series_id"], 3);

        let partial: ItemKind = serde_json::from_value(serde_json::json!({
            "type": "series_marker"
        }))
        .expect("缺字段的帧应可读");
        assert!(matches!(
            partial,
            ItemKind::SeriesMarker {
                series_id: 0,
                reason,
                step: 0,
            } if reason.is_empty()
        ));
    }

    #[test]
    fn approval_request_accepts_old_frames_without_decision() {
        // 批次 3 之前落库/发出过的帧没有 `decision` 字段，必须还能反序列化。
        let old = serde_json::json!({
            "id": ItemId::now(),
            "turn_id": TurnId::now(),
            "status": "started",
            "type": "approval_request",
            "reason": "需要确认 write_file",
            "payload": {"path": "a.txt"}
        });
        let item: Item = serde_json::from_value(old).expect("旧帧应可读");
        assert!(matches!(
            item.kind,
            ItemKind::ApprovalRequest {
                decision: None,
                kind: ActionKind::ToolApproval,
                ref action,
                message: None,
                tool_call_id: None,
                ..
            } if action.is_empty()
        ));

        // 新帧带 decision；待决时显式是 null。
        let pending = ItemKind::ApprovalRequest {
            kind: ActionKind::ToolApproval,
            reason: "x".into(),
            action: "write_file".into(),
            payload: serde_json::json!({}),
            decision: None,
            message: None,
            tool_call_id: None,
        };
        let json = serde_json::to_value(&pending).unwrap();
        assert_eq!(json["decision"], serde_json::Value::Null);

        let resolved = ItemKind::ApprovalRequest {
            kind: ActionKind::ToolApproval,
            reason: "x".into(),
            action: "write_file".into(),
            payload: serde_json::json!({}),
            decision: Some("timeout".into()),
            message: None,
            tool_call_id: None,
        };
        let json = serde_json::to_value(&resolved).unwrap();
        assert_eq!(json["decision"], "timeout");
    }

    /// P1.5 #2：`action` 是**工具名**，不是中文 reason。
    ///
    /// 前端曾经只能从 `reason`（"需要确认 write_file"）反解工具名；这条
    /// 断言把两者分开，防止将来有人为了"省一个字段"把它合回去。
    #[test]
    fn approval_request_action_is_the_tool_name_not_the_reason() {
        let kind = ItemKind::ApprovalRequest {
            kind: ActionKind::ToolApproval,
            reason: "需要确认 write_file".into(),
            action: "write_file".into(),
            payload: serde_json::json!({"path": "a.txt"}),
            decision: None,
            message: None,
            tool_call_id: Some("call_00_abc".into()),
        };
        let json = serde_json::to_value(&kind).unwrap();
        assert_eq!(json["type"], "approval_request");
        assert_eq!(json["action"], "write_file", "action 必须是工具名");
        assert_ne!(
            json["action"], json["reason"],
            "action 不能退化成中文 reason"
        );
        assert!(
            json["action"]
                .as_str()
                .is_some_and(|action| !action.contains("需要确认")),
            "action 里不应出现中文散文"
        );
        assert_eq!(serde_json::from_value::<ItemKind>(json).unwrap(), kind);

        // 非工具审批（用户打断）没有工具名：显式空串，不是历史遗留的缺字段。
        let interrupted = ItemKind::ApprovalRequest {
            kind: ActionKind::ToolApproval,
            reason: "用户打断".into(),
            action: String::new(),
            payload: serde_json::Value::Null,
            decision: None,
            message: None,
            tool_call_id: None,
        };
        assert_eq!(
            serde_json::to_value(&interrupted).unwrap()["action"],
            "",
            "没有工具名就写空串（显式字段，前端据此不画工具卡片）"
        );
    }

    /// P1：`kind` / `message` / `tool_call_id` 是加性字段。
    ///
    /// 三条断言：
    /// 1. 缺这三个字段的旧帧可读，`kind` 缺省 = `tool_approval`；
    /// 2. 新帧往返一致，`kind` 的线上值是 snake_case；
    /// 3. `message` / `tool_call_id` 为 `None` 时不写进 JSON（旧形状不变）。
    #[test]
    fn approval_request_round_trips_kind_message_and_tool_call_id() {
        let old: ItemKind = serde_json::from_value(serde_json::json!({
            "type": "approval_request",
            "reason": "需要确认 publish_artifact",
            "action": "publish_artifact",
            "payload": {"path": "reports/a.md"}
        }))
        .expect("旧帧应可读");
        assert!(matches!(
            old,
            ItemKind::ApprovalRequest {
                kind: ActionKind::ToolApproval,
                message: None,
                tool_call_id: None,
                ..
            }
        ));

        let denied = ItemKind::ApprovalRequest {
            kind: ActionKind::WorkspaceCreate,
            reason: "建工作区".into(),
            action: "manage_workspaces".into(),
            payload: serde_json::json!({"action": "create"}),
            decision: Some("deny".into()),
            message: Some("现在不要建".into()),
            tool_call_id: Some("call_00_real".into()),
        };
        let json = serde_json::to_value(&denied).unwrap();
        assert_eq!(json["kind"], "workspace_create");
        assert_eq!(json["message"], "现在不要建");
        assert_eq!(json["tool_call_id"], "call_00_real");
        assert_eq!(
            serde_json::from_value::<ItemKind>(json).unwrap(),
            denied,
            "新字段必须往返一致"
        );

        let lean = ItemKind::ApprovalRequest {
            kind: ActionKind::ToolApproval,
            reason: "x".into(),
            action: "publish_artifact".into(),
            payload: serde_json::json!({}),
            decision: None,
            message: None,
            tool_call_id: None,
        };
        let json = serde_json::to_value(&lean).unwrap();
        assert!(
            json.get("message").is_none() && json.get("tool_call_id").is_none(),
            "缺省字段不落 JSON（旧形状不变）"
        );
        // `kind` 一定写出来：前端卡片分支依赖它。
        assert_eq!(json["kind"], "tool_approval");
    }

    /// 批次 10：交棒命令的回写 item。
    ///
    /// 两条断言：新变体可往返；**取消回合**时写的"仍在运行"帧只有最小字段
    /// （`exit_code` / `stdout_tail` 缺失）也必须可读——那是旧帧兼容的落点。
    #[test]
    fn command_output_round_trips_and_tolerates_partial_frames() {
        let running = ItemKind::CommandOutput {
            job_id: "job-1".into(),
            status: "running".into(),
            exit_code: None,
            stdout_tail: String::new(),
            still_running: true,
        };
        let json = serde_json::to_value(&running).unwrap();
        assert_eq!(json["type"], "command_output");
        assert_eq!(json["status"], "running");
        assert_eq!(json["still_running"], true);
        assert_eq!(
            serde_json::from_value::<ItemKind>(json).unwrap(),
            running,
            "序列化必须可反序列化"
        );

        // 只有 type/status 的最小子集（将来缩减字段、或别的实例写的旧帧）。
        let partial: ItemKind = serde_json::from_value(serde_json::json!({
            "type": "command_output",
            "job_id": "job-2",
            "status": "running",
        }))
        .expect("缺省字段应可读");
        assert!(matches!(
            partial,
            ItemKind::CommandOutput {
                exit_code: None,
                still_running: false,
                ..
            }
        ));

        let done = ItemKind::CommandOutput {
            job_id: "job-3".into(),
            status: "done".into(),
            exit_code: Some(0),
            stdout_tail: "hi\n".into(),
            still_running: false,
        };
        let json = serde_json::to_value(&done).unwrap();
        assert_eq!(json["exit_code"], 0);
        assert_eq!(
            serde_json::from_value::<ItemKind>(json).unwrap(),
            done,
            "结束帧必须带 exit_code"
        );
        assert_eq!(done.type_name(), "command_output");
    }

    /// 批次 6c：子代理完成通知。`summary` 可缺省（旧帧 / 只关心终态的来源）。
    #[test]
    fn sub_agent_result_round_trips_and_tolerates_missing_summary() {
        let child = ThreadId::now();
        let done = ItemKind::SubAgentResult {
            child_thread_id: child,
            agent_id: "sa-1a2b3c4d".into(),
            status: "completed".into(),
            summary: "PE 24x".into(),
        };
        let json = serde_json::to_value(&done).unwrap();
        assert_eq!(json["type"], "sub_agent_result");
        assert_eq!(json["status"], "completed");
        assert_eq!(serde_json::from_value::<ItemKind>(json).unwrap(), done);
        assert_eq!(done.type_name(), "sub_agent_result");

        let partial: ItemKind = serde_json::from_value(serde_json::json!({
            "type": "sub_agent_result",
            "child_thread_id": child,
            "status": "cancelled",
        }))
        .expect("缺少 summary 的帧应可读");
        assert!(matches!(
            partial,
            ItemKind::SubAgentResult { summary, .. } if summary.is_empty()
        ));
    }

    /// T8b：会话级 system 提示是一条普通 item。
    ///
    /// 往返 + 缺字段的部分帧都必须可读；`type_name` 是线上/落库的稳定字符串。
    #[test]
    fn system_message_round_trips_and_tolerates_partial_frames() {
        let system = ItemKind::SystemMessage {
            text: "可用技能（Skills）\n- review: 代码审查\n".into(),
        };
        assert_eq!(system.type_name(), "system_message");
        let json = serde_json::to_value(&system).unwrap();
        assert_eq!(json["type"], "system_message");
        assert!(json["text"].as_str().unwrap().contains("- review"));
        assert_eq!(serde_json::from_value::<ItemKind>(json).unwrap(), system);

        let partial: ItemKind = serde_json::from_value(serde_json::json!({
            "type": "system_message"
        }))
        .expect("缺 text 的部分帧应可读");
        assert!(matches!(partial, ItemKind::SystemMessage { text } if text.is_empty()));

        // 旧数据（没有 system_message）不受影响：这是加变体，不是改已有形状。
        let old: ItemKind = serde_json::from_value(serde_json::json!({
            "type": "user_message",
            "text": "旧帧"
        }))
        .expect("旧帧应可读");
        assert_eq!(
            old,
            ItemKind::UserMessage {
                text: "旧帧".into(),
                images: Vec::new(),
            }
        );
    }

    /// `skills_hash` 是 T8b 新增的线程设置：缺字段的旧线程设置必须可读，
    /// 且 `None` 不写进 JSON（不改变旧设置的线上形状）。
    #[test]
    fn thread_settings_tolerate_old_frames_and_omit_missing_hash() {
        let old: ThreadSettings =
            serde_json::from_value(serde_json::json!({ "model": "m1" })).expect("旧设置应可读");
        assert_eq!(old.model.as_deref(), Some("m1"));
        assert!(old.skills_hash.is_none());

        let with_hash = ThreadSettings {
            model: Some("m1".into()),
            skills_hash: Some("sha256:abc".into()),
            ..ThreadSettings::default()
        };
        let json = serde_json::to_value(&with_hash).unwrap();
        assert_eq!(json["skills_hash"], "sha256:abc");
        assert_eq!(
            serde_json::from_value::<ThreadSettings>(json).unwrap(),
            with_hash
        );

        let empty = serde_json::to_value(ThreadSettings::default()).unwrap();
        assert!(empty.get("skills_hash").is_none(), "缺省字段不落 JSON");
    }

    /// `skills_loaded` 是 issue #92 新增的线程设置：旧线程缺字段 → 空集合，
    /// 空集合不写进 JSON（旧线上形状逐字节不变），有值时往返一致。
    #[test]
    fn thread_settings_skills_loaded_round_trip_and_omit_empty() {
        let old: ThreadSettings =
            serde_json::from_value(serde_json::json!({ "model": "m1" })).expect("旧设置应可读");
        assert!(old.skills_loaded.is_empty(), "老线程默认没有已加载技能");

        let with_loaded = ThreadSettings {
            model: Some("m1".into()),
            skills_loaded: vec!["market-watch".into(), "review".into()],
            ..ThreadSettings::default()
        };
        let json = serde_json::to_value(&with_loaded).unwrap();
        assert_eq!(json["skills_loaded"][0], "market-watch");
        assert_eq!(
            serde_json::from_value::<ThreadSettings>(json).unwrap(),
            with_loaded
        );

        let empty = serde_json::to_value(ThreadSettings::default()).unwrap();
        assert!(
            empty.get("skills_loaded").is_none(),
            "空集合不落 JSON（S1 线程的设置形状不变）"
        );
    }

    /// 图片引用是 `UserMessage` 的**加性**字段。
    ///
    /// 三条断言：
    /// 1. 旧 item（没有 `images`）可读，反序列化为空数组；
    /// 2. 空数组不写进 JSON（旧线上形状逐字节不变）；
    /// 3. 带图片的 item 往返一致，且 `images` 在 **item 顶层**（`#[serde(flatten)]`
    ///    的 kind 字段与它平铺），前端按 `item.images` 读。
    #[test]
    fn user_message_images_round_trip_and_stay_backward_compatible() {
        let old: ItemKind = serde_json::from_value(serde_json::json!({
            "type": "user_message",
            "text": "看这张图"
        }))
        .expect("旧 item 应可读");
        assert!(matches!(
            old,
            ItemKind::UserMessage { ref text, ref images }
                if text == "看这张图" && images.is_empty()
        ));

        let lean = serde_json::to_value(ItemKind::UserMessage {
            text: "看这张图".into(),
            images: Vec::new(),
        })
        .unwrap();
        assert!(
            lean.get("images").is_none(),
            "没有图片时不能写出空数组（旧形状不变）: {lean}"
        );

        let image = ImageRef {
            id: "019a-image".into(),
            media_type: "image/png".into(),
            path: ".agents/uploads/019a-image.png".into(),
            url: "/api/v1/workspaces/ws/files/download?path=.agents/uploads/019a-image.png".into(),
            description: "GOOGL 1D 图表".into(),
            width: Some(1280),
            height: Some(720),
        };
        let with_image = Item {
            id: ItemId::now(),
            turn_id: TurnId::now(),
            status: ItemStatus::Completed,
            seq: Some(1),
            kind: ItemKind::UserMessage {
                text: "看这张图".into(),
                images: vec![image.clone()],
            },
        };
        let json = serde_json::to_value(&with_image).unwrap();
        assert_eq!(json["type"], "user_message");
        assert_eq!(json["images"][0]["media_type"], "image/png");
        assert_eq!(json["images"][0]["path"], ".agents/uploads/019a-image.png");
        assert_eq!(json["images"][0]["width"], 1280);
        assert!(json["images"][0].get("height").is_some(), "有值就写出来");
        let back: Item = serde_json::from_value(json).expect("新 item 应可读");
        assert_eq!(
            back.kind,
            ItemKind::UserMessage {
                text: "看这张图".into(),
                images: vec![image],
            }
        );

        // 可选字段缺省时不写 JSON（引用形状稳定，前端不用处理 null）。
        let lean_image = ImageRef {
            id: "x".into(),
            media_type: "image/webp".into(),
            path: ".agents/uploads/x.webp".into(),
            url: String::new(),
            description: String::new(),
            width: None,
            height: None,
        };
        let json = serde_json::to_value(&lean_image).unwrap();
        for absent in ["url", "description", "width", "height"] {
            assert!(json.get(absent).is_none(), "{absent} 缺省时不应出现");
        }
    }

    /// 工具制品的 item 形状：新 payload 带 `artifact`，旧 payload 没有也能读，
    /// 缺省时不写 JSON（旧前端 / 旧库的形状逐字节不变）。
    #[test]
    fn tool_result_artifact_round_trips_and_old_payload_still_deserializes() {
        let artifact = serde_json::json!({
            "type": "chart_annotation",
            "op": "add",
            "chart_id": "GOOGL:1day",
            "annotations": [{"annotation_id": "ann-1", "type": "price_line", "price": 205.0}],
        });
        let kind = ItemKind::ToolResult {
            call_id: "c1".into(),
            ok: true,
            preview: "已画 1 条".into(),
            artifact: Some(artifact.clone()),
        };
        let json = serde_json::to_value(&kind).unwrap();
        assert_eq!(json["type"], "tool_result");
        assert_eq!(json["artifact"], artifact);
        assert_eq!(
            serde_json::from_value::<ItemKind>(json).unwrap(),
            kind,
            "带 artifact 的新 payload 必须往返一致"
        );

        // 旧 item（字段是在这次修复里加的）没有 `artifact`：读路径不能整条失败。
        let old: ItemKind = serde_json::from_value(serde_json::json!({
            "type": "tool_result",
            "call_id": "c1",
            "ok": true,
            "preview": "3 条",
        }))
        .expect("缺 artifact 的旧 payload 应可读");
        assert!(matches!(old, ItemKind::ToolResult { artifact: None, .. }));

        // 显式 None 不落 JSON：旧前端忽略未知字段，但空壳也没必要写。
        let lean = serde_json::to_value(ItemKind::ToolResult {
            call_id: "c1".into(),
            ok: true,
            preview: "3 条".into(),
            artifact: None,
        })
        .unwrap();
        assert!(lean.get("artifact").is_none(), "None 不应写 artifact 键");
    }

    #[test]
    fn only_text_items_are_streamable() {
        assert!(
            ItemKind::AgentMessage {
                text: String::new()
            }
            .is_streamable()
        );
        assert!(
            ItemKind::Reasoning {
                text: String::new()
            }
            .is_streamable()
        );
        assert!(
            !ItemKind::UserMessage {
                text: String::new(),
                images: Vec::new(),
            }
            .is_streamable()
        );
        assert!(
            !ItemKind::ToolResult {
                call_id: String::new(),
                ok: true,
                preview: String::new(),
                artifact: None,
            }
            .is_streamable()
        );
    }
}
