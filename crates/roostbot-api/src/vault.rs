//! 每 run 的 vault 文件发布：**只写被引用、只写当前用户**的那几个密钥。
//!
//! 沙箱里的 MCP 客户端（`assets/mcp/mcp_client.py`）在解析 `${vault:NAME}` 时
//! 只读一个受限文件（默认 `<ws>/.roostbot/mcp_vault_secrets.json`，可用
//! `ROOSTBOT_MCP_VAULT_FILE` 指向本模块写的 run 文件）。文件里是**明文**，
//! 所以：
//!
//! - 目录 `0700`、文件 `0600`；
//! - run 结束立即删除；
//! - **最小权限**：只写该工作区启用 server 的 `env_refs` / `header_refs`
//!   实际引用的名字。dsalpha 把整个用户的 vault 发布给沙箱；我们把"这个
//!   server 用不到"的密钥留在控制面。一段被注入的代码即使读走文件，也拿不到
//!   没被引用的凭据。
//!
//! # 指纹收敛（与 dsalpa 的 `_settle_vault` 同构）
//!
//! 发布方在锁外解密、写文件；另一个请求可能在同一时刻改库。所以"写完"不等于
//! "写的是最后的库"。做法是：快照与指纹来自**同一条 SQL**（一个提交状态），
//! 写完再读一次指纹；不一致就重新取快照、重写，最多 3 次。之后仍然变化就只
//! WARN，留给下一次变更推送——不在请求路径里无限重试。
//!
//! 指纹是库内**密文**的聚合（`md5(string_agg(name || ':' || md5(value)))`），
//! 所以收敛检查不需要解密任何值。

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use roostbot_core::{RunId, WorkspaceId};
use roostbot_store::{McpServer, McpStore, McpStoreError, VaultSnapshot};
use thiserror::Error;

use crate::secrets::{SecretBox, SecretError};
use crate::state::AppState;

/// 每 run 的 vault 文件名（沙箱侧 `ROOSTBOT_MCP_VAULT_FILE` 指向它）。
pub const VAULT_FILE_NAME: &str = "mcp_vault_secrets.json";

/// 发布后指纹不一致时的最大重取次数（与 dsalpa 的 `_VAULT_SETTLE_ATTEMPTS` 对齐）。
const SETTLE_ATTEMPTS: usize = 3;

#[derive(Debug, Error)]
pub enum VaultError {
    #[error("读取 vault 快照失败: {0}")]
    Store(#[from] McpStoreError),
    #[error("解封 vault secret {name} 失败: {reason}")]
    Secret { name: String, reason: String },
    #[error("写 vault 文件失败: {0}")]
    Io(#[from] std::io::Error),
}

/// 读取"库里的 vault 快照 + 指纹"。抽成 trait 只为测试能注入一个会抖动的假实现
/// （真实实现是所有 [`McpStore`]，见下面的 blanket impl）。
#[async_trait]
pub trait VaultSnapshotSource: Send + Sync {
    async fn snapshot(&self, user_id: &str) -> Result<VaultSnapshot, McpStoreError>;
    async fn fingerprint(&self, user_id: &str) -> Result<String, McpStoreError>;
}

#[async_trait]
impl<T: McpStore + ?Sized> VaultSnapshotSource for T {
    async fn snapshot(&self, user_id: &str) -> Result<VaultSnapshot, McpStoreError> {
        self.user_vault_snapshot(user_id).await
    }

    async fn fingerprint(&self, user_id: &str) -> Result<String, McpStoreError> {
        self.user_vault_fingerprint(user_id).await
    }
}

/// 一个 run 的私有目录：`<workspace_root>/.roostbot/runs/<run_id>`。
///
/// 与 `roostbot_tools::code_exec` 的 PTC 目录同根；vault 文件与 `code.py` 并列，
/// 都随 run 生命周期存在。
#[must_use]
pub fn run_dir(state: &AppState, workspace_id: WorkspaceId, run_id: RunId) -> PathBuf {
    state
        .workspace_root(workspace_id)
        .join(roostbot_tools::code_exec::RUNS_DIR)
        .join(run_id.to_string())
}

/// 从工作区启用的 server 收集 `env_refs` / `header_refs`（去重 + 排序）。
///
/// **禁用的 server 不贡献引用**：禁用它就不该把它的密钥写进沙箱。
#[must_use]
pub fn collect_server_refs(servers: &[McpServer]) -> Vec<String> {
    let mut refs = BTreeSet::new();
    for server in servers.iter().filter(|server| server.enabled) {
        refs.extend(server.env_refs.iter().cloned());
        refs.extend(server.header_refs.iter().cloned());
    }
    refs.into_iter().collect()
}

/// 起回合时的接线：收集引用 → 发布 → 返回要删除的文件路径。
///
/// 引用为空**不写文件**（也不建目录）。任何失败都只 WARN 并返回 `None`：
/// vault 不可用不该让整回合失败，受影响的只是需要这些凭据的 MCP 调用。
pub async fn prepare_vault_for_run(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
    run_id: RunId,
) -> Option<PathBuf> {
    let servers = match state.stores.mcp.list_servers(workspace_id).await {
        Ok(servers) => servers,
        Err(err) => {
            tracing::warn!(%workspace_id, error = %err, "读取 MCP server 失败，本回合不发布 vault");
            return None;
        }
    };
    let refs = collect_server_refs(&servers);
    if refs.is_empty() {
        return None;
    }
    let dir = run_dir(state, workspace_id, run_id);
    match publish_vault_for_run(state, user_id, &refs, &dir).await {
        Ok(path) => {
            if path.is_some() {
                tracing::info!(
                    %run_id,
                    %user_id,
                    refs = refs.len(),
                    dir = %dir.display(),
                    "已发布本回合的 vault 文件（只含被引用的密钥）"
                );
            }
            path
        }
        Err(err) => {
            tracing::warn!(%run_id, error = %err, "发布 vault 文件失败，本回合 MCP 凭据不可用");
            None
        }
    }
}

/// 发布 `<run_dir>/mcp_vault_secrets.json`，返回文件路径。
///
/// `server_refs` 为空 → `Ok(None)` 且不碰文件系统。发布后重读指纹收敛；
/// 最多 [`SETTLE_ATTEMPTS`] 次，仍不一致时 WARN 并返回当前文件（下一次变更
/// 推送会再收敛）。
pub async fn publish_vault_for_run(
    state: &AppState,
    user_id: &str,
    server_refs: &[String],
    run_dir: &Path,
) -> Result<Option<PathBuf>, VaultError> {
    publish_vault(
        state.stores.mcp.as_ref(),
        state.secrets.as_ref(),
        user_id,
        server_refs,
        run_dir,
    )
    .await
}

/// 控制面自己要用某几个密钥时（T4 的直接工具面）：**只解封被引用的名字**。
///
/// 与 [`publish_vault_for_run`] 的区别：不写沙箱文件、不做指纹收敛（没有落盘，
/// 不存在"写出去的不是当前库"这个窗口）。返回 `name -> 明文`，库里没有的引用
/// 跳过（运行期的 MCP 客户端/直接调用会报缺失，而不是把整次装配拖失败）。
///
/// # Errors
/// 读快照失败或密文解不开。
pub async fn resolve_secret_values(
    state: &AppState,
    user_id: &str,
    names: &[String],
) -> Result<BTreeMap<String, String>, VaultError> {
    if names.is_empty() {
        return Ok(BTreeMap::new());
    }
    let snapshot = state.stores.mcp.user_vault_snapshot(user_id).await?;
    referenced_plaintexts(&snapshot, state.secrets.as_ref(), names)
}

/// [`publish_vault_for_run`] 的可注入版本（测试用假 store / 假 SecretBox）。
pub async fn publish_vault<S>(
    source: &S,
    secrets: &dyn SecretBox,
    user_id: &str,
    server_refs: &[String],
    run_dir: &Path,
) -> Result<Option<PathBuf>, VaultError>
where
    S: VaultSnapshotSource + ?Sized,
{
    if server_refs.is_empty() {
        return Ok(None);
    }

    let mut snapshot = source.snapshot(user_id).await?;
    let mut fingerprint = snapshot.fingerprint.clone();
    let mut plaintexts = referenced_plaintexts(&snapshot, secrets, server_refs)?;
    let mut path = write_vault_file(run_dir, &plaintexts)?;

    // 发布后重读指纹：相等说明"写出去的就是当前库"；不等就重取重发。
    for _ in 0..SETTLE_ATTEMPTS {
        if source.fingerprint(user_id).await? == fingerprint {
            return Ok(Some(path));
        }
        // 库在解密与落盘之间动过：重取"密文 + 指纹"的同一个提交状态再写。
        snapshot = source.snapshot(user_id).await?;
        fingerprint.clone_from(&snapshot.fingerprint);
        plaintexts = referenced_plaintexts(&snapshot, secrets, server_refs)?;
        path = write_vault_file(run_dir, &plaintexts)?;
    }
    tracing::warn!(
        %user_id,
        dir = %run_dir.display(),
        attempts = SETTLE_ATTEMPTS,
        "vault 发布后仍在变化；留给下一次变更推送收敛"
    );
    Ok(Some(path))
}

/// 只解封**被引用**的名字；库里没有的引用跳过（运行期 MCP 客户端会报缺失）。
fn referenced_plaintexts(
    snapshot: &VaultSnapshot,
    secrets: &dyn SecretBox,
    server_refs: &[String],
) -> Result<BTreeMap<String, String>, VaultError> {
    let mut plaintexts = BTreeMap::new();
    for name in server_refs {
        let Some(ciphertext) = snapshot.ciphertexts.get(name) else {
            tracing::debug!(%name, "server 引用的 vault secret 不存在，跳过");
            continue;
        };
        let plaintext =
            secrets
                .open(ciphertext)
                .map_err(|err: SecretError| VaultError::Secret {
                    name: name.clone(),
                    reason: err.to_string(),
                })?;
        plaintexts.insert(name.clone(), plaintext);
    }
    Ok(plaintexts)
}

/// 写文件：目录 `0700`、文件 `0600`，内容 `{NAME: value}` 的 JSON。
fn write_vault_file(
    run_dir: &Path,
    plaintexts: &BTreeMap<String, String>,
) -> Result<PathBuf, VaultError> {
    std::fs::create_dir_all(run_dir)?;
    set_mode(run_dir, 0o700)?;
    let path = run_dir.join(VAULT_FILE_NAME);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    // 已存在的文件不会被 mode() 改权限：显式再设一次，保证 0600 是结果而不是意图。
    set_mode(&path, 0o600)?;
    serde_json::to_writer(&mut file, plaintexts)
        .map_err(|err| VaultError::Io(std::io::Error::other(err)))?;
    file.write_all(b"\n")?;
    file.flush()?;
    Ok(path)
}

/// 改权限（只在 Unix 上有意义；macOS / Linux 部署都要 0600 / 0700）。
#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

/// run 结束删文件（幂等：不存在不算错）。
pub fn remove_vault_file(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => tracing::debug!(path = %path.display(), "已删除本回合的 vault 文件"),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => tracing::warn!(path = %path.display(), error = %err, "删除 vault 文件失败"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::secrets::{V1SecretBox, V2SecretBox};

    use super::*;

    const KEY: [u8; 32] = [9_u8; 32];

    fn snapshot(entries: &[(&str, &str)], fingerprint: &str) -> VaultSnapshot {
        let box_ = V2SecretBox::from_key(KEY);
        let ciphertexts = entries
            .iter()
            .map(|(name, value)| ((*name).to_owned(), box_.seal(value).expect("测试加密")))
            .collect();
        VaultSnapshot {
            ciphertexts,
            fingerprint: fingerprint.to_owned(),
        }
    }

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("roostbot-vault-run-{}", uuid::Uuid::now_v7()))
    }

    /// 1) 最小权限：引用了 A，库里还有 B → 文件里只有 A。
    #[tokio::test]
    async fn only_referenced_secrets_are_published() {
        let source = FakeSource::new(
            vec![snapshot(&[("A", "a-value"), ("B", "b-value")], "fp-1")],
            vec!["fp-1"],
        );
        let dir = temp_dir();
        let secrets = V2SecretBox::from_key(KEY);
        let path = publish_vault(&source, &secrets, "user-a", &["A".to_owned()], &dir)
            .await
            .expect("发布")
            .expect("有引用必须写文件");

        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(json, serde_json::json!({"A": "a-value"}));
        assert!(json.get("B").is_none(), "没被引用的 B 不得出现在沙箱文件里");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 2) 文件 0600 / 目录 0700（断言真实 mode）。
    #[cfg(unix)]
    #[tokio::test]
    async fn vault_file_and_directory_modes() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = temp_dir();
        let source = FakeSource::new(vec![snapshot(&[("A", "a")], "fp")], vec!["fp"]);
        let secrets = V2SecretBox::from_key(KEY);
        let path = publish_vault(&source, &secrets, "user-a", &["A".to_owned()], &dir)
            .await
            .expect("发布")
            .expect("路径");

        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "目录必须 0700");
        assert_eq!(file_mode, 0o600, "文件必须 0600");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 3) 没有引用 → 不写文件、不建目录。
    #[tokio::test]
    async fn empty_refs_write_nothing() {
        let dir = temp_dir();
        let source = FakeSource::new(vec![snapshot(&[("A", "a")], "fp")], vec!["fp"]);
        let secrets = V2SecretBox::from_key(KEY);
        let path = publish_vault(&source, &secrets, "user-a", &[], &dir)
            .await
            .expect("无引用是正常情况");
        assert!(path.is_none());
        assert!(!dir.exists(), "没有引用时不该建 run 目录");
    }

    /// 4) 收敛：第一次指纹不一致 → 重取重发后一致；最终文件是第二次快照。
    #[tokio::test]
    async fn convergence_republishes_until_fingerprint_matches() {
        let dir = temp_dir();
        let source = FakeSource::new(
            vec![
                snapshot(&[("A", "old")], "fp-old"),
                snapshot(&[("A", "new")], "fp-new"),
            ],
            vec!["fp-new", "fp-new"],
        );
        let secrets = V2SecretBox::from_key(KEY);
        let path = publish_vault(&source, &secrets, "user-a", &["A".to_owned()], &dir)
            .await
            .expect("发布")
            .expect("路径");
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"A": "new"}),
            "最终内容是收敛后的快照"
        );
        assert_eq!(
            source.snapshots.lock().unwrap().len(),
            0,
            "两次快照都被取走"
        );
        assert_eq!(source.fingerprint_calls.load(Ordering::SeqCst), 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 5) 旧 `v0:` 行也能发布（V2SecretBox 读时兼容），下一次写才升级。
    #[tokio::test]
    async fn publishes_legacy_v0_rows() {
        let legacy = V1SecretBox.seal("legacy-plain").unwrap();
        let source = FakeSource::new(
            vec![VaultSnapshot {
                ciphertexts: BTreeMap::from([("A".to_owned(), legacy)]),
                fingerprint: "fp".to_owned(),
            }],
            vec!["fp"],
        );
        let dir = temp_dir();
        let path = publish_vault(
            &source,
            &V2SecretBox::from_key(KEY),
            "user-a",
            &["A".to_owned()],
            &dir,
        )
        .await
        .expect("发布")
        .expect("路径");
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(json, serde_json::json!({"A": "legacy-plain"}));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 6) 删除幂等。
    #[test]
    fn remove_is_idempotent() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(VAULT_FILE_NAME);
        std::fs::write(&path, b"{}").unwrap();
        remove_vault_file(&path);
        assert!(!path.exists());
        remove_vault_file(&path); // 第二次不 panic
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 可注入的假 store：快照与指纹是脚本化的，用来确定地制造"发布后库又变了"。
    struct FakeSource {
        snapshots: Mutex<VecDeque<VaultSnapshot>>,
        fingerprints: Mutex<VecDeque<String>>,
        fingerprint_calls: AtomicUsize,
    }

    impl FakeSource {
        fn new(snapshots: Vec<VaultSnapshot>, fingerprints: Vec<&str>) -> Self {
            Self {
                snapshots: Mutex::new(snapshots.into()),
                fingerprints: Mutex::new(fingerprints.into_iter().map(str::to_owned).collect()),
                fingerprint_calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl VaultSnapshotSource for FakeSource {
        async fn snapshot(&self, _user_id: &str) -> Result<VaultSnapshot, McpStoreError> {
            self.snapshots
                .lock()
                .expect("锁未被毒化")
                .pop_front()
                .ok_or_else(|| McpStoreError::Unavailable("快照脚本已耗尽".to_owned()))
        }

        async fn fingerprint(&self, _user_id: &str) -> Result<String, McpStoreError> {
            self.fingerprint_calls.fetch_add(1, Ordering::SeqCst);
            self.fingerprints
                .lock()
                .expect("锁未被毒化")
                .pop_front()
                .ok_or_else(|| McpStoreError::Unavailable("指纹脚本已耗尽".to_owned()))
        }
    }
}
