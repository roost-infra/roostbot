//! 进程内 TTL 缓存 + stale 降级。
//!
//! **为什么选 crate 内缓存而不是 `roostbot-store` 的 `market_cache`**：
//! - 原生数据源可能被 API 路由与行情工具同时使用，缓存必须与 provider 的
//!   生命周期一致，才能在 "provider 有缓存但 DB 没配" 的部署里也成立；
//! - 数据源的值本身就是"最近 5–60 秒的报价"，进程内足够；落到 Postgres
//!   只是多一条派生数据，还要处理与代理层缓存键的语义冲突（两者的 `as_of`
//!   来源不同）；
//! - 离线测试可以直接把 TTL 调成 0 验证 stale，不需要 sleep 或预置 DB 行。
//!
//! 语义与代理层一致：**过期条目保留**，上游失败时用它降级为
//! `stale: true` + 原始 `as_of`；命中未过期条目时 `source: "cache"`。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// 一条缓存：响应信封 + 新鲜期截止时刻。
#[derive(Debug, Clone)]
struct Entry {
    envelope: Value,
    expires_at: Instant,
}

/// 有界 TTL 缓存。键由调用方拼（包含接口、标的与参数）。
#[derive(Debug)]
pub(crate) struct TtlCache {
    entries: Mutex<HashMap<String, Entry>>,
    capacity: usize,
}

impl TtlCache {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
            capacity: capacity.max(16),
        }
    }

    /// 未过期命中：返回 `source: "cache"` 的信封副本。
    pub(crate) fn fresh(&self, key: &str) -> Option<Value> {
        let entries = self.entries.lock().ok()?;
        let entry = entries.get(key)?;
        if entry.expires_at > Instant::now() {
            Some(mark(&entry.envelope, "cache", false))
        } else {
            None
        }
    }

    /// 过期命中（stale 降级）：返回 `stale: true` + `source: "stale_cache"`。
    pub(crate) fn expired(&self, key: &str) -> Option<Value> {
        let entries = self.entries.lock().ok()?;
        entries
            .get(key)
            .map(|entry| mark(&entry.envelope, "stale_cache", true))
    }

    /// 写入（同一个键只保留最新一份）。`ttl` 为 0 时立即过期，但仍可作为 stale。
    pub(crate) fn store(&self, key: String, envelope: Value, ttl: Duration) {
        let Ok(mut entries) = self.entries.lock() else {
            return;
        };
        if entries.len() >= self.capacity {
            let now = Instant::now();
            entries.retain(|_, entry| entry.expires_at > now);
            // 全是新鲜条目也满了：直接清空，缓存是派生数据，丢掉只会多打一次上游。
            if entries.len() >= self.capacity {
                entries.clear();
            }
        }
        entries.insert(
            key,
            Entry {
                envelope,
                expires_at: Instant::now() + ttl,
            },
        );
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.lock().map(|map| map.len()).unwrap_or(0)
    }
}

/// 改写信封的 `stale` / `source`，`data` 与 `as_of` 原样保留。
fn mark(envelope: &Value, source: &str, stale: bool) -> Value {
    let mut value = envelope.clone();
    if let Some(object) = value.as_object_mut() {
        object.insert("source".to_owned(), json!(source));
        object.insert("stale".to_owned(), json!(stale));
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn envelope(as_of: &str) -> Value {
        json!({
            "data": { "snapshots": [] },
            "as_of": as_of,
            "stale": false,
            "source": "upstream",
        })
    }

    #[test]
    fn fresh_hit_is_marked_as_cache() {
        let cache = TtlCache::new(16);
        cache.store(
            "k".to_owned(),
            envelope("2026-01-01T00:00:00Z"),
            Duration::from_secs(5),
        );
        let hit = cache.fresh("k").expect("应命中");
        assert_eq!(hit["source"], "cache");
        assert_eq!(hit["stale"], false);
        assert_eq!(hit["as_of"], "2026-01-01T00:00:00Z");
    }

    #[test]
    fn expired_entry_is_not_fresh_but_can_be_stale() {
        let cache = TtlCache::new(16);
        cache.store(
            "k".to_owned(),
            envelope("2026-01-01T00:00:00Z"),
            Duration::ZERO,
        );
        assert!(cache.fresh("k").is_none(), "TTL 0 立即过期");
        let stale = cache.expired("k").expect("过期条目仍保留");
        assert_eq!(stale["source"], "stale_cache");
        assert_eq!(stale["stale"], true);
        assert_eq!(stale["as_of"], "2026-01-01T00:00:00Z");
    }

    #[test]
    fn capacity_is_bounded() {
        let cache = TtlCache::new(16);
        for index in 0..100 {
            cache.store(
                format!("k{index}"),
                envelope("2026-01-01T00:00:00Z"),
                Duration::from_secs(60),
            );
        }
        assert!(cache.len() <= 16, "缓存必须有界");
    }
}
