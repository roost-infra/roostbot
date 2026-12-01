//! 用户中心（进阶）存储：持仓、自选股、线程事件流、头像路径。
//!
//! 形状照 [`crate::UserStore`]：只读写事实，不关心 HTTP，也不关心行情。
//! 选择逻辑在 `AppState`：有 `DATABASE_URL` 走 [`PgUserCenterStore`]，否则走
//! [`MemoryUserCenterStore`]，契约测试全部离网。
//!
//! **这一层没有估值。** 持仓记录里不存在 `market_value` / `unrealized_pnl`：
//! 它们要等**带 `as_of` 的行情**（批次 8a）进来才算得出来。把成本价当市价
//! 回显是最容易犯也最难发现的错（数字看着合理），所以在类型上就不给这个可能：
//! [`HoldingRecord`] 只有用户输入的 `shares` / `cost_basis`。
//!
//! **归属过滤在存储层做**（每个方法都带 `user_id`）：越权访问统一翻译成
//! 「不存在」，不靠调用方事后筛，也不区分"没这条"与"不是你的"。
//!
//! 线程事件流是 **feed 而不是真相**（真相仍是 items，见 ADR 0003）：
//! 写入失败只记日志、不影响回合，所以 [`UserCenterStore::record_thread_event`]
//! 的调用方可以放心地"尽力而为"。

pub mod memory;
pub mod pg;

pub use memory::MemoryUserCenterStore;
pub use pg::PgUserCenterStore;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// 用户中心（进阶）的错误。
///
/// 自带一类错误而不是往 [`crate::StoreError`] 里加变体：
/// - **越权与不存在同形**（[`Self::HoldingNotFound`] / [`Self::WatchlistNotFound`] /
///   [`Self::ItemNotFound`]），API 层据此回 404，不泄露"这个 id 存在但属于别人"；
/// - **重复是唯一的 409**（[`Self::HoldingExists`]）。自选股条目的重复**不是错误**，
///   它被折叠成幂等写入，见 [`UserCenterStore::add_watchlist_item`]。
#[derive(Debug, Error)]
pub enum UserCenterError {
    #[error("持仓不存在")]
    HoldingNotFound,
    #[error("持仓已存在: {symbol}")]
    HoldingExists { symbol: String },
    #[error("自选股不存在")]
    WatchlistNotFound,
    #[error("自选股条目不存在")]
    ItemNotFound,
    #[error("存储不可用: {0}")]
    Unavailable(String),
}

/// 一条持仓。**只有用户输入，没有市价**（见模块注释）。
#[derive(Debug, Clone, PartialEq)]
pub struct HoldingRecord {
    pub id: String,
    pub symbol: String,
    pub shares: f64,
    pub cost_basis: f64,
    pub currency: String,
    pub created_at: String,
    pub updated_at: String,
}

/// 新建持仓。`symbol` 已由 API 层规范化（大写、`[A-Z0-9._-]`）。
#[derive(Debug, Clone)]
pub struct NewHolding {
    pub symbol: String,
    pub shares: f64,
    pub cost_basis: f64,
    pub currency: String,
}

/// 持仓部分更新：`None` = 不改。
#[derive(Debug, Clone, Default)]
pub struct HoldingPatch {
    pub symbol: Option<String>,
    pub shares: Option<f64>,
    pub cost_basis: Option<f64>,
    pub currency: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchlistRecord {
    pub id: String,
    pub name: String,
    pub position: i32,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchlistItemRecord {
    pub id: String,
    pub watchlist_id: String,
    pub symbol: String,
    pub position: i32,
    pub note: Option<String>,
    pub created_at: String,
}

/// 变更流事件的类型。`thread_archived` 的写入点（归档路由）在批次 3，
/// 本批先把类型与表结构留好，避免之后改迁移。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadEventKind {
    ThreadCreated,
    TurnFinished,
    ThreadArchived,
    /// agent 建了一个 bot（`create_bot` 工具）。设置页靠它刷新。
    ///
    /// 仍然挂在**发生这一变化的会话**上（`thread_events.thread_id` 是必填外键）：
    /// 用户级 feed 按 `user_id` 分页，`payload` 里带 `bot_id` / `name` / `workspace_id`。
    /// 迁移见 `0038_bot_events.sql`。
    BotCreated,
}

impl ThreadEventKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ThreadCreated => "thread_created",
            Self::TurnFinished => "turn_finished",
            Self::ThreadArchived => "thread_archived",
            Self::BotCreated => "bot_created",
        }
    }

    /// 宽松解析：未知值返回 `None`（数据库 check 已经限制了值域）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "thread_created" => Some(Self::ThreadCreated),
            "turn_finished" => Some(Self::TurnFinished),
            "thread_archived" => Some(Self::ThreadArchived),
            "bot_created" => Some(Self::BotCreated),
            _ => None,
        }
    }
}

impl std::fmt::Display for ThreadEventKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ThreadEventRecord {
    /// 自增 id：`?after=` 的游标就是它。
    pub id: i64,
    pub thread_id: String,
    pub kind: ThreadEventKind,
    pub payload: Value,
    pub created_at: String,
}

/// 写一条变更流事件。
#[derive(Debug, Clone)]
pub struct NewThreadEvent<'a> {
    pub user_id: &'a str,
    pub thread_id: &'a str,
    pub kind: ThreadEventKind,
    pub payload: Value,
}

/// 一个已注册的推送设备。**只含指纹，不含 token 明文或密文。**
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushDeviceRecord {
    pub id: String,
    /// `sha256:<16 hex>`；token 的短指纹（对外的唯一身份）。
    pub fingerprint: String,
    pub platform: String,
    pub device_name: String,
    pub app_version: String,
    pub created_at: String,
    pub updated_at: String,
}

/// 注册 / 更新一个推送设备。
///
/// `token_sealed` 是 `SecretBox` 的封装结果，只落库、
/// 绝不回显；`token_sha256` 是完整 token 的 SHA-256（hex），用于同一用户内的幂等判重。
#[derive(Debug, Clone)]
pub struct NewPushDevice {
    pub token_sha256: String,
    pub token_sealed: Vec<u8>,
    pub fingerprint: String,
    pub platform: String,
    pub device_name: String,
    pub app_version: String,
}

/// 用户中心（进阶）存储接口。
///
/// 写方法假定用户行已存在（API 层先 `UserStore::get_or_create`），
/// 因此持仓 / 自选股的 `user_id` 外键不会在正常路径上失败。
#[async_trait]
pub trait UserCenterStore: Send + Sync + std::fmt::Debug {
    // ------------------------------------------------------------ 持仓

    async fn list_holdings(&self, user_id: &str) -> Result<Vec<HoldingRecord>, UserCenterError>;

    /// 同一用户同一 `symbol` 重复创建 → [`UserCenterError::HoldingExists`]（409）。
    async fn create_holding(
        &self,
        user_id: &str,
        new: NewHolding,
    ) -> Result<HoldingRecord, UserCenterError>;

    async fn update_holding(
        &self,
        user_id: &str,
        holding_id: &str,
        patch: HoldingPatch,
    ) -> Result<HoldingRecord, UserCenterError>;

    /// `true` = 真删掉了一行。
    async fn delete_holding(
        &self,
        user_id: &str,
        holding_id: &str,
    ) -> Result<bool, UserCenterError>;

    // ------------------------------------------------------------ 自选股

    async fn list_watchlists(&self, user_id: &str)
    -> Result<Vec<WatchlistRecord>, UserCenterError>;

    async fn create_watchlist(
        &self,
        user_id: &str,
        name: &str,
        position: i32,
    ) -> Result<WatchlistRecord, UserCenterError>;

    async fn update_watchlist(
        &self,
        user_id: &str,
        watchlist_id: &str,
        name: Option<&str>,
        position: Option<i32>,
    ) -> Result<WatchlistRecord, UserCenterError>;

    async fn delete_watchlist(
        &self,
        user_id: &str,
        watchlist_id: &str,
    ) -> Result<bool, UserCenterError>;

    async fn list_watchlist_items(
        &self,
        user_id: &str,
        watchlist_id: &str,
    ) -> Result<Vec<WatchlistItemRecord>, UserCenterError>;

    /// **幂等添加**：`(watchlist_id, symbol)` 已存在时返回已有条目与 `false`
    /// （不覆盖 note / position，也不报错）。返回的 `bool` = 这次是否真的新建。
    async fn add_watchlist_item(
        &self,
        user_id: &str,
        watchlist_id: &str,
        symbol: &str,
        note: Option<&str>,
        position: Option<i32>,
    ) -> Result<(WatchlistItemRecord, bool), UserCenterError>;

    /// `note`：`None` = 不改；`Some(None)` = 清空；`Some(Some(text))` = 写入。
    async fn update_watchlist_item(
        &self,
        user_id: &str,
        watchlist_id: &str,
        item_id: &str,
        note: Option<Option<String>>,
        position: Option<i32>,
    ) -> Result<WatchlistItemRecord, UserCenterError>;

    async fn delete_watchlist_item(
        &self,
        user_id: &str,
        watchlist_id: &str,
        item_id: &str,
    ) -> Result<bool, UserCenterError>;

    // ------------------------------------------------------------ 变更流

    /// 追加一条用户级变更流事件。**尽力而为**：调用方失败只记日志。
    async fn record_thread_event(&self, event: NewThreadEvent<'_>) -> Result<(), UserCenterError>;

    /// `id > after` 的本人事件，按 id 升序，最多 `limit` 条。
    async fn list_thread_events(
        &self,
        user_id: &str,
        after: i64,
        limit: usize,
    ) -> Result<Vec<ThreadEventRecord>, UserCenterError>;

    // ------------------------------------------------------------ 头像

    /// 记录头像**相对 `data_dir`** 的路径（`avatars/<id>.<ext>`）。
    ///
    /// `users.avatar_url`（对外的稳定路径）由 API 层写 `UserStore`：
    /// 这里只负责"字节存在哪"，避免把两套路径语义混在一条 SQL 里。
    async fn set_avatar_path(
        &self,
        user_id: &str,
        relative_path: &str,
    ) -> Result<(), UserCenterError>;

    async fn avatar_path(&self, user_id: &str) -> Result<Option<String>, UserCenterError>;

    // ------------------------------------------------------------ 推送设备

    /// 本人的设备，按注册时间倒序。
    async fn list_push_devices(
        &self,
        user_id: &str,
    ) -> Result<Vec<PushDeviceRecord>, UserCenterError>;

    /// **幂等注册**：同一用户同一 token 已存在时更新元数据并返回 `false`，
    /// 新建返回 `true`。唯一性由 `(user_id, token_sha256)` 保证。
    async fn upsert_push_device(
        &self,
        user_id: &str,
        device: NewPushDevice,
    ) -> Result<(PushDeviceRecord, bool), UserCenterError>;

    /// `true` = 真删掉了一行（别人的 / 不存在的 id 都返回 `false`）。
    async fn delete_push_device(
        &self,
        user_id: &str,
        device_id: &str,
    ) -> Result<bool, UserCenterError>;
}
