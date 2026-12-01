//! Postgres 实现：SQL 全在 `roostbot_db::KnowledgeRepo`，这里只做类型转换。

use async_trait::async_trait;
use roostbot_core::WorkspaceId;
use roostbot_db::{
    KnowledgeLinkRow, KnowledgeNoteRow, KnowledgeRepo, KnowledgeVersionRow, NewKnowledgeNoteRow,
    NewKnowledgeVersionRow,
};
use sqlx::PgPool;

use super::{KnowledgeLink, KnowledgeNote, KnowledgeStore, KnowledgeVersion};
use crate::StoreError;

#[derive(Debug, Clone)]
pub struct PgKnowledgeStore {
    pool: PgPool,
}

impl PgKnowledgeStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn unavailable(err: &sqlx::Error) -> StoreError {
    StoreError::Unavailable(err.to_string())
}

fn note(row: KnowledgeNoteRow) -> KnowledgeNote {
    KnowledgeNote {
        path: row.path,
        title: row.title,
        note_type: row.note_type,
        frontmatter: row.frontmatter,
        body: row.body,
        content_hash: row.content_hash,
        symbols: row.symbols,
        sectors: row.sectors,
        tags: row.tags,
        updated_at: row.updated_at,
    }
}

fn link(row: KnowledgeLinkRow) -> KnowledgeLink {
    KnowledgeLink {
        from_path: row.from_path,
        to_path: row.to_path,
        kind: row.kind,
    }
}

fn link_row(link: KnowledgeLink) -> KnowledgeLinkRow {
    KnowledgeLinkRow {
        from_path: link.from_path,
        to_path: link.to_path,
        kind: link.kind,
    }
}

fn version(row: KnowledgeVersionRow) -> KnowledgeVersion {
    KnowledgeVersion {
        path: row.path,
        content_hash: row.content_hash,
        body: row.body,
        frontmatter: row.frontmatter,
        created_at: row.created_at,
        actor: row.actor,
    }
}

#[async_trait]
impl KnowledgeStore for PgKnowledgeStore {
    async fn replace_workspace(
        &self,
        workspace_id: WorkspaceId,
        notes: Vec<KnowledgeNote>,
        links: Vec<KnowledgeLink>,
    ) -> Result<(), StoreError> {
        let notes: Vec<KnowledgeNoteRow> = notes.into_iter().map(note_row).collect();
        let rows: Vec<NewKnowledgeNoteRow<'_>> =
            notes.iter().map(KnowledgeNoteRow::new_row).collect();
        let links: Vec<KnowledgeLinkRow> = links.into_iter().map(link_row).collect();
        KnowledgeRepo::replace_workspace(&self.pool, workspace_id.as_uuid(), &rows, &links)
            .await
            .map_err(|err| unavailable(&err))
    }

    async fn upsert_note(
        &self,
        workspace_id: WorkspaceId,
        note: KnowledgeNote,
        links: Vec<KnowledgeLink>,
    ) -> Result<(), StoreError> {
        let note = note_row(note);
        let links: Vec<KnowledgeLinkRow> = links.into_iter().map(link_row).collect();
        KnowledgeRepo::upsert_note(&self.pool, workspace_id.as_uuid(), &note.new_row(), &links)
            .await
            .map_err(|err| unavailable(&err))
    }

    async fn delete_note(&self, workspace_id: WorkspaceId, path: &str) -> Result<(), StoreError> {
        KnowledgeRepo::delete_note(&self.pool, workspace_id.as_uuid(), path)
            .await
            .map_err(|err| unavailable(&err))
    }

    async fn note(
        &self,
        workspace_id: WorkspaceId,
        path: &str,
    ) -> Result<Option<KnowledgeNote>, StoreError> {
        KnowledgeRepo::note(&self.pool, workspace_id.as_uuid(), path)
            .await
            .map(|row| row.map(note))
            .map_err(|err| unavailable(&err))
    }

    async fn list_notes(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<KnowledgeNote>, StoreError> {
        KnowledgeRepo::list_notes(&self.pool, workspace_id.as_uuid())
            .await
            .map(|rows| rows.into_iter().map(note).collect())
            .map_err(|err| unavailable(&err))
    }

    async fn list_links(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<KnowledgeLink>, StoreError> {
        KnowledgeRepo::list_links(&self.pool, workspace_id.as_uuid())
            .await
            .map(|rows| rows.into_iter().map(link).collect())
            .map_err(|err| unavailable(&err))
    }

    async fn backlinks(
        &self,
        workspace_id: WorkspaceId,
        path: &str,
    ) -> Result<Vec<KnowledgeLink>, StoreError> {
        KnowledgeRepo::backlinks(&self.pool, workspace_id.as_uuid(), path)
            .await
            .map(|rows| rows.into_iter().map(link).collect())
            .map_err(|err| unavailable(&err))
    }

    async fn record_version(
        &self,
        workspace_id: WorkspaceId,
        version: KnowledgeVersion,
    ) -> Result<(), StoreError> {
        let row = NewKnowledgeVersionRow {
            path: &version.path,
            content_hash: &version.content_hash,
            body: &version.body,
            frontmatter: &version.frontmatter,
            created_at: version.created_at,
            actor: version.actor.as_deref(),
        };
        KnowledgeRepo::insert_version(&self.pool, workspace_id.as_uuid(), &row)
            .await
            .map_err(|err| unavailable(&err))
    }

    async fn list_versions(
        &self,
        workspace_id: WorkspaceId,
        path: &str,
    ) -> Result<Vec<KnowledgeVersion>, StoreError> {
        KnowledgeRepo::list_versions(&self.pool, workspace_id.as_uuid(), path)
            .await
            .map(|rows| rows.into_iter().map(version).collect())
            .map_err(|err| unavailable(&err))
    }

    async fn version(
        &self,
        workspace_id: WorkspaceId,
        path: &str,
        content_hash: &str,
    ) -> Result<Option<KnowledgeVersion>, StoreError> {
        KnowledgeRepo::version(&self.pool, workspace_id.as_uuid(), path, content_hash)
            .await
            .map(|row| row.map(version))
            .map_err(|err| unavailable(&err))
    }

    async fn copy_versions(
        &self,
        workspace_id: WorkspaceId,
        from: &str,
        to: &str,
    ) -> Result<(), StoreError> {
        KnowledgeRepo::copy_versions(&self.pool, workspace_id.as_uuid(), from, to)
            .await
            .map_err(|err| unavailable(&err))
    }
}

fn note_row(note: KnowledgeNote) -> KnowledgeNoteRow {
    KnowledgeNoteRow {
        path: note.path,
        title: note.title,
        note_type: note.note_type,
        frontmatter: note.frontmatter,
        body: note.body,
        content_hash: note.content_hash,
        symbols: note.symbols,
        sectors: note.sectors,
        tags: note.tags,
        updated_at: note.updated_at,
    }
}
