//! 内存实现：无数据库 / 契约测试用。排序与分页语义和 PG 实现保持一致。

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::Utc;
use uuid::Uuid;

use crate::StoreError;
use crate::approval::rfc3339;
use crate::order::{OrderAttempt, OrderPage, OrderQuery, OrderStore};

#[derive(Debug, Default)]
pub struct MemoryOrderStore {
    inner: Mutex<HashMap<Uuid, OrderAttempt>>,
}

impl MemoryOrderStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl OrderStore for MemoryOrderStore {
    async fn insert(&self, mut attempt: OrderAttempt) -> Result<OrderAttempt, StoreError> {
        let mut inner = self.inner.lock().expect("订单存储锁未被毒化");
        if inner.contains_key(&attempt.attempt_id) {
            return Err(StoreError::Conflict(format!(
                "attempt_id 已存在: {}",
                attempt.attempt_id
            )));
        }
        let now = rfc3339(Utc::now());
        if attempt.created_at.is_empty() {
            attempt.created_at = now;
        }
        if attempt.updated_at.is_empty() {
            attempt.updated_at.clone_from(&attempt.created_at);
        }
        inner.insert(attempt.attempt_id, attempt.clone());
        Ok(attempt)
    }

    async fn find(&self, attempt_id: Uuid) -> Result<Option<OrderAttempt>, StoreError> {
        let inner = self.inner.lock().expect("订单存储锁未被毒化");
        Ok(inner.get(&attempt_id).cloned())
    }

    async fn list(&self, user_id: &str, query: &OrderQuery) -> Result<OrderPage, StoreError> {
        let inner = self.inner.lock().expect("订单存储锁未被毒化");
        // 游标行可能因为过滤条件不在结果里；它的时间位置仍决定"从哪之后读"。
        // 游标行不存在时返回空页（与 PG 的子查询一致）。
        let cursor = match query.cursor {
            Some(id) => match inner.get(&id) {
                Some(row) => Some((row.created_at.clone(), row.attempt_id)),
                None => return Ok(OrderPage::default()),
            },
            None => None,
        };

        let mut items: Vec<OrderAttempt> = inner
            .values()
            .filter(|row| row.user_id == user_id)
            .filter(|row| query.vendor.as_deref().is_none_or(|v| row.vendor == v))
            .filter(|row| {
                query
                    .mode
                    .as_deref()
                    .is_none_or(|mode| row.mode.as_deref() == Some(mode))
            })
            .filter(|row| {
                query
                    .asset_class
                    .as_deref()
                    .is_none_or(|asset| row.asset_class.as_deref() == Some(asset))
            })
            .filter(|row| {
                query.statuses.is_empty() || query.statuses.iter().any(|s| s == &row.status)
            })
            .filter(|row| {
                cursor.as_ref().is_none_or(|(created_at, id)| {
                    (row.created_at.as_str(), row.attempt_id) < (created_at.as_str(), *id)
                })
            })
            .cloned()
            .collect();
        items.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| right.attempt_id.cmp(&left.attempt_id))
        });

        let next_cursor = if items.len() > query.limit && query.limit > 0 {
            Some(items[query.limit - 1].attempt_id.to_string())
        } else {
            None
        };
        items.truncate(query.limit);
        Ok(OrderPage { items, next_cursor })
    }
}
