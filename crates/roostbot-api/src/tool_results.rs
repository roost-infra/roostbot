//! 大结果落盘（issue #189）：把超阈值的一次工具结果写进工作区，只把
//! **预览 + 路径 + 行数**留在上下文里。
//!
//! 为什么落在这里而不是 `roostbot-agent`：只有装配方知道工作区宿主根目录，
//! 引擎拿不到（也不该拿到）路径。`roostbot-agent` 只定义
//! [`roostbot_agent::hygiene::LargeResultEvictor`] 这个注入点。
//!
//! 落盘约定与 `.roostbot/mcp-results` 完全一致（同一台机器上的两份临时文件，
//! 权限 / 原子性 / 失败口径不该有两套）：
//! - 目录 `0700`、文件 `0600`、`create_new`（不覆盖同名的旧结果）；
//! - 相对路径回给模型（模型没有宿主路径的概念，`read_file` 只认工作区相对路径）；
//! - **写失败不失败工具调用**：返回 `None`，引擎原样把结果留在上下文里。
//!
//! 模型取回：`read_file` 分段读该路径，或 `grep` 在该路径里检索
//! （逐出提示里也这么写，两处必须一致）。

use std::path::{Path, PathBuf};

use roostbot_agent::hygiene::{LargeResultEvictor, SpilledResult};

/// 落盘目录（相对工作区根；`read_file` 能读到）。
pub const TOOL_RESULTS_RELPATH: &str = ".roostbot/tool-results";

/// 把工具结果写进 `<workspace>/.roostbot/tool-results/`。
#[derive(Debug, Clone)]
pub struct WorkspaceResultEvictor {
    root: PathBuf,
}

impl WorkspaceResultEvictor {
    /// `root` = 工作区宿主根目录（`sandbox::workspace_host_root`）。
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl LargeResultEvictor for WorkspaceResultEvictor {
    fn spill(&self, call_id: &str, tool: &str, content: &str) -> Option<SpilledResult> {
        let dir = self.root.join(TOOL_RESULTS_RELPATH);
        // 文件名沿用工具名 + 那次调用的 id：出问题时能一眼看出它是谁的结果。
        let stem = format!("{}-{}", sanitize(tool), sanitize(call_id));
        let name = match write_result_file(&dir, &stem, content) {
            Ok(name) => name,
            Err(err) => {
                // 与 mcp_direct 同口径：落盘失败只是"没有逐出"，不是工具失败。
                tracing::warn!(tool, call_id, error = %err, "工具大结果落盘失败，保留原结果");
                return None;
            }
        };
        Some(SpilledResult {
            path: format!("{TOOL_RESULTS_RELPATH}/{name}"),
            bytes: content.len(),
            lines: content.lines().count(),
        })
    }
}

/// 写一个结果文件，返回文件名。目录 `0700`、文件 `0600`、不覆盖已有文件。
fn write_result_file(dir: &Path, stem: &str, content: &str) -> std::io::Result<String> {
    use std::io::Write as _;

    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }

    // 同一次调用重复逐出（不会发生）或 call_id 跨回合撞车时，加一段随机后缀
    // 而不是覆盖：覆盖会让上一份"已经被引用过"的路径悄悄变成另一个结果。
    for attempt in 0..4 {
        let name = if attempt == 0 {
            format!("{stem}.txt")
        } else {
            format!("{stem}-{}.txt", uuid::Uuid::now_v7().simple())
        };
        let path = dir.join(&name);
        let opened = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path);
        let mut file = match opened {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(content.as_bytes())?;
        file.flush()?;
        return Ok(name);
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "同名结果文件已存在且无法生成唯一名字",
    ))
}

/// 文件名里只留 `[A-Za-z0-9._-]`：工具名与 call id 都来自模型，不能直接拼路径。
fn sanitize(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.').to_owned();
    if trimmed.is_empty() {
        "call".to_owned()
    } else {
        trimmed.chars().take(64).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spills_into_the_workspace_with_a_relative_path() {
        let dir = tempfile::tempdir().unwrap();
        let evictor = WorkspaceResultEvictor::new(dir.path());
        let content = "第一行\n第二行\n";
        let spilled = evictor
            .spill("call-1", "read_file", content)
            .expect("应落盘");

        assert_eq!(spilled.path, ".roostbot/tool-results/read_file-call-1.txt");
        assert_eq!(spilled.bytes, content.len());
        assert_eq!(spilled.lines, 2);

        // 相对路径真的能读回全文（模型就是这样取回的）。
        let full = dir.path().join(&spilled.path);
        assert_eq!(std::fs::read_to_string(full).unwrap(), content);
    }

    #[cfg(unix)]
    #[test]
    fn files_are_private() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let evictor = WorkspaceResultEvictor::new(dir.path());
        let spilled = evictor.spill("call-2", "grep", "x").unwrap();
        let path = dir.path().join(&spilled.path);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "结果文件必须是 0600");
        let dir_mode = std::fs::metadata(dir.path().join(TOOL_RESULTS_RELPATH))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "结果目录必须是 0700");
    }

    #[test]
    fn same_call_id_does_not_overwrite_the_previous_result() {
        let dir = tempfile::tempdir().unwrap();
        let evictor = WorkspaceResultEvictor::new(dir.path());
        let first = evictor.spill("call-3", "exec", "第一次").unwrap();
        let second = evictor.spill("call-3", "exec", "第二次").unwrap();
        assert_ne!(first.path, second.path);
        let read_first = std::fs::read_to_string(dir.path().join(&first.path)).unwrap();
        assert_eq!(read_first, "第一次");
        let read_second = std::fs::read_to_string(dir.path().join(&second.path)).unwrap();
        assert_eq!(read_second, "第二次");
    }

    #[test]
    fn model_supplied_names_cannot_escape_the_directory() {
        // 工具名与 call id 都来自模型：不能带路径分隔符，也不能是纯点。
        for raw in ["../../etc/passwd", "a/b", "..", "", "a b\u{0}c"] {
            let name = sanitize(raw);
            assert!(!name.contains('/'), "{raw} → {name}");
            assert!(!name.contains('\\'), "{raw} → {name}");
            assert!(!name.is_empty(), "{raw} → {name}");
            assert!(name.len() <= 64, "{raw} → {name}");
        }
        assert_eq!(sanitize(""), "call");
        assert_eq!(sanitize(".."), "call");
    }

    #[test]
    fn unwritable_root_returns_none_instead_of_failing() {
        // 一个不存在的父目录 + 只读路径：落盘失败必须是 `None`（不逐出）。
        let evictor = WorkspaceResultEvictor::new("/proc/definitely-not-writable");
        assert!(evictor.spill("call-4", "exec", "内容").is_none());
    }
}
