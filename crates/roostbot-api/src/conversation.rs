//! 起跑一个回合：准入后的落库 + 引擎执行 + 事件扇出。
//!
//! 从 `routes::threads` 抽出来，让**线程**与**房间**共用同一条执行路径：
//! 房间消息走既有的 thread / turn / item 协议，不另起一套事件流。
//!
//! 分工不变：
//! - `turn` 与 `user_message` 必须在返回 202 之前同步落库（否则紧跟的 GET 会读到旧历史）；
//! - 引擎产生的 item 由单条 mpsc 串行写库，回合结束后写 `TurnFinished`；
//! - 帧走 [`RunHub`] 广播，真相在 items（ADR 0003）。

use std::sync::Arc;
use std::time::Duration;

use roostbot_agent::MiddlewareChain;
use roostbot_agent::engine::{Engine, EngineOutcome};
use roostbot_agent::event::{AgentEvent, AgentEventRecord, AgentScope};
use roostbot_agent::message::Message;
use roostbot_agent::middleware::TurnCtx;
use roostbot_agent::model::Model;
use roostbot_agent::sink::AgentSink;
use roostbot_agent::tool::ToolRegistry;
use roostbot_compaction::{CompressionHook, ModelCompactor, TokenBudget};
use roostbot_core::{RunId, ThreadId, TurnId, Usage, WorkspaceId};
use roostbot_history::ProjectionPolicy;
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus};
use roostbot_protocol::{Notification, Turn, TurnStatus};
use roostbot_store::{
    Bot, NewThreadEvent, ThreadEvent, ThreadEventKind, ThreadStore, UserCenterStore,
};
use roostbot_tools::{
    EXECUTE_CODE_TOOL, ExecuteCode, FileSystem, MAX_TIMEOUT_S as CODE_MAX_TIMEOUT_S, RunCommand,
    TOOL_NAME as RUN_COMMAND_TOOL, wait_from_env,
};
use roostbot_wire::WireMapper;
use tokio::sync::mpsc;
use tracing::Instrument;

use crate::approval_broker::{self, DbApprovalBroker};
use crate::auth::Principal;
use crate::bot_resolver;
use crate::error::ApiError;
use crate::routes::workspaces::workspace_composite_fs_in;
use crate::runs::RunHub;
use crate::state::AppState;
use crate::stream_metrics::{MetricsRecorder, TimedModel, timed_tools};

/// 把内部事件映射成帧，写进 run 的广播通道；同时把 item 快照送进落库队列。
///
/// 增量（`item_delta`）不落库：落库的是 item 快照，最终 `item_completed` 带全文。
struct HubSink {
    mapper: std::sync::Mutex<WireMapper>,
    hub: RunHub,
    run_id: RunId,
    persist: mpsc::UnboundedSender<Item>,
    /// 本回合的流式指标，在**帧真正离开进程之前**打点（见 `stream_metrics` 模块文档）。
    metrics: std::sync::Arc<MetricsRecorder>,
    /// 最近一次真正发帧的时刻；SSE 内容心跳据此判断"模型静默了多久"（issue #196）。
    activity: std::sync::Arc<crate::run_lease::StreamActivity>,
}

impl AgentSink for HubSink {
    fn emit(&self, record: AgentEventRecord) {
        // 终态（`RunFinished` 覆盖 completed / failed / cancelled / interrupted）
        // 一到就关闭活动时钟：失败/取消不一定产出可映射的 `turn_completed`，
        // 心跳不能在终态之后继续发（PR #213 review）。
        if matches!(record.event, AgentEvent::RunFinished { .. }) {
            self.activity.close();
        }
        let frames = self.mapper.lock().expect("映射器锁未被毒化").push(&record);
        if !frames.is_empty() {
            // 有帧要进广播通道：内容心跳从现在重新计时。
            self.activity.touch();
            // 只记第一次：第一帧 = 客户端能观察到"回合已开始"的时刻。
            self.metrics.record_frame();
        }
        for frame in frames {
            // 增量是"输出比模型慢"最直接的可观测点：到达偏移进了这里才可能被 SSE 写出。
            if let Notification::ItemDelta { delta, .. } = &frame.notification {
                self.metrics.record_delta(delta.chars().count());
            }
            if let Some(item) = persistable_item(&frame.notification) {
                // 队列无界且顺序发送；写任务失败只记日志，不影响回合。
                let _ = self.persist.send(item);
            }
            self.hub.emit(self.run_id, frame);
        }
    }
}

/// 哪些通知携带"要落库的 item 快照"。
/// 装配 verify 中间件（L3）：**判断在 harness，执行在数据面**。
///
/// `roostbot-agent` 只保留 `ScopedCheckRunner` trait 与中间件，跑 `cargo check` 的实现
/// 在 `roostbot-coding`（数据面），由这里注入。这样"harness 在宿主上起进程"这件事
/// 在编译期就不可表达——agent 没有 `tokio/process`。
fn verify_middleware(root: &std::path::Path) -> Option<Arc<dyn roostbot_agent::Middleware>> {
    use roostbot_agent::verify::{VerifyConfig, VerifyMiddleware};

    let config = VerifyConfig::from_env(root.to_path_buf());
    if !config.enabled() {
        return None;
    }
    let runner = Arc::new(roostbot_coding::verify::CargoCheckRunner::new(
        root.to_path_buf(),
    ));
    Some(Arc::new(VerifyMiddleware::with_runner(config, runner)))
}

fn persistable_item(notification: &Notification) -> Option<Item> {
    match notification {
        Notification::ItemStarted { item }
        | Notification::ItemUpdated { item }
        | Notification::ItemCompleted { item } => Some(item.clone()),
        Notification::ItemDelta { .. }
        | Notification::TurnStarted { .. }
        | Notification::InboxSpliced { .. }
        // issue #122：`retry` 是恢复建议，不是历史事实；不进 items。
        | Notification::Retry { .. }
        // issue #196：内容心跳只走传输层，不是历史事实。
        | Notification::Heartbeat { .. }
        // issue #187：降级是回合内的事件，不是历史 item（与 `retry` 同口径）。
        | Notification::ModelFallback { .. }
        // issue #325：来源只走 SSE 传输层；不写 items 历史，也不进模型上下文。
        | Notification::Provenance(_)
        // issue #180：workflow 进度帧只走 SSE，不是线程 item。
        | Notification::WorkflowStarted { .. }
        | Notification::WorkflowStepStarted { .. }
        | Notification::WorkflowStepDone { .. }
        | Notification::WorkflowLog { .. }
        | Notification::WorkflowCompleted { .. }
        | Notification::WorkflowFailed { .. }
        | Notification::WorkflowCancelled { .. }
        // issue #306：`subagent_*` 是父 run 上的传输层卡片帧，不是历史 item
        // （子代理的真相在子线程历史里）。
        | Notification::SubAgentStarted { .. }
        | Notification::SubAgentToolCall { .. }
        | Notification::SubAgentToolResult { .. }
        | Notification::SubAgentMessage { .. }
        | Notification::SubAgentStatus { .. }
        | Notification::SubAgentDone { .. }
        | Notification::TurnCompleted { .. } => None,
    }
}

/// 构造用户的 home 工作区（`ensure_home` 会按用户去重，幂等）。
pub(crate) fn home_workspace(state: &AppState, user_id: &str) -> roostbot_protocol::Workspace {
    let workspace_id = roostbot_core::WorkspaceId::now();
    let dir_name = crate::workspace_names::HOME_DIR_NAME.to_owned();
    roostbot_protocol::Workspace {
        id: workspace_id,
        owner_id: user_id.to_owned(),
        name: "home".to_owned(),
        description: None,
        access: roostbot_protocol::workspace::WorkspaceAccess::WorkspaceWrite,
        computer_id: None,
        root_path: state
            .workspace_root_parts(workspace_id, user_id, &dir_name)
            .to_string_lossy()
            .into_owned(),
        dir_name,
        status: roostbot_protocol::workspace::WorkspaceStatus::Ready,
        created_at: String::new(),
        updated_at: String::new(),
    }
}

/// 写一条**用户级变更流**事件（`GET /users/me/thread-events`）。
///
/// 尽力而为：feed 不是真相（真相是 items，见 ADR 0003），写失败只记日志，
/// 绝不让"事件流没写进去"把一次正常的回合或线程创建变成 500。
///
/// 传 `&dyn UserCenterStore` 而不是 `&AppState`：回合在后台 task 里跑，
/// 那里拿不到 `AppState`（也不该依赖整个状态），只借出需要的那一个存储。
pub(crate) async fn record_thread_event(
    store: &dyn UserCenterStore,
    user_id: &str,
    thread_id: ThreadId,
    kind: ThreadEventKind,
    payload: serde_json::Value,
) {
    let thread = thread_id.to_string();
    let event = NewThreadEvent {
        user_id,
        thread_id: &thread,
        kind,
        payload,
    };
    if let Err(err) = store.record_thread_event(event).await {
        tracing::warn!(%thread_id, error = %err, "线程事件写入失败（变更流尽力而为）");
    }
}

/// 这条线程的**角色提示词**（issue #190 第 4 条）。非子代理 / 未知角色 → `None`。
///
/// 角色名存在 `settings.metadata.subagent.role`（spawn 时写入），正文来自
/// 编在二进制里的角色目录；两者分开是为了"改角色目录不需要改线程数据"。
fn subagent_role(
    thread: &roostbot_protocol::Thread,
) -> Option<&'static crate::subagent_roles::RolePreset> {
    let name = thread
        .settings
        .metadata
        .as_ref()
        .and_then(|meta| meta.subagent.as_ref())?
        .role
        .as_str();
    crate::subagent_roles::get(name)
}

/// 这条线程的角色提示词（上面那个 preset 的一段）。空 / 没有 → `None`。
fn subagent_role_prompt(thread: &roostbot_protocol::Thread) -> Option<&'static str> {
    let role = subagent_role(thread)?;
    (!role.role_prompt.trim().is_empty()).then_some(role.role_prompt.as_str())
}

/// 这条线程的**独立工作目录**（issue #190 第 5 条）。空 / 非子代理 → `None`。
fn subagent_work_dir(thread: &roostbot_protocol::Thread) -> Option<String> {
    let dir = thread
        .settings
        .metadata
        .as_ref()
        .and_then(|meta| meta.subagent.as_ref())?
        .dir
        .trim();
    (!dir.is_empty()).then(|| dir.to_owned())
}

/// 会话级 system / Bot 身份 / 投资画像 / 技能清单的落库（T8b 头部不变量 +
/// issue #26 / #57）。
///
/// 写点固定在 `persist_turn_start` **之前**：item 的写入顺序就是历史顺序。
/// - 会话级 system 必须排在第一条 user 之前；
/// - Bot 身份、投资画像与技能清单更新必须排在本轮 user 之前，否则下一轮投影会
///   把更新挪到 user 之后，"第二回合以上一回合为前缀"就断了。
///
/// 正文顺序固定为 **基础提示 → 记忆规则 → 引用/输出规则 → 运行时上下文 →
/// Bot 身份 → 投资画像 → 技能清单**（见
/// [`crate::system_prompt::render_session`]）。身份段来自这一轮命中的
/// `bot`；`None`（legacy 线程）不注入空段。
///
/// 行为（字段语义）：`ThreadSettings.skills_hash` 名字沿用历史，但 hash 的
/// 其实是**整条会话 system**（基础提示 + 身份 + 画像 + 清单），不是只有清单。
/// 它是"上一份注入内容"的快速比较；`last_system_message` 的正文是它丢失时的
/// 字节兜底。因此身份/persona 变化和清单变化走同一条追加路径。
///
/// - 线程里还没有 `system_message` → 写第一条（会话级头部，之后**永不改写**）；
/// - 已有，且本轮整条 system 与 `skills_hash` / 最后一条 system 文本不同 →
///   **追加**一条（in-history append，不改头部）；
/// - 没变 → 不写（头部逐字节不变的核心）。
///
/// 尽力而为：读线程 / 工作区 / 偏好、物化、写库任何一步失败都只记日志，不拦
/// 回合；偏好读失败时**整轮跳过**，不能把"读不到"当成"用户没有设置"写进历史。
///
/// 技能清单算不出来时（没有工作区 / 工作区读不到）**不写稳定段**，但每回合的
/// 时间戳照写——它独立于清单，也不声称任何关于技能的事实。
///
/// 返回值是**本回合可用技能名**（小写规范名，去重排序），给读触发中间件当
/// "已知技能"集合用（issue #92）：读到不在清单里的名字不记录。只有"确实算出了
/// 清单"才返回 `Some`——线程/工作区读不到时返回 `None`，调用方因此不会在装配
/// 失败的一轮回记录读触发。清单本身没变化（不追加 system）时也照常返回技能名。
pub(crate) async fn sync_session_system(
    state: &AppState,
    thread_id: ThreadId,
    turn_id: TurnId,
    run_id: RunId,
    bot: Option<&Bot>,
) -> Option<Vec<String>> {
    let thread = match state.stores.thread.load_thread(thread_id).await {
        Ok(thread) => thread,
        Err(err) => {
            tracing::warn!(%thread_id, error = %err, "读线程失败，跳过会话 system");
            return None;
        }
    };
    let thread = thread.as_ref()?;
    let bot_owner = bot.map(|bot| bot.user_id.clone());
    // 技能白名单 = 身份的白名单 + 角色预载技能（issue #190）。预载的名字必须出现在
    // 技能清单里，模型才知道它们存在；`spawn_run` 里对文件面做的是同一件事。
    // 技能清单与偏好互不依赖：各算一次，缺哪个就跳过哪一部分。
    let whitelist = crate::system_prompt::merge_role_skills(
        bot.map(|bot| bot.skills.clone()).unwrap_or_default(),
        subagent_role(thread),
    );
    // `None` = 清单没算出来（工作区读不到等）：不能当成"没有技能"追加清除消息。
    let entries = turn_skill_prompt(state, thread, bot_owner.as_deref(), &whitelist).await;
    // 用户偏好读**一次**：投资画像（issue #26）与时区（issue #188）都从这里来。
    // 没设置 → 空对象；读失败 → 本轮不写稳定段（避免把存储抖动变成一条
    // "没有画像 / 没有时区"的头部）。
    let preferences = match session_preferences(state, thread_id).await {
        Ok(preferences) => Some(preferences),
        Err(err) => {
            tracing::warn!(%thread_id, error = %err, "读用户偏好失败，本回合跳过会话 system");
            None
        }
    };
    // 时区在头部与时间戳里必须一致，所以只在这里校验一次（非法值当作没设置）。
    let timezone = preferences.as_ref().and_then(|payload| {
        crate::runtime_context::normalize_timezone(crate::routes::users::preference_text(
            payload, "timezone",
        ))
    });
    let Some(entries) = entries else {
        // 清单算不出来：稳定段与技能名都不写（不把"读不到"写成"没有技能"），
        // 但**每回合的时间戳照写**——它是独立于技能清单的时间事实。
        if preferences.is_some() {
            append_turn_stamp(state, thread_id, turn_id, run_id, timezone.as_deref()).await;
        }
        return None;
    };
    // 读触发校验集合：清单里有的名字才允许记录（未知 / 停用 / 被白名单排除的不记）。
    let mut known: Vec<String> = entries
        .iter()
        .map(|entry| entry.name.to_lowercase())
        .collect();
    known.sort();
    known.dedup();
    let Some(preferences) = preferences else {
        // 偏好读失败：连画像/时区都不写，但"这一轮哪些技能可用"仍然可信。
        return Some(known);
    };
    let profile = crate::investing_profile::render(&preferences);
    // 运行时上下文稳定段（issue #188）：工作区 / 时区与相对日期规则 / 记忆索引 /
    // 任务目录。**绝对时间不在这一段**（见 `crate::runtime_context` 的模块文档）。
    let runtime = match session_runtime_context(state, thread, bot, timezone.as_deref()).await {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::warn!(%thread_id, error = %err, "读工作区失败，本回合跳过会话 system");
            return Some(known);
        }
    };
    // MCP 能力段（issue #256）：启用的 server 的 description/instruction 是用户提供
    // 的数据，拼进运行时上下文而不是改写 prompt 段注册表。发现结果（summary vs
    // detailed 的工具清单）变化会改变这一段，由下面的整条 system hash 收口。
    let runtime = {
        let capabilities =
            crate::mcp_surface::workspace_capability_section(state, thread.workspace_id).await;
        match capabilities {
            Some(section) => Some(match runtime {
                Some(runtime) => format!("{runtime}{section}"),
                None => section,
            }),
            None => runtime,
        }
    };
    // 会话 system = **基础提示 + 运行时上下文 + Bot 身份 + 子代理角色 + 画像 + 技能清单**
    // （一条，段顺序见 `system_prompt::SEGMENTS`）。
    // 身份段让模型知道"这一轮以谁的名义说话"（issue #57）；没有 bot 的 legacy
    // 线程保持旧字节（不注入空段）。persona 变化走下面的整条 system 比较：
    // 头部永不改写，只在历史里追加。
    let identity = bot.map(crate::system_prompt::BotIdentity::from_bot);
    let skills = crate::skills_prompt::render_skills_prompt(&entries);
    // issue #190：子代理的角色预设与独立工作目录。只有子代理线程有这一段，
    // 普通线程的字节因此与引入之前逐字节一致（前缀缓存不受影响）。
    let subagent = crate::system_prompt::render_subagent_section(
        subagent_role_prompt(thread),
        subagent_work_dir(thread).as_deref(),
    );
    let rendered = std::sync::Arc::new(crate::system_prompt::render_session_full(
        identity,
        profile.as_deref(),
        runtime.as_deref(),
        skills.as_deref(),
        subagent.as_deref(),
    ));
    // 单条查询，不读整条线程：这里只要"上一次注入的**稳定段**正文"。
    //
    // 跳过 `[System context update]` 时间戳：它也是 system_message，但不是"上一份
    // 注入正文"。若把它当兜底（`skills_hash` 写失败时的那条路），下一回合会以为
    // 头部变了，把整条稳定段重复追加一次。
    let last_injected = match state
        .stores
        .thread
        .last_system_message(thread_id, Some(crate::runtime_context::STAMP_MARKER))
        .await
    {
        Ok(text) => text,
        Err(err) => {
            tracing::warn!(%thread_id, error = %err, "读上次会话 system 失败，按 hash 判断");
            None
        }
    };
    let previous_hash = thread.settings.skills_hash.as_deref();
    // 稳定段没变时**不能提前 return**：本回合的时间戳还要写（它不受 hash 门控）。
    let stable = crate::skills_prompt::skills_append(
        previous_hash,
        last_injected.as_deref(),
        Some(rendered.as_str()),
    );
    if let Some(text) = stable {
        let item = Item {
            seq: None,
            id: ItemId::now(),
            turn_id,
            status: ItemStatus::Completed,
            kind: ItemKind::SystemMessage { text: text.clone() },
        };
        if let Err(err) = state
            .stores
            .thread
            .append(thread_id, ThreadEvent::ItemUpserted { run_id, item })
            .await
        {
            tracing::warn!(%thread_id, error = %err, "会话 system 落库失败，本回合不注入");
            return Some(known);
        }
        if let Err(err) = state
            .stores
            .thread
            .set_skills_hash(thread_id, &crate::skills_prompt::content_hash(&text))
            .await
        {
            // 失败不致命：下一回合靠"最后一条 system 文本"的兜底比较，不会重复追加。
            tracing::warn!(%thread_id, error = %err, "会话 system hash 写入失败（用文本兜底）");
        }
    }
    append_turn_stamp(state, thread_id, turn_id, run_id, timezone.as_deref()).await;
    Some(known)
}

/// 每回合的**绝对时间戳**（issue #188：回合 system 里要有当前时间/时区）。
///
/// 为什么单独一条、而不是并进稳定段：稳定段被 `skills_hash` 门控，把"22:18"
/// 放进去就等于每回合把整条 system 重新追加一遍。单独追加一条小的
/// `[System context update]` 既满足"每回合都有当前时间"，也保住"内容没变就一个
/// 字节都不追加"（前缀缓存）。标记已在 `prefix_diag::EPHEMERAL_MARKERS` 里，
/// 前缀诊断不会把它算进稳定前缀。
///
/// 同一分钟内的重试（同一时刻的时间戳）不重复写：与**含时间戳**的最后一条
/// system 逐字节比较。它也因此与"本回合是否追加了稳定段"无关——刚追加的稳定段
/// 一定不等于时间戳。
///
/// 单独一个函数还有一个原因：技能清单算不出来时（没有工作区 / 工作区读不到）
/// 稳定段跳过，但**时间戳照写**——它不依赖清单，也不声称任何关于技能的事实。
async fn append_turn_stamp(
    state: &AppState,
    thread_id: ThreadId,
    turn_id: TurnId,
    run_id: RunId,
    timezone: Option<&str>,
) {
    let (zone, local) = crate::runtime_context::localize(chrono::Utc::now(), timezone);
    let stamp = crate::runtime_context::render_turn_stamp(local, &zone);
    let same_as_last = match state
        .stores
        .thread
        .last_system_message(thread_id, None)
        .await
    {
        Ok(text) => text.as_deref() == Some(stamp.as_str()),
        Err(err) => {
            tracing::warn!(%thread_id, error = %err, "读最后一条 system 失败，按需写入时间戳");
            false
        }
    };
    if same_as_last {
        return;
    }
    let item = Item {
        seq: None,
        id: ItemId::now(),
        turn_id,
        status: ItemStatus::Completed,
        kind: ItemKind::SystemMessage { text: stamp },
    };
    if let Err(err) = state
        .stores
        .thread
        .append(thread_id, ThreadEvent::ItemUpserted { run_id, item })
        .await
    {
        tracing::warn!(%thread_id, error = %err, "本回合时间戳落库失败（本回合没有当前时间）");
    }
}

/// 线程 owner 的偏好原文（投资画像 + 时区都从这里渲染）。
///
/// 读失败向上抛：调用方要区分"用户没设置"（正常，空对象）与"存储读不到"
/// （异常，整轮跳过），否则一次抖动会追加一条错误的"无画像 / 无时区"头部。
async fn session_preferences(
    state: &AppState,
    thread_id: ThreadId,
) -> Result<serde_json::Value, roostbot_store::StoreError> {
    let Some(user_id) = state.stores.thread.owner(thread_id).await? else {
        return Ok(serde_json::Value::Object(serde_json::Map::new()));
    };
    state.stores.user.get_preferences(&user_id).await
}

/// 运行时上下文的**稳定段**（issue #188）= 工作区 + 时区规则 + 记忆索引 + 任务目录。
///
/// 只有"读工作区"会向上抛（与 `turn_skill_prompt` 同一条语义：读不到工作区本回合
/// 不写 system）；索引文件读失败只记日志并**跳过那一层**——那不是"这层没有记忆"，
/// 只是这次没注进去，下一回合会再试。
///
/// 记忆根与 HTTP 面（`routes::memory::tier_fs`）同一份解析：用户层 =
/// `MemoryStore::user_root(owner)`（挂载点 `.agents/user`），工作区层 =
/// `MemoryStore::workspace_root(工作区根)`（挂载点 `.agents/workspace`）。
/// 归属身份与文件工具一致：这一轮 bot 的主人优先，没有身份才是工作区主人。
async fn session_runtime_context(
    state: &AppState,
    thread: &roostbot_protocol::Thread,
    bot: Option<&Bot>,
    timezone: Option<&str>,
) -> Result<Option<String>, roostbot_store::StoreError> {
    let thread_id = thread.id;
    let Some(workspace) = state.stores.workspace.get(thread.workspace_id).await? else {
        // 没有工作区（房间回合等没有工作区上下文的路径）：只留时钟与任务目录。
        return Ok(crate::runtime_context::render(
            &crate::runtime_context::RuntimeContext {
                workspace: None,
                timezone,
                memory: Vec::new(),
                scratchpad: true,
            },
        ));
    };
    let root = state.workspace_root(&workspace);
    // 命令的默认工作目录：local 是宿主路径，容器是挂载点（与 `run_command` 同一份解析）。
    let cwd = match state.sandbox.as_ref() {
        Some(provider) => crate::sandbox::default_cwd(provider.kind(), &root),
        None => root.to_string_lossy().into_owned(),
    };
    // 记忆索引：**只读 `memory.md` 这个索引文件**，细节文件永远不自动读。
    let owner = bot.map_or_else(|| workspace.owner_id.clone(), |bot| bot.user_id.clone());
    let scopes = crate::bot_resolver::memory_scopes(bot);
    let allows = |scope: &str| scopes.is_empty() || scopes.iter().any(|item| item == scope);
    let mut memory = Vec::new();
    if allows("user") {
        let tier = state.stores.memory.user_root(&owner);
        if let Some(index) = read_memory_index(
            thread_id,
            &[
                (
                    crate::runtime_context::USER_MEMORY_INDEX,
                    tier.join(crate::runtime_context::MEMORY_INDEX_FILE),
                    tier.clone(),
                ),
                (
                    crate::runtime_context::USER_MEMORY_INDEX_NESTED,
                    tier.join(format!(
                        "memory/{}",
                        crate::runtime_context::MEMORY_INDEX_FILE
                    )),
                    tier.clone(),
                ),
            ],
            "跨工作区的用户级",
        ) {
            memory.push(index);
        }
    }
    if allows("workspace") {
        // dsalpa's workspace index: a short `agent.md` at the root names the
        // tasks and where their reports live. It is injected like a memory
        // index — only the index, never the report bodies it points at.
        if let Some(index) = read_memory_index(
            thread_id,
            &[("agent.md", root.join("agent.md"), root.clone())],
            "工作区索引",
        ) {
            memory.push(index);
        }
        let tier = state.stores.memory.workspace_root(&root);
        if let Some(index) = read_memory_index(
            thread_id,
            &[
                (
                    crate::runtime_context::WORKSPACE_MEMORY_INDEX,
                    tier.join(crate::runtime_context::MEMORY_INDEX_FILE),
                    tier.clone(),
                ),
                (
                    crate::runtime_context::WORKSPACE_MEMORY_INDEX_NESTED,
                    tier.join(format!(
                        "memory/{}",
                        crate::runtime_context::MEMORY_INDEX_FILE
                    )),
                    tier.clone(),
                ),
                // dsalpa 布局（issue #188 原文点名的那条）：它挂在**工作区根**下，
                // 所以越界检查用工作区根；注入范围仍跟 `workspace` scope。
                (
                    crate::runtime_context::WORKSPACE_MEMORY_INDEX_DSALPHA,
                    root.join(format!(
                        ".agents/memory/{}",
                        crate::runtime_context::MEMORY_INDEX_FILE
                    )),
                    root.clone(),
                ),
            ],
            "当前工作区",
        ) {
            memory.push(index);
        }
    }
    Ok(crate::runtime_context::render(
        &crate::runtime_context::RuntimeContext {
            workspace: Some(crate::runtime_context::WorkspaceContext {
                name: &workspace.name,
                description: workspace.description.as_deref().unwrap_or_default(),
                root: &cwd,
            }),
            timezone,
            memory,
            scratchpad: true,
        },
    ))
}

/// 按候选顺序读一层记忆索引：命中**第一个存在且有内容**的文件。
///
/// 读失败（权限 / IO）⇒ `None` 并记日志：这一层本回合不注入，但绝不写成
/// "没有记忆"——`unavailable` 与 `empty` 不能折成同一个值。
fn read_memory_index(
    thread_id: ThreadId,
    candidates: &[(&'static str, std::path::PathBuf, std::path::PathBuf)],
    label: &'static str,
) -> Option<crate::runtime_context::MemoryIndex> {
    for (display, path, root) in candidates {
        match crate::runtime_context::read_index(root, path) {
            Ok(Some(content)) => {
                return Some(crate::runtime_context::MemoryIndex::at(
                    display, label, content,
                ));
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(
                    %thread_id,
                    path = %path.display(),
                    error = %err,
                    "读记忆索引失败，本回合跳过这一层"
                );
                return None;
            }
        }
    }
    None
}

/// 读历史：读 items → 投影成模型消息。
///
/// 线程已由调用方校验通过后幂等创建，这里**不再**创建 ——
/// 模型校验失败（400）的请求不应该在存储里留下空线程。
///
/// 返回 `(历史消息, 本轮 turn.index)`。历史窗口由 [`ProjectionPolicy::default`] 决定。
pub(crate) async fn load_history(
    state: &AppState,
    thread_id: ThreadId,
) -> Result<(Vec<Message>, u32), ApiError> {
    // **投影窗口**而不是全量：长线程上 `load` 会读满 5000 条（~1.6MB / 32ms），
    // 而投影只保留最近 `max_messages` 条。窗口由存储层负责把会话级 system 补回来。
    let stored = state
        .stores
        .thread
        .load_tail(thread_id, roostbot_history::PROJECTION_WINDOW_ITEMS)
        .await?;
    let mut history = roostbot_history::project(&stored.items, &ProjectionPolicy::default());
    // 图片引用 → data URL：只解析最近 N 张（`images::MAX_CONTEXT_IMAGES`），
    // 老图只留引用（前端仍可显示）。投影层不读文件，这一层负责 IO。
    if let Some(thread) = &stored.thread {
        crate::images::resolve_history_images(state, thread.workspace_id, &mut history).await;
    }
    // turn_index 只用于展示序号；窗口外的 turn 数不重要，取"至少这么多"即可。
    let turn_index = u32::try_from(stored.turns.len())
        .unwrap_or(u32::MAX)
        .saturating_add(1);
    Ok((history, turn_index))
}

/// **被中断那一步**的推理正文（审批续跑要把它补进 assistant 消息）。
///
/// 只读投影窗口内的尾巴：被中断的那一步就在最近几条 item 里。
///
/// 为什么不能只取"窗口里最后一条 `Reasoning`"：被中断那步要是压根没产生推理
/// （非思考模型 / 模型没想），最后一条就属于**更早的一步**。挂上去不会 400
/// （DeepSeek 只校验"有没有"），但等于把上一步的思考塞给这一步。
///
/// 两个边界，反向扫到就停，与 `roostbot_history::project` 的
/// `pending_reasoning` 边界保持一致：
/// - `ToolResult`：被中断那步的工具还没执行、不会有结果，扫到就说明跨过了步；
/// - `UserMessage`：扫到就说明跨过了轮——上一轮"只留下推理、没有结果"（半途
///   取消 / 模型报错）时，那段推理属于上一轮的模型步，不能借给这一轮。
async fn last_reasoning_text(state: &AppState, thread_id: ThreadId) -> Option<String> {
    let stored = state
        .stores
        .thread
        .load_tail(thread_id, roostbot_history::PROJECTION_WINDOW_ITEMS)
        .await
        .ok()?;
    stored
        .items
        .iter()
        .rev()
        .take_while(|item| {
            !matches!(
                item.kind,
                ItemKind::ToolResult { .. } | ItemKind::UserMessage { .. }
            )
        })
        .find_map(|item| match &item.kind {
            ItemKind::Reasoning { text } if !text.is_empty() => Some(text.clone()),
            _ => None,
        })
}

/// 起跑前先把 turn 与用户消息落库（同步 await）。
///
/// 必须在返回 202 **之前**完成：否则紧接着的第二个 POST / GET 可能读到旧历史
/// （第一轮的 user item 还没写入），多轮对话在快节奏客户端上会偶发丢轮。
pub(crate) async fn persist_turn_start(
    state: &AppState,
    thread_id: ThreadId,
    run_id: RunId,
    turn: Turn,
    user_item: Option<Item>,
) -> Result<(), ApiError> {
    state
        .stores
        .thread
        .append(thread_id, ThreadEvent::TurnStarted(turn))
        .await?;
    // 续跑回合没有 user item（`None`）：历史里已经有那条用户消息，
    // 续跑要的是"接着工具结果往下说"。
    if let Some(user_item) = user_item {
        state
            .stores
            .thread
            .append(
                thread_id,
                ThreadEvent::ItemUpserted {
                    run_id,
                    item: user_item,
                },
            )
            .await?;
    }
    Ok(())
}

/// 起跑一个回合的输入（字段多，打包成一个结构体：`spawn_run` 的签名保持可读，
/// 也避免"参数多到只能靠位置记"的接线错误）。
pub(crate) struct RunStart {
    pub thread_id: ThreadId,
    /// 线程所属工作区（direct 工具面按它读 server / 快照 / vault）。
    ///
    /// `None`：这条起跑路径还没有工作区上下文（房间回合；与 T6 的 vault 发布
    /// 是同一处限制）。此时 direct 工具面不装配，`ptc` / 内置工具不受影响。
    pub workspace_id: Option<WorkspaceId>,
    pub run_id: RunId,
    pub turn_id: TurnId,
    /// 已投影好的历史（不含本轮的 user 消息，`prompt` 会追加上去）。
    pub history: Vec<Message>,
    /// 用户这一轮说的话；`None` = **续跑回合**（不追加 user 消息）。
    pub prompt: Option<String>,
    /// 随本轮 user 消息进上下文的图片（data URL 已编好）。空 = 纯文本。
    ///
    /// 与 `prompt` 同时存在：图片属于**当前回合**，不进 prefix 缓存里的系统消息；
    /// 下一轮由 `load_history` 从 item 引用重新解析（只带最近 N 张）。
    pub prompt_images: Vec<roostbot_agent::message::MessageImage>,
    /// 续跑开头要补结果的工具调用（审批作答后）；空 = 普通回合。
    pub resume: Vec<roostbot_agent::engine::ResumeCall>,
    /// 本轮点名使用的技能正文（已解析、已剥 frontmatter）；空 = 不带技能。
    ///
    /// 注入落点见 `message_skills` 的模块文档：历史**尾部**追加一条临时消息，
    /// 不落 items、不是 system、不进 prefix 缓存。
    pub skills: Vec<crate::message_skills::InjectedSkill>,
    /// 本回合**可用技能名**（小写规范名），由 `sync_session_system` 算出（issue #92）。
    ///
    /// 读触发中间件用它当"已知技能"集合：`read_file` 读到
    /// `.agents/skills/<name>/SKILL.md` 且 `name` 在这个集合里才记「已加载」。
    /// `None` = 没算出来 / 这条起跑路径没有技能清单（测试装配）：**不记录**
    /// 读触发，避免把装配失败或身份缺失当成本回合"没有任何技能可用"。
    pub known_skills: Option<Vec<String>>,
    /// 本轮带进来的排队文件评论（issue #198）；空 = 没有。
    ///
    /// 与技能同一落点：历史尾部一条临时消息（见 `message_comments` 的模块文档）。
    /// 评论在起跑前已被领走（`delivery = sent`），这里只负责渲染。
    pub comments: Vec<crate::message_comments::InjectedComment>,
    /// 用户发送这批评论时的阅读位置（issue #239；只有"立即发送"路径有）。
    ///
    /// `None` = 排队领取（下一次 send 自动带走），没有用户当下的阅读位置可带。
    pub comment_reading: Option<crate::message_comments::CommentReading>,
    pub model: Arc<dyn Model>,
    /// 这一轮模型的上下文窗口（`models.json` 的 `context_window`）。
    ///
    /// 用来推导压缩预算；不在这里再查目录，避免"起跑时的模型"与"压缩时的窗口"
    /// 来自两次解析（目录可能刚被改过）。
    pub context_window: u32,
    /// 这一轮的身份（批次 6b）；`None` = 没有 bot 层（legacy 行为）。
    pub bot: Option<Bot>,
    /// 本回合发布过的 vault 文件；run 结束时删除（`None` = 没有发布）。
    pub vault_file: Option<std::path::PathBuf>,
    /// 本回合的授权快照（网关签发的 token + claims）。`None` = 这一轮没走网关
    /// （dev 的进程内 vault 发布 / 未接网关的测试装配），工具权限回退到 bot 行。
    ///
    /// **不含 vault 明文**：明文只写进 run 目录的文件（见 `vault::PreparedRun`）。
    pub grant: Option<crate::gateway::RunGrant>,
    /// 本回合来源（`runs_started_total{source}`）：thread / room / dm / automation。
    pub source: roostbot_telemetry::RunSource,
    /// 模型身份：provider 与目录 key（**不是**用户输入，基数有限）。
    ///
    /// 只用于 `model_*` 指标 label；模型句柄本身仍是 `model`。
    pub provider: String,
    pub model_key: String,
    /// 模型用量来源（issue #229）：普通线程 `None`，子代理线程 `"subagent"`。
    pub usage_source: Option<String>,
    /// 降级链（issue #187）：主模型失败且可降级时按顺序尝试。空 = 不降级。
    pub fallbacks: Vec<TurnModelFallback>,
    /// 子代理的角色预设（issue #190 第 4 条）。`None` = 普通线程 / 未知角色。
    ///
    /// 在这里传而不是在 `spawn_run` 里再查一次：`start_turn` 已经读过线程设置，
    /// 而 `spawn_run` 是**同步**装配（工具面必须在后台任务里算，见它的文档）。
    pub role: Option<&'static crate::subagent_roles::RolePreset>,
    /// 这条线程是不是**后台子代理**（`parent_thread_id` 非空）。
    ///
    /// 后台 run 没有人守着审批 / 问题卡，因此工具面与审批门的语义不同
    /// （issue #309）：移除 `ask_user`，需要人工确认的动作直接拒绝。
    pub background_subagent: bool,
}

/// 起跑用的模型句柄 + 身份：房间与线程两条路径共用。
pub(crate) struct TurnModel {
    pub model: Arc<dyn Model>,
    pub context_window: u32,
    pub provider: String,
    pub key: String,
}

/// 降级链上的一跳（issue #187）：已构造好的模型 + 它自己的指标身份。
///
/// 为什么要"自己的"：`TimedModel` 在 `spawn_run` 里把 provider / model_key 绑成
/// 指标 label。如果整条链共用一个句柄，降级之后的 `model_calls_total` /
/// `model_duration` 会全部记在主模型名下——降级观测直接变成假数据。
pub(crate) struct TurnModelFallback {
    pub model: Arc<dyn Model>,
    pub provider: String,
    pub key: String,
}

/// 把解析好的降级链构造成可跑的模型。
///
/// 失败语义刻意不对称：
/// - **主模型**构造失败 = 起跑失败（与引入降级前逐字一致，调用方照旧报
///   `model_init_failed` / `BotError`）；
/// - **候选**构造失败只 `warn!` 跳过：候选存在的意义就是兜底，兜不住不该把
///   一个本来能跑的回合拖垮。
pub(crate) fn build_turn_chain(
    state: &AppState,
    chain: crate::catalog::ResolvedChain,
) -> Result<(TurnModel, Vec<TurnModelFallback>), roostbot_agent::model::ModelError> {
    let crate::catalog::ResolvedChain { primary, fallbacks } = chain;
    let context_window = primary.context_window;
    let provider = primary.provider.clone();
    let key = primary.key.clone();
    let model = state.model_factory.build(&primary)?;
    let mut built = Vec::with_capacity(fallbacks.len());
    for candidate in fallbacks {
        match state.model_factory.build(&candidate) {
            Ok(model) => built.push(TurnModelFallback {
                model,
                provider: candidate.provider,
                key: candidate.key,
            }),
            Err(err) => tracing::warn!(
                model = %candidate.key,
                error = %err,
                "降级候选构造失败，跳过"
            ),
        }
    }
    Ok((
        TurnModel {
            model,
            context_window,
            provider,
            key,
        },
        built,
    ))
}

/// 毫秒 → 秒（指标口径）。毫秒值远小于 f64 精度上限，转换无损可忽略。
#[allow(clippy::cast_precision_loss)]
fn ms_to_seconds(ms: u64) -> f64 {
    ms as f64 / 1_000.0
}

/// 一回合最多几步模型循环（`ROOSTBOT_MAX_STEPS`，默认 50）。
///
/// 以前硬编码为 4：一次「建 5 个 Bot」的请求会在第 5 步直接以
/// `step limit` 失败，前端只看到一句 "Failed to send message"。
/// 上限存在的意义是防止模型无限循环，不是限制正常的多工具任务。
fn max_steps() -> u32 {
    let Some(raw) = std::env::var("ROOSTBOT_MAX_STEPS").ok() else {
        return DEFAULT_MAX_STEPS;
    };
    let Some(steps) = raw.trim().parse::<u32>().ok() else {
        tracing::warn!(value = %raw, "ROOSTBOT_MAX_STEPS 不是合法整数，用默认 {DEFAULT_MAX_STEPS}");
        return DEFAULT_MAX_STEPS;
    };
    let clamped = steps.clamp(1, 500);
    if clamped != steps {
        tracing::warn!(
            value = steps,
            clamped,
            "ROOSTBOT_MAX_STEPS 超出 1..=500，已归一"
        );
    }
    clamped
}

/// 回合墙钟上限（`ROOSTBOT_TURN_WALL_CLOCK_SECS`，0/缺省 = 关闭）。
///
/// 只在回合边界检查（工具执行中不打断），超限给结构化 stopped。
fn turn_wall_clock() -> Option<Duration> {
    let raw = std::env::var("ROOSTBOT_TURN_WALL_CLOCK_SECS").ok()?;
    let Ok(secs) = raw.trim().parse::<u64>() else {
        tracing::warn!(value = %raw, "ROOSTBOT_TURN_WALL_CLOCK_SECS 不是合法秒数，忽略");
        return None;
    };
    if secs == 0 {
        return None;
    }
    Some(Duration::from_secs(secs))
}

/// 默认步数：足够一个多工具回合（建多个 Bot / 批量取数 / 反复校验）。
const DEFAULT_MAX_STEPS: u32 = 50;

/// `turn_status` 的指标 label（与协议里的 `snake_case` 一致）。
fn turn_status_label(status: TurnStatus) -> &'static str {
    match status {
        TurnStatus::Running => "running",
        TurnStatus::Completed => "completed",
        TurnStatus::Failed => "failed",
        TurnStatus::Cancelled => "cancelled",
        TurnStatus::Interrupted => "interrupted",
    }
}

/// 回合结束日志。
///
/// 用量逐字段展开而不是 `?usage`：缓存读/写是"前缀缓存有没有命中"的唯一证据，
/// 必须能直接用 `cache_read_tokens=...` 检索；`?outcome` 会把它们埋进 Debug 树里。
/// `hit_ratio` 与 `Usage::cache_hit_ratio` 同源，低于引擎的告警线时这里再 `WARN`
/// 一次（引擎在 `roostbot-agent` 里，日志字段保持一致）。
fn log_turn_end(run_id: RunId, status: TurnStatus, usage: &Usage) {
    let hit_ratio = usage.cache_hit_ratio();
    tracing::info!(
        %run_id,
        status = ?status,
        input_tokens = usage.input_tokens,
        output_tokens = usage.output_tokens,
        cache_read_tokens = usage.cache_read_tokens,
        cache_write_tokens = usage.cache_write_tokens,
        usage_estimated = usage.estimated,
        hit_ratio = hit_ratio.unwrap_or(1.0),
        hit_ratio_known = hit_ratio.is_some(),
        "回合结束"
    );
    if hit_ratio.is_some_and(|ratio| ratio < roostbot_agent::engine::CACHE_HIT_RATIO_WARN) {
        tracing::warn!(
            %run_id,
            hit_ratio = hit_ratio.unwrap_or(0.0),
            input_tokens = usage.input_tokens,
            cache_read_tokens = usage.cache_read_tokens,
            "回合前缀缓存命中率低于告警线"
        );
    }
}

/// 在后台跑一个回合。
///
/// turn 与用户消息已经由 [`persist_turn_start`] 写好；这里只负责：引擎产生的 item
/// 由单条 mpsc 串行写库，回合结束后写 `TurnFinished`，保证 `GET /threads/{id}`
/// 在回合结束时一定能读到完整历史。
/// 把本地 provider 的相对工作区路径变成绝对路径。
///
/// `ROOSTBOT_DATA_DIR` 默认是 `./data`；执行器把它当 cwd，`execute_code` 再把
/// 工作区相对路径拼在 cwd 下，两者都相对就会叠成 `home/data/workspaces/...`。
fn absolute_workspace_path(path: std::path::PathBuf) -> std::path::PathBuf {
    if path.is_absolute() {
        return path;
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(&path))
        .unwrap_or(path)
}

pub(crate) fn spawn_run(state: &AppState, start: RunStart) {
    let RunStart {
        thread_id,
        workspace_id,
        run_id,
        turn_id,
        history,
        prompt,
        prompt_images,
        resume,
        skills,
        known_skills,
        comments,
        comment_reading,
        model,
        context_window,
        bot,
        vault_file,
        grant,
        source,
        provider,
        model_key,
        usage_source,
        fallbacks,
        role,
        background_subagent,
    } = start;
    let telemetry = state.telemetry.clone();
    telemetry.run_started(source);
    telemetry.run_running_inc();
    // 流式指标：时钟从"起跑"（≈ POST 校验完成）开始。第一帧 / 首 delta / 模型 / 工具 /
    // 落库的采样都汇到这一个 recorder——`Arc` 是因为 sink、writer、模型与工具装饰器
    // 会同时持有它（见 `crate::stream_metrics` 的模块文档：哪些是精确计时、哪些是帧时间）。
    let metrics = std::sync::Arc::new(MetricsRecorder::new());
    // 模型在这里换一层装饰器：`complete` / `stream` 逐次记墙钟，不需要改 `roostbot-agent`。
    // 压缩摘要复用同一个句柄，所以摘要的模型时间也计入本回合的 `model_ms`（它确实花了）。
    //
    // issue #229：`provider` 还等着进 `model_usage[].provider`，所以给 Engine 留一份。
    let usage_provider = provider.clone();
    let model: Arc<dyn Model> = std::sync::Arc::new(TimedModel::new(
        model,
        metrics.clone(),
        telemetry.clone(),
        provider,
        model_key.clone(),
    ));
    // 降级链（issue #187）：**每跳各自**包一层指标装饰器。降级到别的 provider 时
    // `model_calls_total{provider,model}` 记的是真正被调用的那个模型。
    let fallbacks: Vec<roostbot_agent::engine::FallbackModel> = fallbacks
        .into_iter()
        .map(|fallback| {
            let model: Arc<dyn Model> = std::sync::Arc::new(TimedModel::new(
                fallback.model,
                metrics.clone(),
                telemetry.clone(),
                fallback.provider.clone(),
                fallback.key.clone(),
            ));
            roostbot_agent::engine::FallbackModel {
                model,
                key: fallback.key,
                provider: fallback.provider,
            }
        })
        .collect();
    // AppState 是句柄（内部全是 Arc）：克隆一份给后台任务，避免整段 spawn 借用 &AppState。
    let state = state.clone();
    // **取消登记**：这是 HTTP 的 `POST …/interrupt` 与后台引擎之间的握手点。
    // 登记发生在返回 202 之前（spawn_run 返回后 handler 才回响应），所以客户端
    // 拿到响应时 interrupt 一定能打到这面 flag；回合结束无论成败都会移除。
    let cancellation = state.cancels.register(thread_id, run_id, turn_id);
    state.runs.open(thread_id, run_id);
    let hub: RunHub = state.runs.clone();
    let admission = state.admission.clone();
    let store: Arc<dyn ThreadStore> = state.stores.thread.clone();
    let user_center: Arc<dyn UserCenterStore> = state.stores.user_center.clone();
    // 执行面是否直接落在宿主上（local）：决定 `run_command` / `execute_code`
    // 是否加回审批名单（见 `sandbox::is_local_exec_surface` 与方案 §2）。
    let local_exec = crate::sandbox::is_local_exec_surface(&state);
    // 本回合的工具权限快照（#126）：**网关签发的 grant 是权威**。签发之后有人
    // 改了 bot 行、或改了部署的守卫名单，这一回合仍按签发时的权限跑——这就是
    // "短时授权"的全部意义。没有 grant 的路径（dev 的进程内 vault 发布、未接
    // 网关的测试装配）回退到起跑前的 bot 行，语义与 #126 之前一致。
    let turn_tools = grant.as_ref().map_or_else(
        || bot_resolver::TurnTools::from_bot(bot.as_ref(), local_exec),
        |grant| bot_resolver::TurnTools::from_claims(&grant.claims.tools),
    );
    // issue #190 第 4 条：角色预设只在**更窄**的方向上生效（白名单相交、黑名单并集，
    // 见 `TurnTools::with_role`）。角色什么都没写时返回原快照，一个字节都不改。
    let turn_tools = if let Some(role) = role {
        turn_tools.with_role(role)
    } else {
        turn_tools
    };
    if let Some(grant) = &grant {
        tracing::info!(
            %run_id,
            jti = %grant.claims.jti,
            exp = grant.claims.exp,
            guarded = turn_tools.guarded().len(),
            "本回合按 grant 的权限快照装配工具面"
        );
    }
    // 审批接线（契约 approvals.md §5/§6）：每个 run 一个 broker，
    // 它知道 thread/run/turn，等待时长由 `ROOSTBOT_APPROVAL_TIMEOUT_SECS` 决定（默认 300s）。
    // 守卫名单来自上面那份权限快照（grant 或 bot 行）。
    let approvals: Arc<dyn roostbot_store::ApprovalStore> = state.stores.approval.clone();
    let guarded_tools: Vec<String> = turn_tools.guarded().to_vec();
    // `run_command` 被守卫时要先审批，审批通过后工具内部不能再被 ExecPolicy 的
    // `Prompt` 拒一次（否则问完又反悔）。沙箱面没有人可问：隔离本身是边界，
    // `Prompt`（通常是含 shell 元字符的命令）直接放行，Forbidden 仍然拦。
    let run_command_preapproved = !local_exec
        || guarded_tools
            .iter()
            .any(|prefix| RUN_COMMAND_TOOL.starts_with(prefix.as_str()));
    let approval_timeout = Duration::from_secs(approval_broker::approval_timeout_secs());

    // 身份的三层装配都在**起跑前**算好，后台任务只拿结果：
    // 1. 工具面：在后台任务里**先注册批次 10 的执行面工具**，再按权限快照的
    //    allow / deny 过滤（见下方 `TurnTools::narrow`）。
    // 2. 审批档：`ask` / `edits` 需要批，`auto` / `full` 不批（策略仍在工具内生效）。
    // 3. 记忆范围与技能白名单：见下方 `memory_scopes`（这两项是**身份**，仍读 bot 行）。
    let memory_scopes = bot_resolver::memory_scopes(bot.as_ref());
    // 空 = 全部已启用技能（向后兼容），非空 = 白名单。
    // 技能白名单 = 身份的白名单 + 角色预载技能（issue #190 第 4 条）。
    // 与 `sync_session_system` 共用 `merge_role_skills`：技能清单与 `.agents/skills`
    // 的可见集合必须是同一份，否则清单里列了技能却读不到（或反过来）。
    let bot_skills = crate::system_prompt::merge_role_skills(
        bot.as_ref()
            .map(|bot| bot.skills.clone())
            .unwrap_or_default(),
        role,
    );
    // 用户记忆的根属于 **bot 的主人**（身份的记忆），没有身份时才退回工作区主人。
    let bot_owner = bot.as_ref().map(|bot| bot.user_id.clone());

    // 业务 span 的根：`http.request → run → model.call → tool.call → sandbox.exec`
    // （见 `docs/design/observability.md` §8）。**不是**请求 span（那是 tower-http 的
    // `http.request`），这里是回合级的：从起跑到终态落库，跨整个后台 task 持有。
    // `run_id` / `thread_id` 只进 span 字段，绝不进 metric label（§0 基数红线）。
    let run_span = tracing::info_span!(
        "run",
        run_id = %run_id,
        thread_id = %thread_id,
        source = source.as_str(),
    );

    // 内容心跳的活动时钟：与本回合的帧发射共享（sink 每发一帧 touch 一次）。
    let stream_activity = std::sync::Arc::new(crate::run_lease::StreamActivity::new());

    let run = async move {
        // 回合的 turn id 也进 scope：工具要按回合落库（交棒命令的归属）。
        let scope = AgentScope::root(thread_id, run_id).with_turn_id(turn_id);

        // **崩溃恢复的租约**（issue #55）：回合运行期间定期写 `runs.heartbeat_at`，
        // 让清扫能把"进程已经死了"和"回合只是很长"区分开。心跳在独立 task 里
        // 与引擎并发跑，所以 `code_exec`（300s）/ 审批等待（300s）这类长工具
        // 不会把租约耗光。
        //
        // 拿不到租约（`heartbeat_run` 返回 false）= 清扫已经把这行收口；心跳任务
        // 会撤销在飞引擎（fencing），避免"行已 failed、引擎还在写"的两个写手。
        //
        // issue #196：同一个 ticker 也负责 SSE 内容心跳（模型/工具静默超过
        // `ROOSTBOT_SSE_HEARTBEAT_SECS` 时发 `heartbeat` 帧），不再另起定时器。
        let content_heartbeat =
            crate::run_lease::SseHeartbeat::from_env()
                .interval()
                .map(|every| {
                    crate::run_lease::ContentHeartbeat::new(
                        hub.clone(),
                        turn_id,
                        every,
                        stream_activity.clone(),
                    )
                });
        let heartbeat = crate::run_lease::RunHeartbeat::spawn_with_content(
            store.clone(),
            run_id,
            crate::run_lease::RunLease::from_env().heartbeat(),
            cancellation.clone(),
            content_heartbeat,
        );

        // 引擎事件：帧走广播，item 快照走单写队列（保序）。
        let (persist_tx, mut persist_rx) = mpsc::unbounded_channel::<Item>();
        let writer_store = store.clone();
        let writer_metrics = metrics.clone();
        let writer_telemetry = telemetry.clone();
        // **攒批写**：一个回合几十条 item，逐条 append 就是几十个事务（实测 0.67ms/条）。
        // 先阻塞等第一条，再尽量排空；一批一个事务（`ItemsUpserted`）。
        // 顺序不变：mpsc 是 FIFO，批内顺序 = emit 顺序，seq 因此仍是历史顺序。
        let writer = tokio::spawn(async move {
            const WRITER_BATCH: usize = 32;
            loop {
                let Some(first) = persist_rx.recv().await else {
                    break;
                };
                let mut batch = Vec::with_capacity(WRITER_BATCH);
                batch.push(first);
                while batch.len() < WRITER_BATCH {
                    match persist_rx.try_recv() {
                        Ok(item) => batch.push(item),
                        Err(_) => break,
                    }
                }
                // 落库计时只包住 append：排队 / 组批的时间不算"持久化慢"。
                let batch_size = batch.len();
                let started = std::time::Instant::now();
                let appended = writer_store
                    .append(
                        thread_id,
                        ThreadEvent::ItemsUpserted {
                            run_id,
                            items: batch,
                        },
                    )
                    .await;
                let elapsed = started.elapsed();
                writer_metrics.add_persist_time(elapsed);
                writer_telemetry.items_persist_batch_size(batch_size);
                writer_telemetry.items_persist_duration(elapsed.as_secs_f64());
                if let Err(err) = appended {
                    writer_telemetry.items_persist_failure();
                    tracing::warn!(%run_id, error = %err, "item 批量落库失败");
                }
            }
        });

        let sink = HubSink {
            mapper: std::sync::Mutex::new(WireMapper::new(scope, turn_id)),
            hub: hub.clone(),
            run_id,
            persist: persist_tx,
            metrics: metrics.clone(),
            activity: stream_activity.clone(),
        };

        // 权限主体：线程所有者（权威来源），用户级永久允许从 `user_preferences`
        // 读（严格布尔；缺省/非 bool = 每次问）。读不到 owner 时不读偏好。
        let user_id = store.owner(thread_id).await.ok().flatten();
        // `publish_artifact` 的边界：工作区内的发布不弹卡，跨出才弹。宿主根目录
        // 与 `turn_exec` 用同一个解析（local 是宿主路径，容器是挂载点）。
        let workspace_root = match workspace_id {
            Some(workspace_id) => crate::sandbox::workspace_host_root(&state, workspace_id).await,
            None => None,
        };
        // 等审批也要能被 Stop 打断（那条路径不是引擎检查点，之前要等满 300s 超时）。
        let cancel_handle: std::sync::Arc<dyn roostbot_agent::cancel::Cancellation> =
            cancellation.clone();
        // 审批行的唯一写入方：审批门与提问门**共用同一个** broker（同一个线程
        // / 回合上下文），否则 `ask_user` 落出来的行在别的线程上查不到。
        let approval_broker: Arc<dyn roostbot_agent::approval::ApprovalBroker> = Arc::new(
            DbApprovalBroker::new(approvals, thread_id, run_id, turn_id, approval_timeout)
                .with_cancellation(cancel_handle),
        );
        let gate = bot_resolver::approval_gate(
            Arc::clone(&approval_broker),
            bot_resolver::ApprovalGateContext {
                tools: &turn_tools,
                workspace_root: workspace_root.as_deref(),
                preferences: Some(Arc::new(approval_broker::UserPreferenceApprovals::new(
                    state.stores.user.clone(),
                ))),
            },
            approval_timeout,
        );

        let mut middlewares = MiddlewareChain::new();
        // 工具卫生（issue #189）：重复调用守卫必须在最外层——一个注定被拒的调用
        // 不该再去问用户审批。
        middlewares.push(Arc::new(roostbot_agent::hygiene::RepeatCallGuard::new()));
        // 后台子代理（issue #309）：没有人守着问题卡 / 审批卡。只读动作 auto，
        // 需要人工确认的动作直接拒绝并把明确错误回给模型；`ask_user` 连门都不装。
        // 前台线程维持原语义：提问在审批门**之前**抬起中断（问题卡）。
        if background_subagent {
            middlewares.push(Arc::new(bot_resolver::background_tool_gate(&turn_tools)));
        } else {
            middlewares.push(Arc::new(
                roostbot_agent::hygiene::AskUserGate::new(Arc::clone(&approval_broker))
                    .with_timeout_secs(approval_timeout.as_secs()),
            ));
            middlewares.push(Arc::new(gate));
        }
        // issue #81：`wait_agent` 等子代理终态时 **park** 本回合，而不是在进程内
        // 阻塞。决策必须在 `before_tool`（`ToolCallStarted` 之前）做，park 掉的
        // 调用才不会在历史里留下一条没有结果的 tool_call。
        middlewares.push(Arc::new(crate::run_waits::ParkGate::new(
            state.stores.thread.clone(),
            state.stores.subagent.clone(),
        )));
        // issue #191：工具产出的截图/图片进下一次模型请求。模型不声明多模态时
        // 中间件只留路径文字，不把 image_url 发上线。
        middlewares.push(Arc::new(
            roostbot_agent::ImageCapture::new(roostbot_agent::ImageBudget::default())
                .with_supports_images(model.supports_images()),
        ));
        // issue #92：读触发加载。`known_skills` 来自起跑前的 `sync_session_system`
        // （本回合清单里出现过的技能名），中间件在 `read_file` 成功后识别
        // `.agents/skills/<name>/SKILL.md` 并记进线程设置。`None` = 清单没算出来 /
        // 房间回合：不装中间件——宁可不记，也不把拼错的目录记成"已加载"。
        //
        // issue #93：同一份集合也是工具门控的"可用技能"依据（停用 / 白名单过滤
        // 已在清单里应用过）。`filter` 会消费 Option，先留一份给装配期。
        let available_skills = known_skills.clone();
        // 同回合工具闸门：装配期不再摘掉可用技能的 gated_tools，等读完 SKILL.md
        // 的下一步由这个 gate 放行。`available_skills=None/空` 不装闸门。
        let initial_loaded_skills = store
            .load_thread(thread_id)
            .await
            .ok()
            .flatten()
            .map(|thread| thread.settings.skills_loaded)
            .unwrap_or_default();
        let skill_gate: Option<Arc<dyn roostbot_agent::SkillToolGate>> = available_skills
            .as_ref()
            .filter(|names| !names.is_empty())
            .map(|names| {
                Arc::new(crate::platform_skills::SkillToolGate::new(
                    initial_loaded_skills,
                    names,
                )) as Arc<dyn roostbot_agent::SkillToolGate>
            });
        if let Some(known) = known_skills.filter(|names| !names.is_empty()) {
            let mut skills_read = roostbot_agent::SkillsReadMiddleware::new(
                known,
                Arc::new(crate::skills_read::ApiSkillRecorder::new(
                    store.clone(),
                    thread_id,
                )),
            );
            if let Some(gate) = &skill_gate {
                skills_read = skills_read.with_tool_gate(Arc::clone(gate));
            }
            middlewares.push(Arc::new(skills_read));
        }
        // watch_market：每步把观察列表的最新行情作为 ambient 尾部消息注入。
        // 工具只负责登记，注入在这里；没有 user 身份的回合不装。
        if let Some(user_id) = &user_id {
            middlewares.push(Arc::new(
                crate::market_watch_middleware::MarketWatchMiddleware::new(
                    state.clone(),
                    thread_id,
                    user_id.clone(),
                ),
            ));
        }
        // issue #214：编辑后自动跑受影响 crate 的 `cargo check`，把证据作为
        // tool result 的附加段回给模型。只在**宿主就是工作区**时装配：远端
        // provider（Daytona）的文件在沙箱里、宿主目录只是种子，跑宿主 cargo
        // 检查的是一棵模型看不到的树。`ROOSTBOT_MODEL_MODE=replay` /
        // `ROOSTBOT_VERIFY=0` 时 `from_env_middleware` 返回 `None`。
        if crate::sandbox::remote_workspace_authority(&state).is_none()
            && let Some(root) = workspace_root.clone()
            // 普通工作区（笔记/文档）没有 Cargo.toml：装了也只会把"找不到
            // Cargo.toml"当失败灌给模型，所以只在 Rust 仓库根上装配。
            && root.join("Cargo.toml").is_file()
            && let Some(verify) = verify_middleware(&root)
        {
            middlewares.push(verify);
        }
        // T8b：技能清单不再由中间件每回合 `insert(0, …)`。会话级 system 是线程里
        // 的一条 item（`ItemKind::SystemMessage`），由 `sync_session_system` 在
        // **user item 之前**写一次；这里只负责读投影出来的历史（见 `load_history`）。
        // 物化 / 清单写入都在同步路径上尽力而为，失败不拦回合。
        // 文件面（批次 8 的挂载点模型，批次 6d 接上身份裁剪）：
        // `.agents/user` / `.agents/workspace` / `.agents/skills` 都在这一棵树上，
        // 挂载集合由**这一轮的 bot** 决定（记忆范围 + 技能白名单）。
        //
        // 装配失败（线程/工作区读不到、目录不可用）只丢文件工具，不拦回合：
        // 没有文件工具比用错身份（挂到别人的记忆根上）安全得多。
        let mut registry = ToolRegistry::new();
        // 工作区文件面：既给文件工具，也给 `show_widget` 的 `data_files`
        // （两个工具读的是同一棵树，所以是同一个句柄的两个用途）。
        let mut turn_fs: Option<Arc<dyn roostbot_tools::FileSystem>> = None;
        if let Some(fs) = turn_workspace_fs(
            &state,
            thread_id,
            bot_owner.as_deref(),
            &memory_scopes,
            &bot_skills,
        )
        .await
        {
            turn_fs = Some(Arc::clone(&fs));
            registry = roostbot_tools::with_fs_tools(registry, fs);
        }
        // 技能正文（issue #56 / #91）：清单只列名字，激活方式是读
        // `.agents/skills/<name>/SKILL.md`。`load_skill` 仍按名字取正文
        // （磁盘没有文件时回退到内置资产）。解析器绑定这一轮的身份与白名单；
        // 线程/工作区读不到时不注册（没有解析能力比读到别人的技能安全）。
        if let Some(catalog) =
            crate::skill_catalog::for_thread(&state, thread_id, bot_owner.as_deref(), &bot_skills)
                .await
        {
            registry = roostbot_tools::with_skill_tools(
                registry,
                roostbot_tools::SkillToolsDeps::enabled(catalog),
            );
        }
        // 核心工具（自唤醒 / 状态 / 知识 / 房间 / 制品 / 交付）：能力缺失的一族不注册。
        let agent_deps = crate::agent_tools::deps(&state, thread_id).await;
        // 交付工具的后端：工作区文件面（`data_files`）与端口预览（`get_preview_url`）。
        // 文件面装配失败时 `show_widget` 仍可用（只给内联 HTML 一条路）；
        // 预览能力缺失时 `get_preview_url` **整个不注册**——注册一个必然失败的工具
        // 只会让模型反复重试。能力判定按 provider 是否声明 `preview()`：本地 / daytona
        // 都是 `None`，所以那些部署里模型看不到这个工具。
        let mut widget = roostbot_tools::WidgetToolDeps::new(agent_deps.user_id.clone());
        if let Some(preview) = crate::agent_tools::preview_service(&state) {
            widget = widget.with_preview(preview);
        }
        if let Some(fs) = turn_fs {
            widget = widget.with_fs(fs);
        }
        // 研究工具（issue #176）：web_search / news / portfolio / knowledge_search /
        // workspace_history。`agent_deps.user_id` 是这一轮的归属主体，先留一份
        // 再把它交给 `with_agent_tools`；能力缺失时各工具单独不注册。
        let research_user = agent_deps.user_id.clone();
        let registry = roostbot_tools::with_agent_tools(registry, agent_deps.with_widget(widget));
        let registry = crate::research_tools::attach(
            registry,
            &state,
            &research_user,
            thread_id,
            workspace_id,
        );
        // Coding（issue #181）：工作区连了 GitHub 才注册 github_pr_read /
        // github_pr_comment；没连就少两个工具，不拦回合。
        let registry = if let Some(workspace_id) = workspace_id {
            crate::coding::attach(registry, &state, &research_user, workspace_id).await
        } else {
            registry
        };
        // 工具面（批次 10）：只有配置了执行面才注册 `run_command`。
        // 桌面 gate：用户正握着这台电脑的 control 时，agent 的写工具要拒绝。
        // 工作区没绑电脑（本地 / 测试）时 gate 是透传，不改变既有行为。
        let desktop_gate =
            crate::desktop::DesktopAgentGate::for_workspace(&state, workspace_id).await;
        // 交棒等待上限。引擎的工具超时**必须**比它长，否则命令会变成没人收口的孤儿。
        let command_wait = wait_from_env();
        let mut engine_tool_timeout = None;
        // 二次装配用的执行器信息（`narrow_tools` 之后才能生成 SDK）。
        let mut ptc_exec: Option<(
            Arc<dyn roostbot_ports::ExecServer>,
            std::path::PathBuf,
            String,
        )> = None;
        if let Some(exec) = crate::sandbox::turn_exec(&state, thread_id).await {
            // `execute_code` 用同一台执行器，但要先留一份给后面的二次装配。
            let code_server = Arc::clone(&exec.server);
            // 本地 provider 的 cwd / 工作区根可能是相对的（`ROOSTBOT_DATA_DIR=./data`）。
            // execute_code 会把 cwd 交给执行器、又把相对 argv 拼在 cwd 下，
            // 相对路径会再叠一层（`home/data/workspaces/...`）。这里统一绝对化；
            // 远端 provider 的 cwd 本来就是挂载点绝对路径，不受影响。
            let code_root = absolute_workspace_path(exec.workspace_root.clone());
            let code_cwd = absolute_workspace_path(std::path::PathBuf::from(&exec.cwd))
                .to_string_lossy()
                .into_owned();
            ptc_exec = Some((
                Arc::clone(&code_server),
                code_root.clone(),
                code_cwd.clone(),
            ));

            let exec_policy = if roostbot_core::flags::unsafe_full_access_from_env() {
                roostbot_policy::ExecPolicy::allow_all()
            } else {
                roostbot_policy::ExecPolicy::default()
            };
            let mut tool = RunCommand::new(exec.server, exec_policy, command_wait)
        .with_default_cwd(exec.cwd)
        // `command_jobs_running` 的生命周期在工具层（交棒后后台 waiter 收口），
        // 所以指标句柄从这里交给 `RunCommand`；disabled 时全部 no-op。
        .with_telemetry(state.telemetry.clone());
            if let Some(jobs) = state.command_jobs.clone() {
                tool = tool.with_jobs(jobs);
            }
            if run_command_preapproved {
                tool = tool.with_prompt_preapproved();
            }
            let tool: Arc<dyn roostbot_agent::tool::Tool> = Arc::new(tool);
            registry.register(desktop_gate.wrap(tool));

            // PTC（批次 13）：先注册"还没接工具面"的实例，等 `narrow_tools` 之后再
            // 用它自己的快照重装配——SDK 只导出**本回合真正允许**的工具。
            let mut code = ExecuteCode::new(code_server, code_root, code_cwd)
                .with_rpc_transport(crate::sandbox::ptc_rpc_transport(&state));
            if let Some(runs) = state.ptc_runs.clone() {
                code = code.with_runs(runs);
            }
            let code: Arc<dyn roostbot_agent::tool::Tool> = Arc::new(code);
            registry.register(desktop_gate.wrap(code));

            // 引擎的工具超时必须同时覆盖交棒等待与 PTC 的最大时长（900s），
            // 否则一段 10 分钟的脚本会先被引擎的 timeout 带走（没人收口账本）。
            let longest = command_wait.max(Duration::from_secs(CODE_MAX_TIMEOUT_S));
            engine_tool_timeout = Some(crate::sandbox::engine_tool_timeout(longest));
        }
        // 子代理工具（批次 6c）：有数据库才装配真实 spawner——内存存储随进程
        // 消亡，"后台子回合"没有可恢复的语义，所以保持占位实现。
        let spawner: Arc<dyn roostbot_agent::SubAgentSpawner> = if state.db.is_some() {
            Arc::new(crate::subagent_spawner::RealSubAgentSpawner::from_state(
                state.clone(),
            ))
        } else {
            Arc::new(crate::subagent_spawner::FakeSubAgentSpawner)
        };
        let subagents = Arc::new(roostbot_agent::SubAgentHub::new(spawner));
        // hub 是每回合新建的；把父线程已登记的子代理补进来，跨回合
        // `read_agent_report` / `wait_agent` 才找得到上一回合 spawn 的 id。
        if let Ok(records) = state
            .stores
            .subagent
            .list_by_parent(thread_id, &research_user)
            .await
        {
            for record in records {
                subagents.register_handle(roostbot_agent::subagent::SubAgentHandle {
                    id: record.name,
                    thread_id: record.thread_id,
                    run_id: record.run_id,
                    parent_thread_id: record.parent_thread_id,
                    parent_turn_id: record.parent_turn_id,
                    role: record.role,
                });
            }
        }
        // bot / 交棒工具（`list_bots` / `create_bot` / `delegate_to_analyst` / `report_to`）。
        let registry = crate::bot_tools::attach(
            registry,
            &state,
            thread_id,
            turn_id,
            workspace_id,
            bot.as_ref(),
            &subagents,
        )
        .await;
        // issue #190：把角色清单写进 `spawn_agent` 的描述，模型才知道 `agent_type`
        // 能填什么。角色目录是 api 的配置，工具层不认识它，所以由这里渲染一行传进去。
        let registry = roostbot_tools::with_subagent_tools_and_roles(
            registry,
            subagents,
            &crate::subagent_roles::describe_for_tool(),
        );
        // Workflow 工具（issue #180）：定义 CRUD + 运行。owner 在装配时绑定
        // （`ToolCtx` 只有线程/回合）；运行只入队，不阻塞本回合。
        let registry = roostbot_tools::with_workflow_tools(
            registry,
            Arc::new(crate::workflow_service::StoreWorkflowCatalog::new(
                state.clone(),
            )),
            &research_user,
        );
        // 领域 pack 贡献的工具（行情 / SEC / …）。
        //
        // 控制面**不认识任何具体 pack**：它只遍历装配根注册进来的
        // `roostbot_agent::ToolPack`。能力门禁在 pack 内部（网关为 `None` 时整族不注册），
        // 所以这里不需要知道 `ROOSTBOT_MARKET_BASE_URL` 是否存在。
        // 复用本回合**已经取过**的工作区根（上面 `workspace_root`），不要再查一次库：
        // 装配在每轮的关键路径上，多一次 `stores.workspace.get` 就是多一次往返。
        let pack_root = workspace_root
            .clone()
            .unwrap_or_else(|| state.settings.data_dir.clone());
        let pack_ctx = roostbot_agent::ToolBuildCtx {
            user_id: &research_user,
            workspace_id,
            workspace_root: &pack_root,
            // 今天没有"按 bot 启停 pack"的设置；空列表 = 不过滤（行为与搬动前一致）。
            enabled_packs: &[],
            capabilities: roostbot_agent::Capabilities {
                exec: state.exec.is_some(),
                remote_workspace: crate::sandbox::remote_workspace_authority(&state).is_some(),
                ..roostbot_agent::Capabilities::default()
            },
        };
        let registry = {
            let mut sink = RegistrySink(registry);
            for pack in state.tool_packs() {
                pack.contribute(&pack_ctx, &mut sink);
            }
            sink.0
        };
        // dsalpa 对齐数据源：只有配了 ginlix / FMP 才注册对应工具。
        let registry = crate::market_extra_tools::attach(registry);
        // 图表标注：工具自己从 thread 解析工作区；存储恒在（PG / 内存），不做能力门禁。
        let registry =
            roostbot_tools::with_chart_annotation_tools(registry, crate::chart_tools::deps(&state));
        // 提问（issue #189）：工具本体只负责广告签名，真正的提问由
        // `AskUserGate` 中间件抬成一次中断（问题卡 + 续跑）。
        registry.register(Arc::new(roostbot_tools::AskUser::new()));
        // 身份的 `tools_allow` / `tools_deny` 作用在最终注册表上（批次 6b）。
        let toolset = turn_tools.narrow(registry);
        // 后台子代理没有人能回答问题卡：`ask_user` 从工具面移除（issue #309）。
        // 中间件层的 `BackgroundToolGate` 是第二道闸（模型硬调也能拿到明确错误）。
        if background_subagent {
            toolset.unregister(roostbot_agent::hygiene::ASK_USER_TOOL);
        }
        // issue #93 / S3：技能工具门控。装配期按**线程级** `skills_loaded` 与
        // 本回合可用技能过滤整个工具面（`gated_tools` 未加载不可见、
        // `switched_tools` 技能停用后移除），不是逐个条件注册。
        //
        // 位置在身份窄化之后、MCP direct 并入之前：direct 工具即使与平台工具
        // 同名也不是技能声明的工具，不能被这条规则误删。
        //
        // 消息级技能（用户这一轮点名的 `skills`）视同已加载：正文已经在本轮
        // 上下文里，工具面必须同步出现，否则"点名使用"会缺工具。
        let mut loaded_skills = store
            .load_thread(thread_id)
            .await
            .ok()
            .flatten()
            .map(|thread| thread.settings.skills_loaded)
            .unwrap_or_default();
        loaded_skills.extend(skills.iter().map(|skill| skill.name.clone()));
        if let Some(gate) = &skill_gate {
            for name in &loaded_skills {
                gate.mark_loaded(name);
            }
        }
        let toolset = crate::platform_skills::apply_available_tool_gating(
            toolset,
            available_skills.as_deref(),
        );
        // T4：直接工具面。顺序是刻意的——**身份窄化之后**才并入 direct 工具，
        // 之后才是 PTC 二次装配（PTC 的 SDK 只导出本回合真正允许的工具，所以
        // direct 工具必须先就位）。`mcp_direct` 内部用
        // `bot_resolver::is_tool_allowed` 对新增的名字再筛一遍：direct 工具在
        // `narrow_tools` 之后才出现，不复用同一判定就等于绕过了 deny。
        let toolset = if let Some(workspace_id) = workspace_id {
            // sidecar MCP 的进程必须起在沙箱里：把本回合的执行面交给 direct 装配，
            // 控制面不会自己 spawn uvx。
            let sidecar =
                ptc_exec
                    .as_ref()
                    .map(|(exec, _, cwd)| crate::mcp_stdio_bridge::SidecarSandbox {
                        exec: Arc::clone(exec),
                        cwd: cwd.clone(),
                    });
            crate::mcp_direct::attach_direct_tools(
                &state,
                workspace_id,
                bot.as_ref(),
                &turn_tools,
                toolset,
                sidecar.as_ref(),
            )
            .await
        } else {
            tracing::debug!(
                %run_id,
                "这条起跑路径没有 workspace_id；跳过 MCP direct 工具面"
            );
            toolset
        };

        // 工作区级工具面（issue #193 / ADR 0032）：裁剪 + 暴露模式。
        //
        // 位置是刻意的，三点都不能挪：
        // 1. **在 direct 之后**：MCP 工具名到这一步才存在（预设还要走 `tools/list`）；
        // 2. **在 PTC 二次装配之前**：`execute_code` 的 SDK 只导出本回合真正允许的
        //    工具——裁剪放在它之后，脚本侧就还能调到被禁的工具；
        // 3. **在 `timed_tools` 之前**：那是"所有注册之后"的最后一层装饰器。
        //
        // 配置**每回合只读一次**，所以运行中改配置 = 下一回合生效，历史 system
        // 提示词永不被重写（与 skills 的追加语义一致）。
        // 读失败 = **不知道用户禁用了什么** → fail closed（空工具面），绝不按默认
        // 装配把已禁用的工具还给模型。"没有配置行"走的是 `Some(默认)`，不会到这里。
        let surface_settings =
            crate::tool_surface::settings_for_workspace(&state, workspace_id).await;
        let toolset = match &surface_settings {
            Some(settings) => crate::tool_surface::apply(toolset, settings),
            None => crate::tool_surface::clear(toolset),
        };

        // PTC 的二次装配：只有 `execute_code` 还在工具面里时才重装配（被 deny 就不装）。
        if toolset.get(EXECUTE_CODE_TOOL).is_some()
            && let Some((server, root, cwd)) = ptc_exec
        {
            let surface = toolset.surface();
            let mut code = ExecuteCode::new(server, root, cwd)
                .with_surface(surface)
                .with_rpc_transport(crate::sandbox::ptc_rpc_transport(&state));
            if let Some(runs) = state.ptc_runs.clone() {
                code = code.with_runs(runs);
            }
            // 二次装配会覆盖第一次注册的实例（同名）；gate 必须一起重套，
            // 否则 PTC 的 SDK 路径就绕过了人持有 control 时的拒绝。
            let code: Arc<dyn roostbot_agent::tool::Tool> = Arc::new(code);
            toolset.register(desktop_gate.wrap(code));
            // 二次装配在裁剪**之后**重新注册了这一条，所以它自己也要跟着压：
            // 否则一条完整描述就抵掉 compact 的收益。
            if surface_settings.as_ref().is_some_and(|settings| {
                settings.tool_exposure_mode
                    == roostbot_protocol::tool_surface::ToolExposureMode::Compact
            }) {
                crate::tool_surface::compact_tool(&toolset, EXECUTE_CODE_TOOL);
            }
        }
        // 流式指标的工具计时：必须在**所有注册之后**（内置 / 窄化 / direct / PTC 二次装配），
        // 否则后注册的工具不会进 `tool_ms`。只换一层装饰器，工具面签名与语义不变。
        let toolset = timed_tools(toolset, &metrics);
        // 上下文压缩：预算从**这一轮选中的模型**的 context_window 推导，
        // 摘要复用同一个 `Arc<dyn Model>`（就是 model_factory 构造出来的那个），
        // 不另建 provider、不绕开密钥/base_url 的装配。
        let compaction = CompressionHook::new(
        TokenBudget::from_context_window(context_window),
        ModelCompactor::new(Arc::clone(&model)),
    )
    // `compaction` span + `compactions_total{strategy}` /
    // `context_tokens_after_compaction` 的出口（见 `roostbot-compaction`）。
    .with_telemetry(state.telemetry.clone());
        let mut engine = Engine::new(model, Arc::new(toolset), middlewares, max_steps());
        // 降级链（issue #187）：主模型的目录 key 给 `Usage.model` /
        // `model_fallback.from_model` 用；候选按清单顺序尝试。
        engine = engine.with_model_key(model_key.clone());
        // issue #229：逐模型用量要带上 provider / 来源，Console 才能按模型计价。
        engine = engine.with_model_provider(usage_provider);
        if let Some(source) = usage_source {
            engine = engine.with_usage_source(source);
        }
        engine = engine.with_fallbacks(fallbacks);
        // 引擎侧 span / 指标（`model.call`、`tool.call`、`model_retries_total`…）：
        // 句柄从这里交给引擎，默认 disabled 时全部 no-op。
        engine = engine.with_telemetry(state.telemetry.clone());
        // 回合墙钟：只在回合边界检查；0/缺省 = 关闭。
        if let Some(limit) = turn_wall_clock() {
            engine = engine.with_max_wall_clock(limit);
        }
        // 续跑：审批已结算的调用在模型循环**之前**补结果（否则模型看不到这次调用）。
        // 被中断那一步的推理要一起带上：下一跳请求以**工具结果**结尾，思考模式的
        // provider（DeepSeek）要求每条带 `tool_calls` 的 assistant 回传
        // `reasoning_content`，缺了就是 400（"must be passed back"）。
        let resume_reasoning = if resume.is_empty() {
            None
        } else {
            last_reasoning_text(&state, thread_id).await
        };
        engine = engine.with_resume_calls(resume);
        engine = engine.with_resume_reasoning(resume_reasoning);
        engine = engine.with_compression(Arc::new(compaction));
        // 大结果逐出（issue #189）：超过阈值的结果落到
        // `<workspace>/.roostbot/tool-results/`，上下文只留预览 + 路径 + 行数。
        //
        // 两个条件缺一不可：
        // 1. 有工作区宿主根（没有 = 没地方落）；
        // 2. **宿主目录就是工作区内容本身**（`remote_workspace_authority` 为
        //    `None`）。Daytona 那类远端 provider 起来之后，工作区内容在沙箱里，
        //    宿主目录只是冷启动种子——写宿主等于写了一棵模型读不到的树，
        //    `read_file` 会回"文件不存在"，而原文已经被换成了预览。
        let host_is_workspace = crate::sandbox::remote_workspace_authority(&state).is_none();
        if let Some(root) = workspace_root.clone()
            && host_is_workspace
        {
            engine = engine.with_large_result_evictor(Arc::new(
                crate::tool_results::WorkspaceResultEvictor::new(root),
            ));
        }
        // 取消接线：这是「点了停止没反应」的根因——之前这里没有把 flag 交给引擎。
        engine = engine.with_cancellation(cancellation);
        if let Some(timeout) = engine_tool_timeout {
            engine = engine.with_tool_timeout(timeout);
        }
        // 收件箱（T9）：引擎每步组装请求前 claim steering、回合边界 claim 一条
        // queued prompt。适配器把存储错误降级为空结果（见 `crate::inbox`）。
        engine = engine.with_inbox(Arc::new(
            crate::inbox::ApiInbox::new(state.stores.inbox.clone())
                .with_telemetry(state.telemetry.clone()),
        ));

        // 普通回合把用户这句话追加成最后一条消息；**续跑回合不追加**
        // （`prompt == None`）：历史里已经有 `assistant(tool_calls)`，引擎会在
        // 模型循环前补上这次的 `tool` 结果（见 `Engine::with_resume_calls`）。
        let mut messages = history;
        if let Some(prompt) = prompt {
            messages.push(Message::user_with_images(prompt, prompt_images));
        }
        // 消息级技能：**本轮历史尾部**追加一条临时消息。不落 items（下一轮投影
        // 里没有它）、不是 system（不动第 0 条前缀）、`<skill name=` 开头让前缀
        // 诊断把它算成 ephemeral。没有技能时这里什么都不做，请求体逐字节不变。
        if !skills.is_empty() {
            messages.push(Message::user(crate::message_skills::render(&skills)));
        }
        // 排队的文件评论（issue #198）：同样追加在尾部，不进 items。放在技能
        // **之后**——评论是这一轮具体要改的地方，离模型最近。
        if !comments.is_empty() {
            messages.push(Message::user(crate::message_comments::render_with_reading(
                &comments,
                comment_reading,
            )));
        }

        let (result, next_turn) = {
            let mut ctx = TurnCtx::new(scope, messages, &sink)
                .with_memory_scopes(memory_scopes)
                .with_user_id(user_id.clone());
            let result = engine.run(&mut ctx).await;
            // 引擎在发 `RunFinished` 之前取走的排队消息；起跑方负责开新回合。
            (result, ctx.take_next_turn())
        };
        // 终态兜底：失败 / 取消路径可能没有可映射的 `turn_completed`（引擎在发
        // 终态事件前就返回 `Err`）。排空写队列之前关掉活动时钟，保证心跳不会在
        // 回合终态之后继续发（PR #213 review）。
        stream_activity.close();
        // issue #81：park 的回合已经落好 `run_waits` 行。这里只起一个**加速**
        // 定时器（等待超时也要唤醒）；即使它随进程消失，worker 的 `run_waker`
        // 仍会按 DB 里的 `deadline_at` 认领。
        if let Ok(EngineOutcome::Parked {
            reason, payload, ..
        }) = &result
        {
            tracing::info!(%run_id, reason = %reason, "回合 park，等待外部条件后续跑");
            if let Some(deadline_at) = payload
                .get("deadline_ms")
                .and_then(serde_json::Value::as_i64)
                .and_then(chrono::DateTime::from_timestamp_millis)
            {
                crate::run_waits::spawn_timeout_wake(state.clone(), deadline_at);
            }
        }
        // 明文 vault 文件只在 run 期间存在：引擎一结束就删（成功 / 失败 / 取消都一样）。
        if let Some(path) = vault_file.as_deref() {
            crate::vault::remove_vault_file(path);
        }
        // 终态落库要带用量：PG 写进 `runs.usage`，`GET /v1/runs/{id}` 原样透出
        // （含缓存读/写）。失败路径没有可信用量，传 `None`。
        let mut usage = result.as_ref().ok().map(|outcome| outcome.usage().clone());

        // 关闭写入端并等写任务排空，再写终态：顺序反过来会让 GET 看到半截历史。
        drop(sink);
        let _ = writer.await;

        // 引擎已经结束：从这一刻起，心跳拿不到租约只可能是"我们自己刚写完终态"，
        // 不该再触发 fencing（见 `RunHeartbeat::finish`）。
        heartbeat.finish();

        let status = match &result {
            Ok(EngineOutcome::Completed { .. }) => TurnStatus::Completed,
            Ok(EngineOutcome::Stopped { .. }) => TurnStatus::Cancelled,
            Ok(EngineOutcome::Interrupted { .. }) => TurnStatus::Interrupted,
            // park 沿用 `interrupted` 终态（协议 / 前端不新增状态）；"在等谁"
            // 在 `run_waits` 行里，续跑由 waker 负责。
            Ok(EngineOutcome::Parked { .. }) => TurnStatus::Interrupted,
            Err(_) => TurnStatus::Failed,
        };
        // issue #229：父 run 收口前把本回合派生的、已结束子代理的逐模型用量归集
        // 进来。只在**终态**（completed / failed / cancelled）做：`interrupted`
        // 的 park / 审批中断后面还会续跑，提前归集会让同一批调用出现在多个 run 上。
        //
        // #231：配置了 Console 时子代理走**独立 charge**（每个子 run 自己的幂等键），
        // 父 release 不再携带这批用量，否则同一笔调用会被扣两次。
        if state.billing.is_none()
            && matches!(
                status,
                TurnStatus::Completed | TurnStatus::Cancelled | TurnStatus::Failed
            )
            && let Some(usage) = usage.as_mut()
        {
            crate::subagent_usage::merge_subagent_usage(&state, thread_id, turn_id, usage).await;
        }
        if let Err(err) = store
            .append(
                thread_id,
                ThreadEvent::TurnFinished {
                    run_id,
                    turn_id,
                    status,
                    // 后面还要用同一份 usage 打回合指标（步数），所以给事件一份拷贝。
                    usage: usage.clone(),
                },
            )
            .await
        {
            tracing::warn!(%run_id, error = %err, "回合终态未落库");
        }
        // 终态已经落库：租约不再需要。心跳的 `stop()` **刻意放到收尾的最后**：
        // 等一个 JoinHandle 会让出执行权，而 `interrupt` 的幂等语义要求
        // "存储已 cancelled → 下一次 interrupt 立刻回 200 finished"，
        // 这个窗口里不能插入新的 await 点（否则同一次点击的第二次请求会看到
        // 还挂着的取消登记，回 202 cancelling）。
        //
        // 中间这段时间心跳即使再拍一次也没关系：`finish()` 已经置位，
        // 拿到 `false` 只会安静退出，不会触发 fencing。
        // 流式指标：回合在这里"结束"，`total_ms` 的口径截到终态落库，之后变更流 / 日志
        // 不再算进去。日志一条（字段见 `stream_metrics` 模块文档），同时暂存到 hub
        // 供进程内读取（本批不暴露 HTTP）。
        let stream_metrics = metrics.finish_at(metrics.elapsed());
        stream_metrics.log(run_id);
        hub.record_stream_metrics(run_id, stream_metrics.clone());
        telemetry.run_finished(
            turn_status_label(status),
            ms_to_seconds(stream_metrics.total_ms),
        );
        telemetry.run_running_dec();
        // 回合细节（第二批）：步数 / 工具调用数 / 模型输出字符数。
        // - `steps` 来自引擎汇总的 `Usage.steps`；失败回合没有可信用量，**不观测**
        //   （不把"读不到"伪造成 0 步）；
        // - `tool_calls` 由 `TimedTool` 在 `Tool::call` 入口累计（失败调用也算）；
        // - `chars` 是流式正文增量累计（`stream_metrics.chars`，按 `char` 计）。
        if let Some(usage) = &usage {
            telemetry.turn_steps(u64::from(usage.steps));
        }
        telemetry.turn_tool_calls(metrics.tool_calls());
        // 回合级的流式指标用**实际服务**的模型当 label（issue #187）：
        // 降级之后 `model_key`（起跑时的主模型）已经不是这一轮真正出活的模型了，
        // 继续用它会把候选的 ttft / chars 记到主模型头上。
        let served_model_key = usage
            .as_ref()
            .and_then(|usage| usage.model.clone())
            .unwrap_or_else(|| model_key.clone());
        telemetry.model_chars(&served_model_key, stream_metrics.chars);
        // 把 stream_metrics 的采样接进直方图（日志保留，指标是同一份数据的另一种出口）。
        // ttft 只认正文增量，没有就不观测（不伪造 0）。
        if let Some(ttft_ms) = stream_metrics.ttft_ms {
            telemetry.model_ttft(&served_model_key, ms_to_seconds(ttft_ms));
        }
        // 每回合记 p50 / p95 两个观测（原始 gap 序列只在进程内，导出会放大内存）。
        if stream_metrics.chunks > 1 {
            telemetry.model_chunk_gap(
                &served_model_key,
                ms_to_seconds(stream_metrics.chunk_gap_p50_ms),
            );
            telemetry.model_chunk_gap(
                &served_model_key,
                ms_to_seconds(stream_metrics.chunk_gap_p95_ms),
            );
        }

        // 变更流："回合结束"（用户级 feed 的写入点之一）。
        // 归属从线程读：`spawn_run` 的调用方（回合 / 房间 / 私信）不一定带着 user_id，
        // 而 `threads.user_id` 才是权威。
        let terminal_owner = match store.owner(thread_id).await {
            Ok(Some(owner_id)) => {
                record_thread_event(
                    user_center.as_ref(),
                    &owner_id,
                    thread_id,
                    ThreadEventKind::TurnFinished,
                    serde_json::json!({
                        "run_id": run_id.to_string(),
                        "turn_id": turn_id.to_string(),
                        "status": status,
                    }),
                )
                .await;
                Some(owner_id)
            }
            Ok(None) => {
                tracing::warn!(%thread_id, "回合结束但线程没有 owner，跳过变更流");
                None
            }
            Err(err) => {
                tracing::warn!(%thread_id, error = %err, "读线程 owner 失败，跳过变更流");
                None
            }
        };
        // issue #231：计费提交与上面的变更流解耦。归属用本回合开始时读到的
        // `user_id`（本段开头的权威线程归属），终态时再读一次 owner 只用于 feed；
        // 那次查询失败只跳过事件，不能连带跳过已经保存的用量（#231 review）。
        // 配置了 Console 才做 release / charge；未配置时保持惰性。
        // 归属优先用回合开始时的快照；那次查询瞬时失败（`None`）时，回退到终态
        // 成功取得的 owner，避免已有用量因为启动期一次读失败而漏结算。
        if state.billing.is_some()
            && let Some(usage) = &usage
            && let Some(user_id) = user_id.as_deref().or(terminal_owner.as_deref())
        {
            // 子代理是独立 run：走 charge（自己的幂等键），父回合走 release。
            let is_subagent = state
                .stores
                .subagent
                .by_thread(thread_id)
                .await
                .ok()
                .flatten()
                .is_some();
            if is_subagent {
                crate::billing::charge_subagent_usage(&state, user_id, run_id, None, usage).await;
            } else {
                crate::billing::release_run_usage(&state, user_id, run_id, usage).await;
            }
        }

        if let Some(usage) = &usage {
            log_turn_end(run_id, status, usage);
        } else {
            let reason = result.as_ref().err().map(ToString::to_string);
            tracing::warn!(
                %run_id,
                status = ?status,
                error = reason.as_deref().unwrap_or("unknown"),
                "回合失败"
            );
        }

        // 回合已到终态：取消登记可以摘掉（interrupt 之后再来会查存储回 200 finished）。
        state.cancels.remove(run_id);

        // 归还准入槽位，并给在途订阅者一点时间收完尾巴。
        admission.release_turn(run_id);

        // 取消登记已摘：现在等心跳退出不会再让 interrupt 的第二次请求变回 202。
        heartbeat.stop().await;

        // 回合边界：引擎已原子取走一条 queued prompt；旧 run 已落库（`begin_run`
        // 的唯一索引要求这一点）、准入槽位也已归还，现在才开它的新回合。
        // 起跑失败会把行放回 pending（消息不丢，下个边界再试）。
        if let Some(next) = next_turn {
            crate::inbox::resume_queued_turn(&state, thread_id, next).await;
        }

        hub.retire_later(run_id);
    };
    tokio::spawn(run.instrument(run_span));
}

/// 回合开始时的技能准备：物化到磁盘 + 收集清单（T7a / T8b / issue #56 / #91）。
///
/// 清单三层合并：用户 DB → 工作区 DB → agent 自装（物化目录），最后补**平台内置**。
/// 平台技能写进 `.agents/skills/<name>/SKILL.md`（`skills_sync`）；同名时上层遮住内置
/// （与 `GET /skills` 同一条 shadow 语义，停用行也遮）。激活方式是读那个文件。
///
/// 两件事都**尽力而为**：读不到工作区、物化失败都只少一份清单，不拦回合。
///
/// 返回 `None` = **没算出来**（读不到工作区等失败）：调用方不能把失败当成
/// "没有技能"去追加清除消息；返回 `Some(vec![])` 才是"确实没有可用技能"。
async fn turn_skill_prompt(
    state: &AppState,
    thread: &roostbot_protocol::Thread,
    bot_owner: Option<&str>,
    whitelist: &[String],
) -> Option<Vec<crate::skills_prompt::SkillPromptEntry>> {
    let thread_id = thread.id;
    let workspace = match state.stores.workspace.get(thread.workspace_id).await {
        Ok(Some(workspace)) => workspace,
        Ok(None) => return None,
        Err(err) => {
            tracing::warn!(%thread_id, error = %err, "读工作区失败，本回合不注入技能清单");
            return None;
        }
    };
    let user_id = bot_owner.map_or_else(|| workspace.owner_id.clone(), str::to_owned);
    let root = state.workspace_root(&workspace);
    if let Err(err) = crate::routes::workspaces::ensure_dir(&root) {
        tracing::warn!(workspace = %workspace.id, error = %err, "建工作区目录失败");
    }
    // 物化（幂等）。失败只记日志：物化是投影，读不到 DB 时最安全的动作是什么都不做。
    if let Err(err) = crate::skills_sync::sync_workspace_skills(
        state.stores.skills.as_ref(),
        &user_id,
        workspace.id,
        &root,
    )
    .await
    {
        tracing::warn!(workspace = %workspace.id, error = %err, "技能物化失败，本回合用旧目录");
    }

    // 合并作用域：工作区级覆盖同名用户级；停用的不进清单（模型看不见）。
    let mut merged: std::collections::BTreeMap<String, roostbot_store::SkillRecord> =
        std::collections::BTreeMap::new();
    if let Ok(records) = state.stores.skills.list(&user_id, None).await {
        for record in records {
            merged.insert(record.name.to_lowercase(), record);
        }
    }
    if let Ok(records) = state.stores.skills.list(&user_id, Some(workspace.id)).await {
        for record in records {
            merged.insert(record.name.to_lowercase(), record);
        }
    }
    let permits = |name: &str| {
        whitelist.is_empty() || whitelist.iter().any(|item| item.eq_ignore_ascii_case(name))
    };
    let managed: std::collections::HashSet<String> = merged.keys().cloned().collect();
    let mut entries: Vec<crate::skills_prompt::SkillPromptEntry> = merged
        .values()
        .filter(|record| record.enabled && permits(&record.name))
        .map(crate::skills_prompt::SkillPromptEntry::from_record)
        .collect();
    // agent 自装：没有 DB 行，从物化目录里发现（描述来自 SKILL.md frontmatter）。
    let agent_skills = crate::skills_sync::list_agent_skills(&root, &managed);
    // 遮住内置技能的名字：DB 行（**含停用的**）与 agent 自装目录。与 `GET /skills`
    // 同一条规则——停用不是不存在，只是没启用；它下面那一层仍然不能漏出来。
    let mut shadowed = managed;
    shadowed.extend(agent_skills.iter().map(|meta| meta.name.to_lowercase()));
    entries.extend(
        agent_skills
            .into_iter()
            .filter(|meta| permits(&meta.name))
            .map(|meta| {
                crate::skills_prompt::SkillPromptEntry::new(
                    meta.name,
                    meta.description.unwrap_or_default(),
                )
            }),
    );
    // 平台内置：同名时用户/工作区/agent 优先（`shadowed`），行为与
    // `platform_skills::json` 的 shadow 语义一致；`bots.skills` 白名单同样收窄这一层。
    // 正文在物化后的 `.agents/skills/<name>/SKILL.md`，清单不再标「内置 / 无文件」。
    entries.extend(
        crate::platform_skills::PLATFORM_SKILLS
            .iter()
            .filter(|skill| !shadowed.contains(&skill.name.to_lowercase()))
            .filter(|skill| permits(skill.name))
            .map(|skill| {
                crate::skills_prompt::SkillPromptEntry::platform(skill.name, skill.description())
            }),
    );
    // issue #92：线程设置里记录过被读过的技能 → 清单里标「已加载」。
    // 这是**呈现**层：正文已经在读过那次 read 的 tool result 里，不再注入；
    // 名字比较大小写不敏感（目录名规范化后是小写，历史数据不保证）。
    let loaded = &thread.settings.skills_loaded;
    for entry in &mut entries {
        entry.loaded = loaded
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&entry.name));
    }
    Some(entries)
}

/// 回合内的 `.agents/*` 文件系统：按**这一轮的身份**裁剪挂载点（批次 6d）。
///
/// - `scopes` = `bots.memory_scopes`：空 = 不限制（v1 兼容），非空 = 白名单；
/// - `skills` = `bots.skills`：空 = 全部已启用技能，非空 = 白名单；
/// - `bot_owner` = 这一轮身份的主人（`bots.user_id`）：用户记忆的根属于**身份**，
///   没有身份（legacy 回合）时才退回工作区主人。
///
/// **每回合现场构造**，不进 `AppState` 缓存：`CompositeFs` 绑定身份，
/// 跨回合复用会把一个 bot 的挂载集给另一个（见 `roostbot-tools` 的模块文档）。
///
/// 任何一步读不到（线程、工作区）都返回 `None`：本回合**不注册文件工具**。
/// 这比"挂到猜测的身份上"安全——没有工具只是能力缺失，挂错是越权。
async fn turn_workspace_fs(
    state: &AppState,
    thread_id: ThreadId,
    bot_owner: Option<&str>,
    scopes: &[String],
    skills: &[String],
) -> Option<Arc<dyn FileSystem>> {
    let stored = match state.stores.thread.load_thread(thread_id).await {
        Ok(thread) => thread,
        Err(err) => {
            tracing::warn!(%thread_id, error = %err, "读线程失败，本回合不注册文件工具");
            return None;
        }
    };
    let Some(thread) = stored else {
        tracing::warn!(%thread_id, "线程不存在，本回合不注册文件工具");
        return None;
    };
    let workspace = match state.stores.workspace.get(thread.workspace_id).await {
        Ok(Some(workspace)) => workspace,
        Ok(None) => {
            tracing::warn!(%thread_id, workspace = %thread.workspace_id, "工作区不存在，本回合不注册文件工具");
            return None;
        }
        Err(err) => {
            tracing::warn!(%thread_id, error = %err, "读工作区失败，本回合不注册文件工具");
            return None;
        }
    };
    let user_id = bot_owner.map_or_else(|| workspace.owner_id.clone(), str::to_owned);
    let principal = Principal::new(user_id);
    // 默认后端（工作区目录本身）由 `workspace_composite_fs` 按 provider 统一选：
    // daytona 等远端 provider 换成沙箱执行器，local / docker 保持宿主 `LocalFs`。
    // 与 HTTP 文件面共用同一个构造——两套视角各自造后端就会再次漂移（issue #174）。
    // `.agents/*` 挂载点仍挂宿主（记忆/技能是控制面的数据，不在沙箱里）。
    // issue #190 第 5 条：子代理的默认后端下移到它自己的目录（`.subagents/<name>`），
    // 父线程的目录因此不会被混写；`.agents/*` 三个挂载点仍然挂工作区级。
    let sub_dir = subagent_work_dir(&thread);
    match workspace_composite_fs_in(
        state,
        &principal,
        &workspace,
        scopes,
        Some(skills),
        sub_dir.as_deref(),
    ) {
        Ok(fs) => Some(fs),
        Err(err) => {
            tracing::warn!(%thread_id, error = ?err, "组装回合文件系统失败，本回合不注册文件工具");
            None
        }
    }
}

/// 把 `ToolRegistry` 包成 pack 能看到的 [`roostbot_agent::ToolSink`]。
///
/// pack 只看到"注册一个工具"这一个方法，看不到控制面的注册表类型。
struct RegistrySink(roostbot_agent::ToolRegistry);

impl roostbot_agent::ToolSink for RegistrySink {
    fn register(&mut self, tool: Arc<dyn roostbot_agent::Tool>) {
        self.0.register(tool);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use roostbot_agent::message::ToolCall;
    use roostbot_agent::model::{
        Model, ModelError, ModelRequest, ModelResponse, ModelUsage, Usage,
    };
    use roostbot_core::{Env, Settings};
    use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus, ThreadSettings};
    use roostbot_protocol::{Thread, Turn, TurnStatus};
    use roostbot_store::{
        ApprovalMode, BotStatus, MemoryThreadStore, NewSkill, NewSubAgent, SubAgentStatus,
    };

    use super::*;

    /// PR #213 review：失败 / 取消 / 中断终态（`RunFinished`）也要关闭活动时钟，
    /// 不能只依赖映射出的 `turn_completed`。
    #[test]
    fn hub_sink_closes_activity_on_every_terminal_run_finished() {
        use roostbot_agent::event::AgentStatus;

        for status in [
            AgentStatus::Completed,
            AgentStatus::Failed,
            AgentStatus::Cancelled,
            AgentStatus::Interrupted,
        ] {
            let hub = crate::runs::Runs::new();
            let thread_id = ThreadId::now();
            let run_id = RunId::now();
            let turn_id = TurnId::now();
            hub.open(thread_id, run_id);
            let activity = Arc::new(crate::run_lease::StreamActivity::new());
            let (persist, _rx) = mpsc::unbounded_channel();
            let sink = HubSink {
                mapper: Mutex::new(WireMapper::new(
                    AgentScope::root(thread_id, run_id),
                    turn_id,
                )),
                hub,
                run_id,
                persist,
                metrics: Arc::new(crate::stream_metrics::MetricsRecorder::new()),
                activity: activity.clone(),
            };
            sink.emit(AgentEventRecord::new(
                1,
                AgentEvent::RunFinished {
                    status,
                    error: None,
                    usage: Usage::default(),
                },
            ));
            assert!(
                activity.is_closed(),
                "{status:?} 终态之后活动时钟必须关闭，心跳不能再发"
            );
        }
    }

    fn test_settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            // 每个 AppState 一个独立 data_dir：P2.2 起 Home 的目录名固定为
            // `home`，同一个 data_dir 下两个用户/两个测试会共用同一间目录。
            data_dir: std::env::temp_dir().join(format!(
                "roostbot-conversation-tests-{}",
                uuid::Uuid::now_v7()
            )),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    /// 记录每次请求的脚本模型。两个回合共用同一个句柄（与 `model_factory`
    /// 返回同一个 `Arc<dyn Model>` 的行为一致）。
    #[derive(Debug)]
    struct RecordingModel {
        steps: Mutex<VecDeque<ModelResponse>>,
        requests: Mutex<Vec<ModelRequest>>,
    }

    impl RecordingModel {
        fn new(steps: Vec<ModelResponse>) -> Self {
            Self {
                steps: Mutex::new(steps.into()),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<ModelRequest> {
            self.requests.lock().expect("锁未被毒化").clone()
        }
    }

    #[async_trait]
    impl Model for RecordingModel {
        async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
            self.requests
                .lock()
                .expect("锁未被毒化")
                .push(request.clone());
            self.steps
                .lock()
                .expect("锁未被毒化")
                .pop_front()
                .ok_or_else(|| ModelError::Upstream("脚本已耗尽".to_owned()))
        }
    }

    /// 模型真正会收到的消息形状（`openai::to_sdk_message` 的字段子集）。
    ///
    /// `Message.id` / `created_at` 不上线，所以"两轮前缀逐字节相同"比较的是这里
    /// 的 JSON，而不是带 UUID 的 `Message` 结构体——后者每轮都会重新生成 id。
    fn wire_shape(request: &ModelRequest) -> Vec<serde_json::Value> {
        request
            .messages
            .iter()
            .map(|message| {
                serde_json::json!({
                    "role": message.role,
                    "content": message.content,
                    "tool_calls": message.tool_calls,
                    "tool_call_id": message.tool_call_id,
                })
            })
            .collect()
    }

    async fn start(
        state: &AppState,
        thread_id: ThreadId,
        prompt: &str,
        index: u32,
        history: Vec<Message>,
        model: Arc<dyn Model>,
    ) {
        start_with_skills(state, thread_id, prompt, index, history, model, Vec::new()).await;
    }

    /// 带消息级技能的起跑（正文已解析好的形态，见 `message_skills::resolve`）。
    async fn start_with_skills(
        state: &AppState,
        thread_id: ThreadId,
        prompt: &str,
        index: u32,
        history: Vec<Message>,
        model: Arc<dyn Model>,
        skills: Vec<crate::message_skills::InjectedSkill>,
    ) {
        start_turn_in(
            state, thread_id, None, prompt, index, history, model, skills, None,
        )
        .await;
    }

    /// 带**工作区**的起跑：issue #193 的工具面配置是按工作区读的，测试要走同一条路。
    #[allow(clippy::too_many_arguments)]
    async fn start_in_workspace(
        state: &AppState,
        thread_id: ThreadId,
        workspace_id: Option<roostbot_core::WorkspaceId>,
        prompt: &str,
        index: u32,
        history: Vec<Message>,
        model: Arc<dyn Model>,
        skills: Vec<crate::message_skills::InjectedSkill>,
    ) {
        start_turn_in(
            state,
            thread_id,
            workspace_id,
            prompt,
            index,
            history,
            model,
            skills,
            None,
        )
        .await;
    }

    /// 同上，外加"本回合可用技能名"（issue #92 读触发中间件的校验集合）。
    #[allow(clippy::too_many_arguments)]
    async fn start_with_known_skills(
        state: &AppState,
        thread_id: ThreadId,
        prompt: &str,
        index: u32,
        history: Vec<Message>,
        model: Arc<dyn Model>,
        skills: Vec<crate::message_skills::InjectedSkill>,
        known_skills: Option<Vec<String>>,
    ) {
        start_turn_in(
            state,
            thread_id,
            None,
            prompt,
            index,
            history,
            model,
            skills,
            known_skills,
        )
        .await;
    }

    /// 全部维度的唯一实现（工作区 + 本回合可用技能名）。
    #[allow(clippy::too_many_arguments)]
    async fn start_turn_in(
        state: &AppState,
        thread_id: ThreadId,
        workspace_id: Option<roostbot_core::WorkspaceId>,
        prompt: &str,
        index: u32,
        history: Vec<Message>,
        model: Arc<dyn Model>,
        skills: Vec<crate::message_skills::InjectedSkill>,
        known_skills: Option<Vec<String>>,
    ) {
        let run_id = RunId::now();
        let turn_id = TurnId::now();
        let turn = Turn {
            id: turn_id,
            thread_id,
            run_id,
            index,
            status: TurnStatus::Running,
        };
        let user_item = Item {
            seq: None,
            id: ItemId::now(),
            turn_id,
            status: ItemStatus::Completed,
            kind: ItemKind::UserMessage {
                text: prompt.to_owned(),
                images: Vec::new(),
            },
        };
        persist_turn_start(state, thread_id, run_id, turn, Some(user_item))
            .await
            .expect("落 turn 与 user item");
        spawn_run(
            state,
            RunStart {
                thread_id,
                workspace_id,
                run_id,
                turn_id,
                history,
                prompt: Some(prompt.to_owned()),
                prompt_images: Vec::new(),
                resume: Vec::new(),
                skills,
                known_skills,
                comments: Vec::new(),
                comment_reading: None,
                model,
                context_window: 128_000,
                bot: None,
                vault_file: None,
                grant: None,
                source: roostbot_telemetry::RunSource::Thread,
                provider: "test".to_owned(),
                model_key: "test-model".to_owned(),
                usage_source: None,
                fallbacks: Vec::new(),
                // 这条测试路径是普通线程（不是子代理）：没有角色预设。
                role: None,
                background_subagent: false,
            },
        );
    }

    async fn wait_finished(store: &MemoryThreadStore, thread_id: ThreadId) {
        for _ in 0..600 {
            if let Ok(stored) = store.load(thread_id).await
                && stored
                    .turns
                    .last()
                    .is_some_and(|turn| turn.status == TurnStatus::Completed)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("回合 3s 内没有结束（后台任务可能失败了）");
    }

    /// 审批续跑只补**被中断那一步**的推理，不拿更早一步的顶替。
    ///
    /// 判据是 `ToolResult`：被中断那步的工具还没执行、不会有结果，所以反向
    /// 扫到工具结果就说明已经跨过一步边界。DeepSeek 只校验"有没有"
    /// `reasoning_content`（挂错了不会 400），但语义上不能把上一步的思考
    /// 塞给这一步。
    #[tokio::test]
    async fn last_reasoning_text_stops_at_the_step_boundary() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        let item = |turn_id: TurnId, kind: ItemKind| Item {
            seq: None,
            id: ItemId::now(),
            turn_id,
            status: ItemStatus::Completed,
            kind,
        };
        let thread = |id: ThreadId| Thread {
            id,
            workspace_id: WorkspaceId::now(),
            title: None,
            parent_thread_id: None,
            bot_id: None,
            settings: ThreadSettings::default(),
            updated_at: String::new(),
        };

        // 第一步：想过、调了工具、拿到了结果。第二步（被中断的那一步）只留推理。
        let with_reasoning = ThreadId::now();
        let turn_id = TurnId::now();
        let run_id = RunId::now();
        store
            .create(thread(with_reasoning), "user-a")
            .await
            .expect("建线程");
        for kind in [
            ItemKind::UserMessage {
                text: "查一下".to_owned(),
                images: Vec::new(),
            },
            ItemKind::Reasoning {
                text: "先看行情".to_owned(),
            },
            ItemKind::ToolCall {
                call_id: "c1".to_owned(),
                name: "read_file".to_owned(),
                args: serde_json::json!({}),
            },
            ItemKind::ToolResult {
                call_id: "c1".to_owned(),
                ok: true,
                preview: "ok".to_owned(),
                artifact: None,
            },
            ItemKind::Reasoning {
                text: "再总结一次".to_owned(),
            },
        ] {
            store
                .append(
                    with_reasoning,
                    ThreadEvent::ItemUpserted {
                        run_id,
                        item: item(turn_id, kind),
                    },
                )
                .await
                .expect("写 item");
        }
        assert_eq!(
            last_reasoning_text(&state, with_reasoning).await.as_deref(),
            Some("再总结一次"),
            "被中断那一步自己想过的，正是要回传的"
        );

        // 第二步压根没想（没产生 Reasoning）：不能把第一步的推理顶上来。
        let without_reasoning = ThreadId::now();
        store
            .create(thread(without_reasoning), "user-a")
            .await
            .expect("建线程");
        for kind in [
            ItemKind::UserMessage {
                text: "查一下".to_owned(),
                images: Vec::new(),
            },
            ItemKind::Reasoning {
                text: "先看行情".to_owned(),
            },
            ItemKind::ToolCall {
                call_id: "c1".to_owned(),
                name: "read_file".to_owned(),
                args: serde_json::json!({}),
            },
            ItemKind::ToolResult {
                call_id: "c1".to_owned(),
                ok: true,
                preview: "ok".to_owned(),
                artifact: None,
            },
        ] {
            store
                .append(
                    without_reasoning,
                    ThreadEvent::ItemUpserted {
                        run_id,
                        item: item(turn_id, kind),
                    },
                )
                .await
                .expect("写 item");
        }
        assert_eq!(
            last_reasoning_text(&state, without_reasoning).await,
            None,
            "跨过工具结果就说明那是更早一步的推理"
        );

        // 跨轮：上一轮想过、也答了，这一轮首步没推理就要审批——不能把上一轮的
        // 推理当成这一步的。
        let across_turns = ThreadId::now();
        store
            .create(thread(across_turns), "user-a")
            .await
            .expect("建线程");
        for kind in [
            ItemKind::UserMessage {
                text: "上一个问题".to_owned(),
                images: Vec::new(),
            },
            ItemKind::Reasoning {
                text: "上一轮的思考".to_owned(),
            },
            ItemKind::AgentMessage {
                text: "上一轮的回答".to_owned(),
            },
            ItemKind::UserMessage {
                text: "这一轮".to_owned(),
                images: Vec::new(),
            },
            ItemKind::ToolCall {
                call_id: "c9".to_owned(),
                name: "place_order".to_owned(),
                args: serde_json::json!({}),
            },
        ] {
            store
                .append(
                    across_turns,
                    ThreadEvent::ItemUpserted {
                        run_id,
                        item: item(turn_id, kind),
                    },
                )
                .await
                .expect("写 item");
        }
        assert_eq!(
            last_reasoning_text(&state, across_turns).await,
            None,
            "跨过 user 就说明那是上一轮的推理"
        );
    }

    #[tokio::test]
    async fn second_turn_prefix_is_byte_identical_to_the_first() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        let thread_id = ThreadId::now();
        let model = Arc::new(RecordingModel::new(vec![
            ModelResponse {
                text: Some("第一轮回复".to_owned()),
                usage: Usage {
                    cache_read_tokens: 0,
                    ..Usage::default()
                },
                ..ModelResponse::default()
            },
            ModelResponse {
                text: Some("第二轮回复".to_owned()),
                usage: Usage {
                    cache_read_tokens: 1_024,
                    cache_write_tokens: 128,
                    ..Usage::default()
                },
                ..ModelResponse::default()
            },
        ]));

        start(
            &state,
            thread_id,
            "第一个问题",
            1,
            Vec::new(),
            model.clone(),
        )
        .await;
        wait_finished(&store, thread_id).await;

        // 第二轮的历史必须**从 items 投影**出来，而不是复用上一轮的内存消息。
        let (history, turn_index) = load_history(&state, thread_id).await.expect("读历史");
        assert_eq!(history.len(), 2, "第一轮 user + assistant");
        start(
            &state,
            thread_id,
            "第二个问题",
            turn_index,
            history,
            model.clone(),
        )
        .await;
        wait_finished(&store, thread_id).await;

        let requests = model.requests();
        assert_eq!(requests.len(), 2, "两轮各一次模型调用");
        let first = wire_shape(&requests[0]);
        assert_eq!(first.len(), 1, "第一轮请求只有当前 user 消息");
        assert_eq!(requests[1].messages.len(), 3);
        let prefix_len = first.len();
        let second_prefix = wire_shape(&ModelRequest {
            messages: requests[1].messages[..prefix_len].to_vec(),
            ..requests[1].clone()
        });
        assert_eq!(
            second_prefix, first,
            "第二轮发给模型的前缀必须与第一轮逐字节相同（缓存命中的前提）"
        );
        assert_eq!(requests[1].messages[2].content, "第二个问题");
        // 同一条链路上 tool specs 也必须稳定（空工具面同样要相等）。
        assert_eq!(
            serde_json::to_value(&requests[0].tools).unwrap(),
            serde_json::to_value(&requests[1].tools).unwrap()
        );
        assert_eq!(requests[0].system, requests[1].system);
    }

    /// issue #229：父 run 收口时把已结束子代理的逐模型用量并入父 run 的
    /// `runs.usage`（来源标记保持 `subagent`），聚合值与逐模型求和一致。
    #[tokio::test]
    async fn subagent_model_usage_is_merged_into_the_parent_run() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();

        let workspace_id = WorkspaceId::now();
        let parent_thread = ThreadId::now();
        let parent_turn = TurnId::now();
        let parent_run = RunId::now();
        let child_thread = ThreadId::now();
        let child_turn = TurnId::now();
        let child_run = RunId::now();
        let thread = |id: ThreadId, parent: Option<ThreadId>| Thread {
            id,
            workspace_id,
            title: None,
            parent_thread_id: parent,
            bot_id: None,
            settings: ThreadSettings::default(),
            updated_at: String::new(),
        };
        store
            .create(thread(parent_thread, None), "user-a")
            .await
            .expect("建父线程");
        store
            .create(thread(child_thread, Some(parent_thread)), "user-a")
            .await
            .expect("建子线程");

        // 子代理已经在父回合结束前收口：用量落在子线程自己的 run 上。
        store
            .append(
                child_thread,
                ThreadEvent::TurnFinished {
                    run_id: child_run,
                    turn_id: child_turn,
                    status: TurnStatus::Completed,
                    usage: Some(Usage {
                        input_tokens: 100,
                        output_tokens: 20,
                        model_usage: vec![ModelUsage {
                            call_id: Some("call-subagent".to_owned()),
                            model: "deepseek-chat".to_owned(),
                            provider: Some("deepseek".to_owned()),
                            input_tokens: 100,
                            output_tokens: 20,
                            source: Some("subagent".to_owned()),
                            ..ModelUsage::default()
                        }],
                        ..Usage::default()
                    }),
                },
            )
            .await
            .expect("写子 run 用量");
        state
            .stores
            .subagent
            .register(
                NewSubAgent {
                    name: "sa-test0001",
                    thread_id: child_thread,
                    parent_thread_id: parent_thread,
                    user_id: "user-a",
                    parent_turn_id: parent_turn,
                    depth: 1,
                    role: None,
                    run_id: child_run,
                    turn_id: child_turn,
                },
                3,
            )
            .await
            .expect("登记子代理");
        state
            .stores
            .subagent
            .finish("sa-test0001", SubAgentStatus::Completed, Some("done"))
            .await
            .expect("子代理终态");

        let turn = Turn {
            id: parent_turn,
            thread_id: parent_thread,
            run_id: parent_run,
            index: 1,
            status: TurnStatus::Running,
        };
        persist_turn_start(&state, parent_thread, parent_run, turn, None)
            .await
            .expect("落父回合");
        let model = Arc::new(RecordingModel::new(vec![ModelResponse {
            text: Some("父回合完成".to_owned()),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Usage::default()
            },
            ..ModelResponse::default()
        }]));
        spawn_run(
            &state,
            RunStart {
                thread_id: parent_thread,
                workspace_id: None,
                run_id: parent_run,
                turn_id: parent_turn,
                history: Vec::new(),
                prompt: Some("交给子代理".to_owned()),
                prompt_images: Vec::new(),
                resume: Vec::new(),
                skills: Vec::new(),
                known_skills: None,
                comments: Vec::new(),
                comment_reading: None,
                model,
                context_window: 128_000,
                bot: None,
                vault_file: None,
                grant: None,
                source: roostbot_telemetry::RunSource::Thread,
                provider: "test".to_owned(),
                model_key: "test-model".to_owned(),
                usage_source: None,
                fallbacks: Vec::new(),
                role: None,
                background_subagent: false,
            },
        );
        wait_finished(&store, parent_thread).await;

        let facts = store
            .usage_facts(parent_thread)
            .await
            .expect("读父线程用量");
        let parent_usage = facts
            .usages
            .iter()
            .flatten()
            .next()
            .expect("父 run 必须有用量");
        assert_eq!(parent_usage.input_tokens, 110, "10 自己的 + 100 子代理");
        assert_eq!(parent_usage.output_tokens, 25);
        let merged = parent_usage
            .model_usage
            .iter()
            .find(|entry| entry.source.as_deref() == Some("subagent"))
            .expect("父 run 的 model_usage 必须含子代理条目");
        assert_eq!(merged.call_id.as_deref(), Some("call-subagent"));
        assert!(
            parent_usage.model_usage_is_consistent(),
            "逐模型求和必须等于聚合值: {parent_usage:?}"
        );
    }

    /// 线程里**会话级** system 的正文（按写入顺序）。
    ///
    /// 每回合的 `[System context update]` 时间戳（issue #188）不算：它是每回合
    /// 一条的临时事实，不属于"会话头部"。「头部不变」的不变量只看这个集合。
    async fn session_items(store: &MemoryThreadStore, thread_id: ThreadId) -> Vec<String> {
        all_system_items(store, thread_id)
            .await
            .into_iter()
            .filter(|text| !text.starts_with(crate::runtime_context::STAMP_MARKER))
            .collect()
    }

    /// 线程里每回合的 `[System context update]` 时间戳（按写入顺序）。
    async fn turn_stamps(store: &MemoryThreadStore, thread_id: ThreadId) -> Vec<String> {
        all_system_items(store, thread_id)
            .await
            .into_iter()
            .filter(|text| text.starts_with(crate::runtime_context::STAMP_MARKER))
            .collect()
    }

    /// 技能清单小节里的条目数：只数 `## Available Skills` 之后的 `- **…**` 行。
    ///
    /// 不能数整条 system 的 `- **` 行：base / 股票分析工作流等静态段也可能用
    /// 同样的 markdown 列表形状（issue #175），那样会把非技能条目算进来，反而
    /// 掩盖真正的技能缺项。
    fn skill_bullets(text: &str) -> usize {
        text.split_once("## Available Skills")
            .map_or(0, |(_, skills)| {
                skills
                    .lines()
                    .filter(|line| line.starts_with("- **"))
                    .count()
            })
    }

    /// issue #193 / ADR 0032：工作区工具面配置**在下一回合**生效。
    ///
    /// 断言的是模型真正收到的 `tools`（不是 registry 的内部状态）——验收口径就是
    /// "禁用某工具后，模型工具列表里没有它"与"compact 模式下前缀变小"。
    #[tokio::test]
    async fn workspace_tool_settings_take_effect_on_the_next_turn() {
        use roostbot_protocol::tool_surface::{
            COMPACT_DESCRIPTION_CHARS, ToolExposureMode, WorkspaceToolSettings,
        };

        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        let workspace = home_workspace(&state, "user-a");
        state
            .stores
            .workspace
            .ensure_home(workspace.clone())
            .await
            .expect("建 home 工作区");
        let thread_id = ThreadId::now();
        store
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: workspace.id,
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-a",
            )
            .await
            .expect("建线程");

        let model = Arc::new(RecordingModel::new(vec![
            ModelResponse {
                text: Some("第一轮回复".to_owned()),
                ..ModelResponse::default()
            },
            ModelResponse {
                text: Some("第二轮回复".to_owned()),
                ..ModelResponse::default()
            },
        ]));

        // 第一回合：默认配置（不裁剪 + detailed）——工具面里该有的都在。
        start_in_workspace(
            &state,
            thread_id,
            Some(workspace.id),
            "第一个问题",
            1,
            Vec::new(),
            model.clone(),
            Vec::new(),
        )
        .await;
        wait_finished(&store, thread_id).await;
        let first = model.requests()[0].clone();
        assert!(
            first.tools.iter().any(|tool| tool.name == "update_plan"),
            "默认配置下工具必须在面里: {:?}",
            first
                .tools
                .iter()
                .map(|tool| &tool.name)
                .collect::<Vec<_>>()
        );

        // 回合之间改配置：只影响**下一回合**。
        state
            .stores
            .workspace
            .set_tool_settings(
                workspace.id,
                WorkspaceToolSettings {
                    disabled_tools: vec!["update_plan".to_owned()],
                    tool_exposure_mode: ToolExposureMode::Compact,
                    ..WorkspaceToolSettings::default()
                },
            )
            .await
            .expect("写工具面配置");

        let (history, turn_index) = load_history(&state, thread_id).await.expect("读历史");
        start_in_workspace(
            &state,
            thread_id,
            Some(workspace.id),
            "第二个问题",
            turn_index,
            history,
            model.clone(),
            Vec::new(),
        )
        .await;
        wait_finished(&store, thread_id).await;

        let requests = model.requests();
        assert_eq!(requests.len(), 2, "两轮各一次模型调用");
        let second = &requests[1];
        assert!(
            !second.tools.iter().any(|tool| tool.name == "update_plan"),
            "禁用的工具必须从模型工具列表里消失"
        );
        assert!(!second.tools.is_empty(), "其余工具还在面里");
        for tool in &second.tools {
            assert!(
                !tool.description.contains('\n'),
                "compact 下描述必须是一行: {}",
                tool.name
            );
            assert!(
                tool.description.chars().count() <= COMPACT_DESCRIPTION_CHARS,
                "compact 下每条描述不超过上限（省略号计入）: {} = {}",
                tool.name,
                tool.description.chars().count()
            );
        }
    }

    /// 线程里所有 `system_message` 的正文（按写入顺序）。
    async fn all_system_items(store: &MemoryThreadStore, thread_id: ThreadId) -> Vec<String> {
        store
            .load(thread_id)
            .await
            .expect("读线程")
            .items
            .into_iter()
            .filter_map(|item| match item.kind {
                ItemKind::SystemMessage { text } => Some(text),
                _ => None,
            })
            .collect()
    }

    /// 一条测试用的 bot 身份（`sync_session_system` 只读 name / role / persona 与
    /// skills，不需要真的落库）。
    fn test_bot(name: &str, persona: &str) -> Bot {
        Bot {
            id: uuid::Uuid::now_v7(),
            user_id: "user-a".to_owned(),
            workspace_id: None,
            name: name.to_owned(),
            role: roostbot_store::ROLE_ANALYST.to_owned(),
            runtime: "rust".to_owned(),
            persona: persona.to_owned(),
            avatar: serde_json::json!({}),
            provider: None,
            model: None,
            skills: Vec::new(),
            tools_allow: Vec::new(),
            tools_deny: Vec::new(),
            approval: ApprovalMode::Ask,
            memory_scopes: Vec::new(),
            status: BotStatus::Active,
            primary_thread_id: None,
            created_by: "user-a".to_owned(),
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    /// T8b：会话级 system 只写一次；清单没变不追加；变化恰好追加一条。
    ///
    /// 这是"头部不变量"在**真实落库/投影链路**上的验收：写入顺序 = 历史顺序，
    /// 所以第一次的 system 在任何 user 之前，追加的 system 在本轮 user 之前。
    #[tokio::test]
    async fn session_system_written_once_then_appended_only_on_change() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        let workspace = home_workspace(&state, "user-a");
        state
            .stores
            .workspace
            .ensure_home(workspace.clone())
            .await
            .expect("建 home 工作区");
        let thread_id = ThreadId::now();
        store
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: workspace.id,
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-a",
            )
            .await
            .expect("建线程");
        state
            .stores
            .skills
            .create(NewSkill::new("user-a", None, "review", "正文"))
            .await
            .expect("建技能");

        // 第一回合：写会话级头部（一次）。
        let _ = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        let first = session_items(&store, thread_id).await;
        assert_eq!(first.len(), 1, "会话级 system 只写一次");
        assert!(first[0].contains("- **review**"), "清单进了系统提示");
        let stored = store.load(thread_id).await.expect("读线程");
        assert!(
            stored
                .thread
                .expect("线程存在")
                .settings
                .skills_hash
                .is_some(),
            "hash 必须回填线程设置"
        );

        // 第二回合：清单没变 → 不追加、不写库。
        let _ = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        assert_eq!(session_items(&store, thread_id).await, first);

        // 清单变化 → 恰好追加一条；历史里的第一条仍然是会话级头部。
        state
            .stores
            .skills
            .create(NewSkill::new("user-a", None, "deploy", "发布"))
            .await
            .expect("加技能");
        let _ = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        let changed = session_items(&store, thread_id).await;
        assert_eq!(changed.len(), 2, "变化只追加一条");
        assert_eq!(changed[0], first[0], "会话级头部不能被改写");
        assert!(changed[1].contains("- **deploy**"), "追加的是新清单");

        // 第三回合：又没变 → 仍然只有两条。
        let _ = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        assert_eq!(session_items(&store, thread_id).await, changed);

        // 投影：头部在最前、旧清单位于历史中的追加位置。
        let projected = roostbot_history::project(
            &store.load(thread_id).await.expect("读线程").items,
            &ProjectionPolicy::default(),
        );
        assert_eq!(projected[0].role, roostbot_agent::Role::System);
        assert_eq!(projected[0].content, changed[0]);
        // 只数**会话级** system：每回合的 `[System context update]` 时间戳不是头部。
        assert_eq!(
            projected
                .iter()
                .filter(|message| message.role == roostbot_agent::Role::System)
                .filter(|message| !message
                    .content
                    .starts_with(crate::runtime_context::STAMP_MARKER))
                .count(),
            2
        );
        // 时间戳确实进了请求上下文（每回合一条，或同一分钟内的重试合并）。
        assert!(
            projected.iter().any(|message| message
                .content
                .starts_with(crate::runtime_context::STAMP_MARKER)),
            "回合 system 里必须有当前时间: {projected:?}"
        );
    }

    /// 建一个带 home 工作区 + 一条 `demo` 技能的线程（issue #92 的测试夹具）。
    async fn skill_thread_fixture() -> (Arc<MemoryThreadStore>, AppState, ThreadId) {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        let workspace = home_workspace(&state, "user-a");
        state
            .stores
            .workspace
            .ensure_home(workspace.clone())
            .await
            .expect("建 home 工作区");
        let thread_id = ThreadId::now();
        store
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: workspace.id,
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-a",
            )
            .await
            .expect("建线程");
        state
            .stores
            .skills
            .create(NewSkill::new("user-a", None, "demo", "正文"))
            .await
            .expect("建技能");
        (store, state, thread_id)
    }

    /// issue #92：线程设置里记录过的技能，在下一回合的会话 system 清单里标
    /// 「已加载」；走的仍是既有的 in-history 追加（头部不改写、只追加一条）。
    #[tokio::test]
    async fn loaded_skills_are_marked_in_the_next_session_system() {
        let (store, state, thread_id) = skill_thread_fixture().await;
        let known = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None)
            .await
            .expect("算出本回合可用技能名");
        assert!(known.iter().any(|name| name == "demo"), "{known:?}");
        let first = session_items(&store, thread_id).await;
        assert_eq!(first.len(), 1);
        assert!(
            first[0].contains("- **demo**"),
            "清单里有 demo: {}",
            first[0]
        );
        assert!(!first[0].contains("已加载"), "还没读过，不该标注");

        // 读触发落库（生产路径：read_file 成功后中间件调 add_skills_loaded）。
        store
            .add_skills_loaded(thread_id, &["demo".to_owned()])
            .await
            .expect("记录已加载");

        let _ = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        let after = session_items(&store, thread_id).await;
        assert_eq!(after.len(), 2, "标注变化只追加一条");
        assert_eq!(after[0], first[0], "会话级头部不能被改写");
        assert!(
            after[1].contains("- **demo**（已加载）"),
            "追加的清单要标已加载: {}",
            after[1]
        );

        // 内容没再变 → 不重复追加。
        let _ = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        assert_eq!(session_items(&store, thread_id).await, after);
    }

    /// issue #92 验收：回合内 `read_file` 读到 `.agents/skills/demo/SKILL.md`
    /// → 线程设置 `skills_loaded` 含 demo → 下一回合 system 标「已加载」。
    #[tokio::test]
    async fn reading_skill_md_marks_the_skill_loaded_for_later_turns() {
        let (store, state, thread_id) = skill_thread_fixture().await;
        // 先跑一次会话 system：物化 SKILL.md，并拿到本回合可用技能名（中间件的校验集合）。
        let known = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None)
            .await
            .expect("算出技能名");
        assert!(known.iter().any(|name| name == "demo"));

        let model = Arc::new(RecordingModel::new(vec![
            ModelResponse {
                tool_calls: vec![ToolCall {
                    id: "call-read-skill".to_owned(),
                    name: "read_file".to_owned(),
                    args: serde_json::json!({ "path": ".agents/skills/demo/SKILL.md" }),
                }],
                ..ModelResponse::default()
            },
            ModelResponse {
                text: Some("读完了".to_owned()),
                ..ModelResponse::default()
            },
        ]));
        start_with_known_skills(
            &state,
            thread_id,
            "读一下 demo 技能",
            1,
            Vec::new(),
            model,
            Vec::new(),
            Some(known),
        )
        .await;
        wait_finished(&store, thread_id).await;

        let loaded = store
            .load(thread_id)
            .await
            .expect("读线程")
            .thread
            .expect("线程存在")
            .settings
            .skills_loaded;
        assert_eq!(
            loaded,
            vec!["demo".to_owned()],
            "读 SKILL.md 后线程设置必须记 demo"
        );

        // 下一回合：清单里标「已加载」（正文不重复注入，仍在上一轮 tool result 里）。
        let _ = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        let systems = session_items(&store, thread_id).await;
        assert!(
            systems
                .last()
                .expect("至少一条会话 system")
                .contains("- **demo**（已加载）"),
            "下一回合清单要标已加载: {systems:?}"
        );
    }

    /// issue #93 / S3 验收：chart-annotation 的工具整族门控。
    ///
    /// - 未读过 SKILL.md：请求里没有 `draw_chart_annotation` / `manage_chart_annotations`；
    /// - 回合内读到 `.agents/skills/chart-annotation/SKILL.md`：下一回合两个工具出现；
    /// - DB 停用同名技能（遮住平台内置）：可用技能集合里没有它，工具再次消失。
    #[tokio::test]
    async fn skill_gated_tools_follow_loaded_and_disabled_state() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        let workspace = home_workspace(&state, "user-a");
        state
            .stores
            .workspace
            .ensure_home(workspace.clone())
            .await
            .expect("建 home 工作区");
        let thread_id = ThreadId::now();
        store
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: workspace.id,
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-a",
            )
            .await
            .expect("建线程");

        // 先同步一次会话 system：物化平台 SKILL.md，并拿到本回合可用技能名。
        let known = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None)
            .await
            .expect("算出可用技能");
        assert!(known.iter().any(|name| name == "chart-annotation"));

        fn has_chart_tools(request: &ModelRequest) -> bool {
            ["draw_chart_annotation", "manage_chart_annotations"]
                .iter()
                .all(|name| request.tools.iter().any(|tool| tool.name.as_str() == *name))
        }

        // 回合 1：未加载 → 工具不可见。
        let model = Arc::new(RecordingModel::new(vec![
            ModelResponse {
                tool_calls: vec![ToolCall {
                    id: "call-read-chart-skill".to_owned(),
                    name: "read_file".to_owned(),
                    args: serde_json::json!({
                        "path": ".agents/skills/chart-annotation/SKILL.md"
                    }),
                }],
                ..ModelResponse::default()
            },
            ModelResponse {
                text: Some("读完了".to_owned()),
                ..ModelResponse::default()
            },
        ]));
        let (history, turn_index) = load_history(&state, thread_id).await.expect("读历史");
        start_with_known_skills(
            &state,
            thread_id,
            "画个图",
            turn_index,
            history,
            model.clone(),
            Vec::new(),
            Some(known.clone()),
        )
        .await;
        wait_finished(&store, thread_id).await;
        let requests = model.requests();
        let first = &requests[0];
        assert!(
            !has_chart_tools(first),
            "未加载 chart-annotation 时不能广告图表工具: {:?}",
            first
                .tools
                .iter()
                .map(|tool| &tool.name)
                .collect::<Vec<_>>()
        );
        // 读文件是生产路径：中间件把技能名合并进线程设置。
        let loaded = store
            .load_thread(thread_id)
            .await
            .expect("读线程")
            .expect("线程存在")
            .settings
            .skills_loaded;
        assert!(
            loaded.iter().any(|name| name == "chart-annotation"),
            "读到 SKILL.md 后线程设置要记已加载: {loaded:?}"
        );

        // 回合 2：已加载 → 下一回合出现。
        let model = Arc::new(RecordingModel::new(vec![ModelResponse {
            text: Some("画好了".to_owned()),
            ..ModelResponse::default()
        }]));
        let (history, turn_index) = load_history(&state, thread_id).await.expect("读历史");
        start_with_known_skills(
            &state,
            thread_id,
            "标一下这条线",
            turn_index,
            history,
            model.clone(),
            Vec::new(),
            Some(known.clone()),
        )
        .await;
        wait_finished(&store, thread_id).await;
        let requests = model.requests();
        assert!(
            has_chart_tools(&requests[0]),
            "加载后下一回合必须出现图表工具: {:?}",
            requests[0]
                .tools
                .iter()
                .map(|tool| &tool.name)
                .collect::<Vec<_>>()
        );

        // DB 停用同名技能：停用行遮住平台内置，可用技能集合里没有它。
        state
            .stores
            .skills
            .create(NewSkill::new(
                "user-a",
                None,
                "chart-annotation",
                "---\nname: chart-annotation\ndescription: 用户版\n---\n# 用户版\n",
            ))
            .await
            .expect("建同名技能");
        state
            .stores
            .skills
            .update(
                "user-a",
                None,
                "chart-annotation",
                roostbot_store::SkillPatch {
                    enabled: Some(false),
                    ..roostbot_store::SkillPatch::default()
                },
            )
            .await
            .expect("停用技能");
        let known_disabled =
            sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None)
                .await
                .expect("重新算可用技能");
        assert!(
            !known_disabled.iter().any(|name| name == "chart-annotation"),
            "停用后清单里不能再有 chart-annotation: {known_disabled:?}"
        );

        // 回合 3：即使线程里还留着旧的「已加载」记录，停用后工具也必须消失。
        let model = Arc::new(RecordingModel::new(vec![ModelResponse {
            text: Some("现在不能标注了".to_owned()),
            ..ModelResponse::default()
        }]));
        let (history, turn_index) = load_history(&state, thread_id).await.expect("读历史");
        start_with_known_skills(
            &state,
            thread_id,
            "再标一条",
            turn_index,
            history,
            model.clone(),
            Vec::new(),
            Some(known_disabled),
        )
        .await;
        wait_finished(&store, thread_id).await;
        let requests = model.requests();
        assert!(
            !has_chart_tools(&requests[0]),
            "停用后图表工具必须从工具面移除: {:?}",
            requests[0]
                .tools
                .iter()
                .map(|tool| &tool.name)
                .collect::<Vec<_>>()
        );
    }

    /// issue #56 / #91：会话 system 列出全部平台技能，并告诉模型去读 SKILL.md。
    /// 回合开始后 45 个平台技能文件都在工作区里，且与内置资产逐字节相同。
    #[tokio::test]
    async fn session_system_lists_platform_skills_as_files() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        let workspace = home_workspace(&state, "user-a");
        state
            .stores
            .workspace
            .ensure_home(workspace.clone())
            .await
            .expect("建 home 工作区");
        let thread_id = ThreadId::now();
        store
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: workspace.id,
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-a",
            )
            .await
            .expect("建线程");

        let _ = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        let items = session_items(&store, thread_id).await;
        assert_eq!(items.len(), 1, "会话级 system 只写一次");
        let text = &items[0];
        assert!(
            text.contains("## Available Skills"),
            "清单标题对齐 dsalpha: {text}"
        );
        assert!(
            text.contains("`.agents/skills/{name}/SKILL.md`"),
            "激活方式是读 SKILL.md: {text}"
        );
        assert!(
            text.contains("- **market-watch**:"),
            "内置技能必须在清单里: {text}"
        );
        assert!(
            text.contains("- **morning-note**:"),
            "清单要覆盖全部内置技能: {text}"
        );
        assert!(
            !text.contains("没有工作区文件"),
            "物化之后不能再说内置技能没有文件: {text}"
        );
        assert!(
            !text.contains("### Your skills"),
            "没有用户技能时不写空的 Your skills 节: {text}"
        );
        let bullets = skill_bullets(text);
        assert_eq!(
            bullets,
            crate::platform_skills::PLATFORM_SKILLS.len(),
            "内置项一个都不能少: {text}"
        );

        let root = state.workspace_root(&workspace);
        for skill in crate::platform_skills::PLATFORM_SKILLS {
            let path = root
                .join(".agents/skills")
                .join(skill.name)
                .join("SKILL.md");
            let content = std::fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("平台技能文件不可读 {}: {err}", path.display()));
            assert_eq!(content, skill.content, "{}", skill.name);
        }
        let manifest =
            std::fs::read_to_string(root.join(".roostbot/skills-manifest.json")).expect("平台清单");
        assert!(manifest.contains("\"market-watch\""), "{manifest}");
    }

    /// issue #56：同名用户技能遮住内置项（与 `GET /skills` 的 shadow 语义一致）。
    #[tokio::test]
    async fn user_skill_shadows_the_platform_entry() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        let workspace = home_workspace(&state, "user-a");
        state
            .stores
            .workspace
            .ensure_home(workspace.clone())
            .await
            .expect("建 home 工作区");
        let thread_id = ThreadId::now();
        store
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: workspace.id,
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-a",
            )
            .await
            .expect("建线程");
        state
            .stores
            .skills
            .create(
                NewSkill::new("user-a", None, "market-watch", "正文")
                    .with_description(Some("用户自己的盘面监视".to_owned())),
            )
            .await
            .expect("建同名用户技能");

        let _ = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        let items = session_items(&store, thread_id).await;
        let text = &items[0];
        assert!(
            text.contains("### Your skills\n- **market-watch**: 用户自己的盘面监视"),
            "用户技能顶替内置项: {text}"
        );
        let platform_desc = crate::platform_skills::get("market-watch")
            .expect("内置技能")
            .description();
        assert!(
            !text.contains(&platform_desc),
            "被遮住的内置描述不能再出现: {text}"
        );
        assert!(
            text.contains("- **morning-note**:"),
            "其它内置项不受影响: {text}"
        );
        let bullets = skill_bullets(text);
        assert_eq!(
            bullets,
            crate::platform_skills::PLATFORM_SKILLS.len(),
            "用户项补上被遮住的那一个，总数不变: {text}"
        );

        let file = state
            .workspace_root(&workspace)
            .join(".agents/skills/market-watch/SKILL.md");
        assert_eq!(
            std::fs::read_to_string(&file).expect("同名技能文件"),
            "正文",
            "磁盘上的文件必须是用户版本"
        );
        let manifest = std::fs::read_to_string(
            state
                .workspace_root(&workspace)
                .join(".roostbot/skills-manifest.json"),
        )
        .expect("平台清单");
        assert!(
            !manifest.contains("\"market-watch\""),
            "平台清单与列表一致：被遮住的名字不在里面: {manifest}"
        );
    }

    /// issue #26 ①：投资画像进会话级 system，且只在内容变化时追加。
    ///
    /// 验收三点：
    /// 1. 没设置 → 不注入空小节（会话头部与旧行为逐字节相同）；
    /// 2. 设置后 → 画像进 system；同一份偏好再次同步**不追加**（两次请求前缀一致）；
    /// 3. 改偏好 → 追加一条新 system，旧头部逐字节不动。
    #[tokio::test]
    async fn investing_profile_is_injected_and_only_appended_on_change() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        let workspace = home_workspace(&state, "user-a");
        state
            .stores
            .workspace
            .ensure_home(workspace.clone())
            .await
            .expect("建 home 工作区");
        state
            .stores
            .user
            .get_or_create("user-a")
            .await
            .expect("建用户");
        let thread_id = ThreadId::now();
        store
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: workspace.id,
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-a",
            )
            .await
            .expect("建线程");

        // 没设置：头部是基础提示 + 技能清单（平台内置恒在），没有空画像小节。
        let _ = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        let first = session_items(&store, thread_id).await;
        assert_eq!(first.len(), 1);
        assert!(first[0].starts_with(&crate::system_prompt::base()));
        assert!(
            first[0].contains("- **market-watch**:"),
            "平台技能清单在头部里: {first:?}"
        );
        assert!(!first[0].contains("用户投资画像"));

        // 设置画像：第二条 system 带上画像，第一条头部不改。
        state
            .stores
            .user
            .put_preferences(
                "user-a",
                &serde_json::json!({
                    "risk_preference": { "risk_level": "moderate" },
                    "investment_preference": {
                        "markets": ["us", "hk"],
                        "styles": ["value"],
                        "sectors": ["semiconductors"]
                    },
                    "agent_preference": {
                        "research_depth": "adaptive",
                        "output_format": ["markdown", "text", "visual"]
                    }
                }),
            )
            .await
            .expect("写偏好");
        let _ = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        let injected = session_items(&store, thread_id).await;
        assert_eq!(injected.len(), 2, "画像变化只追加一条");
        assert_eq!(injected[0], first[0], "会话头部不能被改写");
        assert!(injected[1].contains("- 风险偏好：稳健"), "{}", injected[1]);
        assert!(injected[1].contains("- 关注市场：美股、港股"));
        assert!(injected[1].contains("- 回答形式：Markdown 报告"));

        // 同一份偏好：不追加——两次请求的 system 逐字节相同。
        let _ = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        assert_eq!(session_items(&store, thread_id).await, injected);

        // 改风险偏好：追加第三条，旧的两条保持原样。
        state
            .stores
            .user
            .put_preferences(
                "user-a",
                &serde_json::json!({
                    "risk_preference": { "risk_level": "aggressive" }
                }),
            )
            .await
            .expect("改偏好");
        let _ = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        let changed = session_items(&store, thread_id).await;
        assert_eq!(changed.len(), 3, "改偏好只追加一条");
        assert_eq!(&changed[..2], &injected[..], "历史 system 不能被改写");
        assert!(changed[2].contains("- 风险偏好：激进"), "{}", changed[2]);

        // 投影顺序：第一条 system 仍然在最前，模型看到的是追加后的最新偏好。
        let projected = roostbot_history::project(
            &store.load(thread_id).await.expect("读线程").items,
            &ProjectionPolicy::default(),
        );
        assert_eq!(projected[0].role, roostbot_agent::Role::System);
        assert_eq!(projected[0].content, changed[0]);
        assert!(
            projected
                .iter()
                .any(|message| message.content.contains("- 风险偏好：激进")),
            "最新偏好必须在投影里"
        );
    }

    /// issue #188：运行时上下文进会话头部（工作区 / 时区与规则 / 记忆索引 / 任务目录），
    /// 而**每回合的绝对时间单独追加**一条 `[System context update]`。
    ///
    /// 验收：
    /// 1. 头部出现工作区（名称/描述/根目录）、时区与相对日期规则、两层 `memory.md`
    ///    的正文（细节文件不读）、任务目录约定；
    /// 2. 什么都没变 → 头部逐字节不变、不追加（前缀缓存）；
    /// 3. 改工作区描述 → 只追加一条新头部，旧头部字节不动；
    /// 4. 绝对时间**不在**稳定段里（否则 hash 每回合都变）。
    #[tokio::test]
    async fn runtime_context_lands_in_the_session_head() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        let mut workspace = home_workspace(&state, "user-a");
        workspace.description = Some("看美股与中概".to_owned());
        state
            .stores
            .workspace
            .ensure_home(workspace.clone())
            .await
            .expect("建 home 工作区");
        state
            .stores
            .user
            .get_or_create("user-a")
            .await
            .expect("建用户");
        state
            .stores
            .user
            .put_preferences(
                "user-a",
                &serde_json::json!({ "timezone": "Asia/Shanghai" }),
            )
            .await
            .expect("写时区");
        let thread_id = ThreadId::now();
        store
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: workspace.id,
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-a",
            )
            .await
            .expect("建线程");

        // 两层记忆索引：只写索引文件，细节文件（details/*.md）不写——注入器不许读它。
        let user_root = state.stores.memory.user_root("user-a");
        std::fs::create_dir_all(&user_root).expect("建用户记忆根");
        std::fs::write(
            user_root.join(crate::runtime_context::MEMORY_INDEX_FILE),
            "- 长期偏好 → details/pref.md\n",
        )
        .expect("写用户索引");
        let ws_tier = state
            .stores
            .memory
            .workspace_root(&state.workspace_root(&workspace));
        std::fs::create_dir_all(&ws_tier).expect("建工作区记忆根");
        std::fs::write(
            ws_tier.join(crate::runtime_context::MEMORY_INDEX_FILE),
            "- 本工作区结论 → details/ws.md\n",
        )
        .expect("写工作区索引");

        sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        let first = session_items(&store, thread_id).await;
        assert_eq!(first.len(), 1, "会话 system 只写一次");
        let head = &first[0];
        assert!(head.starts_with(&crate::system_prompt::base()));
        assert!(head.contains("## 当前工作区"), "{head}");
        assert!(head.contains("- 名称：home"), "{head}");
        assert!(
            head.contains("- 描述：看美股与中概"),
            "工作区描述要进头部: {head}"
        );
        assert!(head.contains("- 根目录：`"), "工作区根路径要进头部: {head}");
        assert!(head.contains("## 时间与时区"), "{head}");
        assert!(head.contains("用户时区：Asia/Shanghai"), "{head}");
        assert!(
            head.contains("换算成绝对日期"),
            "相对日期规则必须在: {head}"
        );
        assert!(head.contains("## 记忆索引"), "{head}");
        assert!(
            head.contains(crate::runtime_context::USER_MEMORY_INDEX),
            "用户级索引要进头部: {head}"
        );
        assert!(head.contains("- 长期偏好 → details/pref.md"), "{head}");
        assert!(
            head.contains(crate::runtime_context::WORKSPACE_MEMORY_INDEX),
            "工作区级索引要进头部: {head}"
        );
        assert!(head.contains("- 本工作区结论 → details/ws.md"), "{head}");
        assert!(head.contains("## 任务目录"), "{head}");
        assert!(
            !head.contains("当前时间："),
            "绝对时间不能进稳定段（否则 hash 每回合都变）: {head}"
        );

        // 每回合的时间戳：单独一条，带当前时间与时区。
        let stamps = turn_stamps(&store, thread_id).await;
        assert_eq!(stamps.len(), 1, "第一回合一条时间戳");
        assert!(stamps[0].starts_with(crate::runtime_context::STAMP_MARKER));
        assert!(stamps[0].contains("当前时间："), "{}", stamps[0]);
        assert!(stamps[0].contains("Asia/Shanghai"), "{}", stamps[0]);
        assert!(stamps[0].contains("UTC+08:00"), "{}", stamps[0]);

        // 什么都没变：头部逐字节不变，不追加。
        sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        assert_eq!(session_items(&store, thread_id).await, first);

        // 改工作区描述：只追加一条，旧头部保持原样。
        let mut described = workspace.clone();
        described.description = Some("只看港股".to_owned());
        state
            .stores
            .workspace
            .update(described)
            .await
            .expect("改工作区描述");
        sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        let changed = session_items(&store, thread_id).await;
        assert_eq!(changed.len(), 2, "描述变化只追加一条");
        assert_eq!(changed[0], first[0], "历史头部不能被改写");
        assert!(changed[1].contains("- 描述：只看港股"), "{}", changed[1]);

        // 记忆索引清空：整段消失（不留空标题）。
        std::fs::remove_file(user_root.join(crate::runtime_context::MEMORY_INDEX_FILE))
            .expect("删用户索引");
        std::fs::remove_file(ws_tier.join(crate::runtime_context::MEMORY_INDEX_FILE))
            .expect("删工作区索引");
        sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        let cleared = session_items(&store, thread_id).await;
        assert_eq!(cleared.len(), 3, "索引变化只追加一条");
        assert!(
            !cleared[2].contains("## 记忆索引"),
            "没有索引时整段不写: {}",
            cleared[2]
        );

        // issue #188 原文还点名 `.agents/memory/memory.md`（dsalpha 布局，挂在
        // 工作区根下）：两种挂载形态都没有时按候选顺序读到它，并注入真正读到的路径。
        let dsalpa = state.workspace_root(&workspace).join(".agents/memory");
        std::fs::create_dir_all(&dsalpa).expect("建 dsalpa 记忆目录");
        std::fs::write(
            dsalpa.join(crate::runtime_context::MEMORY_INDEX_FILE),
            "- dsalpa 索引 → d.md\n",
        )
        .expect("写 dsalpa 索引");
        sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        let with_dsalpa = session_items(&store, thread_id).await;
        assert_eq!(with_dsalpa.len(), 4, "索引变化只追加一条");
        assert!(
            with_dsalpa[3].contains(crate::runtime_context::WORKSPACE_MEMORY_INDEX_DSALPHA),
            "注入的是真正读到的那条路径: {}",
            with_dsalpa[3]
        );
        assert!(
            with_dsalpa[3].contains("- dsalpa 索引 → d.md"),
            "{}",
            with_dsalpa[3]
        );
    }

    /// issue #188：没有工作区（房间回合等）时稳定段写不了，但每回合的时间戳照写。
    #[tokio::test]
    async fn turn_stamp_is_written_even_without_a_workspace() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        state
            .stores
            .user
            .get_or_create("user-a")
            .await
            .expect("建用户");
        let thread_id = ThreadId::now();
        store
            .create(
                Thread {
                    id: thread_id,
                    // 指向一个不存在的工作区：`turn_skill_prompt` 因此算不出清单。
                    workspace_id: roostbot_core::WorkspaceId::now(),
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-a",
            )
            .await
            .expect("建线程");

        let known = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        assert!(known.is_none(), "清单算不出来 → 技能名未知");
        assert!(
            session_items(&store, thread_id).await.is_empty(),
            "工作区读不到时不写稳定段（不把读不到写成没有技能）"
        );
        let stamps = turn_stamps(&store, thread_id).await;
        assert_eq!(stamps.len(), 1, "时间戳仍然要写");
        assert!(stamps[0].contains("当前时间："), "{}", stamps[0]);
    }

    /// issue #57：bot 身份进会话 system，顺序在基础提示之后、投资画像之前；
    /// 同一身份重复同步不追加，改 persona 只追加一条（头部永不改写）。
    #[tokio::test]
    async fn bot_identity_is_injected_and_only_appended_on_persona_change() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        let workspace = home_workspace(&state, "user-a");
        state
            .stores
            .workspace
            .ensure_home(workspace.clone())
            .await
            .expect("建 home 工作区");
        state
            .stores
            .user
            .get_or_create("user-a")
            .await
            .expect("建用户");
        let thread_id = ThreadId::now();
        store
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: workspace.id,
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-a",
            )
            .await
            .expect("建线程");

        // 1) legacy（无 bot）：不注入身份段（issue #68 起技能清单仍会出现在
        //    基础提示之后，所以这里只比头部 / 身份段，不比整段字节）。
        //    平台技能清单在物化之后恒有。
        let _ = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
        let legacy = session_items(&store, thread_id).await;
        assert_eq!(legacy.len(), 1);
        assert!(
            legacy[0].starts_with(&crate::system_prompt::base()),
            "基础提示必须在头部"
        );
        assert!(
            legacy[0].contains("## Available Skills"),
            "平台技能清单在头部里"
        );
        assert!(!legacy[0].contains("你的身份"), "无 bot 不注入身份段");

        // 2) 同一线程第一次以 bot 身份跑：追加一条带身份的 system（旧头部不动）。
        let bot = test_bot("风控分析师", "  你只做风控，先问清仓位。\n");
        let _ =
            sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), Some(&bot)).await;
        let with_bot = session_items(&store, thread_id).await;
        assert_eq!(with_bot.len(), 2, "身份首次生效只追加一条");
        assert_eq!(with_bot[0], legacy[0], "会话头部不能被改写");
        assert!(
            with_bot[1].starts_with(&crate::system_prompt::base()),
            "身份段必须跟在基础提示之后"
        );
        assert!(
            with_bot[1].contains("你的身份：风控分析师（analyst）"),
            "{}",
            with_bot[1]
        );
        assert!(with_bot[1].contains("你只做风控，先问清仓位。"));
        assert!(
            !with_bot[1].contains("\n\n你只做"),
            "persona 首尾空白被去掉"
        );

        // 3) 同一份身份再跑：不追加——两次请求的 system 逐字节相同（前缀稳定）。
        let _ =
            sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), Some(&bot)).await;
        assert_eq!(session_items(&store, thread_id).await, with_bot);

        // 4) 改 persona：只追加一条新 system，历史里的两条保持原样。
        let changed = test_bot("风控分析师", "现在只做执行。");
        let _ = sync_session_system(
            &state,
            thread_id,
            TurnId::now(),
            RunId::now(),
            Some(&changed),
        )
        .await;
        let after = session_items(&store, thread_id).await;
        assert_eq!(after.len(), 3, "persona 变化只追加一条");
        assert_eq!(&after[..2], &with_bot[..], "历史 system 不能被改写");
        assert!(
            after[2].contains("你的身份：风控分析师（analyst）")
                && after[2].contains("现在只做执行。"),
            "{}",
            after[2]
        );
        assert!(!after[2].contains("先问清仓位"), "旧 persona 不该再出现");

        // 5) 头部投影仍然是最早那条无身份的 system：身份以 in-history append 生效。
        let projected = roostbot_history::project(
            &store.load(thread_id).await.expect("读线程").items,
            &ProjectionPolicy::default(),
        );
        assert_eq!(projected[0].role, roostbot_agent::Role::System);
        assert_eq!(projected[0].content, legacy[0]);
        assert!(
            projected
                .iter()
                .any(|message| message.content.contains("现在只做执行。")),
            "最新 persona 必须在投影里"
        );
    }

    /// T8b：同一线程第 2..N 回合的请求前缀（system + tools + 历史）逐字节不变。
    ///
    /// 三条会话、每轮一次模型调用；断言：
    /// 1. 每轮请求的第 0 条都是同一个会话级 system；
    /// 2. 上一轮的请求消息是下一轮请求消息的前缀（只追加）；
    /// 3. tools 跨回合逐字节相同。
    #[tokio::test]
    async fn later_turns_reuse_the_session_head_byte_for_byte() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        let workspace = home_workspace(&state, "user-a");
        state
            .stores
            .workspace
            .ensure_home(workspace.clone())
            .await
            .expect("建 home 工作区");
        let thread_id = ThreadId::now();
        store
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: workspace.id,
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-a",
            )
            .await
            .expect("建线程");
        state
            .stores
            .skills
            .create(NewSkill::new("user-a", None, "review", "正文"))
            .await
            .expect("建技能");

        let model = Arc::new(RecordingModel::new(vec![
            ModelResponse {
                text: Some("第一轮回复".to_owned()),
                ..ModelResponse::default()
            },
            ModelResponse {
                text: Some("第二轮回复".to_owned()),
                ..ModelResponse::default()
            },
            ModelResponse {
                text: Some("第三轮回复".to_owned()),
                ..ModelResponse::default()
            },
        ]));
        for (index, prompt) in ["第一个问题", "第二个问题", "第三个问题"]
            .into_iter()
            .enumerate()
        {
            // 与 `start_turn` 同序：先写会话级 system / 清单，再投影历史。
            let _ = sync_session_system(&state, thread_id, TurnId::now(), RunId::now(), None).await;
            let (history, turn_index) = load_history(&state, thread_id).await.expect("读历史");
            let expected_turn = u32::try_from(index).unwrap() + 1;
            assert_eq!(turn_index, expected_turn, "turn 序号");
            start(
                &state,
                thread_id,
                prompt,
                turn_index,
                history,
                model.clone(),
            )
            .await;
            wait_finished(&store, thread_id).await;
        }

        let requests = model.requests();
        assert_eq!(requests.len(), 3, "三轮各一次模型调用");
        // 1) 会话级 system 在第 0 条且三轮完全相同。
        for request in &requests {
            assert_eq!(request.messages[0].role, roostbot_agent::Role::System);
            assert_eq!(request.messages[0].content, requests[0].messages[0].content);
        }
        // 2) 只追加：上一轮请求是下一轮请求的前缀（wire 形状）。
        for window in requests.windows(2) {
            let previous = wire_shape(&window[0]);
            let current = wire_shape(&window[1]);
            assert!(
                current.len() > previous.len() && current[..previous.len()] == previous[..],
                "第 N+1 回合必须以第 N 回合的请求为前缀"
            );
        }
        // 3) tools 跨回合逐字节相同（空工具面同样要相等）。
        for request in &requests[1..] {
            assert_eq!(
                serde_json::to_value(&request.tools).unwrap(),
                serde_json::to_value(&requests[0].tools).unwrap()
            );
        }
    }

    /// tracing 捕获器：把格式化后的日志写进共享缓冲。
    #[derive(Debug, Clone, Default)]
    struct Capture(Arc<Mutex<Vec<u8>>>);

    impl Capture {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().expect("锁未被毒化").clone()).expect("UTF-8")
        }
    }

    impl std::io::Write for Capture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("锁未被毒化").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    #[test]
    fn turn_end_log_exposes_cache_token_fields() {
        let capture = Capture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(capture.clone())
            .finish();
        let usage = Usage {
            input_tokens: 1_234,
            output_tokens: 56,
            cache_read_tokens: 900,
            cache_write_tokens: 34,
            estimated: false,
            ..Usage::default()
        };
        tracing::subscriber::with_default(subscriber, || {
            log_turn_end(RunId::now(), TurnStatus::Completed, &usage);
        });
        let log = capture.text();
        assert!(
            log.contains("cache_read_tokens=900"),
            "日志里必须能直接检索缓存命中: {log}"
        );
        assert!(
            log.contains("cache_write_tokens=34"),
            "日志里必须有缓存写入: {log}"
        );
        assert!(log.contains("input_tokens=1234"));
        assert!(log.contains("回合结束"));
    }

    /// 不带技能时发送的请求体**逐字节不变**（快照）：一条 user 消息，没有额外块。
    ///
    /// 这是加性改动的护栏：`skills` 缺省不能顺手改动消息形状，否则所有既有会话
    /// 的前缀缓存都会在升级后失效一次。
    #[tokio::test]
    async fn a_turn_without_skills_keeps_the_request_shape() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        let thread_id = ThreadId::now();
        let model = Arc::new(RecordingModel::new(vec![ModelResponse {
            text: Some("收到".to_owned()),
            ..ModelResponse::default()
        }]));

        start(
            &state,
            thread_id,
            "早报看一下",
            1,
            Vec::new(),
            model.clone(),
        )
        .await;
        wait_finished(&store, thread_id).await;

        let requests = model.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            wire_shape(&requests[0]),
            vec![serde_json::json!({
                "role": "user",
                "content": "早报看一下",
                "tool_calls": [],
                "tool_call_id": null,
            })],
            "没有技能时消息形状必须与改动前完全一致"
        );
    }

    /// issue #56：工作区可读的回合真的把 `load_skill` 广告给模型。
    ///
    /// 装配点在 `spawn_run`（不是 `skill_catalog` 的单测里）：这里跑一次真实回合，
    /// 直接看模型请求里的工具签名，避免"解析器写好了但没接线"。
    #[tokio::test]
    async fn load_skill_is_registered_for_a_workspace_turn() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        let workspace = home_workspace(&state, "user-a");
        state
            .stores
            .workspace
            .ensure_home(workspace.clone())
            .await
            .expect("建 home 工作区");
        let thread_id = ThreadId::now();
        store
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: workspace.id,
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-a",
            )
            .await
            .expect("建线程");
        let model = Arc::new(RecordingModel::new(vec![ModelResponse {
            text: Some("好".to_owned()),
            ..ModelResponse::default()
        }]));

        start(&state, thread_id, "看看盘", 1, Vec::new(), model.clone()).await;
        wait_finished(&store, thread_id).await;

        let requests = model.requests();
        assert_eq!(requests.len(), 1);
        let names: Vec<&str> = requests[0]
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        assert!(
            names.contains(&"load_skill"),
            "工作区回合必须注册 load_skill: {names:?}"
        );
        let spec = requests[0]
            .tools
            .iter()
            .find(|tool| tool.name == "load_skill")
            .expect("工具签名");
        assert!(
            spec.parameters
                .get("properties")
                .and_then(|properties| properties.get("name"))
                .is_some(),
            "参数必须是 name: {}",
            spec.parameters
        );
    }

    /// 能力缺失（工作区读不到）时**不**广告 `load_skill`：与文件工具同一条纪律——
    /// 没有解析能力比拿错身份去读技能安全。
    #[tokio::test]
    async fn load_skill_is_not_registered_without_a_workspace() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        // 线程指向一个没有登记的工作区：`for_thread` 与 `turn_workspace_fs` 都会失败。
        let workspace = home_workspace(&state, "user-a");
        let thread_id = ThreadId::now();
        store
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: workspace.id,
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-a",
            )
            .await
            .expect("建线程");
        let model = Arc::new(RecordingModel::new(vec![ModelResponse {
            text: Some("好".to_owned()),
            ..ModelResponse::default()
        }]));

        start(&state, thread_id, "看看盘", 1, Vec::new(), model.clone()).await;
        wait_finished(&store, thread_id).await;

        let requests = model.requests();
        let names: Vec<&str> = requests[0]
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        assert!(
            !names.contains(&"load_skill"),
            "没有工作区时不该注册 load_skill: {names:?}"
        );
    }

    /// 新迁进来的技能（dcf-model / sec-filing-review）走同一条注入路径：
    /// 尾部那条临时消息里带着真实资产正文与它的 Availability 段。
    #[tokio::test]
    async fn newly_migrated_skills_inject_their_real_bodies() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        let thread_id = ThreadId::now();
        let model = Arc::new(RecordingModel::new(vec![ModelResponse {
            text: Some("模型框架搭好了".to_owned()),
            ..ModelResponse::default()
        }]));
        // 空工作区路径 = 直接命中编译期内置资产（与线上第一次发送同一状态）。
        let skills = crate::message_skills::resolve(
            std::path::Path::new("/nonexistent-skills-workspace"),
            &["dcf-model".to_owned(), "sec-filing-review".to_owned()],
        )
        .expect("两个内置技能都可解析");
        assert_eq!(skills.len(), 2);

        start_with_skills(
            &state,
            thread_id,
            "搭一个 DCF 框架",
            1,
            Vec::new(),
            model.clone(),
            skills,
        )
        .await;
        wait_finished(&store, thread_id).await;

        let requests = model.requests();
        let shape = wire_shape(&requests[0]);
        assert_eq!(shape.len(), 2, "user 消息 + 技能临时消息: {shape:?}");
        let injected = shape[1]["content"].as_str().expect("技能正文");
        assert!(
            injected.starts_with("<skill name=\"dcf-model\">"),
            "{injected:.80}"
        );
        assert!(
            injected.contains("# DCF Model Builder"),
            "dcf-model 正文进来了"
        );
        assert!(injected.contains("<skill name=\"sec-filing-review\">"));
        assert!(
            injected.contains("# SEC Filing Review"),
            "sec-filing-review 正文进来了"
        );
        assert!(
            injected.contains("## Availability in this deployment"),
            "迁移资产必须带着缺口说明进上下文"
        );
        assert!(injected.ends_with("</skill>"));

        let stored = store.load(thread_id).await.expect("读线程");
        assert!(
            !stored.items.iter().any(|item| match &item.kind {
                ItemKind::UserMessage { text, .. } => text.contains("<skill"),
                ItemKind::SystemMessage { text } => text.contains("<skill"),
                _ => false,
            }),
            "技能正文不进历史"
        );
    }

    /// 技能正文只在本轮请求里：历史尾部追加一条临时消息，items 里没有它。
    #[tokio::test]
    async fn skill_text_rides_only_the_current_turn() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        let thread_id = ThreadId::now();
        let model = Arc::new(RecordingModel::new(vec![ModelResponse {
            text: Some("画好了".to_owned()),
            ..ModelResponse::default()
        }]));
        let skills = vec![crate::message_skills::InjectedSkill {
            name: "chart-annotation".to_owned(),
            body: "# Chart Annotation Skill\n\n用 draw_chart_annotation 标注。\n".to_owned(),
        }];

        start_with_skills(
            &state,
            thread_id,
            "标一下 205 这条线",
            1,
            Vec::new(),
            model.clone(),
            skills,
        )
        .await;
        wait_finished(&store, thread_id).await;

        let requests = model.requests();
        let shape = wire_shape(&requests[0]);
        assert_eq!(shape.len(), 2, "user 消息 + 技能临时消息: {shape:?}");
        assert_eq!(shape[0]["content"], "标一下 205 这条线");
        assert_eq!(shape[1]["role"], "user", "不是 system：不动第 0 条前缀");
        let injected = shape[1]["content"].as_str().expect("技能正文");
        assert!(injected.starts_with("<skill name=\"chart-annotation\">"));
        assert!(injected.contains("# Chart Annotation Skill"), "正文进来了");
        assert!(injected.contains("draw_chart_annotation"));
        assert!(injected.ends_with("</skill>"));
        // 前缀诊断认它是临时消息（不进稳定前缀 hash）。
        assert!(
            roostbot_agent::prefix_diag::is_ephemeral(&requests[0].messages[1]),
            "技能注入必须被识别为 ephemeral"
        );
        assert!(
            !roostbot_agent::prefix_diag::is_ephemeral(&requests[0].messages[0]),
            "用户自己的话不是临时消息"
        );

        // 历史里没有技能正文：items 只有 user + assistant，且 user 文本原样。
        let stored = store.load(thread_id).await.expect("读线程");
        assert!(
            !stored.items.iter().any(|item| match &item.kind {
                ItemKind::UserMessage { text, .. } => text.contains("<skill"),
                ItemKind::SystemMessage { text } => text.contains("<skill"),
                _ => false,
            }),
            "技能正文不能落 items（历史投影不带它）: {:?}",
            stored.items
        );
        let user_text = stored
            .items
            .iter()
            .find_map(|item| match &item.kind {
                ItemKind::UserMessage { text, .. } => Some(text.clone()),
                _ => None,
            })
            .expect("user item");
        assert_eq!(user_text, "标一下 205 这条线", "用户消息一个字都不改");

        // 下一轮的历史投影里也没有技能正文：请求复跑时它只属于发生的那一轮。
        let (history, _) = load_history(&state, thread_id).await.expect("读历史");
        assert!(
            !history
                .iter()
                .any(|message| message.content.contains("<skill name=")),
            "历史投影不能带技能正文"
        );
    }

    /// 多个技能按顺序拼在**同一条**临时消息里（不是多条）。
    #[tokio::test]
    async fn several_skills_share_one_ephemeral_message() {
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .build();
        let thread_id = ThreadId::now();
        let model = Arc::new(RecordingModel::new(vec![ModelResponse {
            text: Some("好".to_owned()),
            ..ModelResponse::default()
        }]));
        let skills = vec![
            crate::message_skills::InjectedSkill {
                name: "research-conventions".to_owned(),
                body: "# Research Conventions\n".to_owned(),
            },
            crate::message_skills::InjectedSkill {
                name: "morning-note".to_owned(),
                body: "# Morning Note\n".to_owned(),
            },
        ];

        start_with_skills(
            &state,
            thread_id,
            "写一张早报",
            1,
            Vec::new(),
            model.clone(),
            skills,
        )
        .await;
        wait_finished(&store, thread_id).await;

        let requests = model.requests();
        assert_eq!(requests[0].messages.len(), 2, "两个技能合成一条消息");
        let content = &requests[0].messages[1].content;
        assert!(content.contains("<skill name=\"research-conventions\">"));
        assert!(content.contains("<skill name=\"morning-note\">"));
        assert_eq!(content.matches("<skill name=").count(), 2);
        let first = content.find("research-conventions").expect("第一个");
        let second = content.find("morning-note").expect("第二个");
        assert!(first < second, "顺序 = 请求里的顺序");
    }

    // ------------------------------------------------------------ issue #174

    /// 假沙箱执行器：内存文件表，记录每次写入的**沙箱路径**。
    #[derive(Debug, Default)]
    struct RecordingSandboxExec {
        files: Mutex<std::collections::BTreeMap<String, String>>,
        writes: Mutex<Vec<(String, String)>>,
    }

    impl RecordingSandboxExec {
        fn writes(&self) -> Vec<(String, String)> {
            self.writes.lock().expect("锁未被毒化").clone()
        }

        fn children(&self, dir: &str) -> Vec<roostbot_ports::FileInfo> {
            let prefix = format!("{}/", dir.trim_end_matches('/'));
            self.files
                .lock()
                .expect("锁未被毒化")
                .keys()
                .filter_map(|path| {
                    let rest = path.strip_prefix(&prefix)?;
                    if rest.contains('/') {
                        return None;
                    }
                    Some(roostbot_ports::FileInfo {
                        path: path.clone(),
                        size: 0,
                        is_dir: false,
                    })
                })
                .collect()
        }
    }

    #[async_trait]
    impl roostbot_ports::ExecServer for RecordingSandboxExec {
        async fn exec(
            &self,
            _request: roostbot_ports::ExecRequest,
        ) -> Result<roostbot_ports::ExecResult, roostbot_ports::ExecError> {
            Err(roostbot_ports::ExecError::Unavailable(
                "测试不执行命令".to_owned(),
            ))
        }

        async fn read_file(
            &self,
            path: &str,
            _policy: &roostbot_policy::SandboxPolicy,
        ) -> Result<String, roostbot_ports::ExecError> {
            self.files
                .lock()
                .expect("锁未被毒化")
                .get(path)
                .cloned()
                .ok_or_else(|| roostbot_ports::ExecError::Unavailable(format!("沙箱里没有 {path}")))
        }

        async fn write_file(
            &self,
            path: &str,
            contents: &str,
            _policy: &roostbot_policy::SandboxPolicy,
        ) -> Result<(), roostbot_ports::ExecError> {
            self.writes
                .lock()
                .expect("锁未被毒化")
                .push((path.to_owned(), contents.to_owned()));
            self.files
                .lock()
                .expect("锁未被毒化")
                .insert(path.to_owned(), contents.to_owned());
            Ok(())
        }

        async fn list(
            &self,
            path: &str,
        ) -> Result<Vec<roostbot_ports::FileInfo>, roostbot_ports::ExecError> {
            Ok(self.children(path))
        }
    }

    /// `kind = daytona` 的假 provider：执行器是上面那个内存沙箱。
    #[derive(Debug)]
    struct DaytonaTestProvider {
        exec: Arc<RecordingSandboxExec>,
    }

    #[async_trait]
    impl roostbot_ports::SandboxProvider for DaytonaTestProvider {
        fn kind(&self) -> roostbot_ports::SandboxProviderKind {
            roostbot_ports::SandboxProviderKind::Daytona
        }

        fn handle_for(&self, workspace_id: &str) -> roostbot_ports::SandboxHandle {
            roostbot_ports::SandboxHandle::new(format!("fake-daytona-{workspace_id}"), self.kind())
        }

        async fn create(
            &self,
            spec: roostbot_ports::SandboxSpec,
        ) -> Result<roostbot_ports::SandboxHandle, roostbot_ports::ExecError> {
            Ok(self.handle_for(&spec.workspace_id))
        }

        async fn state(
            &self,
            _handle: &roostbot_ports::SandboxHandle,
        ) -> Result<roostbot_ports::SandboxState, roostbot_ports::ExecError> {
            Ok(roostbot_ports::SandboxState::Ready)
        }

        async fn stop(
            &self,
            _handle: &roostbot_ports::SandboxHandle,
        ) -> Result<(), roostbot_ports::ExecError> {
            Ok(())
        }

        async fn archive(
            &self,
            _handle: &roostbot_ports::SandboxHandle,
        ) -> Result<(), roostbot_ports::ExecError> {
            Err(roostbot_ports::ExecError::Unavailable(
                "测试不归档".to_owned(),
            ))
        }

        async fn remove(
            &self,
            _handle: &roostbot_ports::SandboxHandle,
        ) -> Result<(), roostbot_ports::ExecError> {
            Ok(())
        }

        async fn set_auto_stop(
            &self,
            _handle: &roostbot_ports::SandboxHandle,
            _minutes: u32,
        ) -> Result<(), roostbot_ports::ExecError> {
            Err(roostbot_ports::ExecError::Unavailable(
                "测试不设 idle".to_owned(),
            ))
        }

        async fn metadata(
            &self,
            _handle: &roostbot_ports::SandboxHandle,
        ) -> Result<serde_json::Value, roostbot_ports::ExecError> {
            Ok(serde_json::json!({ "provider": "fake-daytona" }))
        }

        fn classify_error(
            &self,
            err: &roostbot_ports::ExecError,
        ) -> roostbot_ports::SandboxFailureKind {
            roostbot_ports::classify_exec_error(err)
        }

        async fn exec_server(
            &self,
            _handle: &roostbot_ports::SandboxHandle,
        ) -> Result<Arc<dyn roostbot_ports::ExecServer>, roostbot_ports::ExecError> {
            Ok(Arc::clone(&self.exec) as Arc<dyn roostbot_ports::ExecServer>)
        }
    }

    /// issue #174：回合文件工具写进沙箱的文件，HTTP 文件面立刻能在同一棵树里看到。
    ///
    /// 这是"三套视图"收敛的核心断言：`turn_workspace_fs` 与
    /// `workspace_composite_fs_full` 必须选同一个默认后端；宿主工作区目录里
    /// 不能出现回合写的文件。
    #[tokio::test]
    async fn turn_file_tools_and_http_file_surface_share_the_sandbox_tree() {
        let exec = Arc::new(RecordingSandboxExec::default());
        let store = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(test_settings(), None)
            .with_thread_store(store.clone())
            .with_sandbox(Arc::new(DaytonaTestProvider {
                exec: Arc::clone(&exec),
            }))
            .build();
        let workspace = home_workspace(&state, "user-a");
        state
            .stores
            .workspace
            .ensure_home(workspace.clone())
            .await
            .expect("建 home 工作区");
        let thread_id = ThreadId::now();
        store
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: workspace.id,
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-a",
            )
            .await
            .expect("建线程");

        let turn_fs = turn_workspace_fs(&state, thread_id, None, &[], &[])
            .await
            .expect("远端 provider 下回合应有文件系统");
        turn_fs
            .write_file("probe-turn.txt", "hi-turn", true)
            .await
            .expect("回合文件工具写");

        let writes = exec.writes();
        assert_eq!(writes.len(), 1, "回合写应只发生一次: {writes:?}");
        assert!(
            writes[0].0.ends_with("/probe-turn.txt"),
            "回合文件工具应写映射后的沙箱路径: {writes:?}"
        );
        assert!(
            !state
                .workspace_root(&workspace)
                .join("probe-turn.txt")
                .exists(),
            "宿主工作区不应该有回合写的文件（沙箱是权威）"
        );

        // HTTP 文件面：同一棵沙箱树里必须看见刚写的文件。
        let principal = Principal::new("user-a");
        let http_fs =
            crate::routes::workspaces::workspace_composite_fs_full(&state, &principal, &workspace)
                .expect("HTTP 文件系统");
        let listing = http_fs.list_dir(".", 1).await.expect("列目录");
        assert!(
            listing
                .entries
                .iter()
                .any(|entry| entry.path == "probe-turn.txt"),
            "HTTP 文件面板应看到回合写的文件: {:?}",
            listing.entries
        );
        assert_eq!(
            http_fs
                .read_file("probe-turn.txt", 1, None)
                .await
                .expect("HTTP 读")
                .content,
            "hi-turn"
        );

        // `.agents/*` 仍然走宿主：写记忆不会出现在沙箱执行器里。
        http_fs
            .write_file(".agents/workspace/plan.md", "工作区计划", true)
            .await
            .expect("写工作区记忆");
        assert!(
            state
                .workspace_root(&workspace)
                .join(".agents/workspace/plan.md")
                .is_file(),
            "记忆应落在宿主工作区"
        );
        assert_eq!(
            exec.writes().len(),
            1,
            "`.agents` 写入不能进沙箱: {:?}",
            exec.writes()
        );
    }
    #[test]
    fn absolute_workspace_path_joins_relative_against_process_cwd() {
        let relative = std::path::PathBuf::from("data/workspaces/w1/home");
        let absolute = super::absolute_workspace_path(relative);
        assert!(absolute.is_absolute(), "相对路径必须变成绝对路径");
        assert!(absolute.ends_with("data/workspaces/w1/home"));
        let already = std::path::PathBuf::from("/tmp/roostbot-ws");
        assert_eq!(super::absolute_workspace_path(already.clone()), already);
    }
}
