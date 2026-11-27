//! MCP 相关的共享工具。
//!
//! 目前只有工具名折叠——它是**唯一实现**：快照写入、绑定查找、沙箱 wrapper、
//! egress relay 的拒绝判定都用它，避免三处各写一套后漂移。

mod casefold_table;

use unicode_normalization::UnicodeNormalization;

/// 把工具名折叠成"两种拼写共有的形态"，用于**比较**。
///
/// 规则与 dsalpha `services/egress/__init__.py::fold_tool_name` 一致：
/// `NFKC → trim → casefold`，**不删除分隔符**（`get_stock_data` 与
/// `get-stock-data` 仍是两个不同工具）。
///
/// Python 的 `str.casefold()` 是完整实现；Rust 标准库只有 `to_lowercase()`，
/// 所以差异部分由 `scripts/gen-casefold-table.py` 生成的展开表补齐
/// （`ß` → `ss`、`ς` → `σ` 等 269 条）。表与 Python 的 Unicode 版本绑定，
/// 换 Unicode 版本时重跑脚本并更新 `assets/mcp/fold_vectors.json`。
///
/// **只用于比较**：绝不用于构造拒绝清单或改写转发内容——vendor 收到的仍是
/// 客户端发来的原始字节。
#[must_use]
pub fn fold_tool_name(name: &str) -> String {
    let normalized: String = name.nfkc().collect();
    let trimmed = normalized.trim();
    let mut out = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        match casefold_table::CASEFOLD_EXPANSIONS
            .iter()
            .find(|(from, _)| *from == ch)
        {
            Some((_, expansion)) => out.push_str(expansion),
            None => out.extend(ch.to_lowercase()),
        }
    }
    out
}

/// `names` 里是否有与 `name` 折叠后相同的项。
///
/// **只用于比较**（拒绝清单、绑定查找），绝不用它构造清单或改写转发内容。
/// 空白名（折叠后为空串）永远不匹配任何集合：没有身份的名字若命中"集合里也有
/// 一个空名"，会把一条错误配置扩散成"所有空白名工具都被拒绝/允许"。
#[must_use]
pub fn folded_contains<I, S>(names: I, name: &str) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let folded = fold_tool_name(name);
    if folded.is_empty() {
        return false;
    }
    names
        .into_iter()
        .any(|candidate| fold_tool_name(candidate.as_ref()) == folded)
}

#[cfg(test)]
mod tests {
    use super::{fold_tool_name, folded_contains};

    #[test]
    fn folds_like_python_casefold() {
        assert_eq!(fold_tool_name("Get Stock Data"), "get stock data");
        assert_eq!(fold_tool_name("GET_STOCK_DATA"), "get_stock_data");
        assert_eq!(fold_tool_name("  padded  "), "padded");
        // NFKC：全角拉丁 → ASCII
        assert_eq!(fold_tool_name("ｇｅｔ"), "get");
        // casefold 展开：ß → ss，ς → σ
        assert_eq!(fold_tool_name("Straße"), "strasse");
        assert_eq!(fold_tool_name("ΣΊΣΥΦΟΣ"), "σίσυφοσ");
    }

    /// 向量文件是跨语言契约的一部分：Rust 与沙箱里的 Python 读同一份。
    #[test]
    fn matches_shared_fold_vectors() {
        let raw = include_str!("../../../../assets/mcp/fold_vectors.json");
        let doc: serde_json::Value = serde_json::from_str(raw).expect("向量文件是 JSON");
        for v in doc["vectors"].as_array().expect("vectors") {
            let input = v["input"].as_str().expect("input");
            let expected = v["folded"].as_str().expect("folded");
            assert_eq!(fold_tool_name(input), expected, "向量不符: {input:?}");
        }
        for pair in doc["equal"].as_array().expect("equal") {
            let a = pair[0].as_str().unwrap();
            let b = pair[1].as_str().unwrap();
            assert_eq!(fold_tool_name(a), fold_tool_name(b), "应相等: {a:?} {b:?}");
        }
        for pair in doc["distinct"].as_array().expect("distinct") {
            let a = pair[0].as_str().unwrap();
            let b = pair[1].as_str().unwrap();
            assert_ne!(fold_tool_name(a), fold_tool_name(b), "应不等: {a:?} {b:?}");
        }
    }

    #[test]
    fn does_not_merge_separators() {
        assert_ne!(
            fold_tool_name("get_stock_data"),
            fold_tool_name("get-stock-data")
        );
        assert_ne!(fold_tool_name("a.b"), fold_tool_name("ab"));
    }

    #[test]
    fn folded_contains_matches_only_the_same_spelling() {
        let set = ["Get Stock Data", "placeOrder"];
        assert!(folded_contains(set, "get stock data"));
        assert!(folded_contains(set, "GET STOCK DATA"));
        assert!(folded_contains(set, "PLACEORDER"));
        // 分隔符不同 = 不同工具，不能命中。
        assert!(!folded_contains(set, "get_stock_data"));
        assert!(!folded_contains(set, "place order"));
        assert!(!folded_contains(set, "cancelorder"));
    }

    #[test]
    fn empty_names_never_match() {
        assert_eq!(fold_tool_name(""), "");
        assert_eq!(fold_tool_name("   "), "");
        assert!(!folded_contains(["", "   ", "read"], ""));
        assert!(!folded_contains(Vec::<&str>::new(), "read"));
    }
}
