//! Daytona snapshot 编排：镜像 recipe → 稳定 hash → 按 tier 命名（issue #97 P0）。
//!
//! 为什么要有这个模块：hosted Daytona 不能在 create 时 resize，tier 的资源必须在
//! snapshot 里定死；同一份 recipe 必须每次算出同一个名字，避免每次回合都新建快照。
//! recipe 的每一步都参与 hash——改了 Dockerfile 却忘了 bump 版本也会换名字。
//!
//! 镜像内容与 CI 见 issue #96 / `deploy/sandbox/`；本模块只做"名字与资源"的纯逻辑，
//! 不发 HTTP。

use sha2::{Digest, Sha256};

/// 快照名前缀。
pub const SNAPSHOT_PREFIX: &str = "roostbot";
/// 快照名里保留的 hash 字符数。
pub const SNAPSHOT_HASH_LEN: usize = 12;

// 资源档位与它的字面量已在 `roostbot-ports::sandbox`（控制面要按档位算资源，
// 不该依赖沙箱实现）。
pub use roostbot_ports::sandbox::{SandboxTier, TierResources};

/// 这一档 + recipe 的快照名：`roostbot-<tier>-<hash12>`。
///
/// 命名是**部署细节**（`SNAPSHOT_PREFIX` 与 hash 长度都在本 crate），所以它留在
/// 这里而不是接口层：接口层只认"档位 → 资源"。
#[must_use]
pub fn tier_snapshot_name(tier: SandboxTier, identity: &str) -> String {
    let hash: String = identity.chars().take(SNAPSHOT_HASH_LEN).collect();
    format!("{SNAPSHOT_PREFIX}-{}-{hash}", tier.as_str())
}

/// 一份镜像 recipe。字段必须**完整**进 hash：漏一个就会把不同的镜像算成同一个
/// 快照名。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageRecipe {
    /// 语义版本：recipe 结构变化（而不是内容变化）时 bump。
    pub version: u32,
    pub base: &'static str,
    /// 有序步骤；顺序参与 hash（apt 顺序会影响层）。
    pub steps: &'static [&'static str],
    pub env: &'static [(&'static str, &'static str)],
    pub workdir: &'static str,
    pub user: &'static str,
}

/// v1 镜像 recipe（与 `deploy/sandbox/Dockerfile` 同步；改 Dockerfile 必须同步这里）。
pub const V1_RECIPE: ImageRecipe = ImageRecipe {
    version: 1,
    base: "ubuntu:24.04",
    steps: &[
        "apt: python3 python3-venv build-essential xvfb xfce4 x11vnc novnc websockify scrot poppler-utils pandoc qpdf",
        "node:24 (copied from node:24-bookworm-slim)",
        "pip: pandas numpy scipy scikit-learn matplotlib plotly yfinance openpyxl python-docx pypdf beautifulsoup4 lxml playwright==1.64.0 uv",
        "playwright install --with-deps chromium",
        "chrome-policy: block cloud metadata and local agent ports; disable WebRTC non-proxied UDP",
    ],
    env: &[
        ("PLAYWRIGHT_BROWSERS_PATH", "/ms-playwright"),
        ("PATH", "/opt/roostbot/venv/bin:$PATH"),
    ],
    workdir: "/home/workspace",
    user: "workspace",
};

/// recipe 的规范 JSON（键排序由 serde_json 的 Map 保证）。
#[must_use]
pub fn canonical_recipe(recipe: &ImageRecipe) -> String {
    serde_json::json!({
        "version": recipe.version,
        "base": recipe.base,
        "steps": recipe.steps,
        "env": recipe.env,
        "workdir": recipe.workdir,
        "user": recipe.user,
    })
    .to_string()
}

/// 镜像身份：recipe 规范 JSON 的 SHA-256（hex）。
#[must_use]
pub fn image_identity(recipe: &ImageRecipe) -> String {
    let digest = Sha256::digest(canonical_recipe(recipe).as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// 默认 tier + v1 recipe 的快照名。
#[must_use]
pub fn default_snapshot_name(tier: SandboxTier) -> String {
    tier_snapshot_name(tier, &image_identity(&V1_RECIPE))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier_table_is_stable_and_ordered() {
        assert_eq!(
            SandboxTier::ALL.map(SandboxTier::as_str),
            ["standard", "performance", "max"]
        );
        assert_eq!(
            SandboxTier::Standard.resources(),
            TierResources {
                cpu: 2,
                memory_mb: 4096,
                disk_gb: 10
            }
        );
        assert!(SandboxTier::Performance.resources().cpu > SandboxTier::Standard.resources().cpu);
        assert!(
            SandboxTier::Max.resources().memory_mb > SandboxTier::Performance.resources().memory_mb
        );
        for tier in SandboxTier::ALL {
            assert_eq!(tier.to_string().parse::<SandboxTier>(), Ok(tier));
        }
        assert!("huge".parse::<SandboxTier>().is_err());
    }

    #[test]
    fn identity_is_stable_hex_and_recipe_sensitive() {
        let first = image_identity(&V1_RECIPE);
        assert_eq!(first.len(), 64);
        assert!(first.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert_eq!(first, image_identity(&V1_RECIPE), "同一 recipe 必须同 hash");

        let mut changed = V1_RECIPE;
        changed.steps = &["apt: something-else"];
        assert_ne!(first, image_identity(&changed), "步骤变了 hash 必须变");

        let mut versioned = V1_RECIPE;
        versioned.version = 2;
        assert_ne!(first, image_identity(&versioned), "recipe 版本参与 hash");
    }

    #[test]
    fn snapshot_names_are_prefixed_by_tier_and_hash() {
        let identity = image_identity(&V1_RECIPE);
        let standard = default_snapshot_name(SandboxTier::Standard);
        assert_eq!(
            standard,
            format!("roostbot-standard-{}", &identity[..SNAPSHOT_HASH_LEN])
        );
        assert!(standard.starts_with("roostbot-standard-"));
        assert_ne!(standard, default_snapshot_name(SandboxTier::Max));
        assert_eq!(
            tier_snapshot_name(SandboxTier::Max, "abcdef0123456789"),
            "roostbot-max-abcdef012345"
        );
    }
}
