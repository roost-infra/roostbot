//! 工作区目录树的复制（`POST /workspaces/{id}/duplicate` 的文件侧）。
//!
//! 排除规则：`.agents/`（记忆不随工作区复制）与 `.git/`（仓库历史不是用户文件）。
//! 符号链接一律跳过：不跟随链接就不会把工作区外的文件复制进来。
//!
//! 上限在**复制过程中**判：即使源目录在扫描后被并发写大，也不会复制超过上限。

use std::path::Path;

/// 单次复制的文件数上限。
pub const MAX_COPY_FILES: u64 = 5_000;
/// 单次复制的总字节上限（200 MiB）。
pub const MAX_COPY_BYTES: u64 = 200 * 1024 * 1024;

/// 复制时跳过的目录名（任意深度）。
pub const EXCLUDED_DIRS: [&str; 2] = [".agents", ".git"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CopyStats {
    pub files: u64,
    pub bytes: u64,
}

#[derive(Debug)]
pub enum CopyError {
    /// 超过文件数/字节上限（409 `copy_too_large`）。
    TooLarge { files: u64, bytes: u64 },
    /// I/O 失败（500；消息只进日志，不出网）。
    Io(String),
}

/// 递归复制 `src` 到 `dst`（`dst` 会被创建）。
pub fn copy_workspace_tree(
    src: &Path,
    dst: &Path,
    max_files: u64,
    max_bytes: u64,
) -> Result<CopyStats, CopyError> {
    let mut stats = CopyStats::default();
    copy_dir(src, dst, max_files, max_bytes, &mut stats)?;
    Ok(stats)
}

fn copy_dir(
    src: &Path,
    dst: &Path,
    max_files: u64,
    max_bytes: u64,
    stats: &mut CopyStats,
) -> Result<(), CopyError> {
    std::fs::create_dir_all(dst).map_err(|err| io_error(&err))?;
    let read_dir = std::fs::read_dir(src).map_err(|err| io_error(&err))?;
    let mut entries: Vec<_> = read_dir.flatten().collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);

    for entry in entries {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let target = dst.join(name.as_ref());

        if file_type.is_dir() {
            if EXCLUDED_DIRS.contains(&name.as_ref()) {
                continue;
            }
            copy_dir(&entry.path(), &target, max_files, max_bytes, stats)?;
        } else if file_type.is_file() {
            let size = entry.metadata().map_or(0, |meta| meta.len());
            let files = stats.files.saturating_add(1);
            let bytes = stats.bytes.saturating_add(size);
            if files > max_files || bytes > max_bytes {
                return Err(CopyError::TooLarge { files, bytes });
            }
            std::fs::copy(entry.path(), &target).map_err(|err| io_error(&err))?;
            stats.files = files;
            stats.bytes = bytes;
        }
        // 符号链接与其它类型跳过：不把工作区外的内容复制进来。
    }
    Ok(())
}

fn io_error(err: &std::io::Error) -> CopyError {
    // 只保留 kind：路径可能含宿主绝对路径，不能进错误体/日志字段之外的响应。
    CopyError::Io(format!("{:?}", err.kind()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> tempfile::TempDir {
        tempfile::tempdir().expect("临时目录")
    }

    #[test]
    fn copies_files_and_skips_agents_and_git() {
        let src = tree();
        let dst = tree();
        std::fs::create_dir_all(src.path().join(".agents/user")).unwrap();
        std::fs::write(src.path().join(".agents/user/a.md"), b"memory").unwrap();
        std::fs::create_dir_all(src.path().join(".git")).unwrap();
        std::fs::write(src.path().join(".git/config"), b"git").unwrap();
        std::fs::create_dir_all(src.path().join("sub")).unwrap();
        std::fs::write(src.path().join("a.txt"), b"hello").unwrap();
        std::fs::write(src.path().join("sub/b.txt"), b"world!").unwrap();

        let stats = copy_workspace_tree(src.path(), dst.path(), MAX_COPY_FILES, MAX_COPY_BYTES)
            .expect("应复制成功");
        assert_eq!(stats.files, 2);
        assert_eq!(stats.bytes, 11);
        assert!(dst.path().join("a.txt").is_file());
        assert!(dst.path().join("sub/b.txt").is_file());
        assert!(!dst.path().join(".agents").exists());
        assert!(!dst.path().join(".git").exists());
    }

    #[test]
    fn too_many_files_is_reported_before_copying() {
        let src = tree();
        let dst = tree();
        for index in 0..3 {
            std::fs::write(src.path().join(format!("f{index}.txt")), b"x").unwrap();
        }
        let error = copy_workspace_tree(src.path(), dst.path(), 2, MAX_COPY_BYTES)
            .expect_err("超过文件数上限必须失败");
        assert!(matches!(error, CopyError::TooLarge { files: 3, .. }));
    }

    #[test]
    fn too_many_bytes_is_reported() {
        let src = tree();
        let dst = tree();
        std::fs::write(src.path().join("big.bin"), vec![0_u8; 10]).unwrap();
        let error = copy_workspace_tree(src.path(), dst.path(), MAX_COPY_FILES, 5)
            .expect_err("超过字节上限必须失败");
        assert!(matches!(error, CopyError::TooLarge { bytes: 10, .. }));
    }
}
