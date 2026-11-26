//! 记忆层：**磁盘上的目录树**，不是一个 KV 表。
//!
//! 选择理由见 `docs/design/memory.md` §4：记忆是文件系统的挂载点，模型用普通的
//! `read_file` / `write_file` 访问 `.agents/user/` 与 `.agents/workspace/`，
//! 不需要任何新工具；用户也能在文件浏览器里看到 agent 记住了什么。
//!
//! 两层目录：
//!
//! ```text
//! <data_dir>/memory/<user>/          ← .agents/user/（跨工作区，属于这个人）
//! <workspace root>/.agents/workspace/ ← .agents/workspace/（只属于这个工作区）
//! <data_dir>/memo/<user>/            ← memo（用户上传的资料；v1 不挂载、不做 PDF 抽取）
//! ```
//!
//! **这一层不持有身份**：trait 的每个方法都由调用方传入 `user_id`，实现不缓存、
//! 不记住"上次是谁"。身份绑定在 HTTP 请求里做一次（`CompositeFs` 每请求构造），
//! 这是批次 8 最容易出越权 bug 的地方（见 `docs/design/memory.md` §2 的警告）。

use std::path::{Path, PathBuf};

/// 记忆容量上限。
///
/// 契约（批次 8）：单条 **256 KiB**、user 层总计 **8 MiB**。工作区层用同一组数值
/// （规格只点名 user 层，但工作区层不设上限等于没有上限）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryLimits {
    pub max_entry_bytes: u64,
    pub max_total_bytes: u64,
}

impl Default for MemoryLimits {
    fn default() -> Self {
        Self {
            max_entry_bytes: 256 * 1024,
            max_total_bytes: 8 * 1024 * 1024,
        }
    }
}

/// 记忆后端。
///
/// v1 只有 [`DiskMemoryStore`]（本地磁盘）；将来换对象存储时换实现，并把
/// `CompositeFs` 的挂载后端从 `LocalFs` 换成新实现即可——HTTP 面不用动。
///
/// 返回的路径是**服务端决定**的绝对路径；用户 id 会被编码成安全的目录名
/// （token 里可能有 `/` 或 `..`，直接拼会目录穿越 / 串用户）。
pub trait MemoryStore: Send + Sync + std::fmt::Debug {
    #[must_use]
    fn limits(&self) -> MemoryLimits;

    /// 用户记忆根目录（跨工作区）。
    #[must_use]
    fn user_root(&self, user_id: &str) -> PathBuf;

    /// 工作区记忆根目录：跟着工作区目录走，删工作区元数据时文件不会跟着消失。
    #[must_use]
    fn workspace_root(&self, workspace_root: &Path) -> PathBuf;

    /// memo 根目录（用户上传的资料）。
    #[must_use]
    fn memo_root(&self, user_id: &str) -> PathBuf;
}

/// 本地磁盘实现：`<data_dir>/memory/<user>/`。
#[derive(Debug, Clone)]
pub struct DiskMemoryStore {
    data_dir: PathBuf,
    limits: MemoryLimits,
}

impl DiskMemoryStore {
    #[must_use]
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            limits: MemoryLimits::default(),
        }
    }

    /// 换一套容量上限（测试用小额度，避免真的写 8 MiB）。
    #[must_use]
    pub const fn with_limits(mut self, limits: MemoryLimits) -> Self {
        self.limits = limits;
        self
    }
}

impl MemoryStore for DiskMemoryStore {
    fn limits(&self) -> MemoryLimits {
        self.limits
    }

    fn user_root(&self, user_id: &str) -> PathBuf {
        self.data_dir.join("memory").join(safe_segment(user_id))
    }

    fn workspace_root(&self, workspace_root: &Path) -> PathBuf {
        workspace_root.join(".agents").join("workspace")
    }

    fn memo_root(&self, user_id: &str) -> PathBuf {
        self.data_dir.join("memo").join(safe_segment(user_id))
    }
}

/// 把用户 id 编码成一个**安全且无歧义**的目录名。
///
/// 只保留 `[A-Za-z0-9._-]`（够读），其余字节百分号转义（`%` 自己也被转义，
/// 所以编码是单射的——不会出现两个用户落到同一个目录）。`user-` 前缀保证
/// 结果永远不是 `.` / `..`；`/` 被转义，目录穿越无从谈起。
#[must_use]
pub fn safe_segment(user_id: &str) -> String {
    let mut out = String::with_capacity(user_id.len());
    for byte in user_id.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_') {
            out.push(char::from(byte));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0F)]));
        }
    }
    if out.is_empty() {
        out.push_str("%00");
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn default_limits_match_the_contract() {
        let limits = MemoryLimits::default();
        assert_eq!(limits.max_entry_bytes, 256 * 1024);
        assert_eq!(limits.max_total_bytes, 8 * 1024 * 1024);
    }

    #[test]
    fn roots_are_per_user_and_per_workspace() {
        let store = DiskMemoryStore::new("/data");
        assert_eq!(
            store.user_root("user-alice"),
            PathBuf::from("/data/memory/user-alice")
        );
        assert_eq!(
            store.workspace_root(Path::new("/data/workspaces/ws-1")),
            PathBuf::from("/data/workspaces/ws-1/.agents/workspace")
        );
        assert_eq!(
            store.memo_root("user-alice"),
            PathBuf::from("/data/memo/user-alice")
        );
        assert_ne!(
            store.user_root("user-alice"),
            store.user_root("user-bob"),
            "不同用户的记忆根必须不同"
        );
    }

    /// 目录穿越与撞名：`/`、`..`、`%` 都不能让两个用户落进同一个目录。
    #[test]
    fn user_segment_is_injective_and_traversal_free() {
        assert_eq!(safe_segment("user-alice"), "user-alice");
        for (left, right) in [
            ("user-a/b", "user-a_b"),
            ("user-../x", "user-..x"),
            ("user-%2F", "user-%252F"),
        ] {
            assert_ne!(safe_segment(left), safe_segment(right), "{left} vs {right}");
        }
        for raw in ["user-../../etc", "user-a/b", "user-..", "user-\u{0}"] {
            let segment = safe_segment(raw);
            assert!(!segment.contains('/'), "{raw} → {segment}");
            assert!(!segment.contains('\\'), "{raw} → {segment}");
            assert_ne!(segment, "..", "{raw} → {segment}");
        }
        assert!(
            !DiskMemoryStore::new("/data")
                .user_root("user-../../etc")
                .to_string_lossy()
                .contains("../")
        );
    }
}
