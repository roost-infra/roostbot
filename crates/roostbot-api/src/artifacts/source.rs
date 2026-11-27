//! 读取工作区文件。**故意用 trait**，把"工作区在哪"与"制品怎么发布"解耦：
//! workspaces 表在另一个批次，本批只需要一个能按 `(workspace_id, rel_path)`
//! 读字节的来源。
//!
//! 生产实现 [`DirWorkspaceSource`] 把工作区当成 `<root>/<workspace_id>/` 的目录；
//! 测试用 [`FakeSource`]（内存 map），所以 `cargo test` 不碰真实文件系统。

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use roostbot_core::WorkspaceId;
use roostbot_store::WorkspaceStore;
use uuid::Uuid;

/// `ROOSTBOT_WORKSPACES_DIR` 的默认值（与 `.env.example` 保持一致）。
pub const WORKSPACES_DIR_ENV: &str = "ROOSTBOT_WORKSPACES_DIR";
pub const DEFAULT_WORKSPACES_DIR: &str = "data/workspaces";

/// 递归列目录的硬上限：防止超大目录先把内存吃光。
const MAX_SCAN_ENTRIES: usize = 10_000;

#[derive(Debug, thiserror::Error)]
pub enum ArtifactSourceError {
    /// 路径越界/非法（`..`、绝对路径、NUL、符号链接逃逸）。
    #[error("路径非法: {0}")]
    InvalidPath(String),
    #[error("工作区文件不存在: {0}")]
    NotFound(String),
    /// 对目录调用 `read`；发布逻辑据此切到"目录制品"分支。
    #[error("路径是目录: {0}")]
    IsDirectory(String),
    #[error("读取工作区失败: {0}")]
    Io(String),
}

/// 工作区文件来源。
///
/// `list` 返回**相对于 `rel_dir`** 的文件路径（目录本身不返回），分隔符统一为 `/`，
/// 结果有序。目录制品会把每个文件按这个相对路径写进快照。
#[async_trait]
pub trait ArtifactSource: Send + Sync + std::fmt::Debug {
    async fn read(
        &self,
        workspace_id: Uuid,
        rel_path: &str,
    ) -> Result<Vec<u8>, ArtifactSourceError>;

    async fn list(
        &self,
        workspace_id: Uuid,
        rel_dir: &str,
    ) -> Result<Vec<String>, ArtifactSourceError>;
}

/// 目录实现：`<ROOSTBOT_WORKSPACES_DIR:-./data/workspaces>/<workspace_id>/<rel_path>`。
#[derive(Debug, Clone)]
pub struct DirWorkspaceSource {
    root: PathBuf,
}

impl DirWorkspaceSource {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    #[must_use]
    pub fn from_env() -> Self {
        let root = std::env::var(WORKSPACES_DIR_ENV)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_WORKSPACES_DIR.to_owned());
        Self::new(root)
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 工作区根目录解析。
    ///
    /// **批次 1（workspaces）合并后只改这一个函数**：把
    /// `<ROOSTBOT_WORKSPACES_DIR>/<workspace_id>` 换成
    /// `select root_path from workspaces where id = $1`（签名改成 async，
    /// 两个调用点已经 `await`，不需要动别处）。这也正是用 trait 而不是
    /// 直接拼路径的原因。
    fn root_for(&self, workspace_id: Uuid) -> PathBuf {
        self.root.join(workspace_id.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dir_source_reads_within_root_and_rejects_escapes() {
        let root = tempfile::tempdir().expect("临时目录");
        let workspace = Uuid::now_v7();
        let dir = root.path().join(workspace.to_string());
        std::fs::create_dir_all(dir.join("reports")).unwrap();
        std::fs::write(dir.join("reports/a.md"), b"hello").unwrap();

        let source = DirWorkspaceSource::new(root.path());
        assert_eq!(
            source.read(workspace, "reports/a.md").await.unwrap(),
            b"hello"
        );
        assert_eq!(
            source.list(workspace, "reports").await.unwrap(),
            vec!["a.md".to_owned()]
        );

        // 先拒绝，不碰文件系统：`..`、绝对路径、NUL 都不可接受。
        for bad in ["../secret", "/etc/passwd", "reports/../a.md", "a\0b"] {
            assert!(matches!(
                source.read(workspace, bad).await,
                Err(ArtifactSourceError::InvalidPath(_))
            ));
        }
    }

    #[tokio::test]
    async fn dir_source_lists_workspace_root_with_empty_rel_dir() {
        // 匿名公开面要列整棵文件树：空 `rel_dir` = 根目录（`read` 仍拒绝空路径）。
        let root = tempfile::tempdir().expect("临时目录");
        let workspace = Uuid::now_v7();
        let dir = root.path().join(workspace.to_string());
        std::fs::create_dir_all(dir.join("reports")).unwrap();
        std::fs::write(dir.join("README.md"), b"# readme").unwrap();
        std::fs::write(dir.join("reports/a.md"), b"# a").unwrap();

        let source = DirWorkspaceSource::new(root.path());
        assert_eq!(
            source.list(workspace, "").await.unwrap(),
            vec!["README.md".to_owned(), "reports/a.md".to_owned()]
        );
        assert!(matches!(
            source.read(workspace, "").await,
            Err(ArtifactSourceError::InvalidPath(_))
        ));
    }

    #[tokio::test]
    async fn fake_source_infers_directories_from_prefixes() {
        let source = FakeSource::new();
        let workspace = Uuid::now_v7();
        source.insert(workspace, "bundle/index.md", b"#".to_vec());
        source.insert(workspace, "bundle/a.txt", b"a".to_vec());

        assert!(matches!(
            source.read(workspace, "bundle").await,
            Err(ArtifactSourceError::IsDirectory(_))
        ));
        assert_eq!(
            source.list(workspace, "bundle").await.unwrap(),
            vec!["a.txt".to_owned(), "index.md".to_owned()]
        );
    }
}

/// 按 `workspaces` 表的 `owner_id` + `dir_name` 解析根目录的来源。
///
/// 与 `AppState::workspace_root` 用**同一个**计算式
/// （[`crate::state::workspace_root_in`]）：目录名是名字的规范化拼写、新行按
/// 用户隔离、旧行 `dir_name = id` 保持原路径。分成两个实现（这个与
/// [`DirWorkspaceSource`]）而不是拼字符串：拼一份路径就必须和 `AppState`
/// 逐字节一致，否则"从工作区路径发布"会读到另一个目录（批次 1b 的 2 条接口）。
#[derive(Clone)]
pub struct StoreWorkspaceSource {
    store: Arc<dyn WorkspaceStore>,
    data_dir: PathBuf,
}

impl std::fmt::Debug for StoreWorkspaceSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `dyn WorkspaceStore` 不保证 Debug 的稳定形状；这里只打印 data_dir。
        f.debug_struct("StoreWorkspaceSource")
            .field("data_dir", &self.data_dir)
            .finish_non_exhaustive()
    }
}

impl StoreWorkspaceSource {
    #[must_use]
    pub fn new(store: Arc<dyn WorkspaceStore>, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            store,
            data_dir: data_dir.into(),
        }
    }

    async fn root_for(&self, workspace_id: Uuid) -> Result<PathBuf, ArtifactSourceError> {
        let id = WorkspaceId::from_uuid(workspace_id);
        let workspace = self
            .store
            .get(id)
            .await
            .map_err(|err| ArtifactSourceError::Io(err.to_string()))?
            .ok_or_else(|| ArtifactSourceError::NotFound(workspace_id.to_string()))?;
        Ok(crate::state::workspace_root_in(
            &self.data_dir,
            workspace.id,
            &workspace.owner_id,
            &workspace.dir_name,
        ))
    }
}

#[async_trait]
impl ArtifactSource for StoreWorkspaceSource {
    async fn read(
        &self,
        workspace_id: Uuid,
        rel_path: &str,
    ) -> Result<Vec<u8>, ArtifactSourceError> {
        let root = self.root_for(workspace_id).await?;
        read_in(&root, rel_path)
    }

    async fn list(
        &self,
        workspace_id: Uuid,
        rel_dir: &str,
    ) -> Result<Vec<String>, ArtifactSourceError> {
        let root = self.root_for(workspace_id).await?;
        list_in(&root, rel_dir)
    }
}

/// 从已解析的根目录读一个文件（`DirWorkspaceSource` 与 `StoreWorkspaceSource` 共用）。
fn read_in(root: &Path, rel_path: &str) -> Result<Vec<u8>, ArtifactSourceError> {
    let path = resolve_in(root, rel_path)?;
    let metadata = std::fs::metadata(&path).map_err(|err| io_error(rel_path, &err))?;
    if metadata.is_dir() {
        return Err(ArtifactSourceError::IsDirectory(rel_path.to_owned()));
    }
    std::fs::read(&path).map_err(|err| io_error(rel_path, &err))
}

/// 从已解析的根目录递归列文件。
fn list_in(root: &Path, rel_dir: &str) -> Result<Vec<String>, ArtifactSourceError> {
    // 空 `rel_dir` = 工作区根目录（匿名公开面要列整棵树）；`read` 仍然拒绝空路径。
    let dir = if rel_dir.is_empty() {
        root.to_path_buf()
    } else {
        resolve_in(root, rel_dir)?
    };
    if !dir.is_dir() {
        return Err(ArtifactSourceError::NotFound(rel_dir.to_owned()));
    }
    let mut files = Vec::new();
    walk_files(&dir, Path::new(""), &mut files);
    files.sort();
    Ok(files)
}

#[async_trait]
impl ArtifactSource for DirWorkspaceSource {
    async fn read(
        &self,
        workspace_id: Uuid,
        rel_path: &str,
    ) -> Result<Vec<u8>, ArtifactSourceError> {
        read_in(&self.root_for(workspace_id), rel_path)
    }

    async fn list(
        &self,
        workspace_id: Uuid,
        rel_dir: &str,
    ) -> Result<Vec<String>, ArtifactSourceError> {
        list_in(&self.root_for(workspace_id), rel_dir)
    }
}

/// 把相对路径解析成根目录内的绝对路径。
///
/// 顺序与批次 1 的 `LocalFs::resolve` 一致：**先拒绝、再拼接、最后 canonicalize**。
/// 只读场景没有"创建"分支，所以目标必须已经存在。
fn resolve_in(root: &Path, rel: &str) -> Result<PathBuf, ArtifactSourceError> {
    if rel.is_empty()
        || rel.contains('\0')
        || looks_absolute(rel)
        || Path::new(rel).components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(ArtifactSourceError::InvalidPath(rel.to_owned()));
    }

    let canonical_root =
        std::fs::canonicalize(root).map_err(|_| ArtifactSourceError::NotFound(rel.to_owned()))?;
    let joined = root.join(rel);
    if !joined.exists() {
        return Err(ArtifactSourceError::NotFound(rel.to_owned()));
    }
    // canonicalize 会跟随符号链接：逃逸出根目录的链接在这里被拦下。
    let canonical = std::fs::canonicalize(&joined).map_err(|err| io_error(rel, &err))?;
    if !canonical.starts_with(&canonical_root) {
        return Err(ArtifactSourceError::InvalidPath(rel.to_owned()));
    }
    Ok(canonical)
}

/// 不跟随符号链接；只收集普通文件。路径统一用 `/`。
fn walk_files(dir: &Path, prefix: &Path, files: &mut Vec<String>) {
    if files.len() >= MAX_SCAN_ENTRIES {
        return;
    }
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<_> = read_dir.flatten().collect();
    children.sort_by_key(std::fs::DirEntry::file_name);
    for entry in children {
        if files.len() >= MAX_SCAN_ENTRIES {
            return;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let rel = if prefix.as_os_str().is_empty() {
            PathBuf::from(name.as_ref())
        } else {
            prefix.join(name.as_ref())
        };
        if file_type.is_dir() {
            walk_files(&entry.path(), &rel, files);
        } else if file_type.is_file() {
            files.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

fn looks_absolute(rel: &str) -> bool {
    rel.starts_with('/')
        || rel.starts_with('\\')
        || rel
            .get(..2)
            .is_some_and(|prefix| prefix.as_bytes().get(1) == Some(&b':'))
}

fn io_error(rel: &str, err: &std::io::Error) -> ArtifactSourceError {
    match err.kind() {
        std::io::ErrorKind::NotFound => ArtifactSourceError::NotFound(rel.to_owned()),
        std::io::ErrorKind::PermissionDenied => ArtifactSourceError::InvalidPath(rel.to_owned()),
        _ => ArtifactSourceError::Io(format!("{rel}: {:?}", err.kind())),
    }
}

/// 测试用内存实现。
///
/// 目录是**隐含的**：只要存在以 `<rel_dir>/` 开头的文件，就认为
/// `<rel_dir>` 是目录。这样测试只需要插入文件，不必维护目录项。
#[derive(Debug, Default)]
pub struct FakeSource {
    files: Mutex<HashMap<(Uuid, String), Vec<u8>>>,
}

impl FakeSource {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 插入一个工作区文件。`rel_path` 是相对工作区根的路径。
    pub fn insert(&self, workspace_id: Uuid, rel_path: &str, content: impl Into<Vec<u8>>) {
        self.files
            .lock()
            .expect("FakeSource 锁未被毒化")
            .insert((workspace_id, rel_path.to_owned()), content.into());
    }
}

#[async_trait]
impl ArtifactSource for FakeSource {
    async fn read(
        &self,
        workspace_id: Uuid,
        rel_path: &str,
    ) -> Result<Vec<u8>, ArtifactSourceError> {
        if rel_path.is_empty()
            || rel_path.contains('\0')
            || looks_absolute(rel_path)
            || Path::new(rel_path).components().any(|component| {
                matches!(
                    component,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return Err(ArtifactSourceError::InvalidPath(rel_path.to_owned()));
        }
        let files = self.files.lock().expect("FakeSource 锁未被毒化");
        if let Some(content) = files.get(&(workspace_id, rel_path.to_owned())) {
            return Ok(content.clone());
        }
        let prefix = format!("{}/", rel_path.trim_end_matches('/'));
        if files
            .keys()
            .any(|(workspace, path)| *workspace == workspace_id && path.starts_with(&prefix))
        {
            return Err(ArtifactSourceError::IsDirectory(rel_path.to_owned()));
        }
        Err(ArtifactSourceError::NotFound(rel_path.to_owned()))
    }

    async fn list(
        &self,
        workspace_id: Uuid,
        rel_dir: &str,
    ) -> Result<Vec<String>, ArtifactSourceError> {
        // 空 `rel_dir` = 根目录：前缀为空，所有文件都算命中。
        let prefix = if rel_dir.is_empty() {
            String::new()
        } else {
            format!("{}/", rel_dir.trim_end_matches('/'))
        };
        let files = self.files.lock().expect("FakeSource 锁未被毒化");
        let mut entries: Vec<String> = files
            .keys()
            .filter(|(workspace, path)| *workspace == workspace_id && path.starts_with(&prefix))
            .map(|(_, path)| path[prefix.len()..].to_owned())
            .collect();
        if entries.is_empty() {
            return Err(ArtifactSourceError::NotFound(rel_dir.to_owned()));
        }
        entries.sort();
        Ok(entries)
    }
}
