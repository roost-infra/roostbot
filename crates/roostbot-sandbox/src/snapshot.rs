//! Daytona snapshot 编排：镜像 recipe → 稳定 hash → 按 tier 命名（issue #97 P0）。
//!
//! 为什么要有这个模块：hosted Daytona 不能在 create 时 resize，tier 的资源必须在
//! snapshot 里定死；同一份 recipe 必须每次算出同一个名字，避免每次回合都新建快照。
//! recipe 的每一步都参与 hash——改了 Dockerfile 却忘了 bump 版本也会换名字。
//!
//! 镜像内容与 CI 见 issue #96 / `deploy/sandbox/`；本模块只做"名字与资源"的纯逻辑，
//! 不发 HTTP。

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 快照名前缀。
pub const SNAPSHOT_PREFIX: &str = "roostbot";
/// 快照名里保留的 hash 字符数。
pub const SNAPSHOT_HASH_LEN: usize = 12;

/// 资源档位。hosted Daytona 的 CPU/内存只能在 snapshot 里定，所以一档一份快照。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SandboxTier {
    /// 默认：适合大多数 PTC / 文件任务。
    #[default]
    Standard,
    /// 性能档：更大的数据栈 / 浏览器并发。
    Performance,
    /// 最大档：重计算或桌面。
    Max,
}

/// 一档的默认资源。`disk_gb` 用于 snapshot recipe 的磁盘配额；create 请求不传
/// disk（Daytona hosted 的 create body 没有这个字段，见 `create_body`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierResources {
    pub cpu: u32,
    pub memory_mb: u32,
    pub disk_gb: u32,
}

impl SandboxTier {
    /// 全部档位（UI / 文档用）。
    pub const ALL: [Self; 3] = [Self::Standard, Self::Performance, Self::Max];

    /// 稳定字符串（env / snapshot 名 / JSON）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Performance => "performance",
            Self::Max => "max",
        }
    }

    /// 这一档的默认资源。
    #[must_use]
    pub const fn resources(self) -> TierResources {
        match self {
            Self::Standard => TierResources {
                cpu: 2,
                memory_mb: 4096,
                disk_gb: 10,
            },
            Self::Performance => TierResources {
                cpu: 4,
                memory_mb: 8192,
                disk_gb: 20,
            },
            Self::Max => TierResources {
                cpu: 8,
                memory_mb: 16384,
                disk_gb: 40,
            },
        }
    }

    /// 这一档 + recipe 的快照名：`roostbot-<tier>-<hash12>`。
    #[must_use]
    pub fn snapshot_name(self, identity: &str) -> String {
        let hash: String = identity.chars().take(SNAPSHOT_HASH_LEN).collect();
        format!("{SNAPSHOT_PREFIX}-{}-{hash}", self.as_str())
    }
}

impl fmt::Display for SandboxTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SandboxTier {
    type Err = ();

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "standard" => Ok(Self::Standard),
            "performance" => Ok(Self::Performance),
            "max" => Ok(Self::Max),
            _ => Err(()),
        }
    }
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
    tier.snapshot_name(&image_identity(&V1_RECIPE))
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
            SandboxTier::Max.snapshot_name("abcdef0123456789"),
            "roostbot-max-abcdef012345"
        );
    }
}
