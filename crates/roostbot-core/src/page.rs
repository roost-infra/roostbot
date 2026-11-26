//! 分页。**唯一**的分页形状 —— 各端点不要各写一套 `limit/offset`。

use serde::{Deserialize, Serialize};

/// 默认每页条数。偏小：前端首屏要快，翻页可以再要。
pub const DEFAULT_LIMIT: u32 = 50;
/// 硬上限。防止 `?limit=100000` 把内存打满。
pub const MAX_LIMIT: u32 = 200;

/// 请求侧：`?limit=&after=`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageRequest {
    pub limit: u32,
    /// 只返回序号**大于**它的记录（游标，不是偏移量）。
    pub after: Option<u64>,
}

impl Default for PageRequest {
    fn default() -> Self {
        Self {
            limit: DEFAULT_LIMIT,
            after: None,
        }
    }
}

impl PageRequest {
    /// 把外部传入的 limit 夹到合法区间；`0` 视为默认值。
    #[must_use]
    pub fn normalized(limit: Option<u32>, after: Option<u64>) -> Self {
        let limit = limit.filter(|value| *value > 0).unwrap_or(DEFAULT_LIMIT);
        Self {
            limit: limit.min(MAX_LIMIT),
            after,
        }
    }
}

/// 游标的语义载体：列表里每条记录都带一个**线程内单调**的 `seq`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Cursor(pub u64);

/// 响应侧：`{ items, next_cursor }`。
///
/// `next_cursor` 为 `None` 表示没有更多；有更多时它是最后一条的 `seq`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<Cursor>,
}

impl<T> Page<T> {
    /// 由"已经多取一条"的结果构造：多出来的那条只用来判断还有没有下一页。
    #[must_use]
    pub fn from_overfetch(mut items: Vec<T>, limit: u32, seq_of: impl Fn(&T) -> u64) -> Self {
        let has_more = items.len() > limit as usize;
        if has_more {
            items.truncate(limit as usize);
        }
        let next_cursor = if has_more {
            items.last().map(|item| Cursor(seq_of(item)))
        } else {
            None
        };
        Self { items, next_cursor }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_is_clamped() {
        assert_eq!(PageRequest::normalized(None, None).limit, DEFAULT_LIMIT);
        assert_eq!(PageRequest::normalized(Some(0), None).limit, DEFAULT_LIMIT);
        assert_eq!(PageRequest::normalized(Some(9999), None).limit, MAX_LIMIT);
    }

    #[test]
    fn overfetch_decides_next_cursor() {
        let rows = vec![1_u64, 2, 3];
        let page = Page::from_overfetch(rows.clone(), 2, |value| *value);
        assert_eq!(page.items, vec![1, 2]);
        assert_eq!(page.next_cursor, Some(Cursor(2)));

        let page = Page::from_overfetch(vec![1_u64], 2, |value| *value);
        assert_eq!(page.next_cursor, None, "没多出来就是最后一页");
    }
}
