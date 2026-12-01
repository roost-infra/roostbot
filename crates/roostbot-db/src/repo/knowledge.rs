//! 知识库派生索引仓储（迁移 `0093_knowledge_index.sql`，ADR 0051；
//! P3 版本历史见 `0094_knowledge_note_versions.sql`，ADR 0052）。
//!
//! **文件是唯一真相**：这里的行全部由 `roostbot-api/src/routes/knowledge.rs`
//! 扫描 `knowledge/` 后写入，随时可以 `DELETE` 再重建。查询侧不把索引当事实，
//! 只在 backlinks / graph 这类「关系」查询上省一次全量扫描。
//!
//! 并发不变量在数据库里：
//! - `knowledge_notes` 主键 `(workspace_id, path)`：同一工作区同一路径只有一行，
//!   upsert 天然幂等；
//! - `knowledge_links` 主键含 `kind`：同一对笔记的 wikilink/symbol/sector 可以共存，
//!   重复插入幂等；
//! - 外键 `(workspace_id, from_path)` 级联删除：源笔记消失时出链不会留下无主行。

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

/// 一行索引笔记。
#[derive(Debug, Clone, FromRow)]
pub struct KnowledgeNoteRow {
    pub path: String,
    pub title: String,
    /// 数据库列名是 `type`（Rust 关键字，查询里统一别名成 `note_type`）。
    pub note_type: String,
    pub frontmatter: serde_json::Value,
    pub body: String,
    pub content_hash: String,
    pub symbols: Vec<String>,
    pub sectors: Vec<String>,
    pub tags: Vec<String>,
    pub updated_at: DateTime<Utc>,
}

/// 一条边。
#[derive(Debug, Clone, FromRow, PartialEq, Eq)]
pub struct KnowledgeLinkRow {
    pub from_path: String,
    pub to_path: String,
    pub kind: String,
}

/// 一个历史版本（#107 P3）。
#[derive(Debug, Clone, FromRow)]
pub struct KnowledgeVersionRow {
    pub path: String,
    pub content_hash: String,
    /// 整篇 markdown（含 frontmatter），恢复时原样写回。
    pub body: String,
    pub frontmatter: serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub actor: Option<String>,
}

/// 写入一个历史版本。
#[derive(Debug, Clone)]
pub struct NewKnowledgeVersionRow<'a> {
    pub path: &'a str,
    pub content_hash: &'a str,
    pub body: &'a str,
    pub frontmatter: &'a serde_json::Value,
    pub created_at: DateTime<Utc>,
    pub actor: Option<&'a str>,
}

/// 写入一行笔记（含 frontmatter / 元数据）。
#[derive(Debug, Clone)]
pub struct NewKnowledgeNoteRow<'a> {
    pub path: &'a str,
    pub title: &'a str,
    pub note_type: &'a str,
    pub frontmatter: &'a serde_json::Value,
    pub body: &'a str,
    pub content_hash: &'a str,
    pub symbols: &'a [String],
    pub sectors: &'a [String],
    pub tags: &'a [String],
    pub updated_at: DateTime<Utc>,
}

impl KnowledgeNoteRow {
    /// 转成 upsert 输入（整表替换时用）。
    #[must_use]
    pub fn new_row(&self) -> NewKnowledgeNoteRow<'_> {
        NewKnowledgeNoteRow {
            path: &self.path,
            title: &self.title,
            note_type: &self.note_type,
            frontmatter: &self.frontmatter,
            body: &self.body,
            content_hash: &self.content_hash,
            symbols: &self.symbols,
            sectors: &self.sectors,
            tags: &self.tags,
            updated_at: self.updated_at,
        }
    }
}

const NOTE_COLUMNS: &str = "path, title, type as note_type, frontmatter, body, content_hash, \
     symbols, sectors, tags, updated_at";

const VERSION_COLUMNS: &str = "path, content_hash, body, frontmatter, created_at, actor";

/// 知识库索引仓储。只做事实读写，HTTP 状态码与路径校验在 API 层。
#[derive(Debug, Clone, Default)]
pub struct KnowledgeRepo;

impl KnowledgeRepo {
    /// 用一份完整扫描结果替换工作区索引（`reconcile` / rename 后重建）。
    ///
    /// 单事务：先清 links 再清 notes（外键顺序无关，显式清理更直观），然后整批插入。
    /// 空扫描结果 = 清空该工作区索引，不报错。
    pub async fn replace_workspace(
        pool: &PgPool,
        workspace_id: Uuid,
        notes: &[NewKnowledgeNoteRow<'_>],
        links: &[KnowledgeLinkRow],
    ) -> Result<(), sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query("delete from knowledge_links where workspace_id = $1")
            .bind(workspace_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("delete from knowledge_notes where workspace_id = $1")
            .bind(workspace_id)
            .execute(&mut *tx)
            .await?;
        for note in notes {
            insert_note(&mut tx, workspace_id, note).await?;
        }
        insert_links(&mut tx, workspace_id, links).await?;
        tx.commit().await
    }

    /// upsert 一行笔记并替换它的出链。
    ///
    /// 同一事务里先删旧出链再插入新出链：避免“改了正文但索引里还留着旧 wikilink”。
    pub async fn upsert_note(
        pool: &PgPool,
        workspace_id: Uuid,
        note: &NewKnowledgeNoteRow<'_>,
        links: &[KnowledgeLinkRow],
    ) -> Result<(), sqlx::Error> {
        let mut tx = pool.begin().await?;
        insert_note(&mut tx, workspace_id, note).await?;
        sqlx::query("delete from knowledge_links where workspace_id = $1 and from_path = $2")
            .bind(workspace_id)
            .bind(note.path)
            .execute(&mut *tx)
            .await?;
        insert_links(&mut tx, workspace_id, links).await?;
        tx.commit().await
    }

    /// 删一行笔记。源笔记的出链由外键级联删除；指向它的入链保留（文件里的
    /// `[[...]]` 还在，下一次扫描会按实际情况重建）。
    pub async fn delete_note(
        pool: &PgPool,
        workspace_id: Uuid,
        path: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("delete from knowledge_notes where workspace_id = $1 and path = $2")
            .bind(workspace_id)
            .bind(path)
            .execute(pool)
            .await?;
        Ok(())
    }

    pub async fn note(
        pool: &PgPool,
        workspace_id: Uuid,
        path: &str,
    ) -> Result<Option<KnowledgeNoteRow>, sqlx::Error> {
        sqlx::query_as::<_, KnowledgeNoteRow>(&format!(
            "select {NOTE_COLUMNS} from knowledge_notes \
             where workspace_id = $1 and path = $2"
        ))
        .bind(workspace_id)
        .bind(path)
        .fetch_optional(pool)
        .await
    }

    /// 整个工作区的索引（按 path 升序，结果稳定）。
    pub async fn list_notes(
        pool: &PgPool,
        workspace_id: Uuid,
    ) -> Result<Vec<KnowledgeNoteRow>, sqlx::Error> {
        sqlx::query_as::<_, KnowledgeNoteRow>(&format!(
            "select {NOTE_COLUMNS} from knowledge_notes \
             where workspace_id = $1 order by path asc"
        ))
        .bind(workspace_id)
        .fetch_all(pool)
        .await
    }

    /// 整个工作区的边（按 from_path, kind, to_path 升序）。
    pub async fn list_links(
        pool: &PgPool,
        workspace_id: Uuid,
    ) -> Result<Vec<KnowledgeLinkRow>, sqlx::Error> {
        sqlx::query_as::<_, KnowledgeLinkRow>(
            "select from_path, to_path, kind from knowledge_links \
             where workspace_id = $1 order by from_path asc, kind asc, to_path asc",
        )
        .bind(workspace_id)
        .fetch_all(pool)
        .await
    }

    /// 反链：指向 `path` 的边（图里的入边）。
    pub async fn backlinks(
        pool: &PgPool,
        workspace_id: Uuid,
        path: &str,
    ) -> Result<Vec<KnowledgeLinkRow>, sqlx::Error> {
        sqlx::query_as::<_, KnowledgeLinkRow>(
            "select from_path, to_path, kind from knowledge_links \
             where workspace_id = $1 and to_path = $2 \
             order by from_path asc, kind asc",
        )
        .bind(workspace_id)
        .bind(path)
        .fetch_all(pool)
        .await
    }

    /// 记一个版本。同一路径的同一份内容只存一次（重复保存幂等）。
    pub async fn insert_version(
        pool: &PgPool,
        workspace_id: Uuid,
        version: &NewKnowledgeVersionRow<'_>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into knowledge_note_versions \
               (workspace_id, path, content_hash, body, frontmatter, created_at, actor) \
             values ($1, $2, $3, $4, $5, $6, $7) \
             on conflict (workspace_id, path, content_hash) do nothing",
        )
        .bind(workspace_id)
        .bind(version.path)
        .bind(version.content_hash)
        .bind(version.body)
        .bind(version.frontmatter)
        .bind(version.created_at)
        .bind(version.actor)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 某篇笔记的历史版本（`created_at` 倒序，同一时间按 hash 稳定排序）。
    pub async fn list_versions(
        pool: &PgPool,
        workspace_id: Uuid,
        path: &str,
    ) -> Result<Vec<KnowledgeVersionRow>, sqlx::Error> {
        sqlx::query_as::<_, KnowledgeVersionRow>(&format!(
            "select {VERSION_COLUMNS} from knowledge_note_versions \
             where workspace_id = $1 and path = $2 \
             order by created_at desc, content_hash asc"
        ))
        .bind(workspace_id)
        .bind(path)
        .fetch_all(pool)
        .await
    }

    /// 取一个指定 hash 的历史版本。
    pub async fn version(
        pool: &PgPool,
        workspace_id: Uuid,
        path: &str,
        content_hash: &str,
    ) -> Result<Option<KnowledgeVersionRow>, sqlx::Error> {
        sqlx::query_as::<_, KnowledgeVersionRow>(&format!(
            "select {VERSION_COLUMNS} from knowledge_note_versions \
             where workspace_id = $1 and path = $2 and content_hash = $3"
        ))
        .bind(workspace_id)
        .bind(path)
        .bind(content_hash)
        .fetch_optional(pool)
        .await
    }

    /// 改名后把旧路径的历史复制到新路径（原有历史不删，仍可按旧路径查）。
    pub async fn copy_versions(
        pool: &PgPool,
        workspace_id: Uuid,
        from: &str,
        to: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into knowledge_note_versions \
               (workspace_id, path, content_hash, body, frontmatter, created_at, actor) \
             select workspace_id, $3, content_hash, body, frontmatter, created_at, actor \
             from knowledge_note_versions \
             where workspace_id = $1 and path = $2 \
             on conflict do nothing",
        )
        .bind(workspace_id)
        .bind(from)
        .bind(to)
        .execute(pool)
        .await?;
        Ok(())
    }
}

async fn insert_note(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    workspace_id: Uuid,
    note: &NewKnowledgeNoteRow<'_>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "insert into knowledge_notes \
           (workspace_id, path, title, type, frontmatter, body, content_hash, \
            symbols, sectors, tags, updated_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11) \
         on conflict (workspace_id, path) do update set \
           title = excluded.title, \
           type = excluded.type, \
           frontmatter = excluded.frontmatter, \
           body = excluded.body, \
           content_hash = excluded.content_hash, \
           symbols = excluded.symbols, \
           sectors = excluded.sectors, \
           tags = excluded.tags, \
           updated_at = excluded.updated_at",
    )
    .bind(workspace_id)
    .bind(note.path)
    .bind(note.title)
    .bind(note.note_type)
    .bind(note.frontmatter)
    .bind(note.body)
    .bind(note.content_hash)
    .bind(note.symbols)
    .bind(note.sectors)
    .bind(note.tags)
    .bind(note.updated_at)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn insert_links(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    workspace_id: Uuid,
    links: &[KnowledgeLinkRow],
) -> Result<(), sqlx::Error> {
    if links.is_empty() {
        return Ok(());
    }
    let from_paths: Vec<&str> = links.iter().map(|link| link.from_path.as_str()).collect();
    let to_paths: Vec<&str> = links.iter().map(|link| link.to_path.as_str()).collect();
    let kinds: Vec<&str> = links.iter().map(|link| link.kind.as_str()).collect();
    sqlx::query(
        "insert into knowledge_links (workspace_id, from_path, to_path, kind) \
         select $1, u.from_path, u.to_path, u.kind \
         from unnest($2::text[], $3::text[], $4::text[]) as u(from_path, to_path, kind) \
         on conflict do nothing",
    )
    .bind(workspace_id)
    .bind(from_paths)
    .bind(to_paths)
    .bind(kinds)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
