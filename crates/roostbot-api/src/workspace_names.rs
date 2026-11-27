//! 工作区名字 ↔ 电脑内目录名。
//!
//! 规则照 dsalpha `server/database/workspace_names.py`：**目录名就是工作区名**，
//! 所以"改名字"等于"改目录"，名字必须能安全地当目录用。这里是规则**唯一**的
//! 实现（创建、改名、存储层的唯一性检查都调它），迁移只做数据回填。
//!
//! 规则（顺序不能换）：
//! 1. NFC 归一（`Café` 的组合形式与预组合形式是同一个名字）；
//! 2. 合并连续空白、去首尾空白；
//! 3. 只替换会破坏路径 / 引号 shell 的字符为 `-`：`/ \ : $ ` " 控制字符`；
//! 4. 去掉开头的 `.` / `-` / 空格（隐藏目录、看起来像选项的目录）；
//! 5. 255 **字节**上限（`NAME_MAX`；CJK 一个字 3 字节），按字符边界截断；
//! 6. 拒绝保留名（电脑根目录里已有的项，例如 `home`、`_internal`）。
//!
//! 唯一性：同一用户内按 [`dir_name_key`]（casefold）不重复。Docker bind mount
//! 在 macOS 上不区分大小写，`Research` 与 `research` 会是同一个目录，所以两边
//! 必须一起拒。
//!
//! Home 的目录名固定为 [`HOME_DIR_NAME`]（`home`），它不经过命名规则；改名
//! Home 会被 409 `home_immutable` 拒绝。

use roostbot_core::text::{casefold, nfc};

/// Home 工作区的目录名（固定，不随名字变）。
pub const HOME_DIR_NAME: &str = "home";

/// 目录名字节上限（Linux `NAME_MAX`）。
pub const FOLDER_NAME_MAX_BYTES: usize = 255;

/// 名字的字符上限（与 `routes::workspaces` 的既有防呆一致）。
pub const MAX_NAME_CHARS: usize = 120;

/// 电脑根目录里**已经存在**的项：工作区目录不能与它们同名。
///
/// 来源：dalpha `ptc_agent.core.paths.COMPUTER_ROOT_ENTRIES` + 我们自己的
/// `.roostbot`（PTC 的 runs/sdk）。`home` 是 Home 自己的目录，另列在
/// [`RESERVED_NAMES`]。
pub const COMPUTER_ROOT_ENTRIES: &[&str] = &[
    "_internal",
    "mcp_servers",
    ".agents",
    ".system",
    "tools",
    "code",
    ".roostbot",
];

/// 新工作区**不能**取的名字（Home 占着 `home`）。
pub const RESERVED_NAMES: &[&str] = &[HOME_DIR_NAME];

/// 名字没有可用的目录拼写。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceNameError {
    /// 去掉不安全字符后什么都不剩（`"///"`、`"   "`）。
    Empty,
    /// 撞上了电脑根目录里的项。
    Reserved { name: String },
    /// 超过 [`MAX_NAME_CHARS`] 个字符。
    TooLong,
}

impl WorkspaceNameError {
    /// 对外错误码（`docs/design/workspace-binding.md`）。
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Empty | Self::Reserved { .. } => "workspace_name_invalid",
            Self::TooLong => "workspace_name_too_long",
        }
    }

    /// 文案：说明原因，不回显任何服务端路径。
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Empty => "工作区名字至少要有一个字母或数字".to_owned(),
            Self::Reserved { name } => format!("`{name}` 是保留名，请换一个"),
            Self::TooLong => format!("名字最多 {MAX_NAME_CHARS} 个字符"),
        }
    }
}

/// 会破坏路径、PATH 式列表（`:`）或双引号 shell 词的字符。
///
/// 与 dalpha 的 `_UNSAFE` 正则逐字符等价（不引入 regex crate）。
fn is_unsafe(ch: char) -> bool {
    matches!(ch, '/' | '\\' | ':' | '$' | '`' | '"') || (ch as u32) < 0x20 || ch == '\u{7f}'
}

/// 按 UTF-8 字符边界截到 `limit` 字节，并去掉尾部空白。
fn fit_bytes(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].trim_end().to_owned()
}

/// 名字的目录拼写（步骤 1–4 + 字节上限）。
fn folder_spelling(name: &str) -> String {
    let normalized = nfc(name);
    // 合并连续空白：`split_whitespace` 丢掉首尾并折叠中间。
    let collapsed = normalized.split_whitespace().collect::<Vec<_>>().join(" ");
    let replaced: String = collapsed
        .chars()
        .map(|ch| if is_unsafe(ch) { '-' } else { ch })
        .collect();
    fit_bytes(
        replaced.trim_start_matches(['.', '-', ' ']),
        FOLDER_NAME_MAX_BYTES,
    )
}

/// 工作区名字 → 电脑内目录名。
///
/// 失败时 [`WorkspaceNameError`] 带原因（中文文案由 [`WorkspaceNameError::message`] 给）。
pub fn workspace_folder_name(name: &str) -> Result<String, WorkspaceNameError> {
    let folder = folder_spelling(name);
    if folder.is_empty() {
        return Err(WorkspaceNameError::Empty);
    }
    let key = casefold(&folder);
    if COMPUTER_ROOT_ENTRIES
        .iter()
        .chain(RESERVED_NAMES)
        .any(|reserved| casefold(reserved) == key)
    {
        return Err(WorkspaceNameError::Reserved { name: folder });
    }
    Ok(folder)
}

/// 同用户内比较用的键：目录名的 casefold。
#[must_use]
pub fn dir_name_key(dir_name: &str) -> String {
    casefold(dir_name)
}

/// 校验并返回**存进 `workspaces.name`** 的拼写（trim 后、不超过字符上限）。
pub fn checked_workspace_name(name: &str) -> Result<String, WorkspaceNameError> {
    let trimmed = name.trim();
    if trimmed.chars().count() > MAX_NAME_CHARS {
        return Err(WorkspaceNameError::TooLong);
    }
    // `workspace_folder_name` 已经拒了保留名（含 Home 的 `home`）。
    workspace_folder_name(trimmed)?;
    Ok(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_nfc_and_collapses_whitespace() {
        // 预组合 é 与组合 é 折叠成同一个目录名。
        assert_eq!(workspace_folder_name("Café").unwrap(), "Café");
        assert_eq!(workspace_folder_name("Cafe\u{301}").unwrap(), "Café");
        assert_eq!(
            workspace_folder_name("  my   research  ").unwrap(),
            "my research"
        );
        // 全角标点/汉字原样保留（只替换会破坏路径的字符）。
        assert_eq!(workspace_folder_name("研究 计划").unwrap(), "研究 计划");
    }

    #[test]
    fn replaces_only_unsafe_characters() {
        assert_eq!(
            workspace_folder_name(r#"a/b\c:d$e`f"g"#).unwrap(),
            "a-b-c-d-e-f-g"
        );
        // 空白先折叠成空格，控制字符再被替换。
        assert_eq!(workspace_folder_name("a\tb\nc\u{7f}").unwrap(), "a b c-");
        assert_eq!(workspace_folder_name("100% done!").unwrap(), "100% done!");
    }

    #[test]
    fn strips_leading_dots_dashes_and_spaces() {
        assert_eq!(workspace_folder_name("...hidden").unwrap(), "hidden");
        assert_eq!(workspace_folder_name("--flag").unwrap(), "flag");
        assert_eq!(workspace_folder_name(" - x").unwrap(), "x");
        // 中间的点/横线保留（已经是合法路径字符）。
        assert_eq!(workspace_folder_name("v1.2-final").unwrap(), "v1.2-final");
    }

    #[test]
    fn rejects_empty_and_reserved_names() {
        for empty in ["", "   ", "///", r":$"] {
            assert_eq!(
                workspace_folder_name(empty),
                Err(WorkspaceNameError::Empty),
                "{empty:?} 应当为空"
            );
        }
        for reserved in [
            "home",
            "Home",
            "HOME",
            "_internal",
            "mcp_servers",
            ".agents",
        ] {
            // `.agents` 去前导点后是 `agents`，所以只有它本身不保留；这里列出
            // 是为了把规则钉死：保留判定发生在去前导点**之后**。
            let got = workspace_folder_name(reserved);
            if reserved == ".agents" {
                assert_eq!(got.unwrap(), "agents");
            } else {
                assert!(
                    matches!(got, Err(WorkspaceNameError::Reserved { .. })),
                    "{reserved} 应当保留: {got:?}"
                );
            }
        }
    }

    #[test]
    fn truncates_to_255_bytes_on_char_boundaries() {
        // CJK 一字 3 字节：100 字 = 300 字节 → 截到 255 字节 = 85 字。
        let name = "研".repeat(100);
        let folder = workspace_folder_name(&name).unwrap();
        assert_eq!(folder.len(), 255);
        assert_eq!(folder.chars().count(), 85);

        // ASCII 不截断（255 字节以内）。
        let ascii = "a".repeat(255);
        assert_eq!(workspace_folder_name(&ascii).unwrap().len(), 255);
        let ascii = "a".repeat(256);
        assert_eq!(workspace_folder_name(&ascii).unwrap(), "a".repeat(255));
    }

    #[test]
    fn case_insensitive_key_matches_what_a_case_insensitive_disk_collides() {
        // 大小写不同 = 同一个目录（macOS 上的 Docker bind mount）。
        assert_eq!(
            dir_name_key(&workspace_folder_name("Research").unwrap()),
            dir_name_key(&workspace_folder_name("research").unwrap())
        );
        // 完整 case folding：ß → ss、希腊 sigma。
        assert_eq!(
            dir_name_key(&workspace_folder_name("Straße").unwrap()),
            dir_name_key(&workspace_folder_name("STRASSE").unwrap())
        );
        assert_eq!(
            dir_name_key(&workspace_folder_name("ΣΊΣΥΦΟΣ").unwrap()),
            dir_name_key(&workspace_folder_name("σίσυφος").unwrap())
        );
        // 不同的名字仍有不同的键。
        assert_ne!(
            dir_name_key(&workspace_folder_name("研究").unwrap()),
            dir_name_key(&workspace_folder_name("研究 2").unwrap())
        );
    }

    #[test]
    fn checked_name_trims_and_bounds_characters() {
        assert_eq!(checked_workspace_name("  ok  ").unwrap(), "ok");
        assert_eq!(
            checked_workspace_name(&"a".repeat(MAX_NAME_CHARS + 1)),
            Err(WorkspaceNameError::TooLong)
        );
        // 名字是保留名 → 拒绝（Home 占着 home）。
        assert!(matches!(
            checked_workspace_name("home"),
            Err(WorkspaceNameError::Reserved { .. })
        ));
    }

    #[test]
    fn folder_name_is_idempotent() {
        // 已经规范化过的目录名再算一次不变（改名检测靠这条）。
        for name in ["研究", "my research", "v1.2-final", "Café"] {
            let once = workspace_folder_name(name).unwrap();
            assert_eq!(workspace_folder_name(&once).unwrap(), once);
        }
    }
}
