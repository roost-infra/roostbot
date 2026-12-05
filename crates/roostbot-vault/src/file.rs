//! vault 文件的落盘 / 删除：目录 `0700`、文件 `0600`，内容 `{NAME: value}`。
//!
//! 这一层**不解密、不读库**：给它一份明文映射，它只负责把字节写到该在的地方，
//! 以及把权限设成**结果**而不是意图（已存在的文件不会被 `OpenOptions::mode` 改权限）。

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use roostbot_core::RunId;

/// 每 run 的 vault 文件名（沙箱侧 `ROOSTBOT_MCP_VAULT_FILE` 指向它）。
pub const VAULT_FILE_NAME: &str = "mcp_vault_secrets.json";

/// 一个 run 的私有目录：`<workspace_root>/.roostbot/runs/<run_id>`。
///
/// 与 PTC 的 `code.py` 同根（[`roostbot_core::paths::RUNS_DIR`]）；vault 文件与它并列，
/// 都随 run 生命周期存在。
#[must_use]
pub fn run_dir(root: &Path, run_id: RunId) -> PathBuf {
    root.join(roostbot_core::paths::RUNS_DIR)
        .join(run_id.to_string())
}

/// 写 `<dir>/mcp_vault_secrets.json`，返回文件路径。
///
/// 目录不存在就建（`0700`），文件存在就截断并重新设 `0600`。
///
/// # Errors
/// 建目录 / 打开 / 写入失败。
pub fn write_vault_file(
    dir: &Path,
    plaintexts: &BTreeMap<String, String>,
) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    set_mode(dir, 0o700)?;
    let path = dir.join(VAULT_FILE_NAME);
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
    serde_json::to_writer(&mut file, plaintexts).map_err(std::io::Error::other)?;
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
