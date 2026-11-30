//! 多智能体存储：bot / room / dm（迁移 `0010_bots.sql` + `0021_bot_identity.sql`）。
//!
//! 与 [`crate::ThreadStore`] 一样是**存储中立 trait**：实现见
//! [`crate::MemoryBotStore`] 与 [`crate::PgBotStore`]。
//!
//! 三条边界（`docs/batches/batch-06-multi-agent.md` §4）：
//! - **bot 是持久身份**，线程是它的会话；这里不存线程内容，只存身份与映射；
//! - 房间消息的正文在 `items` 里，`RoomRound` 只补"这一轮是谁发起、谁回答"；
//! - DM 的每段对话是一条 thread（[`DmThread`]），消息同时写投递账本
//!   [`DmMessage`] 供 `/dm/sent` 与 `/bots/messages` 读取。
//!
//! 身份层（批次 6b，对齐 dsalpha `112_bots_rooms.py`）：bot 带
//! workspace / persona / model / tools / approval / memory scope / status，
//! **线程属于它**（`threads.bot_id`）。默认身份由 [`BotStore::default_bot_for_workspace`]
//! 与 [`BotStore::ensure_chief_of_staff`] 回答，不在这里猜"该用哪个"。
//!
//! 时间戳统一 RFC 3339（UTC，毫秒，`Z`），与其它存储一致：同格式下字典序 = 时间序。

pub mod memory;
pub mod pg;

pub use memory::MemoryBotStore;
pub use pg::PgBotStore;

use async_trait::async_trait;
use roostbot_core::TurnId;
use thiserror::Error;
use uuid::Uuid;

use crate::rfc3339;

/// 一个 bot：用户可见的**持久身份**（不是线程，也不是引擎内的临时子代理）。
///
/// 对齐 dsalpha `112` 的列：身份带 workspace（Home 的 bot 也有归属）、persona、
/// model、工具面（allow / deny）、审批档、记忆范围与状态。
#[derive(Debug, Clone, PartialEq)]
pub struct Bot {
    pub id: Uuid,
    pub user_id: String,
    /// 归属的工作区。存量行（0010 时代）可为 `None`：它们没有地方，
    /// resolver 不因 NULL 拒绝（那是遗留数据，不是"没有地方"的错误）。
    pub workspace_id: Option<Uuid>,
    pub name: String,
    /// `analyst` / `chief_of_staff`。后者由服务端派生（Home 的 bot），不能手建。
    pub role: String,
    pub runtime: String,
    /// 身份的语气/指令正文（进系统提示词的那部分，v1 只存与回显）。
    pub persona: String,
    /// 头像等展示元数据（jsonb 对象，形状由前端决定）。
    pub avatar: serde_json::Value,
    /// 模型 provider 的标识（不是密钥）；密钥永远不进 bot 行。
    pub provider: Option<String>,
    pub model: Option<String>,
    /// 绑定的技能名。
    pub skills: Vec<String>,
    /// 工具白名单：非空 = 只保留这些（空 = 全集）。
    pub tools_allow: Vec<String>,
    /// 工具黑名单：**永远**压过 allow。
    pub tools_deny: Vec<String>,
    pub approval: ApprovalMode,
    /// 记忆范围（`workspace` / `user`）。回合内按它裁剪 `.agents/*` 挂载点
    /// （批次 6d）：空 = 不限制（v1 兼容语义），非空 = 白名单。
    pub memory_scopes: Vec<String>,
    pub status: BotStatus,
    /// 这个身份的主会话线程（批次 6d）：第一次以它开线程时写入，
    /// 线程被删时清空。**只写一次**（`where primary_thread_id is null`），
    /// 之后由 `GET /bots/{id}` 回显给 UI。
    pub primary_thread_id: Option<Uuid>,
    /// 谁建的：`user_id` = 用户手建；`system` = 服务端派生的 CoS。
    pub created_by: String,
    pub created_at: String,
    pub updated_at: String,
}

/// 一次 bot 身份字段变更的审计行（迁移 `0057_bot_versions.sql`，issue #240）。
///
/// 只有**值真的变了**的字段才有一行：`GET /bots/{id}/versions` 直接回放这张表，
/// 前端"只发送改动字段"的优化因此不是版本行的必要条件（同值 PATCH 也不写）。
#[derive(Debug, Clone, PartialEq)]
pub struct BotVersion {
    pub id: Uuid,
    pub bot_id: Uuid,
    /// 变化的字段名（`persona` / `model` / `approval` …）。
    pub field: String,
    /// 该字段的新值（jsonb 形状，见 [`bot_field_values`]）。
    pub value: serde_json::Value,
    /// 谁改的：用户 `user_id` / `system`。
    pub actor: String,
    pub created_at: String,
}

/// 审批档位（`bots.approval`，数据库 check 保证取值）。
///
/// 语义见 `roostbot-api/src/bot_resolver.rs` 的 `guarded_tools` 与
/// `guarded_actions`（两者都按这一档覆盖部署默认）：
/// - `ask`：部署 guarded 面（`ROOSTBOT_GUARDED_TOOLS` ∪ 默认集合）都要批；
/// - `edits`：默认集合（P1 收敛为 `publish_artifact`；本地执行面再加
///   `run_command` / `execute_code`）；
/// - `auto`：工具级不再批；结构性动作（建/删工作区、删会话、交棒）仍要批；
/// - `full`：工具与动作都不批。
///
/// 审批关掉**不等于**策略关掉：`ExecPolicy` / `SandboxPolicy` 仍在工具内部
/// 生效，`full` 只表示"不再问人"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApprovalMode {
    Ask,
    Edits,
    Auto,
    Full,
}

impl ApprovalMode {
    /// 数据库里的取值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Edits => "edits",
            Self::Auto => "auto",
            Self::Full => "full",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "ask" => Some(Self::Ask),
            "edits" => Some(Self::Edits),
            "auto" => Some(Self::Auto),
            "full" => Some(Self::Full),
            _ => None,
        }
    }
}

impl Default for ApprovalMode {
    /// 与数据库默认值一致：`ask`（最保守）。
    fn default() -> Self {
        Self::Ask
    }
}

impl std::fmt::Display for ApprovalMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// bot 状态（`bots.status`，数据库 check 保证取值）。
///
/// `paused` 的 bot **不回答**：它的线程仍可读（`GET /threads/{id}` 照旧 200），
/// 但发送被拒（409 `bot_paused`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum BotStatus {
    /// 默认：正常回答。
    #[default]
    Active,
    Paused,
}

impl BotStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "active" => Some(Self::Active),
            "paused" => Some(Self::Paused),
            _ => None,
        }
    }
}

impl std::fmt::Display for BotStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一个 bot 的默认记忆范围（迁移里的默认值）。
pub const DEFAULT_MEMORY_SCOPES: &[&str] = &["workspace"];

/// 用户命名、可以被 HTTP 创建的 bot 角色。
pub const ROLE_ANALYST: &str = "analyst";
/// Home 的派生身份：服务端懒创建，不能手建（`POST /bots` 只允许 analyst）。
pub const ROLE_CHIEF_OF_STAFF: &str = "chief_of_staff";

/// jsonb 列 → 字符串列表。
///
/// 形状不对（不是数组 / 元素不是字符串）时当空：一行脏数据不该让读接口 500，
/// 也不该把"没有限制"误读成"全部禁止"（空列表在 `tools_allow` 里的语义是全集）。
#[must_use]
pub fn string_list(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// 字符串列表 → jsonb（写入用）。
#[must_use]
pub fn json_list(values: &[String]) -> serde_json::Value {
    serde_json::Value::Array(
        values
            .iter()
            .map(|value| serde_json::Value::String(value.clone()))
            .collect(),
    )
}

fn text_value(value: &str) -> serde_json::Value {
    serde_json::Value::String(value.to_owned())
}

fn optional_text_value(value: Option<&str>) -> serde_json::Value {
    value.map_or(serde_json::Value::Null, text_value)
}

/// 可审计身份字段的当前值（`bot_versions.value` 的形状）。
///
/// 顺序固定：一次多字段修改按它写行，读接口与测试的断言因此可复现。
/// 只列**可通过 PATCH 改**的列（`workspace_id` / `user_id` / `created_by` 不可改，
/// `deleted_at` 是软删）；`primary_thread_id` 由服务端主会话逻辑写，也在这里反映。
#[must_use]
pub fn bot_field_values(bot: &Bot) -> Vec<(&'static str, serde_json::Value)> {
    vec![
        ("name", text_value(&bot.name)),
        ("role", text_value(&bot.role)),
        ("runtime", text_value(&bot.runtime)),
        ("persona", text_value(&bot.persona)),
        ("avatar", bot.avatar.clone()),
        ("provider", optional_text_value(bot.provider.as_deref())),
        ("model", optional_text_value(bot.model.as_deref())),
        ("skills", json_list(&bot.skills)),
        ("tools_allow", json_list(&bot.tools_allow)),
        ("tools_deny", json_list(&bot.tools_deny)),
        ("approval", text_value(bot.approval.as_str())),
        ("memory_scopes", json_list(&bot.memory_scopes)),
        ("status", text_value(bot.status.as_str())),
        (
            "primary_thread_id",
            bot.primary_thread_id
                .map_or(serde_json::Value::Null, |id| text_value(&id.to_string())),
        ),
    ]
}

/// 逐字段 diff：只返回**值真的变了**的字段（顺序同 [`bot_field_values`]）。
///
/// 存储实现必须在"读到当前行"之后、同一个事务里调用它，再用返回值写审计行：
/// 同值 PATCH 不产生版本行，一次多字段修改每个变化字段各一行。
#[must_use]
pub fn bot_version_changes(current: &Bot, next: &Bot) -> Vec<(&'static str, serde_json::Value)> {
    bot_field_values(current)
        .into_iter()
        .zip(bot_field_values(next))
        .filter_map(|((field, old), (_, new))| (old != new).then_some((field, new)))
        .collect()
}

/// 一条 bot 的初始写入（时间戳由存储填）。
#[derive(Debug, Clone)]
pub struct NewBot {
    pub id: Uuid,
    pub user_id: String,
    pub workspace_id: Option<Uuid>,
    pub name: String,
    pub role: String,
    pub runtime: String,
    pub persona: String,
    pub avatar: serde_json::Value,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub skills: Vec<String>,
    pub tools_allow: Vec<String>,
    pub tools_deny: Vec<String>,
    pub approval: ApprovalMode,
    pub memory_scopes: Vec<String>,
    pub status: BotStatus,
    pub primary_thread_id: Option<Uuid>,
    pub created_by: String,
}

impl NewBot {
    /// 只用于内存/PG 共用：带上当前时间构造读模型。
    #[must_use]
    pub fn into_bot(self, now: String) -> Bot {
        Bot {
            id: self.id,
            user_id: self.user_id,
            workspace_id: self.workspace_id,
            name: self.name,
            role: self.role,
            runtime: self.runtime,
            persona: self.persona,
            avatar: self.avatar,
            provider: self.provider,
            model: self.model,
            skills: self.skills,
            tools_allow: self.tools_allow,
            tools_deny: self.tools_deny,
            approval: self.approval,
            memory_scopes: self.memory_scopes,
            status: self.status,
            primary_thread_id: self.primary_thread_id,
            created_by: self.created_by,
            created_at: now.clone(),
            updated_at: now,
        }
    }
}

/// 一间房：一条共享日志 + 一组成员 bot。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Room {
    pub id: Uuid,
    pub owner_id: String,
    pub name: String,
    /// 房间唯一的会话线程（房间消息走 thread/turn/item）。
    pub thread_id: roostbot_core::ThreadId,
    pub created_at: String,
    pub updated_at: String,
}

/// 一轮房间消息的 sender 投影元数据（正文仍在 items）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoomRound {
    pub room_id: Uuid,
    pub round_id: TurnId,
    pub user_id: String,
    pub bot_id: Option<Uuid>,
}

/// 一对 bot 的私信会话线程映射。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmThread {
    pub id: Uuid,
    pub thread_id: roostbot_core::ThreadId,
    pub bot_a_id: Uuid,
    pub bot_b_id: Uuid,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DmContactStatus {
    Pending,
    Accepted,
    Blocked,
}

impl DmContactStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Accepted => "accepted",
            Self::Blocked => "blocked",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "accepted" => Some(Self::Accepted),
            "blocked" => Some(Self::Blocked),
            _ => None,
        }
    }
}

impl std::fmt::Display for DmContactStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一个方向上的联系人记录（A→B 与 B→A 各一行）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmContact {
    pub id: Uuid,
    pub owner_user_id: String,
    pub bot_id: Uuid,
    pub peer_bot_id: Uuid,
    pub status: DmContactStatus,
    pub invite_id: Option<Uuid>,
    /// 发起这条请求的 bot id（用来区分"我发出的"与"待我接受的"）。
    pub initiated_by: Uuid,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DmInviteStatus {
    Active,
    Revoked,
    Expired,
}

impl DmInviteStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Revoked => "revoked",
            Self::Expired => "expired",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "active" => Some(Self::Active),
            "revoked" => Some(Self::Revoked),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }
}

impl std::fmt::Display for DmInviteStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 邀请：一个 bot 对外发出的一次性名片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmInvite {
    pub id: Uuid,
    pub bot_id: Uuid,
    pub created_by: String,
    pub token: String,
    pub expires_at: Option<String>,
    pub max_uses: u32,
    pub uses: u32,
    pub status: DmInviteStatus,
    pub created_at: String,
}

/// 投递账本里的一条私信。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DmMessage {
    pub id: Uuid,
    pub thread_id: roostbot_core::ThreadId,
    pub from_bot_id: Uuid,
    pub to_bot_id: Uuid,
    pub from_user_id: String,
    pub kind: String,
    pub content: String,
    pub status: String,
    pub created_at: String,
    pub delivered_at: Option<String>,
}

#[derive(Debug, Error)]
pub enum BotStoreError {
    #[error("资源不存在: {0}")]
    NotFound(Uuid),
    #[error("资源冲突: {0}")]
    Conflict(String),
    #[error("bot 存储不可用: {0}")]
    Unavailable(String),
}

/// bot / room / dm 的存储接口。
///
/// 一个 trait 而不是三个：三块共享 "bot 身份" 这一份事实（房间成员、联系人、
/// 私信都要按 bot 归属做过滤），拆开会让每个实现互相调用。
#[async_trait]
pub trait BotStore: Send + Sync + std::fmt::Debug {
    // ---------------------------------------------------------------- bots

    /// 建 bot。同一用户下两个**用户命名**（`analyst`）的活 bot 重名 →
    /// [`BotStoreError::Conflict`]；CoS 由服务端命名，不受这条约束。
    async fn create_bot(&self, bot: NewBot) -> Result<Bot, BotStoreError>;
    /// 读 bot；软删的一律当作不存在。
    async fn get_bot(&self, bot_id: Uuid) -> Result<Option<Bot>, BotStoreError>;
    /// 取属于该用户的活 bot。别人的 / 已软删的一律 `None`（不区分"不存在"与"无权"）。
    async fn bot_for_user(&self, user_id: &str, bot_id: Uuid)
    -> Result<Option<Bot>, BotStoreError>;
    async fn list_bots(&self, user_id: &str, limit: usize) -> Result<Vec<Bot>, BotStoreError>;
    /// **修复任务用**：跨用户列出活 bot，按 `created_at, id` 排序（确定性）。
    ///
    /// 一般读写不该走这条：它绕过用户归属过滤，只给启动时的一次性数据修复
    /// （`bot_tool_names::repair_installed_bots`）用。`limit` 是扫描上限。
    async fn list_all_bots(&self, limit: usize) -> Result<Vec<Bot>, BotStoreError>;
    /// 整体覆写可编辑字段（身份层的全部列，`id` / `user_id` / `created_by` 除外），
    /// 刷新 `updated_at`；**同事务**里为值真的变了的字段各写一行 [`BotVersion`]。
    ///
    /// `actor`：用户手改传该用户的 `user_id`；系统维护传 `"system"`。
    /// 版本行只记真实变化（存储层对当前行做字段级 diff），同值调用不写行。
    async fn update_bot(&self, bot: Bot, actor: &str) -> Result<Bot, BotStoreError>;
    /// 某 bot 的编辑审计，新的在前（`GET /bots/{id}/versions`）。
    ///
    /// bot 软删后版本行仍然保留（软删不触发外键 cascade）。
    async fn list_bot_versions(
        &self,
        bot_id: Uuid,
        limit: usize,
    ) -> Result<Vec<BotVersion>, BotStoreError>;
    /// 软删；只有 owner 能删。`false` = 不存在、不属于该用户或已删。
    async fn delete_bot(&self, bot_id: Uuid, user_id: &str) -> Result<bool, BotStoreError>;
    /// 一个工作区的默认 bot（`role` 通常是 `analyst`）：**最老的**那个。
    ///
    /// 顺序确定是要求而不是实现细节：同一工作区的两个回合不能跑在不同的默认身份上。
    async fn default_bot_for_workspace(
        &self,
        workspace_id: Uuid,
        role: &str,
    ) -> Result<Option<Bot>, BotStoreError>;
    /// 用户的 Chief of Staff：有就取，没有就建（`role = 'chief_of_staff'`）。
    ///
    /// 幂等由数据库的部分唯一索引收敛（[`NewBot::role`] 固定为 CoS）：
    /// 并发懒创建只会留下一行，输的一方拿到赢家的行。`bot.id` 只在真正插入时生效。
    async fn ensure_chief_of_staff(&self, bot: NewBot) -> Result<Bot, BotStoreError>;

    /// 把主会话线程定成 `thread_id`（批次 6d）：**只在为空时写**。
    ///
    /// 返回 `true` = 本次写入；`false` = 已经有主会话（不覆盖），或 bot 不存在 / 已软删。
    /// 并发语义：`primary_thread_id is null` 是 CAS 条件，同一 bot 的两个"第一回合"
    /// 只有一个能拿到主会话——不会出现两轮互相覆盖、主会话来回跳。
    async fn set_primary_thread(
        &self,
        bot_id: Uuid,
        thread_id: roostbot_core::ThreadId,
    ) -> Result<bool, BotStoreError>;

    /// 清空指向 `thread_id` 的主会话，返回清掉的行数。
    ///
    /// 线程删除是**软删**，外键的 `on delete set null` 不会触发，所以由调用方
    /// （`DELETE /threads/{id}`）显式调用：`primary_thread_id` 不能指向已删线程。
    async fn clear_primary_thread(
        &self,
        thread_id: roostbot_core::ThreadId,
    ) -> Result<u64, BotStoreError>;

    // --------------------------------------------------------------- rooms

    /// 建房间并一次写入初始成员。
    async fn create_room(&self, room: Room, members: &[Uuid]) -> Result<Room, BotStoreError>;
    async fn get_room(&self, room_id: Uuid) -> Result<Option<Room>, BotStoreError>;
    /// 访问判定：owner 本人，或拥有房间里任一活 bot。
    async fn room_for_user(
        &self,
        room_id: Uuid,
        user_id: &str,
    ) -> Result<Option<Room>, BotStoreError>;
    async fn list_rooms(&self, user_id: &str, limit: usize) -> Result<Vec<Room>, BotStoreError>;
    async fn update_room(&self, room_id: Uuid, name: &str) -> Result<Room, BotStoreError>;
    /// 幂等加人。
    async fn add_room_member(&self, room_id: Uuid, bot_id: Uuid) -> Result<(), BotStoreError>;
    /// 移除成员；`false` = 本来就不在。
    async fn remove_room_member(&self, room_id: Uuid, bot_id: Uuid) -> Result<bool, BotStoreError>;
    /// 成员按加入顺序（第一个是默认回答者）。
    async fn room_members(&self, room_id: Uuid) -> Result<Vec<Uuid>, BotStoreError>;
    /// 记一轮房间消息的 sender 元数据（幂等）。
    async fn add_round(&self, round: RoomRound) -> Result<(), BotStoreError>;
    async fn room_rounds(&self, room_id: Uuid) -> Result<Vec<RoomRound>, BotStoreError>;

    // ------------------------------------------------------------------ dm

    /// 一对 bot 的会话线程；不存在返回 `None`。
    async fn dm_thread_for(
        &self,
        bot_x: Uuid,
        bot_y: Uuid,
    ) -> Result<Option<DmThread>, BotStoreError>;
    /// 幂等建立会话线程映射（已存在时返回已有行，传入的 `thread_id` 被忽略）。
    async fn ensure_dm_thread(
        &self,
        thread_id: roostbot_core::ThreadId,
        bot_x: Uuid,
        bot_y: Uuid,
    ) -> Result<DmThread, BotStoreError>;

    async fn create_invite(&self, invite: DmInvite) -> Result<DmInvite, BotStoreError>;
    async fn get_invite(&self, invite_id: Uuid) -> Result<Option<DmInvite>, BotStoreError>;
    async fn list_invites(&self, bot_id: Uuid) -> Result<Vec<DmInvite>, BotStoreError>;
    /// 撤销；只有 bot owner 或邀请创建者能撤。`false` = 不存在/无权/已撤销。
    async fn revoke_invite(&self, invite_id: Uuid, user_id: &str) -> Result<bool, BotStoreError>;

    /// 幂等写联系人（状态迁移的唯一入口）。
    async fn upsert_contact(&self, contact: DmContact) -> Result<DmContact, BotStoreError>;
    async fn get_contact(
        &self,
        bot_id: Uuid,
        peer_bot_id: Uuid,
    ) -> Result<Option<DmContact>, BotStoreError>;
    async fn list_contacts(
        &self,
        user_id: &str,
        status: Option<DmContactStatus>,
        limit: usize,
    ) -> Result<Vec<DmContact>, BotStoreError>;
    /// 待我接受的请求（pending 且发起方不是自己）。
    async fn list_requests(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<DmContact>, BotStoreError>;
    /// 接受：两个方向同时 pending → accepted。
    async fn accept_contact(&self, bot_id: Uuid, peer_bot_id: Uuid) -> Result<bool, BotStoreError>;
    /// 拒绝：删掉两个方向的 pending 行。
    async fn decline_contact(&self, bot_id: Uuid, peer_bot_id: Uuid)
    -> Result<bool, BotStoreError>;

    async fn create_message(&self, message: DmMessage) -> Result<DmMessage, BotStoreError>;
    /// 与该用户相关的私信（收 + 发），新的在前。
    async fn list_messages_for_user(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<DmMessage>, BotStoreError>;
    /// 该用户发出的私信，新的在前。
    async fn list_sent_messages(
        &self,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<DmMessage>, BotStoreError>;
}

/// 当前时间（与其它存储同一个形状）。
pub(crate) fn now_rfc3339() -> String {
    rfc3339(chrono::Utc::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contact_status_round_trips() {
        for status in [
            DmContactStatus::Pending,
            DmContactStatus::Accepted,
            DmContactStatus::Blocked,
        ] {
            assert_eq!(DmContactStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(DmContactStatus::parse("stranger"), None);
    }

    #[test]
    fn invite_status_round_trips() {
        for status in [
            DmInviteStatus::Active,
            DmInviteStatus::Revoked,
            DmInviteStatus::Expired,
        ] {
            assert_eq!(DmInviteStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(DmInviteStatus::parse("nope"), None);
    }
}
