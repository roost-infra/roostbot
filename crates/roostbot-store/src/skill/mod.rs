//! 技能（skills）：用户级与工作区级两层。
//!
//! 与记忆的区别：记忆的真相是**磁盘**（用户能直接看到文件），技能的真相是**数据库**
//! （见 `0013_memory_skills.sql`、`0031_skill_files.sql`）：技能要按名字去重、按层级归属、
//! 还要有容量上限，这些交给唯一索引比交给目录树可靠。
//!
//! 模型侧看到的仍然是文件：`.agents/skills/<name>/...`。那个目录是**物化产物**
//! （`roostbot-api` 的 `skills_sync` 写出来的），写只走 `/api/v1/skills`——避免"文件是
//! 一份、DB 是一份"的双真相。唯一的例外是 **agent 自装**：agent 在沙箱里直接写
//! `.agents/skills/<name>/SKILL.md`，那份内容**没有 DB 来源**，所以同步永远不覆盖、不删除它
//! （`skills-lock.json` 里 `sourceType: "agent"`）。
//!
//! 容量（T7a，与 dsalpa 的 `limits.py` 同口径）：单个技能 64 个文件 / 合计 1 MiB、
//! 单个文件 1 MiB、条目文件（SKILL.md）64 KiB、单个作用域 100 条 / 合计 1 MiB。
//! 数量与字节配额由 API 层在写之前校验（[`SkillLimits`]）；唯一性由数据库索引保证
//! （`lower(name)` / `lower(command)` + 作用域）。

pub mod memory;
pub mod pg;

pub use memory::MemorySkillStore;
pub use pg::PgSkillStore;

use std::collections::BTreeMap;

use async_trait::async_trait;
use roostbot_core::WorkspaceId;
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

/// 技能名长度上限（字符）。只是防呆，不是业务规则。
pub const MAX_SKILL_NAME_CHARS: usize = 80;
/// 单个技能的描述长度上限（字符）。
pub const MAX_SKILL_DESCRIPTION_CHARS: usize = 500;
/// 单个技能**全部文件**的内容上限（字节）。
pub const MAX_SKILL_BYTES: u64 = 1024 * 1024;
/// 单个文件的内容上限（字节）。
pub const MAX_SKILL_FILE_BYTES: u64 = 1024 * 1024;
/// 条目文件（`SKILL.md`）的内容上限（字节）：它会整段进模型上下文。
pub const MAX_SKILL_ENTRY_BYTES: u64 = 64 * 1024;
/// 单个技能的文件数上限。
pub const MAX_SKILL_FILES: u64 = 64;
/// 上传 zip 的线上限（压缩后的字节）。
pub const MAX_SKILL_UPLOAD_BYTES: u64 = 2 * 1024 * 1024;
/// 单个作用域（user 层或某个工作区层）的技能数量上限。
pub const MAX_SKILLS_PER_SCOPE: u64 = 100;
/// 单个作用域的技能内容总量上限（字节）。
pub const MAX_SKILLS_TOTAL_BYTES: u64 = 1024 * 1024;
/// 入口文件的默认路径（`SKILL.md` 是 Agent Skills 规范约定的入口）。
pub const DEFAULT_ENTRY_PATH: &str = "SKILL.md";

/// 技能的容量上限。`GET /api/v1/skills/limits` 原样回显。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct SkillLimits {
    pub max_skills_per_scope: u64,
    /// 单个技能（全部文件合计）的字节上限。
    pub max_skill_bytes: u64,
    /// 单个作用域的字节上限。
    pub max_total_bytes: u64,
    pub max_files: u64,
    pub max_file_bytes: u64,
    /// 条目文件（`SKILL.md`）的字节上限。
    pub max_entry_bytes: u64,
    /// 上传 zip 的线上限。
    pub max_upload_bytes: u64,
}

impl Default for SkillLimits {
    fn default() -> Self {
        Self {
            max_skills_per_scope: MAX_SKILLS_PER_SCOPE,
            max_skill_bytes: MAX_SKILL_BYTES,
            max_total_bytes: MAX_SKILLS_TOTAL_BYTES,
            max_files: MAX_SKILL_FILES,
            max_file_bytes: MAX_SKILL_FILE_BYTES,
            max_entry_bytes: MAX_SKILL_ENTRY_BYTES,
            max_upload_bytes: MAX_SKILL_UPLOAD_BYTES,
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
    /// 单文件兼容字段：多文件技能里它等于条目文件的正文。
    pub content: String,
    /// 整棵目录：path → text。空 = 旧行，读时回退到 `content`（见 [`Self::effective_files`]）。
    pub files: BTreeMap<String, String>,
    pub entry_path: String,
    /// 整棵树的内容地址（`sha256:<hex>`；`""` = 还没算过）。
    pub content_hash: String,
    pub file_count: u32,
    /// 斜杠命令别名。`None` = 用名字当触发词。
    pub command: Option<String>,
    /// T7b 才消费；本批只存。
    pub allowed_tools: Vec<String>,
    /// 外部来源装进来的先置 false，等用户确认。
    pub confirmed: bool,
    /// 哪个插件 fan-out 出来的（`None` = 用户自己建的 / agent 自装）。
    ///
    /// 卸载 / 插件级启停都按它定位行；`.agents/skills` 物化不看这个字段
    /// （agent 永远不需要知道插件存在）。
    pub source_plugin: Option<String>,
    /// 插件级 / 用户级启停。`false` 的行**仍在库里**，只是不进 manifest。
    pub enabled: bool,
    /// RFC 3339（毫秒精度，UTC `Z`）。
    pub created_at: String,
    pub updated_at: String,
}

impl SkillRecord {
    /// 有效文件树：`files` 为空（旧行 / 单条 content）时回退到一个 `entry_path` 文件。
    #[must_use]
    pub fn effective_files(&self) -> BTreeMap<String, String> {
        effective_files(&self.files, &self.entry_path, &self.content)
    }

    /// 条目文件正文。
    #[must_use]
    pub fn entry_content(&self) -> &str {
        self.files
            .get(&self.entry_path)
            .map_or(self.content.as_str(), String::as_str)
    }

    /// 列表接口里的 `source`：`plugin` / `workspace` / `user`。
    ///
    /// agent 自装的技能不在库里（没有行），由 API 层从磁盘发现后单独盖章。
    #[must_use]
    pub fn source(&self) -> &'static str {
        if self.source_plugin.is_some() {
            "plugin"
        } else if self.workspace_id.is_some() {
            "workspace"
        } else {
            "user"
        }
    }

    /// 整棵树的字节数。
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.effective_files()
            .values()
            .map(|content| content.len() as u64)
            .sum()
    }
}

/// 有效文件树：`files` 为空时回退到单文件 `content`。
#[must_use]
pub fn effective_files(
    files: &BTreeMap<String, String>,
    entry_path: &str,
    content: &str,
) -> BTreeMap<String, String> {
    if files.is_empty() {
        BTreeMap::from([(entry_path.to_owned(), content.to_owned())])
    } else {
        files.clone()
    }
}

/// 整棵树的内容地址：`sha256:<hex>`。
///
/// 定义（同步与测试共用，改它等于改"什么时候重写目录"的口径）：按路径排序，
/// 每个文件写成 `path\0<content>\n`，全部喂给一个 SHA-256。
#[must_use]
pub fn tree_hash(files: &BTreeMap<String, String>) -> String {
    let mut hasher = Sha256::new();
    for (path, content) in files {
        hasher.update(path.as_bytes());
        hasher.update([0u8]);
        hasher.update(content.as_bytes());
        hasher.update(b"\n");
    }
    // sha2 0.11 的 `finalize()` 返回 hybrid-array 的 `Array`，不实现 `LowerHex`。
    format!("sha256:{}", roostbot_core::hash::to_hex(&hasher.finalize()))
}

/// 创建技能。`id` 由存储生成（UUIDv7）。
///
/// 用 [`NewSkill::new`] + builder，而不是让每个调用方把 12 个字段写一遍：
/// 插件 fan-out、路由、测试都建同一种东西，字段一多，位置参数就开始出错。
#[derive(Debug, Clone)]
pub struct NewSkill {
    pub user_id: String,
    pub workspace_id: Option<WorkspaceId>,
    pub name: String,
    pub description: Option<String>,
    /// 单文件兼容字段；多文件时调用方填**条目文件**的正文。
    pub content: String,
    /// 空 = 单文件（`content` 是全部内容）；非空 = 整棵目录。
    pub files: BTreeMap<String, String>,
    pub entry_path: String,
    pub command: Option<String>,
    pub allowed_tools: Vec<String>,
    pub confirmed: bool,
    /// `None` = 用户自己建的；`Some` = 插件 fan-out（写 provenance）。
    pub source_plugin: Option<String>,
}

impl NewSkill {
    #[must_use]
    pub fn new(
        user_id: impl Into<String>,
        workspace_id: Option<WorkspaceId>,
        name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            user_id: user_id.into(),
            workspace_id,
            name: name.into(),
            description: None,
            content: content.into(),
            files: BTreeMap::new(),
            entry_path: DEFAULT_ENTRY_PATH.to_owned(),
            command: None,
            allowed_tools: Vec::new(),
            confirmed: true,
            source_plugin: None,
        }
    }

    #[must_use]
    pub fn with_description(mut self, description: Option<String>) -> Self {
        self.description = description;
        self
    }

    #[must_use]
    pub fn with_files(mut self, files: BTreeMap<String, String>) -> Self {
        self.files = files;
        self
    }

    #[must_use]
    pub fn with_entry_path(mut self, entry_path: impl Into<String>) -> Self {
        self.entry_path = entry_path.into();
        self
    }

    #[must_use]
    pub fn with_command(mut self, command: Option<String>) -> Self {
        self.command = command;
        self
    }

    #[must_use]
    pub fn with_allowed_tools(mut self, allowed_tools: Vec<String>) -> Self {
        self.allowed_tools = allowed_tools;
        self
    }

    #[must_use]
    pub const fn with_confirmed(mut self, confirmed: bool) -> Self {
        self.confirmed = confirmed;
        self
    }

    #[must_use]
    pub fn with_source_plugin(mut self, source_plugin: Option<String>) -> Self {
        self.source_plugin = source_plugin;
        self
    }

    /// 有效文件树（空 `files` → 一个条目文件）。
    #[must_use]
    pub fn effective_files(&self) -> BTreeMap<String, String> {
        effective_files(&self.files, &self.entry_path, &self.content)
    }

    /// `(content_hash, file_count)`，两条写路径（内存 / Postgres）共用。
    #[must_use]
    pub fn content_hash_and_count(&self) -> (String, u32) {
        let files = self.effective_files();
        let count = u32::try_from(files.len()).unwrap_or(u32::MAX);
        (tree_hash(&files), count)
    }
}

/// 部分更新。`None` = 该字段不动。
#[derive(Debug, Clone, Default)]
pub struct SkillPatch {
    /// 改名（同一作用域内，大小写不敏感唯一）。
    pub name: Option<String>,
    /// 双层 `Option`：外层"改不改"，内层"清空（None）还是改成某个值"。
    pub description: Option<Option<String>>,
    /// 单文件正文（旧路径）。与 [`Self::files`] 同时给时 `files` 胜。
    pub content: Option<String>,
    /// 整棵目录。给空 map = 退回单文件正文。
    pub files: Option<BTreeMap<String, String>>,
    pub entry_path: Option<String>,
    /// 双层 `Option`：`Some(None)` = 清空别名（回到用名字）。
    pub command: Option<Option<String>>,
    pub allowed_tools: Option<Vec<String>>,
    pub confirmed: Option<bool>,
    pub enabled: Option<bool>,
}

/// 技能存储错误。`Conflict` 覆盖两类唯一冲突：作用域内重名与斜杠命令重名。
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
    /// 列一个作用域的全部技能（按名字排序；含 `enabled = false` 的行——
    /// 物化要区分"停用"与"删除"，过滤交给调用方）。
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

    /// 改名 + 换作用域（`POST /skills/{name}/move`）。
    ///
    /// 目标作用域已有同名（大小写不敏感）→ [`SkillStoreError::Conflict`]；
    /// 数据库里这件事由 `replace_scope` 的 UPDATE 撞唯一索引表达，不靠先查再写。
    async fn move_scope(
        &self,
        user_id: &str,
        from: Option<WorkspaceId>,
        name: &str,
        to: Option<WorkspaceId>,
        new_name: Option<&str>,
    ) -> Result<SkillRecord, SkillStoreError>;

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

/// 在 `Name` 的更新之后重算 hash / file_count（两条写路径共用）。
#[must_use]
pub fn recompute_meta(
    files: &BTreeMap<String, String>,
    entry_path: &str,
    content: &str,
) -> (String, u32) {
    let files = effective_files(files, entry_path, content);
    let count = u32::try_from(files.len()).unwrap_or(u32::MAX);
    (tree_hash(&files), count)
}
