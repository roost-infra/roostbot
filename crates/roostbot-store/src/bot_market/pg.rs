//! 内置 Bot 市场 journal 的 Postgres 实现：把 `roostbot-db` 的行映射成领域类型。
//!
//! 排序、归属过滤都在 SQL 里（`BotMarketRepo`），这里不重复实现并发规则；
//! 表是 append-only，所以没有 update / delete 路径。

use std::collections::HashSet;

use async_trait::async_trait;
use roostbot_db::{BotMarketInstallRow, BotMarketRepo, NewBotMarketInstallRow};
use sqlx::PgPool;

use super::{BotMarketInstall, BotMarketStore, NewBotMarketInstall};
use crate::StoreError;

#[derive(Debug, Clone)]
pub struct PgBotMarketStore {
    pool: PgPool,
}

impl PgBotMarketStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_error(err: &sqlx::Error) -> StoreError {
    StoreError::Unavailable(err.to_string())
}

fn install_from_row(row: BotMarketInstallRow) -> BotMarketInstall {
    BotMarketInstall {
        id: row.id,
        user_id: row.user_id,
        slug: row.slug,
        version: row.version,
        workspace_id: row.workspace_id,
        bot_id: row.bot_id,
        created_at: row.created_at,
    }
}

#[async_trait]
impl BotMarketStore for PgBotMarketStore {
    async fn insert(&self, install: NewBotMarketInstall) -> Result<BotMarketInstall, StoreError> {
        let row = NewBotMarketInstallRow {
            id: install.id,
            user_id: install.user_id,
            slug: install.slug,
            version: install.version,
            workspace_id: install.workspace_id,
            bot_id: install.bot_id,
        };
        BotMarketRepo::insert(&self.pool, &row)
            .await
            .map_err(|err| db_error(&err))
            .map(install_from_row)
    }

    async fn list(&self, user_id: &str) -> Result<Vec<BotMarketInstall>, StoreError> {
        BotMarketRepo::list(&self.pool, user_id)
            .await
            .map_err(|err| db_error(&err))
            .map(|rows| rows.into_iter().map(install_from_row).collect())
    }

    async fn installed_slugs(&self, user_id: &str) -> Result<HashSet<String>, StoreError> {
        BotMarketRepo::installed_slugs(&self.pool, user_id)
            .await
            .map_err(|err| db_error(&err))
            .map(|slugs| slugs.into_iter().collect())
    }

    async fn installs_for_slug(
        &self,
        user_id: &str,
        slug: &str,
    ) -> Result<Vec<BotMarketInstall>, StoreError> {
        BotMarketRepo::installs_for_slug(&self.pool, user_id, slug)
            .await
            .map_err(|err| db_error(&err))
            .map(|rows| rows.into_iter().map(install_from_row).collect())
    }
}
