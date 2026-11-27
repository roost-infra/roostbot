//! MCP 工具名的**身份**：一个工具在快照、绑定、wrapper 与 relay 里只有一个名字。
//!
//! 为什么在 `roostbot-core`：折叠是纯字符串运算，不做 I/O、不依赖 serde；
//! store（快照落库）、api（绑定解析 / tools 端点）、后续 relay 都要用同一份实现，
//! 放在任何上层 crate 都会让另一层为一个 `String` 反向依赖存储层。
//!
//! 语义以 dsalpha `services/egress/__init__.py` 的 `fold_tool_name` 为准：
//! **NFKC 归一化 → strip → casefold**，**不删除分隔符**。
//! `Get Stock Data`、`get_stock_data`、`get-stock-data` 是三个不同的名字
//! （分别折叠成 `get stock data`、`get_stock_data`、`get-stock-data`）——删除
//! 分隔符会把两个真正不同的工具误判成一个，进而让绑定/拒绝清单张冠李戴。
//!
//! 只用于**比较**名字，绝不用于构造拒绝清单或改写转发内容：vendor 收到的仍是
//! 工具发现时给的原始字节。
//!
//! 与 Python 的差异（诚实记录）：Rust 标准库只有 Unicode 小写（`str::to_lowercase`），
//! 没有完整 CaseFolding 表，离线环境也无法新增 `unicode-casefold` 依赖。NFKC +
//! Unicode 小写与 Python `NFKC + casefold` 在 ASCII、全角、带分隔符的工具名上完全一致，
//! 差异只在 `ß` / 希腊终结 sigma 等少数 full-fold 展开字符上。T2 的 Python 客户端
//! 要用 `.lower()` 与本实现对齐（已同步）。

use unicode_normalization::UnicodeNormalization;

/// 工具名折叠：NFKC → 去掉首尾空白 → Unicode 小写。
///
/// 例：全角 `" ｇｅｔ "` → `"get"`；`"GET_STOCK_DATA"` → `"get_stock_data"`。
/// 分隔符保留：`"get_stock_data"` 与 `"get-stock-data"` 折叠后仍不相等。
#[must_use]
pub fn fold_tool_name(name: &str) -> String {
    name.nfkc().collect::<String>().trim().to_lowercase()
}

/// `names` 里是否有与 `name` 折叠后相同的项。
///
/// 空白名（包括只由空白组成的名字）**永远不匹配任何集合**：折叠后是空串的
/// 名字没有身份，让它命中"集合里也有一个空名"会把一条错误配置扩散成
/// "所有空白名工具都被拒绝/允许"。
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
    use super::*;

    /// dsalpha 的语义：NFKC + strip + casefold，分隔符原样保留。
    #[test]
    fn fold_matches_dsalpha_semantics() {
        assert_eq!(fold_tool_name("Get Stock Data"), "get stock data");
        assert_eq!(fold_tool_name("GET_STOCK_DATA"), "get_stock_data");
        assert_eq!(fold_tool_name("get-stock-data"), "get-stock-data");
        assert_eq!(fold_tool_name("  padded  "), "padded");
    }

    /// 不同的名字不能被合并：下划线与连字符是不同工具。
    #[test]
    fn separator_variants_stay_distinct() {
        assert_ne!(
            fold_tool_name("get_stock_data"),
            fold_tool_name("get-stock-data")
        );
        assert_ne!(
            fold_tool_name("Get Stock Data"),
            fold_tool_name("get_stock_data")
        );
    }

    /// NFKC 的用途：全角字符折叠成 ASCII。
    #[test]
    fn nfkc_normalizes_fullwidth() {
        assert_eq!(fold_tool_name(" ｇｅｔ"), "get");
        assert_eq!(fold_tool_name("ＷＲＩＴＥ－ＦＩＬＥ"), "write-file");
        // 兼容分解：全角数字也是数字。
        assert_eq!(fold_tool_name("Ｔｏｏｌ２"), "tool2");
    }

    #[test]
    fn case_is_folded() {
        assert_eq!(fold_tool_name("PlaceOrder"), "placeorder");
        assert_eq!(fold_tool_name("TOOL_V2"), "tool_v2");
    }

    #[test]
    fn empty_and_padding_never_match() {
        assert_eq!(fold_tool_name(""), "");
        assert_eq!(fold_tool_name("   "), "");
        assert!(!folded_contains(["", "   ", "read"], ""));
        assert!(!folded_contains(Vec::<&str>::new(), "read"));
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

    /// 跨语言共享向量（`assets/mcp/fold_vectors.json`）：T2 的 Python 客户端读
    /// 同一个文件，三处（Rust 绑定、Python 客户端、relay）因此不会各自漂移。
    #[test]
    fn repo_shared_vectors_hold() {
        #[derive(serde::Deserialize)]
        struct Vectors {
            vectors: Vec<Vector>,
            distinct: Vec<[String; 2]>,
        }
        #[derive(serde::Deserialize)]
        struct Vector {
            input: String,
            folded: String,
        }

        let parsed: Vectors = serde_json::from_str(include_str!(
            "../../../assets/mcp/fold_vectors.json"
        ))
        .expect("fold_vectors.json 必须是合法 JSON");
        assert!(!parsed.vectors.is_empty(), "共享向量不能是空文件");
        for vector in &parsed.vectors {
            assert_eq!(
                fold_tool_name(&vector.input),
                vector.folded,
                "input={:?} 的折叠结果与 assets/mcp/fold_vectors.json 不一致",
                vector.input
            );
        }
        assert!(!parsed.distinct.is_empty(), "必须有不相等用的反例");
        for [left, right] in &parsed.distinct {
            assert_ne!(
                fold_tool_name(left),
                fold_tool_name(right),
                "{left:?} 与 {right:?} 不能被折叠成同一个工具"
            );
        }
    }
}
