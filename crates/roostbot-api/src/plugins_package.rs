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
    pub readme: Option<String>,
    pub skills: Vec<SkillPlan>,
    pub mcp: Vec<McpEntryPlan>,
    pub diagnostics: Vec<Diagnostic>,
}

impl ValidatedPackage {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.manifest.name
    }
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

    let root = discover_root(&files)?;
    let manifest_path = join(&root, "plugin.json");
    let manifest_bytes = files
        .get(&manifest_path)
        .ok_or_else(|| PackageError::InvalidArchive("解包后找不到 plugin.json".to_owned()))?;
    let manifest = PluginManifest::parse_bytes(manifest_bytes)?;

    let mcp_path = join(&root, "mcp.json");
    let McpDocument {
        document: mcp_document,
        entries: mcp_entries,
        diagnostics: mcp_diagnostics,
    } = parse_mcp_document(files.get(&mcp_path))?;

    let mut diagnostics = mcp_diagnostics;
    let readme = read_readme(&files, &root, &mut diagnostics);
    let (skills, mut skill_diagnostics) = collect_skills(&files, &root);
    diagnostics.append(&mut skill_diagnostics);
    diagnostics.extend(unmodeled_files(&files, &root));

    diagnostics.sort_by(|left, right| {
        left.scope
            .cmp(right.scope)
            .then_with(|| left.target.cmp(&right.target))
            .then_with(|| left.code.cmp(&right.code))
    });

    Ok(ValidatedPackage {
        manifest,
        mcp_document,
        readme,
        skills,
        mcp: mcp_entries,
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
        if entry.is_dir() {
            continue;
        }
        let Some(path) = entry.enclosed_name() else {
            return Err(PackageError::InvalidArchive(format!(
                "zip 条目的路径逃出了包根: {}",
                entry
                    .name()
                    .map(std::borrow::Cow::into_owned)
                    .unwrap_or_default()
            )));
        };
        let Some(path) = safe_path(&path.to_string_lossy()) else {
            continue;
        };
        if is_ignored(&path) {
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
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|err| PackageError::InvalidArchive(format!("tar 条目路径坏了: {err}")))?
            .to_string_lossy()
            .into_owned();
        let Some(path) = safe_path(&path) else {
            continue;
        };
        if is_ignored(&path) {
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

fn select_subdir(files: PackageFiles, subdir: &str) -> Result<PackageFiles, PackageError> {
    let Some(prefix) = safe_path(subdir) else {
        return Err(PackageError::InvalidArchive(format!(
            "subdir 非法（不能含 ..）: {subdir}"
        )));
    };
    let prefix = format!("{prefix}/");
    let mut selected = PackageFiles::new();
    for (path, data) in files {
        if let Some(rest) = path.strip_prefix(&prefix) {
            selected.insert(rest.to_owned(), data);
        }
    }
    if selected.is_empty() {
        return Err(PackageError::InvalidArchive(format!(
            "subdir 在包里不存在: {subdir}"
        )));
    }
    Ok(selected)
}

// ---------------------------------------------------------------- 发现

/// 找出 `plugin.json` 所在的包根。一个归档里多个 → 422 `multiple_plugins`。
fn discover_root(files: &PackageFiles) -> Result<String, PackageError> {
    let mut roots: Vec<String> = files
        .keys()
        .filter_map(|path| {
            let name = path.rsplit('/').next()?;
            if name != "plugin.json" {
                return None;
            }
            Some(match path.strip_suffix("plugin.json") {
                Some("") | None => String::new(),
                Some(prefix) => prefix.trim_end_matches('/').to_owned(),
            })
        })
        .collect();
    roots.sort();
    roots.dedup();
    match roots.len() {
        0 => Err(PackageError::InvalidManifest {
            field: "plugin.json".to_owned(),
            reason: "归档里没有 plugin.json".to_owned(),
        }),
        1 => Ok(roots.remove(0)),
        _ => Err(PackageError::MultiplePlugins {
            candidates: roots
                .into_iter()
                .map(|root| {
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
    let mut entries = Vec::new();
    let mut diagnostics = Vec::new();
    match object.get("mcpServers") {
        None | Some(Value::Null) => {}
        Some(Value::Object(servers)) => {
            for (key, value) in servers {
                if !value.is_object() {
                    diagnostics.push(Diagnostic::new(
                        "error",
                        "entry",
                        key.clone(),
                        "invalid_entry",
                        "mcpServers 条目必须是对象",
                    ));
                    continue;
                }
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
    // dir → [(相对技能目录的路径, 字节)]
    let mut grouped: BTreeMap<String, Vec<(String, &Vec<u8>)>> = BTreeMap::new();
    for (path, data) in files {
        let Some(rel) = under(path, root) else {
            continue;
        };
        let Some(rest) = rel.strip_prefix("skills/") else {
            continue;
        };
        let mut parts = rest.splitn(2, '/');
        let dir = parts.next().unwrap_or_default();
        let file = parts.next().unwrap_or_default();
        if dir.is_empty() || file.is_empty() || file.ends_with('/') {
            continue;
        }
        grouped
            .entry(dir.to_owned())
            .or_default()
            .push((file.to_owned(), data));
    }

    let mut plans = Vec::with_capacity(grouped.len());
    let mut diagnostics = Vec::new();
    for (dir, mut entries) in grouped {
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
        plans.push(SkillPlan {
            dir,
            content,
            description,
            files: used,
            warnings,
        });
    }
    (plans, diagnostics)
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
fn unmodeled_files(files: &PackageFiles, root: &str) -> Vec<Diagnostic> {
    let mut targets = Vec::new();
    for path in files.keys() {
        let Some(rel) = under(path, root) else {
            continue;
        };
        let top = rel.split('/').next().unwrap_or(rel);
        let modeled = rel == "plugin.json"
            || rel == "mcp.json"
            || rel == "README.md"
            || rel.starts_with("skills/");
        if !modeled && !targets.iter().any(|seen: &String| seen == top) {
            targets.push(top.to_owned());
        }
    }
    targets.sort();
    targets
        .into_iter()
        .map(|target| {
            Diagnostic::new(
                "info",
                "plugin",
                target,
                "unmodeled_file",
                "这个顶层条目不在插件模型里（不影响安装）",
            )
        })
        .collect()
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
}
