//! 线程存储与历史投影。
//!
//! 分工：
//! - [`ThreadStore`]：只负责读写事实，不关心 UI；实现见 [`MemoryThreadStore`]
//!   与 [`PgThreadStore`]；
//! - [`HistoryProjection`]：把事实装配成"一个 turn 下面有哪些 item、按什么顺序"，
//!   以及**模型上下文**（`Vec<Message>`）；
//! - [`RetentionPolicy`]：多久、多大之后可以归档（对应 Codex 的 rollout 冷压缩）。
//!
//! **items 是模型上下文的唯一真相**：run 内帧回放走 `FrameBus`（进程内，不落库；
//! `events` 表已由 0033 删除）；跨回合的历史必须走 items。

pub mod memory;
pub mod pg;

pub use memory::MemoryThreadStore;
pub use pg::PgThreadStore;

use std::collections::BTreeSet;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use roostbot_agent::message::{Message, Role, ToolCall, summary_message};
use roostbot_core::{RunId, ThreadId};
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus};
use roostbot_protocol::{Thread, Turn, TurnStatus};
use uuid::Uuid;

use crate::{StoreError, StoredThread};

/// 历史**内容**指纹：`(id, turn, seq, status, kind)` 全部内容的稳定哈希。
///
/// 压缩写入用它做快照 CAS：摘要基于哪一份历史生成，提交时数据库里就必须还是
/// 同一份内容（见 [`ThreadStore::append_compaction`]）。只比对"最新 run + 历史
/// 尾部 id"不够：item 可以原地更新（流式 message 收尾、`CommandOutput` 作业刷新、
/// 审批决定回写），id / seq / 尾部都不变但内容变了。
///
/// 同一个进程内两次调用对同一份历史必须得到同一个值；令牌只在一次请求内使用，
/// 不跨进程持久化，所以用进程稳定的 `DefaultHasher` 即可（不是密码学摘要）。
#[must_use]
pub fn history_fingerprint(items: &[Item]) -> u64 {
    let mut hasher = DefaultHasher::new();
    items.len().hash(&mut hasher);
    for item in items {
        item.id.as_uuid().as_bytes().hash(&mut hasher);
        item.turn_id.as_uuid().as_bytes().hash(&mut hasher);
        item.seq.hash(&mut hasher);
        let status = match item.status {
            ItemStatus::Started => 0_u8,
            ItemStatus::Completed => 1,
            ItemStatus::Failed => 2,
        };
        status.hash(&mut hasher);
        if let Ok(encoded) = serde_json::to_string(&item.kind) {
            encoded.hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// 崩溃恢复清扫写进历史那条 item 的正文（issue #55）。
///
/// 用户能看到它，但**模型看不到**：投影把 `error` item 丢掉，下一回合的
/// prompt 不受影响。措辞要能自解释"为什么这里断了"，不要只写 `interrupted`。
pub const INTERRUPTED_ITEM_MESSAGE: &str =
    "回合被中断：执行进程已退出（服务重启 / 崩溃），这个回合没有正常收尾。可以直接重发消息重试。";

/// 线程列表游标：上一页最后一条的 `(updated_at, id)`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadCursor {
    pub updated_at: String,
    pub id: ThreadId,
}

/// item 历史游标：`after` / `before` 都是**线程内 `seq`**（不是偏移量），且排他。
///
/// - 两个都为 `None` → 最新一页；
/// - `before = Some(seq)` → 更旧的一页（聊天界面向上加载历史）；
/// - `after = Some(seq)` → 更新的一页（兼容旧的 `after` 语义）。
///
/// 两个同时给是调用方错误：HTTP 层回 400（`cursor_conflict`），存储层不做猜测。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PageCursor {
    pub after: Option<u64>,
    pub before: Option<u64>,
}

/// 一页历史：线程元数据 + 本页 item（`seq` 升序）+ 两个方向的相邻游标。
///
/// `next_cursor` 用作下一次 `after`，`prev_cursor` 用作下一次 `before`；
/// 没有更多时是 `None`。游标是**边界 item 的 seq**，下一页从它之后/之前开始
/// （排他），所以不会重复同一条。
#[derive(Debug, Clone, Default)]
pub struct StoredPage {
    pub thread: Option<Thread>,
    /// 置顶（`threads.pinned`）。`GET /threads/{id}` 的顶层 `is_pinned` 用它。
    pub pinned: bool,
    pub items: Vec<Item>,
    pub next_cursor: Option<u64>,
    pub prev_cursor: Option<u64>,
}

/// 列表行：线程本身 + 生命周期列（协议 `Thread` 不带归档/删除/置顶状态）。
#[derive(Debug, Clone)]
pub struct ThreadSummary {
    pub thread: Thread,
    pub archived: bool,
    /// 置顶（`threads.pinned`，迁移 `0044`）。协议 `Thread` 不带它，由
    /// `thread_json()` 补到顶层 `is_pinned`。
    pub pinned: bool,
}

/// 软删的三种结果。调用方据此决定 204 / 409 / 404。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted,
    /// 仍有 running 的回合。
    Busy,
    /// 不存在或已删。
    NotFound,
}

/// `turn → run` 反查结果（interrupt / status 用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnRun {
    pub run_id: RunId,
    pub status: TurnStatus,
}

/// fork 的结果（issue #195）。
#[derive(Debug, Clone)]
pub enum ForkOutcome {
    Forked {
        /// 新线程（元数据已复制；items 已写到 `from_seq`）。
        thread: Box<Thread>,
        /// 复制到的源线程 seq（含）。
        from_seq: u64,
        /// 复制了多少条 item。
        item_count: u64,
    },
    /// 源线程仍有 running run（含 park 中的父回合）。
    Busy,
    /// `from_item` 不属于源线程。
    ItemNotFound,
}

/// rewind 的结果（issue #195）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewindOutcome {
    Rewound {
        /// 保留的最后一条 item 的 seq（含）。
        to_seq: u64,
        /// 被截断的 item 数。
        removed_items: u64,
    },
    /// 线程仍有 running run；一条 item 都没动。
    Busy,
    /// `to_item` 不属于该线程。
    ItemNotFound,
}

/// 线程最新一次尝试的快照（retry 的入口校验，issue #122）。
///
/// `turn_id` 可空：run 可能在 `TurnStarted` 落库之前就失败了（没有回合可重跑）。
/// `retry_of_turn_id` 非空 = 这个 run 本身就是一次 retry；它的 turn 没有新的
/// user item，但可以继续被重试（ADR 0023）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatestRun {
    pub run_id: RunId,
    pub turn_id: Option<roostbot_core::TurnId>,
    pub status: TurnStatus,
    pub retry_of_turn_id: Option<roostbot_core::TurnId>,
}

/// 被崩溃恢复清扫收口的一条 run（issue #55）。
///
/// 清扫的调用方拿它做日志 / 计数；历史里那条解释用的 `error` item 已由存储
/// 在同一个事务（PG）或同一把锁（内存）里写好。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReapedRun {
    pub run_id: RunId,
    pub thread_id: ThreadId,
    /// `None` = 进程死在 `TurnStarted` 落库**之前**：这个 run 没有历史可补。
    pub turn_id: Option<roostbot_core::TurnId>,
}

/// `run_waits` 的状态机（issue #81，迁移 `0047`）。
///
/// ```text
/// waiting ──子 run 终态──> ready ──claim──> claimed ──续跑起跑──> done
///    └────────deadline 到期（claim 时按 timed_out 处理）──────────┘
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunWaitStatus {
    /// 已落库，子 run 仍在跑。
    Waiting,
    /// 子 run 已终态（或已被清扫收口），等 waker 认领。
    Ready,
    /// waker 已认领，正在起续跑回合。认领超时可被重新认领。
    Claimed,
    /// 已起续跑回合，`resumed_run_id` 指向它。
    Done,
}

impl RunWaitStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Ready => "ready",
            Self::Claimed => "claimed",
            Self::Done => "done",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "waiting" => Some(Self::Waiting),
            "ready" => Some(Self::Ready),
            "claimed" => Some(Self::Claimed),
            "done" => Some(Self::Done),
            _ => None,
        }
    }
}

/// 一行"父 run 在等子 run 终态"（issue #81）。
///
/// 这不是缓存：父回合 park 之后，**这行就是等待本身**。进程死了再启动，
/// 任何 waker 都能从这里接着唤醒父回合。
#[derive(Debug, Clone, PartialEq)]
pub struct RunWait {
    pub id: Uuid,
    pub parent_run_id: RunId,
    pub parent_thread_id: ThreadId,
    pub parent_turn_id: roostbot_core::TurnId,
    pub child_run_id: RunId,
    pub child_thread_id: ThreadId,
    /// 子代理短名（`sa-…`），诊断与重复唤醒排查用。
    pub agent_name: String,
    /// 原工具调用的 id / 名称 / 参数：续跑回合要物化**同一次**调用。
    pub tool_call_id: String,
    pub tool_name: String,
    pub tool_args: serde_json::Value,
    /// 等待上限（`wait_agent.timeout_ms`）。到点也会被唤醒（`timed_out`）。
    pub deadline_at: chrono::DateTime<chrono::Utc>,
    pub status: RunWaitStatus,
    /// 子 run 终态：`completed` / `failed` / `cancelled` / `interrupted`。
    /// `None` = 还没收口（或只是超时）。
    pub outcome: Option<String>,
    /// 子代理最后的 `agent_message`（或失败原因）。
    pub summary: Option<String>,
    /// 下一次可被认领的时间（起跑失败后的退避）。
    pub available_at: chrono::DateTime<chrono::Utc>,
    /// waker 认领时间；[`RunWaitStatus::Claimed`] 超时后可被重新认领。
    pub claimed_at: Option<chrono::DateTime<chrono::Utc>>,
    pub claimed_by: Option<String>,
    /// 续跑成功后写回的新 run。
    pub resumed_run_id: Option<RunId>,
}

/// [`ThreadStore::record_run_wait`] 的入参。
#[derive(Debug, Clone)]
pub struct NewRunWait {
    pub parent_run_id: RunId,
    pub parent_thread_id: ThreadId,
    pub parent_turn_id: roostbot_core::TurnId,
    pub child_run_id: RunId,
    pub child_thread_id: ThreadId,
    pub agent_name: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub tool_args: serde_json::Value,
    pub deadline_at: chrono::DateTime<chrono::Utc>,
}

/// 线程统计（`GET /threads/{id}/status` 用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadStats {
    pub item_count: u64,
    pub last_activity_at: Option<String>,
}

/// 线程用量聚合的原始事实（`GET /threads/{id}/usage` 的输入）。
///
/// 只搬运事实，不做除法 / 舍入：命中率、tok/s、上下文占比是 API 层的一件
/// 纯函数，两种存储实现（内存 / PG）因此不可能算出不同的数。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThreadUsageFacts {
    /// 已开始的回合数，与历史页 `turns` 同口径。
    pub turns: u32,
    /// 每个 run 的用量，按 run 开始时间升序（最后一项 = 最近一次回合）。
    ///
    /// `None` = 这个 run 没有可信用量（起跑前失败 / 旧行 / 终态未落库）；
    /// 同一个 run 重复写入只保留最后一次（重放不重复计数）。
    pub usages: Vec<Option<roostbot_core::Usage>>,
}

/// 新产生的事实（写入用）。
///
/// `ItemUpserted` 带 `run_id`：`items.run_id` 有外键，而协议里的 `Item` 不携带
/// run（item 属于 turn，run 是执行实例）。由写入方补上。
#[derive(Debug, Clone)]
pub enum ThreadEvent {
    TurnStarted(Turn),
    ItemUpserted {
        run_id: RunId,
        item: Item,
    },
    /// **同一批** item（一次事务写多条）。
    ///
    /// 为什么需要：一个回合会产出几十条 item，逐条 `append` 就是几十个事务
    /// （每条 0.7ms 实测）。写路径本来就在独立 writer 任务里，天然适合攒批：
    /// 一次事务里分配连续的 seq、一次多行 insert。
    ItemsUpserted {
        run_id: RunId,
        items: Vec<Item>,
    },
    TurnFinished {
        run_id: RunId,
        turn_id: roostbot_core::TurnId,
        status: TurnStatus,
        /// 本回合累计用量（含缓存读/写）。
        ///
        /// 由起跑方（`roostbot-api::spawn_run`）填；释放槽位等内部收尾传 `None`。
        /// PG 实现把它写进 `runs.usage`，`GET /v1/runs/{id}` 原样透出。
        usage: Option<roostbot_core::Usage>,
    },
}
/// 投影窗口：`load_tail` 默认读多少条 item。
///
/// 与 [`ProjectionPolicy::default`] 的 `max_messages`（2000）对齐并留 200 条余量：
/// 投影本来就会把更早的回合裁掉，读 5000 条再丢 3000 条是纯浪费（实测 32ms / 1.6MB）。
pub const PROJECTION_WINDOW_ITEMS: usize = 2_200;

/// 存储接口。实现可以是 Postgres、本地文件，或对另一个服务的 RPC。
#[async_trait::async_trait]
pub trait ThreadStore: Send + Sync + std::fmt::Debug {
    /// 幂等创建线程（已存在则保留原 owner，刷新 `updated_at`）。
    async fn create(&self, thread: Thread, user_id: &str) -> Result<(), StoreError>;

    /// 全量读（管理 / 导出用途）。**不要**在"每回合起跑"或"打开长线程"路径上用它：
    /// UI 历史分页走 [`Self::load_page`]，模型上下文走 [`Self::load_tail`]。
    async fn load(&self, thread_id: ThreadId) -> Result<StoredThread, StoreError>;

    /// 只读线程元数据（不带 items）：起跑前的存在性/设置检查用。
    async fn load_thread(&self, thread_id: ThreadId) -> Result<Option<Thread>, StoreError>;

    /// **投影窗口**：会话级 system（第一条）+ 最近 `limit` 条 item，按 seq 升序。
    ///
    /// 模型每回合要的是"能投影成上下文的那一段"，不是整条线程。长线程上
    /// `load` 会读满 5000 条（~1.6MB / 32ms），而投影只保留最近 2000 条消息——
    /// 这个方法是把浪费掉的那部分砍掉。
    async fn load_tail(
        &self,
        thread_id: ThreadId,
        limit: usize,
    ) -> Result<StoredThread, StoreError>;

    /// **UI 历史分页**：SQL 侧游标分页，只读需要的一页（`limit + 1` 行封顶）。
    ///
    /// 这是 `GET /threads/{id}` 的读路径。旧实现先 `load` 整条线程再在内存里
    /// 切片：5000 条 × 2KB ≈ 1.6MB / 32ms，最后丢掉 98%。这里把切片交给 SQL，
    /// 长线程打开时间不再随总条数线性增长。
    ///
    /// 语义（PG 与内存实现**逐条一致**，由同一组契约测试跑两边）：
    /// - `after` / `before` 都是排他 seq 游标，HTTP 层不允许同时给（400）；
    /// - 都不给 → 最新一页（`seq desc limit`，返回时升序）；
    /// - `before = Some(seq)` → 更旧的一页；
    /// - `after = Some(seq)` → 更新的一页（与旧的 `after` 切片语义兼容）。
    ///
    /// 返回的 `items` **统一按 seq 升序**：`derive_turns` 与前端阅读顺序都依赖它，
    /// 不因翻页方向而反转。`next_cursor` / `prev_cursor` 指向相邻页的边界 item，
    /// 没有更多时为 `None`。
    async fn load_page(
        &self,
        thread_id: ThreadId,
        cursor: PageCursor,
        limit: usize,
    ) -> Result<StoredPage, StoreError>;

    /// 最后一条会话级 system 的正文（技能清单去重用，单条查询）。
    ///
    /// 单独一个方法而不是 `load`：`sync_session_system` 只要这一个字符串，
    /// 为它读整条线程不值得。
    ///
    /// `skip_prefix`：跳过以它开头的 system —— 每回合追加的
    /// `[System context update]` 时间戳同样是 `system_message`，但**不是**"上一份
    /// 注入正文"，拿它做兜底比较会让 hash 写失败后的下一回合重复追加整条头部。
    /// `None` = 不跳过。
    async fn last_system_message(
        &self,
        thread_id: ThreadId,
        skip_prefix: Option<&str>,
    ) -> Result<Option<String>, StoreError>;

    /// 每个 turn 的**首条 item 的 seq**，按 seq 升序（= 回合的阅读顺序）。
    ///
    /// `GET /threads/{id}?before_turn=N` 用它把"第 N 个回合"翻译成排他游标：
    /// 第 N 个回合的首 seq 就是 `seq < 首 seq` 的上界，也就是"第 N 个回合之前
    /// 的全部 item"。N 的编号与 `GET /threads/{id}/turns` 的 `turn_index` 同源
    /// （1 起、按首条 item 的 seq 排序）。
    ///
    /// 单独一个方法而不是 `load` 整条线程再分组：长线程上翻一页不该读 5000 条
    /// （PG 实现就是一条 `group by turn_id` 的聚合查询）。
    async fn turn_start_seqs(
        &self,
        thread_id: ThreadId,
    ) -> Result<Vec<(roostbot_core::TurnId, u64)>, StoreError>;

    async fn append(&self, thread_id: ThreadId, event: ThreadEvent) -> Result<(), StoreError>;

    /// **压缩写入**（`POST /threads/{id}/summarize|offload`）：把摘要 / 账本 items
    /// 一次性追加，并在**同一个事务里**确认读取快照之后历史没有变化。
    ///
    /// 四个条件任一不满足都返回 [`StoreError::Conflict`]，调用方翻成 409
    /// `compaction_in_progress` 且不落任何 item：
    /// - 线程未软删、没有 running run（新 writer 不能和摘要抢历史边界）；
    /// - 最新 run 仍是 `expected_run`（快照之后没起过新回合）；
    /// - 历史尾部仍是 `expected_tail`（快照的最后一个 item id；`None` = 线程还没有 item）；
    /// - 历史**内容**指纹仍是 `expected_fingerprint`（见 [`history_fingerprint`]）：
    ///   item 原地更新（id / seq / 尾部不变、内容变了）也会让校验失败。
    ///
    /// 并发实现（PG）：先 `select … for update` 锁住未软删的 `threads` 行——所有 item
    /// 写入都会在同一个事务里 `update threads set next_seq = next_seq + n`，因此
    /// "校验 + 写入"与并发 writer 串行化：writer 要么先提交（校验能看到），
    /// 要么排在本事务之后（摘要先落库，新回合的内容排在它后面）。锁内再读一遍
    /// 该线程的 items 重算内容指纹。
    /// 内存实现用同一把线程存储锁做同样的检查。
    async fn append_compaction(
        &self,
        thread_id: ThreadId,
        expected_run: RunId,
        expected_tail: Option<roostbot_core::ItemId>,
        expected_fingerprint: u64,
        items: Vec<Item>,
    ) -> Result<(), StoreError>;

    async fn list(&self, limit: usize) -> Result<Vec<Thread>, StoreError>;

    /// 用量聚合的原始事实（`GET /threads/{id}/usage`）。
    ///
    /// 线程不存在（或已软删）时返回空事实而不是 `NotFound`：调用方在调用前
    /// 已经用 [`Self::owner`] 做了归属校验，这里再把「别人的线程」变成 404
    /// 只会多一次查询；空事实让路由保持一条直线。
    async fn usage_facts(&self, thread_id: ThreadId) -> Result<ThreadUsageFacts, StoreError>;

    /// 子代理线程（`parent_thread_id` 非空），按 `updated_at` 倒序。
    ///
    /// 只读查询，**归属过滤在存储层做**（`user_id`），不靠调用方事后筛：
    /// 子代理是线程，跨用户列出等于泄露别人的对话。`parent` 为 `Some` 时
    /// 只取该父线程的直接子代理。
    async fn list_children(
        &self,
        user_id: &str,
        parent: Option<ThreadId>,
        limit: usize,
    ) -> Result<Vec<Thread>, StoreError>;

    /// 为该线程**抢占**一个在跑的回合。
    ///
    /// 这是并发准入的权威：同一线程同时只允许一个 running 的 run。
    /// 已被占用时返回 [`StoreError::Conflict`]，API 据此回 409 `turn_in_progress`。
    /// 必须先于 admission 槽位调用——否则会"占了槽再失败"，白占一个名额。
    async fn begin_run(&self, thread_id: ThreadId, run_id: RunId) -> Result<(), StoreError>;

    /// 为一次 **retry** 抢占线程（issue #122，ADR 0023）。
    ///
    /// 与 [`Self::begin_run`] 同一套并发准入（`runs_one_running_per_thread`），
    /// 额外写 `runs.retry_of_turn_id`。数据库的
    /// `runs_retry_of_turn` 部分唯一索引保证**同一个失败 turn 最多被重试一次**：
    /// 重复请求返回 [`StoreError::Conflict`]（调用方可用
    /// [`Self::retry_run_for_turn`] 区分「已重试」与「线程忙」）。
    async fn begin_retry_run(
        &self,
        thread_id: ThreadId,
        run_id: RunId,
        retried_turn_id: roostbot_core::TurnId,
    ) -> Result<(), StoreError>;

    /// 线程最新一次 run（按开始时间；同刻按 id）。没有 run 时 `None`。
    ///
    /// retry 只允许针对「线程最新的失败尝试」：旧 run 的 run_id 是过期的点击，
    /// 重放它会把已经重试过的 turn 再跑一遍。
    async fn latest_run(&self, thread_id: ThreadId) -> Result<Option<LatestRun>, StoreError>;

    /// 某个 turn 的 retry run（没有则 `None`）。
    ///
    /// 409 `retry_already_started` 用它回显已有的 `run_id`；也是幂等检查的读侧。
    async fn retry_run_for_turn(
        &self,
        thread_id: ThreadId,
        retried_turn_id: roostbot_core::TurnId,
    ) -> Result<Option<RunId>, StoreError>;

    /// 这个 turn 的**第一条 user item 的正文**（没有则 `None`）。
    ///
    /// retry 的语义是「从失败 turn 已落库的历史继续跑」，所以要确认这个 turn
    /// 真的有一条用户输入可回放；审批续跑等没有 user item 的 turn 不能 retry。
    /// retry 自己的 turn 也没有 user item，调用方用
    /// [`LatestRun::retry_of_turn_id`] 放行（ADR 0023）。
    async fn turn_prompt(
        &self,
        thread_id: ThreadId,
        turn_id: roostbot_core::TurnId,
    ) -> Result<Option<String>, StoreError>;

    /// 续租（心跳）：回合运行期间定期调用，写 `runs.heartbeat_at = now()`。
    ///
    /// 返回 `false` = 这个 run **已经不是 running**（被清扫收口 / 已终结）。
    /// 这是** fencing 信号**：在飞的引擎收到 `false` 必须主动停下，否则会出现
    /// "行已经 failed、引擎还在写同一个回合"的两个写手。写不进去不重试、不
    /// 重新建行——心跳只是"我还活着"的证词。
    async fn heartbeat_run(&self, run_id: RunId) -> Result<bool, StoreError>;

    /// 崩溃恢复清扫：把**心跳过期**的 running run 收口成 `failed`
    /// （`error = 'interrupted'`），并写一条 `error` item 解释为什么断了。
    ///
    /// 判据是 `coalesce(heartbeat_at, started_at) < now - lease`：
    /// - 未过期的 run **不能动**（可能是别的副本上还活着的长回合）；
    /// - 没有心跳的新 run 退回 `started_at`，所以崩溃孤儿第一次扫就能收口。
    ///
    /// 并发安全：条件 update（`where status = 'running'`）做 CAS，多进程同时扫
    /// 同一条只有一次能拿到行；因此重复调用幂等，返回空表 = 没有可收口的行。
    async fn reap_stale_runs(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        lease: chrono::TimeDelta,
    ) -> Result<Vec<ReapedRun>, StoreError>;

    /// **park 的落点**（issue #81）：记下"这个父 run 在等这个子 run 的终态"。
    ///
    /// 同一个 `parent_run_id` 重复调用返回已有行（一个 run 只会 park 一次）。
    /// 行落库之后调用方才允许返回 `Flow::Park`——否则父回合丢掉等待，
    /// 没有任何东西会再来唤醒它。
    async fn record_run_wait(&self, wait: NewRunWait) -> Result<RunWait, StoreError>;

    /// 子 run 收口：把指向它的 `waiting` 行置 `ready` 并写终态 / 摘要。
    ///
    /// 只动 `waiting`：waker 已经认领的行由认领方自己核对。返回改到的行数
    /// （0 = 没有活跃等待，幂等）。
    async fn ready_run_wait(
        &self,
        child_run_id: RunId,
        outcome: &str,
        summary: Option<&str>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, StoreError>;

    /// 认领一条可唤醒的等待（条件 UPDATE，多进程安全）。
    ///
    /// 可唤醒：`ready` / deadline 到期的 `waiting` / 认领超时的 `claimed`。
    /// `stale_before` 之前的 `claimed` 视为认领进程已死，允许重新认领。
    async fn claim_run_wait(
        &self,
        now: chrono::DateTime<chrono::Utc>,
        stale_before: chrono::DateTime<chrono::Utc>,
        worker: &str,
    ) -> Result<Option<RunWait>, StoreError>;

    /// 续跑回合已起跑：记 `resumed_run_id` 并置 `done`。
    ///
    /// `resumed_run_id = None`：历史里已经有这次调用的结果（上一次认领成功但
    /// 没来得及写回就死了），只收口等待行，不再起第二个续跑回合。
    async fn finish_run_wait(
        &self,
        id: Uuid,
        resumed_run_id: Option<RunId>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StoreError>;

    /// 起跑失败（线程忙 / 准入满）：放回 `ready`/`waiting`，`available_at` 退避。
    async fn release_run_wait(
        &self,
        id: Uuid,
        available_at: chrono::DateTime<chrono::Utc>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, StoreError>;

    /// 按父 run 读等待行（诊断 / 测试）。一个 run 最多一行。
    async fn run_wait_for_parent_run(
        &self,
        parent_run_id: RunId,
    ) -> Result<Option<RunWait>, StoreError>;

    /// 按 `run_id` 读回合状态（issue #81 的 waker 用）。
    ///
    /// 唤醒时要以**子 run 的终态**为准：`subagents` 登记行可能还没被 watcher
    /// 更新（watcher 与父进程一起死掉），`runs` 行才是清扫收口的权威。
    /// 没有对应 turn 的 run（死在 `TurnStarted` 之前）返回 `None`。
    async fn run_status(&self, run_id: RunId) -> Result<Option<TurnStatus>, StoreError>;

    /// 覆写线程设置（目前只有 `model`）。
    ///
    /// 单独一个方法而不是走 `append`：设置不是事件，没有先后顺序语义，
    /// 也不需要回放。线程不存在时返回 `NotFound`。
    async fn set_settings(
        &self,
        thread_id: ThreadId,
        settings: roostbot_protocol::item::ThreadSettings,
    ) -> Result<(), StoreError>;

    /// 记录"最近一次写进历史的技能清单 hash"（T8b 头部不变量）。
    ///
    /// 单独一个方法而不是整对象 `set_settings`：这里**只改一个字段**，
    /// 不能碰到 `model`（或以后新增的其它设置）——否则一次技能清单更新会把
    /// 线程模型抹掉。线程不存在时返回 `NotFound`。
    async fn set_skills_hash(&self, thread_id: ThreadId, hash: &str) -> Result<(), StoreError>;

    /// 合并记录"已加载的技能名"（issue #92，线程级持久化）。
    ///
    /// 与 [`Self::set_skills_hash`] 同一条纪律：**只改一个字段**，绝不整对象覆盖
    /// （并发读改写不能把 `model` / `skills_hash` 等设置抹掉）。合并语义是
    /// "并集 + 去重"：重复读同一个技能不产生新记录，旧线程（没有该字段）第一次
    /// 追加时从空集合开始。空列表 = 无操作（不写库）。线程不存在时返回 `NotFound`。
    async fn add_skills_loaded(
        &self,
        thread_id: ThreadId,
        names: &[String],
    ) -> Result<(), StoreError>;

    /// 线程所有者（`threads.user_id`）。
    ///
    /// 审批作答要区分"不是线程所有者 → 403 `approval_forbidden`"，
    /// 而线程对象本身不携带 owner。线程不存在时返回 `None`。
    async fn owner(&self, thread_id: ThreadId) -> Result<Option<String>, StoreError>;

    /// 给线程盖一次 bot 身份（批次 6b，`threads.bot_id`）。
    ///
    /// `force = false`：只在 `bot_id is null` 时写——这就是"legacy 线程首次使用时
    /// 盖一次，之后不再写"。`force = true`：线程原来带的 bot 已删或不属于这个用户，
    /// 改绑到地方的默认身份。
    ///
    /// 返回是否真的改到了行；`false` = 已经有身份（或线程不存在）。
    /// 这是**归属元数据**，不改 `updated_at`。
    async fn stamp_bot(
        &self,
        thread_id: ThreadId,
        bot_id: Uuid,
        force: bool,
    ) -> Result<bool, StoreError>;

    /// 解除父子关联（`DELETE /subagents/{name}`）：把 `parent_thread_id` 置空。
    ///
    /// **不删线程**：子代理的对话历史仍然是用户可读的事实（ADR 0013），
    /// 只是不再出现在父线程的子代理列表里。返回是否改到了行。
    async fn detach_parent(&self, thread_id: ThreadId) -> Result<bool, StoreError>;

    /// 行存在且已软删（`deleted_at` 非空）。
    ///
    /// `load` 对「不存在」与「已删」都返回 `NotFound`；起回合时需要把已删的线程
    /// 与首次创建区分开，否则会复活一个已删除的线程。
    async fn deleted(&self, thread_id: ThreadId) -> Result<bool, StoreError>;

    /// 某用户的线程分页列表（已删不出现；`archived` 选择归档/未归档）。
    ///
    /// `limit` 由调用方夹到 1..=200；`cursor` 是上一页最后一条的
    /// `(updated_at, id)`，按 `updated_at desc, id desc` 排序。
    async fn list_page(
        &self,
        user_id: &str,
        limit: usize,
        cursor: Option<ThreadCursor>,
        archived: bool,
        workspace_id: Option<Uuid>,
    ) -> Result<Vec<ThreadSummary>, StoreError>;

    /// 改标题 / 归档 / 置顶。`title` 三态：`None` 不改、`Some(None)` 清空、`Some(Some)` 写入；
    /// `archived` / `pinned` 为 `None` 时保持原值。
    async fn update_thread(
        &self,
        thread_id: ThreadId,
        title: Option<Option<String>>,
        archived: Option<bool>,
        pinned: Option<bool>,
    ) -> Result<ThreadSummary, StoreError>;

    /// 软删；有 running 回合时返回 [`DeleteOutcome::Busy`]。
    async fn soft_delete(&self, thread_id: ThreadId) -> Result<DeleteOutcome, StoreError>;

    /// 按 `(thread_id, turn_id)` 反查 run。
    async fn run_for_turn(
        &self,
        thread_id: ThreadId,
        turn_id: roostbot_core::TurnId,
    ) -> Result<Option<TurnRun>, StoreError>;

    /// 该线程当前 running 的 run（没有则 `None`）。
    async fn running_run(&self, thread_id: ThreadId) -> Result<Option<RunId>, StoreError>;

    /// 某个 run 所属的线程（没有这个 run 时 `None`）。
    ///
    /// 流 / 帧的**归属校验**用它：URL 里的 `thread_id` 只证明线程可见，
    /// `cursors` / `?run_id=` 选中的 run 必须也属于这个线程，否则就能订阅
    /// 别的线程的帧（IDOR，issue #203 review）。以持久化的 `runs` 行为准，
    /// 与 `GET /runs/{id}` 同一口径。
    async fn run_thread(&self, run_id: RunId) -> Result<Option<ThreadId>, StoreError>;

    /// 该工作区里是否还有 running 回合（`threads.workspace_id` + `runs.status`）。
    ///
    /// 搬家 / 改名 / 移动工作区目录的前置条件：有在跑的回合时目录可能正在被
    /// 读写，动它会把一个正在进行的回合打断（409 `workspace_busy`）。
    /// 软删的线程不算（它们已经不可见，也不会再起回合）。
    async fn workspace_has_running_run(
        &self,
        workspace_id: roostbot_core::WorkspaceId,
    ) -> Result<bool, StoreError>;

    /// item 数与最后活动时间。`last_activity_at` 用线程的 `updated_at`
    /// （两种存储都会在 item 写入时刷新它）。
    async fn stats(&self, thread_id: ThreadId) -> Result<ThreadStats, StoreError>;

    /// 从 `from_item` 分叉出一条新线程（issue #195，ADR 0033）。
    async fn fork_thread(
        &self,
        source_thread_id: ThreadId,
        from_item: ItemId,
        new_thread_id: ThreadId,
    ) -> Result<ForkOutcome, StoreError>;

    /// 把线程截断到 `to_item`（含）（issue #195，ADR 0033）。
    async fn rewind_thread(
        &self,
        thread_id: ThreadId,
        to_item: ItemId,
    ) -> Result<RewindOutcome, StoreError>;
}
/// 内存实现的分页选择：与 `ItemRepo::list_page` 的 SQL 逐条对应。
///
/// 只负责"选哪些行 + 最多 `limit + 1` 行 + 统一升序"；方向标志与游标由
/// [`finish_page`] 统一收尾，PG / 内存共用同一份逻辑。
pub(crate) fn select_page_items(items: &[Item], cursor: PageCursor, limit: usize) -> Vec<Item> {
    let fetch = limit.saturating_add(1);
    let mut selected: Vec<&Item> = items
        .iter()
        .filter(|item| {
            let seq = item.seq.unwrap_or(0);
            cursor.after.is_none_or(|after| seq > after)
                && cursor.before.is_none_or(|before| seq < before)
        })
        .collect();
    if cursor.after.is_some() {
        // 向后翻（旧 → 新）：取最小的 limit+1 条，多出来的是尾部。
        selected.sort_by_key(|item| item.seq.unwrap_or(0));
        selected.truncate(fetch);
    } else {
        // 最新一页 / 向前翻（新 → 旧）：取最大的 limit+1 条，再反转成升序。
        selected.sort_by_key(|item| std::cmp::Reverse(item.seq.unwrap_or(0)));
        selected.truncate(fetch);
        selected.reverse();
    }
    selected.into_iter().cloned().collect()
}

/// 把"可能多取一条"的升序行整理成一页：裁掉多取的那条、算相邻游标。
///
/// `after` = 本页朝"更新"方向取（即 `cursor.after` 存在）。向后翻时多取的
/// 一条在升序数组的尾部（更新），否则（无游标 / `before`）在头部（更旧）。
/// `raw_has_older` / `raw_has_newer` 是相对**裁剪前**页首/页尾算的。
pub(crate) fn finish_page(
    mut items: Vec<Item>,
    raw_has_older: bool,
    raw_has_newer: bool,
    after: bool,
    limit: usize,
) -> (Vec<Item>, Option<u64>, Option<u64>) {
    let overfetched = items.len() > limit;
    if overfetched {
        if after {
            items.truncate(limit);
        } else {
            items.remove(0);
        }
    }
    // 被裁掉的那条本身就是相邻方向的一行：该方向必然还有更多。
    let has_older = raw_has_older || (overfetched && !after);
    let has_newer = raw_has_newer || (overfetched && after);
    let prev_cursor = if has_older {
        items.first().and_then(|item| item.seq)
    } else {
        None
    };
    let next_cursor = if has_newer {
        items.last().and_then(|item| item.seq)
    } else {
        None
    };
    (items, next_cursor, prev_cursor)
}

/// 由 items（任意顺序）算每个 turn 的首条 item 的 seq，按 seq 升序。
///
/// 这是 `before_turn` 的锚点：第 N 组的 seq 就是"第 N 个回合"在
/// `GET /threads/{id}/turns` 里的 `turn_index`。内存实现直接分组；PG 实现用
/// 同样的语义写成一条聚合查询（`group by turn_id` + `min(seq)`），两条路径的
/// 结果由契约测试对拍。
pub(crate) fn turn_start_seqs(items: &[Item]) -> Vec<(roostbot_core::TurnId, u64)> {
    let mut starts: Vec<(roostbot_core::TurnId, u64)> = Vec::new();
    for item in items {
        let Some(seq) = item.seq else {
            continue; // 没有落库 seq 的 item 不属于可翻页的历史
        };
        if starts.iter().any(|(turn_id, _)| *turn_id == item.turn_id) {
            continue;
        }
        starts.push((item.turn_id, seq));
    }
    starts.sort_by_key(|(_, seq)| *seq);
    starts
}

/// 一个 turn 的视图。
#[derive(Debug, Clone, PartialEq)]
pub struct TurnView {
    pub turn: Turn,
    pub items: Vec<Item>,
}

/// 模型上下文的窗口策略。
///
/// 两个上限**取先到者**，且只允许在 `user_message` 边界切：
/// 工具调用与它的结果属于同一个 turn，切在中间会让模型看到孤立的 tool 消息。
///
/// T8b 起默认是**粘性**的：窗口起点按 `sticky_block_turns` 个 turn 一块量化，
/// 同一块内起点不变，头每块才动一次（而不是每回合都动）。硬截断只是最后保险，
/// 长历史应当由上下文压缩处理。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectionPolicy {
    /// 最多保留最近多少个 turn（粘性模式下是"至少保留"，最多多留一块）。
    pub max_turns: usize,
    /// 最多保留最近多少条消息。
    pub max_messages: usize,
    /// 粘性裁剪：窗口起点按块量化，头每 `sticky_block_turns` 轮才动一次。
    ///
    /// `false` = 旧行为（精确保留最近 `max_turns` / `max_messages`，起点每回合
    /// 都可能前移）。保留这个开关是为了能回退与对拍。
    pub sticky: bool,
    /// 粘性模式的块大小（turn 数）。默认 25：300 回合里最多动 12 次头。
    pub sticky_block_turns: usize,
}

impl Default for ProjectionPolicy {
    fn default() -> Self {
        // 硬截断只是**最后保险**：引擎每步先跑上下文压缩（见
        // `roostbot-compaction`），正常路径下不会走到这里。上限从 200/400 放到
        // 1000/2000，是为了让长历史**交给压缩**，而不是每回合移动一次头部；
        // 真到 1000 turn 还被截断，说明压缩完全没生效，那时留 1000 轮也比留
        // 200 轮安全。
        Self {
            max_turns: 1_000,
            max_messages: 2_000,
            sticky: true,
            sticky_block_turns: 25,
        }
    }
}

/// 把事实装配成视图（UI）或消息（模型）。
#[derive(Debug, Default, Clone, Copy)]
pub struct HistoryProjection;

impl HistoryProjection {
    /// 把 **按 position 升序** 的 items 投影成模型消息。
    ///
    /// 调用方负责保证 items 的顺序（`ItemRepo::list_by_thread` / 内存实现都按
    /// position 返回）；投影本身保持输入顺序。
    ///
    /// 丢弃：`reasoning` / `plan` / `approval_request` / `error`（不进入模型上下文）。
    ///
    /// `provider_opaque` 是例外：它不显示给用户，但必须挂回紧邻的 assistant
    /// 消息（Anthropic 工具循环要求回传 thinking 签名，见 ADR 0041）。
    ///
    /// T8b 的头部不变量：
    /// - 线程里**第一条** `system_message` 是会话级头部，投影时**置于最前**，
    ///   且不受窗口裁剪 / 摘要压缩影响（它永远在请求的第 0 条）；
    /// - 之后追加的 `system_message`（技能清单变化）留在历史中的原位——这是
    ///   "追加而不是改写头部"，已经发出的前缀仍然可复用；
    /// - 旧数据没有 `system_message` → 投影结果与以前逐字节一致（兼容）。
    #[must_use]
    pub fn project(items: &[Item], policy: &ProjectionPolicy) -> Vec<Message> {
        // 会话级 system：按传入顺序的第一条 `system_message`。它可能写在线程
        // 中途（老线程第一次装配技能清单），所以不能假设它在数组首位。
        let session_system = items.iter().find_map(|item| match &item.kind {
            ItemKind::SystemMessage { text } => Some((item.id, text.clone())),
            _ => None,
        });

        let mut messages = Vec::with_capacity(items.len());
        // 当前 turn 的第一条消息下标；`tool_call` 只并入**本 turn** 的 assistant。
        // 前导 system 之后才是第一条 user，所以初值取 system 的数量。
        let mut turn_start = 0;

        // 配对自洽的兜底：本段历史里**已经有结果**的 `call_id`。
        //
        // 一个 `ToolCall` 只有在能找到对应 `ToolResult` 时才允许进上下文。旧数据里
        // 被取消/中断的回合可能只留下 `ToolCallStarted`（一条没有结果的 `ToolCall`），
        // 投影出 `assistant.tool_calls` 后面没有 tool 消息的形状，OpenAI 兼容接口
        // 会直接 400：`An assistant message with 'tool_calls' must be followed by
        // tool messages responding to each tool_call_id`。
        //
        // 新数据由引擎在取消收尾时补合成结果（见 `Engine::synthesize_cancelled_result`），
        // 这里的跳过只服务于**上线前写坏的**历史。
        let answered: BTreeSet<&str> = items
            .iter()
            .filter_map(|item| match &item.kind {
                ItemKind::ToolResult { call_id, .. } => Some(call_id.as_str()),
                _ => None,
            })
            .collect();

        if let Some((_, text)) = &session_system {
            messages.push(Message::system(text.clone()));
            turn_start = messages.len();
        }

        for item in items {
            // 会话级头部已经放到最前，这里跳过它，避免出现两次。
            if session_system
                .as_ref()
                .is_some_and(|(id, _)| *id == item.id)
            {
                continue;
            }
            match &item.kind {
                ItemKind::SystemMessage { text } => {
                    // 追加到历史里的提示更新：留在它在历史中的位置（in-history
                    // append）。它不重置 `turn_start`（不是 user 边界）。
                    messages.push(Message::system(text.clone()));
                }
                // 图片只带**引用**进消息（path/description）；data URL 由 API 在
                // 真正发请求前解析，并且只解析最近 N 张（见 api 的 `images` 模块）。
                // 投影层不做 IO：这里是纯函数，读文件失败不该让历史投影失败。
                ItemKind::UserMessage { text, images } => {
                    let images = images
                        .iter()
                        .map(|image| {
                            roostbot_agent::message::MessageImage::unresolved(
                                image.media_type.clone(),
                                image.path.clone(),
                                image.description.clone(),
                            )
                        })
                        .collect();
                    messages.push(Message::user_with_images(text.clone(), images));
                    turn_start = messages.len();
                }
                // 只有完成的回复进上下文：started 的快照是空串（正文还在流）。
                ItemKind::AgentMessage { text } if item.status == ItemStatus::Completed => {
                    messages.push(Message::assistant(text.clone(), Vec::new()));
                }
                // provider 不透明内容属于紧邻的 assistant 回合：有文本就挂到那条
                // 消息上；没有文本（模型只想了再调工具）就先建一条空 assistant，
                // 后续 `ToolCall` 会按既有合并规则并进来。
                //
                // 不重置 `turn_start`：它不是 user 边界。
                ItemKind::ProviderOpaque { blocks } => {
                    if let Some(message) = messages
                        .last_mut()
                        .filter(|message| message.role == Role::Assistant)
                    {
                        message.opaque.extend(blocks.iter().cloned());
                    } else {
                        messages.push(
                            Message::assistant(String::new(), Vec::new())
                                .with_opaque(blocks.clone()),
                        );
                    }
                }
                ItemKind::ToolCall {
                    call_id,
                    name,
                    args,
                } => {
                    // 悬挂调用：没有结果就不产出（不产出空 assistant，也绝不产出
                    // 没有 tool 消息跟着的 tool_calls）。
                    if !answered.contains(call_id.as_str()) {
                        continue;
                    }
                    let call = ToolCall {
                        id: call_id.clone(),
                        name: name.clone(),
                        args: args.clone(),
                    };
                    let merge_into_current_turn = messages.len() > turn_start
                        && messages.last().is_some_and(|message: &Message| {
                            message.role == Role::Assistant && message.tool_calls.is_empty()
                        });
                    if merge_into_current_turn {
                        // 模型同一次响应里既说了话又调了工具：合成一条 assistant 消息。
                        if let Some(message) = messages.last_mut() {
                            message.tool_calls.push(call);
                        }
                    } else {
                        messages.push(Message::assistant(String::new(), vec![call]));
                    }
                }
                ItemKind::ToolResult {
                    call_id,
                    ok,
                    preview,
                    ..
                } => {
                    // 协议里只保存 preview（完整内容在 transcript）；失败保留 ERROR 前缀，
                    // 与引擎回给模型的形状一致。
                    let content = if *ok {
                        preview.clone()
                    } else {
                        format!("ERROR: {preview}")
                    };
                    messages.push(Message::tool_result(call_id.clone(), content));
                }
                // 压缩摘要 = 持久的**历史边界**：它之前的老消息不再回放，摘要
                // 成为上下文的第一条消息，但**保留摘要所属回合的最后一条
                // user 消息及其之后的内容**（用户这次问的是什么、已经做到哪一步，
                // 不能一起被摘要吃掉）。
                //
                // 下一轮投影因此与压缩当时的内存状态一致：`[摘要] + 当前回合原文`。
                // 摘要消息由 `summary_message` 统一包装，包装前缀只有一份实现，
                // 线上与回放的字节因此相同（前缀缓存的前提）。
                ItemKind::Summary { text } => {
                    // 会话级 system 在头部、**不是**被压缩的历史，必须原样保留：
                    // 压缩只替换它之后的历史（与线上 `CompressionHook` 跳过前导
                    // system 的口径一致）。否则摘要会让请求第 0 条从 system 变成
                    // 摘要，头部前缀整段失效。
                    let leading = messages
                        .iter()
                        .take_while(|message| message.role == Role::System)
                        .count();
                    let keep_from = messages
                        .iter()
                        .rposition(|message| message.role == Role::User)
                        .unwrap_or(leading)
                        .max(leading);
                    let mut next = Vec::with_capacity(messages.len().saturating_sub(keep_from) + 2);
                    next.extend(messages[..leading].iter().cloned());
                    next.push(summary_message(text.clone()));
                    next.extend(messages.into_iter().skip(keep_from));
                    messages = next;
                    // 摘要之后、下一条 user 之前的内容属于被压缩的那个回合。
                    turn_start = leading + 1;
                }
                // 未完成的回复与以下类型都不进模型上下文。
                ItemKind::AgentMessage { .. }
                | ItemKind::Reasoning { .. }
                | ItemKind::Plan { .. }
                | ItemKind::ApprovalRequest { .. }
                // 交棒命令的输出是 UI 事实（`command_output`）；工具结果已经以
                // `tool_result` 进过上下文，再注入一次会让同一条命令出现两遍。
                | ItemKind::CommandOutput { .. }
                // 制品事件（图表标注等）是 UI 事实；数据本身已在专用表里，
                // 模型上下文不需要再看到一份。
                | ItemKind::Artifact { .. }
                // 子代理的完成通知是父线程的 UI/审计事实；子代理的结论已经由
                // `wait_agent` 的 tool 结果进过上下文，再注入一次会重复。
                | ItemKind::SubAgentResult { .. }
                // 压缩账本是 UI 事实：tokens 与 dropped_turns 已经在摘要本身里体现，
                // 模型不需要看到"我被压缩了几次"。
                | ItemKind::Compaction { .. }
                // series 边界是**观测/归因事实**（前缀缓存为什么掉命中），不是
                // 对话内容；进上下文只会平白改写前缀。
                | ItemKind::SeriesMarker { .. }
                | ItemKind::Error { .. } => {}
            }
        }

        trim_to_window(messages, policy)
    }

    /// 把事实装配成 UI 视图：按 `turn.index` 排序，turn 内按 item id 排序
    /// （UUIDv7 天然按生成时间有序）。
    #[must_use]
    pub fn view(stored: &StoredThread) -> Vec<TurnView> {
        let mut turns = stored.turns.clone();
        turns.sort_by_key(|turn| turn.index);
        turns
            .into_iter()
            .map(|turn| {
                let mut items: Vec<Item> = stored
                    .items
                    .iter()
                    .filter(|item| item.turn_id == turn.id)
                    .cloned()
                    .collect();
                items.sort_by_key(|item| item.id.as_uuid());
                TurnView { turn, items }
            })
            .collect()
    }
}

/// 在 `user_message` 边界上裁掉过老的 turn。
///
/// 规则：
/// - 最后一个 turn 永远保留（即使它自己超过 `max_messages`，也不能切碎工具对）；
/// - 向前扩展时同时检查两个上限，任一超限就停（"取先到者"）；
/// - 没有 user 消息（理论上不该发生）时不裁，避免切出无主消息。
/// - 前导 `system` 消息**永远保留**：它是会话级头部，裁剪只能动它之后的尾部。
///
/// 粘性（`policy.sticky`）时窗口起点按 `sticky_block_turns` 个 turn 一块量化：
/// 起点向下取整到块边界，同一块内不变，所以头每块才动一次。代价是窗口最多
/// 比 `max_turns` 多留一块——这是"用一点窗口换头部稳定"的刻意选择：硬截断
/// 只是最后保险，长历史应当先被压缩处理。
///
/// `sticky = false` 保留旧行为：精确从最后一轮向前扩，两个上限取先到者。
fn trim_to_window(mut messages: Vec<Message>, policy: &ProjectionPolicy) -> Vec<Message> {
    // 前导 system 不属于"历史窗口"，永远保留，也不计入 max_messages。
    let leading_system = messages
        .iter()
        .take_while(|message| message.role == Role::System)
        .count();
    let boundaries: Vec<usize> = messages
        .iter()
        .enumerate()
        .skip(leading_system)
        .filter(|(_, message)| message.role == Role::User)
        .map(|(index, _)| index)
        .collect();

    let Some(&last) = boundaries.last() else {
        return messages;
    };

    let start = if policy.sticky {
        let total = boundaries.len();
        let keep = total.min(policy.max_turns.max(1));
        let block = policy.sticky_block_turns.max(1);
        // 至少保留最近 `max_turns` 轮；起点向下贴到块边界，因此同一块内不动。
        let mut first = (total - keep) / block * block;
        // `max_messages` 是硬约束：仍然超限时按**整块**前移（不是逐轮）。
        while first + 1 < total && messages.len() - boundaries[first] > policy.max_messages {
            first = (first + block).min(total - 1);
        }
        boundaries[first]
    } else {
        // 旧行为：从最后一轮向前逐轮扩，任一上限超限就停（"取先到者"）。
        let mut start = last;
        let mut turns = 1usize;
        for &boundary in boundaries[..boundaries.len() - 1].iter().rev() {
            let next_turns = turns + 1;
            let next_len = messages.len() - boundary;
            if next_turns > policy.max_turns || next_len > policy.max_messages {
                break;
            }
            start = boundary;
            turns = next_turns;
        }
        start
    };

    if start <= leading_system {
        // 没有可裁的历史（窗口从头开始），保持原样。
        return messages;
    }
    let tail = messages.split_off(start);
    messages.truncate(leading_system);
    messages.extend(tail);
    messages
}

/// 保留策略。骨架：只描述意图，不做清理。
#[derive(Debug, Clone, Copy)]
pub struct RetentionPolicy {
    /// 超过这个天数的 turn 可以归档。
    pub max_age_days: u32,
    /// 单线程超过这个体量可以压缩。
    pub max_items_per_thread: usize,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            max_age_days: 90,
            max_items_per_thread: 5_000,
        }
    }
}

impl RetentionPolicy {
    #[must_use]
    pub const fn should_archive(&self, age_days: u32, item_count: usize) -> bool {
        age_days > self.max_age_days || item_count > self.max_items_per_thread
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_core::{RunId, TurnId};
    use roostbot_protocol::item::{ItemId, ItemKind, ItemStatus, TurnStatus};
    use roostbot_protocol::{PlanStep, PlanStepStatus};

    fn turn(thread: ThreadId, index: u32) -> Turn {
        Turn {
            id: TurnId::now(),
            thread_id: thread,
            run_id: RunId::now(),
            index,
            status: TurnStatus::Completed,
        }
    }

    fn item(turn_id: TurnId, kind: ItemKind) -> Item {
        Item {
            seq: Some(0),
            id: ItemId::now(),
            turn_id,
            status: ItemStatus::Completed,
            kind,
        }
    }

    fn user(turn_id: TurnId, text: &str) -> Item {
        item(
            turn_id,
            ItemKind::UserMessage {
                text: text.into(),
                images: Vec::new(),
            },
        )
    }

    fn assistant(turn_id: TurnId, text: &str) -> Item {
        item(turn_id, ItemKind::AgentMessage { text: text.into() })
    }

    fn tool_call(turn_id: TurnId, call_id: &str) -> Item {
        item(
            turn_id,
            ItemKind::ToolCall {
                call_id: call_id.into(),
                name: "search".into(),
                args: serde_json::json!({ "q": "x" }),
            },
        )
    }

    fn tool_result(turn_id: TurnId, call_id: &str, ok: bool) -> Item {
        item(
            turn_id,
            ItemKind::ToolResult {
                call_id: call_id.into(),
                ok,
                preview: "3 条".into(),
                artifact: None,
            },
        )
    }

    fn text_of(message: &Message) -> &str {
        &message.content
    }

    #[test]
    fn projection_groups_items_by_turn_and_sorts() {
        let thread = ThreadId::now();
        let second = turn(thread, 2);
        let first = turn(thread, 1);
        let a = assistant(first.id, "a");
        let b = assistant(second.id, "b");

        let stored = StoredThread {
            thread: None,
            // 故意乱序传入
            turns: vec![second.clone(), first.clone()],
            items: vec![b.clone(), a.clone()],
        };
        let views = HistoryProjection::view(&stored);
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].turn.index, 1);
        assert_eq!(views[0].items.len(), 1);
        assert_eq!(views[1].turn.index, 2);
    }

    #[test]
    fn empty_turn_projects_to_no_items() {
        let thread = ThreadId::now();
        let stored = StoredThread {
            thread: None,
            turns: vec![turn(thread, 1)],
            items: vec![],
        };
        let views = HistoryProjection::view(&stored);
        assert_eq!(views.len(), 1);
        assert!(views[0].items.is_empty());
    }

    #[test]
    fn retention_archives_on_age_or_volume() {
        let policy = RetentionPolicy::default();
        assert!(!policy.should_archive(10, 100));
        assert!(policy.should_archive(91, 100));
        assert!(policy.should_archive(10, 5_001));
    }

    // ------------------------------------------------------- 历史投影

    #[test]
    fn projection_keeps_tool_pairs() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "查一下"),
            assistant(turn_id, "我来查"),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
            assistant(turn_id, "查到了"),
        ];

        let messages = HistoryProjection::project(&items, &ProjectionPolicy::default());

        assert_eq!(messages.len(), 4, "文本 + tool_call 合成一条 assistant");
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(text_of(&messages[0]), "查一下");

        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(text_of(&messages[1]), "我来查");
        assert_eq!(messages[1].tool_calls.len(), 1);
        assert_eq!(messages[1].tool_calls[0].id, "c1");

        assert_eq!(messages[2].role, Role::Tool);
        assert_eq!(messages[2].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(text_of(&messages[2]), "3 条");

        assert_eq!(messages[3].role, Role::Assistant);
        assert_eq!(text_of(&messages[3]), "查到了");
    }

    /// provider 不透明内容（thinking 签名）必须挂回 assistant 消息：
    /// 工具循环续跑时下一轮请求要靠它，但用户可见正文不能变。
    #[test]
    fn projection_reattaches_provider_opaque_content_to_the_assistant() {
        let turn_id = TurnId::now();
        let blocks = vec![roostbot_core::ProviderOpaqueBlock::Thinking {
            index: 0,
            thinking: "先看盘口".into(),
            signature: Some("sig-1".into()),
        }];
        let items = vec![
            user(turn_id, "查一下"),
            assistant(turn_id, "我来查"),
            item(
                turn_id,
                ItemKind::ProviderOpaque {
                    blocks: blocks.clone(),
                },
            ),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
        ];

        let messages = HistoryProjection::project(&items, &ProjectionPolicy::default());

        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(text_of(&messages[1]), "我来查", "正文不受不透明内容影响");
        assert_eq!(messages[1].tool_calls[0].id, "c1");
        assert_eq!(messages[1].opaque, blocks, "签名块要原样保留");

        // 模型只思考、只调工具（没有文本）时也要有一条可挂载的 assistant。
        let items = vec![
            user(turn_id, "查一下"),
            item(
                turn_id,
                ItemKind::ProviderOpaque {
                    blocks: blocks.clone(),
                },
            ),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
        ];
        let messages = HistoryProjection::project(&items, &ProjectionPolicy::default());
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(text_of(&messages[1]), "");
        assert_eq!(messages[1].opaque, blocks);
        assert_eq!(messages[1].tool_calls[0].id, "c1");
    }

    #[test]
    fn projection_synthesizes_assistant_when_tool_call_has_no_text() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "查一下"),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", false),
        ];

        let messages = HistoryProjection::project(&items, &ProjectionPolicy::default());

        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(text_of(&messages[1]), "");
        assert_eq!(messages[1].tool_calls[0].id, "c1");
        assert_eq!(messages[2].role, Role::Tool);
        assert!(
            text_of(&messages[2]).starts_with("ERROR: "),
            "失败的工具结果要带 ERROR 前缀"
        );
    }

    #[test]
    fn projection_drops_reasoning_and_plan() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "做个计划"),
            item(
                turn_id,
                ItemKind::Reasoning {
                    text: "思考…".into(),
                },
            ),
            item(
                turn_id,
                ItemKind::Plan {
                    steps: vec![PlanStep {
                        step: "第一步".into(),
                        status: PlanStepStatus::Pending,
                    }],
                },
            ),
            item(
                turn_id,
                ItemKind::ApprovalRequest {
                    kind: roostbot_core::ActionKind::ToolApproval,
                    reason: "要下单".into(),
                    action: "place_order".into(),
                    payload: serde_json::json!({}),
                    decision: None,
                    message: None,
                    tool_call_id: None,
                },
            ),
            item(
                turn_id,
                ItemKind::Error {
                    message: "boom".into(),
                },
            ),
            assistant(turn_id, "计划如下"),
        ];

        let messages = HistoryProjection::project(&items, &ProjectionPolicy::default());

        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(messages[1].role, Role::Assistant);
        assert_eq!(text_of(&messages[1]), "计划如下");
    }

    #[test]
    fn projection_cuts_at_user_boundary() {
        // 每轮 4 条消息：user / tool_call(并入 assistant) / tool_result / assistant。
        // 构造 30 轮，窄策略（20 轮）只应保留最近 20 轮 = 80 条消息。
        // 注意：默认策略是粘性 1000 轮 / 2000 条（压缩先跑，硬截断只是保险），
        // 所以这里显式传一个窄策略，并关掉粘性——这个测试守的是**旧精确行为**
        // （`sticky = false`），粘性行为另有专门测试。
        let twenty_turns = ProjectionPolicy {
            max_turns: 20,
            max_messages: 100,
            sticky: false,
            sticky_block_turns: 25,
        };
        let mut items = Vec::new();
        for index in 0..30 {
            let turn_id = TurnId::now();
            let call_id = format!("c{index}");
            items.push(user(turn_id, &format!("问{index}")));
            items.push(tool_call(turn_id, &call_id));
            items.push(tool_result(turn_id, &call_id, true));
            items.push(assistant(turn_id, &format!("答{index}")));
        }

        let messages = HistoryProjection::project(&items, &twenty_turns);
        assert_eq!(messages.len(), 80, "20 轮 × 4 条");
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(text_of(&messages[0]), "问10", "从第 10 轮开始保留 20 轮");
        assert_eq!(messages.last().unwrap().role, Role::Assistant);
        // 工具对不能被切散：每个 tool 消息前面必须出现过对应的 call_id。
        let mut seen_calls = std::collections::HashSet::new();
        for message in &messages {
            if message.role == Role::Assistant {
                seen_calls.extend(message.tool_calls.iter().map(|call| call.id.clone()));
            }
            if message.role == Role::Tool {
                let call_id = message
                    .tool_call_id
                    .clone()
                    .expect("tool 消息必须带 call_id");
                assert!(
                    seen_calls.contains(&call_id),
                    "被保留的 tool 消息缺少对应调用"
                );
            }
        }

        // 消息上限先到：10 条只够 2 轮，仍然从 user 边界开始。
        let narrow = ProjectionPolicy {
            max_turns: 100,
            max_messages: 10,
            sticky: false,
            sticky_block_turns: 25,
        };
        let messages = HistoryProjection::project(&items, &narrow);
        assert_eq!(messages.len(), 8);
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(text_of(&messages[0]), "问28");
    }

    #[test]
    fn projection_default_is_a_last_resort_not_a_hard_cut() {
        let policy = ProjectionPolicy::default();
        assert_eq!(policy.max_turns, 1_000);
        assert_eq!(policy.max_messages, 2_000);
        assert!(policy.sticky, "默认必须粘性：头每块才动一次");
        assert_eq!(policy.sticky_block_turns, 25);
        // 30 轮的对话落在默认窗口内，因此一条都不该被硬截断。
        let items: Vec<Item> = (0..30)
            .flat_map(|index| {
                let turn_id = TurnId::now();
                vec![
                    user(turn_id, &format!("问{index}")),
                    assistant(turn_id, &format!("答{index}")),
                ]
            })
            .collect();
        let messages = HistoryProjection::project(&items, &policy);
        assert_eq!(messages.len(), 60);
    }

    #[test]
    fn projection_summary_replaces_old_history_but_keeps_current_turn() {
        let old_turn = TurnId::now();
        let current_turn = TurnId::now();
        let mut items = vec![
            user(old_turn, "第一轮的问题"),
            assistant(old_turn, "第一轮的回答"),
            user(current_turn, "第二轮的问题"),
            assistant(current_turn, "第二轮的回答"),
            item(
                current_turn,
                ItemKind::Summary {
                    text: "第一轮聊了什么".into(),
                },
            ),
            // 压缩之后同一个回合里继续产生的 item。
            item(
                current_turn,
                ItemKind::Reasoning {
                    text: "压缩后继续思考".into(),
                },
            ),
            assistant(current_turn, "第二轮的最后回答"),
            user(current_turn, "第三轮的问题"),
        ];
        // 给最后一条 user 之后的回答也补上，避免"最后一轮只有 user"。
        items.push(assistant(current_turn, "第三轮的回答"));

        let messages = HistoryProjection::project(&items, &ProjectionPolicy::default());

        assert_eq!(messages[0].role, Role::User);
        assert!(
            messages[0]
                .content
                .starts_with(roostbot_agent::SUMMARY_PREFIX)
        );
        assert!(messages[0].content.contains("第一轮聊了什么"));
        // 摘要之前的整个第一轮被替换掉；摘要所属回合的 user 及其之后原样保留。
        assert_eq!(text_of(&messages[1]), "第二轮的问题");
        assert_eq!(text_of(&messages[2]), "第二轮的回答");
        assert_eq!(text_of(&messages[3]), "第二轮的最后回答");
        assert_eq!(text_of(&messages[4]), "第三轮的问题");
        assert_eq!(text_of(&messages[5]), "第三轮的回答");
        assert!(
            messages
                .iter()
                .all(|message| message.content != "第一轮的问题"),
            "摘要之前的历史不能再次进入上下文"
        );
    }

    #[test]
    fn projection_never_starts_with_orphan_tool_message() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "第一轮"),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
            assistant(turn_id, "好了"),
            user(turn_id, "第二轮"),
            assistant(turn_id, "嗯"),
        ];
        let policy = ProjectionPolicy {
            max_turns: 1,
            max_messages: 100,
            // 这个测试守的是"只保留最后一轮"的旧精确语义。
            sticky: false,
            sticky_block_turns: 25,
        };
        let messages = HistoryProjection::project(&items, &policy);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, Role::User);
        assert_eq!(text_of(&messages[0]), "第二轮");
    }

    // ------------------------------------------------- T8b：头部不变量

    fn system_message(turn_id: TurnId, text: &str) -> Item {
        item(turn_id, ItemKind::SystemMessage { text: text.into() })
    }

    /// 一条 turn 的两个 item（user + assistant），用于 300 回合模拟。
    fn turn_items(index: u32) -> Vec<Item> {
        let turn_id = TurnId::now();
        vec![
            user(turn_id, &format!("问{index}")),
            assistant(turn_id, &format!("答{index}")),
        ]
    }

    /// 会话级 system 必须置于最前、且只出现一次（即使是写在线程中途的）。
    #[test]
    fn session_system_is_hoisted_to_front_and_appears_once() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "第一轮"),
            assistant(turn_id, "第一轮回答"),
            // 老线程第一次装配技能清单：写点在线程中途，但它是会话级头部。
            system_message(turn_id, "会话级系统提示"),
            user(turn_id, "第二轮"),
            assistant(turn_id, "第二轮回答"),
        ];

        let messages = HistoryProjection::project(&items, &ProjectionPolicy::default());
        assert_eq!(messages[0].role, Role::System);
        assert_eq!(text_of(&messages[0]), "会话级系统提示");
        assert_eq!(
            messages
                .iter()
                .filter(|message| message.role == Role::System)
                .count(),
            1,
            "会话级 system 只能出现一次"
        );
        // 其它对话顺序不变。
        assert_eq!(text_of(&messages[1]), "第一轮");
        assert_eq!(text_of(&messages[2]), "第一轮回答");
        assert_eq!(text_of(&messages[3]), "第二轮");
    }

    /// 之后追加的提示更新留在历史原位——这是"追加而不是改写头部"的核心断言：
    /// 同一线程第 2 回合的 request 前缀 = 第 1 回合 request 的全部消息。
    #[test]
    fn appended_system_message_keeps_history_position_and_prefix() {
        let one = TurnId::now();
        let two = TurnId::now();
        let mut items = vec![
            system_message(one, "会话级系统提示"),
            user(one, "第一轮"),
            assistant(one, "第一轮回答"),
        ];
        let first_turn: Vec<Message> =
            HistoryProjection::project(&items, &ProjectionPolicy::default());
        assert_eq!(first_turn[0].role, Role::System);

        // 技能清单变化：追加一条 in-history system，再继续第二轮。
        items.push(system_message(two, "更新后的技能清单"));
        items.push(user(two, "第二轮"));
        items.push(assistant(two, "第二轮回答"));

        let second_turn = HistoryProjection::project(&items, &ProjectionPolicy::default());
        assert_eq!(second_turn[0].role, Role::System);
        assert_eq!(text_of(&second_turn[0]), "会话级系统提示");
        assert_eq!(
            second_turn[3].role,
            Role::System,
            "追加的提示必须在历史中的原位"
        );
        assert_eq!(text_of(&second_turn[3]), "更新后的技能清单");
        assert!(
            second_turn.len() > first_turn.len()
                && first_turn
                    .iter()
                    .zip(second_turn.iter())
                    .all(|(a, b)| a.role == b.role && a.content == b.content),
            "第二回合的请求必须以第一回合为前缀"
        );
    }

    /// 兼容：旧数据（没有 `system_message`）的投影与以前完全一样。
    #[test]
    fn legacy_items_without_system_message_project_unchanged() {
        let turn_id = TurnId::now();
        let items = vec![
            user(turn_id, "问"),
            tool_call(turn_id, "c1"),
            tool_result(turn_id, "c1", true),
            assistant(turn_id, "答"),
        ];
        let messages = HistoryProjection::project(&items, &ProjectionPolicy::default());
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].role, Role::User);
        assert!(messages.iter().all(|message| message.role != Role::System));
    }

    /// 裁剪不能把会话级 system 切掉（它是请求第 0 条）。
    #[test]
    fn trim_always_keeps_the_leading_system_message() {
        let mut items = vec![system_message(TurnId::now(), "会话级系统提示")];
        for index in 0..10 {
            items.extend(turn_items(index));
        }
        for sticky in [true, false] {
            let policy = ProjectionPolicy {
                max_turns: 2,
                max_messages: 4,
                sticky,
                sticky_block_turns: 25,
            };
            let messages = HistoryProjection::project(&items, &policy);
            assert_eq!(
                messages[0].role,
                Role::System,
                "sticky={sticky} 时头部 system 不能被裁掉"
            );
            assert_eq!(text_of(&messages[0]), "会话级系统提示");
            assert_eq!(
                messages
                    .iter()
                    .filter(|message| message.role == Role::System)
                    .count(),
                1
            );
        }
    }

    /// 摘要压缩不能把会话级 system 吃掉（压缩只替换它之后的历史）。
    #[test]
    fn summary_keeps_the_leading_system_message() {
        let turn_id = TurnId::now();
        let items = vec![
            system_message(turn_id, "会话级系统提示"),
            user(turn_id, "第一轮"),
            assistant(turn_id, "第一轮回答"),
            user(turn_id, "第二轮"),
            item(
                turn_id,
                ItemKind::Summary {
                    text: "第一轮聊了什么".into(),
                },
            ),
            assistant(turn_id, "第二轮回答"),
        ];
        let messages = HistoryProjection::project(&items, &ProjectionPolicy::default());
        assert_eq!(messages[0].role, Role::System);
        assert_eq!(text_of(&messages[0]), "会话级系统提示");
        assert!(
            messages[1]
                .content
                .starts_with(roostbot_agent::SUMMARY_PREFIX)
        );
        // 摘要之前的第一轮被压掉；system 保留，最后一条 user 及其之后保留
        // （压缩发生时"当前回合"的锚点，与线上 CompressionHook 口径一致）。
        assert!(messages.iter().all(|m| m.content != "第一轮回答"));
        assert_eq!(text_of(&messages[2]), "第二轮");
        assert_eq!(text_of(&messages[3]), "第二轮回答");
    }

    /// 300 回合模拟：粘性窗口下"头变动次数"≤ 回合数 / 25；旧行为每回合都动。
    ///
    /// 这是 T8b 验收 1 的可执行版本：用投影本身（而不是日志）数头部前移次数。
    /// 逐回合追加（每回合 2 条 item）投影，数"头部（第一条消息）变了多少次"。
    fn head_changes(items: &[Item], policy: &ProjectionPolicy) -> (u32, usize) {
        let mut previous: Option<String> = None;
        let mut changes = 0u32;
        let mut kept = 0usize;
        for end in (2..=items.len()).step_by(2) {
            let messages = HistoryProjection::project(&items[..end], policy);
            let head = messages[0].content.clone();
            if previous.as_ref().is_some_and(|last| last != &head) {
                changes += 1;
            }
            previous = Some(head);
            kept = messages.len();
        }
        (changes, kept)
    }

    #[test]
    fn sticky_trim_moves_head_at_most_once_per_block() {
        let items: Vec<Item> = (0..300).flat_map(turn_items).collect();
        let sticky = ProjectionPolicy {
            // 故意用一个会触发的窗口：若默认 1000 轮，300 回合根本不会裁。
            max_turns: 100,
            max_messages: 1_000,
            sticky: true,
            sticky_block_turns: 25,
        };
        let legacy = ProjectionPolicy {
            max_turns: 100,
            max_messages: 1_000,
            sticky: false,
            sticky_block_turns: 25,
        };

        let (sticky_changes, _) = head_changes(&items, &sticky);
        let (legacy_changes, _) = head_changes(&items, &legacy);
        assert!(
            sticky_changes <= 300 / 25,
            "粘性窗口 300 回合最多动 12 次头，实际 {sticky_changes}"
        );
        assert!(
            legacy_changes >= 100,
            "旧行为应当几乎每回合都动（实际 {legacy_changes}）"
        );
        assert!(
            sticky_changes * 4 < legacy_changes,
            "粘性必须显著减少头部变动（{sticky_changes} vs {legacy_changes}）"
        );
    }
}

/// 取"会话级 system（第一条）+ 最近 `limit` 条 item"，按 seq 升序。
///
/// 两个 store 实现共用：内存直接切数组，PG 用 `order by seq desc limit`，
/// 但**语义必须一致**（包括那条 system 不能被窗口挤掉）。
pub(crate) fn tail_window(items: &[Item], limit: usize) -> Vec<Item> {
    let Some(first_system) = items
        .iter()
        .find(|item| matches!(item.kind, ItemKind::SystemMessage { .. }))
    else {
        return items[items.len().saturating_sub(limit)..].to_vec();
    };
    let start = items.len().saturating_sub(limit);
    let mut window: Vec<Item> = items[start..].to_vec();
    // 会话级 system 不在窗口里时补在最前（它是模型上下文的头部，丢了就换身份）。
    if window.first().is_none_or(|item| item.id != first_system.id) {
        window.insert(0, first_system.clone());
    }
    window
}

#[cfg(test)]
mod tail_window_tests {
    use roostbot_core::{ItemId, TurnId};
    use roostbot_protocol::{Item, ItemKind, ItemStatus};

    use super::tail_window;

    fn user(text: &str) -> Item {
        Item {
            seq: None,
            id: ItemId::now(),
            turn_id: TurnId::now(),
            status: ItemStatus::Completed,
            kind: ItemKind::UserMessage {
                text: text.to_owned(),
                images: Vec::new(),
            },
        }
    }

    fn system(text: &str) -> Item {
        Item {
            seq: None,
            id: ItemId::now(),
            turn_id: TurnId::now(),
            status: ItemStatus::Completed,
            kind: ItemKind::SystemMessage {
                text: text.to_owned(),
            },
        }
    }

    #[test]
    fn keeps_the_tail_when_it_fits() {
        let items: Vec<Item> = (0..10).map(|i| user(&i.to_string())).collect();
        let window = tail_window(&items, 4);
        assert_eq!(window.len(), 4);
        assert_eq!(window.last().unwrap().id, items.last().unwrap().id);
    }

    #[test]
    fn always_keeps_the_session_system() {
        let mut items = vec![system("会话头")];
        items.extend((0..10).map(|i| user(&i.to_string())));
        let window = tail_window(&items, 3);
        // 1 条 system + 3 条尾部
        assert_eq!(window.len(), 4);
        assert!(matches!(&window[0].kind, ItemKind::SystemMessage { text } if text == "会话头"));
        assert_eq!(window.last().unwrap().id, items.last().unwrap().id);
    }

    #[test]
    fn system_inside_the_window_is_not_duplicated() {
        let items = vec![user("旧"), system("头"), user("a"), user("b")];
        let window = tail_window(&items, 3);
        assert_eq!(window.len(), 3);
        assert!(matches!(&window[0].kind, ItemKind::SystemMessage { .. }));
    }

    #[test]
    fn no_system_means_plain_tail() {
        let items: Vec<Item> = (0..5).map(|i| user(&i.to_string())).collect();
        assert_eq!(tail_window(&items, 2).len(), 2);
        assert_eq!(tail_window(&[], 2).len(), 0);
    }
}

/// 崩溃恢复（issue #55）的**存储契约**：内存与 PG 跑同一组断言。
///
/// 断言的是行为而不是 SQL：
/// - 未过租约 → 不能被清扫，线程仍 409（`begin_run` 的 `Conflict`）；
/// - 过租约 → 收口一次，`runs` 失败、历史里多一条 `error` item、线程可以再起回合；
/// - 心跳把租约续上；清扫之后再心跳拿不到租约（fencing）。
///
/// PG 路径没有 `DATABASE_URL` 时**跳过而不是假过**；CI 的真库路径由
/// `scripts/pg-smoke.sh` 覆盖同一组语义。手工跑请用独立空库 +
/// `--test-threads=1`（清扫是全局 SQL，并行测试会互相扫到对方留下的行）。
#[cfg(test)]
mod recovery_tests {
    use super::*;
    use chrono::{TimeDelta, Utc};
    use roostbot_core::{TurnId, WorkspaceId};
    use roostbot_protocol::TurnStatus;
    use roostbot_protocol::item::ThreadSettings;

    fn thread(id: ThreadId) -> Thread {
        Thread {
            id,
            // nil = 不指定工作区（PG 落 NULL）：契约测试不依赖 workspaces 表。
            workspace_id: WorkspaceId::default(),
            title: Some("崩溃恢复".to_owned()),
            parent_thread_id: None,
            bot_id: None,
            settings: ThreadSettings::default(),
            updated_at: String::new(),
        }
    }

    async fn seed(store: &dyn ThreadStore, thread_id: ThreadId) {
        store
            .create(thread(thread_id), "user-recovery")
            .await
            .expect("建线程");
    }

    async fn start_turn(store: &dyn ThreadStore, thread_id: ThreadId, run_id: RunId) -> TurnId {
        let turn_id = TurnId::now();
        store
            .append(
                thread_id,
                ThreadEvent::TurnStarted(Turn {
                    id: turn_id,
                    thread_id,
                    run_id,
                    index: 1,
                    status: TurnStatus::Running,
                }),
            )
            .await
            .expect("写 turn");
        turn_id
    }

    async fn assert_recovery_contract(store: &dyn ThreadStore) {
        let lease = TimeDelta::minutes(15);
        let thread_id = ThreadId::now();
        seed(store, thread_id).await;

        // 1. 准入 + 心跳：running 的 run 能续租。
        let run_id = RunId::now();
        store.begin_run(thread_id, run_id).await.expect("占住线程");
        let turn_id = start_turn(store, thread_id, run_id).await;
        assert!(
            store.heartbeat_run(run_id).await.expect("心跳"),
            "running 的 run 必须能续租"
        );

        // 2. 租约未过期：清扫不动它，线程仍然"忙"（HTTP 层的 409 来源）。
        //    清扫是全局的：断言只看**这条线程**，同一张库里可能有别的行。
        let reaped = store
            .reap_stale_runs(Utc::now() + TimeDelta::minutes(14), lease)
            .await
            .expect("清扫");
        assert!(
            !reaped.iter().any(|run| run.thread_id == thread_id),
            "未过租约的 run 不能被误杀"
        );
        assert_eq!(
            store.running_run(thread_id).await.expect("读 running"),
            Some(run_id)
        );
        assert!(
            matches!(
                store.begin_run(thread_id, RunId::now()).await,
                Err(StoreError::Conflict(_))
            ),
            "线程仍忙时第二个回合必须是 Conflict（409 turn_in_progress）"
        );

        // 3. 租约过期：收口一次，写一条解释用的 error item。
        let reaped = store
            .reap_stale_runs(Utc::now() + TimeDelta::minutes(16), lease)
            .await
            .expect("清扫");
        let mine = reaped
            .iter()
            .find(|run| run.run_id == run_id)
            .expect("过期的那一条必须被收口");
        assert_eq!(mine.thread_id, thread_id);
        assert_eq!(mine.turn_id, Some(turn_id));
        assert_eq!(
            store.running_run(thread_id).await.expect("读 running"),
            None
        );
        let stored = store.load(thread_id).await.expect("读历史");
        assert!(
            stored
                .items
                .iter()
                .any(|item| matches!(item.kind, ItemKind::Error { .. }) && item.turn_id == turn_id),
            "清扫必须在历史里补一条 error item 解释为什么断了：{:?}",
            stored.items.len()
        );

        // 4. 幂等：同一行只能被收口一次（多进程同时扫也只有一个赢家）。
        let again = store
            .reap_stale_runs(Utc::now() + TimeDelta::minutes(16), lease)
            .await
            .expect("再扫");
        assert!(
            !again.iter().any(|run| run.run_id == run_id),
            "重复清扫不能再收口同一行"
        );

        // 5. fencing：已经被收口的 run 拿不到租约。
        assert!(
            !store.heartbeat_run(run_id).await.expect("心跳"),
            "收口之后的 run 不能再续租（否则两个写手）"
        );

        // 6. 过期之后线程能再起回合（新回合成功）。
        let next = RunId::now();
        store
            .begin_run(thread_id, next)
            .await
            .expect("收口后必须能再起回合");

        // 7. 死在 `TurnStarted` 之前的 run：只收口账本，没有历史可补。
        let orphan_thread = ThreadId::now();
        seed(store, orphan_thread).await;
        let orphan_run = RunId::now();
        store
            .begin_run(orphan_thread, orphan_run)
            .await
            .expect("占住线程");
        let reaped = store
            .reap_stale_runs(Utc::now() + TimeDelta::minutes(16), lease)
            .await
            .expect("清扫");
        let orphan = reaped
            .iter()
            .find(|run| run.run_id == orphan_run)
            .expect("孤儿 run 也要被收口");
        assert!(orphan.turn_id.is_none(), "没有 turn 时没有挂 item 的位置");
        assert_eq!(
            store.running_run(orphan_thread).await.expect("读 running"),
            None
        );
        assert!(
            store
                .load(orphan_thread)
                .await
                .expect("读历史")
                .items
                .is_empty(),
            "没有 turn 的 run 不写历史"
        );
    }

    /// `last_system_message(skip_prefix)`：兜底比较要跳过每回合的时间戳（issue #188）。
    ///
    /// 场景：稳定段写入成功、`skills_hash` 写失败、时间戳随后写入 —— 最新一条
    /// system 是时间戳。下一回合若拿它当"上一份注入正文"，就会把整条稳定段
    /// 重复追加一次。
    #[tokio::test]
    async fn last_system_message_skips_the_turn_stamp() {
        use roostbot_core::ItemId;

        let store = MemoryThreadStore::new();
        let thread_id = ThreadId::now();
        store
            .create(thread(thread_id), "user-a")
            .await
            .expect("建线程");
        let turn_id = TurnId::now();
        let run_id = RunId::now();
        for text in [
            "会话级头部",
            "[System context update]\n当前时间：2026-11-29 22:18（周日）UTC（UTC+00:00）",
            "会话级头部（追加）",
            "[System context update]\n当前时间：2026-11-29 22:19（周日）UTC（UTC+00:00）",
        ] {
            store
                .append(
                    thread_id,
                    ThreadEvent::ItemUpserted {
                        run_id,
                        item: Item {
                            seq: None,
                            id: ItemId::now(),
                            turn_id,
                            status: ItemStatus::Completed,
                            kind: ItemKind::SystemMessage {
                                text: text.to_owned(),
                            },
                        },
                    },
                )
                .await
                .expect("写 system");
        }

        // 不跳过：最后一条是时间戳。
        let last_any = store
            .last_system_message(thread_id, None)
            .await
            .expect("读最后一条");
        assert!(
            last_any
                .as_deref()
                .is_some_and(|text| text.starts_with("[System context update]")),
            "不跳过时取到的是时间戳: {last_any:?}"
        );
        // 跳过时间戳：取到的是真正的会话级正文。
        assert_eq!(
            store
                .last_system_message(thread_id, Some("[System context update]"))
                .await
                .expect("读最后一条会话级 system")
                .as_deref(),
            Some("会话级头部（追加）")
        );
    }

    #[tokio::test]
    async fn recovery_contract_memory() {
        let store = MemoryThreadStore::new();
        assert_recovery_contract(&store).await;
    }

    #[tokio::test]
    async fn recovery_contract_postgres() {
        let url = std::env::var("DATABASE_URL").unwrap_or_default();
        if url.trim().is_empty() {
            eprintln!(
                "skip recovery_contract_postgres: DATABASE_URL 未设置（真库语义由 pg-smoke 覆盖）"
            );
            return;
        }
        let pool = sqlx::PgPool::connect(&url).await.expect("连接数据库失败");
        roostbot_db::migrate(&pool).await.expect("迁移失败");
        let store = PgThreadStore::new(pool);
        assert_recovery_contract(&store).await;
    }
}

/// `run_waits`（issue #81）的**存储契约**：内存与 PG 跑同一组断言。
///
/// 断言的是行为而不是 SQL：
/// - park 落行幂等；未 ready / 未到 deadline 不能被认领；
/// - 子 run 收口置 ready 一次；认领是 CAS（第二次拿不到）；
/// - release 带退避，结果不丢；finish 后不再被认领；
/// - deadline 到期与认领租约过期都能重新认领；
/// - 清扫收口子 run 时，等待行在同一操作里变成 `ready/interrupted`。
///
/// PG 路径没有 `DATABASE_URL` 时跳过（与 `recovery_tests` 同一约定）；手工跑请用
/// 独立空库 + `--test-threads=1`（清扫是全局 SQL）。
#[cfg(test)]
mod run_wait_tests {
    use super::*;
    use chrono::{TimeDelta, Utc};
    use roostbot_core::{TurnId, WorkspaceId};
    use roostbot_protocol::TurnStatus;
    use roostbot_protocol::item::ThreadSettings;

    fn thread(id: ThreadId) -> Thread {
        Thread {
            id,
            workspace_id: WorkspaceId::default(),
            title: Some("park".to_owned()),
            parent_thread_id: None,
            bot_id: None,
            settings: ThreadSettings::default(),
            updated_at: String::new(),
        }
    }

    /// 建线程 + 占住 run + 写 turn（`runs` 行先于 `run_waits` 的外键存在）。
    async fn seed_run(store: &dyn ThreadStore, owner: &str) -> (ThreadId, RunId, TurnId) {
        let thread_id = ThreadId::now();
        store
            .create(thread(thread_id), owner)
            .await
            .expect("建线程");
        let run_id = RunId::now();
        store.begin_run(thread_id, run_id).await.expect("占住线程");
        let turn_id = TurnId::now();
        store
            .append(
                thread_id,
                ThreadEvent::TurnStarted(Turn {
                    id: turn_id,
                    thread_id,
                    run_id,
                    index: 1,
                    status: TurnStatus::Running,
                }),
            )
            .await
            .expect("写 turn");
        (thread_id, run_id, turn_id)
    }

    fn new_wait(
        parent: (ThreadId, RunId, TurnId),
        child: (ThreadId, RunId, TurnId),
        deadline_at: chrono::DateTime<chrono::Utc>,
    ) -> NewRunWait {
        NewRunWait {
            parent_run_id: parent.1,
            parent_thread_id: parent.0,
            parent_turn_id: parent.2,
            child_run_id: child.1,
            child_thread_id: child.0,
            agent_name: "sa-00000001".to_owned(),
            tool_call_id: "call-1".to_owned(),
            tool_name: "wait_agent".to_owned(),
            tool_args: serde_json::json!({"target": "sa-00000001"}),
            deadline_at,
        }
    }

    async fn assert_run_wait_contract(store: &dyn ThreadStore) {
        let now = Utc::now();
        let parent = seed_run(store, "user-park").await;
        let child = seed_run(store, "user-park").await;

        let wait = store
            .record_run_wait(new_wait(parent, child, now + TimeDelta::minutes(2)))
            .await
            .expect("记录等待");
        assert_eq!(wait.status, RunWaitStatus::Waiting);
        assert_eq!(wait.tool_call_id, "call-1");
        // park 幂等：同一个父 run 重复记录返回同一行。
        let again = store
            .record_run_wait(new_wait(parent, child, now + TimeDelta::minutes(2)))
            .await
            .expect("重复记录");
        assert_eq!(again.id, wait.id);
        assert_eq!(
            store
                .run_wait_for_parent_run(parent.1)
                .await
                .expect("读等待")
                .expect("等待行存在")
                .id,
            wait.id
        );

        // 子 run 还在跑、deadline 未到：不能被认领。
        assert!(
            store
                .claim_run_wait(now, now - TimeDelta::minutes(1), "w1")
                .await
                .expect("认领")
                .is_none(),
            "未 ready / 未到期不能认领"
        );

        // 子 run 收口：ready 一次；重复 ready 幂等。
        assert_eq!(
            store
                .ready_run_wait(child.1, "completed", Some("结论"), now)
                .await
                .expect("置 ready"),
            1
        );
        assert_eq!(
            store
                .ready_run_wait(child.1, "completed", Some("结论"), now)
                .await
                .expect("重复置 ready"),
            0
        );

        // 认领是 CAS：同一时刻只有一个 waker 拿到。
        let claimed = store
            .claim_run_wait(now, now - TimeDelta::minutes(1), "w1")
            .await
            .expect("认领")
            .expect("ready 行应可认领");
        assert_eq!(claimed.id, wait.id);
        assert_eq!(claimed.status, RunWaitStatus::Claimed);
        assert_eq!(claimed.outcome.as_deref(), Some("completed"));
        assert_eq!(claimed.summary.as_deref(), Some("结论"));
        assert!(
            store
                .claim_run_wait(now, now - TimeDelta::minutes(1), "w2")
                .await
                .expect("二次认领")
                .is_none(),
            "认领中的行不能被第二个 waker 拿走"
        );

        // 起跑失败 → release 带退避；结果不丢。
        assert!(
            store
                .release_run_wait(claimed.id, now + TimeDelta::seconds(30), now)
                .await
                .expect("释放")
        );
        assert!(
            store
                .claim_run_wait(now, now - TimeDelta::minutes(1), "w1")
                .await
                .expect("退避内认领")
                .is_none(),
            "available_at 之前不能认领"
        );
        let claimed = store
            .claim_run_wait(now + TimeDelta::seconds(31), now, "w1")
            .await
            .expect("退避后认领")
            .expect("退避到了应可认领");
        assert_eq!(claimed.id, wait.id);
        assert_eq!(claimed.outcome.as_deref(), Some("completed"), "结果不能丢");

        // 续跑成功：done + resumed_run_id；done 不会再被认领。
        let resumed = RunId::now();
        assert!(
            store
                .finish_run_wait(claimed.id, Some(resumed), now)
                .await
                .expect("收口")
        );
        let row = store
            .run_wait_for_parent_run(parent.1)
            .await
            .expect("读等待")
            .expect("等待行存在");
        assert_eq!(row.status, RunWaitStatus::Done);
        assert_eq!(row.resumed_run_id, Some(resumed));
        assert!(
            store
                .claim_run_wait(now + TimeDelta::hours(1), now, "w1")
                .await
                .expect("done 后认领")
                .is_none()
        );

        // 子 run 终态可按 run_id 读到（waker 解析结果用）。
        assert_eq!(
            store.run_status(child.1).await.expect("读 run 状态"),
            Some(TurnStatus::Running),
            "还没写 TurnFinished 时仍是 running"
        );
        store
            .append(
                child.0,
                ThreadEvent::TurnFinished {
                    run_id: child.1,
                    turn_id: child.2,
                    status: TurnStatus::Completed,
                    usage: None,
                },
            )
            .await
            .expect("子 run 收口");
        assert_eq!(
            store.run_status(child.1).await.expect("读 run 状态"),
            Some(TurnStatus::Completed)
        );

        // deadline 到期：waiting 行可被认领（outcome 为空 → waker 按 timed_out）。
        let parent2 = seed_run(store, "user-park").await;
        let child2 = seed_run(store, "user-park").await;
        let wait2 = store
            .record_run_wait(new_wait(parent2, child2, now - TimeDelta::seconds(1)))
            .await
            .expect("记录等待");
        let claimed2 = store
            .claim_run_wait(now + TimeDelta::minutes(1), now, "w1")
            .await
            .expect("认领超时行")
            .expect("deadline 到期应可认领");
        assert_eq!(claimed2.id, wait2.id);
        assert_eq!(claimed2.outcome, None);

        // 认领租约过期（认领进程死了）：别的 waker 可以重新认领。
        let reclaimed = store
            .claim_run_wait(
                now + TimeDelta::minutes(3),
                now + TimeDelta::minutes(2),
                "w2",
            )
            .await
            .expect("重新认领")
            .expect("租约过期的 claimed 行应可重新认领");
        assert_eq!(reclaimed.id, wait2.id);
        assert_eq!(reclaimed.claimed_by.as_deref(), Some("w2"));

        // 清扫收口子 run：等待行在同一操作里变成 ready/interrupted。
        let parent3 = seed_run(store, "user-park").await;
        let child3 = seed_run(store, "user-park").await;
        let wait3 = store
            .record_run_wait(new_wait(parent3, child3, now + TimeDelta::minutes(30)))
            .await
            .expect("记录等待");
        let reaped = store
            .reap_stale_runs(now + TimeDelta::minutes(16), TimeDelta::minutes(15))
            .await
            .expect("清扫");
        assert!(
            reaped.iter().any(|run| run.run_id == child3.1),
            "子 run 应被清扫收口"
        );
        let row = store
            .run_wait_for_parent_run(parent3.1)
            .await
            .expect("读等待")
            .expect("等待行存在");
        assert_eq!(row.id, wait3.id);
        assert_eq!(row.status, RunWaitStatus::Ready);
        assert_eq!(row.outcome.as_deref(), Some("interrupted"));
        assert!(
            row.summary
                .as_deref()
                .is_some_and(|summary| !summary.is_empty()),
            "清扫收口也要给出可读摘要"
        );
    }

    #[tokio::test]
    async fn run_wait_contract_memory() {
        let store = MemoryThreadStore::new();
        assert_run_wait_contract(&store).await;
    }

    #[tokio::test]
    async fn run_wait_contract_postgres() {
        let url = std::env::var("DATABASE_URL").unwrap_or_default();
        if url.trim().is_empty() {
            eprintln!(
                "skip run_wait_contract_postgres: DATABASE_URL 未设置（真库语义由 pg-smoke 覆盖）"
            );
            return;
        }
        let pool = sqlx::PgPool::connect(&url).await.expect("连接数据库失败");
        roostbot_db::migrate(&pool).await.expect("迁移失败");
        let store = PgThreadStore::new(pool);
        assert_run_wait_contract(&store).await;
    }
}

/// retry 账本（issue #122）的**存储契约**：内存与 PG 跑同一组断言。
///
/// 断言的是行为而不是 SQL：
/// - `begin_retry_run` 记下 `retry_of_turn_id`，`latest_run` 能读出；
/// - 同一个失败 turn 最多一次 retry（部分唯一索引 / 内存同义检查）；
/// - retry 自己的 turn（没有 user item）可以继续被 retry；
/// - `turn_prompt` 只返回该 turn 的第一条 user item。
///
/// PG 路径没有 `DATABASE_URL` 时跳过（与 `recovery_tests` 同一约定）。
#[cfg(test)]
mod retry_tests {
    use super::*;
    use chrono::{TimeDelta, Utc};
    use roostbot_core::{ItemId, TurnId, WorkspaceId};
    use roostbot_protocol::TurnStatus;
    use roostbot_protocol::item::{ItemKind, ItemStatus, ThreadSettings};

    fn thread(id: ThreadId) -> Thread {
        Thread {
            id,
            workspace_id: WorkspaceId::default(),
            title: Some("retry".to_owned()),
            parent_thread_id: None,
            bot_id: None,
            settings: ThreadSettings::default(),
            updated_at: String::new(),
        }
    }

    async fn seed_run(
        store: &dyn ThreadStore,
        thread_id: ThreadId,
        run_id: RunId,
        turn_id: TurnId,
        status: TurnStatus,
    ) {
        store.begin_run(thread_id, run_id).await.expect("占住线程");
        store
            .append(
                thread_id,
                ThreadEvent::TurnStarted(Turn {
                    id: turn_id,
                    thread_id,
                    run_id,
                    index: 1,
                    status: TurnStatus::Running,
                }),
            )
            .await
            .expect("写 turn");
        store
            .append(
                thread_id,
                ThreadEvent::TurnFinished {
                    run_id,
                    turn_id,
                    status,
                    usage: None,
                },
            )
            .await
            .expect("收口 run");
    }

    async fn assert_retry_contract(store: &dyn ThreadStore) {
        let thread_id = ThreadId::now();
        store
            .create(thread(thread_id), "user-retry")
            .await
            .expect("建线程");

        // 1. 一个失败的普通 turn：latest_run 指向它，且不是 retry。
        let run1 = RunId::now();
        let turn1 = TurnId::now();
        seed_run(store, thread_id, run1, turn1, TurnStatus::Failed).await;
        let latest = store
            .latest_run(thread_id)
            .await
            .expect("读最新 run")
            .expect("有 run");
        assert_eq!(latest.run_id, run1);
        assert_eq!(latest.turn_id, Some(turn1));
        assert_eq!(latest.status, TurnStatus::Failed);
        assert_eq!(latest.retry_of_turn_id, None);

        // 2. 失败 turn 的用户输入：retry 用它确认「有历史可回放」。
        assert_eq!(
            store
                .turn_prompt(thread_id, turn1)
                .await
                .expect("读 prompt"),
            None,
            "还没写 user item"
        );
        store
            .append(
                thread_id,
                ThreadEvent::ItemUpserted {
                    run_id: run1,
                    item: roostbot_protocol::Item {
                        seq: None,
                        id: ItemId::now(),
                        turn_id: turn1,
                        status: ItemStatus::Completed,
                        kind: ItemKind::UserMessage {
                            text: "写个报告".to_owned(),
                            images: Vec::new(),
                        },
                    },
                },
            )
            .await
            .expect("写 user item");
        assert_eq!(
            store
                .turn_prompt(thread_id, turn1)
                .await
                .expect("读 prompt"),
            Some("写个报告".to_owned())
        );

        // 3. 第一次 retry：run 账本记下 retry_of；线程被占住。
        let run2 = RunId::now();
        let turn2 = TurnId::now();
        store
            .begin_retry_run(thread_id, run2, turn1)
            .await
            .expect("第一次 retry");
        let latest = store
            .latest_run(thread_id)
            .await
            .expect("读最新 run")
            .expect("有 run");
        assert_eq!(latest.run_id, run2);
        assert_eq!(latest.status, TurnStatus::Running);
        assert_eq!(latest.retry_of_turn_id, Some(turn1));
        assert_eq!(
            store
                .retry_run_for_turn(thread_id, turn1)
                .await
                .expect("读 retry"),
            Some(run2)
        );

        // 4. 同一个失败 turn 不能重试两次：线程还忙时也报 Conflict，
        //    收口之后仍然 Conflict（唯一索引，不是只靠 running 挡）。
        assert!(matches!(
            store.begin_retry_run(thread_id, RunId::now(), turn1).await,
            Err(StoreError::Conflict(_))
        ));
        store
            .append(
                thread_id,
                ThreadEvent::TurnStarted(Turn {
                    id: turn2,
                    thread_id,
                    run_id: run2,
                    index: 2,
                    status: TurnStatus::Running,
                }),
            )
            .await
            .expect("写 retry turn");
        store
            .append(
                thread_id,
                ThreadEvent::TurnFinished {
                    run_id: run2,
                    turn_id: turn2,
                    status: TurnStatus::Failed,
                    usage: None,
                },
            )
            .await
            .expect("收口 retry run");
        assert!(matches!(
            store.begin_retry_run(thread_id, RunId::now(), turn1).await,
            Err(StoreError::Conflict(_))
        ));

        // 5. retry 自己的 turn 没有 user item，但可以继续被 retry（链）。
        let run3 = RunId::now();
        store
            .begin_retry_run(thread_id, run3, turn2)
            .await
            .expect("重试一次 retry turn");
        assert_eq!(
            store
                .turn_prompt(thread_id, turn2)
                .await
                .expect("读 prompt"),
            None,
            "retry turn 不写 user item"
        );
        let latest = store
            .latest_run(thread_id)
            .await
            .expect("读最新 run")
            .expect("有 run");
        assert_eq!(latest.run_id, run3);
        assert_eq!(latest.retry_of_turn_id, Some(turn2));

        // 6. 没有 run 的线程：latest_run 为 None。
        let empty = ThreadId::now();
        store
            .create(thread(empty), "user-retry")
            .await
            .expect("建线程");
        assert!(store.latest_run(empty).await.expect("读最新 run").is_none());

        // 7. 清扫把 running 的 retry run 收口后，latest_run 反映 failed。
        store
            .reap_stale_runs(Utc::now() + TimeDelta::minutes(16), TimeDelta::minutes(15))
            .await
            .expect("清扫");
        let latest = store
            .latest_run(thread_id)
            .await
            .expect("读最新 run")
            .expect("有 run");
        assert_eq!(latest.run_id, run3);
        assert_eq!(latest.status, TurnStatus::Failed);
    }

    #[tokio::test]
    async fn retry_contract_memory() {
        let store = MemoryThreadStore::new();
        assert_retry_contract(&store).await;
    }

    #[tokio::test]
    async fn retry_contract_postgres() {
        let url = std::env::var("DATABASE_URL").unwrap_or_default();
        if url.trim().is_empty() {
            eprintln!(
                "skip retry_contract_postgres: DATABASE_URL 未设置（真库语义由 pg-smoke 覆盖）"
            );
            return;
        }
        let pool = sqlx::PgPool::connect(&url).await.expect("连接数据库失败");
        roostbot_db::migrate(&pool).await.expect("迁移失败");
        let store = PgThreadStore::new(pool);
        assert_retry_contract(&store).await;
    }
}

/// 压缩写入（`ThreadStore::append_compaction`）的**存储契约**：内存与 PG 跑同一组断言。
///
/// 断言的是行为而不是 SQL：
/// - 线程有 running run → `Conflict`（不写任何 item）；
/// - 最新 run 变了 / 历史尾部变了 → `Conflict`；
/// - 快照仍然有效 → 一次批量追加，`seq` 连续、尾部更新；
/// - 同一个旧快照再写一次 → `Conflict`（幂等由路由层回读处理）。
///
/// PG 路径没有 `DATABASE_URL` 时跳过（与 `recovery_tests` 同一约定）。
#[cfg(test)]
mod compaction_write_tests {
    use super::*;
    use roostbot_core::{ItemId, TurnId, WorkspaceId};
    use roostbot_protocol::TurnStatus;
    use roostbot_protocol::item::ThreadSettings;

    fn thread(id: ThreadId) -> Thread {
        Thread {
            id,
            workspace_id: WorkspaceId::default(),
            title: Some("压缩写入".to_owned()),
            parent_thread_id: None,
            bot_id: None,
            settings: ThreadSettings::default(),
            updated_at: String::new(),
        }
    }

    fn user(turn_id: TurnId, text: &str) -> Item {
        Item {
            id: ItemId::now(),
            turn_id,
            status: ItemStatus::Completed,
            seq: None,
            kind: ItemKind::UserMessage {
                text: text.to_owned(),
                images: Vec::new(),
            },
        }
    }

    fn summary(turn_id: TurnId, text: &str) -> Item {
        Item {
            id: ItemId::now(),
            turn_id,
            status: ItemStatus::Completed,
            seq: None,
            kind: ItemKind::Summary {
                text: text.to_owned(),
            },
        }
    }

    async fn write_turn(
        store: &dyn ThreadStore,
        thread_id: ThreadId,
        run_id: RunId,
        text: &str,
    ) -> TurnId {
        let turn_id = TurnId::now();
        store
            .append(
                thread_id,
                ThreadEvent::TurnStarted(Turn {
                    id: turn_id,
                    thread_id,
                    run_id,
                    index: 1,
                    status: TurnStatus::Running,
                }),
            )
            .await
            .expect("写 turn");
        store
            .append(
                thread_id,
                ThreadEvent::ItemsUpserted {
                    run_id,
                    items: vec![user(turn_id, text)],
                },
            )
            .await
            .expect("写历史");
        store
            .append(
                thread_id,
                ThreadEvent::TurnFinished {
                    run_id,
                    turn_id,
                    status: TurnStatus::Completed,
                    usage: None,
                },
            )
            .await
            .expect("收口");
        turn_id
    }

    async fn last_item(store: &dyn ThreadStore, thread_id: ThreadId) -> Option<ItemId> {
        store
            .load(thread_id)
            .await
            .expect("读历史")
            .items
            .last()
            .map(|item| item.id)
    }

    /// 当前快照令牌：`(历史尾部 id, 历史内容指纹)`。
    async fn history_token(store: &dyn ThreadStore, thread_id: ThreadId) -> (Option<ItemId>, u64) {
        let items = store.load(thread_id).await.expect("读历史").items;
        let fingerprint = history_fingerprint(&items);
        (items.last().map(|item| item.id), fingerprint)
    }

    async fn assert_append_compaction_contract(store: &dyn ThreadStore) {
        let thread_id = ThreadId::now();
        store
            .create(thread(thread_id), "user-compaction")
            .await
            .expect("建线程");

        // 1. 先写一个完整回合，拿到快照（最新 run + 历史尾部 + 内容指纹）。
        //    压缩写入本身不产生历史，这里用普通的 `append` 造历史。
        let run1 = RunId::now();
        store.begin_run(thread_id, run1).await.expect("占住线程");
        let turn1 = write_turn(store, thread_id, run1, "第一轮").await;
        let (tail1, fp1) = history_token(store, thread_id).await;
        assert!(tail1.is_some(), "写完回合必须有历史尾部");

        // 2. 线程又在跑（快照之后起了新 run 且还没结束）→ Conflict，不写历史。
        let run2 = RunId::now();
        store
            .begin_run(thread_id, run2)
            .await
            .expect("起第二个 run");
        let before = store.load(thread_id).await.expect("读历史").items.len();
        assert!(
            matches!(
                store
                    .append_compaction(thread_id, run2, tail1, fp1, vec![summary(turn1, "摘要")])
                    .await,
                Err(StoreError::Conflict(_))
            ),
            "running 时压缩写入必须 Conflict"
        );
        assert_eq!(
            store.load(thread_id).await.expect("读历史").items.len(),
            before,
            "Conflict 不能留下任何写入"
        );
        store
            .append(
                thread_id,
                ThreadEvent::TurnFinished {
                    run_id: run2,
                    turn_id: turn1,
                    status: TurnStatus::Completed,
                    usage: None,
                },
            )
            .await
            .expect("收口第二个 run");

        // 3. 最新 run 已经变了（不是快照里的 run1）→ Conflict。
        assert!(
            matches!(
                store
                    .append_compaction(thread_id, run1, tail1, fp1, vec![summary(turn1, "摘要")])
                    .await,
                Err(StoreError::Conflict(_))
            ),
            "最新 run 变化后压缩写入必须 Conflict"
        );

        // 4. 历史尾部变了 → Conflict。
        store
            .append(
                thread_id,
                ThreadEvent::ItemsUpserted {
                    run_id: run2,
                    items: vec![user(turn1, "第二轮")],
                },
            )
            .await
            .expect("追加历史");
        assert!(
            matches!(
                store
                    .append_compaction(thread_id, run2, tail1, fp1, vec![summary(turn1, "摘要")])
                    .await,
                Err(StoreError::Conflict(_))
            ),
            "历史尾部变化后压缩写入必须 Conflict"
        );

        // 5. 尾部与最新 run 都不变、但某个 item 被**原地更新**（流的 started →
        //    completed、CommandOutput 刷新）→ 内容指纹变化，必须 Conflict。
        let (tail2, fp2) = history_token(store, thread_id).await;
        let existing = store
            .load(thread_id)
            .await
            .expect("读历史")
            .items
            .first()
            .cloned()
            .expect("有历史");
        store
            .append(
                thread_id,
                ThreadEvent::ItemsUpserted {
                    run_id: run2,
                    items: vec![Item {
                        id: existing.id,
                        turn_id: existing.turn_id,
                        status: existing.status,
                        seq: None,
                        kind: ItemKind::UserMessage {
                            text: "原地改过".to_owned(),
                            images: Vec::new(),
                        },
                    }],
                },
            )
            .await
            .expect("原地更新历史");
        assert_eq!(
            history_token(store, thread_id).await.0,
            tail2,
            "原地更新不能改变历史尾部"
        );
        assert!(
            matches!(
                store
                    .append_compaction(thread_id, run2, tail2, fp2, vec![summary(turn1, "摘要")])
                    .await,
                Err(StoreError::Conflict(_))
            ),
            "历史内容变化后压缩写入必须 Conflict"
        );

        // 6. 快照仍然有效 → 一次批量追加，返回后尾部就是新写的摘要。
        let (tail3, fp3) = history_token(store, thread_id).await;
        let fresh = summary(turn1, "摘要");
        let fresh_id = fresh.id;
        store
            .append_compaction(thread_id, run2, tail3, fp3, vec![fresh])
            .await
            .expect("快照有效时压缩写入成功");
        assert_eq!(last_item(store, thread_id).await, Some(fresh_id));

        // 7. 同一个旧快照再写一次（并发重复请求的后到者）→ Conflict；
        //    路由层据此回读幂等结果，而不是把旧摘要排到新内容后面。
        assert!(
            matches!(
                store
                    .append_compaction(thread_id, run2, tail3, fp3, vec![summary(turn1, "重复")])
                    .await,
                Err(StoreError::Conflict(_))
            ),
            "旧快照重复写入必须 Conflict"
        );

        // 8. run → thread 归属（流 / 帧的 IDOR 校验用）。
        assert_eq!(
            store.run_thread(run2).await.expect("反查 run 归属"),
            Some(thread_id)
        );
        assert_eq!(
            store.run_thread(RunId::now()).await.expect("未知 run"),
            None
        );

        // 9. 不存在的线程 → NotFound（不是静默写入）。
        assert!(matches!(
            store
                .append_compaction(ThreadId::now(), run2, None, 0, vec![])
                .await,
            Err(StoreError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn append_compaction_contract_memory() {
        let store = MemoryThreadStore::new();
        assert_append_compaction_contract(&store).await;
    }

    #[tokio::test]
    async fn append_compaction_contract_postgres() {
        let url = std::env::var("DATABASE_URL").unwrap_or_default();
        if url.trim().is_empty() {
            eprintln!(
                "skip append_compaction_contract_postgres: DATABASE_URL 未设置（真库语义由 pg-smoke 覆盖）"
            );
            return;
        }
        let pool = sqlx::PgPool::connect(&url).await.expect("连接数据库失败");
        roostbot_db::migrate(&pool).await.expect("迁移失败");
        let store = PgThreadStore::new(pool);
        assert_append_compaction_contract(&store).await;
    }
}

#[cfg(test)]
mod fork_rewind_tests {
    use super::*;
    use roostbot_core::{TurnId, WorkspaceId};
    use roostbot_protocol::TurnStatus;
    use roostbot_protocol::item::ThreadSettings;

    fn thread(id: ThreadId) -> Thread {
        Thread {
            id,
            workspace_id: WorkspaceId::default(),
            title: Some("fork".to_owned()),
            parent_thread_id: None,
            bot_id: None,
            settings: ThreadSettings::default(),
            updated_at: String::new(),
        }
    }

    fn message(turn_id: TurnId, text: &str) -> Item {
        Item {
            id: ItemId::now(),
            turn_id,
            status: ItemStatus::Completed,
            seq: None,
            kind: ItemKind::UserMessage {
                text: text.to_owned(),
                images: Vec::new(),
            },
        }
    }

    async fn append_turn(
        store: &dyn ThreadStore,
        thread_id: ThreadId,
        items: Vec<Item>,
        status: TurnStatus,
    ) -> TurnId {
        let run_id = RunId::now();
        let turn_id = items.first().map_or_else(TurnId::now, |item| item.turn_id);
        store.begin_run(thread_id, run_id).await.expect("占住线程");
        store
            .append(
                thread_id,
                ThreadEvent::TurnStarted(Turn {
                    id: turn_id,
                    thread_id,
                    run_id,
                    index: 1,
                    status: TurnStatus::Running,
                }),
            )
            .await
            .expect("写 turn");
        store
            .append(thread_id, ThreadEvent::ItemsUpserted { run_id, items })
            .await
            .expect("写 items");
        store
            .append(
                thread_id,
                ThreadEvent::TurnFinished {
                    run_id,
                    turn_id,
                    status,
                    usage: None,
                },
            )
            .await
            .expect("收口 run");
        turn_id
    }

    async fn assert_fork_rewind_contract(store: &dyn ThreadStore) {
        // --- fork：复制到 from_item（含），源线程不变 -------------------------
        let source = ThreadId::now();
        store
            .create(thread(source), "user-fork")
            .await
            .expect("建线程");
        let turn1 = TurnId::now();
        let first = message(turn1, "一");
        let second = message(turn1, "二");
        append_turn(
            store,
            source,
            vec![first.clone(), second.clone()],
            TurnStatus::Completed,
        )
        .await;
        let turn2 = TurnId::now();
        let third = message(turn2, "三");
        append_turn(store, source, vec![third.clone()], TurnStatus::Completed).await;

        let before = store.load(source).await.expect("源线程").items;
        assert_eq!(before.len(), 3);

        // fork / rewind 会复制或截断历史：设置里的 `skills_hash` 指向的会话
        // system 可能不在新历史里。旧 hash 会让下一回合的 `skills_append`
        // 误判「没变化」，所以两个操作都必须让它失效（其它设置保留）。
        store
            .set_settings(
                source,
                ThreadSettings {
                    model: Some("fork-model".to_owned()),
                    skills_hash: Some("sha256:stale".to_owned()),
                    ..ThreadSettings::default()
                },
            )
            .await
            .expect("写源线程设置");

        let forked_id = ThreadId::now();
        let outcome = store
            .fork_thread(source, second.id, forked_id)
            .await
            .expect("fork");
        let ForkOutcome::Forked {
            thread: forked_thread,
            from_seq,
            item_count,
        } = outcome
        else {
            panic!("没有 running run 时 fork 必须成功");
        };
        assert_eq!(forked_thread.id, forked_id);
        assert_eq!(forked_thread.title.as_deref(), Some("fork"));
        assert_eq!(
            forked_thread.settings.model.as_deref(),
            Some("fork-model"),
            "只清 skills_hash，其它设置保留"
        );
        assert!(
            forked_thread.settings.skills_hash.is_none(),
            "分叉后旧会话 system 的 hash 必须失效"
        );
        assert_eq!(from_seq, 2);
        assert_eq!(item_count, 2);
        let forked = store.load(forked_id).await.expect("新线程").items;
        assert_eq!(
            forked,
            before[..2].to_vec(),
            "新线程到 from_item 的历史必须逐条一致（含 seq）"
        );
        assert_eq!(
            store.load(source).await.expect("源线程").items,
            before,
            "fork 不改源线程"
        );

        // 新线程继续写：seq 接在复制段的末尾。
        let turn3 = TurnId::now();
        let continued = message(turn3, "继续");
        append_turn(
            store,
            forked_id,
            vec![continued.clone()],
            TurnStatus::Completed,
        )
        .await;
        let forked = store.load(forked_id).await.expect("新线程").items;
        assert_eq!(forked.len(), 3);
        assert_eq!(forked[2].seq, Some(3));
        assert_eq!(
            store.load(source).await.expect("源线程").items.len(),
            3,
            "新线程的写入不能回到源线程"
        );

        // --- fork 的拒绝路径 -------------------------------------------------
        let busy = ThreadId::now();
        store
            .create(thread(busy), "user-fork")
            .await
            .expect("建线程");
        let busy_turn = TurnId::now();
        let busy_item = message(busy_turn, "跑着");
        let busy_run = RunId::now();
        store.begin_run(busy, busy_run).await.expect("占住线程");
        store
            .append(
                busy,
                ThreadEvent::ItemUpserted {
                    run_id: busy_run,
                    item: busy_item.clone(),
                },
            )
            .await
            .expect("写 item");
        let target = ThreadId::now();
        assert!(matches!(
            store
                .fork_thread(busy, busy_item.id, target)
                .await
                .expect("fork"),
            ForkOutcome::Busy
        ));
        assert!(
            matches!(store.load(target).await, Err(StoreError::NotFound(_))),
            "被拒的 fork 不能留下新线程"
        );
        assert!(matches!(
            store
                .fork_thread(source, ItemId::now(), ThreadId::now())
                .await
                .expect("fork"),
            ForkOutcome::ItemNotFound
        ));
        assert!(matches!(
            store
                .fork_thread(ThreadId::now(), busy_item.id, ThreadId::now())
                .await,
            Err(StoreError::NotFound(_))
        ));

        // --- rewind：边界、审计副作用、不可 retry ---------------------------
        let rewind = ThreadId::now();
        store
            .create(thread(rewind), "user-rewind")
            .await
            .expect("建线程");
        let rturn1 = TurnId::now();
        let r1 = message(rturn1, "保留一");
        let r2 = message(rturn1, "保留二");
        append_turn(
            store,
            rewind,
            vec![r1.clone(), r2.clone()],
            TurnStatus::Completed,
        )
        .await;
        let rturn2 = TurnId::now();
        let r3 = message(rturn2, "截掉一");
        let r4 = message(rturn2, "截掉二");
        append_turn(
            store,
            rewind,
            vec![r3.clone(), r4.clone()],
            TurnStatus::Failed,
        )
        .await;

        let latest = store
            .latest_run(rewind)
            .await
            .expect("读 latest")
            .expect("有 run");
        assert_eq!(latest.turn_id, Some(rturn2));
        store
            .set_settings(
                rewind,
                ThreadSettings {
                    model: Some("rewind-model".to_owned()),
                    skills_hash: Some("sha256:stale".to_owned()),
                    ..ThreadSettings::default()
                },
            )
            .await
            .expect("写 rewind 线程设置");
        let rewind_before = store.load(rewind).await.expect("rewind 前").items;

        let outcome = store.rewind_thread(rewind, r2.id).await.expect("rewind");
        assert_eq!(
            outcome,
            RewindOutcome::Rewound {
                to_seq: 2,
                removed_items: 2
            }
        );
        let remaining = store.load(rewind).await.expect("rewind 后").items;
        assert_eq!(remaining, rewind_before[..2].to_vec());
        let rewound_thread = store
            .load(rewind)
            .await
            .expect("rewind 后线程")
            .thread
            .expect("线程还在");
        assert_eq!(
            rewound_thread.settings.model.as_deref(),
            Some("rewind-model"),
            "只清 skills_hash，其它设置保留"
        );
        assert!(
            rewound_thread.settings.skills_hash.is_none(),
            "回溯后旧会话 system 的 hash 必须失效"
        );
        // 被截掉的 turn 不再通过账本续跑：run 行还在，turn_id 已清空。
        let latest = store
            .latest_run(rewind)
            .await
            .expect("读 latest")
            .expect("run 账本保留");
        assert_eq!(latest.turn_id, None, "被截掉的 turn 不能指向 retry");
        assert_eq!(
            store.turn_prompt(rewind, rturn2).await.expect("读 prompt"),
            None
        );

        // 边界：再回退到同一条 = 删 0 条（200，不是错误）。
        assert_eq!(
            store.rewind_thread(rewind, r2.id).await.expect("再 rewind"),
            RewindOutcome::Rewound {
                to_seq: 2,
                removed_items: 0
            }
        );
        // 已删的 item / 别的线程的 item 不能当锚点。
        assert!(matches!(
            store.rewind_thread(rewind, r3.id).await.expect("rewind"),
            RewindOutcome::ItemNotFound
        ));
        assert!(matches!(
            store
                .rewind_thread(rewind, second.id)
                .await
                .expect("rewind"),
            RewindOutcome::ItemNotFound
        ));
        assert!(matches!(
            store.rewind_thread(ThreadId::now(), r2.id).await,
            Err(StoreError::NotFound(_))
        ));

        // 有 running run：rewind 拒绝，item 一条不动。
        let rbusy = ThreadId::now();
        store
            .create(thread(rbusy), "user-rewind")
            .await
            .expect("建线程");
        let bturn = TurnId::now();
        let bitem = message(bturn, "跑着");
        let brun = RunId::now();
        store.begin_run(rbusy, brun).await.expect("占住线程");
        store
            .append(
                rbusy,
                ThreadEvent::ItemUpserted {
                    run_id: brun,
                    item: bitem.clone(),
                },
            )
            .await
            .expect("写 item");
        assert!(matches!(
            store.rewind_thread(rbusy, bitem.id).await.expect("rewind"),
            RewindOutcome::Busy
        ));
        assert_eq!(
            store.load(rbusy).await.expect("busy 线程").items.len(),
            1,
            "被拒的 rewind 不能删 item"
        );
    }

    #[tokio::test]
    async fn fork_rewind_contract_memory() {
        let store = MemoryThreadStore::new();
        assert_fork_rewind_contract(&store).await;
        // 内存实现的审计投影。
        assert_eq!(store.rewind_count(ThreadId::now()), 0);
    }

    #[tokio::test]
    async fn fork_rewind_contract_postgres() {
        let url = std::env::var("DATABASE_URL").unwrap_or_default();
        if url.trim().is_empty() {
            eprintln!(
                "skip fork_rewind_contract_postgres: DATABASE_URL 未设置（真库语义由 pg-smoke 覆盖）"
            );
            return;
        }
        let pool = sqlx::PgPool::connect(&url).await.expect("连接数据库失败");
        roostbot_db::migrate(&pool).await.expect("迁移失败");
        let store = PgThreadStore::new(pool);
        assert_fork_rewind_contract(&store).await;
    }

    /// rewind 审计：内存实现暴露 `rewind_count`；这里断言每次成功截断都写一条。
    #[tokio::test]
    async fn memory_rewind_writes_one_audit_per_truncation() {
        let store = MemoryThreadStore::new();
        let thread_id = ThreadId::now();
        store
            .create(thread(thread_id), "user-rewind")
            .await
            .expect("建线程");
        let turn = TurnId::now();
        let first = message(turn, "一");
        let second = message(turn, "二");
        append_turn(
            &store,
            thread_id,
            vec![first.clone(), second.clone()],
            TurnStatus::Completed,
        )
        .await;

        store
            .rewind_thread(thread_id, first.id)
            .await
            .expect("rewind");
        assert_eq!(store.rewind_count(thread_id), 1);
        assert_eq!(
            store.rewind_records(thread_id),
            vec![("user-rewind".to_owned(), first.id, 1, 1)],
            "审计要记录 user / 锚点 / seq / 删除条数"
        );
        // 被拒的 rewind 不写审计。
        assert!(matches!(
            store
                .rewind_thread(thread_id, second.id)
                .await
                .expect("rewind"),
            RewindOutcome::ItemNotFound
        ));
        assert_eq!(store.rewind_count(thread_id), 1);
    }

    /// 并发：多个 fork 同时复制同一条线程，每个结果都必须是完整前缀，
    /// 且源线程不被任何一方改动。
    #[tokio::test]
    async fn concurrent_forks_are_prefix_consistent() {
        let store = std::sync::Arc::new(MemoryThreadStore::new());
        let source = ThreadId::now();
        store
            .create(thread(source), "user-fork")
            .await
            .expect("建线程");
        let turn = TurnId::now();
        let items = vec![
            message(turn, "一"),
            message(turn, "二"),
            message(turn, "三"),
        ];
        append_turn(store.as_ref(), source, items.clone(), TurnStatus::Completed).await;

        let mut handles = Vec::new();
        for index in 0..8_u64 {
            let store = store.clone();
            let from = items[usize::try_from(index % 3).expect("小下标")].id;
            handles.push(tokio::spawn(async move {
                let target = ThreadId::now();
                let outcome = store.fork_thread(source, from, target).await.expect("fork");
                (target, from, outcome)
            }));
        }
        for handle in handles {
            let (target, from, outcome) = handle.await.expect("任务不 panic");
            let ForkOutcome::Forked { item_count, .. } = outcome else {
                panic!("没有 running run 时并发 fork 都应成功");
            };
            let forked = store.load(target).await.expect("新线程").items;
            assert_eq!(
                u64::try_from(forked.len()).expect("长度"),
                item_count,
                "返回的条数必须与实际复制的一致"
            );
            assert!(forked.iter().any(|item| item.id == from));
            assert_eq!(
                store.load(source).await.expect("源线程").items.len(),
                3,
                "并发 fork 不能改源线程"
            );
        }
    }
}
