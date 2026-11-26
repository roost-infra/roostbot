//! 连接池与迁移。

use std::time::Duration;

use roostbot_core::{CoreError, Settings};
use sqlx::postgres::{PgPool, PgPoolOptions};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DbError {
    #[error("数据库连接失败: {0}")]
    Connect(#[from] sqlx::Error),
    #[error("迁移失败: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("配置缺失: {0}")]
    Config(#[from] CoreError),
}

/// 建立连接池。启动期调用一次。
pub async fn connect(settings: &Settings) -> Result<PgPool, DbError> {
    let url = settings
        .database_url
        .clone()
        .ok_or(CoreError::MissingConfig("DATABASE_URL"))?;

    let pool = PgPoolOptions::new()
        .max_connections(settings.db_max_connections)
        .acquire_timeout(Duration::from_secs(5))
        .idle_timeout(Duration::from_secs(600))
        .test_before_acquire(true)
        .connect(&url)
        .await?;

    Ok(pool)
}

/// 应用迁移。`sqlx::migrate!` 在编译期把 `migrations/` 嵌入二进制。
pub async fn migrate(pool: &PgPool) -> Result<(), DbError> {
    sqlx::migrate!("./migrations").run(pool).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn migrations_are_embedded() {
        // 编译期断言：迁移目录被嵌入且至少有一份。
        let migrator = sqlx::migrate!("./migrations");
        assert!(!migrator.migrations.is_empty());
    }
}
