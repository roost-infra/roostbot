//! Console 兼容接口的线上类型（与 Go 实现的 JSON tag 逐字段对齐）。
//!
//! 端点与类型：
//!
//! - `POST /api/auth/validate` → [`ValidateRequest`] / [`ValidateResponse`]；
//! - `GET /api/auth/billing/leases/capability` → [`LeaseCapability`]；
//! - `POST /api/auth/billing/leases/acquire` → [`LeaseRequest`] / [`LeaseVerdict`]；
//! - `POST /api/auth/billing/leases/release` → [`ReleaseRequest`] / [`ReleaseOutcome`]；
//! - `POST /internal/v1/orgs/resolve-user` → [`Org`]。
//!
//! 响应类型全部对缺失字段宽容（`#[serde(default)]`），因为 Console 的兼容层
//! 在不同版本会省略字段；但 `LeaseVerdict::granted` 是例外——答非所问的 200
//! 不能被读成“拒绝”，所以它必须显式存在。
//!
//! 金额字段都是 `f64` / `i64`；调用方在发请求前要保证有限、非负（客户端会校验）。

use serde::{Deserialize, Serialize};

/// 单个模型的聚合用量（release 的 `model_usage[]`，Console 按 price_book 计价）。
///
/// 这是 #229 记录、release 上报的权威形状：逐模型的 token 数，不是聚合值。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsage {
    /// 模型名（Console price_book 的拼写，例如 `claude-sonnet-5.5`）。
    pub model: String,
    /// 输入 token。
    #[serde(default)]
    pub input: i64,
    /// 输出 token。
    #[serde(default)]
    pub output: i64,
    /// 缓存命中读 token（从输入里拆出来，不重复计）。
    #[serde(default)]
    pub cache_read: i64,
    /// 缓存写 token。
    #[serde(default)]
    pub cache_write: i64,
    /// 调用次数；Console 对 0 会补成 1。
    #[serde(default)]
    pub calls: i64,
}

impl ModelUsage {
    /// 用一个模型名创建全零用量。
    #[must_use]
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            input: 0,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            calls: 0,
        }
    }
}

/// `POST /api/auth/validate` 的请求体。
///
/// 用户 ID 走 `X-User-Id` 头（见 [`crate::ConsoleClient::validate`]），不进 body。
#[derive(Debug, Clone, Default, Serialize)]
pub struct ValidateRequest {
    /// 要检查的额度类型，例如 `chat` / `workspace` / `computer_count`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_quota: Option<String>,
    /// 本回合是否用用户自己的 key（BYOK 不计平台额度）。
    #[serde(default, skip_serializing_if = "is_false")]
    pub byok: bool,
    /// 调用面（可选的 Console 观测维度）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
}

impl ValidateRequest {
    /// 回合前门禁的常用形态：`check_quota = "chat"`。
    #[must_use]
    pub fn chat() -> Self {
        Self {
            check_quota: Some("chat".to_owned()),
            ..Self::default()
        }
    }

    /// 设置 `check_quota`。
    #[must_use]
    pub fn with_check_quota(mut self, quota: impl Into<String>) -> Self {
        self.check_quota = Some(quota.into());
        self
    }

    /// 设置 BYOK。
    #[must_use]
    pub fn with_byok(mut self, byok: bool) -> Self {
        self.byok = byok;
        self
    }

    /// 设置调用面。
    #[must_use]
    pub fn with_surface(mut self, surface: impl Into<String>) -> Self {
        self.surface = Some(surface.into());
        self
    }
}

/// `POST /api/auth/validate` 的响应。
///
/// Console 对“没额度”的答案是 **200 + `quota.allowed = false`**，不是 429；
/// 429 由产品侧决定（#192 的 admission 语义）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ValidateResponse {
    /// 套餐等级；`-1` 表示 Console 明确回答“没有该产品权限”。
    pub access_tier: i64,
    /// 套餐展示名。
    pub plan_display_name: String,
    /// 能力 scope（例如 `workspace:always_on`）。
    pub scopes: Vec<String>,
    /// 额度判定。
    pub quota: Quota,
}

/// 额度判定（validate 的 `quota` 字段）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Quota {
    /// 是否放行。**这是 Console 的判定，不是 HTTP 状态码。**
    pub allowed: bool,
    /// 限制类型，例如 `credit_limit` / `workspace_limit` / `product_cap`。
    pub limit_type: Option<String>,
    /// 本月已用积分。
    pub used_credits: Option<f64>,
    /// 积分上限。
    pub credit_limit: Option<f64>,
    /// 剩余可用积分。
    pub remaining_credits: Option<f64>,
    /// 已冻结积分。
    pub reserved_credits: Option<f64>,
    /// 给用户看的说明（原样转发，不自己编文案）。
    pub message: Option<String>,
    /// 规格类额度的已用容量（`spec_*` 时出现）。
    pub capacity_used: Option<i64>,
    /// 规格类额度的容量上限（`-1` 表示不限）。
    pub capacity_limit: Option<i64>,
    /// 建议退避秒数（兼容旧 quota-service 的字段）。
    pub retry_after: Option<u64>,
}

/// `GET /api/auth/billing/leases/capability` 的响应（部署级能力探针）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LeaseCapability {
    /// 租约是否启用。
    pub enabled: bool,
    /// 租约 TTL（秒）。
    pub lease_ttl_seconds: u64,
    /// 允许的倍率下限。
    pub rate_multiplier_min: f64,
    /// 允许的倍率上限。
    pub rate_multiplier_max: f64,
}

/// `POST /api/auth/billing/leases/acquire` 的请求体。
#[derive(Debug, Clone, Serialize)]
pub struct LeaseRequest {
    /// 用户 ID。
    pub user_id: String,
    /// 可计费 run 的唯一引用。
    pub run_ref: String,
    /// 已花费积分（advisory，Console 用来估算 ceiling）。
    pub spent_credits: f64,
    /// 模型倍率提示（advisory，`None` 时不发）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_multiplier: Option<f64>,
    /// BYOK 回合（`true` 时发）。
    #[serde(default, skip_serializing_if = "is_false")]
    pub byok: bool,
}

impl LeaseRequest {
    /// 新建请求（`spent_credits = 0`、无倍率提示）。
    #[must_use]
    pub fn new(user_id: impl Into<String>, run_ref: impl Into<String>) -> Self {
        Self {
            user_id: user_id.into(),
            run_ref: run_ref.into(),
            spent_credits: 0.0,
            rate_multiplier: None,
            byok: false,
        }
    }

    /// 设置已花费积分。
    #[must_use]
    pub fn with_spent_credits(mut self, credits: f64) -> Self {
        self.spent_credits = credits;
        self
    }

    /// 设置模型倍率提示。
    #[must_use]
    pub fn with_rate_multiplier(mut self, multiplier: f64) -> Self {
        self.rate_multiplier = Some(multiplier);
        self
    }

    /// 设置 BYOK。
    #[must_use]
    pub fn with_byok(mut self, byok: bool) -> Self {
        self.byok = byok;
        self
    }
}

/// `POST /api/auth/billing/leases/acquire` 的响应。
///
/// 与 validate 一样，Console 用 **200 + `granted = false`** 表示额度不足；
/// `quota` 里带原因。`granted` 必须显式存在，缺失视为非法响应。
#[derive(Debug, Clone, Deserialize)]
pub struct LeaseVerdict {
    /// 是否授予租约。
    pub granted: bool,
    /// 冻结的积分上限（`granted = false` 时为 0）。
    #[serde(default)]
    pub ceiling_credits: f64,
    /// 租约剩余秒数（相对时间，避免两端时钟偏差）。
    #[serde(default)]
    pub expires_in_seconds: Option<u64>,
    /// 租约代数（release 用它围栏）。
    #[serde(default)]
    pub generation: Option<i64>,
    /// 拒绝原因。
    #[serde(default)]
    pub quota: Option<Quota>,
}

/// `POST /api/auth/billing/leases/release` 的请求体。
///
/// 金额字段都是可选的：有逐模型用量时 `model_usage` 是权威；
/// `spent_usd` / `spent_credits` 是过渡期兜底；`surcharge_minor` 是非 token
/// 平台花费（工具 / 基础设施），单位是 minor（1000 minor = 1 credit）。
#[derive(Debug, Clone, Serialize)]
pub struct ReleaseRequest {
    /// 用户 ID。
    pub user_id: String,
    /// 可计费 run 的唯一引用。
    pub run_ref: String,
    /// acquire 返回的租约代数；带上才能围栏住已重入的 lane。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<i64>,
    /// BYOK 回合（`true` 时发）。
    #[serde(default, skip_serializing_if = "is_false")]
    pub byok: bool,
    /// 逐模型用量（空时不发）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_usage: Vec<ModelUsage>,
    /// 过渡期 USD 估算（仅比对用）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spent_usd: Option<f64>,
    /// 旧 quota-service 的积分口径（Console 忽略）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spent_credits: Option<f64>,
    /// 非 token 平台花费，单位 minor。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub surcharge_minor: Option<i64>,
}

impl ReleaseRequest {
    /// 新建请求（只带 user / run 两个必填字段）。
    #[must_use]
    pub fn new(user_id: impl Into<String>, run_ref: impl Into<String>) -> Self {
        Self {
            user_id: user_id.into(),
            run_ref: run_ref.into(),
            generation: None,
            byok: false,
            model_usage: Vec::new(),
            spent_usd: None,
            spent_credits: None,
            surcharge_minor: None,
        }
    }

    /// 设置租约代数。
    #[must_use]
    pub fn with_generation(mut self, generation: i64) -> Self {
        self.generation = Some(generation);
        self
    }

    /// 设置 BYOK。
    #[must_use]
    pub fn with_byok(mut self, byok: bool) -> Self {
        self.byok = byok;
        self
    }

    /// 追加逐模型用量。
    #[must_use]
    pub fn with_model_usage(mut self, usage: impl IntoIterator<Item = ModelUsage>) -> Self {
        self.model_usage.extend(usage);
        self
    }

    /// 设置过渡期 USD 估算。
    #[must_use]
    pub fn with_spent_usd(mut self, spent_usd: f64) -> Self {
        self.spent_usd = Some(spent_usd);
        self
    }

    /// 设置旧积分口径。
    #[must_use]
    pub fn with_spent_credits(mut self, credits: f64) -> Self {
        self.spent_credits = Some(credits);
        self
    }

    /// 设置非 token 平台花费（minor）。
    #[must_use]
    pub fn with_surcharge_minor(mut self, minor: i64) -> Self {
        self.surcharge_minor = Some(minor);
        self
    }
}

/// `POST /api/auth/billing/leases/release` 的响应。
///
/// 没有 spend 的 release 只回 `{"released":true}`；有结算时多出
/// `settled` / `charged_credits` / `price_version` 等字段。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ReleaseOutcome {
    /// 租约已释放（即使已结算，重复 release 也回 true）。
    pub released: bool,
    /// 本次是否真的结算。
    pub settled: bool,
    /// Console 实际扣的积分。
    pub charged_credits: Option<i64>,
    /// 结算金额（minor）。
    pub amount_minor: Option<i64>,
    /// price book 版本。
    pub price_version: Option<String>,
    /// settings 版本。
    pub settings_version: Option<String>,
    /// 是否退回了 `spent_usd` 兜底计价。
    pub fallback: bool,
    /// 余额不足时 Console 记下的欠款明细。
    pub debts: Vec<Debt>,
}

/// Console 返回的欠款明细（`debts[]`）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Debt {
    /// 欠款记录 ID。
    pub id: Option<String>,
    /// 组织 ID。
    pub org_id: Option<String>,
    /// 产品。
    pub product: Option<String>,
    /// run 引用。
    pub run_ref: Option<String>,
    /// 欠款积分。
    pub amount_credits: i64,
    /// 原因。
    pub reason: String,
    /// 状态。
    pub status: Option<String>,
    /// 创建时间（RFC3339 字符串，避免为它引入 chrono 依赖）。
    pub created_at: Option<String>,
}

/// `POST /internal/v1/orgs/resolve-user` 的响应。
#[derive(Debug, Clone, Deserialize)]
pub struct Org {
    /// 组织 ID（计费维度）。
    pub id: String,
    /// 组织名。
    #[serde(default)]
    pub name: String,
    /// 组织 slug。
    #[serde(default)]
    pub slug: String,
    /// 套餐 code。
    #[serde(default)]
    pub plan_code: String,
    /// 该用户在组织里的角色。
    #[serde(default)]
    pub role: String,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde skip_serializing_if 要 `&bool`
fn is_false(value: &bool) -> bool {
    !*value
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-12,
            "期望 {expected}，实际 {actual}"
        );
    }

    #[test]
    fn model_usage_serializes_console_field_names() {
        let usage = ModelUsage {
            model: "claude-sonnet-5.5".to_owned(),
            input: 150_000,
            output: 2_000,
            cache_read: 10,
            cache_write: 20,
            calls: 3,
        };
        assert_eq!(
            serde_json::to_value(&usage).unwrap(),
            json!({
                "model": "claude-sonnet-5.5",
                "input": 150_000,
                "output": 2_000,
                "cache_read": 10,
                "cache_write": 20,
                "calls": 3,
            })
        );
    }

    #[test]
    fn validate_request_omits_unset_fields() {
        assert_eq!(
            serde_json::to_value(ValidateRequest::default()).unwrap(),
            json!({})
        );
        assert_eq!(
            serde_json::to_value(ValidateRequest::chat().with_byok(true)).unwrap(),
            json!({ "check_quota": "chat", "byok": true })
        );
    }

    #[test]
    fn lease_request_serializes_required_fields() {
        assert_eq!(
            serde_json::to_value(LeaseRequest::new("u1", "run-1")).unwrap(),
            json!({ "user_id": "u1", "run_ref": "run-1", "spent_credits": 0.0 })
        );
        assert_eq!(
            serde_json::to_value(
                LeaseRequest::new("u1", "run-1")
                    .with_spent_credits(12.5)
                    .with_rate_multiplier(1.1)
                    .with_byok(true)
            )
            .unwrap(),
            json!({
                "user_id": "u1",
                "run_ref": "run-1",
                "spent_credits": 12.5,
                "rate_multiplier": 1.1,
                "byok": true,
            })
        );
    }

    #[test]
    fn release_request_serializes_the_console_payload() {
        let request = ReleaseRequest::new("u1", "run-1")
            .with_generation(3)
            .with_byok(true)
            .with_model_usage([ModelUsage {
                model: "claude-sonnet-5.5".to_owned(),
                input: 150_000,
                output: 2_000,
                cache_read: 0,
                cache_write: 0,
                calls: 3,
            }])
            .with_spent_usd(0.012_3)
            .with_spent_credits(9.0)
            .with_surcharge_minor(250);
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            json!({
                "user_id": "u1",
                "run_ref": "run-1",
                "generation": 3,
                "byok": true,
                "model_usage": [{
                    "model": "claude-sonnet-5.5",
                    "input": 150_000,
                    "output": 2_000,
                    "cache_read": 0,
                    "cache_write": 0,
                    "calls": 3,
                }],
                "spent_usd": 0.012_3,
                "spent_credits": 9.0,
                "surcharge_minor": 250,
            })
        );
        assert_eq!(
            serde_json::to_value(ReleaseRequest::new("u1", "run-1")).unwrap(),
            json!({ "user_id": "u1", "run_ref": "run-1" })
        );
    }

    #[test]
    fn validate_response_parses_the_compat_body() {
        let body = br#"{
            "access_tier": 2,
            "plan_display_name": "pro",
            "scopes": ["workspace:always_on"],
            "quota": {
                "allowed": true,
                "limit_type": "credit_limit",
                "used_credits": 120,
                "credit_limit": 1000,
                "remaining_credits": 880,
                "reserved_credits": 0,
                "message": "ok"
            }
        }"#;
        let response: ValidateResponse = serde_json::from_slice(body).unwrap();
        assert_eq!(response.access_tier, 2);
        assert_eq!(response.plan_display_name, "pro");
        assert_eq!(response.scopes, ["workspace:always_on"]);
        assert!(response.quota.allowed);
        assert_eq!(response.quota.limit_type.as_deref(), Some("credit_limit"));
        assert_close(response.quota.remaining_credits.expect("剩余额度"), 880.0);
    }

    #[test]
    fn validate_response_tolerates_the_no_product_answer() {
        let body = br#"{
            "access_tier": -1,
            "plan_display_name": "",
            "scopes": [],
            "quota": {"allowed": false, "limit_type": "plan", "message": "no product"}
        }"#;
        let response: ValidateResponse = serde_json::from_slice(body).unwrap();
        assert_eq!(response.access_tier, -1);
        assert!(!response.quota.allowed);
    }

    #[test]
    fn lease_verdict_parses_grant_and_denial() {
        let granted: LeaseVerdict = serde_json::from_slice(
            br#"{"granted":true,"ceiling_credits":200,"expires_in_seconds":300,"generation":1,"quota":{"allowed":true}}"#,
        )
        .unwrap();
        assert!(granted.granted);
        assert_close(granted.ceiling_credits, 200.0);
        assert_eq!(granted.expires_in_seconds, Some(300));
        assert_eq!(granted.generation, Some(1));

        let denied: LeaseVerdict = serde_json::from_slice(
            br#"{"granted":false,"quota":{"allowed":false,"message":"insufficient"}}"#,
        )
        .unwrap();
        assert!(!denied.granted);
        assert_eq!(
            denied.quota.unwrap().message.as_deref(),
            Some("insufficient")
        );

        assert!(serde_json::from_slice::<LeaseVerdict>(br#"{"quota":{}}"#).is_err());
    }

    #[test]
    fn release_outcome_parses_full_and_minimal_shapes() {
        let full: ReleaseOutcome = serde_json::from_slice(
            br#"{
                "released": true, "settled": true, "charged_credits": 42,
                "amount_minor": 42000, "price_version": "v2", "settings_version": "s1",
                "fallback": false,
                "debts": [{"amount_credits": 5, "reason": "top-up"}]
            }"#,
        )
        .unwrap();
        assert!(full.released && full.settled);
        assert_eq!(full.charged_credits, Some(42));
        assert_eq!(full.debts.len(), 1);
        assert_eq!(full.debts[0].amount_credits, 5);
        assert_eq!(full.debts[0].reason, "top-up");

        let minimal: ReleaseOutcome = serde_json::from_slice(br#"{"released":true}"#).unwrap();
        assert!(minimal.released);
        assert!(!minimal.settled);
        assert_eq!(minimal.charged_credits, None);
        assert!(minimal.debts.is_empty());
    }

    #[test]
    fn lease_capability_parses_the_probe_answer() {
        let capability: LeaseCapability = serde_json::from_slice(
            br#"{"enabled":true,"lease_ttl_seconds":300,"rate_multiplier_min":0.1,"rate_multiplier_max":100.0}"#,
        )
        .unwrap();
        assert!(capability.enabled);
        assert_eq!(capability.lease_ttl_seconds, 300);
        assert_close(capability.rate_multiplier_min, 0.1);
        assert_close(capability.rate_multiplier_max, 100.0);
    }

    #[test]
    fn org_parses_the_resolve_user_answer() {
        let org: Org = serde_json::from_slice(
            br#"{"id":"org-1","name":"Personal","slug":"personal","plan_code":"pro","role":"owner"}"#,
        )
        .unwrap();
        assert_eq!(org.id, "org-1");
        assert_eq!(org.plan_code, "pro");
        assert_eq!(org.role, "owner");
    }
}
