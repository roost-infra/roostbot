//! 按引用发布本回合的 vault 文件：**只解被封引用的名字**，只写当前用户的。
//!
//! 原来长在 `roostbot-api/src/vault.rs`。搬到这里之后，解密只发生在
//! `roostbot-gateway` 进程里（ADR 0023），api 拿不到明文。
//!
//! # 指纹收敛
//!
//! 签发方在锁外解密；另一个请求可能在同一时刻改库。所以"解出来的"不等于
//! "库里最后的"。做法是：快照与指纹来自**同一条 SQL**（一个提交状态），
//! 解封后再读一次指纹；不一致就重新取快照、重新解，最多 [`SETTLE_ATTEMPTS`] 次。
//! 之后仍然变化就只 WARN，留给下一次变更推送——不在请求路径里无限重试。
//!
//! 指纹是库内**密文**的聚合（`md5(string_agg(name || ':' || md5(value)))`），
//! 所以收敛检查不需要解密任何值。
//!
//! # 两个出口
//!
//! - [`resolve_vault`]：只解封 + 收敛，**不碰文件系统**。网关用它签发 grant
//!   （明文只经内网响应交给 api，由 api 写 0600 文件）。
//! - [`publish_vault`]：`resolve_vault` + 落盘。dev / 测试里的进程内路径用它。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use roostbot_store::{McpServer, McpStore, McpStoreError, UserMcpServer, VaultSnapshot};
use thiserror::Error;

use crate::file::write_vault_file;
use crate::secrets::{SecretBox, SecretError};

/// 发布后指纹不一致时的最大重取次数（与 dsalpa 的 `_VAULT_SETTLE_ATTEMPTS` 对齐）。
pub const SETTLE_ATTEMPTS: usize = 3;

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

/// 工作区级 + 继承的用户级 server 的引用并集。
///
/// 用户级 server（`scope='user'`，`new_workspaces=true`）也会进沙箱 overlay，
/// 所以它们的 `env_refs` / `header_refs` 必须在同一个跑回合的 vault 文件里解析
/// （issue #286 的 Composio 行就是这种）。合并规则与 overlay / 工具面一致：
/// **同名以工作区级为准**，被遮蔽的用户级行不贡献引用。
#[must_use]
pub fn collect_vault_refs(workspace: &[McpServer], inherited: &[UserMcpServer]) -> Vec<String> {
    let mut refs: BTreeSet<String> = BTreeSet::new();
    let mut owned: BTreeSet<&str> = BTreeSet::new();
    for server in workspace.iter().filter(|server| server.enabled) {
        owned.insert(server.name.as_str());
        refs.extend(server.env_refs.iter().cloned());
        refs.extend(server.header_refs.iter().cloned());
    }
    for server in inherited.iter().filter(|server| server.enabled) {
        if owned.contains(server.name.as_str()) {
            continue;
        }
        refs.extend(server.env_refs.iter().cloned());
        refs.extend(server.header_refs.iter().cloned());
    }
    refs.into_iter().collect()
}

/// 发布 `<run_dir>/mcp_vault_secrets.json`，返回文件路径。
///
/// `server_refs` 为空 → `Ok(None)` 且不碰文件系统。发布后重读指纹收敛；
/// 最多 [`SETTLE_ATTEMPTS`] 次，仍不一致时 WARN 并返回当前文件（下一次变更
/// 推送会再收敛）。
///
/// # Errors
/// 快照读取、解密、落盘失败。
pub async fn publish_vault<S>(
    source: &S,
    secrets: &dyn SecretBox,
    user_id: &str,
    server_refs: &[String],
    run_dir: &Path,
) -> Result<Option<PublishedVault>, VaultError>
where
    S: VaultSnapshotSource + ?Sized,
{
    // 先签发（解密 + 收敛），再落盘：收敛窗口里不写半旧的文件。
    let Some(resolved) = resolve_vault(source, secrets, user_id, server_refs).await? else {
        return Ok(None);
    };
    let path = write_vault_file(run_dir, &resolved.plaintexts)?;
    Ok(Some(PublishedVault {
        path,
        fingerprint: resolved.fingerprint,
        refs: resolved.refs,
        missing: resolved.missing,
    }))
}

/// 解封**被引用**的名字并收敛到当前库状态，**不写文件**。
///
/// 网关用这个出口签发 grant：明文只在网关内存与内网响应里存在，由 api 写进
/// `<run_dir>/mcp_vault_secrets.json`（0600）。
///
/// `server_refs` 为空 → `Ok(None)`（没有引用就不解封、不签发）。
///
/// # Errors
/// 快照读取 / 解密失败。
pub async fn resolve_vault<S>(
    source: &S,
    secrets: &dyn SecretBox,
    user_id: &str,
    server_refs: &[String],
) -> Result<Option<ResolvedVault>, VaultError>
where
    S: VaultSnapshotSource + ?Sized,
{
    if server_refs.is_empty() {
        return Ok(None);
    }

    let mut snapshot = source.snapshot(user_id).await?;
    let mut fingerprint = snapshot.fingerprint.clone();
    let mut plaintexts = referenced_plaintexts(&snapshot, secrets, server_refs)?;

    // 解封后重读指纹：相等说明"解出来的就是当前库"；不等就重取重解。
    for _ in 0..SETTLE_ATTEMPTS {
        if source.fingerprint(user_id).await? == fingerprint {
            return Ok(Some(resolved_vault(&snapshot, plaintexts, server_refs)));
        }
        // 库在解封期间动过：重取"密文 + 指纹"的同一个提交状态再解。
        snapshot = source.snapshot(user_id).await?;
        fingerprint.clone_from(&snapshot.fingerprint);
        plaintexts = referenced_plaintexts(&snapshot, secrets, server_refs)?;
    }
    tracing::warn!(
        %user_id,
        attempts = SETTLE_ATTEMPTS,
        "vault 签发后仍在变化；留给下一次变更推送收敛"
    );
    Ok(Some(resolved_vault(&snapshot, plaintexts, server_refs)))
}

/// 把最后一次快照与解封结果装成 [`ResolvedVault`]（`refs` 只列真的解出来的名字，
/// `missing` 列被引用但库里没有的名字）。
fn resolved_vault(
    snapshot: &VaultSnapshot,
    plaintexts: BTreeMap<String, String>,
    requested: &[String],
) -> ResolvedVault {
    ResolvedVault {
        fingerprint: snapshot.fingerprint.clone(),
        refs: plaintexts.keys().cloned().collect(),
        missing: missing_refs(snapshot, requested),
        plaintexts,
    }
}

/// 一次签发的结果：**不含路径**，明文只交给调用方（网关写响应 / api 写文件）。
///
/// `Debug` 手写：`plaintexts` 的值一个字都不进日志。
pub struct ResolvedVault {
    /// 收敛检查用的密文聚合指纹（不是明文指纹）。
    pub fingerprint: String,
    /// 真的解出来、会出现在 vault 文件里的名字（排序）。
    pub refs: Vec<String>,
    /// 被引用但库里没有的名字（运行期 MCP 客户端会报缺失）。
    pub missing: Vec<String>,
    /// 名字 → 明文。**只在进程内 / 内网响应里存在。**
    pub plaintexts: BTreeMap<String, String>,
}

impl std::fmt::Debug for ResolvedVault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedVault")
            .field("fingerprint", &self.fingerprint)
            .field("refs", &self.refs)
            .field("missing", &self.missing)
            .field(
                "plaintexts",
                &format!("<redacted {} secret(s)>", self.plaintexts.len()),
            )
            .finish()
    }
}

/// 一次发布的**结果**：落在哪、收敛到哪个指纹、哪些引用真的存在。
///
/// **不含明文**：网关把它写进 grant 的 `vault` 声明，明文只落在 0600 文件里。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedVault {
    pub path: PathBuf,
    /// 收敛检查用的密文聚合指纹（不是明文指纹）。
    pub fingerprint: String,
    /// 真的出现在文件里的名字（库里有、且被引用）。
    pub refs: Vec<String>,
    /// 被引用但库里没有的名字（运行期 MCP 客户端会报缺失）。
    pub missing: Vec<String>,
}

/// 只解封**被引用**的名字；库里没有的引用跳过（运行期 MCP 客户端会报缺失）。
///
/// # Errors
/// 密文解不开。
pub fn referenced_plaintexts(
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

/// 被引用但在库里不存在的名字（给 grant 的 `vault.missing` 用）。
#[must_use]
pub fn missing_refs(snapshot: &VaultSnapshot, server_refs: &[String]) -> Vec<String> {
    server_refs
        .iter()
        .filter(|name| !snapshot.ciphertexts.contains_key(*name))
        .cloned()
        .collect()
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
        let published = publish_vault(&source, &secrets, "user-a", &["A".to_owned()], &dir)
            .await
            .expect("发布")
            .expect("有引用必须写文件");

        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&published.path).unwrap()).unwrap();
        assert_eq!(json, serde_json::json!({"A": "a-value"}));
        assert!(json.get("B").is_none(), "没被引用的 B 不得出现在沙箱文件里");
        assert_eq!(published.refs, vec!["A".to_owned()]);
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
        let published = publish_vault(&source, &secrets, "user-a", &["A".to_owned()], &dir)
            .await
            .expect("发布")
            .expect("路径");

        let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        let file_mode = std::fs::metadata(&published.path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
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
        let published = publish_vault(&source, &secrets, "user-a", &[], &dir)
            .await
            .expect("无引用是正常情况");
        assert!(published.is_none());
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
        let published = publish_vault(&source, &secrets, "user-a", &["A".to_owned()], &dir)
            .await
            .expect("发布")
            .expect("路径");
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&published.path).unwrap()).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"A": "new"}),
            "最终内容是收敛后的快照"
        );
        assert_eq!(published.fingerprint, "fp-new");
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
        let published = publish_vault(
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
            serde_json::from_slice(&std::fs::read(&published.path).unwrap()).unwrap();
        assert_eq!(json, serde_json::json!({"A": "legacy-plain"}));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 6) 删除幂等。
    #[test]
    fn remove_is_idempotent() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(crate::file::VAULT_FILE_NAME);
        std::fs::write(&path, b"{}").unwrap();
        crate::file::remove_vault_file(&path);
        assert!(!path.exists());
        crate::file::remove_vault_file(&path); // 第二次不 panic
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 7) 被引用但库里没有的名字：不进文件，列进 missing。
    #[test]
    fn missing_refs_are_reported_not_invented() {
        let snapshot = snapshot(&[("A", "a")], "fp");
        let refs = vec!["A".to_owned(), "GHOST".to_owned()];
        assert_eq!(missing_refs(&snapshot, &refs), vec!["GHOST".to_owned()]);
        let secrets = V2SecretBox::from_key(KEY);
        let plain = referenced_plaintexts(&snapshot, &secrets, &refs).unwrap();
        assert_eq!(plain.keys().collect::<Vec<_>>(), vec!["A"]);
    }

    /// 8) `collect_server_refs`：只取启用的 server，去重排序。
    #[test]
    fn collect_refs_skips_disabled_servers() {
        let mut enabled = test_server("s1");
        enabled.enabled = true;
        enabled.env_refs = vec!["B".to_owned(), "A".to_owned()];
        enabled.header_refs = vec!["A".to_owned(), "C".to_owned()];
        let mut disabled = test_server("s2");
        disabled.enabled = false;
        disabled.env_refs = vec!["D".to_owned()];
        let refs = collect_server_refs(&[enabled, disabled]);
        assert_eq!(refs, vec!["A".to_owned(), "B".to_owned(), "C".to_owned()]);
    }

    /// 9) 用户级继承行也贡献引用；同名以工作区级为准，禁用行不贡献。
    #[test]
    fn collect_vault_refs_merges_inherited_user_servers() {
        let mut workspace = test_server("shared");
        workspace.env_refs = vec!["WORKSPACE_TOKEN".to_owned()];
        let mut inherited = test_user_server("shared");
        inherited.header_refs = vec!["SHADOWED".to_owned()];
        let mut connector = test_user_server("composio");
        connector.header_refs = vec!["x-api-key".to_owned()];
        let mut disabled = test_user_server("disabled");
        disabled.enabled = false;
        disabled.header_refs = vec!["UNUSED".to_owned()];

        let refs = collect_vault_refs(&[workspace], &[inherited, connector, disabled]);
        assert_eq!(
            refs,
            vec!["WORKSPACE_TOKEN".to_owned(), "x-api-key".to_owned(),],
            "用户级 header 应合并，同名被遮蔽，禁用行不贡献"
        );
    }

    fn test_user_server(name: &str) -> UserMcpServer {
        UserMcpServer {
            user_id: "user-a".to_owned(),
            name: name.to_owned(),
            transport: roostbot_store::McpTransport::Http,
            command: None,
            args: Vec::new(),
            env_refs: Vec::new(),
            url: Some("https://example.test/mcp".to_owned()),
            header_refs: Vec::new(),
            enabled: true,
            new_workspaces: true,
            placement: roostbot_store::McpPlacement::Sandbox,
            discovery_uses_secrets: true,
            description: String::new(),
            instruction: String::new(),
            tool_exposure_mode: roostbot_store::McpToolExposureMode::Summary,
            version: 1,
            tools: Vec::new(),
            tools_synced_at: None,
            provider_config: serde_json::json!({}),
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    fn test_server(name: &str) -> McpServer {
        McpServer {
            workspace_id: roostbot_core::WorkspaceId::default(),
            name: name.to_owned(),
            transport: roostbot_store::McpTransport::Stdio,
            command: Some("npx".to_owned()),
            args: Vec::new(),
            env_refs: Vec::new(),
            url: None,
            header_refs: Vec::new(),
            enabled: true,
            placement: roostbot_store::McpPlacement::Sandbox,
            discovery_uses_secrets: false,
            description: String::new(),
            instruction: String::new(),
            tool_exposure_mode: roostbot_store::McpToolExposureMode::Summary,
            version: 1,
            tools: Vec::new(),
            tools_synced_at: None,
            source_plugin: None,
            created_at: String::new(),
            updated_at: String::new(),
        }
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
