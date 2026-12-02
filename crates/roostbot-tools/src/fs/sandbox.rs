//! 沙箱文件系统：文件工具（`read_file` / `write_file` / `list_dir`）的远端后端。
//!
//! 为什么需要它：docker 把宿主工作区 bind mount 进容器，`LocalFs` 读写宿主目录
//! 与容器里看到的是同一份文件；**daytona 容器里没有宿主目录**（issue #32）。
//! 相对路径必须映射到沙箱内路径（`/home/workspace/<dir>/...`），再经
//! [`ExecServer`] 的 `read_file` / `write_file` / `list` 触达。
//!
//! 映射与 `run_command` 的 `cwd` 用**同一个函数**
//! （[`roostbot_exec::map_workspace_path`]）：宿主工作区根之下 → 沙箱工作区根
//! 之下；路径校验（绝对路径 / `..` / NUL）与 [`LocalFs`](super::LocalFs) 一致。
//!
//! 已知限制：回合结束**不做回传**（宿主目录看不到沙箱里的新文件），见
//! `docs/design/sandbox-providers.md` §9。

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use roostbot_agent::tool::ToolError;
use roostbot_exec::{ExecError, ExecRequest, ExecServer, map_workspace_path, sandbox_join};
use roostbot_policy::SandboxPolicy;

use super::{
    DirEntry, EntryKind, FileSystem, ListDirResult, MAX_LIST_ENTRIES, MAX_READ_BYTES,
    MAX_READ_LINES, MAX_SCAN_ENTRIES, NOISE_DIRS, ReadFileResult, RemoveOutcome,
};

/// 文件工具背后的远端工作区。
#[derive(Debug)]
pub struct SandboxFs {
    server: Arc<dyn ExecServer>,
    /// 控制面看得见的宿主工作区根。
    host_root: PathBuf,
    /// 这个工作区在沙箱里的根（`/home/workspace/<dir>`）。
    sandbox_root: String,
    /// 读写权限（与 `ExecServer::write_file` 的既有约定一致）。
    policy: SandboxPolicy,
}

impl SandboxFs {
    #[must_use]
    pub fn new(
        server: Arc<dyn ExecServer>,
        host_root: impl Into<PathBuf>,
        sandbox_root: impl Into<String>,
        policy: SandboxPolicy,
    ) -> Self {
        Self {
            server,
            host_root: host_root.into(),
            sandbox_root: sandbox_root.into(),
            policy,
        }
    }

    #[must_use]
    pub fn sandbox_root(&self) -> &str {
        &self.sandbox_root
    }

    #[must_use]
    pub fn host_root(&self) -> &Path {
        &self.host_root
    }

    /// 列目录的共用实现：`max_entries` 区分展示上限与扫描上限（见
    /// [`FileSystem::scan_dir`]）。
    async fn list_dir_capped(
        &self,
        rel: &str,
        depth: u32,
        max_entries: usize,
    ) -> Result<ListDirResult, ToolError> {
        let root = self.resolve(rel)?;
        let depth = depth.max(1);
        let mut entries = Vec::new();
        let mut truncated = false;
        // BFS：每层一次 `/files`，depth=1 只看当前目录。
        let mut queue = vec![(root, String::new(), depth)];
        while let Some((dir, prefix, remaining)) = queue.pop() {
            let children = self.server.list(&dir).await.map_err(exec_to_tool)?;
            for child in children {
                if entries.len() >= MAX_SCAN_ENTRIES {
                    truncated = true;
                    break;
                }
                let Some(name) = entry_name(&dir, &child.path) else {
                    continue;
                };
                if NOISE_DIRS.contains(&name.as_str()) {
                    continue;
                }
                let rel_path = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}/{name}")
                };
                entries.push(DirEntry {
                    path: rel_path.clone(),
                    kind: if child.is_dir {
                        EntryKind::Dir
                    } else {
                        EntryKind::File
                    },
                    size: if child.is_dir { 0 } else { child.size },
                });
                if child.is_dir && remaining > 1 {
                    queue.push((sandbox_join(&dir, &name), rel_path, remaining - 1));
                }
            }
        }
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        if entries.len() > max_entries {
            entries.truncate(max_entries);
            truncated = true;
        }
        Ok(ListDirResult { entries, truncated })
    }

    /// 相对路径 → 沙箱内绝对路径。
    ///
    /// 先走执行器的 `map_path`（远端 provider 覆盖它），再退回共享的纯函数映射；
    /// 两条路必须得到同一个结果（`cwd` 与文件工具用同一套口径）。
    fn resolve(&self, rel: &str) -> Result<String, ToolError> {
        if rel.is_empty()
            || rel.contains('\0')
            || super::looks_absolute(rel)
            || Path::new(rel).components().any(|component| {
                matches!(
                    component,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return Err(ToolError::InvalidArgs(format!("路径越界: {rel}")));
        }

        let host = self.host_root.join(rel);
        if let Some(mapped) = self.server.map_path(&host) {
            return Ok(mapped);
        }
        map_workspace_path(&self.host_root, &self.sandbox_root, &host)
            .ok_or_else(|| ToolError::InvalidArgs(format!("路径无法映射到沙箱工作区: {rel}")))
    }
}

fn exec_to_tool(err: ExecError) -> ToolError {
    match err {
        ExecError::Timeout(ms) => ToolError::Failed(format!("沙箱文件操作超时（{ms} ms）")),
        ExecError::Denied(reason) => ToolError::Refused(reason),
        ExecError::PathEscapes(reason) => ToolError::Refused(format!("路径越界: {reason}")),
        other => ToolError::Failed(format!("沙箱文件操作失败: {other}")),
    }
}

/// 从 `/files` 的返回里取相对当前目录的名字。
fn entry_name(dir: &str, visible: &str) -> Option<String> {
    let visible = visible.trim_end_matches('/');
    if let Some(rest) = visible.strip_prefix(dir.trim_end_matches('/')) {
        let rest = rest.trim_start_matches('/');
        if !rest.is_empty() {
            return Some(rest.to_owned());
        }
    }
    // 有的后端只回名字（不带目录）。
    if !visible.contains('/') {
        return Some(visible.to_owned());
    }
    visible.rsplit_once('/').map(|(_, name)| name.to_owned())
}

/// 一次读取的裁剪（与 [`LocalFs`](super::LocalFs) 的 offset / limit / 字节上限一致）。
fn slice_lines(raw: &str, offset: usize, limit: Option<usize>) -> ReadFileResult {
    let start = offset.max(1);
    let max_lines = limit.unwrap_or(MAX_READ_LINES).min(MAX_READ_LINES);
    let mut content = String::new();
    let mut total_lines = 0usize;
    let mut selected_lines = 0usize;
    let mut truncated = false;

    for line in raw.split_inclusive('\n') {
        total_lines += 1;
        if total_lines < start {
            continue;
        }
        if truncated || selected_lines >= max_lines {
            truncated = true;
            continue;
        }
        let room = MAX_READ_BYTES.saturating_sub(content.len());
        if line.len() > room {
            let mut cut = room.min(line.len());
            while cut > 0 && !line.is_char_boundary(cut) {
                cut -= 1;
            }
            content.push_str(&line[..cut]);
            truncated = true;
            selected_lines += 1;
            continue;
        }
        content.push_str(line);
        selected_lines += 1;
    }

    ReadFileResult {
        content,
        total_lines,
        truncated,
    }
}

#[async_trait]
impl FileSystem for SandboxFs {
    async fn read_file(
        &self,
        rel: &str,
        offset: usize,
        limit: Option<usize>,
    ) -> Result<ReadFileResult, ToolError> {
        let path = self.resolve(rel)?;
        let raw = self
            .server
            .read_file(&path, &self.policy)
            .await
            .map_err(exec_to_tool)?;
        Ok(slice_lines(&raw, offset, limit))
    }

    async fn write_file(
        &self,
        rel: &str,
        content: &str,
        _create_dirs: bool,
    ) -> Result<(), ToolError> {
        if content.len() > super::MAX_WRITE_BYTES {
            return Err(ToolError::InvalidArgs(format!(
                "内容超过 1 MiB 上限（{} 字节）",
                content.len()
            )));
        }
        // 平台技能在宿主清单里：沙箱写与本地写同一条拒绝，不因路径映射绕过。
        if super::is_platform_skill_locked(&self.host_root, rel) {
            return Err(super::platform_skill_refused(rel));
        }
        let path = self.resolve(rel)?;
        self.server
            .write_file(&path, content, &self.policy)
            .await
            .map_err(exec_to_tool)
    }

    async fn read_whole_file(&self, rel: &str) -> Result<String, ToolError> {
        let path = self.resolve(rel)?;
        let raw = self
            .server
            .read_file(&path, &self.policy)
            .await
            .map_err(exec_to_tool)?;
        if raw.len() > super::MAX_WRITE_BYTES {
            return Err(ToolError::InvalidArgs(format!(
                "文件超过 1 MiB 上限，无法整份读取/编辑: {rel}"
            )));
        }
        if raw.contains('\0') {
            return Err(ToolError::InvalidArgs(format!(
                "二进制文件不支持文本编辑/搜索: {rel}"
            )));
        }
        Ok(raw)
    }

    async fn list_dir(&self, rel: &str, depth: u32) -> Result<ListDirResult, ToolError> {
        self.list_dir_capped(rel, depth, MAX_LIST_ENTRIES).await
    }

    async fn scan_dir(&self, rel: &str, depth: u32) -> Result<ListDirResult, ToolError> {
        self.list_dir_capped(rel, depth, MAX_SCAN_ENTRIES).await
    }

    async fn remove(&self, rel: &str) -> Result<RemoveOutcome, ToolError> {
        if super::is_platform_skill_locked(&self.host_root, rel) {
            return Err(super::platform_skill_refused(rel));
        }
        let path = self.resolve(rel)?;
        // 与服务端同一条规则：文件 `rm -f`，空目录 `rmdir`（非空目录必须由调用方
        // 显式确认；这里不做递归删除）。路径只作为 `$1` 传入，不拼进脚本。
        let request = ExecRequest {
            command: vec![
                "sh".to_owned(),
                "-c".to_owned(),
                "if [ -d \"$1\" ]; then rmdir -- \"$1\"; else rm -f -- \"$1\"; fi".to_owned(),
                "roostbot".to_owned(),
                path,
            ],
            cwd: None,
            env: Vec::new(),
            timeout_ms: 30_000,
            policy: self.policy.clone(),
        };
        let result = self.server.exec(request).await.map_err(exec_to_tool)?;
        if result.exit_code != 0 {
            return Err(ToolError::Failed(format!(
                "删除 {rel} 失败（exit {}）: {}",
                result.exit_code,
                result.stdout.trim()
            )));
        }
        // 沙箱侧不额外 stat：调用方（HTTP 面）不经过这条实现。
        Ok(RemoveOutcome::File)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use roostbot_agent::Tool;
    use roostbot_core::{RunId, ThreadId};
    use serde_json::json;

    use super::*;
    use crate::fs::{EditFile, Grep, ReadFile, WriteFile};

    /// 记录收到的沙箱路径并回放固定结果的执行器。
    #[derive(Debug, Default)]
    struct FakeSandbox {
        reads: Mutex<Vec<String>>,
        writes: Mutex<Vec<(String, String)>>,
        lists: Mutex<Vec<String>>,
        listing: Mutex<Vec<roostbot_exec::FileInfo>>,
    }

    #[async_trait]
    impl ExecServer for FakeSandbox {
        async fn read_file(
            &self,
            path: &str,
            _policy: &SandboxPolicy,
        ) -> Result<String, ExecError> {
            self.reads.lock().unwrap().push(path.to_owned());
            Ok("line 1\nline 2\n".to_owned())
        }

        async fn write_file(
            &self,
            path: &str,
            contents: &str,
            _policy: &SandboxPolicy,
        ) -> Result<(), ExecError> {
            self.writes
                .lock()
                .unwrap()
                .push((path.to_owned(), contents.to_owned()));
            Ok(())
        }

        async fn list(&self, path: &str) -> Result<Vec<roostbot_exec::FileInfo>, ExecError> {
            self.lists.lock().unwrap().push(path.to_owned());
            Ok(self.listing.lock().unwrap().clone())
        }

        async fn exec(
            &self,
            _request: ExecRequest,
        ) -> Result<roostbot_exec::ExecResult, ExecError> {
            Err(ExecError::Unavailable("测试不执行命令".to_owned()))
        }
    }

    fn policy() -> SandboxPolicy {
        SandboxPolicy::WorkspaceWrite {
            writable_roots: vec!["/home/workspace/ws".to_owned()],
            network_access: false,
            excluded: Vec::new(),
        }
    }

    fn fs(server: Arc<FakeSandbox>) -> Arc<dyn FileSystem> {
        Arc::new(SandboxFs::new(
            server,
            "/host/workspaces/user/ws",
            "/home/workspace/ws",
            policy(),
        ))
    }

    fn ctx() -> roostbot_agent::tool::ToolCtx {
        roostbot_agent::tool::ToolCtx {
            thread_id: ThreadId::now(),
            run_id: RunId::now(),
            call_id: "call-1".to_owned(),
            turn_id: None,
            preapproved: false,
        }
    }

    /// `write_file report.md` → 沙箱路径，不是宿主路径。
    #[tokio::test]
    async fn write_file_maps_the_host_root_to_the_sandbox_root() {
        let fake = Arc::new(FakeSandbox::default());
        let tool = WriteFile::new(fs(Arc::clone(&fake)));
        tool.call(&ctx(), json!({"path": "report.md", "content": "hi"}))
            .await
            .unwrap();
        assert_eq!(
            *fake.writes.lock().unwrap(),
            vec![("/home/workspace/ws/report.md".to_owned(), "hi".to_owned())]
        );
    }

    #[tokio::test]
    async fn read_file_and_list_dir_use_the_same_mapping() {
        let fake = Arc::new(FakeSandbox::default());
        *fake.listing.lock().unwrap() = vec![
            roostbot_exec::FileInfo {
                path: "/home/workspace/ws/report.md".to_owned(),
                size: 12,
                is_dir: false,
            },
            roostbot_exec::FileInfo {
                path: "/home/workspace/ws/src".to_owned(),
                size: 0,
                is_dir: true,
            },
            roostbot_exec::FileInfo {
                path: "/home/workspace/ws/node_modules".to_owned(),
                size: 0,
                is_dir: true,
            },
        ];
        let fs = fs(Arc::clone(&fake));

        let output = ReadFile::new(Arc::clone(&fs))
            .call(&ctx(), json!({"path": "report.md"}))
            .await
            .unwrap();
        assert!(output.content.contains("line 1"));
        assert_eq!(
            *fake.reads.lock().unwrap(),
            vec!["/home/workspace/ws/report.md".to_owned()]
        );

        let listed = fs.list_dir(".", 1).await.unwrap();
        let names: Vec<&str> = listed.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(names, vec!["report.md", "src"], "跳过 node_modules");
    }

    #[tokio::test]
    async fn absolute_and_parent_paths_are_refused_before_the_server() {
        let fake = Arc::new(FakeSandbox::default());
        let fs = fs(Arc::clone(&fake));
        for rel in ["/etc/passwd", "../outside"] {
            let err = fs.read_file(rel, 1, None).await.unwrap_err();
            assert!(matches!(err, ToolError::InvalidArgs(_)), "{rel}: {err:?}");
        }
        assert!(fake.reads.lock().unwrap().is_empty());
    }

    /// `edit_file` 也走同一套映射：读 `/home/workspace/ws/...`，写回同一个路径。
    #[tokio::test]
    async fn edit_file_maps_the_path_and_writes_back() {
        let fake = Arc::new(FakeSandbox::default());
        let tool = EditFile::new(fs(Arc::clone(&fake)));

        let output = tool
            .call(
                &ctx(),
                json!({"path": "report.md", "old_string": "line 1", "new_string": "LINE 1"}),
            )
            .await
            .unwrap();
        assert!(output.content.contains("已替换 1 处"), "{}", output.content);
        assert_eq!(
            *fake.reads.lock().unwrap(),
            vec!["/home/workspace/ws/report.md".to_owned()]
        );
        assert_eq!(
            *fake.writes.lock().unwrap(),
            vec![(
                "/home/workspace/ws/report.md".to_owned(),
                "LINE 1\nline 2\n".to_owned()
            )]
        );
    }

    /// `grep` 用同一套 list/read 映射，返回的是相对工作区根的 `path:line`。
    #[tokio::test]
    async fn grep_maps_paths_and_reports_file_lines() {
        let fake = Arc::new(FakeSandbox::default());
        *fake.listing.lock().unwrap() = vec![roostbot_exec::FileInfo {
            path: "/home/workspace/ws/report.md".to_owned(),
            size: 12,
            is_dir: false,
        }];
        let tool = Grep::new(fs(Arc::clone(&fake)));

        let output = tool.call(&ctx(), json!({"pattern": "line"})).await.unwrap();
        assert_eq!(output.content, "report.md:1: line 1\nreport.md:2: line 2");
        assert_eq!(
            *fake.reads.lock().unwrap(),
            vec!["/home/workspace/ws/report.md".to_owned()]
        );
    }

    #[tokio::test]
    async fn edit_and_grep_refuse_bad_paths_before_the_server() {
        let fake = Arc::new(FakeSandbox::default());
        let fs = fs(Arc::clone(&fake));

        let edit = fs
            .edit_file("../outside", "a", "b", false)
            .await
            .unwrap_err();
        assert!(matches!(edit, ToolError::InvalidArgs(_)), "{edit:?}");
        let grep = fs.grep("/etc", "a", None).await.unwrap_err();
        assert!(matches!(grep, ToolError::InvalidArgs(_)), "{grep:?}");
        assert!(fake.reads.lock().unwrap().is_empty());
        assert!(fake.writes.lock().unwrap().is_empty());
    }
}
