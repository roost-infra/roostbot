//! 电脑模块的错误：机器可读码的形状由本模块拥有（契约 §4）。
//!
//! 错误体统一 `{"detail": {...}}`；404 **不区分**"不存在"与"不是你的"。
//! 新增的码（`invalid_request` / `pairing_not_found` / `provider_ref_taken` /
//! `store_unavailable`）只用于契约 §4 没覆盖的输入校验与存储故障，不改变已列码的语义。

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use roostbot_core::WorkspaceId;
use serde_json::{Value, json};

use crate::error::ApiError;

/// 电脑 / SSH 接口可能产生的错误。
#[derive(Debug)]
pub enum ComputerError {
    /// 404 `computer_not_found`（不存在与不属于当前用户同形）。
    NotFound,
    /// 400 `invalid_kind`：kind 不在本部署可用列表里。
    InvalidKind(String),
    /// 400 `invalid_tier`：该 kind 不支持这个档位。
    InvalidTier {
        tier: String,
        kind: String,
        supported: Vec<&'static str>,
    },
    /// 400 `invalid_ssh_spec`：ssh 字段与 kind 不匹配 / 缺字段。
    InvalidSshSpec(String),
    /// 409 `computer_name_taken`。
    NameTaken(String),
    /// 409 `primary_conflict`：主机器 CAS 输。
    PrimaryConflict,
    /// 409 `always_on_quota`。
    AlwaysOnQuota {
        limit: usize,
        used: usize,
        plan_tier: u32,
    },
    /// 409 `invalid_state`（带 `current`）。
    InvalidState {
        current: String,
        action: &'static str,
    },
    /// 409 `computer_has_workspaces`（带 `workspace_ids`）。
    HasWorkspaces(Vec<WorkspaceId>),
    /// 503 `insufficient_capacity`：高档位扩不出来，**不降级**（契约 §2.3）。
    InsufficientCapacity,
    /// 503 `provider_unavailable`。
    ProviderUnavailable { computer_id: Option<String> },
    /// 501 `desktop_unsupported`：路由在、能力按规格暂缓（契约 §3.3）。
    DesktopUnsupported,
    /// 501 `desktop_unavailable`：这个部署没有桌面运行时，或这台机器的 snapshot 没有桌面。
    ///
    /// 与 [`Self::DesktopUnsupported`] 的区别：那个是"功能还没做"，这个是
    /// "功能在、这台机器/这个部署没有桌面能力"。`reason` 写明缺什么
    /// （响应里同时放在 `message`，前端 `formatApiErrorDetail` 读的是它）。
    DesktopUnavailable { reason: String },
    /// 409 `desktop_control_busy`：这台机器已经有 control 会话，要先 takeover。
    DesktopControlBusy,
    /// 401 `desktop_ticket_invalid`：WS 握手里的 ticket 缺失 / 过期 / 不匹配。
    ///
    /// 单独一个码（而不是复用 `Unauthorized` 的字符串 detail），因为 WS 握手失败
    /// 时前端只能看到 HTTP 状态；诊断需要稳定 code。
    DesktopTicketInvalid,
    /// 409 `host_key_mismatch`：与首次信任的 host key 不一致。
    HostKeyMismatch {
        expected: Option<String>,
        actual: Option<String>,
    },
    /// 404 `pairing_not_found`。
    PairingNotFound,
    /// 409 `pairing_expired`。
    PairingExpired,
    /// 409 `provider_ref_taken`：供应商沙箱已绑定别的机器（唯一索引 23505）。
    ProviderRefTaken,
    /// 400 `invalid_request`：契约没单列错误码的输入校验。
    BadRequest(String),
    /// 409 `conflict`：并发唯一性冲突（没有更具体的码时）。
    Conflict(String),
    /// 503 `store_unavailable`：存储故障。
    StoreUnavailable(String),
    /// 跨模块错误（鉴权 / 数据库），沿用 [`ApiError`] 的统一出口。
    Api(ApiError),
}

impl ComputerError {
    /// 501，并带上前端能直接显示的原因。
    #[must_use]
    pub fn desktop_unavailable(reason: impl Into<String>) -> Self {
        Self::DesktopUnavailable {
            reason: reason.into(),
        }
    }

    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::NotFound | Self::PairingNotFound => StatusCode::NOT_FOUND,
            Self::DesktopTicketInvalid => StatusCode::UNAUTHORIZED,
            Self::InvalidKind(_)
            | Self::InvalidTier { .. }
            | Self::InvalidSshSpec(_)
            | Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::NameTaken(_)
            | Self::PrimaryConflict
            | Self::AlwaysOnQuota { .. }
            | Self::InvalidState { .. }
            | Self::HasWorkspaces(_)
            | Self::HostKeyMismatch { .. }
            | Self::PairingExpired
            | Self::ProviderRefTaken
            | Self::DesktopControlBusy
            | Self::Conflict(_) => StatusCode::CONFLICT,
            Self::InsufficientCapacity
            | Self::ProviderUnavailable { .. }
            | Self::StoreUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
            Self::DesktopUnsupported | Self::DesktopUnavailable { .. } => {
                StatusCode::NOT_IMPLEMENTED
            }
            Self::Api(err) => err.status(),
        }
    }

    #[must_use]
    pub fn detail_json(&self) -> Value {
        match self {
            Self::NotFound => json!({ "code": "computer_not_found" }),
            Self::DesktopTicketInvalid => json!({
                "code": "desktop_ticket_invalid",
                "hint": "用 POST .../desktop/session 的 ticket 作为 Sec-WebSocket-Protocol 的第二个值",
            }),
            Self::InvalidKind(kind) => json!({ "code": "invalid_kind", "kind": kind }),
            Self::InvalidTier {
                tier,
                kind,
                supported,
            } => json!({
                "code": "invalid_tier",
                "tier": tier,
                "kind": kind,
                "supported_tiers": supported,
            }),
            Self::InvalidSshSpec(reason) => {
                json!({ "code": "invalid_ssh_spec", "reason": reason })
            }
            Self::NameTaken(name) => json!({ "code": "computer_name_taken", "name": name }),
            Self::PrimaryConflict => json!({ "code": "primary_conflict" }),
            Self::AlwaysOnQuota {
                limit,
                used,
                plan_tier,
            } => json!({
                "code": "always_on_quota",
                "limit": limit,
                "used": used,
                "plan_tier": plan_tier,
            }),
            Self::InvalidState { current, action } => json!({
                "code": "invalid_state",
                "current": current,
                "action": action,
            }),
            Self::HasWorkspaces(workspace_ids) => json!({
                "code": "computer_has_workspaces",
                "workspace_ids": workspace_ids
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>(),
            }),
            Self::InsufficientCapacity => json!({ "code": "insufficient_capacity" }),
            Self::ProviderUnavailable { computer_id } => {
                let mut detail = json!({ "code": "provider_unavailable" });
                if let Some(computer_id) = computer_id {
                    detail["computer_id"] = json!(computer_id);
                }
                detail
            }
            Self::DesktopUnsupported => json!({
                "code": "desktop_unsupported",
                "hint": "浏览器画质档位还没实现；桌面会话 / 截图 / WS 帧流已可用（仍按本错误码隐藏浏览器入口）",
            }),
            Self::DesktopUnavailable { reason } => json!({
                "code": "desktop_unavailable",
                "reason": reason,
                "message": reason,
                "hint": reason,
            }),
            Self::DesktopControlBusy => json!({
                "code": "desktop_control_busy",
                "hint": "已经有一条 control 会话；接管请走 POST .../desktop/takeover",
            }),
            Self::HostKeyMismatch { expected, actual } => json!({
                "code": "host_key_mismatch",
                "expected_fingerprint": expected,
                "actual_fingerprint": actual,
            }),
            Self::PairingNotFound => json!({ "code": "pairing_not_found" }),
            Self::PairingExpired => json!({ "code": "pairing_expired" }),
            Self::ProviderRefTaken => json!({ "code": "provider_ref_taken" }),
            Self::Conflict(_) => json!({ "code": "conflict" }),
            Self::BadRequest(reason) => {
                json!({ "code": "invalid_request", "reason": reason })
            }
            Self::StoreUnavailable(_) => json!({ "code": "store_unavailable" }),
            Self::Api(err) => err.detail_json(),
        }
    }
}

impl std::fmt::Display for ComputerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.status(), self.detail_json())
    }
}

impl std::error::Error for ComputerError {}

impl IntoResponse for ComputerError {
    fn into_response(self) -> Response {
        match self {
            Self::Api(err) => err.into_response(),
            other => {
                let status = other.status();
                let detail = other.detail_json();
                if status.is_server_error() {
                    tracing::error!(status = %status, detail = %detail, "电脑请求失败");
                }
                (status, Json(json!({ "detail": detail }))).into_response()
            }
        }
    }
}

impl From<ApiError> for ComputerError {
    fn from(err: ApiError) -> Self {
        Self::Api(err)
    }
}

impl From<roostbot_store::StoreError> for ComputerError {
    fn from(err: roostbot_store::StoreError) -> Self {
        use roostbot_store::StoreError;
        match err {
            StoreError::Conflict(message) => Self::Conflict(message),
            StoreError::Unavailable(message) => {
                tracing::error!(error = %message, "桌面会话存储不可用");
                Self::StoreUnavailable(message)
            }
            // 桌面会话的存储不会产生这些变体；保底翻成存储故障（503），
            // 不要用 404 掩盖掉一次真实的存储异常。
            other => Self::StoreUnavailable(other.to_string()),
        }
    }
}

impl From<roostbot_store::ComputerStoreError> for ComputerError {
    fn from(err: roostbot_store::ComputerStoreError) -> Self {
        use roostbot_store::ComputerStoreError;
        match err {
            // 契约：不区分"不存在"与"无权查看"，统一 404。
            ComputerStoreError::NotFound(_) => Self::NotFound,
            ComputerStoreError::NameTaken(name) => Self::NameTaken(name),
            ComputerStoreError::ProviderRefTaken { .. } => Self::ProviderRefTaken,
            ComputerStoreError::PrimaryConflict => Self::PrimaryConflict,
            ComputerStoreError::Conflict(message) => Self::Conflict(message),
            ComputerStoreError::Unavailable(message) => {
                tracing::error!(error = %message, "电脑存储不可用");
                Self::StoreUnavailable(message)
            }
        }
    }
}
