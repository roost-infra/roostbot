//! 用户中心仓储：资料、偏好、BYOK 密钥、交易权限。
//!
//! 并发原语：
//! - `users.id` / `user_preferences.user_id` / `user_trading_permission.user_id`
//!   都是主键，`insert … on conflict` 一次往返完成"取或建"；
//! - `user_api_keys` 的主键是 `(user_id, provider)`：同一 provider 覆盖写到同一行，
//!   `created_at` 保留首次写入时间；
//! - 明文密钥只以参数形式经过这里一次，**不参与任何返回结构**。

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{FromRow, PgPool};

#[derive(Debug, Clone, FromRow)]
pub struct UserRow {
    pub id: String,
    pub display_name: Option<String>,
    pub avatar_url: Option<String>,
    pub plan_tier: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow)]
pub struct ApiKeyRow {
    pub provider: String,
    pub fingerprint: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, FromRow)]
pub struct TradingPermissionRow {
    pub level: String,
    pub updated_at: DateTime<Utc>,
}

/// 用户资料。`get_or_create` 是 GET `/me` 的"首访即建"语义。
#[derive(Debug, Clone, Default)]
pub struct UserRepo;

impl UserRepo {
    /// 幂等：不存在则建一行（tier 0），已存在原样返回。
    pub async fn get_or_create(pool: &PgPool, user_id: &str) -> Result<UserRow, sqlx::Error> {
        sqlx::query_as::<_, UserRow>(
            "insert into users (id) values ($1) \
             on conflict (id) do update set id = users.id \
             returning id, display_name, avatar_url, plan_tier, created_at, updated_at",
        )
        .bind(user_id)
        .fetch_one(pool)
        .await
    }

    pub async fn get(pool: &PgPool, user_id: &str) -> Result<Option<UserRow>, sqlx::Error> {
        sqlx::query_as::<_, UserRow>(
            "select id, display_name, avatar_url, plan_tier, created_at, updated_at \
             from users where id = $1",
        )
        .bind(user_id)
        .fetch_optional(pool)
        .await
    }

    /// 部分更新：`None` 表示"这个字段不动"（不是清空）。
    ///
    /// 契约里 `null` 与省略等价；要清空字段需要另加显式语义，v1 不做。
    pub async fn update_profile(
        pool: &PgPool,
        user_id: &str,
        display_name: Option<&str>,
        avatar_url: Option<&str>,
    ) -> Result<Option<UserRow>, sqlx::Error> {
        sqlx::query_as::<_, UserRow>(
            "update users set \
                 display_name = coalesce($2, display_name), \
                 avatar_url = coalesce($3, avatar_url), \
                 updated_at = now() \
             where id = $1 \
             returning id, display_name, avatar_url, plan_tier, created_at, updated_at",
        )
        .bind(user_id)
        .bind(display_name)
        .bind(avatar_url)
        .fetch_optional(pool)
        .await
    }

    /// 套餐等级。本批没有 HTTP 入口；订阅 webhook / 运维脚本用它。
    pub async fn set_plan_tier(
        pool: &PgPool,
        user_id: &str,
        plan_tier: i32,
    ) -> Result<Option<UserRow>, sqlx::Error> {
        sqlx::query_as::<_, UserRow>(
            "update users set plan_tier = $2, updated_at = now() \
             where id = $1 \
             returning id, display_name, avatar_url, plan_tier, created_at, updated_at",
        )
        .bind(user_id)
        .bind(plan_tier)
        .fetch_optional(pool)
        .await
    }
}

/// 偏好就是一个 JSON 对象：服务端不解释键，只保证按用户隔离。
#[derive(Debug, Clone, Default)]
pub struct PreferencesRepo;

impl PreferencesRepo {
    pub async fn get(pool: &PgPool, user_id: &str) -> Result<Option<Value>, sqlx::Error> {
        sqlx::query_scalar::<_, Value>("select payload from user_preferences where user_id = $1")
            .bind(user_id)
            .fetch_optional(pool)
            .await
    }

    /// 整对象替换（PUT 语义）；`updated_at` 每次写都刷新。
    pub async fn put(pool: &PgPool, user_id: &str, payload: &Value) -> Result<(), sqlx::Error> {
        sqlx::query(
            "insert into user_preferences (user_id, payload) values ($1, $2) \
             on conflict (user_id) do update \
             set payload = excluded.payload, updated_at = now()",
        )
        .bind(user_id)
        .bind(payload)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// 合并写入并返回全量。`for update` 让同一用户的并发写串行：
    /// `PUT` 是部分 patch，后到的写入必须看到前一个的结果。
    pub async fn merge(pool: &PgPool, user_id: &str, patch: &Value) -> Result<Value, sqlx::Error> {
        let mut tx = pool.begin().await?;
        let existing: Option<Value> = sqlx::query_scalar(
            "select payload from user_preferences where user_id = $1 for update",
        )
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
        let merged = crate::repo::users::merge_payload(
            &existing.unwrap_or_else(|| Value::Object(serde_json::Map::new())),
            patch,
        );
        sqlx::query(
            "insert into user_preferences (user_id, payload) values ($1, $2) \
             on conflict (user_id) do update \
             set payload = excluded.payload, updated_at = now()",
        )
        .bind(user_id)
        .bind(&merged)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(merged)
    }
}

/// 合并一份偏好 patch（PG 与内存实现共用，语义只有一份）。
///
/// - `null` 删除该键；
/// - `model_preference` 递归合并（`profiles` 按模型名分桶）；
/// - 其余对象浅合并一层（`other_preference` 的兄弟键保留，内部 `dashboard` 整体替换）；
/// - 非对象值直接替换。
#[must_use]
pub fn merge_payload(existing: &Value, patch: &Value) -> Value {
    fn shallow(
        base: &serde_json::Map<String, Value>,
        patch: &serde_json::Map<String, Value>,
    ) -> serde_json::Map<String, Value> {
        let mut merged = base.clone();
        for (key, value) in patch {
            if value.is_null() {
                merged.remove(key);
            } else {
                merged.insert(key.clone(), value.clone());
            }
        }
        merged
    }
    fn deep(
        base: &serde_json::Map<String, Value>,
        patch: &serde_json::Map<String, Value>,
    ) -> serde_json::Map<String, Value> {
        let mut merged = base.clone();
        for (key, value) in patch {
            if value.is_null() {
                merged.remove(key);
            } else if let (Some(Value::Object(base_child)), Value::Object(patch_child)) =
                (merged.get(key), value)
            {
                merged.insert(key.clone(), Value::Object(deep(base_child, patch_child)));
            } else {
                merged.insert(key.clone(), value.clone());
            }
        }
        merged
    }
    let (Value::Object(base), Value::Object(patch_map)) = (existing, patch) else {
        return patch.clone();
    };
    let mut merged = base.clone();
    for (key, value) in patch_map {
        if value.is_null() {
            merged.remove(key);
        } else if let (Some(Value::Object(base_child)), Value::Object(patch_child)) =
            (merged.get(key), value)
        {
            let child = if key == "model_preference" {
                deep(base_child, patch_child)
            } else {
                shallow(base_child, patch_child)
            };
            merged.insert(key.clone(), Value::Object(child));
        } else {
            merged.insert(key.clone(), value.clone());
        }
    }
    Value::Object(merged)
}

#[cfg(test)]
mod preference_merge_tests {
    use serde_json::json;

    use super::merge_payload;

    /// 顶层浅合并：保存一个设置不能冲掉别的列。
    #[test]
    fn top_level_patch_preserves_siblings() {
        let existing = json!({"theme": "dark", "other_preference": {"onboarding": {"v": 1}}});
        let merged = merge_payload(&existing, &json!({"locale": "zh-CN"}));
        assert_eq!(merged["theme"], "dark");
        assert_eq!(merged["locale"], "zh-CN");
        assert_eq!(merged["other_preference"]["onboarding"]["v"], 1);
    }

    /// `other_preference` 浅合并一层：兄弟键保留，`dashboard` 整体替换。
    #[test]
    fn other_preference_is_shallow_but_keeps_siblings() {
        let existing = json!({
            "other_preference": {
                "onboarding": {"v": 1},
                "auto_approve_handoffs": true,
                "dashboard": {"widgets": ["a"], "layouts": {}},
            }
        });
        let merged = merge_payload(
            &existing,
            &json!({"other_preference": {"dashboard": {"widgets": ["b"]}}}),
        );
        assert_eq!(merged["other_preference"]["auto_approve_handoffs"], true);
        assert_eq!(merged["other_preference"]["onboarding"]["v"], 1);
        // dashboard 值整体替换（前端注释里的 "replaces the dashboard key wholesale"）。
        assert_eq!(
            merged["other_preference"]["dashboard"],
            json!({"widgets": ["b"]})
        );
    }

    /// `model_preference` 递归合并：改一个模型不能冲掉同列其他模型的 profile。
    #[test]
    fn model_preference_merges_recursively() {
        let existing = json!({"model_preference": {"profiles": {"a": {"t": 1}, "b": {"t": 2}}}});
        let merged = merge_payload(
            &existing,
            &json!({"model_preference": {"profiles": {"b": {"t": 9}}}}),
        );
        assert_eq!(merged["model_preference"]["profiles"]["a"]["t"], 1);
        assert_eq!(merged["model_preference"]["profiles"]["b"]["t"], 9);
    }

    /// `null` 删键（任意深度，只要出现在 patch 里）。
    #[test]
    fn null_deletes_a_key() {
        let existing = json!({"theme": "dark", "other_preference": {"dashboard": {"x": 1}}});
        let merged = merge_payload(
            &existing,
            &json!({"theme": null, "other_preference": {"dashboard": null}}),
        );
        assert!(merged.get("theme").is_none());
        assert!(merged["other_preference"].get("dashboard").is_none());
    }
}

/// BYOK 密钥：只读回指纹，没有"取明文"的查询。
#[derive(Debug, Clone, Default)]
pub struct ApiKeyRepo;

impl ApiKeyRepo {
    pub async fn list(pool: &PgPool, user_id: &str) -> Result<Vec<ApiKeyRow>, sqlx::Error> {
        sqlx::query_as::<_, ApiKeyRow>(
            "select provider, fingerprint, created_at \
             from user_api_keys where user_id = $1 order by provider",
        )
        .bind(user_id)
        .fetch_all(pool)
        .await
    }

    pub async fn put(
        pool: &PgPool,
        user_id: &str,
        provider: &str,
        ciphertext: &[u8],
        fingerprint: &str,
    ) -> Result<ApiKeyRow, sqlx::Error> {
        sqlx::query_as::<_, ApiKeyRow>(
            "insert into user_api_keys (user_id, provider, ciphertext, fingerprint) \
             values ($1, $2, $3, $4) \
             on conflict (user_id, provider) do update \
             set ciphertext = excluded.ciphertext, fingerprint = excluded.fingerprint \
             returning provider, fingerprint, created_at",
        )
        .bind(user_id)
        .bind(provider)
        .bind(ciphertext)
        .bind(fingerprint)
        .fetch_one(pool)
        .await
    }

    /// `true` = 真删掉了一行；`false` = 本来就没有。
    pub async fn delete(pool: &PgPool, user_id: &str, provider: &str) -> Result<bool, sqlx::Error> {
        let affected =
            sqlx::query("delete from user_api_keys where user_id = $1 and provider = $2")
                .bind(user_id)
                .bind(provider)
                .execute(pool)
                .await?
                .rows_affected();
        Ok(affected > 0)
    }
}

/// 交易权限。**独立于偏好**：agent 能写偏好，但不能改这条。
#[derive(Debug, Clone, Default)]
pub struct TradingPermissionRepo;

impl TradingPermissionRepo {
    pub async fn get(
        pool: &PgPool,
        user_id: &str,
    ) -> Result<Option<TradingPermissionRow>, sqlx::Error> {
        sqlx::query_as::<_, TradingPermissionRow>(
            "select level, updated_at from user_trading_permission where user_id = $1",
        )
        .bind(user_id)
        .fetch_optional(pool)
        .await
    }

    pub async fn put(
        pool: &PgPool,
        user_id: &str,
        level: &str,
    ) -> Result<TradingPermissionRow, sqlx::Error> {
        sqlx::query_as::<_, TradingPermissionRow>(
            "insert into user_trading_permission (user_id, level) values ($1, $2) \
             on conflict (user_id) do update \
             set level = excluded.level, updated_at = now() \
             returning level, updated_at",
        )
        .bind(user_id)
        .bind(level)
        .fetch_one(pool)
        .await
    }
}
