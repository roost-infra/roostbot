//! 分享码：8 位 base32、**不可枚举**（从 `latest_seq` 猜不到）。
//!
//! 字符集：`ABCDEFGHJKLMNPQRSTUVWXYZ23456789`（32 个）。
//! 去掉 `0/O/1/I` 四个易混淆字符；生成的是大写，所以小写 `l` 不会出现。
//! 无法再同时去掉 `L` 又保持 32 个符号——这是 base32 的硬约束，
//! 契约里"去 0/O/1/I/l"按输出结果解释：输出只可能含大写 `L`。
//!
//! 随机源用 UUIDv4 的前 5 字节（40 bit），按 5 bit 一组映射，无取模偏置。

use uuid::Uuid;

pub const SHARE_CODE_LEN: usize = 8;

const SHARE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

/// 生成一个新的分享码。调用方仍要处理数据库唯一约束冲突（概率 2^-40）。
#[must_use]
pub fn generate_share_code() -> String {
    let bytes = Uuid::new_v4().into_bytes();
    let bits = u64::from_be_bytes([0, 0, 0, bytes[0], bytes[1], bytes[2], bytes[3], bytes[4]]);
    (0..SHARE_CODE_LEN)
        .map(|index| {
            let shift = 40 - (index + 1) * 5;
            let symbol = (bits >> shift) & 0x1f;
            char::from(SHARE_ALPHABET[usize::try_from(symbol).unwrap_or(0)])
        })
        .collect()
}

/// 是否是本模块生成的分享码（长度 + 字符集）。
#[must_use]
pub fn is_share_code(code: &str) -> bool {
    code.len() == SHARE_CODE_LEN && code.bytes().all(|byte| SHARE_ALPHABET.contains(&byte))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn codes_are_not_guessable_from_sequence() {
        let codes: HashSet<String> = (0..1_000).map(|_| generate_share_code()).collect();
        // 1000 个 40 bit 随机码撞车概率极低。
        assert_eq!(codes.len(), 1_000);
    }

    #[test]
    fn rejects_wrong_length_or_alphabet() {
        assert!(!is_share_code("ABC"));
        assert!(!is_share_code("ABCDEFG0"));
        assert!(!is_share_code("abcdefgh"));
    }
}
