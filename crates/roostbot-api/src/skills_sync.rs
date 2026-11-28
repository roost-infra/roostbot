//! 技能物化与 agent 自装发现（T7a）。
//!
//! 三件事，一件比一件难：
//!
//! 1. **物化**：DB 里的技能（用户级 + 工作区级合并，工作区覆盖同名）写到
//!    `<workspace>/.agents/skills/<name>/` 整棵目录，并写两个索引文件：
//!    - `.skills_manifest.json`：`name → hash`，**只有可见（enabled）的技能在这里**——
//!      模型/前端看到的是清单，不是目录树。停用的技能目录仍在磁盘上，但不在清单里。
//!    - `skills-lock.json`：每个技能的**所有权**（`owner` / `sourceType` / `confirmed` /
//!      `version` / `computedHash`），格式照 dsalpa 的 `SkillLockEntry`。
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

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use roostbot_core::WorkspaceId;
use roostbot_store::{
    DEFAULT_ENTRY_PATH, MAX_SKILL_BYTES, MAX_SKILL_FILES, SkillRecord, SkillStore, SkillStoreError,
    tree_hash,
};
use serde::{Deserialize, Serialize};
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
/// 平台技能（预置）。内置技能**不物化**到工作区（见 `docs/design/skills.md`）：
/// 它们是只读资产，进了 `.agents/skills/` 会被本文件的清理逻辑当成无来源目录。
/// 这个常量只用于读到别人的 lock 时保留语义（`is_agent_installed` 的判据）。
pub const SOURCE_TYPE_PLATFORM: &str = "platform";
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

/// `.skills_manifest.json` 顶层：`name → hash`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillsManifest {
    pub version: u32,
    #[serde(default)]
    pub skills: BTreeMap<String, String>,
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
    /// 写进清单（= 模型可见）的技能名。
    pub visible: Vec<String>,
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
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, content)?;
    }
    // 旧版本留下的多余文件：目录归我们所有，删掉是"内容替换"的一部分。
    prune_extra_files(target, target, files)?;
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

/// 目录内容与期望是否一致：每个期望文件都在（hash 相同说明内容相同）。
fn skill_dir_matches(target: &Path, files: &BTreeMap<String, String>) -> bool {
    target.is_dir()
        && files
            .keys()
            .all(|rel| normalize_skill_path(rel).is_some_and(|rel| target.join(rel).is_file()))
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
    let dir = skills_dir(root);
    let mut report = SkillSyncReport::default();
    let mut lock = read_lock(&dir);
    let records = merged_records(store, user_id, workspace_id).await?;
    let disk = list_skill_dirs(&dir);
    // 没有任何技能、磁盘上也没有 agent 目录、且从没写过索引：**不建目录**。
    // 空工作区不需要 `.agents/skills/`；这也让"每回合同步一次"对没有技能的回合零写入
    // （不是省磁盘，是不给工作区添没人看的文件）。
    if records.is_empty() && disk.is_empty() && lock.is_empty() {
        return Ok(report);
    }
    fs::create_dir_all(&dir)?;

    // 1) 发现：磁盘上有、DB 里没有、lock 里也没记过 → agent 自装。
    for (key, (name, path)) in &disk {
        if records.contains_key(key) || lock.contains_key(key) {
            continue;
        }
        let files = read_dir_files(path)?;
        if files.is_empty() {
            continue;
        }
        let hash = tree_hash(&files);
        let (_, description) =
            parse_frontmatter(files.get(DEFAULT_ENTRY_PATH).map_or("", String::as_str));
        let stamp = now_rfc3339();
        lock.insert(
            key.clone(),
            SkillLockEntry {
                name: name.clone(),
                description: description.unwrap_or_default(),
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
            },
        );
        report.discovered.push(name.clone());
    }

    // 2) 清理：lock 里有、DB 里没有的**服务端管理**技能（删除 / 换 scope）。
    //    agent 自装与 linked 一律跳过——这一行判断就是"永不删除"的全部实现。
    for (key, entry) in lock.clone() {
        if records.contains_key(&key) {
            continue;
        }
        if is_agent_installed(&entry) || is_linked(&entry) {
            continue;
        }
        if let Some((_, path)) = disk.get(&key) {
            fs::remove_dir_all(path)?;
            report.pruned.push(entry.name.clone());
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
        // 无 lock 条目但目录已存在：所有权不明（可能是 lock 丢失前 agent 写的）。
        // 按"别人的内容"处理并把目录认成 agent 自装，先保住文件；报告里点名。
        if existing.is_none() && disk.contains_key(key) {
            let (name, path) = &disk[key];
            let files = read_dir_files(path)?;
            let hash = tree_hash(&files);
            let stamp = now_rfc3339();
            lock.insert(
                key.clone(),
                SkillLockEntry {
                    name: name.clone(),
                    description: parse_frontmatter(
                        files.get(DEFAULT_ENTRY_PATH).map_or("", String::as_str),
                    )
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
                },
            );
            report.collisions.push(record.name.clone());
            continue;
        }
        // 停用：目录留着（重新启用不用重新上传），但不进 manifest。
        if !record.enabled {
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

    write_manifest(&dir, &visible)?;
    write_lock(&dir, &lock)?;
    Ok(report)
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

    use roostbot_store::{MemorySkillStore, NewSkill};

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
}
