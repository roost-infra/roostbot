//! 知识库派生索引的存储中立接口（#107 P1，ADR 0051）。
//!
//! **文件是唯一真相，本模块只写派生索引。** API 层先成功写文件，再调用这里的
//! upsert / delete / replace；索引失败不回滚文件，下一次 `reconcile` 会按文件重建。
//!
//! 两套实现：
//! - [`MemoryKnowledgeStore`]：契约测试与无数据库部署；
//! - [`PgKnowledgeStore`]：SQL 全在 `roostbot_db::KnowledgeRepo`。
//!
//! 归属一律按 `workspace_id` 隔离：每个用户的 home 工作区都可以有
//! `entities/600519.md`，索引路径不是全局唯一的。

pub mod memory;
pub mod pg;

pub use memory::MemoryKnowledgeStore;
pub use pg::PgKnowledgeStore;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use roostbot_core::WorkspaceId;
use serde_json::Value;

use crate::StoreError;

/// 索引里的一篇笔记。
#[derive(Debug, Clone, PartialEq)]
pub struct KnowledgeNote {
    /// 相对 `knowledge/` 根目录，统一 `/` 分隔，通常带 `.md`。
    pub path: String,
    pub title: String,
    /// `entity | sector | concept | regime | causal_chain | daily | note`。
    pub note_type: String,
    /// 解析后的 frontmatter（没有 / 脏 YAML 时是 `{}` / `null`）。
    pub frontmatter: Value,
    /// frontmatter 围栏之后的正文（没有围栏时就是整篇）。
    pub body: String,
    /// 整篇内容的 sha256（十六进制）。
    pub content_hash: String,
    pub symbols: Vec<String>,
    pub sectors: Vec<String>,
    pub tags: Vec<String>,
    pub updated_at: DateTime<Utc>,
}

/// 索引里的一条边。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnowledgeLink {
    pub from_path: String,
    pub to_path: String,
    /// `wikilink | symbol | sector`。
    pub kind: String,
}

/// 笔记的一个历史版本（`#107 P3`）。
///
/// `body` 存**整篇 markdown（含 frontmatter）**，恢复时逐字节写回文件；
/// `frontmatter` 只用于列表展示，不参与恢复。
#[derive(Debug, Clone, PartialEq)]
pub struct KnowledgeVersion {
    pub path: String,
    /// 整篇内容的 sha256（十六进制），也是版本的稳定标识。
    pub content_hash: String,
    pub body: String,
    pub frontmatter: Value,
    pub created_at: DateTime<Utc>,
    /// 触发写入的主体（用户 id）；后台任务可为空。
    pub actor: Option<String>,
}

/// 知识库索引存储。
#[async_trait]
pub trait KnowledgeStore: Send + Sync + std::fmt::Debug {
    /// 用一次完整扫描替换工作区索引（reconcile / rename 后重建）。
    ///
    /// 空 `notes` = 清空该工作区索引，不报错。
    async fn replace_workspace(
        &self,
        workspace_id: WorkspaceId,
        notes: Vec<KnowledgeNote>,
        links: Vec<KnowledgeLink>,
    ) -> Result<(), StoreError>;

    /// upsert 一篇笔记并替换它的出链（入链由目标笔记的扫描结果维护）。
    async fn upsert_note(
        &self,
        workspace_id: WorkspaceId,
        note: KnowledgeNote,
        links: Vec<KnowledgeLink>,
    ) -> Result<(), StoreError>;

    /// 删除一篇笔记。指向它的入链保留（文件里的 `[[...]]` 仍在，下次扫描重建）。
    async fn delete_note(&self, workspace_id: WorkspaceId, path: &str) -> Result<(), StoreError>;

    async fn note(
        &self,
        workspace_id: WorkspaceId,
        path: &str,
    ) -> Result<Option<KnowledgeNote>, StoreError>;

    /// 工作区全部笔记（按 `path` 升序）。
    async fn list_notes(&self, workspace_id: WorkspaceId)
    -> Result<Vec<KnowledgeNote>, StoreError>;

    /// 工作区全部边（按 `from_path, kind, to_path` 升序）。
    async fn list_links(&self, workspace_id: WorkspaceId)
    -> Result<Vec<KnowledgeLink>, StoreError>;

    /// 指向 `path` 的边（反链）。
    async fn backlinks(
        &self,
        workspace_id: WorkspaceId,
        path: &str,
    ) -> Result<Vec<KnowledgeLink>, StoreError>;

    /// 记一个历史版本。同一路径的同一份内容只存一次（幂等）。
    async fn record_version(
        &self,
        workspace_id: WorkspaceId,
        version: KnowledgeVersion,
    ) -> Result<(), StoreError>;

    /// 某篇笔记的历史版本（`created_at` 倒序）。
    async fn list_versions(
        &self,
        workspace_id: WorkspaceId,
        path: &str,
    ) -> Result<Vec<KnowledgeVersion>, StoreError>;

    /// 取指定 hash 的历史版本。
    async fn version(
        &self,
        workspace_id: WorkspaceId,
        path: &str,
        content_hash: &str,
    ) -> Result<Option<KnowledgeVersion>, StoreError>;

    /// 改名后把旧路径的历史复制到新路径。
    async fn copy_versions(
        &self,
        workspace_id: WorkspaceId,
        from: &str,
        to: &str,
    ) -> Result<(), StoreError>;
}
