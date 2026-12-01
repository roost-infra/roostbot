//! 内存实现：契约测试与无数据库部署用。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use roostbot_core::WorkspaceId;

use super::{KnowledgeLink, KnowledgeNote, KnowledgeStore, KnowledgeVersion};
use crate::StoreError;

#[derive(Debug, Default)]
struct Index {
    notes: HashMap<WorkspaceId, Vec<KnowledgeNote>>,
    links: HashMap<WorkspaceId, Vec<KnowledgeLink>>,
    versions: HashMap<WorkspaceId, Vec<KnowledgeVersion>>,
}

#[derive(Debug, Default)]
pub struct MemoryKnowledgeStore {
    index: Mutex<Index>,
}

impl MemoryKnowledgeStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl KnowledgeStore for MemoryKnowledgeStore {
    async fn replace_workspace(
        &self,
        workspace_id: WorkspaceId,
        mut notes: Vec<KnowledgeNote>,
        mut links: Vec<KnowledgeLink>,
    ) -> Result<(), StoreError> {
        notes.sort_by(|left, right| left.path.cmp(&right.path));
        sort_links(&mut links);
        let mut index = self.index.lock().expect("知识库索引锁未被毒化");
        index.notes.insert(workspace_id, notes);
        index.links.insert(workspace_id, links);
        Ok(())
    }

    async fn upsert_note(
        &self,
        workspace_id: WorkspaceId,
        note: KnowledgeNote,
        mut links: Vec<KnowledgeLink>,
    ) -> Result<(), StoreError> {
        sort_links(&mut links);
        let path = note.path.clone();
        let mut index = self.index.lock().expect("知识库索引锁未被毒化");
        let notes = index.notes.entry(workspace_id).or_default();
        if let Some(existing) = notes.iter_mut().find(|existing| existing.path == path) {
            *existing = note;
        } else {
            notes.push(note);
            notes.sort_by(|left, right| left.path.cmp(&right.path));
        }
        let all_links = index.links.entry(workspace_id).or_default();
        all_links.retain(|link| link.from_path != path);
        all_links.extend(links);
        sort_links(all_links);
        Ok(())
    }

    async fn delete_note(&self, workspace_id: WorkspaceId, path: &str) -> Result<(), StoreError> {
        let mut index = self.index.lock().expect("知识库索引锁未被毒化");
        if let Some(notes) = index.notes.get_mut(&workspace_id) {
            notes.retain(|note| note.path != path);
        }
        if let Some(links) = index.links.get_mut(&workspace_id) {
            // 只删出链（与 PG 的外键级联同口径）；入链留给反链查询 / 重建。
            links.retain(|link| link.from_path != path);
        }
        Ok(())
    }

    async fn note(
        &self,
        workspace_id: WorkspaceId,
        path: &str,
    ) -> Result<Option<KnowledgeNote>, StoreError> {
        let index = self.index.lock().expect("知识库索引锁未被毒化");
        Ok(index
            .notes
            .get(&workspace_id)
            .and_then(|notes| notes.iter().find(|note| note.path == path))
            .cloned())
    }

    async fn list_notes(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<KnowledgeNote>, StoreError> {
        let index = self.index.lock().expect("知识库索引锁未被毒化");
        Ok(index.notes.get(&workspace_id).cloned().unwrap_or_default())
    }

    async fn list_links(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<KnowledgeLink>, StoreError> {
        let index = self.index.lock().expect("知识库索引锁未被毒化");
        Ok(index.links.get(&workspace_id).cloned().unwrap_or_default())
    }

    async fn backlinks(
        &self,
        workspace_id: WorkspaceId,
        path: &str,
    ) -> Result<Vec<KnowledgeLink>, StoreError> {
        let index = self.index.lock().expect("知识库索引锁未被毒化");
        let mut links: Vec<KnowledgeLink> = index
            .links
            .get(&workspace_id)
            .map(|links| {
                links
                    .iter()
                    .filter(|link| link.to_path == path)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        sort_links(&mut links);
        Ok(links)
    }

    async fn record_version(
        &self,
        workspace_id: WorkspaceId,
        version: KnowledgeVersion,
    ) -> Result<(), StoreError> {
        let mut index = self.index.lock().expect("知识库索引锁未被毒化");
        let versions = index.versions.entry(workspace_id).or_default();
        let exists = versions.iter().any(|existing| {
            existing.path == version.path && existing.content_hash == version.content_hash
        });
        if !exists {
            versions.push(version);
        }
        Ok(())
    }

    async fn list_versions(
        &self,
        workspace_id: WorkspaceId,
        path: &str,
    ) -> Result<Vec<KnowledgeVersion>, StoreError> {
        let index = self.index.lock().expect("知识库索引锁未被毒化");
        let mut versions: Vec<KnowledgeVersion> = index
            .versions
            .get(&workspace_id)
            .map(|versions| {
                versions
                    .iter()
                    .filter(|version| version.path == path)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        sort_versions(&mut versions);
        Ok(versions)
    }

    async fn version(
        &self,
        workspace_id: WorkspaceId,
        path: &str,
        content_hash: &str,
    ) -> Result<Option<KnowledgeVersion>, StoreError> {
        let index = self.index.lock().expect("知识库索引锁未被毒化");
        Ok(index.versions.get(&workspace_id).and_then(|versions| {
            versions
                .iter()
                .find(|version| version.path == path && version.content_hash == content_hash)
                .cloned()
        }))
    }

    async fn copy_versions(
        &self,
        workspace_id: WorkspaceId,
        from: &str,
        to: &str,
    ) -> Result<(), StoreError> {
        let mut index = self.index.lock().expect("知识库索引锁未被毒化");
        let mut copied: Vec<KnowledgeVersion> = index
            .versions
            .get(&workspace_id)
            .map(|versions| {
                versions
                    .iter()
                    .filter(|version| version.path == from)
                    .cloned()
                    .map(|mut version| {
                        to.clone_into(&mut version.path);
                        version
                    })
                    .collect()
            })
            .unwrap_or_default();
        let versions = index.versions.entry(workspace_id).or_default();
        copied.retain(|candidate| {
            !versions.iter().any(|existing| {
                existing.path == candidate.path && existing.content_hash == candidate.content_hash
            })
        });
        versions.extend(copied);
        Ok(())
    }
}

fn sort_versions(versions: &mut [KnowledgeVersion]) {
    versions.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| left.content_hash.cmp(&right.content_hash))
    });
}

fn sort_links(links: &mut [KnowledgeLink]) {
    links.sort_by(|left, right| {
        left.from_path
            .cmp(&right.from_path)
            .then_with(|| left.kind.cmp(&right.kind))
            .then_with(|| left.to_path.cmp(&right.to_path))
    });
}
