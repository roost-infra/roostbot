//! 本地磁盘实现：`<root>/<sha256 前两位>/<sha256>`。
//!
//! 分两级目录不是配额设计，只是避免一个目录里出现几万个文件
//! （ext4 / APFS 的单目录查找在大目录下会变慢）。前两位仍然是摘要的一部分，
//! 所以"同一摘要的路径"由摘要唯一决定，天然可复现。
//!
//! 写入是 **tmp + rename**：先写同目录下的隐藏临时文件，再 rename 到目标。
//! 同目录保证 rename 不跨文件系统（跨设备 rename 会退化成复制，不再原子）；
//! 进程在写一半时退出只会留下 `.tmp`，不会让 `get` 读到半份。

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use uuid::Uuid;

use super::{BlobError, BlobStore, validate_digest};

/// 本地内容寻址存储。`root` 由调用方给（生产是 `<data_dir>/blobs`）。
#[derive(Debug, Clone)]
pub struct LocalBlobStore {
    root: PathBuf,
}

impl LocalBlobStore {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 摘要对应的最终路径（**已校验**摘要形状；非法摘要返回 `None`）。
    ///
    /// 只在 crate 内与测试里用：路由不该拼 blob 路径——接 S3 后没有路径。
    #[must_use]
    pub fn path_for(&self, digest: &str) -> Option<PathBuf> {
        validate_digest(digest).ok()?;
        Some(self.root.join(&digest[..2]).join(digest))
    }

    fn io_error(err: &std::io::Error) -> BlobError {
        // 只保留 kind：路径可能含宿主绝对路径，不能进错误体。
        BlobError::Io(err.kind().to_string())
    }
}

#[async_trait]
impl BlobStore for LocalBlobStore {
    async fn put(&self, digest: &str, bytes: &[u8]) -> Result<(), BlobError> {
        validate_digest(digest)?;
        let target = self
            .path_for(digest)
            .ok_or_else(|| BlobError::InvalidDigest(digest.to_owned()))?;
        // 同摘要已存在：长度相同就直接成功。长度不同说明磁盘上是坏文件
        // （写一半的旧实现 / 被人改过），覆盖修复比"相信它"安全。
        if let Ok(metadata) = tokio::fs::metadata(&target).await
            && metadata.is_file()
            && metadata.len() == bytes.len() as u64
        {
            return Ok(());
        }

        let parent = target
            .parent()
            .ok_or_else(|| BlobError::Io("blob 路径没有父目录".to_owned()))?;
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|err| Self::io_error(&err))?;

        // 临时文件与目标同目录（rename 不跨设备），文件名带 uuid 防并发写撞名。
        let tmp = parent.join(format!(".{digest}.{}.tmp", Uuid::now_v7()));
        let write = async {
            tokio::fs::write(&tmp, bytes)
                .await
                .map_err(|err| Self::io_error(&err))?;
            tokio::fs::rename(&tmp, &target)
                .await
                .map_err(|err| Self::io_error(&err))
        }
        .await;
        if write.is_err() {
            // 清理失败也不能盖住原错误：残留的 `.tmp` 不影响正确性
            // （`get` 只读最终路径）。
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        write
    }

    async fn get(&self, digest: &str) -> Result<Option<Vec<u8>>, BlobError> {
        validate_digest(digest)?;
        let Some(path) = self.path_for(digest) else {
            return Err(BlobError::InvalidDigest(digest.to_owned()));
        };
        match tokio::fs::read(&path).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(Self::io_error(&err)),
        }
    }

    async fn has(&self, digest: &str) -> Result<bool, BlobError> {
        validate_digest(digest)?;
        let Some(path) = self.path_for(digest) else {
            return Err(BlobError::InvalidDigest(digest.to_owned()));
        };
        match tokio::fs::metadata(&path).await {
            Ok(metadata) => Ok(metadata.is_file()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(Self::io_error(&err)),
        }
    }

    async fn delete(&self, digest: &str) -> Result<(), BlobError> {
        validate_digest(digest)?;
        let Some(path) = self.path_for(digest) else {
            return Err(BlobError::InvalidDigest(digest.to_owned()));
        };
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(Self::io_error(&err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_core::hash::sha256_hex;

    fn temp_store() -> (tempfile::TempDir, LocalBlobStore) {
        let root = tempfile::tempdir().expect("临时目录");
        let store = LocalBlobStore::new(root.path());
        (root, store)
    }

    #[tokio::test]
    async fn put_get_roundtrip_uses_two_level_layout() {
        let (root, store) = temp_store();
        let bytes = b"hello workspace backup";
        let digest = sha256_hex(bytes);
        store.put(&digest, bytes).await.expect("应写入成功");

        assert_eq!(store.get(&digest).await.unwrap(), Some(bytes.to_vec()));
        assert!(store.has(&digest).await.unwrap());
        let expected = root.path().join(&digest[..2]).join(&digest);
        assert_eq!(std::fs::read(&expected).unwrap(), bytes);
    }

    #[tokio::test]
    async fn same_digest_is_stored_once() {
        let (root, store) = temp_store();
        let bytes = b"dedupe me";
        let digest = sha256_hex(bytes);
        store.put(&digest, bytes).await.unwrap();
        let first = std::fs::metadata(root.path().join(&digest[..2]).join(&digest))
            .unwrap()
            .modified()
            .unwrap();

        // 第二次写入不应重写文件（mtime 不变）。
        std::thread::sleep(std::time::Duration::from_millis(10));
        store.put(&digest, bytes).await.unwrap();
        let second = std::fs::metadata(root.path().join(&digest[..2]).join(&digest))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(first, second, "同摘要重复 put 不该重写");

        // 目录里只有一份文件，没有残留临时文件。
        let shard = root.path().join(&digest[..2]);
        let names: Vec<String> = std::fs::read_dir(&shard)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![digest.clone()], "只应有一个最终文件: {names:?}");
    }

    #[tokio::test]
    async fn missing_digest_is_not_an_error() {
        let (_, store) = temp_store();
        let digest = sha256_hex(b"never written");
        assert_eq!(store.get(&digest).await.unwrap(), None);
        assert!(!store.has(&digest).await.unwrap());
        store.delete(&digest).await.expect("删除不存在也应成功");
    }

    #[tokio::test]
    async fn rejects_non_canonical_digests() {
        let (_, store) = temp_store();
        for bad in ["", "abc", &"A".repeat(64), &"g".repeat(64), &"a".repeat(65)] {
            assert!(matches!(
                store.put(bad, b"x").await,
                Err(BlobError::InvalidDigest(_))
            ));
            assert!(matches!(
                store.get(bad).await,
                Err(BlobError::InvalidDigest(_))
            ));
        }
    }

    #[tokio::test]
    async fn delete_removes_the_blob() {
        let (_, store) = temp_store();
        let digest = sha256_hex(b"bye");
        store.put(&digest, b"bye").await.unwrap();
        store.delete(&digest).await.unwrap();
        assert!(!store.has(&digest).await.unwrap());
    }
}
