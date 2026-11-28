//! 消息级技能：`POST /threads/{id}/messages` 的 `skills: ["…"]`。
//!
//! 与「技能清单」（[`crate::skills_prompt`]，每回合一条会话级 system）是两件事：
//!
//! - 清单只说"有哪些技能、正文用 read_file 读"，永远不把正文塞进上下文；
//! - 消息级技能是用户**点名**要这一轮用的那几个（`chart-annotation` 出现在行情页
//!   发送时）：正文必须在这一轮的上下文里，模型不用再读文件。
//!
//! ## 注入落点（与 prefix 缓存的关系）
//!
//! 注入是**历史尾部追加的一条临时消息**，不是系统消息、不进 items：
//!
//! ```text
//! system: 会话级头部（逐字节稳定）
//! … 历史 …
//! user:  本轮这句话
//! user:  <skill name="chart-annotation">…正文…</skill>   ← 本模块，只在这一轮
//! ```
//!
//! 三条约束：
//! 1. **不是 system**：系统消息在请求的第 0 条，改了它 = 整段前缀失效。追加在
//!    尾部只影响尾部的 token；
//! 2. **不落 items**：下一轮的历史里没有它（`load_history` 从 items 投影），
//!    所以历史投影、`GET /threads/{id}`、前端气泡都不会出现技能正文；
//! 3. **识别成 ephemeral**：`roostbot_agent::prefix_diag::is_ephemeral` 认
//!    `<skill name=` 这个开头，前缀诊断因此不会把它算进稳定前缀。
//!
//! ## 解析顺序
//!
//! 工作区 `.agents/skills/<name>/SKILL.md`（用户级 + 工作区级 + agent 自装，物化
//! 产物就在这儿）→ 内置资产（[`crate::platform_skills`]）。名字大小写不敏感；
//! 两个地方都没有 = 400 `unknown_skill`，绝不静默忽略——用户点名要的东西没进
//! 上下文，必须让调用方知道。

use std::path::Path;

use serde_json::json;

use crate::error::ApiError;
use crate::platform_skills;
use crate::skills_sync::{SKILLS_DIR, strip_frontmatter};

/// 一条消息最多带几个技能。超过就 400：这一段正文是同一条消息的一部分，
/// 多带几个就等于把 window 交给用户随口写的名字。
pub const MAX_MESSAGE_SKILLS: usize = 3;

/// 注入文本的开头。前缀诊断（`prefix_diag::EPHEMERAL_MARKERS`）认它。
pub const SKILL_INJECTION_MARKER: &str = "<skill name=";

/// 一次注入的正文总额（字节）上限，约等于 12k tokens。
///
/// 单份 SKILL.md 的上限是 64 KiB（`MAX_SKILL_ENTRY_BYTES`），三个满额技能会吃掉
/// 半个上下文窗口。超预算时**按顺序**截断后面的技能，并在截断处标明——宁可少一段
/// 参考，也不要让模型在一条消息里被技能正文挤掉对话。
pub const MAX_INJECTED_BYTES: usize = 48 * 1024;

/// 解析出来的一段技能正文（已剥掉 frontmatter）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InjectedSkill {
    /// **规范名**（来自 SKILL.md 的 frontmatter / 资产目录名），不是用户输入的写法。
    pub name: String,
    pub body: String,
}

/// 请求里的技能名归一化：去空白、去空项、大小写不敏感去重、保序、限 3 个。
///
/// 只做**名字层面**的校验（不碰磁盘）：所以 400 发生在建线程、占回合槽之前。
pub fn normalize_names(raw: Option<&[String]>) -> Result<Vec<String>, ApiError> {
    let mut names: Vec<String> = Vec::new();
    for name in raw.unwrap_or_default() {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        if !safe_name(name) {
            return Err(unknown_skill(name, None));
        }
        if names.iter().any(|seen| seen.eq_ignore_ascii_case(name)) {
            continue;
        }
        names.push(name.to_owned());
    }
    if names.len() > MAX_MESSAGE_SKILLS {
        return Err(ApiError::bad_request_with(json!({
            "code": "too_many_skills",
            "limit": MAX_MESSAGE_SKILLS,
            "requested": names.len(),
            "skills": names,
        })));
    }
    Ok(names)
}

/// 技能名会变成 `<workspace>/.agents/skills/<name>/` 的路径段：只允许安全字符。
///
/// 与 `routes::skills::normalize_name` 同一套字符集，但这里**不**规范化大小写：
/// 大小写不敏感是解析时的匹配规则，不是存储规则。
pub(crate) fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= roostbot_store::MAX_SKILL_NAME_CHARS
        && name != "."
        && name != ".."
        && !name.starts_with('.')
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
}

/// 按名字解析出正文：工作区磁盘 → 内置资产。任一未知名字 → 400 `unknown_skill`。
pub fn resolve(root: &Path, names: &[String]) -> Result<Vec<InjectedSkill>, ApiError> {
    let mut resolved = Vec::with_capacity(names.len());
    for name in names {
        if let Some((canonical, content)) = read_from_workspace(root, name) {
            resolved.push(InjectedSkill {
                name: canonical,
                body: strip_frontmatter(&content).to_owned(),
            });
            continue;
        }
        if let Some(skill) = platform_skills::get(name) {
            resolved.push(InjectedSkill {
                name: skill.name.to_owned(),
                body: skill.body().to_owned(),
            });
            continue;
        }
        return Err(unknown_skill(name, Some(root)));
    }
    Ok(resolved)
}

/// 工作区 `.agents/skills/<name>/SKILL.md`（大小写不敏感，规范名取磁盘上的目录名）。
///
/// 只认入口文件：技能目录里可能还有 `references/`，但消息级注入只带入口正文
/// （要更深的内容就 `read_file`，那是模型自己的决定，不该由请求体触发）。
///
/// 扫描而不是先拼 `dir.join(name)`：macOS/Windows 的文件系统本身大小写不敏感，
/// 拼路径会把用户写的 `MORNING-NOTE` 当成规范名。目录数有上限（每个作用域 ≤ 100），
/// 一次 `read_dir` 比"拼路径 + 再校正"更不容易出错；排序保证同名不同大小写的
/// 目录（理论上不该有）也有确定答案。
pub(crate) fn read_from_workspace(root: &Path, name: &str) -> Option<(String, String)> {
    let dir = root.join(SKILLS_DIR);
    let mut candidates: Vec<String> = std::fs::read_dir(&dir)
        .ok()?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|candidate| candidate.eq_ignore_ascii_case(name))
        .collect();
    candidates.sort();
    for candidate in candidates {
        let path = dir
            .join(&candidate)
            .join(roostbot_store::DEFAULT_ENTRY_PATH);
        if let Ok(content) = std::fs::read_to_string(&path) {
            return Some((candidate, content));
        }
    }
    None
}

/// 渲染成一条临时消息的正文。
///
/// 正文按顺序吃 [`MAX_INJECTED_BYTES`] 的预算：单份超长（DB 上限 64 KiB，agent
/// 自装的目录连这层校验都没有）与多份叠加都走同一处截断，并在截断处留一行说明
/// ——模型能看出"这里少了一段"，而不是以为技能正文就这么短。
#[must_use]
pub fn render(skills: &[InjectedSkill]) -> String {
    let mut out = String::new();
    let mut budget = MAX_INJECTED_BYTES;
    for skill in skills {
        let block = format!("{SKILL_INJECTION_MARKER}\"{}\">\n", skill.name);
        let tail = "\n</skill>";
        // 预算 = 总预算减掉这一段的标签与分隔符。
        let overhead = block.len() + tail.len() + 2;
        if budget <= overhead {
            out.push_str(&format!(
                "{SKILL_INJECTION_MARKER}\"{}\">\n（本次注入的技能正文已达上限，本段略）\n</skill>\n\n",
                skill.name
            ));
            continue;
        }
        // 正文末尾的空行不参与排版：块内已有换行，不去掉会在 `</skill>` 前留一行空。
        let body_text = skill.body.trim_end();
        let body = truncate(body_text, budget - overhead);
        let used = block.len() + body.len() + tail.len() + 2;
        budget = budget.saturating_sub(used);
        out.push_str(&block);
        out.push_str(body);
        if body.len() < body_text.len() {
            out.push_str("\n\n（正文过长，已截断）");
        }
        out.push_str(tail);
        out.push_str("\n\n");
    }
    out.trim_end().to_owned()
}

/// 按**字符边界**截断到不超过 `limit` 字节（UTF-8 安全）。
fn truncate(body: &str, limit: usize) -> &str {
    if body.len() <= limit {
        return body;
    }
    let mut end = limit;
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    &body[..end]
}

/// 400 `unknown_skill`：名字不在任何一层。`root` 只用于日志提示，不进响应。
fn unknown_skill(name: &str, root: Option<&Path>) -> ApiError {
    if let Some(root) = root {
        tracing::debug!(skill = name, root = %root.display(), "消息级技能未找到");
    }
    ApiError::bad_request_with(json!({
        "code": "unknown_skill",
        "skill": name,
        "message": format!(
            "未知技能 {name}：工作区 .agents/skills/{name}/SKILL.md 与内置技能里都没有",
        ),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 请求体里的 `skills` 数组（已归一化的字面量 → `normalize_names` 的入参）。
    fn normalize(values: &[&str]) -> Result<Vec<String>, ApiError> {
        let owned: Vec<String> = values.iter().map(|value| (*value).to_owned()).collect();
        normalize_names(Some(&owned))
    }

    /// 归一化：去空、去重（大小写不敏感）、保序、上限 3。
    #[test]
    fn normalize_trims_dedupes_and_caps_at_three() {
        let parsed =
            normalize(&[" morning-note ", "", "Morning-Note", "market-watch"]).expect("合法");
        assert_eq!(parsed, ["morning-note", "market-watch"]);

        assert_eq!(normalize_names(None).expect("缺省"), Vec::<String>::new());
        assert_eq!(normalize(&["", "   "]).expect("全空"), Vec::<String>::new());
        assert_eq!(
            normalize(&["a", "b", "c"]).expect("正好 3 个"),
            ["a", "b", "c"]
        );
    }

    /// 第 4 个技能是 400 `too_many_skills`（去重**之后**再数）。
    #[test]
    fn more_than_three_distinct_skills_is_400() {
        let err = normalize(&["a", "b", "c", "d"]).expect_err("4 个应 400");
        assert_eq!(err.status(), axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(err.detail_json()["code"], "too_many_skills");
        assert_eq!(err.detail_json()["limit"], 3);
        assert_eq!(err.detail_json()["requested"], 4);

        // 4 个写法只对应 2 个名字 → 不是 4 个技能。
        assert!(normalize(&["a", "A", "b", "B"]).is_ok(), "去重后只有两个");
    }

    /// 路径穿越 / 非法字符一律 400 `unknown_skill`（不落到文件系统上）。
    #[test]
    fn unsafe_names_are_unknown_skills() {
        for raw in ["../etc", "a/b", "a\\b", ".hidden", "..", ".", "with space"] {
            let err = normalize(&[raw]).expect_err(raw);
            assert_eq!(err.detail_json()["code"], "unknown_skill", "{raw} 应被拒");
        }
    }

    /// 解析顺序：工作区磁盘优先，内置资产兜底；未知名字 400。
    #[test]
    fn resolve_prefers_the_workspace_then_the_builtin_assets() {
        let temp = tempfile::tempdir().expect("临时目录");
        let root = temp.path();
        let dir = root.join(SKILLS_DIR).join("morning-note");
        std::fs::create_dir_all(&dir).expect("建目录");
        std::fs::write(
            dir.join("SKILL.md"),
            "---\nname: morning-note\ndescription: 本地版\n---\n\n# 本地正文\n",
        )
        .expect("写文件");

        // 工作区有同名目录 → 用磁盘上的正文，内置资产让位。
        let resolved = resolve(root, &["morning-note".to_owned()]).expect("解析");
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "morning-note");
        assert_eq!(resolved[0].body, "# 本地正文\n");

        // 磁盘上没有 → 内置资产。
        let resolved = resolve(root, &["market-watch".to_owned()]).expect("解析内置");
        assert_eq!(resolved[0].name, "market-watch");
        assert!(resolved[0].body.starts_with("# Market Watch"));
        assert!(!resolved[0].body.contains("---\nname:"));

        // 大小写不敏感（磁盘与内置都一样）。
        let resolved = resolve(root, &["MORNING-NOTE".to_owned()]).expect("解析");
        assert_eq!(resolved[0].name, "morning-note");

        // 两层都没有 → 400 unknown_skill。
        let err = resolve(root, &["no-such-skill".to_owned()]).expect_err("未知技能");
        assert_eq!(err.status(), axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(err.detail_json()["code"], "unknown_skill");
        assert_eq!(err.detail_json()["skill"], "no-such-skill");
    }

    /// 空工作区（目录还不存在）也能解析内置技能：每回合第一次发送就是这个状态。
    #[test]
    fn resolve_works_without_any_workspace_directory() {
        let temp = tempfile::tempdir().expect("临时目录");
        let missing = temp.path().join("not-created-yet");
        let resolved = resolve(&missing, &["chart-annotation".to_owned()]).expect("解析");
        assert_eq!(resolved[0].name, "chart-annotation");
        assert!(resolved[0].body.contains("draw_chart_annotation"));
    }

    /// 渲染：一段一个 `<skill name="…">` 块，正文与名字都在，块间空行分隔。
    #[test]
    fn render_wraps_each_skill_in_a_named_tag() {
        let text = render(&[
            InjectedSkill {
                name: "chart-annotation".to_owned(),
                body: "# Chart\n正文一\n".to_owned(),
            },
            InjectedSkill {
                name: "morning-note".to_owned(),
                body: "# Note\n正文二\n".to_owned(),
            },
        ]);
        assert!(
            text.starts_with("<skill name=\"chart-annotation\">\n"),
            "{text}"
        );
        assert!(text.contains("\n# Chart\n正文一\n</skill>\n\n<skill name=\"morning-note\">\n"));
        assert!(text.ends_with("正文二\n</skill>"), "{text}");
        assert!(!text.ends_with('\n'), "尾部不留空行");
        assert_eq!(text.matches("<skill name=").count(), 2, "两个技能两个块");
    }

    /// 总预算：后面的技能被截断，并留下可见的说明（不静默丢）。
    #[test]
    fn render_truncates_past_the_budget() {
        let big = "x".repeat(MAX_INJECTED_BYTES);
        let text = render(&[
            InjectedSkill {
                name: "first".to_owned(),
                body: big.clone(),
            },
            InjectedSkill {
                name: "second".to_owned(),
                body: "y".repeat(1024),
            },
        ]);
        assert!(
            text.len() <= MAX_INJECTED_BYTES + 256,
            "总长受控: {}",
            text.len()
        );
        assert!(text.contains("（正文过长，已截断）"));
        assert!(
            text.contains("<skill name=\"second\">"),
            "第二段仍在（哪怕只剩说明）"
        );
        assert!(text.contains("本次注入的技能正文已达上限") || text.contains("second"));
    }

    /// 单份正文超 64 KiB 时截断（DB 上限之外的 agent 自装目录没有校验）。
    #[test]
    fn render_truncates_a_single_oversized_body() {
        let body = "z".repeat(roostbot_store::MAX_SKILL_ENTRY_BYTES as usize * 2);
        let text = render(&[InjectedSkill {
            name: "huge".to_owned(),
            body,
        }]);
        assert!(text.len() <= MAX_INJECTED_BYTES + 1024);
        assert!(text.contains("（正文过长，已截断）"));
    }

    /// 渲染是纯函数：同样的输入永远同样的字节（前缀缓存依赖这一点）。
    #[test]
    fn render_is_deterministic() {
        let skill = InjectedSkill {
            name: "market-watch".to_owned(),
            body: "# Market Watch\n".to_owned(),
        };
        assert_eq!(render(std::slice::from_ref(&skill)), render(&[skill]));
        assert_eq!(render(&[]), "");
    }
}
