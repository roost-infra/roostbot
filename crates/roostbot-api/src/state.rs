//! 应用状态。所有 handler 只拿这一个东西。

use std::sync::Arc;

use roostbot_core::Settings;
use sqlx::PgPool;

#[derive(Clone)]
pub struct AppState {
    pub settings: Arc<Settings>,
    /// 本地不连库时可以为 `None`（`/health` 与 SSE 演示仍可用）。
    pub db: Option<PgPool>,
}

impl AppState {
    #[must_use]
    pub fn new(settings: Settings, db: Option<PgPool>) -> Self {
        Self {
            settings: Arc::new(settings),
            db,
        }
    }

    pub fn db(&self) -> Result<&PgPool, crate::ApiError> {
        self.db
            .as_ref()
            .ok_or_else(|| crate::ApiError::ServiceUnavailable("数据库未配置".to_owned()))
    }
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("env", &self.settings.env.as_str())
            .field("db", &self.db.is_some())
            .finish()
    }
}
