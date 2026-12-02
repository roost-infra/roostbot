//! 技能物化与 agent 自装发现（T7a）。
//!
//! 三件事，一件比一件难：
//!
//! 1. **物化**：DB 里的技能（用户级 + 工作区级合并，工作区覆盖同名）写到
//!    `<workspace>/.agents/skills/<name>/` 整棵目录，并写两个索引文件：
//!    - `.skills_manifest.json`：`name → hash`，**只有可见（enabled）的用户/工作区技能在这里**——
//!      模型/前端看到的是清单，不是目录树。停用的技能目录仍在磁盘上，但不在清单里。
//!    - `skills-lock.json`：每个技能的**所有权**（`owner` / `sourceType` / `confirmed` /
//!      `version` / `computedHash`），格式照 dsalpa 的 `SkillLockEntry`。
//!
//!    平台内置（`PLATFORM_SKILLS`）也写到同一棵目录，但所有权记在另一份清单
//!    `<workspace>/.roostbot/skills-manifest.json`（`name → 整棵树的 sha256`）。
//!    内容没变就不重写。平台技能可以是**多文件**的（`SKILL.md` + `scripts/` +
//!    `references/`，由 `PlatformSkill::files` 决定），写盘与比对都按整棵树来。
//!    用户/工作区 DB 同名技能覆盖平台目录；GC 只删这份清单里登记过、且不再启用的目录。
//! 2. **发现**：扫描 `.agents/skills/*/SKILL.md`。不在 DB、也不在 lock 的目录 →
//!    `owner=user, sourceType=agent`，写进 lock，API 列表里 `source: "agent"`。
//! 3. **永不删除 agent 自装**：这是本批最重要的一条不变量。判据只有一处——
//!    [`is_agent_installed`]（`owner == "user" && sourceType != "langalpha-user"`）。
//!    清理与"不要覆盖"都调它，**不在调用点各写一遍条件**，否则两处漂移就会删掉
//!    agent 在沙箱里写的文件——那些文件没有 DB 来源，删了就再也长不回来。
//!
//! 真相在 DB，物化是**投影**：删除 DB 行 → 下次同步把目录清掉；停用 → 目录留着但不进
//! 清单（重新启用不需要重新上传）；agent 自装 → 没有 DB 行，同步只发现、不触碰。
//!
//! 同步是**幂等**的：hash 相同且文件都在就跳过重写，所以每回合开始都能安全调一次。

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use roostbot_core::WorkspaceId;
use roostbot_store::{
    DEFAULT_ENTRY_PATH, MAX_SKILL_BYTES, MAX_SKILL_FILES, SkillRecord, SkillStore, SkillStoreError,
    tree_hash,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// 技能目录（相对工作区根）。
pub const SKILLS_DIR: &str = ".agents/skills";
/// 模块级清单：`name → hash`。只列**可见**技能（`enabled = true`）。
pub const SKILLS_MANIFEST_FILE: &str = ".skills_manifest.json";
/// 所有权与版本索引。
pub const SKILLS_LOCK_FILE: &str = "skills-lock.json";
/// 两个索引文件的 schema 版本（不认识就不读，按"没有 lock"处理）。
pub const LOCK_VERSION: u32 = 1;
pub const MANIFEST_VERSION: u32 = 1;
/// 服务端管理的用户技能。**判定 agent 自装的唯一区别**：`sourceType` 不等于它。
///
/// 用 dsalpa 的字面值而不是改叫 `roostbot-user`：`skills-lock.json` 是沙箱里
/// 跨实现共享的格式，名字一改，同一台机器上两个实现就会互相把对方的内容当自装。
pub const SOURCE_TYPE_MANAGED: &str = "langalpha-user";
/// 平台技能（预置）。物化后 lock 的 `owner` / `sourceType` 都是这个值。
///
/// 清理逻辑认这个标记：平台目录不走"DB 里没有就删"，只由
/// [`.roostbot/skills-manifest.json`](PLATFORM_MANIFEST_FILE) 的 GC 处理。
/// 用户技能与 agent 自装技能不是这个 `sourceType`，GC 不会动它们。
pub const SOURCE_TYPE_PLATFORM: &str = "platform";
/// 平台技能目录清单（相对工作区根）。与 `roostbot_tools::PLATFORM_SKILLS_MANIFEST` 同一路径：
/// 写在这里，文件工具按同一份文件拒绝 write/remove。
pub const PLATFORM_MANIFEST_FILE: &str = roostbot_tools::PLATFORM_SKILLS_MANIFEST;
/// 平台清单的 schema 版本。不认识就不 GC（宁可留着旧目录，也不按读不懂的清单删东西）。
pub const PLATFORM_MANIFEST_VERSION: u32 = 1;
/// 同步快速路径的状态文件（相对工作区根）。它只记录指纹，不是技能真相。
pub const SKILLS_SYNC_STATE_FILE: &str = ".roostbot/skills-sync.json";
/// agent 在沙箱里自己装的技能：没有服务端来源，**同步永不替换、永不删除**。
pub const SOURCE_TYPE_AGENT: &str = "agent";

/// agent 自装技能的目录上限（与 DB 侧同口径，发现时不做第二个数）。
const AGENT_SCAN_MAX_FILES: u64 = MAX_SKILL_FILES;
/// agent 自装目录的合计字节上限（与 DB 侧同口径）。
const AGENT_SCAN_MAX_TOTAL_BYTES: u64 = MAX_SKILL_BYTES;

// ---------------------------------------------------------------- lock 形状

/// `skills-lock.json` 的一项。字段名照 dsalpa 的 `SkillLockEntry`（camelCase JSON）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillLockEntry {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// `platform` | `user`。
    pub owner: String,
    #[serde(default)]
    pub source: String,
    /// 谁拥有**字节**：`langalpha-user` = 服务端有 DB 来源，可替换/裁剪；
    /// `agent` = 沙箱里自己写的，永不替换、永不删除。
    pub source_type: String,
    /// 整棵树的内容地址（`sha256:<hex>`）。
    #[serde(default)]
    pub computed_hash: String,
    #[serde(default = "default_true")]
    pub confirmed: bool,
    /// 内容版本（DB 行的 `updated_at`；agent 自装的用它的 hash）。
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    #[serde(default)]
    pub installed_at: String,
    #[serde(default)]
    pub updated_at: String,
    /// 双向同步标记：`{"linkedSkillId": "..."}`。T7a 不产生，但读到时必须原样保留——
    /// reconciler 是它唯一的写者，普通同步动它就是抢别人的所有权。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync: Option<serde_json::Value>,
}

fn default_true() -> bool {
    true
}

/// `skills-lock.json` 顶层。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillsLockFile {
    pub version: u32,
    #[serde(default)]
    pub skills: BTreeMap<String, SkillLockEntry>,
}

impl Default for SkillsLockFile {
    fn default() -> Self {
        Self {
            version: LOCK_VERSION,
            skills: BTreeMap::new(),
        }
    }
}

/// `.skills_manifest.json` 顶层：`name → hash`。只列用户/工作区可见技能。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillsManifest {
    pub version: u32,
    #[serde(default)]
    pub skills: BTreeMap<String, String>,
}

/// `.roostbot/skills-manifest.json`：本模块写过的平台技能，`name → tree_hash(整包)`。
///
/// 值的口径是**整棵树**（`roostbot_store::tree_hash`，与 DB 技能的 `computedHash`
/// 同一个函数），不是入口文件的 hash：随包发布的 `scripts/*.py` / `references/*`
/// 换一个字节，这个名字的 hash 也要变，否则磁盘上的坏副本永远不会被修回来。
/// 单文件技能的值与"入口正文的 sha256"不同（多了 `path\0…\n` 的框架），这是刻意的
/// 格式升级：这份文件只被本模块与测试读，没有跨实现兼容负担。
///
/// GC 的唯一依据。不在这里的目录（用户技能、agent 自装）永远不删。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformSkillsManifest {
    pub version: u32,
    #[serde(default)]
    pub skills: BTreeMap<String, String>,
}

impl Default for PlatformSkillsManifest {
    fn default() -> Self {
        Self {
            version: PLATFORM_MANIFEST_VERSION,
            skills: BTreeMap::new(),
        }
    }
}

impl Default for SkillsManifest {
    fn default() -> Self {
        Self {
            version: MANIFEST_VERSION,
            skills: BTreeMap::new(),
        }
    }
}

/// **唯一**的 agent 自装判据（dsalpha `lock.py:27` 的原文语义）。
///
/// 注释里那句话是这条不变量的全部理由："Installed by the agent inside the sandbox —
/// no server-side source of truth, so the sync may never replace or remove it."
#[must_use]
pub fn is_agent_installed(entry: &SkillLockEntry) -> bool {
    entry.owner == "user" && entry.source_type != SOURCE_TYPE_MANAGED
}

/// 双向同步（workspace 级 DB 行的沙箱副本）：reconciler 是唯一写者，
/// 普通同步**不碰**它（与 agent 自装同样处理）。
#[must_use]
pub fn is_linked(entry: &SkillLockEntry) -> bool {
    entry
        .sync
        .as_ref()
        .and_then(|sync| sync.get("linkedSkillId"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|id| !id.is_empty())
}

/// 同步报告：`POST /workspaces/{id}/skills/sync` 原样返回，也是测试的断言面。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SkillSyncReport {
    /// 本次重写了目录的技能。
    pub written: Vec<String>,
    /// hash 与文件都在，跳过重写的技能。
    pub unchanged: Vec<String>,
    /// 因为 DB 行没了而清掉的目录（**永不包含 agent 自装**）。
    pub pruned: Vec<String>,
    /// 本次发现并写进 lock 的 agent 自装技能。
    pub discovered: Vec<String>,
    /// DB 里有、但目录被 agent 自装占着而跳过的名字。
    pub collisions: Vec<String>,
    /// 写进用户清单（= 模型可见的用户/工作区技能）的技能名。
    pub visible: Vec<String>,
    /// 本次重写了的平台技能目录。
    pub platform_written: Vec<String>,
    /// 内容 hash 没变、跳过重写的平台技能。
    pub platform_unchanged: Vec<String>,
    /// 清单里登记过、且不再启用（已从 `PLATFORM_SKILLS` 拿掉）而清掉的目录。
    /// 不含被用户/agent 技能占住的名字。
    pub platform_pruned: Vec<String>,
}

/// 同步失败。`Io` 与 `Store` 都按"这次同步没做成"报，不清任何目录。
#[derive(Debug, Error)]
pub enum SkillSyncError {
    #[error("技能目录不可用: {0}")]
    Io(#[from] std::io::Error),
    #[error("技能存储不可用: {0}")]
    Store(#[from] SkillStoreError),
    #[error("技能 {name} 的文件路径非法: {path}")]
    InvalidPath { name: String, path: String },
}

// ---------------------------------------------------------------- 路径与小工具

/// 工作区根 → `.agents/skills`。
#[must_use]
pub fn skills_dir(root: &Path) -> PathBuf {
    root.join(SKILLS_DIR)
}

/// 一个技能名能否安全地当一个目录段（DB 行理论上已校验过，这里是最后一道）。
fn is_safe_segment(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.starts_with('.')
        && name.len() <= 80
}

/// 技能内的相对路径规范化；非法路径返回 `None`（调用方决定 400 / 跳过）。
///
/// 规则：相对、无 `..`、无反斜杠、无空段、长度 ≤ 512。只做**拒绝**，不做修正。
#[must_use]
pub fn normalize_skill_path(path: &str) -> Option<String> {
    if path.is_empty() || path.len() > 512 || path.contains('\\') || path.starts_with('/') {
        return None;
    }
    if path
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return None;
    }
    // `.skills_manifest.json` / `skills-lock.json` 是索引文件，不是技能内容。
    if path == SKILLS_MANIFEST_FILE || path == SKILLS_LOCK_FILE {
        return None;
    }
    Some(path.to_owned())
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// 原子写：先写 `.tmp` 再 rename。同步失败时旧文件仍可用。
fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), std::io::Error> {
    let mut text = serde_json::to_string_pretty(value).unwrap_or_default();
    text.push('\n');
    let tmp = path.with_extension("json.tmp");
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)
}

/// 读 lock（按小写名字索引）。文件不存在 / 坏 JSON / 版本不认识 → 空。
///
/// 空不等于"没有技能"：发现阶段会把磁盘上所有未知目录认成 agent 自装，
/// 清理阶段按"没有 lock 条目 = 不动"处理（安全默认）。
fn read_lock(dir: &Path) -> BTreeMap<String, SkillLockEntry> {
    let Some(lock) = read_json::<SkillsLockFile>(&dir.join(SKILLS_LOCK_FILE)) else {
        return BTreeMap::new();
    };
    if lock.version != LOCK_VERSION {
        tracing::warn!(
            path = %dir.join(SKILLS_LOCK_FILE).display(),
            version = lock.version,
            "skills-lock.json 版本不认识，按没有 lock 处理"
        );
        return BTreeMap::new();
    }
    lock.skills
        .into_iter()
        .map(|(name, entry)| (name.to_lowercase(), entry))
        .collect()
}

/// lock 文件是否**可读且版本认识**。`read_lock` 把"文件不在 / 坏 JSON / 版本不认识"
/// 统一折成空 map，这里要区分这几种情况：只有"锁文件本身坏了/丢了"才允许用
/// state 里的所有权快照恢复，不能把"合法的空 lock"也当成丢失。
fn lock_file_is_valid(dir: &Path) -> bool {
    read_json::<SkillsLockFile>(&dir.join(SKILLS_LOCK_FILE))
        .is_some_and(|lock| lock.version == LOCK_VERSION)
}

/// agent 自装的 lock 条目：发现、冲突保护（以及"快照恢复后发现目录已被替换"）
/// 共用同一份字段，避免三处各写一遍漂移。
fn agent_lock_entry(name: &str, files: &BTreeMap<String, String>) -> SkillLockEntry {
    let hash = tree_hash(files);
    let stamp = now_rfc3339();
    SkillLockEntry {
        name: name.to_owned(),
        description: parse_frontmatter(files.get(DEFAULT_ENTRY_PATH).map_or("", String::as_str))
            .1
            .unwrap_or_default(),
        owner: "user".to_owned(),
        source: "agent".to_owned(),
        source_type: SOURCE_TYPE_AGENT.to_owned(),
        computed_hash: hash.clone(),
        confirmed: true,
        version: hash,
        license: None,
        allowed_tools: Vec::new(),
        installed_at: stamp.clone(),
        updated_at: stamp,
        sync: None,
    }
}

fn write_lock(
    dir: &Path,
    entries: &BTreeMap<String, SkillLockEntry>,
) -> Result<(), std::io::Error> {
    let mut skills = BTreeMap::new();
    for entry in entries.values() {
        skills.insert(entry.name.clone(), entry.clone());
    }
    write_json_atomic(
        &dir.join(SKILLS_LOCK_FILE),
        &SkillsLockFile {
            version: LOCK_VERSION,
            skills,
        },
    )
}

fn write_manifest(dir: &Path, visible: &BTreeMap<String, String>) -> Result<(), std::io::Error> {
    write_json_atomic(
        &dir.join(SKILLS_MANIFEST_FILE),
        &SkillsManifest {
            version: MANIFEST_VERSION,
            skills: visible.clone(),
        },
    )
}

/// 磁盘上的技能目录：小写名 → (目录名, 绝对路径)。只认含 `SKILL.md` 的目录。
fn list_skill_dirs(dir: &Path) -> BTreeMap<String, (String, PathBuf)> {
    let mut found = BTreeMap::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_safe_segment(&name) {
            continue;
        }
        let path = entry.path();
        if !path.join(DEFAULT_ENTRY_PATH).is_file() {
            continue;
        }
        found.insert(name.to_lowercase(), (name, path));
    }
    found
}

/// 解析 SKILL.md 的 frontmatter（`---` 之间的 `key: value`）。
///
/// 刻意只认两行（`name` / `description`）：完整 YAML 解析器为两个字段进依赖不值，
/// 而这两个字段决定"列表里怎么显示这个技能"。
#[must_use]
pub fn parse_frontmatter(content: &str) -> (Option<String>, Option<String>) {
    let mut lines = content.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (None, None);
    }
    let mut name = None;
    let mut description = None;
    for line in lines {
        let trimmed = line.trim();
        if trimmed == "---" {
            break;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let value = value.trim().trim_matches('"').trim_matches('\'').to_owned();
        match key.trim() {
            "name" if !value.is_empty() => name = Some(value),
            "description" if !value.is_empty() => description = Some(value),
            _ => {}
        }
    }
    (name, description)
}

/// 去掉 SKILL.md 顶部的 frontmatter，返回**正文**（注入上下文时只带正文）。
///
/// 与 [`parse_frontmatter`] 同一个判据（第一行必须是单独的 `---`），所以"解析得出
/// name/description"与"剥得掉头部"不会一个成一个败。没有 frontmatter 时原样返回，
/// 闭合标记缺失时也原样返回（宁可多带几行头部，也不要把正文弄空）。
#[must_use]
pub fn strip_frontmatter(content: &str) -> &str {
    let Some(rest) = content.strip_prefix("---") else {
        return content;
    };
    let Some(open) = rest
        .strip_prefix("\r\n")
        .or_else(|| rest.strip_prefix('\n'))
    else {
        return content;
    };
    // 找闭合的 `---` 行：必须整行，避免把正文里的分隔线当成结尾。
    let mut offset = 0usize;
    for line in open.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']).trim() == "---" {
            let after = &open[offset + line.len()..];
            return after.trim_start_matches(['\r', '\n']);
        }
        offset += line.len();
    }
    content
}

// ---------------------------------------------------------------- 单棵目录的读写

/// 读一棵技能目录的全部文件（有界：≤ 64 个、合计 ≤ 1 MiB）。
///
/// 超限的目录整个**不当技能**（返回空 map，发现阶段跳过）：宁可列表里少一个，
/// 也不把几百 MB 读进内存，更不把半个目录当技能写进 lock。
fn read_dir_files(dir: &Path) -> Result<BTreeMap<String, String>, SkillSyncError> {
    let mut files = BTreeMap::new();
    let mut total = 0u64;
    let mut overflow = false;
    read_dir_files_into(dir, dir, &mut files, &mut total, &mut overflow)?;
    if overflow || files.len() as u64 > AGENT_SCAN_MAX_FILES || total > AGENT_SCAN_MAX_TOTAL_BYTES {
        return Ok(BTreeMap::new());
    }
    Ok(files)
}

fn read_dir_files_into(
    root: &Path,
    dir: &Path,
    files: &mut BTreeMap<String, String>,
    total: &mut u64,
    overflow: &mut bool,
) -> Result<(), SkillSyncError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if file_name == "__pycache__" || file_name.starts_with(".git") {
            continue;
        }
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            read_dir_files_into(root, &path, files, total, overflow)?;
            continue;
        }
        if !kind.is_file() {
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let Some(rel) = normalize_skill_path(&rel) else {
            continue;
        };
        // 先看大小再读内容：单个文件超过上限就直接放弃这棵目录。
        let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
        if *total + size > AGENT_SCAN_MAX_TOTAL_BYTES {
            *overflow = true;
            return Ok(());
        }
        *total += size;
        files.insert(rel, fs::read_to_string(&path)?);
    }
    Ok(())
}

/// 写一棵技能目录（先写文件，再删多余的旧文件）。
///
/// 只在"这个目录归服务端所有"时调用：新目录（无 lock 条目）或 managed 条目。
fn write_skill_dir(
    target: &Path,
    files: &BTreeMap<String, String>,
    name: &str,
) -> Result<(), SkillSyncError> {
    fs::create_dir_all(target)?;
    for (rel, content) in files {
        let Some(rel) = normalize_skill_path(rel) else {
            return Err(SkillSyncError::InvalidPath {
                name: name.to_owned(),
                path: rel.clone(),
            });
        };
        let path = target.join(&rel);
        // 目录归服务端所有，所以"上一版在这里留了另一种类型"可以直接清掉：包换了
        // 形状（比如 `scripts` 曾是文件、现在是目录）时，`create_dir_all` 会 EISDIR、
        // 往一个目录上 `write` 也会失败。不清就没有自愈路径——这个包每次同步都写
        // 失败，只能人工删目录。路径已过 `normalize_skill_path`（无绝对路径 / `..`），
        // 所以这里动不到目录之外。
        clear_type_conflict(target, &path)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, content)?;
    }
    // 旧版本留下的多余文件：目录归我们所有，删掉是"内容替换"的一部分。
    prune_extra_files(target, target, files)?;
    Ok(())
}

/// 把阻碍"在 `path` 写一个文件"的旧条目清掉（`root` 之内，调用方保证归属）。
///
/// 两种冲突：目标本身是目录（整棵删掉——里面的文件本来也在 prune 范围里），以及
/// 中间某一层是文件（先删那个文件，`create_dir_all` 才建得出目录）。
///
/// **不跟随符号链接**。`normalize_skill_path` 只做词法检查，管不了"某一层是个指向
/// 包外的链接"：`path.is_dir()` / `is_file()` 会跟随它，`remove_dir_all` 也只保证
/// 末组件不是链接，于是"包内的 `scripts` → 包外目录"会让清理删掉包外的真实目录，
/// 而 `fs::write` 也会写穿链接。所以这里用 [`fs::symlink_metadata`]（不跟随）逐层
/// 看，遇到链接只 **unlink 链接本身**：它是我们拥有的目录里的一条陈旧条目，删掉它
/// 既不会碰到链接目标，又能让后面的 `create_dir_all` 建出真目录。
fn clear_type_conflict(root: &Path, path: &Path) -> Result<(), SkillSyncError> {
    let Ok(rel) = path.strip_prefix(root) else {
        return Ok(());
    };
    let mut current = root.to_path_buf();
    let mut components = rel.components().peekable();
    while let Some(component) = components.next() {
        current.push(component);
        let is_target = components.peek().is_none();
        // 不存在 = 没有冲突；`symlink_metadata` 不会因为目标是链接就报错。
        let Ok(meta) = fs::symlink_metadata(&current) else {
            return Ok(());
        };
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            // 只摘链接，绝不进到目标里去。
            fs::remove_file(&current)?;
            // 链接没了，这条路径（以及它下面）现在什么都不存在：交给写入方新建。
            return Ok(());
        }
        if is_target {
            if file_type.is_dir() {
                fs::remove_dir_all(&current)?;
            }
            return Ok(());
        }
        if file_type.is_file() {
            fs::remove_file(&current)?;
        }
        // 真实目录：继续往下走。
    }
    Ok(())
}

fn prune_extra_files(
    root: &Path,
    dir: &Path,
    desired: &BTreeMap<String, String>,
) -> Result<(), SkillSyncError> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            prune_extra_files(root, &path, desired)?;
            // 空目录删掉（含只剩 `__pycache__` 的目录）。
            if fs::read_dir(&path)?.next().is_none() {
                let _ = fs::remove_dir(&path);
            }
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        if !desired.contains_key(&rel) {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// 目录内容与期望是否**逐字节**一致（每个期望文件在、内容相同、也没有多余文件）。
///
/// 早先只判断"每个期望路径存在"：正文被改坏、或旧版本多出 `scripts/*.py`，
/// 都会被当成"已经是这样了"从而永不修复。多文件包把这个漏洞放大成"随包脚本
/// 永远是坏的"，所以改成按内容比。
///
/// [`read_dir_files`] 有上界（≤ `MAX_SKILL_FILES` 个文件 / 合计 ≤ `MAX_SKILL_BYTES`），
/// 超限时返回空 map —— 那一定与期望不等，于是按需要重写，正好把多余的东西 prune 掉。
///
/// 两个判据缺一不可：`read_dir_files` **故意**跳过 `__pycache__` / `.git*`（发现在跑
/// 解释器的工作区里，编译缓存不是技能内容），所以它单独回答不了"这棵目录干净吗"——
/// 一个只多了 `scripts/__pycache__/x.pyc` 的目录会与期望相等，同步于是报 unchanged，
/// [`prune_extra_files`] 永远不会被调用。`has_unexpected_entries` 用**不过滤**的遍历
/// 补上另一半：被过滤掉的东西也算多余。
///
/// 顺序是"先查干净、再读内容"：`read_dir_files_into` 只按**合计字节**判上界，一串
/// 零字节文件不涨字节数，所以它可能读很多文件才停下（文件数上限在 [`read_dir_files`]
/// 返回之后才判）。`has_unexpected_entries` 走第一条多余项就返回，先跑它，脏目录
/// 根本走不到读内容那一步。
fn skill_dir_matches(target: &Path, files: &BTreeMap<String, String>) -> bool {
    let expected: BTreeSet<String> = files.keys().cloned().collect();
    target.is_dir()
        && !has_unexpected_entries(target, &expected, true)
        && read_dir_files(target).is_ok_and(|actual| actual == *files)
}

/// 目录里有没有**期望之外**的条目（含 `read_dir_files_into` 会跳过的那些）。
///
/// 只回答"干净 / 不干净"，不读内容：命中第一条多余项就返回。与
/// `read_dir_files_into` 的两点区别：
///
/// 1. **不过滤**——过滤是发现语义，判干净时它会给出错误的乐观答案。
/// 2. **目录也算判据**：期望集合只有文件路径，但一个目录只有在它是某个期望文件的
///    祖先时才是合法的。这样"多了一个空目录""多了一个 `__pycache__`"都算脏，
///    而合法的嵌套包（`scripts/`、`references/`）一个都不会被误判成脏。
///
/// `skip_git_metadata`：普通同步判"干净"时 `.git*` 是合法仓库元数据、跳过不判
/// （见下）；严格的**所有权恢复**校验必须传 `false`——额外 `.git*` 是 agent 写进去
/// 的东西，恢复出来的条目不能凭过滤后的内容哈希声称拥有这棵目录。
///
/// 因为没有编号预算，这里不需要"访问计数"：每次下降都必须是期望路径的前缀，
/// 所以遍历规模天然被期望集合本身限住，一个装满零字节垃圾的目录第一条就返回。
fn has_unexpected_entries(
    dir: &Path,
    expected: &BTreeSet<String>,
    skip_git_metadata: bool,
) -> bool {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            return true;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return true;
            };
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                return true;
            };
            let Ok(rel) = path.strip_prefix(dir) else {
                return true;
            };
            let rel = rel.to_string_lossy().replace('\\', "/");
            // `.git*`（`.gitignore` / `.gitattributes` / `.git/`）是仓库元数据，用户可以
            // 合法地放在技能目录里：发现流程本来就跳过它，所以它永远不在 `expected`
            // 里，把它算成"多余"会让这类技能每次同步都被判脏、反复重写。
            // `__pycache__` 不同——那是解释器生成的垃圾，本来就该被 prune 掉，所以
            // 它不在这条豁免里（见 `filtered_extra_entries_still_count_as_dirty`）。
            if skip_git_metadata
                && rel
                    .rsplit('/')
                    .next()
                    .is_some_and(|name| name.starts_with(".git"))
            {
                continue;
            }
            if kind.is_dir() {
                // 合法目录 = 某个期望文件的祖先（`scripts/x.py` 让 `scripts` 合法）。
                let prefix = format!("{rel}/");
                if !expected.iter().any(|key| key.starts_with(&prefix)) {
                    return true;
                }
                stack.push(path);
                continue;
            }
            if !kind.is_file() {
                // 普通同步：`read_dir_files` 也跳过非普通文件（发现语义），保持兼容。
                // 严格所有权校验：符号链接/设备等不是我们物化出来的东西，直接判脏。
                if !skip_git_metadata {
                    return true;
                }
                continue;
            }
            if !expected.contains(&rel) {
                return true;
            }
        }
    }
    false
}

/// lock 条目是不是平台内置（物化写进去的）。
fn is_platform_owned(entry: &SkillLockEntry) -> bool {
    entry.owner == "platform" || entry.source_type == SOURCE_TYPE_PLATFORM
}

/// 从 state 快照恢复的条目能不能信任：目录必须**只包含**快照记录的文件路径
/// （额外 `.git*` / `__pycache__` / 非普通文件都算未知），且整棵内容 hash 与条目
/// 的 `computed_hash` 一致。快照可能比磁盘旧，这就是"只认严格匹配的那份"的判据——
/// 不严格匹配就保留目录、按 agent 内容保护，绝不拿它当删除/覆盖的授权。
fn restored_entry_owns_dir(
    path: &Path,
    entry: &SkillLockEntry,
    snapshot_paths: Option<&[String]>,
) -> bool {
    let Some(paths) = snapshot_paths else {
        return false;
    };
    let expected: BTreeSet<String> = paths.iter().cloned().collect();
    !has_unexpected_entries(path, &expected, false)
        && read_dir_files(path).is_ok_and(|files| tree_hash(&files) == entry.computed_hash)
}

/// 每份托管目录应包含的文件路径，写进 state 供 lock 丢失后的严格所有权校验。
/// 只记录"服务端/平台写过"的条目；agent 自装的目录不参与恢复删除，无需记录。
///
/// 路径必须和 `computed_hash` 是**同一次物化**的结果：停用技能的目录/哈希可能
/// 落后于当前 DB 记录（停用后 DB 又改了文件），这时沿用上一份路径，否则快照路径
/// 集合与哈希对不上，恢复时会误判成"不是我们写的"。
fn lock_trees(
    lock: &BTreeMap<String, SkillLockEntry>,
    records: &BTreeMap<String, SkillRecord>,
    previous: Option<&BTreeMap<String, Vec<String>>>,
) -> BTreeMap<String, Vec<String>> {
    let mut trees = BTreeMap::new();
    for (key, entry) in lock {
        let current: Option<(String, Vec<String>)> = if is_platform_owned(entry) {
            crate::platform_skills::get(&entry.name).map(|skill| {
                let files: BTreeMap<String, String> = skill
                    .files
                    .iter()
                    .map(|(path, body)| ((*path).to_owned(), (*body).to_owned()))
                    .collect();
                (tree_hash(&files), files.into_keys().collect())
            })
        } else if entry.source_type == SOURCE_TYPE_MANAGED {
            records.get(key).map(|record| {
                let files = record.effective_files();
                (tree_hash(&files), files.into_keys().collect())
            })
        } else {
            None
        };
        let paths = match current {
            Some((hash, paths)) if hash == entry.computed_hash => paths,
            _ => previous
                .and_then(|previous| previous.get(key))
                .cloned()
                .unwrap_or_default(),
        };
        if !paths.is_empty() {
            trees.insert(key.clone(), paths);
        }
    }
    trees
}

fn read_platform_manifest(root: &Path) -> PlatformSkillsManifest {
    let path = root.join(PLATFORM_MANIFEST_FILE);
    let Some(manifest) = read_json::<PlatformSkillsManifest>(&path) else {
        return PlatformSkillsManifest::default();
    };
    if manifest.version != PLATFORM_MANIFEST_VERSION {
        tracing::warn!(
            path = %path.display(),
            version = manifest.version,
            "skills-manifest.json 版本不认识，按空清单处理（不 GC）"
        );
        return PlatformSkillsManifest::default();
    }
    manifest
}

fn write_platform_manifest(
    root: &Path,
    skills: &BTreeMap<String, String>,
) -> Result<(), std::io::Error> {
    let path = root.join(PLATFORM_MANIFEST_FILE);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    write_json_atomic(
        &path,
        &PlatformSkillsManifest {
            version: PLATFORM_MANIFEST_VERSION,
            skills: skills.clone(),
        },
    )
}

/// 一份内置技能的整包文件集（`path → 正文`，含入口文件）。
///
/// 唯一真相是 [`crate::platform_skills::PlatformSkill::files`]（`include_str!` 编进来的
/// 切片）；这里只搬进 `BTreeMap`，好让整树哈希、写盘、比对共用同一个容器类型——
/// 与 DB 技能的 `files` 是同一种东西，所以 `write_skill_dir` / `tree_hash` 不需要第二套实现。
fn platform_files(skill: &crate::platform_skills::PlatformSkill) -> BTreeMap<String, String> {
    skill
        .files
        .iter()
        .map(|(path, body)| ((*path).to_owned(), (*body).to_owned()))
        .collect()
}

/// 这个目录仍应归平台同步管（不要认成 agent 自装）。
///
/// 两条都算：入口正文与**当前**内置资产逐字节相同；或者清单登记过且这个名字现在仍是
/// 平台技能（正文被改过也要写回，认成自装就再也恢复不了）。已经从平台集合拿掉的
/// 名字不算——那是 GC 的事；清单里误记的用户/agent 目录也不能靠"在清单里"就被吞掉。
///
/// 这里**故意只比入口文件**，不比整棵树（与 `sync_platform_skills` 的 unchanged 判据
/// 不同）。判"归谁所有"时两个方向的代价不对称：漏认成平台，这个目录就被冻结成
/// agent 自装、再也不会被修回来；多认成平台，最坏只是把写进去的多余文件 prune 掉。
/// 所以随包脚本被改坏、目录里被塞了多余文件，都还算平台目录。
fn keep_as_platform_dir(manifest: &PlatformSkillsManifest, name: &str, path: &Path) -> bool {
    let Some(skill) = crate::platform_skills::get(name) else {
        return false;
    };
    if fs::read_to_string(path.join(DEFAULT_ENTRY_PATH))
        .ok()
        .as_deref()
        == Some(skill.content)
    {
        return true;
    }
    manifest
        .skills
        .keys()
        .any(|key| key.eq_ignore_ascii_case(name))
}

/// 用户/工作区 DB 行与 agent 自装占住的名字：平台物化跳过，GC 也不删。
fn platform_shadowed(
    records: &BTreeMap<String, SkillRecord>,
    lock: &BTreeMap<String, SkillLockEntry>,
) -> HashSet<String> {
    let mut shadowed: HashSet<String> = records.keys().cloned().collect();
    for (key, entry) in lock {
        if is_agent_installed(entry) || is_linked(entry) || entry.source_type == SOURCE_TYPE_MANAGED
        {
            shadowed.insert(key.clone());
        }
    }
    shadowed
}

/// 把仍启用、且没被同名用户/agent 技能遮住的平台技能整包写进 `.agents/skills/<name>/`。
///
/// 比对的是**整棵树**的 `tree_hash`（与 DB 技能同一个函数）：包里的任何一个文件
/// （`SKILL.md`、`scripts/*.py`、`references/*`）变了，就等于"内容变了"，下一次同步
/// 会写回内置版本并 prune 掉多余文件。只看入口文件的 sha256 会让随包脚本变成
/// "永远不修的坏副本"，所以这里刻意比整棵树。
///
/// GC 只删除**上一份清单里有、这一份不再启用、而且不是用户/agent 技能**的目录。
fn sync_platform_skills(
    root: &Path,
    dir: &Path,
    records: &BTreeMap<String, SkillRecord>,
    lock: &mut BTreeMap<String, SkillLockEntry>,
    old: &PlatformSkillsManifest,
    report: &mut SkillSyncReport,
) -> Result<(), SkillSyncError> {
    fs::create_dir_all(dir)?;
    let shadowed = platform_shadowed(records, lock);
    let mut next: BTreeMap<String, String> = BTreeMap::new();
    let stamp = now_rfc3339();

    for skill in crate::platform_skills::PLATFORM_SKILLS {
        let key = skill.name.to_lowercase();
        if shadowed.contains(&key) {
            continue;
        }
        // 整包文件集：`SKILL.md` + `scripts/` + `references/`。哈希与写盘都按它来。
        let files = platform_files(skill);
        let hash = tree_hash(&files);
        let target = dir.join(skill.name);
        // 清单里的旧 hash 与磁盘内容都要对得上才算 unchanged：只看 hash 会被
        // "hash 登记了但文件被改/被删"骗过去，只看文件会被"目录里多了旧脚本"骗过去。
        let unchanged = old
            .skills
            .get(skill.name)
            .is_some_and(|recorded| *recorded == hash)
            && skill_dir_matches(&target, &files);
        if unchanged {
            report.platform_unchanged.push(skill.name.to_owned());
        } else {
            write_skill_dir(&target, &files, skill.name)?;
            report.platform_written.push(skill.name.to_owned());
        }
        next.insert(skill.name.to_owned(), hash.clone());
        let existing = lock.get(&key).cloned();
        lock.insert(
            key,
            SkillLockEntry {
                name: skill.name.to_owned(),
                description: skill.description(),
                owner: "platform".to_owned(),
                source: "platform".to_owned(),
                source_type: SOURCE_TYPE_PLATFORM.to_owned(),
                computed_hash: hash.clone(),
                confirmed: true,
                version: hash,
                license: None,
                allowed_tools: Vec::new(),
                installed_at: existing.map_or_else(|| stamp.clone(), |entry| entry.installed_at),
                updated_at: stamp.clone(),
                sync: None,
            },
        );
    }

    for name in old.skills.keys() {
        if next.contains_key(name) {
            continue;
        }
        let key = name.to_lowercase();
        if records.contains_key(&key) {
            continue;
        }
        if let Some(entry) = lock.get(&key)
            && (is_agent_installed(entry)
                || is_linked(entry)
                || entry.source_type == SOURCE_TYPE_MANAGED)
        {
            continue;
        }
        if !is_safe_segment(name) {
            continue;
        }
        let path = dir.join(name);
        if path.exists() {
            fs::remove_dir_all(&path)?;
            report.platform_pruned.push(name.clone());
        }
        lock.remove(&key);
    }

    write_platform_manifest(root, &next)?;
    Ok(())
}

// ---------------------------------------------------------------- 物化

/// 合并两个作用域的 DB 行：工作区级覆盖同名（大小写不敏感）用户级。
async fn merged_records(
    store: &dyn SkillStore,
    user_id: &str,
    workspace_id: WorkspaceId,
) -> Result<BTreeMap<String, SkillRecord>, SkillStoreError> {
    let mut merged: BTreeMap<String, SkillRecord> = BTreeMap::new();
    for record in store.list(user_id, None).await? {
        merged.insert(record.name.to_lowercase(), record);
    }
    for record in store.list(user_id, Some(workspace_id)).await? {
        merged.insert(record.name.to_lowercase(), record);
    }
    Ok(merged)
}

/// 把 DB 里的技能同步到 `<root>/.agents/skills/`（幂等）。
///
/// 调用点：每回合开始（`conversation::sync_session_system`）与 `POST /workspaces/{id}/skills/sync`。
/// 失败**不清任何目录**：物化是投影，读不到 DB 时最安全的动作是什么都不做。
pub async fn sync_workspace_skills(
    store: &dyn SkillStore,
    user_id: &str,
    workspace_id: WorkspaceId,
    root: &Path,
) -> Result<SkillSyncReport, SkillSyncError> {
    sync_workspace_skills_inner(store, user_id, workspace_id, root, false).await
}

/// 显式同步：跳过快速路径，重新核对/物化。API 的 `POST /skills/sync` 用这条。
pub async fn sync_workspace_skills_force(
    store: &dyn SkillStore,
    user_id: &str,
    workspace_id: WorkspaceId,
    root: &Path,
) -> Result<SkillSyncReport, SkillSyncError> {
    sync_workspace_skills_inner(store, user_id, workspace_id, root, true).await
}

async fn sync_workspace_skills_inner(
    store: &dyn SkillStore,
    user_id: &str,
    workspace_id: WorkspaceId,
    root: &Path,
    force: bool,
) -> Result<SkillSyncReport, SkillSyncError> {
    let dir = skills_dir(root);
    let mut report = SkillSyncReport::default();
    let state = read_sync_state(root);
    let mut lock = read_lock(&dir);
    let mut trees: BTreeMap<String, Vec<String>> = BTreeMap::new();
    // lock 是派生索引：文件丢失/损坏时用 state 里的所有权快照恢复归属。没有快照
    // （旧版本 state，或 state 也丢了）时保持保守的 agent 保护——绝不靠"磁盘内容
    // 碰巧与 DB 相同"推断所有权，那会把内容相同的 agent 自装误认成服务端技能。
    let mut restored_lock = false;
    if !lock_file_is_valid(&dir)
        && let Some(backup) = state.as_ref()
        && !backup.lock.is_empty()
    {
        tracing::warn!(
            path = %dir.join(SKILLS_LOCK_FILE).display(),
            "skills-lock.json 丢失或损坏，用 skills-sync.json 的所有权快照恢复"
        );
        lock = backup.lock.clone();
        trees = backup.trees.clone();
        restored_lock = true;
    }
    let records = merged_records(store, user_id, workspace_id).await?;
    let db_hash = records_fingerprint(&records);
    let platform_hash = platform_fingerprint();
    let disk_hash = disk_stat_fingerprint(&dir);
    if !force
        && let Some(state) = state.as_ref()
        && state.db == db_hash
        && state.platform == platform_hash
        && state.disk == disk_hash
    {
        report.unchanged = records.values().map(|record| record.name.clone()).collect();
        report.unchanged.sort();
        report.unchanged.dedup();
        report.visible = state.visible.clone().unwrap_or_else(|| {
            records
                .values()
                .filter(|record| record.enabled)
                .map(|record| record.name.clone())
                .collect()
        });
        report.platform_unchanged = crate::platform_skills::PLATFORM_SKILLS
            .iter()
            .map(|skill| skill.name.to_owned())
            .collect();
        return Ok(report);
    }
    let disk = list_skill_dirs(&dir);
    // 平台清单先读：发现阶段要用它把"我们写过的目录"和 agent 自装分开。
    // 空工作区也要物化全部平台技能，所以这里不再因为"什么都没有"提前返回。
    let old_platform = read_platform_manifest(root);
    fs::create_dir_all(&dir)?;

    // 1) 发现：磁盘上有、DB 里没有、lock 里也没记过 → agent 自装。
    //    平台清单里的目录不是自装（lock 丢了也一样），留给下面的平台同步重新登记。
    for (key, (name, path)) in &disk {
        if records.contains_key(key) || lock.contains_key(key) {
            continue;
        }
        if keep_as_platform_dir(&old_platform, name, path) {
            continue;
        }
        let files = read_dir_files(path)?;
        if files.is_empty() {
            continue;
        }
        lock.insert(key.clone(), agent_lock_entry(name, &files));
        report.discovered.push(name.clone());
    }

    // 2) 清理：lock 里有、DB 里没有的**服务端管理**技能（删除 / 换 scope）。
    //    agent 自装、linked、平台内置一律跳过。平台目录只由清单 GC 删，
    //    不走"DB 里没有就删"——否则全部内置技能下一轮就被清掉。
    for (key, entry) in lock.clone() {
        if records.contains_key(&key) {
            continue;
        }
        if is_agent_installed(&entry) || is_linked(&entry) || is_platform_owned(&entry) {
            continue;
        }
        if let Some((name, path)) = disk.get(&key) {
            // 快照可能比磁盘旧（lock 已推进、state 写失败后再丢 lock 等）：目录必须
            // **严格**等于快照记录的文件集与 `computed_hash` 才允许按托管删除；
            // 否则保留目录、改记 agent 自装（额外 `.git*`/过滤项也算"不是我们写的"）。
            let owns_dir = if restored_lock {
                restored_entry_owns_dir(path, &entry, trees.get(&key).map(Vec::as_slice))
            } else {
                true
            };
            if owns_dir {
                fs::remove_dir_all(path)?;
                report.pruned.push(entry.name.clone());
                lock.remove(&key);
            } else {
                // 尽力读：目录里可能有非 UTF-8 文件，读不出正文也不能让整次同步失败
                // （否则既不登记碰撞也不提交索引，下一轮还会卡在同一处）。
                let files = read_dir_files(path).unwrap_or_default();
                lock.insert(key.clone(), agent_lock_entry(name, &files));
                report.collisions.push(entry.name.clone());
            }
            continue;
        }
        lock.remove(&key);
    }

    // 3) 物化可见技能，并重写 lock / manifest。
    let mut visible: BTreeMap<String, String> = BTreeMap::new();
    for (key, record) in &records {
        let existing = lock.get(key).cloned();
        // 名字被 agent 自装（或 reconciler）占着：**永不覆盖**。
        if let Some(entry) = &existing
            && (is_agent_installed(entry) || is_linked(entry))
        {
            report.collisions.push(record.name.clone());
            continue;
        }
        // 恢复自 state 快照的条目可能过期：只有目录仍**严格**等于快照记录的文件集
        // 与 `computed_hash` 时才信任其所有权；否则按未知内容保护（可能是 agent
        // 新装的同名目录），不拿 DB 内容覆盖/裁剪。
        //
        // 校验对象是**实际物化目标**，不是发现结果 `disk`：目录里没有 `SKILL.md`
        // 时 `list_skill_dirs` 不会列出它，但目录可能仍有残留文件——直接写会覆盖/
        // 裁剪现存内容。目标不存在时才允许不经校验创建。
        if restored_lock
            && let Some(entry) = &existing
            && !is_agent_installed(entry)
            && !is_linked(entry)
        {
            let target = dir.join(&record.name);
            if target.is_dir()
                && !restored_entry_owns_dir(&target, entry, trees.get(key).map(Vec::as_slice))
            {
                let files = read_dir_files(&target).unwrap_or_default();
                lock.insert(key.clone(), agent_lock_entry(&record.name, &files));
                report.collisions.push(record.name.clone());
                continue;
            }
        }
        // 无 lock 条目但目录已存在：所有权不明（lock 丢失且没有 state 快照时才会走到
        // 这里，也可能是 agent 写过）。按"别人的内容"处理并把目录认成 agent 自装，
        // 先保住文件；报告里点名。**不**按"内容与 DB 相同"猜归属：agent 自装的内容
        // 可能恰好一样，认领后会被 DB 更新覆盖/裁剪，违反"agent 技能永不替换"。
        // 例外：目录是平台资产（清单登记过，或正文与内置逐字节相同）——那是我们写的，
        // 用户行应当覆盖它，而不是被当成 agent 自装冻住。
        if existing.is_none()
            && let Some((name, path)) = disk.get(key)
            && !keep_as_platform_dir(&old_platform, name, path)
        {
            let files = read_dir_files(path)?;
            lock.insert(key.clone(), agent_lock_entry(name, &files));
            report.collisions.push(record.name.clone());
            continue;
        }
        // 停用：目录留着（重新启用不用重新上传），但不进用户 manifest。
        // 同名平台目录要换成用户版本，否则"停用仍然遮住内置"时磁盘上还是内置正文。
        if !record.enabled {
            if crate::platform_skills::get(&record.name).is_some() {
                let files = record.effective_files();
                let hash = tree_hash(&files);
                let target = dir.join(&record.name);
                let already = existing.as_ref().is_some_and(|entry| {
                    entry.source_type == SOURCE_TYPE_MANAGED
                        && entry.computed_hash == hash
                        && skill_dir_matches(&target, &files)
                });
                if !already {
                    write_skill_dir(&target, &files, &record.name)?;
                }
                let stamp = now_rfc3339();
                lock.insert(
                    key.clone(),
                    SkillLockEntry {
                        name: record.name.clone(),
                        description: record.description.clone().unwrap_or_default(),
                        owner: "user".to_owned(),
                        source: "user".to_owned(),
                        source_type: SOURCE_TYPE_MANAGED.to_owned(),
                        computed_hash: hash,
                        confirmed: record.confirmed,
                        version: record.updated_at.clone(),
                        license: None,
                        allowed_tools: record.allowed_tools.clone(),
                        installed_at: existing
                            .map_or_else(|| stamp.clone(), |entry| entry.installed_at),
                        updated_at: stamp,
                        sync: None,
                    },
                );
            }
            continue;
        }
        let files = record.effective_files();
        let hash = tree_hash(&files);
        let target = dir.join(&record.name);
        let unchanged = existing
            .as_ref()
            .is_some_and(|entry| entry.computed_hash == hash && skill_dir_matches(&target, &files));
        if unchanged {
            report.unchanged.push(record.name.clone());
        } else {
            write_skill_dir(&target, &files, &record.name)?;
            report.written.push(record.name.clone());
        }
        let stamp = now_rfc3339();
        lock.insert(
            key.clone(),
            SkillLockEntry {
                name: record.name.clone(),
                description: record.description.clone().unwrap_or_default(),
                owner: "user".to_owned(),
                source: "user".to_owned(),
                source_type: SOURCE_TYPE_MANAGED.to_owned(),
                computed_hash: hash.clone(),
                confirmed: record.confirmed,
                version: record.updated_at.clone(),
                license: None,
                allowed_tools: record.allowed_tools.clone(),
                installed_at: existing.map_or_else(|| stamp.clone(), |entry| entry.installed_at),
                updated_at: stamp,
                sync: None,
            },
        );
        visible.insert(record.name.clone(), hash);
    }
    report.visible = visible.keys().cloned().collect();

    // 平台技能在用户物化之后写：同名用户/工作区行已经占住目录，这里跳过并 GC。
    sync_platform_skills(root, &dir, &records, &mut lock, &old_platform, &mut report)?;

    write_manifest(&dir, &visible)?;
    write_lock(&dir, &lock)?;
    // 状态只在完整同步成功后推进；任意一步失败，下一回合会保守地重跑。
    let _ = write_sync_state(
        root,
        &SyncState {
            db: records_fingerprint(&records),
            platform: platform_fingerprint().to_owned(),
            disk: disk_stat_fingerprint(&dir),
            // 和 lock 同一份所有权数据 + 严格校验用的文件路径：lock 丢失/损坏时的
            // 可信恢复来源（越旧越保守，不严格匹配就保护目录）。
            lock: lock.clone(),
            trees: lock_trees(&lock, &records, state.as_ref().map(|state| &state.trees)),
            visible: Some(report.visible.clone()),
        },
    );
    Ok(report)
}

// ---------------------------------------------------------------- 同步快速路径

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SyncState {
    db: String,
    platform: String,
    disk: String,
    /// `skills-lock.json` 的**所有权快照**（与 lock 同一份数据）。
    ///
    /// lock 是派生索引：文件丢失/损坏时，用这份**可信的持久记录**恢复归属，
    /// 而不是靠"内容碰巧与 DB 相同"猜（agent 自装的内容可能恰好一样）。
    /// 旧版本 state 没有该字段 → 空，走保守的 agent 保护。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    lock: BTreeMap<String, SkillLockEntry>,
    /// 每份托管目录上次物化的文件路径（小写名 → 路径）。恢复条目唯一的严格校验依据：
    /// 只凭 `computed_hash` 无法区分"内容相同但多出 `.git*`/过滤项"的目录。
    /// 旧版本 state 没有该字段 → 空，恢复条目一律不被信任（保守保护）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    trees: BTreeMap<String, Vec<String>>,
    /// 上次完整同步提交的用户可见清单（`report.visible`）。快速路径必须返回
    /// **已提交**的可见性：恢复冲突时技能不进 manifest，但 DB 行仍是 enabled，
    /// 不能从 DB 行重新推断。`None` = 旧版本 state（退回旧行为）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    visible: Option<Vec<String>>,
}

fn state_path(root: &Path) -> PathBuf {
    root.join(SKILLS_SYNC_STATE_FILE)
}

fn read_sync_state(root: &Path) -> Option<SyncState> {
    let bytes = fs::read(state_path(root)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_sync_state(root: &Path, state: &SyncState) -> std::io::Result<()> {
    let path = state_path(root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec(state).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(tmp, path)
}

/// DB 指纹：只看会让磁盘投影变化的字段，不读技能正文。
fn records_fingerprint(records: &BTreeMap<String, SkillRecord>) -> String {
    let mut hasher = Sha256::new();
    for (key, record) in records {
        hasher.update(key.as_bytes());
        hasher.update([0]);
        hasher.update(record.name.as_bytes());
        hasher.update([0]);
        if record.content_hash.is_empty() {
            let files = record.effective_files();
            hasher.update(tree_hash(&files).as_bytes());
        } else {
            hasher.update(record.content_hash.as_bytes());
        }
        hasher.update([0]);
        hasher.update(record.updated_at.as_bytes());
        hasher.update([0]);
        hasher.update([u8::from(record.enabled)]);
        hasher.update([0]);
        if let Some(workspace) = record.workspace_id {
            hasher.update(workspace.to_string().as_bytes());
        }
        hasher.update(b"\n");
    }
    format!("sha256:{}", roostbot_core::hash::to_hex(&hasher.finalize()))
}

/// 平台资产指纹只算一次；资产编进二进制，进程内不会变化。
fn platform_fingerprint() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| {
        let mut hasher = Sha256::new();
        for skill in crate::platform_skills::PLATFORM_SKILLS {
            hasher.update(skill.name.as_bytes());
            for (path, body) in skill.files {
                hasher.update(path.as_bytes());
                hasher.update([0]);
                hasher.update(body.as_bytes());
                hasher.update([0]);
            }
        }
        format!("sha256:{}", roostbot_core::hash::to_hex(&hasher.finalize()))
    })
}

/// 磁盘指纹：递归 stat（path + type + mtime + size），不读正文。
///
/// 两份索引文件（`.skills_manifest.json` / `skills-lock.json`）也在指纹里：它们是
/// 同步的产物，删掉/改坏后下一次同步必须能发现并补写（快速路径否则会一直命中，
/// 清单就永久缺失）。不能按**文件名**跳过——技能包里的同名文件（如
/// `demo/references/skills-lock.json`，`normalize_skill_path` 接受）是合法内容，
/// 改它同样要让缓存失效。父目录的 mtime 也算：原子替换（`rename` 覆盖）可以保留
/// 文件自身的 size/mtime，但会更新目录的 mtime。完整同步是先写索引、后记状态，
/// 所以没变化的下一轮仍命中缓存。
fn disk_stat_fingerprint(dir: &Path) -> String {
    /// 把 mtime 编进指纹。纪元前的时间也要保留**方向 + 时长**：`duration_since`
    /// 对 1970 之前返回 `Err`，直接丢掉会让两个不同的有效 mtime 编成同一个指纹
    /// （归档恢复可以合法地产生纪元前 mtime）。
    fn hash_mtime(meta: &fs::Metadata, hasher: &mut Sha256) {
        let Ok(modified) = meta.modified() else {
            return;
        };
        match modified.duration_since(std::time::UNIX_EPOCH) {
            Ok(after) => {
                hasher.update(b"+");
                hasher.update(after.as_nanos().to_le_bytes());
            }
            Err(before) => {
                hasher.update(b"-");
                hasher.update(before.duration().as_nanos().to_le_bytes());
            }
        }
    }
    fn walk(dir: &Path, root: &Path, hasher: &mut Sha256) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let rel = path.strip_prefix(root).unwrap_or(&path);
            hasher.update(rel.to_string_lossy().replace('\\', "/").as_bytes());
            hasher.update([0]);
            if meta.is_dir() {
                hasher.update(b"d");
                hash_mtime(&meta, hasher);
                walk(&path, root, hasher);
            } else {
                hasher.update(b"f");
                hasher.update(meta.len().to_le_bytes());
                hash_mtime(&meta, hasher);
            }
            hasher.update([0]);
        }
    }
    let mut hasher = Sha256::new();
    // 指纹根（`.agents/skills/`）自身的 state 也进哈希：整个目录被删/重建、或索引
    // 文件被原子替换时，目录 mtime 会变；空目录与不存在的目录也不能同哈希。
    match fs::metadata(dir) {
        Ok(meta) => {
            hasher.update(b"d");
            hash_mtime(&meta, &mut hasher);
        }
        Err(_) => hasher.update(b"missing"),
    }
    walk(dir, dir, &mut hasher);
    format!("sha256:{}", roostbot_core::hash::to_hex(&hasher.finalize()))
}

// ---------------------------------------------------------------- agent 自装（读侧）

/// 磁盘上一个 agent 自装技能（或任何不在 DB 里的技能目录）的元数据。
///
/// 内容不预读：列表只要名字 / 描述 / 文件大小，读文件走 [`Self::read`]。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSkillMeta {
    pub name: String,
    pub description: Option<String>,
    pub entry_path: String,
    /// 相对路径 → 字节数。
    pub sizes: BTreeMap<String, u64>,
    /// 这个技能在磁盘上的目录。
    pub dir: PathBuf,
}

impl AgentSkillMeta {
    #[must_use]
    pub fn file_count(&self) -> u32 {
        u32::try_from(self.sizes.len()).unwrap_or(u32::MAX)
    }

    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.sizes.values().sum()
    }

    /// 读一个文件。非 UTF-8 或读不到返回 `None`（文件工具按"不存在/不可读"处理）。
    #[must_use]
    pub fn read(&self, rel: &str) -> Option<String> {
        let rel = normalize_skill_path(rel)?;
        if !self.sizes.contains_key(&rel) {
            return None;
        }
        fs::read_to_string(self.dir.join(rel)).ok()
    }

    /// 整棵目录的内容（API 的 `/content` 用）。
    #[must_use]
    pub fn files(&self) -> BTreeMap<String, String> {
        self.sizes
            .keys()
            .filter_map(|rel| self.read(rel).map(|content| (rel.clone(), content)))
            .collect()
    }
}

/// 列出一台工作区里 **agent 自装** 的技能。
///
/// `managed_lower` 是 DB 里已有的名字（小写）；lock 里标明是服务端管理/platform 的
/// 目录（DB 行刚被删、同步还没跑）也排除——它们等着被清理，不该在列表里冒充 agent 自装。
#[must_use]
pub fn list_agent_skills<S: std::hash::BuildHasher>(
    root: &Path,
    managed_lower: &HashSet<String, S>,
) -> Vec<AgentSkillMeta> {
    let dir = skills_dir(root);
    let lock = read_lock(&dir);
    let mut skills = Vec::new();
    for (key, (name, path)) in list_skill_dirs(&dir) {
        if managed_lower.contains(&key) {
            continue;
        }
        if let Some(entry) = lock.get(&key)
            && !is_agent_installed(entry)
        {
            continue;
        }
        let mut sizes = BTreeMap::new();
        let mut total = 0u64;
        if collect_sizes(&path, &path, &mut sizes, &mut total).is_err() {
            continue;
        }
        if sizes.is_empty() || total > AGENT_SCAN_MAX_TOTAL_BYTES {
            continue;
        }
        let entry_path = DEFAULT_ENTRY_PATH.to_owned();
        let content = fs::read_to_string(path.join(&entry_path)).unwrap_or_default();
        let description = parse_frontmatter(&content).1;
        skills.push(AgentSkillMeta {
            name,
            description,
            entry_path,
            sizes,
            dir: path,
        });
    }
    skills.sort_by(|left, right| left.name.to_lowercase().cmp(&right.name.to_lowercase()));
    skills
}

fn collect_sizes(
    root: &Path,
    dir: &Path,
    sizes: &mut BTreeMap<String, u64>,
    total: &mut u64,
) -> Result<(), std::io::Error> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if file_name == "__pycache__" || file_name.starts_with(".git") {
            continue;
        }
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            collect_sizes(root, &path, sizes, total)?;
            continue;
        }
        if !kind.is_file() {
            continue;
        }
        let rel = path
            .strip_prefix(root)
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        let Some(rel) = normalize_skill_path(&rel) else {
            continue;
        };
        let len = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
        *total += len;
        if sizes.len() as u64 >= AGENT_SCAN_MAX_FILES {
            return Ok(());
        }
        sizes.insert(rel, len);
    }
    Ok(())
}

/// 把一个 agent 自装技能包成 [`SkillRecord`]，供文件挂载点（`SkillFs`）合并读写。
#[must_use]
pub fn agent_record(
    meta: &AgentSkillMeta,
    user_id: &str,
    workspace_id: Option<WorkspaceId>,
) -> SkillRecord {
    let files = meta.files();
    let content = files.get(&meta.entry_path).cloned().unwrap_or_default();
    SkillRecord {
        id: uuid::Uuid::nil(),
        user_id: user_id.to_owned(),
        workspace_id,
        name: meta.name.clone(),
        description: meta.description.clone(),
        content,
        content_hash: tree_hash(&files),
        file_count: u32::try_from(files.len()).unwrap_or(u32::MAX),
        files,
        entry_path: meta.entry_path.clone(),
        command: None,
        allowed_tools: Vec::new(),
        confirmed: true,
        source_plugin: None,
        enabled: true,
        created_at: String::new(),
        updated_at: String::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use roostbot_store::{MAX_SKILL_ENTRY_BYTES, MAX_SKILL_FILE_BYTES, MemorySkillStore, NewSkill};
    use roostbot_tools::FileSystem;

    use super::*;

    fn root(temp: &tempfile::TempDir) -> PathBuf {
        temp.path().to_path_buf()
    }

    fn skill_files() -> BTreeMap<String, String> {
        BTreeMap::from([
            (DEFAULT_ENTRY_PATH.to_owned(), "# demo\n\n说明\n".to_owned()),
            ("references/a.md".to_owned(), "参考\n".to_owned()),
            ("scripts/x.py".to_owned(), "print(1)\n".to_owned()),
        ])
    }

    fn write(root: &Path, rel: &str, content: &str) {
        let path = skills_dir(root).join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn read(root: &Path, rel: &str) -> Option<String> {
        fs::read_to_string(skills_dir(root).join(rel)).ok()
    }

    /// frontmatter 剥离：整行 `---` 才算闭合，正文原样保留（含其后的空行）。
    #[test]
    fn strip_frontmatter_keeps_the_body_only() {
        let with = "---\nname: demo\ndescription: 说明\n---\n\n# 正文\n\n内容\n";
        assert_eq!(strip_frontmatter(with), "# 正文\n\n内容\n");
        // CRLF 与末尾没有换行同样成立。
        assert_eq!(
            strip_frontmatter("---\r\nname: demo\r\n---\r\n# 正文"),
            "# 正文"
        );
        // 没有 frontmatter / 没有闭合：原样返回，不能把正文吃掉。
        assert_eq!(strip_frontmatter("# 只有正文\n"), "# 只有正文\n");
        assert_eq!(strip_frontmatter(""), "");
        assert_eq!(
            strip_frontmatter("---\nname: demo\n# 正文\n"),
            "---\nname: demo\n# 正文\n"
        );
        // 正文里的分隔线不是闭合标记的替身：第一段 `---` 之后才是头部。
        assert_eq!(
            strip_frontmatter("---\nname: demo\n---\n# 正文\n\n---\n\n尾\n"),
            "# 正文\n\n---\n\n尾\n"
        );
    }

    async fn store_with(files: BTreeMap<String, String>, name: &str) -> Arc<MemorySkillStore> {
        let store = Arc::new(MemorySkillStore::new());
        let entry = files.get(DEFAULT_ENTRY_PATH).cloned().unwrap_or_default();
        store
            .create(NewSkill::new("user-alice", None, name, entry).with_files(files))
            .await
            .expect("建技能");
        store
    }

    #[tokio::test]
    async fn materializes_the_whole_tree_manifest_and_lock() {
        let temp = tempfile::tempdir().unwrap();
        let store = store_with(skill_files(), "demo").await;

        let report = sync_workspace_skills(
            store.as_ref(),
            "user-alice",
            WorkspaceId::now(),
            &root(&temp),
        )
        .await
        .expect("同步");

        assert_eq!(report.visible, vec!["demo".to_owned()]);
        for rel in ["demo/SKILL.md", "demo/references/a.md", "demo/scripts/x.py"] {
            assert!(read(&root(&temp), rel).is_some(), "缺文件: {rel}");
        }
        let manifest: SkillsManifest =
            read_json(&skills_dir(&root(&temp)).join(SKILLS_MANIFEST_FILE)).expect("manifest");
        assert_eq!(manifest.skills.len(), 1);
        assert_eq!(manifest.skills["demo"], tree_hash(&skill_files()));

        let lock: SkillsLockFile =
            read_json(&skills_dir(&root(&temp)).join(SKILLS_LOCK_FILE)).expect("lock");
        let entry = &lock.skills["demo"];
        assert_eq!(entry.owner, "user");
        assert_eq!(entry.source_type, SOURCE_TYPE_MANAGED);
        assert!(entry.confirmed);
        assert!(!entry.version.is_empty());
        assert_eq!(entry.computed_hash, tree_hash(&skill_files()));
        assert!(!is_agent_installed(entry));
    }

    #[tokio::test]
    async fn sync_is_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let store = store_with(skill_files(), "demo").await;
        let workspace = WorkspaceId::now();
        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert!(report.written.is_empty(), "{report:?}");
        assert_eq!(report.unchanged, vec!["demo".to_owned()]);
    }

    #[tokio::test]
    async fn agent_installed_skill_is_discovered_and_never_deleted() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(MemorySkillStore::new());
        let workspace = WorkspaceId::now();
        // agent 在沙箱里直接写（等价于 bash 写文件）。
        write(
            &root(&temp),
            "mine/SKILL.md",
            "---\nname: mine\ndescription: agent 自己装的\n---\n# mine\n",
        );

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert_eq!(report.discovered, vec!["mine".to_owned()]);
        assert!(
            report.visible.is_empty(),
            "agent 自装不进 manifest: {report:?}"
        );

        // 再同步一次：文件还在。
        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert!(read(&root(&temp), "mine/SKILL.md").is_some());

        let lock: SkillsLockFile =
            read_json(&skills_dir(&root(&temp)).join(SKILLS_LOCK_FILE)).unwrap();
        let entry = &lock.skills["mine"];
        assert_eq!(entry.owner, "user");
        assert_eq!(entry.source_type, SOURCE_TYPE_AGENT);
        assert!(is_agent_installed(entry));
        assert!(entry.confirmed);

        // DB 里建一个技能再删掉：管理的目录被清，agent 自装的不动。
        store
            .create(NewSkill::new("user-alice", None, "demo", "# demo\n"))
            .await
            .unwrap();
        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert!(read(&root(&temp), "demo/SKILL.md").is_some());
        store.delete("user-alice", None, "demo").await.unwrap();
        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert_eq!(report.pruned, vec!["demo".to_owned()]);
        assert!(
            read(&root(&temp), "demo/SKILL.md").is_none(),
            "DB 删除应清目录"
        );
        assert!(
            read(&root(&temp), "mine/SKILL.md").is_some(),
            "agent 自装永不删除"
        );
    }

    #[tokio::test]
    async fn unchanged_sync_takes_the_fingerprint_fast_path() {
        let temp = tempfile::tempdir().unwrap();
        let store = store_with(skill_files(), "demo").await;
        let workspace = WorkspaceId::now();
        let root = root(&temp);

        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        assert!(
            root.join(SKILLS_SYNC_STATE_FILE).is_file(),
            "完整同步后应写状态文件"
        );

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        assert!(report.written.is_empty(), "没变化不该重写: {report:?}");
        assert_eq!(report.unchanged, vec!["demo".to_owned()]);

        // 沙箱里 agent 自装/改一个文件：stat 指纹变化，不能命中 fast path。
        write(
            &root,
            "mine/SKILL.md",
            "---\nname: mine\ndescription: agent 自己装的\n---\n# mine\n",
        );
        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        assert_eq!(report.discovered, vec!["mine".to_owned()]);
    }

    /// 清单被删掉后，下一次**普通**同步必须走完整同步并写回清单。
    ///
    /// 磁盘指纹曾经无条件跳过两份索引文件：删掉 `.skills_manifest.json` 后 stat
    /// 指纹不变，快速路径直接返回成功，缺失的清单就永久保留。
    #[tokio::test]
    async fn deleted_manifest_is_rewritten_on_the_next_normal_sync() {
        let temp = tempfile::tempdir().unwrap();
        let store = store_with(skill_files(), "demo").await;
        let workspace = WorkspaceId::now();
        let root = root(&temp);

        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        let manifest_path = skills_dir(&root).join(SKILLS_MANIFEST_FILE);
        assert!(manifest_path.is_file(), "完整同步后应有清单");
        fs::remove_file(&manifest_path).unwrap();

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        assert!(
            manifest_path.is_file(),
            "清单缺失时下一次普通同步必须写回: {report:?}"
        );
        let manifest: SkillsManifest = read_json(&manifest_path).expect("manifest");
        assert_eq!(manifest.skills["demo"], tree_hash(&skill_files()));

        // 写回索引并记状态之后，没变化的同步仍走快速路径、不再重写清单。
        let before = fs::metadata(&manifest_path).unwrap().modified().unwrap();
        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        assert!(report.written.is_empty(), "{report:?}");
        let after = fs::metadata(&manifest_path).unwrap().modified().unwrap();
        assert_eq!(before, after, "没变化不该重写清单");
    }

    /// 技能包里的同名文件（如 `demo/references/skills-lock.json`）是合法技能内容，
    /// 磁盘指纹不能按文件名跳过它：内容/大小变了必须让缓存失效，完整同步再修回来。
    #[tokio::test]
    async fn nested_index_named_skill_file_change_invalidates_the_fingerprint() {
        let mut files = skill_files();
        files.insert("references/skills-lock.json".to_owned(), "v1\n".to_owned());
        let temp = tempfile::tempdir().unwrap();
        let store = store_with(files, "demo").await;
        let workspace = WorkspaceId::now();
        let root = root(&temp);

        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        // agent 在沙箱里改这个合法技能文件（大小与内容都变）。
        write(
            &root,
            "demo/references/skills-lock.json",
            "agent 改过的版本\n",
        );

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        assert_eq!(report.written, vec!["demo".to_owned()], "{report:?}");
        assert_eq!(
            read(&root, "demo/references/skills-lock.json").as_deref(),
            Some("v1\n"),
            "完整同步应把技能文件恢复成 DB 内容"
        );
    }

    /// 指纹根自身的 state 也在哈希里：不存在的目录与空目录不能同指纹（否则整个
    /// `.agents/skills/` 被删掉后快速路径会把「没有目录」误判成「空目录没变化」）。
    #[test]
    fn disk_fingerprint_distinguishes_missing_and_empty_skills_dir() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(SKILLS_DIR);
        let missing = disk_stat_fingerprint(&dir);
        fs::create_dir_all(&dir).unwrap();
        let empty = disk_stat_fingerprint(&dir);
        assert_ne!(missing, empty, "缺目录与空目录必须区分");
    }

    /// 纪元前 mtime 也是有效时间：方向 + 时长都要进指纹，不能被丢弃成同一个值。
    #[test]
    fn disk_fingerprint_keeps_pre_epoch_mtimes_distinct() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join(SKILLS_DIR);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(DEFAULT_ENTRY_PATH);
        fs::write(&path, "x").unwrap();
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        let earlier = std::time::UNIX_EPOCH - std::time::Duration::from_secs(20);
        let later = std::time::UNIX_EPOCH - std::time::Duration::from_secs(10);
        let _ = file.set_modified(earlier);
        // 有的文件系统会把纪元前时间夹到 0（或拒绝）：夹住就无从区分，跳过该断言。
        if file.metadata().unwrap().modified().unwrap() >= std::time::UNIX_EPOCH {
            return;
        }
        let first = disk_stat_fingerprint(&dir);
        file.set_modified(later).unwrap();
        let second = disk_stat_fingerprint(&dir);
        assert_ne!(first, second, "两个不同的纪元前 mtime 必须产生不同指纹");
    }

    /// 锁文件丢失但 state 里有所有权快照：按快照恢复 managed，DB 技能保持可见。
    /// 不靠"磁盘内容与 DB 相同"猜归属。
    #[tokio::test]
    async fn deleted_lock_is_restored_from_the_sync_state_backup() {
        let temp = tempfile::tempdir().unwrap();
        let store = store_with(skill_files(), "demo").await;
        let workspace = WorkspaceId::now();
        let root = root(&temp);

        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        fs::remove_file(skills_dir(&root).join(SKILLS_LOCK_FILE)).unwrap();

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        assert!(report.collisions.is_empty(), "{report:?}");
        let manifest: SkillsManifest =
            read_json(&skills_dir(&root).join(SKILLS_MANIFEST_FILE)).expect("manifest");
        assert_eq!(manifest.skills["demo"], tree_hash(&skill_files()));
        let lock: SkillsLockFile =
            read_json(&skills_dir(&root).join(SKILLS_LOCK_FILE)).expect("lock");
        assert_eq!(
            lock.skills["demo"].source_type, SOURCE_TYPE_MANAGED,
            "lock 丢失后应从 state 快照恢复 managed，而不是降级成 agent"
        );
    }

    /// 快照可能比磁盘旧：恢复出来的 managed 条目不能直接删掉"同名但内容已被替换"
    /// 的目录。只有目录内容仍与条目的 `computed_hash` 一致时才允许按托管删除。
    #[tokio::test]
    async fn stale_lock_snapshot_does_not_prune_agent_replaced_dir() {
        let temp = tempfile::tempdir().unwrap();
        let store = store_with(skill_files(), "demo").await;
        let workspace = WorkspaceId::now();
        let root = root(&temp);

        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        // DB 删掉 demo（state 快照里仍记着它是 managed），agent 用同名目录装了别的内容。
        store.delete("user-alice", None, "demo").await.unwrap();
        fs::remove_dir_all(skills_dir(&root).join("demo")).unwrap();
        write(
            &root,
            "demo/SKILL.md",
            "---\nname: demo\ndescription: agent 新装\n---\n# agent\n",
        );
        // lock 丢失 → 恢复的是旧快照。
        fs::remove_file(skills_dir(&root).join(SKILLS_LOCK_FILE)).unwrap();

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        assert!(
            read(&root, "demo/SKILL.md").is_some(),
            "快照失效时不能删除 agent 新装的同名目录: {report:?}"
        );
        assert!(report.pruned.is_empty(), "{report:?}");
        assert_eq!(report.collisions, vec!["demo".to_owned()], "{report:?}");
        let lock: SkillsLockFile =
            read_json(&skills_dir(&root).join(SKILLS_LOCK_FILE)).expect("lock");
        assert!(
            is_agent_installed(&lock.skills["demo"]),
            "被替换的目录应改记 agent 自装"
        );
    }

    /// 恢复的 managed 条目在 DB 行仍存在时也不能直接覆盖同名目录：目录与快照记录
    /// 严格不一致（agent 改过）→ 保护 agent 内容、报 collision，不写 DB。
    #[tokio::test]
    async fn stale_lock_snapshot_does_not_overwrite_agent_replaced_db_skill() {
        let temp = tempfile::tempdir().unwrap();
        let store = store_with(skill_files(), "demo").await;
        let workspace = WorkspaceId::now();
        let root = root(&temp);

        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        // agent 改了 demo 正文；DB 行不变，但 lock 丢失后恢复的是旧快照。
        write(&root, "demo/SKILL.md", "agent 改过的正文\n");
        fs::remove_file(skills_dir(&root).join(SKILLS_LOCK_FILE)).unwrap();

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        assert_eq!(report.collisions, vec!["demo".to_owned()], "{report:?}");
        assert_eq!(
            read(&root, "demo/SKILL.md").as_deref(),
            Some("agent 改过的正文\n"),
            "stale 快照不能拿 DB 内容覆盖 agent 改过的同名目录"
        );
    }

    /// 恢复条目删除目录前必须做严格目录检查：内容与快照一致但多出 `.git/` 时，
    /// 过滤后的哈希相同会误判"这是我们写的"，此时不能 `remove_dir_all`。
    #[tokio::test]
    async fn stale_lock_snapshot_does_not_prune_dir_with_extra_git() {
        let temp = tempfile::tempdir().unwrap();
        let store = store_with(skill_files(), "demo").await;
        let workspace = WorkspaceId::now();
        let root = root(&temp);

        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        // DB 删掉 demo；agent 在原目录里加了仓库元数据（期望文件本身没变）。
        store.delete("user-alice", None, "demo").await.unwrap();
        write(&root, "demo/.git/HEAD", "ref: refs/heads/main\n");
        fs::remove_file(skills_dir(&root).join(SKILLS_LOCK_FILE)).unwrap();

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        assert!(report.pruned.is_empty(), "{report:?}");
        assert_eq!(report.collisions, vec!["demo".to_owned()], "{report:?}");
        assert!(
            read(&root, "demo/.git/HEAD").is_some(),
            "严格校验失败时不能删除含额外 .git 的目录"
        );
    }

    /// 严格模式把符号链接等非普通文件当未知：不能凭"过滤后的哈希一致"删除含链接的目录。
    #[cfg(unix)]
    #[tokio::test]
    async fn stale_lock_snapshot_does_not_prune_dir_with_extra_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let store = store_with(skill_files(), "demo").await;
        let workspace = WorkspaceId::now();
        let root = root(&temp);

        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        store.delete("user-alice", None, "demo").await.unwrap();
        std::os::unix::fs::symlink("SKILL.md", skills_dir(&root).join("demo/notes-link")).unwrap();
        fs::remove_file(skills_dir(&root).join(SKILLS_LOCK_FILE)).unwrap();

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        assert!(report.pruned.is_empty(), "{report:?}");
        assert_eq!(report.collisions, vec!["demo".to_owned()], "{report:?}");
        assert!(
            fs::symlink_metadata(skills_dir(&root).join("demo/notes-link")).is_ok(),
            "额外符号链接存在时不能删除目录"
        );
    }

    /// 冲突目录里有非 UTF-8 文件时，保护路径要尽力而为：不让整次同步失败。
    #[tokio::test]
    async fn conflicting_dir_with_non_utf8_file_keeps_sync_working() {
        let temp = tempfile::tempdir().unwrap();
        let store = store_with(skill_files(), "demo").await;
        let workspace = WorkspaceId::now();
        let root = root(&temp);

        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        store.delete("user-alice", None, "demo").await.unwrap();
        fs::write(skills_dir(&root).join("demo/notes.bin"), [0xff, 0xfe, 0x00]).unwrap();
        fs::remove_file(skills_dir(&root).join(SKILLS_LOCK_FILE)).unwrap();

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .expect("非 UTF-8 额外文件不应让同步失败");
        assert!(report.pruned.is_empty(), "{report:?}");
        assert_eq!(report.collisions, vec!["demo".to_owned()], "{report:?}");
        assert!(
            skills_dir(&root).join("demo/notes.bin").is_file(),
            "保护路径要保留冲突目录里的文件"
        );
    }

    /// 目标目录没有 `SKILL.md`（发现阶段看不到）也不能跳过归属校验直接写：
    /// 否则会覆盖并裁剪目录里 agent 留下的内容。
    #[tokio::test]
    async fn stale_lock_snapshot_checks_materialize_target_without_entry_file() {
        let temp = tempfile::tempdir().unwrap();
        let store = store_with(skill_files(), "demo").await;
        let workspace = WorkspaceId::now();
        let root = root(&temp);

        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        fs::remove_file(skills_dir(&root).join("demo/SKILL.md")).unwrap();
        write(&root, "demo/notes.md", "agent notes\n");
        fs::remove_file(skills_dir(&root).join(SKILLS_LOCK_FILE)).unwrap();

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        assert_eq!(report.collisions, vec!["demo".to_owned()], "{report:?}");
        assert_eq!(
            read(&root, "demo/notes.md").as_deref(),
            Some("agent notes\n"),
            "没有 SKILL.md 的残留目录也不能被覆盖/裁剪"
        );
    }

    /// 停用技能的目录/哈希可能落后于 DB：快照路径必须与 `computed_hash` 是同一次
    /// 物化的结果，否则 lock 丢失后会把从未被 agent 改过的目录误判成 agent 内容。
    #[tokio::test]
    async fn disabled_skill_snapshot_paths_track_the_materialized_hash() {
        let temp = tempfile::tempdir().unwrap();
        let mut files = skill_files();
        files.insert("references/old.md".to_owned(), "旧\n".to_owned());
        let store = store_with(files, "demo").await;
        let workspace = WorkspaceId::now();
        let root = root(&temp);
        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();

        // 停用 + 改 DB 文件树：目录不重写，lock 还是旧 hash。
        let mut newer = skill_files();
        newer.insert("references/new.md".to_owned(), "新\n".to_owned());
        store
            .update(
                "user-alice",
                None,
                "demo",
                roostbot_store::SkillPatch {
                    enabled: Some(false),
                    files: Some(newer),
                    ..roostbot_store::SkillPatch::default()
                },
            )
            .await
            .unwrap();
        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();

        fs::remove_file(skills_dir(&root).join(SKILLS_LOCK_FILE)).unwrap();
        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        assert!(report.collisions.is_empty(), "{report:?}");
        assert!(
            read(&root, "demo/SKILL.md").is_some(),
            "目录不能被误判成 agent 内容"
        );
    }

    /// 快速路径必须返回上次提交的可见清单：恢复冲突把技能挡在 manifest 外后，
    /// 下一轮不能又从 DB 行把它报成 visible。
    #[tokio::test]
    async fn fast_path_reports_committed_visibility_after_collision() {
        let temp = tempfile::tempdir().unwrap();
        let store = store_with(skill_files(), "demo").await;
        let workspace = WorkspaceId::now();
        let root = root(&temp);

        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        write(&root, "demo/SKILL.md", "agent 改过的正文\n");
        fs::remove_file(skills_dir(&root).join(SKILLS_LOCK_FILE)).unwrap();
        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        assert_eq!(report.collisions, vec!["demo".to_owned()], "{report:?}");
        assert!(report.visible.is_empty(), "{report:?}");

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        assert!(report.written.is_empty(), "{report:?}");
        assert!(
            report.visible.is_empty(),
            "快速路径不能把被挡在 manifest 外的技能报成可见: {report:?}"
        );
    }

    /// lock 与 state 快照都丢了：无法确认归属时保守保护目录（登记为 agent、
    /// 报告 collision），不按"内容相同"认领，也不删除目录里的 `.git/` 等额外内容。
    #[tokio::test]
    async fn deleted_lock_and_state_keeps_dirs_agent_protected() {
        let temp = tempfile::tempdir().unwrap();
        let store = store_with(skill_files(), "demo").await;
        let workspace = WorkspaceId::now();
        let root = root(&temp);

        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        // 目录内容与 DB 完全一致，但多了合法的仓库元数据。
        write(&root, "demo/.git/HEAD", "ref: refs/heads/main\n");
        fs::remove_file(skills_dir(&root).join(SKILLS_LOCK_FILE)).unwrap();
        fs::remove_file(root.join(SKILLS_SYNC_STATE_FILE)).unwrap();

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        assert_eq!(
            report.collisions,
            vec!["demo".to_owned()],
            "无法确认归属时必须报告冲突: {report:?}"
        );
        let lock: SkillsLockFile =
            read_json(&skills_dir(&root).join(SKILLS_LOCK_FILE)).expect("lock");
        assert!(
            is_agent_installed(&lock.skills["demo"]),
            "保守路径应登记为 agent 内容"
        );
        assert!(
            read(&root, "demo/.git/HEAD").is_some(),
            "agent/未知目录里的 .git 元数据不能被同步删掉"
        );
    }

    #[tokio::test]
    async fn deleted_lock_keeps_agent_content_protected() {
        let temp = tempfile::tempdir().unwrap();
        let store = store_with(skill_files(), "demo").await;
        let workspace = WorkspaceId::now();
        let root = root(&temp);

        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        write(&root, "demo/SKILL.md", "agent 改过的正文\n");
        fs::remove_file(skills_dir(&root).join(SKILLS_LOCK_FILE)).unwrap();
        fs::remove_file(root.join(SKILLS_SYNC_STATE_FILE)).unwrap();

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root)
            .await
            .unwrap();
        assert_eq!(report.collisions, vec!["demo".to_owned()], "{report:?}");
        assert_eq!(
            read(&root, "demo/SKILL.md").as_deref(),
            Some("agent 改过的正文\n"),
            "agent 写过的内容不能被 DB 覆盖"
        );
    }

    #[tokio::test]
    async fn disabled_skill_keeps_dir_but_leaves_the_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let store = store_with(skill_files(), "demo").await;
        let workspace = WorkspaceId::now();
        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();

        store
            .update(
                "user-alice",
                None,
                "demo",
                roostbot_store::SkillPatch {
                    enabled: Some(false),
                    ..roostbot_store::SkillPatch::default()
                },
            )
            .await
            .unwrap();
        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert!(report.visible.is_empty(), "{report:?}");
        assert!(
            read(&root(&temp), "demo/SKILL.md").is_some(),
            "停用不清目录"
        );
        let manifest: SkillsManifest =
            read_json(&skills_dir(&root(&temp)).join(SKILLS_MANIFEST_FILE)).unwrap();
        assert!(
            manifest.skills.is_empty(),
            "停用不进 manifest: {manifest:?}"
        );
    }

    #[tokio::test]
    async fn rename_moves_the_dir_and_prunes_the_old_one() {
        let temp = tempfile::tempdir().unwrap();
        let store = store_with(skill_files(), "demo").await;
        let workspace = WorkspaceId::now();
        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();

        store
            .update(
                "user-alice",
                None,
                "demo",
                roostbot_store::SkillPatch {
                    name: Some("renamed".to_owned()),
                    ..roostbot_store::SkillPatch::default()
                },
            )
            .await
            .unwrap();
        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert_eq!(report.pruned, vec!["demo".to_owned()], "{report:?}");
        assert!(read(&root(&temp), "demo/SKILL.md").is_none());
        assert!(read(&root(&temp), "renamed/references/a.md").is_some());
    }

    #[tokio::test]
    async fn managed_name_occupied_by_agent_content_is_not_overwritten() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = WorkspaceId::now();
        // 先有 agent 内容，再有同名 DB 行。
        write(&root(&temp), "demo/SKILL.md", "agent 版本\n");
        let store = Arc::new(MemorySkillStore::new());
        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        store
            .create(NewSkill::new("user-alice", None, "demo", "DB 版本\n"))
            .await
            .unwrap();

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert_eq!(report.collisions, vec!["demo".to_owned()], "{report:?}");
        assert_eq!(
            read(&root(&temp), "demo/SKILL.md").as_deref(),
            Some("agent 版本\n"),
            "永不覆盖 agent 内容"
        );
    }

    #[test]
    fn frontmatter_and_paths_are_parsed_conservatively() {
        let (name, description) =
            parse_frontmatter("---\nname: mine\ndescription: \"一句话\"\n---\n# x\n");
        assert_eq!(name.as_deref(), Some("mine"));
        assert_eq!(description.as_deref(), Some("一句话"));
        assert_eq!(parse_frontmatter("# 没有 frontmatter\n"), (None, None));

        assert!(normalize_skill_path("SKILL.md").is_some());
        assert!(normalize_skill_path("references/a.md").is_some());
        for bad in ["", "../x", "/etc/passwd", "a/../b", "a//b", "a\\b"] {
            assert!(normalize_skill_path(bad).is_none(), "应拒绝: {bad:?}");
        }
        for reserved in [SKILLS_MANIFEST_FILE, SKILLS_LOCK_FILE] {
            assert!(normalize_skill_path(reserved).is_none());
        }
    }

    fn platform_manifest(root: &Path) -> PlatformSkillsManifest {
        read_platform_manifest(root)
    }

    /// 空工作区也把全部平台技能**整包**写成真实文件；第二次同步不重写。
    #[tokio::test]
    async fn platform_skills_materialize_once_and_stay_idempotent() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(MemorySkillStore::new());
        let workspace = WorkspaceId::now();
        let first = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert_eq!(
            first.platform_written.len(),
            crate::platform_skills::PLATFORM_SKILLS.len()
        );
        assert!(first.platform_unchanged.is_empty(), "{first:?}");
        assert!(first.visible.is_empty(), "平台技能不进用户清单");

        for skill in crate::platform_skills::PLATFORM_SKILLS {
            // 每一个随包文件（不只是 SKILL.md）都要落到 .agents/skills/<name>/ 下。
            for (rel, body) in skill.files {
                let path = format!("{}/{rel}", skill.name);
                assert_eq!(
                    read(&root(&temp), &path).as_deref(),
                    Some(*body),
                    "缺平台技能文件: {path}"
                );
            }
        }
        let manifest = platform_manifest(&root(&temp));
        assert_eq!(manifest.version, PLATFORM_MANIFEST_VERSION);
        assert_eq!(
            manifest.skills.len(),
            crate::platform_skills::PLATFORM_SKILLS.len()
        );
        let market = crate::platform_skills::get("market-watch").unwrap();
        // 清单值 = 整棵树（含 path 框架），不是入口正文的 sha256。
        assert_eq!(
            manifest.skills.get("market-watch").map(String::as_str),
            Some(tree_hash(&platform_files(market)).as_str())
        );

        let second = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert!(second.platform_written.is_empty(), "{second:?}");
        assert_eq!(
            second.platform_unchanged.len(),
            crate::platform_skills::PLATFORM_SKILLS.len()
        );
        assert!(second.platform_pruned.is_empty());
    }

    /// 多文件平台技能：随包的 `scripts/` 与 `references/` 一起物化，且整棵树进哈希。
    #[tokio::test]
    async fn multi_file_platform_skill_materializes_every_file() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(MemorySkillStore::new());
        let workspace = WorkspaceId::now();
        // 至少要有技能真的带了子目录里的非入口文件，否则这条测试等于没测。
        let packed: Vec<_> = crate::platform_skills::PLATFORM_SKILLS
            .iter()
            .filter(|skill| skill.files.len() > 1)
            .collect();
        assert!(!packed.is_empty(), "至少要有一个多文件内置技能");
        assert!(
            packed
                .iter()
                .any(|skill| skill.files.iter().any(|(path, _)| path.contains('/'))),
            "多文件内置技能至少要有一个子目录文件（scripts/ 或 references/）"
        );

        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        let manifest = platform_manifest(&root(&temp));
        for skill in packed {
            for (path, body) in skill.files {
                let rel = format!("{}/{path}", skill.name);
                assert_eq!(
                    read(&root(&temp), &rel).as_deref(),
                    Some(*body),
                    "缺文件: {rel}"
                );
            }
            // 整包哈希必须覆盖非入口文件：拿掉一个随包文件，hash 一定要变。
            let extra = skill.files[1].0;
            let mut without_extra = platform_files(skill);
            without_extra.remove(extra);
            assert_ne!(
                tree_hash(&without_extra),
                manifest.skills[skill.name],
                "{name} 的清单 hash 没有覆盖 {extra}",
                name = skill.name
            );
        }
    }

    /// 随包脚本被改坏 / 目录里被塞了多余文件：下一次同步按整棵树发现并修复。
    #[tokio::test]
    async fn platform_skill_repairs_a_corrupted_shipped_file() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(MemorySkillStore::new());
        let workspace = WorkspaceId::now();
        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        let Some(skill) = crate::platform_skills::PLATFORM_SKILLS
            .iter()
            .find(|skill| skill.files.len() > 1)
        else {
            panic!("至少要有一个多文件内置技能");
        };
        let victim = skill.files[1].0;
        let rel = format!("{}/{victim}", skill.name);
        write(&root(&temp), &rel, "# 被改坏的随包文件\n");
        // 旧版本残留：期望文件集里没有的东西。
        write(
            &root(&temp),
            &format!("{}/stale.pyc", skill.name),
            "旧字节码\n",
        );

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert!(
            report
                .platform_written
                .iter()
                .any(|name| name == skill.name),
            "{report:?}"
        );
        assert_eq!(
            read(&root(&temp), &rel).as_deref(),
            Some(skill.files[1].1),
            "随包文件必须写回内置版本"
        );
        assert!(
            read(&root(&temp), &format!("{}/stale.pyc", skill.name)).is_none(),
            "多余文件必须被 prune"
        );
    }

    /// 内置包的路径/字节上限与 `.pyc` 排除：任何一个包超标都会在写盘时炸。
    #[test]
    fn every_platform_pack_respects_the_storage_limits() {
        for skill in crate::platform_skills::PLATFORM_SKILLS {
            assert!(!skill.files.is_empty(), "{} 的文件集为空", skill.name);
            assert!(
                skill.files.len() as u64 <= MAX_SKILL_FILES,
                "{} 有 {} 个文件，超过 {MAX_SKILL_FILES}",
                skill.name,
                skill.files.len()
            );
            let entry = skill
                .files
                .iter()
                .find(|(path, _)| *path == DEFAULT_ENTRY_PATH)
                .unwrap_or_else(|| panic!("{} 的 files 里没有 {DEFAULT_ENTRY_PATH}", skill.name));
            assert_eq!(
                entry.1, skill.content,
                "{} 的入口正文与 content 不一致",
                skill.name
            );
            assert!(
                entry.1.len() as u64 <= MAX_SKILL_ENTRY_BYTES,
                "{} 的入口超过 {MAX_SKILL_ENTRY_BYTES} 字节",
                skill.name
            );
            let total: u64 = skill.files.iter().map(|(_, body)| body.len() as u64).sum();
            assert!(
                total <= MAX_SKILL_BYTES,
                "{} 合计 {total} 字节，超过 {MAX_SKILL_BYTES}",
                skill.name
            );
            for (path, body) in skill.files {
                assert_eq!(
                    normalize_skill_path(path).as_deref(),
                    Some(*path),
                    "{} 的文件路径不规范: {path}",
                    skill.name
                );
                assert!(
                    body.len() as u64 <= MAX_SKILL_FILE_BYTES,
                    "{} 的 {path} 超过 {MAX_SKILL_FILE_BYTES} 字节",
                    skill.name
                );
                assert!(
                    !path.split('/').any(|segment| segment == "__pycache__"),
                    "{} 不该带 __pycache__: {path}",
                    skill.name
                );
                assert!(
                    !path.ends_with(".pyc"),
                    "{} 不该带 .pyc: {path}",
                    skill.name
                );
            }
        }
    }

    /// 磁盘上的正文被改过：下一次同步按整棵树的 hash 发现差异并写回内置版本。
    #[tokio::test]
    async fn platform_skill_is_rewritten_when_content_changes() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(MemorySkillStore::new());
        let workspace = WorkspaceId::now();
        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        write(&root(&temp), "market-watch/SKILL.md", "被改过的正文\n");

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert_eq!(report.platform_written, vec!["market-watch".to_owned()]);
        assert_eq!(
            report.platform_unchanged.len(),
            crate::platform_skills::PLATFORM_SKILLS.len() - 1,
            "只有被改写的那一项不进 unchanged"
        );
        let canonical = crate::platform_skills::get("market-watch").unwrap().content;
        assert_eq!(
            read(&root(&temp), "market-watch/SKILL.md").as_deref(),
            Some(canonical)
        );
    }

    /// GC 只删清单里登记过、且不再属于平台集合的目录。用户技能与 agent 自装留下。
    #[tokio::test]
    async fn platform_gc_does_not_delete_user_or_agent_skills() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(MemorySkillStore::new());
        let workspace = WorkspaceId::now();
        store
            .create(NewSkill::new("user-alice", None, "notes", "# 用户笔记\n"))
            .await
            .unwrap();
        write(
            &root(&temp),
            "mine/SKILL.md",
            "---\nname: mine\ndescription: agent 自己装的\n---\n# mine\n",
        );
        // 假装曾经物化过、现在已经从平台集合里拿掉的目录。
        write(&root(&temp), "retired-skill/SKILL.md", "# retired\n");
        let dir = skills_dir(&root(&temp));
        let mut lock = SkillsLockFile::default();
        lock.skills.insert(
            "retired-skill".to_owned(),
            SkillLockEntry {
                name: "retired-skill".to_owned(),
                description: String::new(),
                owner: "platform".to_owned(),
                source: "platform".to_owned(),
                source_type: SOURCE_TYPE_PLATFORM.to_owned(),
                computed_hash: "sha256:old".to_owned(),
                confirmed: true,
                version: "sha256:old".to_owned(),
                license: None,
                allowed_tools: Vec::new(),
                installed_at: String::new(),
                updated_at: String::new(),
                sync: None,
            },
        );
        write_lock(&dir, &{
            let mut map = BTreeMap::new();
            map.insert(
                "retired-skill".to_owned(),
                lock.skills["retired-skill"].clone(),
            );
            map
        })
        .unwrap();
        // 把用户技能的名字也塞进旧清单：GC 必须认所有权，不能跟着清单删。
        write_platform_manifest(
            &root(&temp),
            &BTreeMap::from([
                ("retired-skill".to_owned(), "sha256:old".to_owned()),
                ("notes".to_owned(), "sha256:user".to_owned()),
                ("mine".to_owned(), "sha256:agent".to_owned()),
            ]),
        )
        .unwrap();

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert_eq!(report.platform_pruned, vec!["retired-skill".to_owned()]);
        assert!(read(&root(&temp), "retired-skill/SKILL.md").is_none());
        assert_eq!(
            read(&root(&temp), "notes/SKILL.md").as_deref(),
            Some("# 用户笔记\n"),
            "用户技能不能被 GC 删掉"
        );
        assert!(
            read(&root(&temp), "mine/SKILL.md").is_some(),
            "agent 自装不能被 GC 删掉"
        );
        let manifest = platform_manifest(&root(&temp));
        assert!(!manifest.skills.contains_key("notes"));
        assert!(!manifest.skills.contains_key("mine"));
        assert!(!manifest.skills.contains_key("retired-skill"));
        assert!(manifest.skills.contains_key("market-watch"));
    }

    /// 同名用户技能遮住平台内置：文件与平台清单都以用户版本为准。
    #[tokio::test]
    async fn user_skill_shadows_platform_file_and_manifest() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(MemorySkillStore::new());
        let workspace = WorkspaceId::now();
        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert!(
            platform_manifest(&root(&temp))
                .skills
                .contains_key("market-watch")
        );

        store
            .create(
                NewSkill::new("user-alice", None, "market-watch", "用户版本的盘面监视\n")
                    .with_description(Some("用户自己的盘面监视".to_owned())),
            )
            .await
            .unwrap();
        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert_eq!(
            read(&root(&temp), "market-watch/SKILL.md").as_deref(),
            Some("用户版本的盘面监视\n")
        );
        assert!(
            !platform_manifest(&root(&temp))
                .skills
                .contains_key("market-watch"),
            "被遮住的名字不再记在平台清单里"
        );
        assert!(report.visible.iter().any(|name| name == "market-watch"));
        assert!(
            !report
                .platform_written
                .iter()
                .any(|name| name == "market-watch")
        );
        assert_eq!(
            report.platform_unchanged.len(),
            crate::platform_skills::PLATFORM_SKILLS.len() - 1,
            "被用户技能遮住的那一项不进 unchanged"
        );
        let morning = crate::platform_skills::get("morning-note").unwrap();
        assert_eq!(
            read(&root(&temp), "morning-note/SKILL.md").as_deref(),
            Some(morning.content),
            "其它平台技能不受影响"
        );

        let lock: SkillsLockFile =
            read_json(&skills_dir(&root(&temp)).join(SKILLS_LOCK_FILE)).unwrap();
        assert_eq!(lock.skills["market-watch"].source_type, SOURCE_TYPE_MANAGED);
        assert_eq!(
            lock.skills["morning-note"].source_type,
            SOURCE_TYPE_PLATFORM
        );
    }

    /// 包内指向包外的符号链接**不能被跟随**：清理只能摘链接，不能删到外面去。
    ///
    /// `normalize_skill_path` 是词法检查，管不了"`scripts` 是一条指向包外目录的
    /// 链接"。跟随它的清理会 `remove_dir_all` 掉包外的真实目录，写入也会写穿链接。
    /// 这条在临时目录里构造这种链接，断言包外的东西一个字节都没动。
    #[tokio::test]
    async fn symlinks_inside_a_pack_are_unlinked_not_followed() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(MemorySkillStore::new());
        let workspace = WorkspaceId::now();
        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();

        let packed = crate::platform_skills::PLATFORM_SKILLS
            .iter()
            .find(|skill| {
                skill
                    .files
                    .iter()
                    .any(|(path, _)| path.starts_with("scripts/"))
            })
            .expect("要有带 scripts/ 的平台技能");
        let target = skills_dir(&root(&temp)).join(packed.name);

        // 这个包实际带的一个脚本，用它构造"包外同名目录"的形状冲突。
        let shipped = packed
            .files
            .iter()
            .find(|(path, _)| path.starts_with("scripts/"))
            .expect("scripts/ 下有随包文件");
        let file_name = shipped.0.rsplit('/').next().unwrap();

        // 包外的一棵真实目录，里面放一个与随包脚本同名的**目录**（形状恰好冲突）。
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join(file_name);
        fs::create_dir(&victim).unwrap();
        fs::write(victim.join("keep.txt"), b"do not delete").unwrap();

        fs::remove_dir_all(target.join("scripts")).unwrap();
        std::os::unix::fs::symlink(outside.path(), target.join("scripts")).unwrap();

        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();

        assert!(
            victim.join("keep.txt").is_file(),
            "包外的目录/文件不能被删掉"
        );
        assert!(
            !fs::symlink_metadata(target.join("scripts"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "包内的链接应当被摘掉，换回真实目录"
        );
        assert_eq!(
            fs::read_to_string(target.join(shipped.0)).unwrap(),
            shipped.1,
            "{} 必须作为真实文件写回",
            shipped.0
        );
    }

    /// 包换了形状时能自愈：旧版把 `scripts` 留成文件、新版要写成目录。
    ///
    /// 不清类型冲突的话，`create_dir_all` 每次 EISDIR、这个包永远写不出来，只能
    /// 人工删目录——多文件物化把这种"上一版留下的另一种类型"变成了可能的形状。
    #[tokio::test]
    async fn stale_type_conflicts_are_cleared_before_writing() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(MemorySkillStore::new());
        let workspace = WorkspaceId::now();
        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();

        let packed = crate::platform_skills::PLATFORM_SKILLS
            .iter()
            .find(|skill| {
                skill
                    .files
                    .iter()
                    .any(|(path, _)| path.starts_with("scripts/"))
            })
            .expect("要有带 scripts/ 的平台技能");
        let target = skills_dir(&root(&temp)).join(packed.name);

        // 把 `scripts` 目录换成一个同名**文件**，模拟上一版的形状。
        fs::remove_dir_all(target.join("scripts")).unwrap();
        fs::write(target.join("scripts"), b"stale").unwrap();

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert!(
            report
                .platform_written
                .iter()
                .any(|name| name == packed.name),
            "形状冲突的包必须被重写: {report:?}"
        );
        assert!(target.join("scripts").is_dir(), "scripts 必须被写回目录");
        let shipped = packed
            .files
            .iter()
            .find(|(path, _)| path.starts_with("scripts/"))
            .map(|(path, _)| *path)
            .expect("scripts/ 下有随包文件");
        assert_eq!(
            fs::read_to_string(target.join(shipped)).unwrap(),
            packed
                .files
                .iter()
                .find(|(path, _)| *path == shipped)
                .map(|(_, body)| *body)
                .unwrap(),
            "{shipped} 必须写回来"
        );
    }

    /// `.gitignore` 这类仓库元数据不算"目录脏"。
    ///
    /// 发现流程故意跳过 `.git*`，所以它永远不在 `expected` 里；把它算成多余会让
    /// 用户技能（`skill_dir_matches` 也守卫 DB 技能的写回）每次同步都被判脏、
    /// 反复重写。与 `__pycache__` 的区别是：那是解释器生成的垃圾，本来就该 prune。
    #[tokio::test]
    async fn git_metadata_does_not_make_a_skill_dir_dirty() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(MemorySkillStore::new());
        let workspace = WorkspaceId::now();
        store
            .create(NewSkill::new(
                "user-alice",
                None,
                "notes",
                "# 笔记\n\n- 一条\n",
            ))
            .await
            .unwrap();
        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();

        let dir = skills_dir(&root(&temp)).join("notes");
        std::fs::write(dir.join(".gitignore"), "*.pyc\n").unwrap();

        let report = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert!(
            report.written.is_empty(),
            "带 .gitignore 的技能不该被重写: {:?}",
            report.written
        );
        assert_eq!(
            std::fs::read_to_string(dir.join(".gitignore")).unwrap(),
            "*.pyc\n",
            ".gitignore 必须还在"
        );
    }

    /// 合法的嵌套包不能被判成脏：目录只有在它不是任何期望文件的祖先时才算多余。
    ///
    /// 这条防的是一个"每次同步都重写"的活锁：`has_unexpected_entries` 若把目录本身
    /// 也当多余项（期望集合里只有文件路径），`scripts/`、`references/` 会让每个多文件
    /// 平台包永远处于"脏"状态，同步每次都重写整棵树，`.agents/skills` 变成每回合
    /// 全量重写。计数器式预算同样会漏——目录也占名额，包一深就超。
    #[tokio::test]
    async fn nested_platform_packs_are_not_rewritten_every_sync() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(MemorySkillStore::new());
        let workspace = WorkspaceId::now();
        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();

        let packed: Vec<&str> = crate::platform_skills::PLATFORM_SKILLS
            .iter()
            .filter(|skill| skill.files.iter().any(|(path, _)| path.contains('/')))
            .map(|skill| skill.name)
            .collect();
        assert!(!packed.is_empty(), "至少要有一个多文件内置技能");

        // 连续三次同步都必须是 no-op：一次是"写完之后"，两次是"读回来之后"。
        for round in 0..3 {
            let report =
                sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
                    .await
                    .unwrap();
            assert!(
                report.platform_written.is_empty(),
                "第 {round} 轮不该重写任何平台包: {:?}",
                report.platform_written
            );
        }
    }

    /// 被 `read_dir_files` 过滤掉的东西也算"目录不干净"。
    ///
    /// 发现流程故意跳过 `__pycache__` / `.git*`（在跑解释器的工作区里，编译缓存不是
    /// 技能内容）。但判"与期望一致"时如果也跳过它们，一个只多了
    /// `scripts/__pycache__/x.pyc` 的平台目录就会与期望相等，同步报 unchanged，
    /// `prune_extra_files` 永远不跑——垃圾永久留在 `.agents/skills/<pack>/` 里。
    #[tokio::test]
    async fn filtered_extra_entries_still_count_as_dirty() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(MemorySkillStore::new());
        let workspace = WorkspaceId::now();
        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();

        // 干净目录：二次同步是 no-op（这条同时钉住上面那条判据没有把大家都变成脏的）。
        let second = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert!(second.platform_written.is_empty(), "{second:?}");

        // 只在随包脚本旁边塞一个字节码缓存，期望文件一个都没动。
        let packed = crate::platform_skills::PLATFORM_SKILLS
            .iter()
            .find(|skill| {
                skill
                    .files
                    .iter()
                    .any(|(path, _)| path.starts_with("scripts/"))
            })
            .expect("要有带 scripts/ 的平台技能");
        let cache = skills_dir(&root(&temp))
            .join(packed.name)
            .join("scripts/__pycache__");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("stale.pyc"), b"not a skill").unwrap();

        let third = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert!(
            third
                .platform_written
                .iter()
                .any(|name| name == packed.name),
            "多了 __pycache__ 也要重写并 prune: {third:?}"
        );
        assert!(
            !cache.exists(),
            "__pycache__ 应当被 prune 掉: {}",
            cache.display()
        );
        // prune 之后回到干净状态，再同步一次又是 no-op。
        let fourth = sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();
        assert!(fourth.platform_written.is_empty(), "{fourth:?}");
    }

    /// 文件工具层：清单里的平台目录拒绝 write / remove；用户目录不受这条拒绝影响。
    #[tokio::test]
    async fn platform_skill_directories_are_read_only_to_file_tools() {
        let temp = tempfile::tempdir().unwrap();
        let store = Arc::new(MemorySkillStore::new());
        let workspace = WorkspaceId::now();
        store
            .create(NewSkill::new("user-alice", None, "notes", "# 笔记\n"))
            .await
            .unwrap();
        sync_workspace_skills(store.as_ref(), "user-alice", workspace, &root(&temp))
            .await
            .unwrap();

        let fs = roostbot_tools::LocalFs::new(
            root(&temp),
            roostbot_policy::SandboxPolicy::DangerFullAccess,
        );
        let canonical = crate::platform_skills::get("market-watch").unwrap().content;
        let write = fs
            .write_file(".agents/skills/market-watch/SKILL.md", "hacked\n", true)
            .await
            .expect_err("平台技能必须拒绝写入");
        assert!(
            matches!(write, roostbot_agent::tool::ToolError::Refused(ref message) if message.contains("平台技能只读")),
            "{write:?}"
        );
        let remove = fs
            .remove(".agents/skills/market-watch")
            .await
            .expect_err("平台技能目录必须拒绝删除");
        assert!(
            matches!(remove, roostbot_agent::tool::ToolError::Refused(_)),
            "{remove:?}"
        );
        assert_eq!(
            read(&root(&temp), "market-watch/SKILL.md").as_deref(),
            Some(canonical)
        );

        fs.write_file(".agents/skills/notes/extra.md", "补充\n", true)
            .await
            .expect("用户技能目录不在平台清单里，文件工具可以写");
    }
}
