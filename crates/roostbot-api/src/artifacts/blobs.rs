//! 快照落盘。`publish` 把工作区内容复制到
//! `<ROOSTBOT_ARTIFACTS_DIR:-./data/artifacts>/<artifact_id>/<seq>/`。
//!
//! 与读取来源一样走 trait：生产是 [`DirArtifactBlobs`]，测试是 [`FakeBlobs`]。
//! 这样契约测试不需要写临时目录，也不会在仓库里留下 `data/artifacts`。

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use uuid::Uuid;

/// `ROOSTBOT_ARTIFACTS_DIR` 的默认值。
pub const ARTIFACTS_DIR_ENV: &str = "ROOSTBOT_ARTIFACTS_DIR";
pub const DEFAULT_ARTIFACTS_DIR: &str = "data/artifacts";

#[derive(Debug, thiserror::Error)]
pub enum ArtifactBlobError {
    #[error("快照路径非法: {0}")]
    InvalidPath(String),
    #[error("写入快照失败: {0}")]
    Io(String),
}

/// 一个版本的快照文件：**相对快照根**的路径 + 字节。
pub type SnapshotFile = (String, Vec<u8>);

#[async_trait]
pub trait ArtifactBlobs: Send + Sync + std::fmt::Debug {
    /// 写入一个版本的快照。调用方保证 `(artifact_id, seq)` 是新的。
    async fn write_version(
        &self,
        artifact_id: Uuid,
        seq: i32,
        files: &[SnapshotFile],
    ) -> Result<(), ArtifactBlobError>;
}

#[derive(Debug, Clone)]
pub struct DirArtifactBlobs {
    root: PathBuf,
}

impl DirArtifactBlobs {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[must_use]
    pub fn from_env() -> Self {
        let root = std::env::var(ARTIFACTS_DIR_ENV)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_ARTIFACTS_DIR.to_owned());
        Self::new(root)
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }
}

#[async_trait]
impl ArtifactBlobs for DirArtifactBlobs {
    async fn write_version(
        &self,
        artifact_id: Uuid,
        seq: i32,
        files: &[SnapshotFile],
    ) -> Result<(), ArtifactBlobError> {
        for (rel, _) in files {
            validate_rel(rel)?;
        }

        // 先写临时目录再整体 rename：中途失败不会留下半个版本。
        let artifact_dir = self.root.join(artifact_id.to_string());
        let target = artifact_dir.join(seq.to_string());
        let tmp = artifact_dir.join(format!(".{seq}-{}.tmp", Uuid::new_v4()));
        if tmp.exists() {
            std::fs::remove_dir_all(&tmp).map_err(|err| io_error(&tmp, &err))?;
        }
        std::fs::create_dir_all(&tmp).map_err(|err| io_error(&tmp, &err))?;

        for (rel, bytes) in files {
            let path = tmp.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|err| io_error(parent, &err))?;
            }
            std::fs::write(&path, bytes).map_err(|err| io_error(&path, &err))?;
        }

        if target.exists() {
            std::fs::remove_dir_all(&target).map_err(|err| io_error(&target, &err))?;
        }
        std::fs::rename(&tmp, &target).map_err(|err| io_error(&target, &err))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dir_blobs_write_snapshot_under_id_and_seq() {
        let root = tempfile::tempdir().expect("临时目录");
        let blobs = DirArtifactBlobs::new(root.path());
        let artifact_id = Uuid::now_v7();
        blobs
            .write_version(
                artifact_id,
                2,
                &[
                    ("index.md".to_owned(), b"# home".to_vec()),
                    ("img/a.png".to_owned(), b"PNG".to_vec()),
                ],
            )
            .await
            .unwrap();

        let dir = root.path().join(artifact_id.to_string()).join("2");
        assert_eq!(std::fs::read(dir.join("index.md")).unwrap(), b"# home");
        assert_eq!(std::fs::read(dir.join("img/a.png")).unwrap(), b"PNG");
    }

    #[tokio::test]
    async fn dir_blobs_reject_traversal_paths() {
        let root = tempfile::tempdir().expect("临时目录");
        let blobs = DirArtifactBlobs::new(root.path());
        let error = blobs
            .write_version(Uuid::now_v7(), 1, &[("../escape".to_owned(), vec![1])])
            .await;
        assert!(matches!(error, Err(ArtifactBlobError::InvalidPath(_))));
    }
}

fn validate_rel(rel: &str) -> Result<(), ArtifactBlobError> {
    if rel.is_empty()
        || rel.contains('\0')
        || rel.starts_with('/')
        || rel.starts_with('\\')
        || Path::new(rel)
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::RootDir))
    {
        return Err(ArtifactBlobError::InvalidPath(rel.to_owned()));
    }
    Ok(())
}

fn io_error(path: &Path, err: &std::io::Error) -> ArtifactBlobError {
    ArtifactBlobError::Io(format!("{}: {:?}", path.display(), err.kind()))
}

/// 测试用内存实现。`written` 便于断言快照确实落到了某个 seq。
#[derive(Debug, Default)]
pub struct FakeBlobs {
    versions: Mutex<HashMap<(Uuid, i32), Vec<SnapshotFile>>>,
}

impl FakeBlobs {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn written(&self, artifact_id: Uuid) -> Vec<i32> {
        let versions = self.versions.lock().expect("FakeBlobs 锁未被毒化");
        let mut seqs: Vec<i32> = versions
            .keys()
            .filter(|(id, _)| *id == artifact_id)
            .map(|(_, seq)| *seq)
            .collect();
        seqs.sort_unstable();
        seqs
    }

    #[must_use]
    pub fn files(&self, artifact_id: Uuid, seq: i32) -> Option<Vec<SnapshotFile>> {
        self.versions
            .lock()
            .expect("FakeBlobs 锁未被毒化")
            .get(&(artifact_id, seq))
            .cloned()
    }
}

#[async_trait]
impl ArtifactBlobs for FakeBlobs {
    async fn write_version(
        &self,
        artifact_id: Uuid,
        seq: i32,
        files: &[SnapshotFile],
    ) -> Result<(), ArtifactBlobError> {
        self.versions
            .lock()
            .expect("FakeBlobs 锁未被毒化")
            .insert((artifact_id, seq), files.to_vec());
        Ok(())
    }
}
