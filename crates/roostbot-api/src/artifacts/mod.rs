//! 制品发布的"文件侧"：读取来源、快照收集、分享码。
//!
//! 这一层**不碰 HTTP 状态码**（错误类型见 [`SnapshotError`]），
//! 路由层只负责把错误翻译成 `ApiError`。

pub mod blobs;
pub mod share;
pub mod source;

pub use blobs::{
    ARTIFACTS_DIR_ENV, ArtifactBlobError, ArtifactBlobs, DEFAULT_ARTIFACTS_DIR, DirArtifactBlobs,
    FakeBlobs, SnapshotFile,
};
pub use share::{SHARE_CODE_LEN, generate_share_code, is_share_code};
pub use source::{
    ArtifactSource, ArtifactSourceError, DEFAULT_WORKSPACES_DIR, DirWorkspaceSource, FakeSource,
    WORKSPACES_DIR_ENV,
};

use sha2::{Digest, Sha256};
use uuid::Uuid;

/// 目录制品的单文件数上限。
pub const MAX_DIRECTORY_FILES: usize = 200;
/// 目录制品的总量上限（50 MiB）。
pub const MAX_DIRECTORY_BYTES: u64 = 50 * 1024 * 1024;

/// 一次发布要写进快照的内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    /// 快照里的入口文件（文件制品是文件名，目录制品优先 `index.md`/`index.html`）。
    pub entry_path: String,
    /// 相对快照根的文件列表。
    pub files: Vec<SnapshotFile>,
    pub byte_len: i64,
    pub sha256: String,
}

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("来源读取失败")]
    Source(#[from] ArtifactSourceError),
    #[error("目录文件数超过 {MAX_DIRECTORY_FILES}")]
    TooManyFiles,
    #[error("目录总量超过 {MAX_DIRECTORY_BYTES} 字节")]
    TooManyBytes,
    #[error("目录为空")]
    EmptyDirectory,
}

impl SnapshotError {
    /// 契约 §4 的 `reason`（只有 too_many_* 会出现在 400 里）。
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::TooManyFiles => "too_many_files",
            Self::TooManyBytes => "too_many_bytes",
            _ => "invalid_path",
        }
    }
}

/// 把工作区路径的内容收集成快照。
///
/// 判定"文件还是目录"的方式：先 `read`；来源返回 [`ArtifactSourceError::IsDirectory`]
/// 就切到目录分支。这样 trait 只有 read/list 两个方法，不需要额外 stat。
pub async fn collect_snapshot(
    source: &dyn ArtifactSource,
    workspace_id: Uuid,
    path: &str,
) -> Result<Snapshot, SnapshotError> {
    match source.read(workspace_id, path).await {
        Ok(bytes) => Ok(file_snapshot(path, bytes)),
        Err(ArtifactSourceError::IsDirectory(_)) => {
            directory_snapshot(source, workspace_id, path).await
        }
        Err(err) => Err(SnapshotError::Source(err)),
    }
}

fn file_snapshot(path: &str, bytes: Vec<u8>) -> Snapshot {
    let name = path.rsplit('/').next().unwrap_or(path).to_owned();
    let sha256 = sha256_of(&[(&name, bytes.as_slice())]);
    let byte_len = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
    Snapshot {
        entry_path: name.clone(),
        files: vec![(name, bytes)],
        byte_len,
        sha256,
    }
}

async fn directory_snapshot(
    source: &dyn ArtifactSource,
    workspace_id: Uuid,
    path: &str,
) -> Result<Snapshot, SnapshotError> {
    let mut entries = source.list(workspace_id, path).await?;
    entries.sort();
    if entries.len() > MAX_DIRECTORY_FILES {
        return Err(SnapshotError::TooManyFiles);
    }
    if entries.is_empty() {
        return Err(SnapshotError::EmptyDirectory);
    }

    let mut files = Vec::with_capacity(entries.len());
    let mut total: u64 = 0;
    for rel in entries {
        let full = format!("{}/{}", path.trim_end_matches('/'), rel);
        let bytes = source.read(workspace_id, &full).await?;
        total = total.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        if total > MAX_DIRECTORY_BYTES {
            return Err(SnapshotError::TooManyBytes);
        }
        files.push((rel, bytes));
    }

    let entry_path = files
        .iter()
        .find(|(rel, _)| rel == "index.md")
        .or_else(|| files.iter().find(|(rel, _)| rel == "index.html"))
        .map_or_else(|| files[0].0.clone(), |(rel, _)| rel.clone());
    let by_name: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(rel, bytes)| (rel.as_str(), bytes.as_slice()))
        .collect();
    Ok(Snapshot {
        entry_path,
        // 目录制品的字节量是**所有文件之和**，不是入口文件。
        byte_len: i64::try_from(total).unwrap_or(i64::MAX),
        sha256: sha256_of(&by_name),
        files,
    })
}

const HEX: &[u8; 16] = b"0123456789abcdef";

/// 目录制品的哈希包含文件名：只按内容拼接会让"改名"变成无变化。
fn sha256_of(files: &[(&str, &[u8])]) -> String {
    let mut hasher = Sha256::new();
    for (rel, bytes) in files {
        hasher.update(rel.as_bytes());
        hasher.update([0]);
        hasher.update(bytes);
        hasher.update([0]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_codes_avoid_ambiguous_characters() {
        for _ in 0..100 {
            let code = generate_share_code();
            assert_eq!(code.len(), SHARE_CODE_LEN);
            assert!(is_share_code(&code), "生成了非法分享码: {code}");
            assert!(
                !code.chars().any(|ch| matches!(ch, '0' | 'O' | '1' | 'I')),
                "分享码不能含易混淆字符: {code}"
            );
        }
    }

    #[test]
    fn directory_hash_includes_file_names() {
        let a = sha256_of(&[("a.md", b"x")]);
        let b = sha256_of(&[("b.md", b"x")]);
        assert_ne!(a, b);
        assert_eq!(sha256_of(&[("a.md", b"x")]), a);
    }
}
