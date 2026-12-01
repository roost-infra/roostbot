//! 插件包（zip / tar.gz）：解包 → 发现 `plugin.json` → 校验 → 生成安装计划。
//!
//! 批次 12c 把插件改成 **分发包装**：安装只做一次 fan-out，把包里的
//! `skills/<name>/` 写进 `skills` 表、把 `mcpServers` 条目写进 `mcp_servers` 表。
//! 因此这一层是**纯函数**：解包、发现、校验，写库一律留给
//! [`crate::plugin_fanout`]。致命问题（读不了归档、清单非法、一个包多个插件）
//! 在这里全部拒绝，**不落任何库**。
//!
//! 目录结构（Agent Plugins / `docs/contracts/plugins.md` §1）：
//!
//! ```text
//! plugin.json          {"name","version","description","author","license","keywords"}
//! mcp.json             可选，{"mcpServers": {name: {type, command, args, env} | {type, url, headers}}}
//! skills/<name>/SKILL.md  可选，可多个
//! README.md            可选
//! ```
//!
//! 技能内容约定：`SKILL.md` 是正文；同目录下的其它文本文件（`references/`、
//! `scripts/`）按路径排序后以
//!
//! ```text
//! <!-- file: references/notes.md -->
//! ```
//!
//! 分隔拼进同一条 `content`。二进制文件跳过并记一条 warning——技能存储只有
//! 一个 `content` 字段，v1 不做多文件归档（这是与 dsalpha 的已知差距）。

use std::collections::BTreeMap;
use std::io::Read;

use roostbot_store::{
    MAX_MANIFEST_BYTES, MAX_PACKAGE_FILES, MAX_README_BYTES, MAX_UNPACKED_BYTES, ManifestError,
    PluginManifest,
};
use serde_json::Value;

use crate::error::plugin::PluginError;

/// 包里的一个文本文件（路径已归一化，`/` 分隔、无 `.` / `..`）。
pub type PackageFiles = BTreeMap<String, Vec<u8>>;

/// 一条安装诊断（形状照 dsalpha 的 `Diagnostic`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct Diagnostic {
    /// `info` / `warning` / `error`。
    pub level: &'static str,
    /// `plugin` / `mcp` / `entry` / `skill` / `file`。
    pub scope: &'static str,
    /// 相关的条目 key / 技能目录 / 文件路径；`""` = 整个插件。
    pub target: String,
    pub code: String,
    pub message: String,
}

impl Diagnostic {
    fn new(
        level: &'static str,
        scope: &'static str,
        target: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            level,
            scope,
            target: target.into(),
            code: code.into(),
            message: message.into(),
        }
    }
}

/// 一个 `agents/<name>.md` 的安装计划。
///
/// Claude / Codex / Cursor 的 subagent 都是"一个 markdown 文件 + frontmatter"。
/// 名字合法性由 fan-out 判定（可容忍错误）：坏文件只让这一条 `invalid`，不拖垮整包。
#[derive(Debug, Clone)]
pub struct SubagentPlan {
    /// 包里的文件 stem（`agents/reviewer.md` → `reviewer`）。
    pub key: String,
    /// 归一化后的行名（小写、合法字符）。
    pub name: String,
    /// 名字与 key 不同 → `renamed`。
    pub renamed: bool,
    pub display_name: String,
    pub description: String,
    /// frontmatter 之后的正文。
    pub instructions: String,
    pub warnings: Vec<String>,
}

/// 包在 `plugin.json.secrets` 里声明的一个凭据。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SecretPlan {
    pub name: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub docs_url: Option<String>,
    #[serde(default)]
    pub regex: Option<String>,
}

/// 一个 `skills/<dir>/` 的安装计划。名字合法性由 fan-out 判定（可容忍错误）。
#[derive(Debug, Clone)]
pub struct SkillPlan {
    /// `skills/` 下的目录名（包里的身份，也打算落成行名）。
    pub dir: String,
    /// 拼好的技能正文（`SKILL.md` + 其它文本文件）。
    pub content: String,
    pub description: Option<String>,
    /// 参与拼装的文件（相对技能目录，按拼装顺序）。
    pub files: Vec<String>,
    pub warnings: Vec<String>,
}

/// 一条 `mcpServers` 条目的原始值。解析与校验在 fan-out 里逐条做
/// （一条坏条目只影响它自己，不能拖垮整个安装）。
#[derive(Debug, Clone)]
pub struct McpEntryPlan {
    pub key: String,
    pub value: Value,
}

/// 通过校验的包：插件清单 + 各组件计划。**写库前**的一切都在这里。
#[derive(Debug, Clone)]
pub struct ValidatedPackage {
    pub manifest: PluginManifest,
    /// `mcp.json` 原文（`None` = 包里没有这个文件）。export 原样回写。
    pub mcp_document: Option<Value>,
    /// 实际读到的 mcp 文件相对包根的路径（canonical `mcp.json` / Claude `.mcp.json`）。
    pub mcp_path: Option<String>,
    pub readme: Option<String>,
    pub skills: Vec<SkillPlan>,
    pub mcp: Vec<McpEntryPlan>,
    /// `agents/*.md`（Claude/Codex/Cursor 方言）。
    pub subagents: Vec<SubagentPlan>,
    /// `plugin.json.secrets` 声明的凭据（安装前必须可解析）。
    pub secrets: Vec<SecretPlan>,
    /// 没有被建模的包根顶层条目（README 之外的 LICENSE / 扩展目录）。
    pub dropped_files: Vec<String>,
    /// 找到清单的方言：`canonical` / `claude` / `codex` / `cursor` / `bare`。
    pub dialect: &'static str,
    /// 整包规范化内容指纹（sha256，`sha256:<hex>`）。更新时写回 `plugins.content_hash`。
    pub content_hash: String,
    pub diagnostics: Vec<Diagnostic>,
}

impl ValidatedPackage {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.manifest.name
    }
}

/// 规范化内容指纹：manifest 原文 + mcp 原文 + README + 技能正文 + subagent 记录。
///
/// 数组都按稳定顺序（skills/subagents 在采集时已排序），JSON 走 serde_json 的
/// 确定性键序。目的不是可读性，而是"同内容同 hash、改一个字节就不同"。
fn content_hash(
    manifest: &PluginManifest,
    mcp_document: Option<&Value>,
    readme: Option<&str>,
    skills: &[SkillPlan],
    subagents: &[SubagentPlan],
) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(b"roostbot-plugin-v1\0");
    hasher.update(serde_json::to_vec(&manifest.to_value()).unwrap_or_default());
    hasher.update(b"\0");
    if let Some(document) = mcp_document {
        hasher.update(serde_json::to_vec(document).unwrap_or_default());
    }
    hasher.update(b"\0");
    if let Some(readme) = readme {
        hasher.update(readme.as_bytes());
    }
    hasher.update(b"\0");
    for skill in skills {
        hasher.update(skill.dir.as_bytes());
        hasher.update(b"\0");
        hasher.update(skill.content.as_bytes());
        hasher.update(b"\0");
    }
    for subagent in subagents {
        // 归一化后的整条记录都进 hash：只改 description / display_name 也算新内容，
        // 否则更新时会把"展示字段变了"误判成没变。
        hasher.update(subagent.key.as_bytes());
        hasher.update(b"\0");
        hasher.update(subagent.name.as_bytes());
        hasher.update(b"\0");
        hasher.update(subagent.display_name.as_bytes());
        hasher.update(b"\0");
        hasher.update(subagent.description.as_bytes());
        hasher.update(b"\0");
        hasher.update(subagent.instructions.as_bytes());
        hasher.update(b"\0");
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity("sha256:".len() + digest.len() * 2);
    out.push_str("sha256:");
    for byte in digest {
        use std::fmt::Write as _;
        write!(out, "{byte:02x}").expect("写 String 不会失败");
    }
    out
}

/// 解包 / 发现 / 清单校验的失败。全部映射成 **422**（可重试的是客户端的问题）。
#[derive(Debug, Clone)]
pub enum PackageError {
    /// 读不了归档（不是 zip / 不是 gzip、CRC 坏、超限、路径逃逸）。
    InvalidArchive(String),
    /// `plugin.json` 缺失 / 非法。
    InvalidManifest { field: String, reason: String },
    /// 一个归档里有多个插件（marketplace 仓库）→ 让客户端选 `subdir`。
    MultiplePlugins { candidates: Vec<String> },
}

impl From<ManifestError> for PackageError {
    fn from(err: ManifestError) -> Self {
        Self::InvalidManifest {
            field: err.field,
            reason: err.reason,
        }
    }
}

impl From<PackageError> for PluginError {
    fn from(err: PackageError) -> Self {
        match err {
            PackageError::InvalidArchive(reason) => PluginError::InvalidArchive { reason },
            PackageError::InvalidManifest { field, reason } => {
                PluginError::InvalidManifest { field, reason }
            }
            PackageError::MultiplePlugins { candidates } => {
                PluginError::MultiplePlugins { candidates }
            }
        }
    }
}

/// 解包并校验。`filename` 只作为第二个判据（magic 优先），`subdir` 选中子树。
pub fn validate_package(
    bytes: &[u8],
    filename: Option<&str>,
    subdir: Option<&str>,
) -> Result<ValidatedPackage, PackageError> {
    if bytes.is_empty() {
        return Err(PackageError::InvalidArchive("空文件".to_owned()));
    }
    let mut files = unpack(bytes, filename)?;
    if let Some(subdir) = subdir.map(str::trim).filter(|value| !value.is_empty()) {
        files = select_subdir(files, subdir)?;
    }
    validate_files(files, filename, subdir)
}

/// 校验一份已在内存里的包：内置包（`assets/plugins/<pack>/`）不经过归档，
/// 但必须走与上传 / URL 安装**完全相同**的发现、清单与组件校验。
pub fn validate_files(
    files: PackageFiles,
    filename: Option<&str>,
    subdir: Option<&str>,
) -> Result<ValidatedPackage, PackageError> {
    let root = discover_root(&files, filename, subdir)?;
    let manifest = match &root.manifest_path {
        Some(path) => {
            let manifest_bytes = files.get(path).ok_or_else(|| {
                PackageError::InvalidArchive("解包后找不到 plugin.json".to_owned())
            })?;
            let manifest = PluginManifest::parse_bytes(manifest_bytes)?;
            validate_manifest_extensions(&manifest)?;
            manifest
        }
        // 没有清单但有 SKILL.md：绑定成 bare skills 插件，名字从文件名/subdir 派生。
        None => bare_manifest(&root.root, filename, subdir),
    };

    let mcp_path = find_mcp_document(&files, &root.root);
    let McpDocument {
        document: mcp_document,
        entries: mcp_entries,
        diagnostics: mcp_diagnostics,
    } = parse_mcp_document(mcp_path.as_ref().and_then(|path| files.get(path)))?;

    let secrets = parse_declared_secrets(&manifest)?;
    validate_declared_files(&files, &root.root, &manifest)?;

    let mut diagnostics = mcp_diagnostics;
    let readme = read_readme(&files, &root.root, &mut diagnostics);
    let (mut skills, mut skill_diagnostics) = collect_skills(&files, &root.root);
    diagnostics.append(&mut skill_diagnostics);
    if root.manifest_path.is_none() {
        add_bare_root_skill(
            &files,
            &root.root,
            &manifest.name,
            &mut diagnostics,
            &mut skills,
        );
    }
    let (subagents, mut subagent_diagnostics) = collect_subagents(&files, &root.root);
    diagnostics.append(&mut subagent_diagnostics);
    let dropped_files = unmodeled_files(&files, &root.root);
    diagnostics.extend(dropped_files.iter().map(|target| {
        Diagnostic::new(
            "info",
            "plugin",
            target.clone(),
            "unmodeled_file",
            "这个顶层条目不在插件模型里（不影响安装）",
        )
    }));

    diagnostics.sort_by(|left, right| {
        left.scope
            .cmp(right.scope)
            .then_with(|| left.target.cmp(&right.target))
            .then_with(|| left.code.cmp(&right.code))
    });

    let content_hash = content_hash(
        &manifest,
        mcp_document.as_ref(),
        readme.as_deref(),
        &skills,
        &subagents,
    );

    Ok(ValidatedPackage {
        manifest,
        mcp_document,
        mcp_path,
        readme,
        skills,
        mcp: mcp_entries,
        subagents,
        secrets,
        dropped_files,
        dialect: root.dialect,
        content_hash,
        diagnostics,
    })
}

// ---------------------------------------------------------------- 解包

fn unpack(bytes: &[u8], filename: Option<&str>) -> Result<PackageFiles, PackageError> {
    let is_zip = bytes.starts_with(b"PK\x03\x04")
        || bytes.starts_with(b"PK\x05\x06")
        || bytes.starts_with(b"PK\x07\x08");
    let gzip = bytes.starts_with(&[0x1f, 0x8b]);
    if is_zip {
        return unpack_zip(bytes);
    }
    if gzip {
        return unpack_tgz(bytes);
    }
    // magic 判不出来时看扩展名：给一个更具体的错误，而不是笼统的"坏归档"。
    match filename {
        Some(name) if name.to_ascii_lowercase().ends_with(".zip") => unpack_zip(bytes),
        Some(name)
            if name.to_ascii_lowercase().ends_with(".tar.gz")
                || name.to_ascii_lowercase().ends_with(".tgz") =>
        {
            unpack_tgz(bytes)
        }
        _ => Err(PackageError::InvalidArchive(
            "无法识别的归档格式（只支持 zip / tar.gz）".to_owned(),
        )),
    }
}

fn unpack_zip(bytes: &[u8]) -> Result<PackageFiles, PackageError> {
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|err| PackageError::InvalidArchive(format!("zip 打不开: {err}")))?;
    let mut files = PackageFiles::new();
    let mut total = 0usize;
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|err| PackageError::InvalidArchive(format!("zip 条目损坏: {err}")))?;
        // 目录条目也要先过路径校验：跳过目录不能成为绕过 `..` 检查的旁路。
        let Some(path) = entry.enclosed_name() else {
            return Err(PackageError::InvalidArchive(format!(
                "zip 条目的路径逃出了包根: {}",
                entry
                    .name()
                    .map(std::borrow::Cow::into_owned)
                    .unwrap_or_default()
            )));
        };
        let raw_path = path.to_string_lossy().into_owned();
        let is_dir = entry.is_dir();
        // 代表包根自身的目录条目（`./`）归一化后没有路径段，跳过它是安全的。
        if is_dir && is_root_entry(&raw_path) {
            continue;
        }
        let Some(path) = safe_path(&raw_path) else {
            return Err(PackageError::InvalidArchive(format!(
                "zip 条目路径逃出了包根: {raw_path}"
            )));
        };
        if is_dir || is_ignored(&path) {
            continue;
        }
        let mut data = Vec::new();
        entry
            .read_to_end(&mut data)
            .map_err(|err| PackageError::InvalidArchive(format!("zip 条目读不了: {err}")))?;
        total = total.saturating_add(data.len());
        if total > MAX_UNPACKED_BYTES {
            return Err(PackageError::InvalidArchive(format!(
                "解包后超过 {MAX_UNPACKED_BYTES} 字节上限"
            )));
        }
        files.insert(path, data);
        if files.len() > MAX_PACKAGE_FILES {
            return Err(PackageError::InvalidArchive(format!(
                "包里的文件数超过 {MAX_PACKAGE_FILES}"
            )));
        }
    }
    Ok(files)
}

fn unpack_tgz(bytes: &[u8]) -> Result<PackageFiles, PackageError> {
    let decoder = flate2::read::GzDecoder::new(bytes);
    let mut archive = tar::Archive::new(decoder);
    let entries = archive
        .entries()
        .map_err(|err| PackageError::InvalidArchive(format!("tar 打不开: {err}")))?;
    let mut files = PackageFiles::new();
    let mut total = 0usize;
    for entry in entries {
        let mut entry =
            entry.map_err(|err| PackageError::InvalidArchive(format!("tar 条目损坏: {err}")))?;
        let entry_type = entry.header().entry_type();
        let path = entry
            .path()
            .map_err(|err| PackageError::InvalidArchive(format!("tar 条目路径坏了: {err}")))?
            .to_string_lossy()
            .into_owned();
        // 目录 / 链接等非文件条目也要先过路径校验：跳过它们不能绕过 `..` 检查。
        if entry_type.is_dir() && is_root_entry(&path) {
            continue;
        }
        let Some(path) = safe_path(&path) else {
            return Err(PackageError::InvalidArchive(format!(
                "tar 条目路径逃出了包根: {path}"
            )));
        };
        if !entry_type.is_file() || is_ignored(&path) {
            continue;
        }
        let mut data = Vec::new();
        entry
            .read_to_end(&mut data)
            .map_err(|err| PackageError::InvalidArchive(format!("tar 条目读不了: {err}")))?;
        total = total.saturating_add(data.len());
        if total > MAX_UNPACKED_BYTES {
            return Err(PackageError::InvalidArchive(format!(
                "解包后超过 {MAX_UNPACKED_BYTES} 字节上限"
            )));
        }
        files.insert(path, data);
        if files.len() > MAX_PACKAGE_FILES {
            return Err(PackageError::InvalidArchive(format!(
                "包里的文件数超过 {MAX_PACKAGE_FILES}"
            )));
        }
    }
    Ok(files)
}

/// 归一化路径：`/` 分隔、去掉空段与 `.`、拒绝 `..`。拒绝时返回 `None`。
fn safe_path(raw: &str) -> Option<String> {
    let raw = raw.replace('\\', "/");
    let mut parts = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// 操作系统 / 编辑器垃圾：不算"包里没建模的文件"，直接忽略。
fn is_ignored(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    path.starts_with("__MACOSX/") || name == ".DS_Store" || name.starts_with("._")
}

/// 代表包根自身的条目（`.` / `./` / 空）：归一化后没有路径段，跳过它是安全的。
fn is_root_entry(path: &str) -> bool {
    path.split('/').all(|part| part.is_empty() || part == ".")
}

fn select_subdir(files: PackageFiles, subdir: &str) -> Result<PackageFiles, PackageError> {
    let Some(prefix) = safe_path(subdir) else {
        return Err(PackageError::InvalidArchive(format!(
            "subdir 非法（不能含 ..）: {subdir}"
        )));
    };
    // forge 的 archive（GitHub / GitLab / Codeberg / Bitbucket）通常把整个仓库包在
    // 一个顶层目录里（`repo-main/…`）。tree URL 的 subdir 是相对**仓库根**的，
    // 所以先在归档根找；找不到再在唯一的顶层包装目录下找一次。
    let has_prefix = |prefix: &str| {
        let needle = format!("{prefix}/");
        files.keys().any(|path| path.starts_with(&needle))
    };
    let prefix = if has_prefix(&prefix) {
        prefix
    } else if let Some(top) = single_top_level_dir(&files) {
        let nested = format!("{top}/{prefix}");
        if has_prefix(&nested) {
            nested
        } else {
            return Err(PackageError::InvalidArchive(format!(
                "subdir 在包里不存在: {subdir}"
            )));
        }
    } else {
        return Err(PackageError::InvalidArchive(format!(
            "subdir 在包里不存在: {subdir}"
        )));
    };
    let prefix = format!("{prefix}/");
    let mut selected = PackageFiles::new();
    for (path, data) in files {
        if let Some(rest) = path.strip_prefix(&prefix) {
            selected.insert(rest.to_owned(), data);
        }
    }
    Ok(selected)
}

/// 归档里是否只有一个顶层目录且没有根文件；是则返回该目录名。
fn single_top_level_dir(files: &PackageFiles) -> Option<String> {
    let mut top: Option<&str> = None;
    for path in files.keys() {
        let (first, rest) = path.split_once('/')?;
        if first.is_empty() || rest.is_empty() {
            return None;
        }
        match top {
            None => top = Some(first),
            Some(existing) if existing != first => return None,
            Some(_) => {}
        }
    }
    top.map(str::to_owned)
}

// ---------------------------------------------------------------- 发现

/// 清单方言：canonical 在前；Claude / Codex / Cursor 的 dot-dir 变体都认。
///
/// 一个归档里同时出现多个清单仍是 `multiple_plugins`：调用方用 `subdir`
/// 选中其中一个，而不是让服务端猜"谁才是主插件"。
const MANIFEST_CANDIDATES: &[(&str, &str)] = &[
    ("plugin.json", "canonical"),
    (".claude-plugin/plugin.json", "claude"),
    (".codex-plugin/plugin.json", "codex"),
    (".cursor-plugin/plugin.json", "cursor"),
];

struct DiscoveredRoot {
    root: String,
    dialect: &'static str,
    /// `None` = 没有 manifest，但找到了 SKILL.md（bare skills）。
    manifest_path: Option<String>,
}

/// 找出包根：先找方言清单；没有清单但有 `SKILL.md` → bare skills。
fn discover_root(
    files: &PackageFiles,
    filename: Option<&str>,
    subdir: Option<&str>,
) -> Result<DiscoveredRoot, PackageError> {
    let mut found: Vec<(String, &'static str, String)> = Vec::new();
    for (candidate, dialect) in MANIFEST_CANDIDATES {
        for path in files.keys() {
            if !matches_manifest_candidate(path, candidate) {
                continue;
            }
            let root = path
                .strip_suffix(candidate)
                .unwrap_or_default()
                .trim_end_matches('/')
                .to_owned();
            found.push((root, dialect, path.clone()));
        }
    }
    found.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(right.1)));
    found.dedup_by(|left, right| left.0 == right.0);
    match found.len() {
        0 => {
            let Some(root) = bare_skill_root(files) else {
                return Err(PackageError::InvalidManifest {
                    field: "plugin.json".to_owned(),
                    reason: "归档里既没有 plugin.json（或方言清单），也没有 SKILL.md".to_owned(),
                });
            };
            let _ = (filename, subdir);
            Ok(DiscoveredRoot {
                root,
                dialect: "bare",
                manifest_path: None,
            })
        }
        1 => {
            let (root, dialect, manifest_path) = found.remove(0);
            Ok(DiscoveredRoot {
                root,
                dialect,
                manifest_path: Some(manifest_path),
            })
        }
        _ => Err(PackageError::MultiplePlugins {
            candidates: found
                .into_iter()
                .map(|(root, _, _)| {
                    if root.is_empty() {
                        ".".to_owned()
                    } else {
                        root
                    }
                })
                .collect(),
        }),
    }
}

/// 一个文件是否就是某个方言清单（canonical 不能把 dot-dir 清单当成根清单）。
fn matches_manifest_candidate(path: &str, candidate: &str) -> bool {
    if candidate == "plugin.json" {
        let Some(parent) = path.strip_suffix("/plugin.json") else {
            return path == "plugin.json";
        };
        let last = parent.rsplit('/').next().unwrap_or(parent);
        return !matches!(last, ".claude-plugin" | ".codex-plugin" | ".cursor-plugin");
    }
    path == candidate || path.ends_with(&format!("/{candidate}"))
}

/// 技能目录方言：canonical `skills/`，以及 Claude / Codex / Cursor 的变体。
const SKILL_DIRS: &[&str] = &[
    "skills/",
    ".claude/skills/",
    ".codex/skills/",
    ".cursor/skills/",
];

/// `…/<方言>/<name>/SKILL.md` 里包根（方言目录的父目录）的候选。
///
/// 同名路径可能被拆成不同写法的根（`.claude/skills/a/SKILL.md` 既可理解成
/// 根 `.claude` + `skills/`，也可理解成根 `` + `.claude/skills/`），取最深层的
/// 那个方言前缀，等价于取最浅的包根——它才是"技能的所属包"。
fn skill_layout_root(path: &str) -> Option<String> {
    let mut best: Option<String> = None;
    for prefix in SKILL_DIRS {
        let mut start = 0;
        while let Some(found) = path[start..].find(prefix) {
            let index = start + found;
            start = index + 1;
            // 前缀必须从包根开头或某个路径段开头算起（`myskills/` 不算）。
            if index > 0 && path.as_bytes()[index - 1] != b'/' {
                continue;
            }
            let rest = &path[index + prefix.len()..];
            let Some((name, tail)) = rest.split_once('/') else {
                continue;
            };
            if name.is_empty() || tail != "SKILL.md" {
                continue;
            }
            let root = &path[..index];
            let root = root.strip_suffix('/').unwrap_or(root);
            let depth = root.split('/').filter(|part| !part.is_empty()).count();
            let better = best.as_ref().is_none_or(|current| {
                let current_depth = current.split('/').filter(|part| !part.is_empty()).count();
                depth < current_depth || (depth == current_depth && root < current.as_str())
            });
            if better {
                best = Some(root.to_owned());
            }
        }
    }
    best
}

/// bare skills 的包根：优先根目录 / `skills/`；否则取最浅的 `SKILL.md` 父目录。
///
/// 带外层目录的包（`wrapper/skills/a/SKILL.md`、`wrapper/skills/b/SKILL.md`）
/// 必须把 `wrapper` 当包根：否则只能看到最浅那个 `SKILL.md` 的父目录，
/// 其余技能全部被丢掉。
fn bare_skill_root(files: &PackageFiles) -> Option<String> {
    if files.contains_key("SKILL.md") {
        return Some(String::new());
    }
    let mut roots: Vec<String> = Vec::new();
    for path in files.keys() {
        if let Some(root) = skill_layout_root(path)
            && !roots.contains(&root)
        {
            roots.push(root);
        }
    }
    if !roots.is_empty() {
        roots.sort_by(|left, right| {
            let left_depth = left.split('/').filter(|part| !part.is_empty()).count();
            let right_depth = right.split('/').filter(|part| !part.is_empty()).count();
            left_depth.cmp(&right_depth).then_with(|| left.cmp(right))
        });
        return roots.into_iter().next();
    }
    // canonical `skills/` 下更深一层的 `SKILL.md`（当补充文件用）仍按根包处理。
    if files
        .keys()
        .any(|path| path.starts_with("skills/") && path.ends_with("/SKILL.md"))
    {
        return Some(String::new());
    }
    let mut parents: Vec<String> = files
        .keys()
        .filter_map(|path| {
            path.strip_suffix("/SKILL.md")
                .filter(|parent| !parent.is_empty())
                .map(str::to_owned)
        })
        .collect();
    parents.sort_by_key(|parent| parent.split('/').count());
    parents.into_iter().next()
}

/// 没有清单时的合成清单：名字来自文件名 / subdir，版本 `0.0.0`。
fn bare_manifest(root: &str, filename: Option<&str>, subdir: Option<&str>) -> PluginManifest {
    let hint = subdir
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.rsplit('/').next().unwrap_or(value).to_owned())
        .or_else(|| {
            filename.map(|name| {
                name.trim()
                    .trim_end_matches(".tar.gz")
                    .trim_end_matches(".tgz")
                    .trim_end_matches(".zip")
                    .rsplit('/')
                    .next()
                    .unwrap_or(name)
                    .to_owned()
            })
        })
        .or_else(|| {
            root.rsplit('/')
                .next()
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let mut name = normalize_plugin_name(&hint);
    if name.is_empty() {
        "bare-skills".clone_into(&mut name);
    }
    let value = serde_json::json!({
        "name": name,
        "version": "0.0.0",
        "description": "bare skills package（没有 plugin.json，按 SKILL.md 安装）",
    });
    PluginManifest::parse(&value).expect("合成清单一定合法")
}

/// 文件名 → 插件名：小写、非法字符换成 `-`、折叠连续的 `-`。
fn normalize_plugin_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_dash = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 64 {
            break;
        }
    }
    out.trim_matches('-').to_owned()
}

/// bare 包里的根 `SKILL.md` 不是 `skills/<dir>/`，单独补一条技能计划。
fn add_bare_root_skill(
    files: &PackageFiles,
    root: &str,
    package_name: &str,
    diagnostics: &mut Vec<Diagnostic>,
    skills: &mut Vec<SkillPlan>,
) {
    if skills.iter().any(|skill| skill.dir == package_name) {
        return;
    }
    let path = join(root, "SKILL.md");
    let Some(bytes) = files.get(&path) else {
        return;
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        diagnostics.push(Diagnostic::new(
            "warning",
            "skill",
            package_name.to_owned(),
            "binary_file_skipped",
            "SKILL.md 不是 UTF-8 文本，已跳过",
        ));
        return;
    };
    skills.push(SkillPlan {
        dir: package_name.to_owned(),
        content: text.to_owned(),
        description: skill_description(text),
        files: vec!["SKILL.md".to_owned()],
        warnings: Vec::new(),
    });
    skills.sort_by(|left, right| left.dir.cmp(&right.dir));
}

/// 找到 mcp 文件：canonical `mcp.json`，其次 Claude / Cursor / Codex 变体。
fn find_mcp_document(files: &PackageFiles, root: &str) -> Option<String> {
    const CANDIDATES: &[&str] = &[
        "mcp.json",
        ".mcp.json",
        ".claude-plugin/mcp.json",
        ".cursor/mcp.json",
        ".codex/mcp.json",
    ];
    CANDIDATES
        .iter()
        .map(|candidate| join(root, candidate))
        .find(|path| files.contains_key(path))
}

fn join(root: &str, name: &str) -> String {
    if root.is_empty() {
        name.to_owned()
    } else {
        format!("{root}/{name}")
    }
}

/// 包根下的相对路径；不在根下返回 `None`。
fn under<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    if root.is_empty() {
        return Some(path);
    }
    path.strip_prefix(root)?.strip_prefix('/')
}

// ---------------------------------------------------------------- mcp.json

struct McpDocument {
    document: Option<Value>,
    entries: Vec<McpEntryPlan>,
    diagnostics: Vec<Diagnostic>,
}

fn parse_mcp_document(bytes: Option<&Vec<u8>>) -> Result<McpDocument, PackageError> {
    let Some(bytes) = bytes else {
        return Ok(McpDocument {
            document: None,
            entries: Vec::new(),
            diagnostics: Vec::new(),
        });
    };
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(PackageError::InvalidManifest {
            field: "mcp.json".to_owned(),
            reason: format!("mcp.json 超过 {MAX_MANIFEST_BYTES} 字节上限"),
        });
    }
    let document: Value =
        serde_json::from_slice(bytes).map_err(|err| PackageError::InvalidManifest {
            field: "mcp.json".to_owned(),
            reason: format!("不是合法 JSON: {err}"),
        })?;
    let object = document
        .as_object()
        .ok_or_else(|| PackageError::InvalidManifest {
            field: "mcp.json".to_owned(),
            reason: "mcp.json 必须是 JSON 对象".to_owned(),
        })?;
    // closed schema：顶层只认识 mcpServers 与 $schema。拼错/未来的字段
    // 不能悄悄被忽略——安装器要么理解它，要么拒绝整包。
    for key in object.keys() {
        if !matches!(key.as_str(), "mcpServers" | "$schema") {
            return Err(PackageError::InvalidManifest {
                field: format!("mcp.json.{key}"),
                reason: "closed schema：未知顶层字段（只允许 mcpServers / $schema）".to_owned(),
            });
        }
    }
    let mut entries = Vec::new();
    let diagnostics = Vec::new();
    match object.get("mcpServers") {
        None | Some(Value::Null) => {}
        Some(Value::Object(servers)) => {
            for (key, value) in servers {
                let entry = value
                    .as_object()
                    .ok_or_else(|| PackageError::InvalidManifest {
                        field: format!("mcpServers.{key}"),
                        reason: "条目必须是 JSON 对象".to_owned(),
                    })?;
                validate_mcp_entry_schema(key, entry)?;
                entries.push(McpEntryPlan {
                    key: key.clone(),
                    value: value.clone(),
                });
            }
        }
        Some(_) => {
            return Err(PackageError::InvalidManifest {
                field: "mcpServers".to_owned(),
                reason: "mcpServers 必须是对象（server 名 → 配置）".to_owned(),
            });
        }
    }
    entries.sort_by(|left, right| left.key.cmp(&right.key));
    Ok(McpDocument {
        document: Some(document),
        entries,
        diagnostics,
    })
}

/// 单条 MCP 配置的 closed schema。
///
/// **结构错误是 fatal（整包拒绝）**：未知字段、错误的类型、env/header 的值既不是
/// 字符串也不是 secret 绑定。名字 / command / url 的语义错误留给 fan-out 做
/// 组件级 `invalid`（一条坏条目不拖垮整包）。
fn validate_mcp_entry_schema(
    key: &str,
    entry: &serde_json::Map<String, Value>,
) -> Result<(), PackageError> {
    const ALLOWED: &[&str] = &[
        "type",
        "transport",
        "command",
        "args",
        "env",
        "url",
        "headers",
        "description",
    ];
    for field in entry.keys() {
        if !ALLOWED.contains(&field.as_str()) {
            return Err(PackageError::InvalidManifest {
                field: format!("mcpServers.{key}.{field}"),
                reason: "closed schema：未知字段".to_owned(),
            });
        }
    }
    for field in ["type", "transport", "command", "url", "description"] {
        if let Some(value) = entry.get(field)
            && !value.is_null()
            && !value.is_string()
        {
            return Err(PackageError::InvalidManifest {
                field: format!("mcpServers.{key}.{field}"),
                reason: "必须是字符串".to_owned(),
            });
        }
    }
    if let Some(value) = entry.get("args")
        && !value.is_null()
        && !value
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string))
    {
        return Err(PackageError::InvalidManifest {
            field: format!("mcpServers.{key}.args"),
            reason: "必须是字符串数组".to_owned(),
        });
    }
    for field in ["env", "headers"] {
        let Some(value) = entry.get(field) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        let Some(map) = value.as_object() else {
            return Err(PackageError::InvalidManifest {
                field: format!("mcpServers.{key}.{field}"),
                reason: "必须是对象（键名 → 值）".to_owned(),
            });
        };
        for (name, value) in map {
            let ok = value.is_null() || value.is_string() || is_secret_binding(value);
            if !ok {
                return Err(PackageError::InvalidManifest {
                    field: format!("mcpServers.{key}.{field}.{name}"),
                    reason: "值必须是字符串或 {\"secret\": \"NAME\"} 绑定".to_owned(),
                });
            }
        }
    }
    Ok(())
}

/// `{"secret": "NAME"}` / `{"$secret": "NAME"}`：显式凭据绑定（不存明文）。
pub(crate) fn is_secret_binding(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    if object.len() != 1 {
        return false;
    }
    object
        .get("secret")
        .or_else(|| object.get("$secret"))
        .is_some_and(Value::is_string)
}

/// 声明式凭据：`plugin.json.secrets[]`。
fn parse_declared_secrets(manifest: &PluginManifest) -> Result<Vec<SecretPlan>, PackageError> {
    let Some(value) = manifest.to_value().get("secrets").cloned() else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let items = value
        .as_array()
        .ok_or_else(|| PackageError::InvalidManifest {
            field: "secrets".to_owned(),
            reason: "必须是数组".to_owned(),
        })?;
    let mut plans = Vec::with_capacity(items.len());
    let mut seen = std::collections::BTreeSet::new();
    for (index, item) in items.iter().enumerate() {
        let object = item
            .as_object()
            .ok_or_else(|| PackageError::InvalidManifest {
                field: format!("secrets[{index}]"),
                reason: "必须是对象".to_owned(),
            })?;
        for field in object.keys() {
            if !matches!(
                field.as_str(),
                "name" | "label" | "description" | "docs_url" | "regex"
            ) {
                return Err(PackageError::InvalidManifest {
                    field: format!("secrets[{index}].{field}"),
                    reason: "closed schema：未知字段".to_owned(),
                });
            }
        }
        let name = object
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| PackageError::InvalidManifest {
                field: format!("secrets[{index}].name"),
                reason: "必填".to_owned(),
            })?;
        if !valid_secret_name(name) {
            return Err(PackageError::InvalidManifest {
                field: format!("secrets[{index}].name"),
                reason: "secret 名必须匹配 ^[A-Za-z_][A-Za-z0-9_.-]{0,63}$".to_owned(),
            });
        }
        if !seen.insert(name.to_owned()) {
            return Err(PackageError::InvalidManifest {
                field: "secrets".to_owned(),
                reason: format!("secret 名重复: {name}"),
            });
        }
        let optional = |field: &str| {
            object
                .get(field)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        plans.push(SecretPlan {
            name: name.to_owned(),
            label: optional("label").unwrap_or_else(|| name.to_owned()),
            description: optional("description").unwrap_or_default(),
            docs_url: optional("docs_url"),
            regex: optional("regex"),
        });
    }
    Ok(plans)
}

fn valid_secret_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    name.len() <= 64
        && (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
}

/// `plugin.json.extensions`：必须是对象；未知扩展只记 info（方言会继续演进）。
fn validate_manifest_extensions(manifest: &PluginManifest) -> Result<(), PackageError> {
    let Some(value) = manifest.to_value().get("extensions").cloned() else {
        return Ok(());
    };
    if value.is_null() {
        return Ok(());
    }
    if !value.is_object() {
        return Err(PackageError::InvalidManifest {
            field: "extensions".to_owned(),
            reason: "必须是对象".to_owned(),
        });
    }
    Ok(())
}

/// `plugin.json.files`：声明包内必须存在的文件（相对包根，白名单）。
fn validate_declared_files(
    files: &PackageFiles,
    root: &str,
    manifest: &PluginManifest,
) -> Result<(), PackageError> {
    let Some(value) = manifest.to_value().get("files").cloned() else {
        return Ok(());
    };
    if value.is_null() {
        return Ok(());
    }
    let items = value
        .as_array()
        .ok_or_else(|| PackageError::InvalidManifest {
            field: "files".to_owned(),
            reason: "必须是字符串数组".to_owned(),
        })?;
    for (index, item) in items.iter().enumerate() {
        let raw = item.as_str().ok_or_else(|| PackageError::InvalidManifest {
            field: format!("files[{index}]"),
            reason: "必须是字符串".to_owned(),
        })?;
        let Some(path) = safe_path(raw) else {
            return Err(PackageError::InvalidManifest {
                field: format!("files[{index}]"),
                reason: "路径非法（不能含 ..）".to_owned(),
            });
        };
        if !files.contains_key(&join(root, &path)) {
            return Err(PackageError::InvalidManifest {
                field: format!("files[{index}]"),
                reason: format!("包内不存在: {raw}"),
            });
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- README

fn read_readme(
    files: &PackageFiles,
    root: &str,
    diagnostics: &mut Vec<Diagnostic>,
) -> Option<String> {
    let path = join(root, "README.md");
    let bytes = files.get(&path)?;
    if let Ok(text) = std::str::from_utf8(bytes) {
        return Some(text.chars().take(MAX_README_BYTES).collect());
    }
    diagnostics.push(Diagnostic::new(
        "warning",
        "file",
        "README.md",
        "not_utf8",
        "README.md 不是 UTF-8，导出时不会带上它",
    ));
    None
}

// ---------------------------------------------------------------- skills/

fn collect_skills(files: &PackageFiles, root: &str) -> (Vec<SkillPlan>, Vec<Diagnostic>) {
    /// 一个技能目录内的文件：`(相对技能目录的路径, 字节)`。
    type SkillEntries<'a> = Vec<(String, &'a Vec<u8>)>;
    /// `(技能目录名, 方言布局序号) → 该目录的文件`。
    type GroupedSkillEntries<'a> = BTreeMap<(String, usize), SkillEntries<'a>>;

    // 不能直接按目录名合并：`skills/review/` 与 `.claude/skills/review/` 是两个
    // 完整目录，拼在一起会得到一个主文件被另一个覆盖、补充文件串味的混合体。
    let mut grouped: GroupedSkillEntries = BTreeMap::new();
    for (path, data) in files {
        let Some(rel) = under(path, root) else {
            continue;
        };
        let Some((layout, rest)) = SKILL_DIRS
            .iter()
            .enumerate()
            .find_map(|(layout, prefix)| rel.strip_prefix(*prefix).map(|rest| (layout, rest)))
        else {
            continue;
        };
        let mut parts = rest.splitn(2, '/');
        let dir = parts.next().unwrap_or_default();
        let file = parts.next().unwrap_or_default();
        if dir.is_empty() || file.is_empty() || file.ends_with('/') {
            continue;
        }
        grouped
            .entry((dir.to_owned(), layout))
            .or_default()
            .push((file.to_owned(), data));
    }

    let mut diagnostics = Vec::new();
    // dir → [(方言布局序号, 计划)]：同名技能只保留一个完整目录，其余记 warning 丢掉。
    let mut by_dir: BTreeMap<String, Vec<(usize, SkillPlan)>> = BTreeMap::new();
    for ((dir, layout), entries) in grouped {
        let plan = build_skill_plan(dir, entries, &mut diagnostics);
        by_dir
            .entry(plan.dir.clone())
            .or_default()
            .push((layout, plan));
    }
    let mut plans = Vec::with_capacity(by_dir.len());
    for (dir, mut candidates) in by_dir {
        // 有 SKILL.md 的目录优先；都完整时按方言顺序（canonical `skills/` 在前）。
        candidates.sort_by(|(left_layout, left), (right_layout, right)| {
            let left_main = left.files.iter().any(|file| file == "SKILL.md");
            let right_main = right.files.iter().any(|file| file == "SKILL.md");
            right_main
                .cmp(&left_main)
                .then_with(|| left_layout.cmp(right_layout))
        });
        let (kept_layout, kept) = candidates.remove(0);
        for (layout, _) in candidates {
            diagnostics.push(Diagnostic::new(
                "warning",
                "skill",
                dir.clone(),
                "skill_layout_conflict",
                format!(
                    "同名技能目录同时在 {} 与 {} 下出现，已忽略后者的副本（同名冲突只保留一个完整目录）",
                    SKILL_DIRS[kept_layout], SKILL_DIRS[layout]
                ),
            ));
        }
        plans.push(kept);
    }
    plans.sort_by(|left, right| left.dir.cmp(&right.dir));
    (plans, diagnostics)
}

/// 把一个完整技能目录（`SKILL.md` + 补充文件）拼成一条计划。
fn build_skill_plan(
    dir: String,
    mut entries: Vec<(String, &Vec<u8>)>,
    diagnostics: &mut Vec<Diagnostic>,
) -> SkillPlan {
    entries.sort_by(|left, right| {
        // SKILL.md 永远最先；其余按路径排序（稳定、可复现）。
        let left_main = left.0 == "SKILL.md";
        let right_main = right.0 == "SKILL.md";
        right_main
            .cmp(&left_main)
            .then_with(|| left.0.cmp(&right.0))
    });
    let mut main = String::new();
    let mut extras = String::new();
    let mut used = Vec::new();
    let mut warnings = Vec::new();
    let mut description = None;

    for (file, data) in entries {
        let Ok(text) = std::str::from_utf8(data) else {
            let warning = format!("{file} 不是 UTF-8 文本，已跳过");
            warnings.push(warning.clone());
            diagnostics.push(Diagnostic::new(
                "warning",
                "skill",
                dir.clone(),
                "binary_file_skipped",
                warning,
            ));
            continue;
        };
        if file == "SKILL.md" {
            text.clone_into(&mut main);
            description = skill_description(text);
        } else {
            if !extras.is_empty() {
                extras.push('\n');
            }
            extras.push_str("\n<!-- file: ");
            extras.push_str(&file);
            extras.push_str(" -->\n\n");
            extras.push_str(text);
            extras.push('\n');
        }
        used.push(file);
    }

    let content = format!("{main}{extras}");
    SkillPlan {
        dir,
        content,
        description,
        files: used,
        warnings,
    }
}

/// 收集 `agents/<name>.md`（Claude / Codex / Cursor 方言）。
///
/// 一个文件 = 一个 subagent。frontmatter 只认 `name` / `description` /
/// `display_name` 三个键（不引入 YAML 依赖）；其余键（tools/model/color…）
/// 属于运行配置，v1 不落库，留一条 warning。
fn collect_subagents(files: &PackageFiles, root: &str) -> (Vec<SubagentPlan>, Vec<Diagnostic>) {
    const AGENT_DIRS: &[&str] = &[
        "agents/",
        ".claude/agents/",
        ".codex/agents/",
        ".cursor/agents/",
    ];
    let mut plans = Vec::new();
    let mut diagnostics = Vec::new();
    for (path, bytes) in files {
        let Some(rel) = under(path, root) else {
            continue;
        };
        let Some(rest) = AGENT_DIRS
            .iter()
            .find_map(|prefix| rel.strip_prefix(*prefix))
        else {
            continue;
        };
        if rest.contains('/') || !rest.ends_with(".md") {
            continue;
        }
        let key = rest.trim_end_matches(".md").to_owned();
        let Ok(text) = std::str::from_utf8(bytes) else {
            diagnostics.push(Diagnostic::new(
                "warning",
                "subagent",
                key,
                "binary_file_skipped",
                "subagent 文件不是 UTF-8 文本，已跳过",
            ));
            continue;
        };
        let (front, body) = split_front_matter(text);
        let front_name = front
            .as_deref()
            .and_then(|front| front_value(front, "name"));
        let display_name = front
            .as_deref()
            .and_then(|front| front_value(front, "display_name"))
            .or_else(|| front_name.clone())
            .unwrap_or_else(|| key.clone());
        let description = front
            .as_deref()
            .and_then(|front| front_value(front, "description"))
            .unwrap_or_default();
        let raw_name = front_name.unwrap_or_else(|| key.clone());
        let name = normalize_subagent_name(&raw_name);
        let renamed = name != raw_name;
        let mut warnings = Vec::new();
        if description.trim().is_empty() {
            warnings.push("subagent 没有 description".to_owned());
        }
        if body.trim().is_empty() {
            warnings.push("subagent 没有正文（instructions 为空）".to_owned());
        }
        if let Some(front) = &front {
            let ignored: Vec<&str> = front
                .lines()
                .filter_map(|line| line.split_once(':').map(|(key, _)| key.trim()))
                .filter(|key| {
                    !matches!(*key, "name" | "description" | "display_name")
                        && !key.is_empty()
                        && !key.starts_with('#')
                })
                .collect();
            if !ignored.is_empty() {
                warnings.push(format!(
                    "frontmatter 的 {} 不在 v1 模型里（忽略）",
                    ignored.join(", ")
                ));
            }
        }
        for warning in &warnings {
            diagnostics.push(Diagnostic::new(
                "warning",
                "subagent",
                key.clone(),
                "subagent_field_ignored",
                warning.clone(),
            ));
        }
        plans.push(SubagentPlan {
            key,
            name,
            renamed,
            display_name,
            description,
            instructions: body.trim_start_matches(['\r', '\n']).to_owned(),
            warnings,
        });
    }
    plans.sort_by(|left, right| left.key.cmp(&right.key));
    (plans, diagnostics)
}

/// 拆 YAML front matter：只认文件开头 **独立成行** 的 `---` 包裹的一段（兼容 CRLF）。
///
/// 不能用 `find("\n---")`：那会把 `---note` 这种正文开头的行当成 frontmatter 起点，
/// 也会把正文里的 `\n---foo` 当成结束分隔符。找不到结束分隔符时整段当正文。
fn split_front_matter(text: &str) -> (Option<String>, &str) {
    let Some(first_break) = text.find('\n') else {
        return (None, text);
    };
    if text[..first_break].trim() != "---" {
        return (None, text);
    }
    let content_start = first_break + 1;
    let mut line_start = content_start;
    loop {
        let (line_end, next_start) = match text[line_start..].find('\n') {
            Some(index) => (line_start + index, line_start + index + 1),
            None => (text.len(), text.len() + 1),
        };
        if text[line_start..line_end].trim() == "---" {
            let front = text[content_start..line_start].trim_start_matches(['\r', '\n']);
            let body = if next_start > text.len() {
                ""
            } else {
                &text[next_start..]
            };
            return (Some(front.to_owned()), body);
        }
        if next_start > text.len() {
            return (None, text);
        }
        line_start = next_start;
    }
}

/// frontmatter 的 `key: value`（值去掉引号；只取第一行）。
fn front_value(front: &str, field: &str) -> Option<String> {
    front.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim() != field {
            return None;
        }
        let value = value.trim().trim_matches('"').trim_matches('\'');
        (!value.is_empty()).then(|| value.to_owned())
    })
}

/// subagent 名字归一化：小写，非法字符换成 `-`，折叠连续 `-`，最多 64。
fn normalize_subagent_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_dash = false;
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || lower == '_' {
            out.push(lower);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 64 {
            break;
        }
    }
    let out = out.trim_matches('-').to_owned();
    if out.is_empty() {
        "subagent".to_owned()
    } else {
        out
    }
}

/// 从 SKILL.md 里取一句描述：YAML front matter 的 `description:`，否则第一个标题。
fn skill_description(text: &str) -> Option<String> {
    let mut lines = text.lines();
    if lines.next().is_some_and(|line| line.trim() == "---") {
        for line in lines {
            let line = line.trim();
            if line == "---" {
                break;
            }
            if let Some(rest) = line.strip_prefix("description:") {
                let value = rest.trim().trim_matches('"').trim_matches('\'').trim();
                if !value.is_empty() {
                    return Some(value.chars().take(500).collect());
                }
            }
        }
    }
    text.lines()
        .find_map(|line| line.strip_prefix('#').map(str::trim))
        .filter(|line| !line.is_empty())
        .map(|line| line.chars().take(500).collect())
}

// ---------------------------------------------------------------- 其它文件

/// 没有被建模的包根顶层条目（README / LICENSE / 扩展目录），报 info 不报错。
fn unmodeled_files(files: &PackageFiles, root: &str) -> Vec<String> {
    let mut targets = Vec::new();
    for path in files.keys() {
        let Some(rel) = under(path, root) else {
            continue;
        };
        let top = rel.split('/').next().unwrap_or(rel);
        let modeled = rel == "plugin.json"
            || rel == "mcp.json"
            || rel == ".mcp.json"
            || rel == "README.md"
            || rel == "SKILL.md"
            || rel.starts_with("skills/")
            || rel.starts_with("agents/")
            || rel.starts_with(".claude-plugin/")
            || rel.starts_with(".codex-plugin/")
            || rel.starts_with(".cursor-plugin/")
            || rel.starts_with(".claude/skills/")
            || rel.starts_with(".claude/agents/")
            || rel.starts_with(".codex/skills/")
            || rel.starts_with(".codex/agents/")
            || rel.starts_with(".cursor/skills/")
            || rel.starts_with(".cursor/agents/")
            || rel == ".cursor/mcp.json"
            || rel == ".codex/mcp.json";
        if !modeled && !targets.iter().any(|seen: &String| seen == top) {
            targets.push(top.to_owned());
        }
    }
    targets.sort();
    targets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_normalization_rejects_traversal() {
        assert_eq!(safe_path("a/b/c").as_deref(), Some("a/b/c"));
        assert_eq!(safe_path("./a//b").as_deref(), Some("a/b"));
        assert_eq!(safe_path("a/../b"), None);
        assert_eq!(safe_path("../plugin.json"), None);
        assert!(is_ignored("__MACOSX/._x"));
        assert!(is_ignored(".DS_Store"));
        assert!(!is_ignored("skills/x/SKILL.md"));
        assert!(is_root_entry("./") && is_root_entry(".") && is_root_entry(""));
        assert!(!is_root_entry("../evil/"));
    }

    fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write as _;
        let mut buffer = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buffer);
            for (path, data) in entries {
                zip.start_file(*path, zip::write::SimpleFileOptions::default())
                    .expect("写 zip 条目");
                zip.write_all(data).expect("写 zip 内容");
            }
            zip.finish().expect("收口 zip");
        }
        buffer.into_inner()
    }

    /// 一个带合法清单 + 指定目录条目的 zip。
    fn zip_with_directory(dir_name: &str) -> Vec<u8> {
        use std::io::Write as _;
        let mut buffer = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buffer);
            zip.start_file("plugin.json", zip::write::SimpleFileOptions::default())
                .expect("写 zip 条目");
            zip.write_all(br#"{"name":"pack","version":"1.0.0"}"#)
                .expect("写 zip 内容");
            zip.add_directory(dir_name, zip::write::SimpleFileOptions::default())
                .expect("写 zip 目录条目");
            zip.finish().expect("收口 zip");
        }
        buffer.into_inner()
    }

    /// 直接写 tar 条目名：绕过 tar crate 对 `..` 的写入保护（测试恶意归档用）。
    fn set_tar_name(header: &mut tar::Header, path: &str) {
        header.as_old_mut().name = [0; 100];
        let bytes = path.as_bytes();
        assert!(bytes.len() < 100, "测试路径必须塞得进 tar name 字段");
        header.as_old_mut().name[..bytes.len()].copy_from_slice(bytes);
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(bytes).expect("gzip 内容");
        encoder.finish().expect("收口 gzip")
    }

    /// 一个带合法清单 + 指定目录条目的 tar.gz。
    fn tgz_with_directory(dir_name: &str) -> Vec<u8> {
        let manifest = br#"{"name":"pack","version":"1.0.0"}"#;
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let mut file = tar::Header::new_gnu();
            set_tar_name(&mut file, "plugin.json");
            file.set_size(manifest.len() as u64);
            file.set_mode(0o644);
            file.set_cksum();
            builder.append(&file, &manifest[..]).expect("写清单条目");
            let mut dir = tar::Header::new_gnu();
            set_tar_name(&mut dir, dir_name);
            dir.set_size(0);
            dir.set_mode(0o755);
            dir.set_entry_type(tar::EntryType::Directory);
            dir.set_cksum();
            builder
                .append(&dir, std::io::empty())
                .expect("写 tar 目录条目");
            builder.finish().expect("收口 tar");
        }
        gzip(&tar_bytes)
    }

    #[test]
    fn bare_skills_package_gets_a_synthetic_manifest() {
        let bytes = zip_of(&[("SKILL.md", b"# Review\n\nreview diffs\n")]);
        let package = validate_package(&bytes, Some("review.zip"), None).expect("bare skills");
        assert_eq!(package.dialect, "bare");
        assert_eq!(package.name(), "review");
        assert_eq!(package.manifest.version, "0.0.0");
        assert_eq!(package.skills.len(), 1);
        assert_eq!(package.skills[0].dir, "review");
        assert!(package.content_hash.starts_with("sha256:"));
    }

    #[test]
    fn claude_dialect_layout_is_discovered() {
        let bytes = zip_of(&[
            (
                ".claude-plugin/plugin.json",
                br#"{"name":"claude-pack","version":"1.0.0"}"#,
            ),
            (
                ".mcp.json",
                br#"{"mcpServers":{"x":{"type":"stdio","command":"npx"}}}"#,
            ),
            ("skills/review/SKILL.md", b"# Review\n"),
            (
                "agents/reviewer.md",
                b"---\nname: Reviewer\ndescription: reviews\n---\n\nDo it.\n",
            ),
        ]);
        let package = validate_package(&bytes, Some("pack.zip"), None).expect("claude dialect");
        assert_eq!(package.dialect, "claude");
        assert_eq!(package.name(), "claude-pack");
        assert_eq!(package.skills.len(), 1);
        assert_eq!(package.mcp.len(), 1);
        assert_eq!(package.subagents.len(), 1);
        assert_eq!(package.subagents[0].name, "reviewer");
        assert!(package.subagents[0].renamed, "Reviewer → reviewer");
    }

    #[test]
    fn closed_mcp_schema_rejects_unknown_fields() {
        let bytes = zip_of(&[
            ("plugin.json", br#"{"name":"pack","version":"1.0.0"}"#),
            (
                "mcp.json",
                br#"{"mcpServers":{"x":{"type":"stdio","command":"npx","bogus":1}}}"#,
            ),
        ]);
        let err = validate_package(&bytes, Some("pack.zip"), None).expect_err("unknown field");
        assert!(matches!(err, PackageError::InvalidManifest { .. }));
    }

    #[test]
    fn declared_files_must_exist() {
        let bytes = zip_of(&[(
            "plugin.json",
            br#"{"name":"pack","version":"1.0.0","files":["missing.md"]}"#,
        )]);
        let err = validate_package(&bytes, Some("pack.zip"), None).expect_err("missing file");
        assert!(matches!(err, PackageError::InvalidManifest { .. }));
    }

    #[test]
    fn content_hash_changes_with_content() {
        let one = zip_of(&[
            ("plugin.json", br#"{"name":"pack","version":"1.0.0"}"#),
            ("skills/a/SKILL.md", b"# A\n"),
        ]);
        let two = zip_of(&[
            ("plugin.json", br#"{"name":"pack","version":"1.0.0"}"#),
            ("skills/a/SKILL.md", b"# A changed\n"),
        ]);
        let one = validate_package(&one, Some("pack.zip"), None).expect("one");
        let two = validate_package(&two, Some("pack.zip"), None).expect("two");
        assert_ne!(one.content_hash, two.content_hash);
    }

    #[test]
    fn subdir_is_relative_to_a_single_wrapper_directory() {
        // forge 的 archive 把仓库包在 `<repo>-<ref>/` 里；tree URL 的 subdir
        // 相对仓库根，应能在唯一顶层目录下再找一次。
        let bytes = zip_of(&[
            (
                "repo-main/assets/plugins/a-share/plugin.json",
                br#"{"name":"a-share","version":"1.0.0"}"#,
            ),
            (
                "repo-main/assets/plugins/a-share/skills/x/SKILL.md",
                b"# X\n",
            ),
            (
                "repo-main/assets/plugins/other/plugin.json",
                br#"{"name":"other","version":"1.0.0"}"#,
            ),
        ]);
        let package = validate_package(
            &bytes,
            Some("repo-main.zip"),
            Some("assets/plugins/a-share"),
        )
        .expect("wrapper-relative subdir");
        assert_eq!(package.name(), "a-share");
        assert_eq!(package.skills.len(), 1);

        // 显式把包装目录写进 subdir 也工作（前端从 multiple_plugins candidates 回填）。
        let package = validate_package(
            &bytes,
            Some("repo-main.zip"),
            Some("repo-main/assets/plugins/a-share"),
        )
        .expect("full-path subdir");
        assert_eq!(package.name(), "a-share");

        let err = validate_package(&bytes, Some("repo-main.zip"), Some("does/not/exist"))
            .expect_err("不存在的 subdir");
        assert!(matches!(err, PackageError::InvalidArchive(_)));
    }

    #[test]
    fn path_traversal_in_zip_is_fatal() {
        let bytes = zip_of(&[("../evil.txt", b"x")]);
        let err = validate_package(&bytes, Some("evil.zip"), None).expect_err("traversal");
        assert!(matches!(err, PackageError::InvalidArchive(_)));
    }

    #[test]
    fn skill_description_prefers_front_matter() {
        assert_eq!(
            skill_description("---\ndescription: 帮我审查 diff\n---\n# 标题\n").as_deref(),
            Some("帮我审查 diff")
        );
        assert_eq!(
            skill_description("# 只有标题\n\n正文").as_deref(),
            Some("只有标题")
        );
        assert_eq!(skill_description("正文"), None);
    }

    #[test]
    fn content_hash_covers_subagent_description_and_display_name() {
        fn package_with(front_matter: &[u8]) -> Vec<u8> {
            zip_of(&[
                ("plugin.json", br#"{"name":"pack","version":"1.0.0"}"#),
                ("agents/reviewer.md", front_matter),
            ])
        }
        let bytes =
            package_with(b"---\nname: reviewer\ndescription: reviews code\n---\n\nReview it.\n");
        let base = validate_package(&bytes, Some("pack.zip"), None).expect("base");
        let again = validate_package(&bytes, Some("pack.zip"), None).expect("again");
        assert_eq!(
            base.content_hash, again.content_hash,
            "同一记录重复计算必须稳定"
        );

        let bytes =
            package_with(b"---\nname: reviewer\ndescription: reviews docs\n---\n\nReview it.\n");
        let description = validate_package(&bytes, Some("pack.zip"), None).expect("description");
        assert_ne!(
            base.content_hash, description.content_hash,
            "只改 description 也要换 hash"
        );

        let bytes = package_with(
            b"---\nname: reviewer\ndisplay_name: Reviewer Two\ndescription: reviews code\n---\n\nReview it.\n",
        );
        let display_name = validate_package(&bytes, Some("pack.zip"), None).expect("display_name");
        assert_ne!(
            base.content_hash, display_name.content_hash,
            "只改 display_name 也要换 hash"
        );
    }

    #[test]
    fn archive_directory_entry_path_traversal_is_fatal() {
        for bytes in [
            zip_with_directory("../evil/"),
            tgz_with_directory("../evil/"),
        ] {
            let err = validate_package(&bytes, Some("evil.zip"), None)
                .expect_err("含 ../ 目录条目的归档必须整包拒绝");
            assert!(matches!(err, PackageError::InvalidArchive(_)), "{err:?}");
        }
    }

    #[test]
    fn root_directory_entries_are_not_treated_as_traversal() {
        // 正常归档会带代表包根的 "./" 目录条目；它归一化后没有路径段，不能当逃逸。
        for bytes in [zip_with_directory("./"), tgz_with_directory("./")] {
            let package =
                validate_package(&bytes, Some("pack.zip"), None).expect("根目录条目应被忽略");
            assert_eq!(package.name(), "pack");
        }
    }

    #[test]
    fn wrapped_bare_package_installs_every_skill() {
        let bytes = zip_of(&[
            ("wrapper/skills/a/SKILL.md", b"# A\n"),
            ("wrapper/skills/b/SKILL.md", b"# B\n"),
        ]);
        let package = validate_package(&bytes, Some("bundle.zip"), None).expect("wrapped bare");
        assert_eq!(package.dialect, "bare");
        assert_eq!(package.name(), "bundle");
        let dirs: Vec<&str> = package
            .skills
            .iter()
            .map(|skill| skill.dir.as_str())
            .collect();
        assert_eq!(dirs, vec!["a", "b"], "外层目录不能吃掉第二个技能");
    }

    #[test]
    fn same_skill_name_across_layouts_is_not_merged() {
        let bytes = zip_of(&[
            ("plugin.json", br#"{"name":"pack","version":"1.0.0"}"#),
            ("skills/review/SKILL.md", b"# Canonical review\n"),
            ("skills/review/references/notes.md", b"canonical notes\n"),
            (".claude/skills/review/SKILL.md", b"# Claude review\n"),
            (
                ".claude/skills/review/references/notes.md",
                b"claude notes\n",
            ),
        ]);
        let package = validate_package(&bytes, Some("pack.zip"), None).expect("duplicate layouts");
        assert_eq!(package.skills.len(), 1);
        let skill = &package.skills[0];
        assert_eq!(skill.dir, "review");
        assert!(
            skill.content.contains("# Canonical review")
                && !skill.content.contains("Claude review")
                && !skill.content.contains("claude notes"),
            "不同布局的同名技能不能拼接: {}",
            skill.content
        );
        assert_eq!(skill.files, vec!["SKILL.md", "references/notes.md"]);
        assert!(
            package.diagnostics.iter().any(|diagnostic| {
                diagnostic.scope == "skill" && diagnostic.code == "skill_layout_conflict"
            }),
            "应报告同名冲突: {:?}",
            package.diagnostics
        );

        // canonical 目录不完整（没有 SKILL.md）时，选那个完整的方言目录，而不是拼接。
        let bytes = zip_of(&[
            ("plugin.json", br#"{"name":"pack","version":"1.0.0"}"#),
            ("skills/review/notes.md", b"canonical only\n"),
            (".claude/skills/review/SKILL.md", b"# Claude review\n"),
        ]);
        let package = validate_package(&bytes, Some("pack.zip"), None).expect("incomplete");
        assert_eq!(package.skills.len(), 1);
        assert!(
            package.skills[0].content.contains("# Claude review")
                && !package.skills[0].content.contains("canonical only"),
            "应保留完整目录: {}",
            package.skills[0].content
        );
    }

    #[test]
    fn front_matter_requires_standalone_fences() {
        // `---note` 不是分隔符：整段都是正文。
        let text = "---note\nhello\n---\nbody";
        let (front, body) = split_front_matter(text);
        assert!(front.is_none(), "`---note` 不是 frontmatter: {front:?}");
        assert_eq!(body, text, "没有 frontmatter 时正文原样保留");

        // 正文里的 `---foo` 也不算结束分隔符。
        assert!(
            split_front_matter("---\nname: reviewer\n---foo\nbody\n")
                .0
                .is_none()
        );

        // 标准 frontmatter（LF）仍然解析。
        let (front, body) =
            split_front_matter("---\nname: reviewer\ndescription: d\n---\n\nDo it.\n");
        let front = front.expect("LF frontmatter");
        assert_eq!(front_value(&front, "name").as_deref(), Some("reviewer"));
        assert_eq!(body.trim_start_matches('\n'), "Do it.\n");

        // CRLF：起止分隔符都按整行识别。
        let text = "---\r\nname: reviewer\r\ndescription: d\r\n---\r\n\r\nDo it.\r\n";
        let (front, body) = split_front_matter(text);
        let front = front.expect("CRLF frontmatter");
        assert_eq!(front_value(&front, "name").as_deref(), Some("reviewer"));
        assert_eq!(front_value(&front, "description").as_deref(), Some("d"));
        assert_eq!(body.trim_start_matches(['\r', '\n']), "Do it.\r\n");

        // 没有结束分隔符：不算 frontmatter，保留全文。
        let text = "---\nname: reviewer\nno closing fence";
        let (front, body) = split_front_matter(text);
        assert!(front.is_none());
        assert_eq!(body, text);
    }

    #[test]
    fn crlf_subagent_instructions_are_clean() {
        let bytes = zip_of(&[
            ("plugin.json", br#"{"name":"pack","version":"1.0.0"}"#),
            (
                "agents/reviewer.md",
                b"---\r\nname: reviewer\r\ndescription: reviews\r\n---\r\n\r\nDo it.\r\n",
            ),
        ]);
        let package = validate_package(&bytes, Some("pack.zip"), None).expect("crlf subagent");
        assert_eq!(package.subagents.len(), 1);
        assert_eq!(package.subagents[0].instructions, "Do it.\r\n");
    }
}
