//! 用户中心（进阶）：持仓、自选股、线程事件流、头像、偏好重置。
//!
//! 17 条接口里的 15 条（`POST /users` 与 `POST /auth/sync` 在
//! [`crate::routes::users`]，它们是"身份自举"而不是"用户数据"）：
//!
//! - 头像：`POST /api/v1/users/me/avatar` + 稳定读取路径
//!   `GET /api/v1/users/{user_id}/avatar`（见下）；
//! - 偏好：`DELETE /api/v1/users/me/preferences` = **重置为默认值**；
//! - 持仓：4 条；
//! - 自选股：8 条；
//! - 变更流：`GET /api/v1/users/me/thread-events?after=&limit=`。
//!
//! # 三条不能妥协的语义
//!
//! 1. **持仓不做估值。** 这台机器上没有"带 `as_of` 的行情来源"（批次 8a 才接入），
//!    所以 `market_value` / `unrealized_pnl` 恒为 `null`。**绝不用 `cost_basis`
//!    冒充市价**：那样"市值"永远等于成本，数字看着合理，但每一个决策都建立在
//!    假数据上。前端拿到 `null` 应该显示"—"而不是 0。
//! 2. **自选股重复添加是幂等 200，不是 409。** 唯一性由
//!    `unique (watchlist_id, symbol)` 保证，重复添加返回已存在的那一行。
//! 3. **头像 URL 不含文件系统路径。** 落盘位置（`<data_dir>/avatars/<id>.<ext>`）
//!    只写进 `users.avatar_path`；对外只给 `/api/v1/users/{id}/avatar`。
//!    这样换机器、换 data_dir、做备份迁移都不会把部署路径泄露给客户端。
//!
//! 形状说明见 `docs/contracts/user-center.md`。

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::Method;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use base64::Engine as _;
use roostbot_core::hash::sha256_hex;
use roostbot_store::{
    HoldingPatch, HoldingRecord, NewHolding, NewPushDevice, PushDeviceRecord, ThreadEventRecord,
    UserCenterError, WatchlistItemRecord, WatchlistRecord,
};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::POST, "/api/v1/users/me/avatar", || {
        post(upload_avatar)
    }),
    // 契约外的"稳定读取路径"：`avatar_url` 指到这里，浏览器 `<img>` 直接能用
    // （不带 Authorization，所以这条**不要求** Bearer）。见模块注释第 3 条。
    route(Method::GET, "/api/v1/users/{user_id}/avatar", || {
        get(get_avatar)
    }),
    route(Method::DELETE, "/api/v1/users/me/preferences", || {
        delete(reset_preferences)
    }),
    // 推送设备（issue #325）：移动端 / 浏览器注册 token。响应只回指纹。
    route(Method::GET, "/api/v1/users/me/push-devices", || {
        get(list_push_devices)
    }),
    route(Method::POST, "/api/v1/users/me/push-devices", || {
        post(register_push_device)
    }),
    route(
        Method::DELETE,
        "/api/v1/users/me/push-devices/{device_id}",
        || delete(delete_push_device),
    ),
    route(Method::GET, "/api/v1/users/me/portfolio", || {
        get(list_portfolio)
    }),
    route(Method::POST, "/api/v1/users/me/portfolio", || {
        post(create_holding)
    }),
    route(
        Method::PUT,
        "/api/v1/users/me/portfolio/{holding_id}",
        || put(update_holding),
    ),
    route(
        Method::DELETE,
        "/api/v1/users/me/portfolio/{holding_id}",
        || delete(delete_holding),
    ),
    route(Method::GET, "/api/v1/users/me/watchlists", || {
        get(list_watchlists)
    }),
    route(Method::POST, "/api/v1/users/me/watchlists", || {
        post(create_watchlist)
    }),
    route(
        Method::PUT,
        "/api/v1/users/me/watchlists/{watchlist_id}",
        || put(update_watchlist),
    ),
    route(
        Method::DELETE,
        "/api/v1/users/me/watchlists/{watchlist_id}",
        || delete(delete_watchlist),
    ),
    route(
        Method::GET,
        "/api/v1/users/me/watchlists/{watchlist_id}/items",
        || get(list_watchlist_items),
    ),
    route(
        Method::POST,
        "/api/v1/users/me/watchlists/{watchlist_id}/items",
        || post(add_watchlist_item),
    ),
    route(
        Method::PUT,
        "/api/v1/users/me/watchlists/{watchlist_id}/items/{item_id}",
        || put(update_watchlist_item),
    ),
    route(
        Method::DELETE,
        "/api/v1/users/me/watchlists/{watchlist_id}/items/{item_id}",
        || delete(delete_watchlist_item),
    ),
    route(Method::GET, "/api/v1/users/me/thread-events", || {
        get(list_thread_events)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

// ---------------------------------------------------------------- 常量

/// 头像解码后的上限：256 KiB。
///
/// 这是**解码后**的字节数，不是请求体大小；base64 膨胀 33% 后仍在 2 MiB 的
/// JSON 体上限内，所以不需要像文件上传那样单独放宽 `DefaultBodyLimit`。
const MAX_AVATAR_BYTES: usize = 256 * 1024;

/// 头像只接受这两种类型（`content_type` 与**文件头魔数**都要对得上）。
const AVATAR_PNG: (&str, &str) = ("image/png", "png");
const AVATAR_JPEG: (&str, &str) = ("image/jpeg", "jpg");

const MAX_SYMBOL_CHARS: usize = 32;
const MAX_WATCHLIST_NAME_CHARS: usize = 100;
const MAX_NOTE_CHARS: usize = 500;

/// 变更流默认 / 最大页大小。
const EVENTS_DEFAULT_LIMIT: usize = 50;
const EVENTS_MAX_LIMIT: usize = 200;

/// 逻辑 id：前端在没有选中具体自选时发 `default`（`watchlistItems.ts` 的
/// `listWatchlistItems`）。它**不是 UUID**：按用户的默认自选解析（列表第一条，
/// 即 `position`、`created_at` 最小的那条，与前端 `listWatchlists()[0]` 一致）。
const DEFAULT_WATCHLIST_ID: &str = "default";

/// 懒创建出来的默认自选的名字。只在用户第一次往 `default` 里加条目时出现。
const DEFAULT_WATCHLIST_NAME: &str = "Default";

/// 推送 token 的字符上限。FCM / APNs / Web Push 的 token 都远小于这个长度；
/// 上限只防"把一整个文件当 token 发进来"。
const MAX_PUSH_TOKEN_CHARS: usize = 4096;
const MAX_PUSH_PLATFORM_CHARS: usize = 32;
const MAX_PUSH_DEVICE_NAME_CHARS: usize = 128;
const MAX_PUSH_APP_VERSION_CHARS: usize = 64;

// ---------------------------------------------------------------- 错误映射

/// 存储错误 → 契约里的状态码 + `code`。
///
/// 越权与不存在同形（404）：不区分"没这条"与"不是你的"，避免探测别人的 id。
/// 存储不可用的真实原因只进日志，不出网（可能含 SQL / 连接串）。
pub(crate) fn map_store_error(err: UserCenterError) -> ApiError {
    match err {
        UserCenterError::HoldingNotFound => {
            ApiError::not_found_with(json!({ "code": "holding_not_found" }))
        }
        UserCenterError::HoldingExists { symbol } => {
            // 持仓重复是**真冲突**（与自选股的幂等不同）：两个 symbol 一样的仓位
            // 会让"我有多少股"变得没有唯一答案。
            ApiError::conflict_with(json!({
                "code": "holding_exists",
                "symbol": symbol,
            }))
        }
        UserCenterError::WatchlistNotFound => {
            ApiError::not_found_with(json!({ "code": "watchlist_not_found" }))
        }
        UserCenterError::ItemNotFound => {
            ApiError::not_found_with(json!({ "code": "watchlist_item_not_found" }))
        }
        UserCenterError::Unavailable(reason) => {
            tracing::error!(error = %reason, "用户中心存储不可用");
            ApiError::service_unavailable_with(json!({ "code": "user_center_store_unavailable" }))
        }
    }
}

// ---------------------------------------------------------------- 头像

#[derive(Debug, Deserialize)]
pub struct AvatarBody {
    /// 图片字节（标准 base64，带 `=` 填充）。
    pub content_base64: String,
    /// `image/png` 或 `image/jpeg`（允许带 `; charset=...` 参数）。
    pub content_type: String,
}

/// 头像是**用户自己的**公开资料：URL 可枚举（`user-<sub 前缀>`），但内容只是头像。
///
/// 不要求 Bearer 的原因：浏览器 `<img src>` 不会带 `Authorization` 头。
/// 取舍同 GitHub 的 `avatars.githubusercontent.com`。
#[derive(Debug, Deserialize, Default)]
pub struct AvatarPathQuery {
    /// 保留查询参数（前端可能带版本号做缓存穿透），服务端忽略。
    #[serde(default)]
    pub v: Option<String>,
}

/// `POST /api/v1/users/me/avatar`
///
/// 请求：`{content_base64, content_type}`。
/// 响应：`{avatar_url, content_type, size_bytes}`；`avatar_url` 是**相对 API 路径**
/// （`/api/v1/users/{id}/avatar`），不含宿主机目录。
pub async fn upload_avatar(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<AvatarBody>,
) -> Result<Json<Value>, ApiError> {
    let content_type = body
        .content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let extension = if content_type == AVATAR_PNG.0 {
        AVATAR_PNG.1
    } else if content_type == AVATAR_JPEG.0 {
        AVATAR_JPEG.1
    } else {
        return Err(ApiError::unsupported_media_type_with(json!({
            "code": "unsupported_media_type",
            "content_type": content_type,
            "accepted": [AVATAR_PNG.0, AVATAR_JPEG.0],
        })));
    };

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(body.content_base64.trim())
        .map_err(|err| {
            ApiError::bad_request_with(json!({
                "code": "invalid_base64",
                "reason": err.to_string(),
            }))
        })?;
    // 先判大小再判魔数：超限时"太大"比"格式不对"更有用（前端据此提示压缩）。
    if bytes.len() > MAX_AVATAR_BYTES {
        return Err(ApiError::payload_too_large_with(json!({
            "code": "avatar_too_large",
            "size_bytes": bytes.len(),
            "max_bytes": MAX_AVATAR_BYTES,
        })));
    }
    if !looks_like_image(&bytes, extension) {
        return Err(ApiError::unsupported_media_type_with(json!({
            "code": "unsupported_media_type",
            "reason": "内容与声明的 content_type 不匹配（不是 png/jpeg 文件头）",
        })));
    }

    let stem = avatar_stem(&principal.user_id);
    let file_name = format!("{stem}.{extension}");
    let dir = state.settings.data_dir.join("avatars");
    let path = dir.join(&file_name);
    write_atomic(&dir, &path, &bytes).map_err(|err| {
        tracing::error!(error = %err, "头像落盘失败");
        ApiError::Internal("头像保存失败".to_owned())
    })?;

    // 用户行必须先存在：`avatar_path` 是 users 的列，`avatar_url` 由 UserStore 写。
    state.stores.user.get_or_create(&principal.user_id).await?;
    let avatar_url = avatar_url(&principal.user_id);
    state
        .stores
        .user
        .update_profile(&principal.user_id, None, Some(&avatar_url))
        .await?;
    // 只存相对 data_dir 的路径：换机器 / 换 data_dir 都不会失效。
    let relative = format!("avatars/{file_name}");
    state
        .stores
        .user_center
        .set_avatar_path(&principal.user_id, &relative)
        .await
        .map_err(map_store_error)?;

    tracing::info!(
        user = %principal.user_id,
        size = bytes.len(),
        content_type = %content_type,
        "头像已更新"
    );
    Ok(Json(json!({
        "avatar_url": avatar_url,
        "content_type": content_type,
        "size_bytes": bytes.len(),
    })))
}

/// `GET /api/v1/users/{user_id}/avatar` —— 回图片字节。
///
/// 路径里只有用户 id，**没有文件系统信息**；字节位置从 `users.avatar_path` 查，
/// 且拼出来的路径必须落在 `<data_dir>/avatars` 之内（防一条被写坏的行读到任意文件）。
pub async fn get_avatar(
    State(state): State<AppState>,
    AxumPath(user_id): AxumPath<String>,
    Query(_query): Query<AvatarPathQuery>,
) -> Result<Response, ApiError> {
    let relative = state
        .stores
        .user_center
        .avatar_path(&user_id)
        .await
        .map_err(map_store_error)?
        .ok_or_else(|| ApiError::NotFound("头像不存在".to_owned()))?;
    let path = resolve_avatar_path(&state, &relative)
        .ok_or_else(|| ApiError::NotFound("头像不存在".to_owned()))?;
    let bytes = std::fs::read(&path).map_err(|err| {
        tracing::error!(error = %err, "头像读取失败");
        ApiError::Internal("头像读取失败".to_owned())
    })?;
    let content_type = avatar_content_type(&path);

    let mut response = bytes.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    // 换头像后同一条 URL 要立刻生效，所以让客户端每次都回源校验。
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    Ok(response)
}

/// 头像的稳定读取路径。**只有用户 id，没有 data_dir**。
fn avatar_url(user_id: &str) -> String {
    format!("/api/v1/users/{}/avatar", encode_path_segment(user_id))
}

/// 文件名主干：`Principal::user_id` 由客户端 token 派生，可能带 `/` / `..`。
///
/// 白名单化：只允许 `[A-Za-z0-9._-]`、长度 1..=64、不是 `.` / `..`。
/// 一旦需要清洗，就用 `sha256(user_id)` 前缀命名 —— 只做字符替换会让
/// `a/b` 与 `a_b` 撞到同一个文件（两个人共用一个头像，且互相覆盖）。
fn avatar_stem(user_id: &str) -> String {
    let safe = !user_id.is_empty()
        && user_id.len() <= 64
        && user_id != "."
        && user_id != ".."
        && user_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'));
    if safe {
        return user_id.to_owned();
    }
    let digest = sha256_hex(user_id.as_bytes());
    format!("u-{}", &digest[..32])
}

/// 文件头魔数：png 是 `\x89PNG\r\n\x1a\n`，jpeg 是 `\xff\xd8\xff`。
///
/// 只校验 `content_type` 等于把"用户上传的任意字节"当图片存下来 ——
/// 浏览器拿 `image/png` 渲染不了会退化成下载，而我们会一直存着一坨垃圾。
fn looks_like_image(bytes: &[u8], extension: &str) -> bool {
    match extension {
        "png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "jpg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        _ => false,
    }
}

fn avatar_content_type(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("png") => "image/png",
        _ => "image/jpeg",
    }
}

/// 原子落盘：先写同目录临时文件再 `rename`。
///
/// 直接覆盖会让并发读（浏览器正在取旧头像）读到半个文件；`rename` 在同一文件系统
/// 内是原子的。文件 ≤256 KiB，用同步 I/O 与 `artifacts::blobs` 保持一致。
fn write_atomic(
    dir: &std::path::Path,
    path: &std::path::Path,
    bytes: &[u8],
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{}.tmp", Uuid::now_v7()));
    std::fs::write(&tmp, bytes)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            Err(err)
        }
    }
}

/// 把 `users.avatar_path`（相对 data_dir）解析成绝对路径，并校验前缀。
///
/// 两道闸：词法上必须 `avatars/` 开头且不含 `..`；再 `canonicalize` 两边比前缀
/// （挡住符号链接逃逸）。与 `routes::files` 的路径校验同一条原则：
/// **先拒绝可疑形状，再拼路径，最后用真实路径复核**。
fn resolve_avatar_path(state: &AppState, relative: &str) -> Option<std::path::PathBuf> {
    if !relative.starts_with("avatars/") || relative.contains("..") {
        return None;
    }
    let root = std::fs::canonicalize(state.settings.data_dir.join("avatars")).ok()?;
    let candidate = std::fs::canonicalize(state.settings.data_dir.join(relative)).ok()?;
    candidate.starts_with(&root).then_some(candidate)
}

/// RFC 3986 路径段编码：unreserved 之外一律 `%XX`。
///
/// `user_id` 是 `user-<token 前 12 字节>`，token 由客户端给；直接拼进 URL 可能带
/// `/`、`?`、`#` 或非 ASCII，把一条请求变成另一条。
fn encode_path_segment(raw: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

// ---------------------------------------------------------------- 偏好

/// `DELETE /api/v1/users/me/preferences` —— **重置为默认值**，不是删行。
///
/// 默认值就是 `{}`：与 `GET` 对新用户返回的对象一致（客户端对缺失的键取默认）。
/// 之所以不删行：删行与"从没设置过"在数据库里无法区分，而之后加审计 / 回滚时
/// "这个用户重置过偏好"是有用的信息；何况 `PUT {}` 与删行的读结果完全相同。
pub async fn reset_preferences(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<StatusCode, ApiError> {
    state.stores.user.get_or_create(&principal.user_id).await?;
    state
        .stores
        .user
        .put_preferences(&principal.user_id, &json!({}))
        .await?;
    // 重置后三份 profile 文件与 prompt 计数也要回到空（issue #236）。
    crate::investing_profile::refresh_profile(&state, &principal.user_id).await;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------- 持仓

#[derive(Debug, Deserialize)]
pub struct CreateHoldingBody {
    pub symbol: String,
    pub shares: f64,
    #[serde(default)]
    pub cost_basis: Option<f64>,
    #[serde(default)]
    pub currency: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct UpdateHoldingBody {
    #[serde(default)]
    pub symbol: Option<String>,
    #[serde(default)]
    pub shares: Option<f64>,
    #[serde(default)]
    pub cost_basis: Option<f64>,
    #[serde(default)]
    pub currency: Option<String>,
}

/// 持仓回显。
///
/// `market_value` / `unrealized_pnl` / `price_as_of` 恒为 `null`：**没有行情来源**。
/// 批次 8a 的行情接口落地后，只有拿到带 `as_of` 的 mark price 才填这三个字段；
/// 在那之前拿 `cost_basis` 顶替会让"市值"永远等于成本 —— 那是错的，不是近似。
fn holding_json(holding: &HoldingRecord) -> Value {
    json!({
        "id": holding.id,
        "symbol": holding.symbol,
        "shares": holding.shares,
        "cost_basis": holding.cost_basis,
        "currency": holding.currency,
        // 无行情：null（前端显示 "—"），不是 0，也不是成本价。
        "market_value": Value::Null,
        "unrealized_pnl": Value::Null,
        // 价格时间戳：null 明确表示"这条持仓没有估值来源"。
        "price_as_of": Value::Null,
        "created_at": holding.created_at,
        "updated_at": holding.updated_at,
    })
}

fn normalize_symbol(raw: &str) -> Result<String, ApiError> {
    let symbol = raw.trim().to_ascii_uppercase();
    let valid = !symbol.is_empty()
        && symbol.len() <= MAX_SYMBOL_CHARS
        && symbol
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'));
    if !valid {
        return Err(ApiError::bad_request_with(json!({
            "code": "invalid_symbol",
            "hint": "symbol 是 1-32 位 ASCII 字母、数字、. - _（服务端规范化为大写）",
        })));
    }
    Ok(symbol)
}

fn normalize_shares(raw: f64) -> Result<f64, ApiError> {
    if !raw.is_finite() || raw <= 0.0 || raw > 1e12 {
        return Err(ApiError::bad_request_with(json!({
            "code": "invalid_shares",
            "hint": "shares 必须是 (0, 1e12] 的有限数",
        })));
    }
    Ok(raw)
}

fn normalize_cost_basis(raw: f64) -> Result<f64, ApiError> {
    if !(0.0..=1e12).contains(&raw) {
        return Err(ApiError::bad_request_with(json!({
            "code": "invalid_cost_basis",
            "hint": "cost_basis 必须是 [0, 1e12] 的有限数（每单位成本）",
        })));
    }
    Ok(raw)
}

fn normalize_currency(raw: &str) -> Result<String, ApiError> {
    let currency = raw.trim().to_ascii_uppercase();
    if currency.len() != 3 || !currency.chars().all(|ch| ch.is_ascii_alphabetic()) {
        return Err(ApiError::bad_request_with(json!({
            "code": "invalid_currency",
            "hint": "currency 是 3 位 ASCII 字母（如 USD / CNY）",
        })));
    }
    Ok(currency)
}

/// `GET /api/v1/users/me/portfolio`
pub async fn list_portfolio(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let holdings = state
        .stores
        .user_center
        .list_holdings(&principal.user_id)
        .await
        .map_err(map_store_error)?;
    let holdings: Vec<Value> = holdings.iter().map(holding_json).collect();
    Ok(Json(json!({ "holdings": holdings })))
}

/// `POST /api/v1/users/me/portfolio` —— 同一 symbol 重复创建 → 409 `holding_exists`。
pub async fn create_holding(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<CreateHoldingBody>,
) -> Result<Response, ApiError> {
    let symbol = normalize_symbol(&body.symbol)?;
    let shares = normalize_shares(body.shares)?;
    let cost_basis = normalize_cost_basis(body.cost_basis.unwrap_or(0.0))?;
    let currency = normalize_currency(body.currency.as_deref().unwrap_or("USD"))?;

    state.stores.user.get_or_create(&principal.user_id).await?;
    let holding = state
        .stores
        .user_center
        .create_holding(
            &principal.user_id,
            NewHolding {
                symbol,
                shares,
                cost_basis,
                currency,
            },
        )
        .await
        .map_err(map_store_error)?;
    crate::investing_profile::refresh_profile(&state, &principal.user_id).await;
    Ok(created(
        &format!("/api/v1/users/me/portfolio/{}", holding.id),
        holding_json(&holding),
    ))
}

/// `PUT /api/v1/users/me/portfolio/{holding_id}` —— 部分更新。
pub async fn update_holding(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(holding_id): AxumPath<String>,
    Json(body): Json<UpdateHoldingBody>,
) -> Result<Json<Value>, ApiError> {
    let patch = HoldingPatch {
        symbol: body.symbol.as_deref().map(normalize_symbol).transpose()?,
        shares: body.shares.map(normalize_shares).transpose()?,
        cost_basis: body.cost_basis.map(normalize_cost_basis).transpose()?,
        currency: body
            .currency
            .as_deref()
            .map(normalize_currency)
            .transpose()?,
    };
    let holding = state
        .stores
        .user_center
        .update_holding(&principal.user_id, &holding_id, patch)
        .await
        .map_err(map_store_error)?;
    crate::investing_profile::refresh_profile(&state, &principal.user_id).await;
    Ok(Json(holding_json(&holding)))
}

/// `DELETE /api/v1/users/me/portfolio/{holding_id}` —— 204；不存在或不是本人 → 404。
pub async fn delete_holding(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(holding_id): AxumPath<String>,
) -> Result<StatusCode, ApiError> {
    let deleted = state
        .stores
        .user_center
        .delete_holding(&principal.user_id, &holding_id)
        .await
        .map_err(map_store_error)?;
    // 删除失败 / 客户端重试（404）也刷新：上一次写的派生物可能停在删除前的
    // 旧快照，删除请求是它的修复时机（DB 仍是真相）。
    crate::investing_profile::refresh_profile(&state, &principal.user_id).await;
    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found_with(
            json!({ "code": "holding_not_found" }),
        ))
    }
}

// ---------------------------------------------------------------- 自选股

#[derive(Debug, Deserialize)]
pub struct CreateWatchlistBody {
    pub name: String,
    #[serde(default)]
    pub position: Option<i32>,
}

#[derive(Debug, Deserialize, Default)]
pub struct UpdateWatchlistBody {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub position: Option<i32>,
}

#[derive(Debug, Deserialize)]
pub struct AddItemBody {
    pub symbol: String,
    /// 前端 `AddWatchlistItemPayload` 用的键是 `notes`；`note` 是既有契约名。
    #[serde(default, alias = "notes")]
    pub note: Option<String>,
    #[serde(default)]
    pub position: Option<i32>,
}

#[derive(Debug, Deserialize, Default)]
pub struct UpdateItemBody {
    /// 省略 = 不改；`null` = 清空；字符串 = 写入。
    ///
    /// 必须走 [`double_option`]：`Option<Option<String>>` 的默认反序列化把
    /// `null` 与"字段缺失"都折成 `None`，那样**清空 note 就永远做不到**。
    /// `notes` 是前端 `UpdateWatchlistItemPayload` 的键。
    #[serde(default, alias = "notes", deserialize_with = "double_option")]
    pub note: Option<Option<String>>,
    #[serde(default)]
    pub position: Option<i32>,
}

/// "三层"反序列化：字段缺失 → `None`；`null` → `Some(None)`；值 → `Some(Some(v))`。
///
/// clippy 建议换成一个自定义 enum；但这里的三态只在这一条 DTO 上用一次，
/// `Option<Option<T>>` 就是"缺失 / 清空 / 写入"最直白的编码。
#[allow(clippy::option_option)]
fn double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn watchlist_json(watchlist: &WatchlistRecord) -> Value {
    json!({
        "id": watchlist.id,
        "name": watchlist.name,
        "position": watchlist.position,
        "created_at": watchlist.created_at,
    })
}

fn item_json(item: &WatchlistItemRecord) -> Value {
    json!({
        // 前端 `useWatchlistData` 按 `watchlist_item_id` 认行（删除也用它），
        // `id` 保留给既有契约消费方。两者是同一个值。
        "watchlist_item_id": item.id,
        "id": item.id,
        "watchlist_id": item.watchlist_id,
        "symbol": item.symbol,
        "position": item.position,
        "note": item.note,
        "created_at": item.created_at,
    })
}

fn normalize_watchlist_name(raw: &str) -> Result<String, ApiError> {
    let name = raw.trim();
    if name.is_empty() || name.chars().count() > MAX_WATCHLIST_NAME_CHARS {
        return Err(ApiError::bad_request_with(json!({
            "code": "invalid_watchlist_name",
            "hint": "name 不能为空，最多 100 个字符",
        })));
    }
    Ok(name.to_owned())
}

fn normalize_note(raw: Option<String>) -> Result<Option<String>, ApiError> {
    match raw {
        None => Ok(None),
        Some(note) => {
            let note = note.trim().to_owned();
            if note.chars().count() > MAX_NOTE_CHARS {
                return Err(ApiError::bad_request_with(json!({
                    "code": "invalid_note",
                    "hint": "note 最多 500 个字符",
                })));
            }
            Ok(Some(note))
        }
    }
}

/// 把路径里的 `watchlist_id` 解析成真实 UUID。
///
/// - 非 `default`：原样返回（非法 UUID 由存储层翻译成 404，保持既有语义）；
/// - `default`：取该用户的自选列表第一条（前端 `listWatchlists()[0]` 的同一顺序）。
///   `create_if_missing` 时懒创建一条 `Default`（写路径），否则 `None`（读路径 =
///   空列表，不在 GET 上产生副作用）。
async fn resolve_watchlist_id(
    state: &AppState,
    user_id: &str,
    raw: &str,
    create_if_missing: bool,
) -> Result<Option<String>, ApiError> {
    if raw != DEFAULT_WATCHLIST_ID {
        return Ok(Some(raw.to_owned()));
    }
    let watchlists = state
        .stores
        .user_center
        .list_watchlists(user_id)
        .await
        .map_err(map_store_error)?;
    if let Some(first) = watchlists.first() {
        return Ok(Some(first.id.clone()));
    }
    if !create_if_missing {
        return Ok(None);
    }
    // `watchlists.user_id` 有外键：先确保用户行在（与 `create_watchlist` 同一条路）。
    state.stores.user.get_or_create(user_id).await?;
    let created = state
        .stores
        .user_center
        .create_watchlist(user_id, DEFAULT_WATCHLIST_NAME, 0)
        .await
        .map_err(map_store_error)?;
    Ok(Some(created.id))
}

/// `GET /api/v1/users/me/watchlists`
pub async fn list_watchlists(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let watchlists = state
        .stores
        .user_center
        .list_watchlists(&principal.user_id)
        .await
        .map_err(map_store_error)?;
    let watchlists: Vec<Value> = watchlists.iter().map(watchlist_json).collect();
    Ok(Json(json!({ "watchlists": watchlists })))
}

/// `POST /api/v1/users/me/watchlists`
pub async fn create_watchlist(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<CreateWatchlistBody>,
) -> Result<Response, ApiError> {
    let name = normalize_watchlist_name(&body.name)?;
    state.stores.user.get_or_create(&principal.user_id).await?;
    let watchlist = state
        .stores
        .user_center
        .create_watchlist(&principal.user_id, &name, body.position.unwrap_or(0))
        .await
        .map_err(map_store_error)?;
    crate::investing_profile::refresh_profile(&state, &principal.user_id).await;
    Ok(created(
        &format!("/api/v1/users/me/watchlists/{}", watchlist.id),
        watchlist_json(&watchlist),
    ))
}

/// `PUT /api/v1/users/me/watchlists/{watchlist_id}` —— 改名 / 调顺序。
pub async fn update_watchlist(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(watchlist_id): AxumPath<String>,
    Json(body): Json<UpdateWatchlistBody>,
) -> Result<Json<Value>, ApiError> {
    let name = body
        .name
        .as_deref()
        .map(normalize_watchlist_name)
        .transpose()?;
    let watchlist = state
        .stores
        .user_center
        .update_watchlist(
            &principal.user_id,
            &watchlist_id,
            name.as_deref(),
            body.position,
        )
        .await
        .map_err(map_store_error)?;
    crate::investing_profile::refresh_profile(&state, &principal.user_id).await;
    Ok(Json(watchlist_json(&watchlist)))
}

/// `DELETE /api/v1/users/me/watchlists/{watchlist_id}` —— 204，连同条目一起删。
pub async fn delete_watchlist(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(watchlist_id): AxumPath<String>,
) -> Result<StatusCode, ApiError> {
    let deleted = state
        .stores
        .user_center
        .delete_watchlist(&principal.user_id, &watchlist_id)
        .await
        .map_err(map_store_error)?;
    // 同 delete_holding：重试 / 失败也刷新，修复可能停顿的旧快照。
    crate::investing_profile::refresh_profile(&state, &principal.user_id).await;
    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found_with(
            json!({ "code": "watchlist_not_found" }),
        ))
    }
}

/// `GET /api/v1/users/me/watchlists/{watchlist_id}/items` —— 按 position 升序。
///
/// `watchlist_id` 可以是逻辑 id `default`（前端在没有选中具体自选时发它）：
/// 取该用户第一条自选；一条都没有时返回 `{items: []}`（读不建行）。
pub async fn list_watchlist_items(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(watchlist_id): AxumPath<String>,
) -> Result<Json<Value>, ApiError> {
    let Some(watchlist_id) =
        resolve_watchlist_id(&state, &principal.user_id, &watchlist_id, false).await?
    else {
        return Ok(Json(json!({ "items": [] })));
    };
    let items = state
        .stores
        .user_center
        .list_watchlist_items(&principal.user_id, &watchlist_id)
        .await
        .map_err(map_store_error)?;
    let items: Vec<Value> = items.iter().map(item_json).collect();
    Ok(Json(json!({ "items": items })))
}

/// `POST /api/v1/users/me/watchlists/{watchlist_id}/items`
///
/// **幂等**：`(watchlist_id, symbol)` 已存在 → `200` 且返回已有条目（不改 note /
/// position）；新建 → `201` + `Content-Location`。前端可以乐观地"点一下就加"。
///
/// `watchlist_id = default` 且用户还没有任何自选时，**懒创建**一条 `Default`
/// （否则"在空账号上关注一只股票"会失败）；响应里的 `watchlist_id` 与
/// `Content-Location` 都用解析后的真实 UUID。
pub async fn add_watchlist_item(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(watchlist_id): AxumPath<String>,
    Json(body): Json<AddItemBody>,
) -> Result<Response, ApiError> {
    let watchlist_id = resolve_watchlist_id(&state, &principal.user_id, &watchlist_id, true)
        .await?
        .expect("写路径总会解析出一个自选（不存在则懒创建）");
    let symbol = normalize_symbol(&body.symbol)?;
    let note = normalize_note(body.note)?;
    let (item, was_created) = state
        .stores
        .user_center
        .add_watchlist_item(
            &principal.user_id,
            &watchlist_id,
            &symbol,
            note.as_deref(),
            body.position,
        )
        .await
        .map_err(map_store_error)?;
    crate::investing_profile::refresh_profile(&state, &principal.user_id).await;
    let location = format!(
        "/api/v1/users/me/watchlists/{watchlist_id}/items/{}",
        item.id
    );
    if was_created {
        Ok(created(&location, item_json(&item)))
    } else {
        Ok((StatusCode::OK, Json(item_json(&item))).into_response())
    }
}

/// `PUT /api/v1/users/me/watchlists/{watchlist_id}/items/{item_id}` —— 改 note / 排序。
pub async fn update_watchlist_item(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((watchlist_id, item_id)): AxumPath<(String, String)>,
    Json(body): Json<UpdateItemBody>,
) -> Result<Json<Value>, ApiError> {
    let Some(watchlist_id) =
        resolve_watchlist_id(&state, &principal.user_id, &watchlist_id, false).await?
    else {
        return Err(ApiError::not_found_with(
            json!({ "code": "watchlist_not_found" }),
        ));
    };
    // `Some(None)` 与 `None` 在这里分得开：前者来自显式 `"note": null`，表示清空。
    let note: Option<Option<String>> = match body.note {
        None => None,
        Some(None) => Some(None),
        Some(Some(raw)) => Some(normalize_note(Some(raw))?),
    };
    let item = state
        .stores
        .user_center
        .update_watchlist_item(
            &principal.user_id,
            &watchlist_id,
            &item_id,
            note,
            body.position,
        )
        .await
        .map_err(map_store_error)?;
    crate::investing_profile::refresh_profile(&state, &principal.user_id).await;
    Ok(Json(item_json(&item)))
}

/// `DELETE /api/v1/users/me/watchlists/{watchlist_id}/items/{item_id}` —— 204。
pub async fn delete_watchlist_item(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((watchlist_id, item_id)): AxumPath<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let Some(watchlist_id) =
        resolve_watchlist_id(&state, &principal.user_id, &watchlist_id, false).await?
    else {
        return Err(ApiError::not_found_with(
            json!({ "code": "watchlist_item_not_found" }),
        ));
    };
    let deleted = state
        .stores
        .user_center
        .delete_watchlist_item(&principal.user_id, &watchlist_id, &item_id)
        .await
        .map_err(map_store_error)?;
    // 同 delete_holding：重试 / 失败也刷新，修复可能停顿的旧快照。
    crate::investing_profile::refresh_profile(&state, &principal.user_id).await;
    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found_with(
            json!({ "code": "watchlist_item_not_found" }),
        ))
    }
}

// ---------------------------------------------------------------- 变更流

#[derive(Debug, Deserialize, Default)]
pub struct ThreadEventsQuery {
    /// 只要 `id > after` 的事件（自增游标，不是 opaqueue 的 base64 cursor）。
    #[serde(default)]
    pub after: Option<i64>,
    #[serde(default)]
    pub limit: Option<usize>,
}

fn event_json(event: &ThreadEventRecord) -> Value {
    json!({
        "id": event.id,
        "thread_id": event.thread_id,
        "kind": event.kind.as_str(),
        "payload": event.payload,
        "created_at": event.created_at,
    })
}

/// `GET /api/v1/users/me/thread-events?after=&limit=`
///
/// 用户级变更流：线程创建 / 回合结束 / 归档。**只返回本人的事件**
/// （归属过滤在 SQL / 存储层，不在这里 after-the-fact 筛）。
/// 分页用自增 id，`next_after` 为空页时是 `null`。
pub async fn list_thread_events(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ThreadEventsQuery>,
) -> Result<Json<Value>, ApiError> {
    let after = query.after.unwrap_or(0).max(0);
    let limit = query
        .limit
        .unwrap_or(EVENTS_DEFAULT_LIMIT)
        .clamp(1, EVENTS_MAX_LIMIT);
    let events = state
        .stores
        .user_center
        .list_thread_events(&principal.user_id, after, limit)
        .await
        .map_err(map_store_error)?;
    let next_after = events.last().map(|event| event.id);
    let events: Vec<Value> = events.iter().map(event_json).collect();
    Ok(Json(json!({
        "events": events,
        "next_after": next_after,
    })))
}

// ---------------------------------------------------------------- 推送设备

#[derive(Debug, Deserialize)]
pub struct RegisterPushDeviceBody {
    /// 设备推送 token（FCM / APNs / Web Push）。只在这里出现一次，落库前封装。
    #[serde(alias = "device_token")]
    pub token: String,
    /// `ios` / `android` / `web` …；未知平台原样保留（不做白名单，避免挡新端）。
    #[serde(default)]
    pub platform: String,
    /// 用户可读的设备名（"Alice 的 iPhone"）。
    #[serde(default)]
    pub device_name: String,
    #[serde(default)]
    pub app_version: String,
}

/// `GET /api/v1/users/me/push-devices` —— 只返回本人的设备，不含 token。
pub async fn list_push_devices(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let devices = state
        .stores
        .user_center
        .list_push_devices(&principal.user_id)
        .await
        .map_err(map_store_error)?;
    let devices: Vec<Value> = devices.iter().map(push_device_json).collect();
    Ok(Json(json!({ "devices": devices })))
}

/// `POST /api/v1/users/me/push-devices` —— 幂等注册（同用户同 token 只有一行）。
///
/// 状态码与自选股一致：新建 `201` + `Content-Location`，重复注册 `200`。
/// 响应只有短指纹，明文与密文都不回显。
pub async fn register_push_device(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<RegisterPushDeviceBody>,
) -> Result<Response, ApiError> {
    let token = normalize_push_token(&body.token)?;
    // 外键：设备行挂在 users 上；用户可能只是第一次调设备接口。
    state.stores.user.get_or_create(&principal.user_id).await?;
    let token_sealed = state.secrets.seal(&token).map_err(|err| {
        tracing::error!(error = %err, "推送 token 封装失败");
        ApiError::Internal("推送 token 存储失败".to_owned())
    })?;
    let fingerprint = state.secrets.fingerprint(&token);
    let token_sha256 = sha256_hex(token.as_bytes());
    let (device, was_created) = state
        .stores
        .user_center
        .upsert_push_device(
            &principal.user_id,
            NewPushDevice {
                token_sha256,
                token_sealed,
                fingerprint,
                platform: normalize_push_meta(&body.platform, MAX_PUSH_PLATFORM_CHARS)
                    .to_ascii_lowercase(),
                device_name: normalize_push_meta(&body.device_name, MAX_PUSH_DEVICE_NAME_CHARS),
                app_version: normalize_push_meta(&body.app_version, MAX_PUSH_APP_VERSION_CHARS),
            },
        )
        .await
        .map_err(map_store_error)?;
    let body = push_device_json(&device);
    if was_created {
        Ok(created(
            &format!("/api/v1/users/me/push-devices/{}", device.id),
            body,
        ))
    } else {
        Ok((StatusCode::OK, Json(body)).into_response())
    }
}

/// `DELETE /api/v1/users/me/push-devices/{device_id}` —— 204；越权 / 不存在 404。
pub async fn delete_push_device(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(device_id): AxumPath<String>,
) -> Result<StatusCode, ApiError> {
    let deleted = state
        .stores
        .user_center
        .delete_push_device(&principal.user_id, &device_id)
        .await
        .map_err(map_store_error)?;
    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found_with(
            json!({ "code": "push_device_not_found" }),
        ))
    }
}

fn normalize_push_token(raw: &str) -> Result<String, ApiError> {
    let token = raw.trim();
    if token.is_empty() {
        return Err(ApiError::BadRequest("token 不能为空".to_owned()));
    }
    if token.chars().count() > MAX_PUSH_TOKEN_CHARS {
        return Err(ApiError::BadRequest(format!(
            "token 不能超过 {MAX_PUSH_TOKEN_CHARS} 字符"
        )));
    }
    if token.chars().any(char::is_whitespace) {
        return Err(ApiError::BadRequest("token 不能包含空白字符".to_owned()));
    }
    Ok(token.to_owned())
}

/// 元数据只做长度截断（按字符），空值保持空串；不把端侧自由文本当结构解析。
fn normalize_push_meta(raw: &str, max: usize) -> String {
    raw.trim().chars().take(max).collect()
}

fn push_device_json(device: &PushDeviceRecord) -> Value {
    json!({
        "id": device.id,
        // token 的唯一可回显身份：短指纹。明文 / 密文都不在这里。
        "fingerprint": device.fingerprint,
        "platform": device.platform,
        "device_name": device.device_name,
        "app_version": device.app_version,
        "created_at": device.created_at,
        "updated_at": device.updated_at,
    })
}

// ---------------------------------------------------------------- 小工具

/// `201 Created` + `Content-Location`（AGENTS 第 6 条：新建类接口回位置）。
pub(crate) fn created(location: &str, body: Value) -> Response {
    let mut response = (StatusCode::CREATED, Json(body)).into_response();
    if let Ok(value) = HeaderValue::from_str(location) {
        response
            .headers_mut()
            .insert(header::CONTENT_LOCATION, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avatar_stem_never_escapes_the_directory() {
        assert_eq!(avatar_stem("user-abcdef"), "user-abcdef");
        // `Principal` 的 id 来自客户端 token：绝不能带出 `/` 或 `..`。
        let escaped = avatar_stem("../../etc/passwd");
        assert!(!escaped.contains('/'), "{escaped}");
        assert!(!escaped.contains(".."), "{escaped}");
        assert!(escaped.starts_with("u-"));
        // 清洗后不能互相撞车（否则两个用户共用一个头像文件）。
        assert_ne!(avatar_stem("a/b"), avatar_stem("a_b"));
    }

    #[test]
    fn avatar_url_has_no_filesystem_path() {
        let url = avatar_url("user-abcdef");
        assert_eq!(url, "/api/v1/users/user-abcdef/avatar");
        // 带 `/` 的 id 会被编码成一个路径段，不会多出一级路径。
        let encoded = avatar_url("user-../../secret");
        assert_eq!(encoded, "/api/v1/users/user-..%2F..%2Fsecret/avatar");
        assert!(!encoded.contains("//"));
    }

    #[test]
    fn png_and_jpeg_magic_bytes_are_distinguished() {
        assert!(looks_like_image(b"\x89PNG\r\n\x1a\nrest", "png"));
        assert!(looks_like_image(&[0xFF, 0xD8, 0xFF, 0xE0], "jpg"));
        assert!(!looks_like_image(b"\x89PNG\r\n\x1a\nrest", "jpg"));
        assert!(!looks_like_image(b"plain text", "png"));
    }

    #[test]
    fn symbol_is_normalized_and_validated() {
        assert_eq!(normalize_symbol(" aapl ").expect("合法"), "AAPL");
        assert_eq!(normalize_symbol("brk.b").expect("合法"), "BRK.B");
        assert!(normalize_symbol("").is_err());
        assert!(normalize_symbol("a/b").is_err());
        assert!(normalize_symbol(&"A".repeat(33)).is_err());
    }

    #[test]
    fn shares_and_cost_basis_reject_non_finite() {
        assert!(normalize_shares(f64::NAN).is_err());
        assert!(normalize_shares(f64::INFINITY).is_err());
        assert!(normalize_shares(0.0).is_err());
        assert!(normalize_cost_basis(-1.0).is_err());
        assert!(normalize_cost_basis(0.0).is_ok());
    }

    #[test]
    fn currency_must_be_three_letters() {
        assert_eq!(normalize_currency("usd").expect("合法"), "USD");
        assert!(normalize_currency("US").is_err());
        assert!(normalize_currency("US1").is_err());
    }

    // ------------------------------------------------- A1：watchlist items / default

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn settings() -> roostbot_core::Settings {
        roostbot_core::Settings {
            env: roostbot_core::Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-uc-{}", Uuid::now_v7())),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn state() -> AppState {
        AppState::builder(settings(), None).build()
    }

    fn principal(user: &str) -> Principal {
        Principal::new(user)
    }

    async fn json_body(response: Response) -> Value {
        let body = response
            .into_body()
            .collect()
            .await
            .expect("读体")
            .to_bytes();
        serde_json::from_slice(&body).expect("JSON")
    }

    async fn add(
        state: &AppState,
        user: &str,
        watchlist: &str,
        body: AddItemBody,
    ) -> (StatusCode, Value) {
        let response = add_watchlist_item(
            State(state.clone()),
            principal(user),
            AxumPath(watchlist.to_owned()),
            Json(body),
        )
        .await
        .expect("加条目");
        let status = response.status();
        (status, json_body(response).await)
    }

    /// A1：一个没有自选的账号读 `default` → 200 + 空数组（不是 404）。
    #[tokio::test]
    async fn default_is_empty_before_any_watchlist_exists() {
        let state = state();
        let Json(body) = list_watchlist_items(
            State(state),
            principal("user-empty"),
            AxumPath(DEFAULT_WATCHLIST_ID.to_owned()),
        )
        .await
        .expect("default 不该 404");
        assert_eq!(body, json!({ "items": [] }));
    }

    /// A1：`default` 写路径懒创建自选；响应形状带 `watchlist_item_id`，且
    /// `watchlist_id` 是真实 UUID（不是字面量 "default"）。
    #[tokio::test]
    async fn default_add_lazily_creates_a_watchlist_and_returns_the_frontend_shape() {
        let state = state();
        let user = "user-default-add";
        let (status, item) = add(
            &state,
            user,
            DEFAULT_WATCHLIST_ID,
            AddItemBody {
                symbol: " aapl ".to_owned(),
                note: Some("核心持仓".to_owned()),
                position: None,
            },
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(item["symbol"], "AAPL");
        assert_eq!(item["note"], "核心持仓");
        assert_eq!(item["id"], item["watchlist_item_id"], "前端按这个键认行");
        let watchlist_id = item["watchlist_id"].as_str().expect("watchlist_id");
        assert_ne!(watchlist_id, DEFAULT_WATCHLIST_ID);
        Uuid::parse_str(watchlist_id).expect("必须是真实 UUID");

        // 自选列表里出现了懒创建的那一条（前端 listWatchlists()[0] 会拿到它）。
        let watchlists = state
            .stores
            .user_center
            .list_watchlists(user)
            .await
            .expect("列自选");
        assert_eq!(watchlists.len(), 1);
        assert_eq!(watchlists[0].name, DEFAULT_WATCHLIST_NAME);

        // 再用 default 读：同一个自选里的条目。
        let Json(listed) = list_watchlist_items(
            State(state.clone()),
            principal(user),
            AxumPath(DEFAULT_WATCHLIST_ID.to_owned()),
        )
        .await
        .expect("读 items");
        assert_eq!(listed["items"].as_array().expect("数组").len(), 1);
        assert_eq!(
            listed["items"][0]["watchlist_item_id"],
            item["watchlist_item_id"]
        );
    }

    /// A1：真实 UUID 路径仍然工作（显式建自选 + 加/列/删）。
    #[tokio::test]
    async fn a_real_uuid_watchlist_round_trips() {
        let state = state();
        let user = "user-uuid";
        state.stores.user.get_or_create(user).await.expect("用户行");
        let watchlist = state
            .stores
            .user_center
            .create_watchlist(user, "长期跟踪", 0)
            .await
            .expect("建自选");

        let (status, item) = add(
            &state,
            user,
            &watchlist.id,
            AddItemBody {
                symbol: "MSFT".to_owned(),
                note: None,
                position: None,
            },
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        let Json(listed) = list_watchlist_items(
            State(state.clone()),
            principal(user),
            AxumPath(watchlist.id.clone()),
        )
        .await
        .expect("列 items");
        assert_eq!(listed["items"].as_array().expect("数组").len(), 1);
        assert_eq!(listed["items"][0]["symbol"], "MSFT");

        let item_id = item["watchlist_item_id"].as_str().expect("item id");
        delete_watchlist_item(
            State(state.clone()),
            principal(user),
            AxumPath((watchlist.id.clone(), item_id.to_owned())),
        )
        .await
        .expect("删条目");
        let Json(listed) =
            list_watchlist_items(State(state), principal(user), AxumPath(watchlist.id))
                .await
                .expect("再列");
        assert_eq!(listed["items"], json!([]));
    }

    /// A1：`default` 的重复添加是幂等 200（同一行，不新建）。
    #[tokio::test]
    async fn default_add_is_idempotent() {
        let state = state();
        let user = "user-default-idempotent";
        let body = || AddItemBody {
            symbol: "NVDA".to_owned(),
            note: None,
            position: None,
        };
        let (first_status, first) = add(&state, user, DEFAULT_WATCHLIST_ID, body()).await;
        let (second_status, second) = add(&state, user, DEFAULT_WATCHLIST_ID, body()).await;
        assert_eq!(first_status, StatusCode::CREATED);
        assert_eq!(second_status, StatusCode::OK);
        assert_eq!(first["watchlist_item_id"], second["watchlist_item_id"]);
    }

    /// A1：前端 `notes` 是 `note` 的别名（Add 与 Update 都认）。
    #[tokio::test]
    async fn notes_alias_is_accepted_on_add_and_update() {
        let add_body: AddItemBody =
            serde_json::from_value(json!({"symbol": "TSLA", "notes": "从对话框"}))
                .expect("反序列化");
        assert_eq!(add_body.note.as_deref(), Some("从对话框"));

        let update_body: UpdateItemBody =
            serde_json::from_value(json!({"notes": "改过"})).expect("反序列化");
        assert_eq!(update_body.note, Some(Some("改过".to_owned())));
        let cleared: UpdateItemBody =
            serde_json::from_value(json!({"note": null})).expect("反序列化");
        assert_eq!(cleared.note, Some(None), "null 表示清空，不是不改");
    }

    /// A1：`default` 是**每个用户自己的**；别人的真实 UUID → 404。
    #[tokio::test]
    async fn default_is_scoped_to_the_user_and_others_uuids_404() {
        let state = state();
        let (_, item) = add(
            &state,
            "user-alice",
            DEFAULT_WATCHLIST_ID,
            AddItemBody {
                symbol: "AMZN".to_owned(),
                note: None,
                position: None,
            },
        )
        .await;
        let alice_watchlist = item["watchlist_id"].as_str().expect("uuid");

        // bob 的 default 是空的：看不到 alice 的条目。
        let Json(bob_default) = list_watchlist_items(
            State(state.clone()),
            principal("user-bob"),
            AxumPath(DEFAULT_WATCHLIST_ID.to_owned()),
        )
        .await
        .expect("bob 的 default");
        assert_eq!(bob_default["items"], json!([]));

        // bob 拿 alice 的真实 UUID → 404（越权与不存在同形）。
        let error = list_watchlist_items(
            State(state),
            principal("user-bob"),
            AxumPath(alice_watchlist.to_owned()),
        )
        .await
        .expect_err("不是 bob 的自选");
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
    }

    /// A1：未授权 → 401；不存在的 UUID → 404。
    #[tokio::test]
    async fn default_items_are_guarded() {
        let state = state();
        let unauthenticated = crate::router::router(state.clone())
            .oneshot(
                Request::builder()
                    .uri("/api/v1/users/me/watchlists/default/items")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求");
        assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);

        let error = list_watchlist_items(
            State(state),
            principal("user-alice"),
            AxumPath(Uuid::now_v7().to_string()),
        )
        .await
        .expect_err("不存在");
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
    }
}
