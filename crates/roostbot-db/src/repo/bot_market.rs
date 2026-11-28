//! 内置 Bot 市场的安装 journal（迁移 `0043_bot_market_installs.sql`）。
//!
//! append-only：目录是代码，安装只是往用户工作区里复制一条 bot；这张表记录
//! "哪个模板的哪个版本、复制成了哪条 bot"。没有更新 / 删除路径，`created_at desc`
//! 就是安装历史顺序。索引 `(user_id)` / `(user_id, slug)` 与两条读查询一一对应。

use sqlx::{FromRow, PgPool};
use uuid::Uuid;

/// `bot_market_installs` 行。时间戳统一 `::text`，与其它仓储一致。
#[derive(Debug, Clone, FromRow)]
pub struct BotMarketInstallRow {
    pub id: Uuid,
    pub user_id: String,
    pub slug: String,
    pub version: String,
    pub workspace_id: Uuid,
    pub bot_id: Uuid,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub struct NewBotMarketInstallRow {
    pub id: Uuid,
    pub user_id: String,
    pub slug: String,
    pub version: String,
    pub workspace_id: Uuid,
    pub bot_id: Uuid,
}

const INSTALL_COLUMNS: &str = "id, user_id, slug, version, workspace_id, bot_id, \
     created_at::text as created_at";

#[derive(Debug, Clone, Default)]
pub struct BotMarketRepo;

impl BotMarketRepo {
    /// 追加一行安装记录，返回数据库落库后的 `created_at`。
    pub async fn insert(
        pool: &PgPool,
        row: &NewBotMarketInstallRow,
    ) -> Result<BotMarketInstallRow, sqlx::Error> {
        sqlx::query_as::<_, BotMarketInstallRow>(&format!(
            "insert into bot_market_installs \
                 (id, user_id, slug, version, workspace_id, bot_id) \
             values ($1, $2, $3, $4, $5, $6) \
             returning {INSTALL_COLUMNS}"
        ))
        .bind(row.id)
        .bind(&row.user_id)
        .bind(&row.slug)
        .bind(&row.version)
        .bind(row.workspace_id)
        .bind(row.bot_id)
        .fetch_one(pool)
        .await
    }

    /// 这个用户的全部安装，最近在前。
    pub async fn list(
        pool: &PgPool,
        user_id: &str,
    ) -> Result<Vec<BotMarketInstallRow>, sqlx::Error> {
        sqlx::query_as::<_, BotMarketInstallRow>(&format!(
            "select {INSTALL_COLUMNS} from bot_market_installs \
             where user_id = $1 order by created_at desc, id desc"
        ))
        .bind(user_id)
        .fetch_all(pool)
        .await
    }

    /// 这个用户装过的模板 slug（去重）。列表页用它标 `installed`。
    pub async fn installed_slugs(pool: &PgPool, user_id: &str) -> Result<Vec<String>, sqlx::Error> {
        sqlx::query_scalar::<_, String>(
            "select distinct slug from bot_market_installs \
             where user_id = $1 order by slug",
        )
        .bind(user_id)
        .fetch_all(pool)
        .await
    }

    /// 这个用户对某个模板的安装位置，最近在前（详情页）。
    pub async fn installs_for_slug(
        pool: &PgPool,
        user_id: &str,
        slug: &str,
    ) -> Result<Vec<BotMarketInstallRow>, sqlx::Error> {
        sqlx::query_as::<_, BotMarketInstallRow>(&format!(
            "select {INSTALL_COLUMNS} from bot_market_installs \
             where user_id = $1 and slug = $2 order by created_at desc, id desc"
        ))
        .bind(user_id)
        .bind(slug)
        .fetch_all(pool)
        .await
    }
}
