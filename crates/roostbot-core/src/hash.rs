//! 哈希工具。
//!
//! 幂等键、请求指纹、参数指纹统一走这里，避免各模块各写一套。

use sha2::{Digest, Sha256};

/// 计算 SHA-256，返回小写十六进制。
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    to_hex(&hasher.finalize())
}

/// 摘要字节转小写十六进制。
///
/// sha2 0.11 起 `finalize()` 返回 hybrid-array 的 `Array`，不再实现 `LowerHex`，
/// 所以十六进制要自己拼；放在这里，边读边喂（`Digest::update`）的调用方也复用它。
#[must_use]
pub fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 对 JSON 值计算**稳定**指纹：键排序、紧凑输出。
///
/// 与 Python 侧 `json.dumps(sort_keys=True, separators=(",", ":"))` 的字节一致，
/// 迁移期两边可以互相验证。
#[must_use]
pub fn json_fingerprint(value: &serde_json::Value) -> String {
    sha256_hex(canonical_json(value).as_bytes())
}

/// 稳定序列化：对象键按字典序，数组保持顺序。
#[must_use]
pub fn canonical_json(value: &serde_json::Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &serde_json::Value, out: &mut String) {
    use serde_json::Value;
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            out.push('{');
            for (idx, key) in keys.into_iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).expect("字符串总能序列化"));
                out.push(':');
                write_canonical(&map[key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&serde_json::to_string(other).expect("标量总能序列化")),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn canonical_json_sorts_keys() {
        let value = json!({"b": 1, "a": {"z": true, "y": [2, 1]}});
        assert_eq!(
            canonical_json(&value),
            r#"{"a":{"y":[2,1],"z":true},"b":1}"#
        );
    }

    #[test]
    fn fingerprint_is_stable_across_key_order() {
        let a = json!({"x": 1, "y": 2});
        let b = json!({"y": 2, "x": 1});
        assert_eq!(json_fingerprint(&a), json_fingerprint(&b));
    }
}
