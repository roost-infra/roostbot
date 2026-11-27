//! 文本规范化：NFC 与**完整** case folding。
//!
//! 工作区目录名（`dir_name`）按名字生成，判重要用与磁盘一致的折叠规则：
//! NFC 归一 + casefold。`str::to_lowercase()` 不是完整 case folding
//! （`ß` → `ss`、`ς` → `σ`），差异表见 [`crate::mcp::casefold_table`]
//! （由 `scripts/gen-casefold-table.py` 生成）。
//!
//! 与 `mcp::fold_tool_name` 的区别：这里**不做 NFKC**，也不 trim —— 目录名
//! 的规则是"NFC → 替换不安全字符 → casefold 后比较"，照 dsalpha
//! `workspace_names.py` 的顺序。

use unicode_normalization::UnicodeNormalization;

use crate::mcp::casefold_table::CASEFOLD_EXPANSIONS;

/// NFC 归一的字符串（Unicode 标准等价，不改变可见形状）。
#[must_use]
pub fn nfc(text: &str) -> String {
    text.nfc().collect()
}

/// 完整 case folding（Python `str.casefold()` 的等价值）。
///
/// 只用于**比较**：不要用它改写展示给用户的名字。
#[must_use]
pub fn casefold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match CASEFOLD_EXPANSIONS.iter().find(|(from, _)| *from == ch) {
            Some((_, expansion)) => out.push_str(expansion),
            None => out.extend(ch.to_lowercase()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{casefold, nfc};

    #[test]
    fn casefold_matches_python_expansions() {
        assert_eq!(casefold("Research"), "research");
        assert_eq!(casefold("RESEARCH"), "research");
        // ß → ss、希腊终结 sigma → σ（to_lowercase 都做不到）。
        assert_eq!(casefold("Straße"), "strasse");
        assert_eq!(casefold("ΣΊΣΥΦΟΣ"), "σίσυφοσ");
        // 不做 NFKC、不 trim：目录名规则与工具名规则故意不同。
        assert_eq!(casefold(" ｇｅｔ "), " ｇｅｔ ");
    }

    #[test]
    fn nfc_composes_hangul_and_accents() {
        // U+0065 U+0301 的组合形式归一成 é（U+00E9）。
        assert_eq!(nfc("e\u{301}"), "é");
        // 已经是 NFC 的字符串不变。
        assert_eq!(nfc("研究"), "研究");
    }
}
