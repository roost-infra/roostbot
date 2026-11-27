//! 技能（skills）：用户级与工作区级两层。
//!
//! 与记忆的区别：记忆的真相是**磁盘**（用户能直接看到文件），技能的真相是**数据库**
//! （见 `0013_memory_skills.sql`）：技能要按名字去重、按层级归属、还要有容量上限，
//! 这些交给唯一索引比交给目录树可靠。
//!
//! 模型侧看到的仍然是文件：`.agents/skills/<name>/SKILL.md`。那个挂载点是**只读**的，
//! 由 `roostbot-api` 用 [`SkillStore`] 现场投影出来（见 `SkillFs`），写只走
//! `/api/v1/skills`——避免"文件是一份、DB 是一份"的双真相。
//!
//! 容量：单条 64 KiB、单个作用域 100 条 / 总计 1 MiB。数量与字节配额由 API 层在写之前
//! 校验（[`SkillLimits`]）；唯一性由数据库索引保证（`lower(name)` + 作用域）。

pub mod memory;
pub mod pg;

pub use memory::MemorySkillStore;
pub use pg::PgSkillStore;

use async_trait::async_trait;
use roostbot_core::WorkspaceId;
use thiserror::Error;
use uuid::Uuid;

/// 技能名长度上限（字符）。只是防呆，不是业务规则。
pub const MAX_SKILL_NAME_CHARS: usize = 80;
/// 单个技能的描述长度上限（字符）。
pub const MAX_SKILL_DESCRIPTION_CHARS: usize = 500;
/// 单个技能内容上限（字节）。
pub const MAX_SKILL_BYTES: u64 = 64 * 1024;
/// 单个作用域（user 层或某个工作区层）的技能数量上限。
pub const MAX_SKILLS_PER_SCOPE: u64 = 100;
/// 单个作用域的技能内容总量上限（字节）。
pub const MAX_SKILLS_TOTAL_BYTES: u64 = 1024 * 1024;

/// 技能的容量上限。`GET /api/v1/skills/limits` 原样回显。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct SkillLimits {
    pub max_skills_per_scope: u64,
    pub max_skill_bytes: u64,
    pub max_total_bytes: u64,
}

impl Default for SkillLimits {
    fn default() -> Self {
        Self {
            max_skills_per_scope: MAX_SKILLS_PER_SCOPE,
            max_skill_bytes: MAX_SKILL_BYTES,
            max_total_bytes: MAX_SKILLS_TOTAL_BYTES,
        }
    }
}

/// 一条技能。`workspace_id: None` 表示用户级（跨工作区）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRecord {
    pub id: Uuid,
    pub user_id: String,
    pub workspace_id: Option<WorkspaceId>,
    pub name: String,
    pub description: Option<String>,
    pub content: String,
    /// 哪个插件 fan-out 出来的（`None` = 用户自己建的）。
    ///
    /// 卸载 / 插件级启停都按它定位行；`.agents/skills` 投影不看这个字段
    /// （agent 永远不需要知道插件存在）。
    pub source_plugin: Option<String>,
    /// 插件级启停。`false` 的行**仍在库里**，只是不进挂载点投影。
    pub enabled: bool,
    /// RFC 3339（毫秒精度，UTC `Z`）。
    pub created_at: String,
    pub updated_at: String,
}

/// 创建技能。`id` 由调用方生成（UUIDv7），存储只负责落库。
#[derive(Debug, Clone)]
pub struct NewSkill {
    pub user_id: String,
    pub workspace_id: Option<WorkspaceId>,
    pub name: String,
    pub description: Option<String>,
    pub content: String,
    /// `None` = 用户自己建的；`Some` = 插件 fan-out（写 provenance）。
    pub source_plugin: Option<String>,
}

/// 部分更新。`None` = 该字段不动。
#[derive(Debug, Clone, Default)]
pub struct SkillPatch {
    /// 改名（同一作用域内，大小写不敏感唯一）。
    pub name: Option<String>,
    /// 双层 `Option`：外层"改不改"，内层"清空（None）还是改成某个值"。
    pub description: Option<Option<String>>,
    pub content: Option<String>,
}

#[derive(Debug, Error)]
pub enum SkillStoreError {
    #[error("技能不存在: {0}")]
    NotFound(String),
    #[error("技能已存在: {0}")]
    Conflict(String),
    #[error("技能存储不可用: {0}")]
    Unavailable(String),
}

/// 技能存储接口。`workspace_id: None` = 用户级；`Some` = 该工作区级。
#[async_trait]
pub trait SkillStore: Send + Sync + std::fmt::Debug {
    /// 列一个作用域的全部技能（按名字排序；**不含内容**的瘦视图由 API 决定，
    /// 这里为了简单返回完整记录——v1 单作用域上限 1 MiB）。
    async fn list(
        &self,
        user_id: &str,
        workspace_id: Option<WorkspaceId>,
    ) -> Result<Vec<SkillRecord>, SkillStoreError>;

    /// 按名字取（大小写不敏感）。不存在返回 `None`（API 翻成 404）。
    async fn get(
        &self,
        user_id: &str,
        workspace_id: Option<WorkspaceId>,
        name: &str,
    ) -> Result<Option<SkillRecord>, SkillStoreError>;

    /// 建。同名（大小写不敏感）已存在时返回 [`SkillStoreError::Conflict`]，
    /// 这个不变量在 Postgres 里由部分唯一索引保证，不靠"先查再写"。
    async fn create(&self, skill: NewSkill) -> Result<SkillRecord, SkillStoreError>;

    async fn update(
        &self,
        user_id: &str,
        workspace_id: Option<WorkspaceId>,
        name: &str,
        patch: SkillPatch,
    ) -> Result<SkillRecord, SkillStoreError>;

    /// `true` = 真删掉了一条。
    async fn delete(
        &self,
        user_id: &str,
        workspace_id: Option<WorkspaceId>,
        name: &str,
    ) -> Result<bool, SkillStoreError>;

    // ---------------------------------------------------------------- 插件 provenance

    /// 某个插件 fan-out 出来的全部技能行（含 `enabled = false` 的）。
    async fn list_by_source_plugin(
        &self,
        user_id: &str,
        source_plugin: &str,
    ) -> Result<Vec<SkillRecord>, SkillStoreError>;

    /// 卸载插件：删掉它 fan-out 的全部行。返回受影响行数。
    async fn delete_by_source_plugin(
        &self,
        user_id: &str,
        source_plugin: &str,
    ) -> Result<u64, SkillStoreError>;

    /// 插件级启停：**不删行**，只翻 `enabled`。返回受影响行数。
    async fn set_enabled_by_source_plugin(
        &self,
        user_id: &str,
        source_plugin: &str,
        enabled: bool,
    ) -> Result<u64, SkillStoreError>;
}
