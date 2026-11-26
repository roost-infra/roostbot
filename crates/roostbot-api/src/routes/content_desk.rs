//! 内容台：`GET /api/v1/content-desk/state`、`POST /api/v1/content-desk/ops`。
//!
//! 语义对齐 dsalpha `src/server/app/content_desk.py`：内容台是**用户自己的 JSON
//! 文档** + 一小套服务端 op 词表，UI 也只用这套 op 写入（[`KNOWN_OPS`] 的 7 个）。
//! **这里没有第二个 AI 入口**——AI 的生成 / 改写 / 发布走主 Chat，内容台不排队、
//! 不伪造进度、不建"永远不完成"的任务；它只负责把用户写下的东西存好。
//!
//! 并发是**乐观**的：请求带 `revision`，与库里不一致回 409 `revision_conflict`
//! （`detail.current` 是库里的 revision），陈旧标签页因此不会覆盖别人的新内容；
//! 成功写入 revision+1。
//!
//! 存储复用 `Stores.plugins`（`PluginStore::content_desk_state` /
//! `put_content_desk_state`，每用户一行 payload），**不新增 store 字段**：
//! revision 与 state 一起放在 payload 的信封里
//! `{"state": {…}, "revision": n}`；批次 12b 留下的裸 `{}` 按默认 state +
//! revision 0 读（不需要迁移）。
//!
//! `MAX_STATE_BYTES = 512_000`：应用完 op 后按 state 的 UTF-8 JSON 字节数判定，
//! 超了回 413 `state_too_large`，且不落库。

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::Method;
use axum::routing::{get, post};
use chrono::{SecondsFormat, Utc};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/content-desk/state", || {
        get(read_state)
    }),
    route(Method::POST, "/api/v1/content-desk/ops", || post(run_ops)),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 内容台状态的上限（UTF-8 JSON 字节数），与 dsalpha 一致。
pub const MAX_STATE_BYTES: usize = 512_000;
/// 一次请求最多应用的 op 数（与 dsalpha 一致，多余的忽略）。
const MAX_OPS: usize = 40;
/// 单条指标的保留上限。
const MAX_METRICS: usize = 500;

const STATUSES: &[&str] = &["idea", "draft", "ready", "published"];
const KINDS: &[&str] = &["note", "link", "quote", "topic", "clip"];

/// 内容台的**全部**写入 op（dsalpha `apply_ops` 的 7 分支）。
pub const KNOWN_OPS: &[&str] = &[
    "add_item",
    "update_item",
    "delete_item",
    "add_style",
    "set_active_style",
    "add_metric",
    "delete_metric",
];

const DEFAULT_STYLE_ID: &str = "style-default";
const DEFAULT_PLATFORM: &str = "小红书";

#[derive(Debug)]
struct OpsRequest {
    revision: u64,
    ops: Vec<Value>,
}

fn default_style() -> Value {
    json!({
        "id": DEFAULT_STYLE_ID,
        "name": "我的默认风格",
        "tone": "直接、具体、有自己的判断",
        "audience": "刚开始理财的年轻人",
        "rules": "先说结论，再给理由；少用套话；每段只讲一件事。",
    })
}

fn default_state() -> Value {
    json!({
        "version": 1,
        "items": [],
        "metrics": [],
        "styles": [default_style()],
        "activeStyleId": DEFAULT_STYLE_ID,
    })
}

/// 只保留认识的结构，其余字段丢弃（dsalpha `_clean_state`）。
fn clean_state(payload: &Value) -> Value {
    let mut state = default_state();
    let Some(payload) = payload.as_object() else {
        return state;
    };
    for key in ["items", "metrics", "styles"] {
        if let Some(list) = payload.get(key).filter(|value| value.is_array()) {
            state[key] = list.clone();
        }
    }
    if let Some(active) = payload
        .get("activeStyleId")
        .filter(|value| value.is_string())
    {
        state["activeStyleId"] = active.clone();
    }
    state
}

/// payload 有两种形状：本模块写的信封，或批次 12b 的裸 state（revision 0）。
fn decode(payload: &Value) -> (Value, u64) {
    if let Some(payload) = payload.as_object()
        && let Some(state) = payload.get("state").filter(|value| value.is_object())
        && let Some(revision) = payload.get("revision").and_then(Value::as_u64)
    {
        return (clean_state(state), revision);
    }
    (clean_state(payload), 0)
}

fn encode(state: &Value, revision: u64) -> Value {
    json!({ "state": state, "revision": revision })
}

/// 文本字段：去空白、按字符（不是字节）截断；非字符串当空串。
fn text(value: Option<&Value>, limit: usize) -> String {
    let Some(raw) = value.and_then(Value::as_str) else {
        return String::new();
    };
    raw.trim().chars().take(limit).collect()
}

/// 只有 http(s) 的 URL 才收，其余当没有（dsalpha `_clean_url`）。
fn clean_url(value: Option<&Value>) -> Option<String> {
    let url = text(value, 2_000);
    (url.starts_with("https://") || url.starts_with("http://")).then_some(url)
}

fn non_empty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

fn choice(value: Option<&Value>, allowed: &[&str], fallback: &str) -> String {
    value
        .and_then(Value::as_str)
        .filter(|candidate| allowed.contains(candidate))
        .unwrap_or(fallback)
        .to_owned()
}

fn new_id(prefix: &str) -> String {
    let unique: String = Uuid::new_v4()
        .simple()
        .to_string()
        .chars()
        .take(10)
        .collect();
    format!("{prefix}_{unique}")
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn tag_text(tag: &Value) -> String {
    match tag {
        Value::String(text) => text.chars().take(32).collect(),
        other => other.to_string().chars().take(32).collect(),
    }
}

fn tags_of(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|tags| tags.iter().take(12).map(tag_text).collect())
        .unwrap_or_default()
}

/// `max(0, int(...))`：非数字按 0，负数压到 0。
fn count(value: Option<&Value>) -> i64 {
    let Some(value) = value.and_then(Value::as_i64) else {
        return 0;
    };
    value.max(0)
}

fn item_not_found(id: &Value) -> ApiError {
    ApiError::not_found_with(json!({
        "code": "content_not_found",
        "id": id,
        "message": "找不到这条内容",
    }))
}

fn invalid_ops(reason: impl Into<String>) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "invalid_ops",
        "field": "ops",
        "reason": reason.into(),
        "hint": "请求形如 {\"revision\":0,\"ops\":[{\"op\":\"add_item\",\"title\":\"…\"}]}，也接受单个 op 对象。",
    }))
}

fn unsupported_op(op: &str) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "unsupported_op",
        "op": op,
        "known_ops": KNOWN_OPS,
        "hint": "内容台只有这 7 个写入 op；AI 的生成/改写/发布走主 Chat，不在这里。",
    }))
}

fn store_unavailable(error: &roostbot_store::PluginStoreError) -> ApiError {
    tracing::error!(error = %error, "内容台存储不可用");
    ApiError::service_unavailable_with(json!({ "code": "plugin_store_unavailable" }))
}

/// 解析请求体：`{revision, ops: […]}`、单个 op 对象（`{revision, op, …}`），
/// 以及批次 12b 的裸 `[{op, …}]`（没有 revision → 视为 0）。
fn parse_request(body: &[u8]) -> Result<OpsRequest, ApiError> {
    let value: Value = serde_json::from_slice(body)
        .map_err(|error| invalid_ops(format!("不是合法 JSON: {error}")))?;
    match &value {
        Value::Array(ops) => Ok(OpsRequest {
            revision: 0,
            ops: ops.clone(),
        }),
        Value::Object(object) => {
            let revision = match object.get("revision") {
                None | Some(Value::Null) => 0,
                Some(revision) => revision
                    .as_u64()
                    .ok_or_else(|| invalid_ops("revision 必须是非负整数"))?,
            };
            let ops = if let Some(ops) = object.get("ops") {
                ops.as_array()
                    .cloned()
                    .ok_or_else(|| invalid_ops("ops 必须是数组"))?
            } else if object.contains_key("op") {
                vec![value.clone()]
            } else {
                return Err(invalid_ops("要么给 ops 数组，要么给单个 op 对象"));
            };
            Ok(OpsRequest { revision, ops })
        }
        _ => Err(invalid_ops("请求体必须是对象或 op 数组")),
    }
}

/// 逐条校验形状与 op 名：未知 op 在**应用之前**就回 400，避免半套写入。
fn validate_ops(ops: &[Value]) -> Result<(), ApiError> {
    for raw in ops {
        let Some(object) = raw.as_object() else {
            return Err(invalid_ops("每条 op 必须是对象"));
        };
        let Some(op) = object.get("op").and_then(Value::as_str) else {
            return Err(invalid_ops("每条 op 必须有字符串 op"));
        };
        if op.is_empty() {
            return Err(invalid_ops("每条 op 的 op 不能为空"));
        }
        if !KNOWN_OPS.contains(&op) {
            return Err(unsupported_op(op));
        }
    }
    Ok(())
}

/// `GET /api/v1/content-desk/state` → `{state, revision}`。
///
/// 存储层的 `content_desk_state` 本身是"读或建"：第一次读会建一行，之后重复读
/// 不改时间戳；没有信封的旧行按默认 state + revision 0 返回。
pub async fn read_state(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let stored = state
        .stores
        .plugins
        .content_desk_state(&principal.user_id)
        .await
        .map_err(|error| store_unavailable(&error))?;
    let (desk, revision) = decode(&stored.payload);
    Ok(Json(json!({ "state": desk, "revision": revision })))
}

/// `POST /api/v1/content-desk/ops` → `{state, revision}`（revision+1）。
///
/// 顺序与 dsalpha 一致：读状态 → 比对 revision（409）→ 校验 op（400）→ 应用
/// （超 512 KB 回 413，不落库）→ 写回。
///
/// **已知取舍**：`PluginStore` 只有整段覆盖写，没有带 revision 条件的 CAS，
/// 所以"比对 → 写回"不是一个原子步骤；并发同 revision 的双写理论上都能成功。
/// 这不是 AI 入口，写来自用户自己的标签页，窗口极小；要严格 CAS 需要给 store
/// 加一个带 `base_revision` 的方法（本批次明确不动 trait）。
pub async fn run_ops(
    State(state): State<AppState>,
    principal: Principal,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    let request = parse_request(&body)?;
    let stored = state
        .stores
        .plugins
        .content_desk_state(&principal.user_id)
        .await
        .map_err(|error| store_unavailable(&error))?;
    let (current, revision) = decode(&stored.payload);
    if request.revision != revision {
        return Err(ApiError::conflict_with(json!({
            "code": "revision_conflict",
            "current": revision,
        })));
    }
    validate_ops(&request.ops)?;
    let next = apply_ops(current, &request.ops)?;
    let next_revision = revision.saturating_add(1);
    state
        .stores
        .plugins
        .put_content_desk_state(&principal.user_id, encode(&next, next_revision))
        .await
        .map_err(|error| store_unavailable(&error))?;
    Ok(Json(json!({ "state": next, "revision": next_revision })))
}

/// 应用 op 词表。调用前必须 [`validate_ops`] 过，这里对不认识的 op 直接跳过
/// （dsalpha 也是"未知字段与未知 op 丢弃"）。
fn apply_ops(mut next: Value, ops: &[Value]) -> Result<Value, ApiError> {
    let now = now();
    for raw in ops.iter().take(MAX_OPS) {
        let Some(object) = raw.as_object() else {
            continue;
        };
        match object.get("op").and_then(Value::as_str) {
            Some("add_item") => add_item(&mut next, object, &now),
            Some("update_item") => update_item(&mut next, object, &now)?,
            Some("delete_item") => delete_item(&mut next, object)?,
            Some("add_style") => add_style(&mut next, object),
            Some("set_active_style") => set_active_style(&mut next, object),
            Some("add_metric") => add_metric(&mut next, object),
            Some("delete_metric") => delete_metric(&mut next, object),
            _ => {}
        }
    }
    let bytes = serde_json::to_vec(&next)
        .map_err(|error| ApiError::Internal(format!("内容台状态序列化失败: {error}")))?;
    if bytes.len() > MAX_STATE_BYTES {
        return Err(ApiError::payload_too_large_with(json!({
            "code": "state_too_large",
            "limit_bytes": MAX_STATE_BYTES,
        })));
    }
    Ok(next)
}

fn add_item(state: &mut Value, object: &Map<String, Value>, now: &str) {
    let title = text(object.get("title"), 120);
    if title.is_empty() {
        return;
    }
    let scheduled_at =
        non_empty(text(object.get("scheduledAt"), 40)).map_or(Value::Null, Value::String);
    let draft = object
        .get("draft")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or(Value::Null);
    let item = json!({
        "id": new_id("it"),
        "title": title,
        "body": text(object.get("body"), 60_000),
        "kind": choice(object.get("kind"), KINDS, "note"),
        "status": choice(object.get("status"), STATUSES, "idea"),
        "platform": non_empty(text(object.get("platform"), 40))
            .unwrap_or_else(|| DEFAULT_PLATFORM.to_owned()),
        "url": clean_url(object.get("url")),
        "tags": tags_of(object.get("tags")),
        "scheduledAt": scheduled_at,
        "draft": draft,
        "createdAt": now,
        "updatedAt": now,
    });
    if let Some(items) = state["items"].as_array_mut() {
        items.insert(0, item);
    }
}

fn update_item(state: &mut Value, object: &Map<String, Value>, now: &str) -> Result<(), ApiError> {
    let id = object.get("id").cloned().unwrap_or(Value::Null);
    let item = state["items"]
        .as_array_mut()
        .and_then(|items| items.iter_mut().find(|item| item.get("id") == Some(&id)))
        .and_then(Value::as_object_mut)
        .ok_or_else(|| item_not_found(&id))?;
    for (key, limit) in [
        ("title", 120),
        ("body", 60_000),
        ("platform", 40),
        ("scheduledAt", 40),
        ("url", 2_000),
    ] {
        let Some(raw) = object.get(key) else {
            continue;
        };
        let value = match key {
            "url" => clean_url(Some(raw)).map_or(Value::Null, Value::String),
            "scheduledAt" => non_empty(text(Some(raw), limit)).map_or(Value::Null, Value::String),
            _ => Value::String(text(Some(raw), limit)),
        };
        item.insert(key.to_owned(), value);
    }
    if let Some(kind) = object
        .get("kind")
        .and_then(Value::as_str)
        .filter(|kind| KINDS.contains(kind))
    {
        item.insert("kind".to_owned(), Value::String(kind.to_owned()));
    }
    if let Some(status) = object
        .get("status")
        .and_then(Value::as_str)
        .filter(|status| STATUSES.contains(status))
    {
        item.insert("status".to_owned(), Value::String(status.to_owned()));
        item.insert(
            "publishedAt".to_owned(),
            if status == "published" {
                Value::String(now.to_owned())
            } else {
                Value::Null
            },
        );
    }
    if let Some(tags) = object.get("tags").and_then(Value::as_array) {
        item.insert(
            "tags".to_owned(),
            Value::Array(
                tags.iter()
                    .map(|tag| Value::String(tag_text(tag)))
                    .collect(),
            ),
        );
    }
    if let Some(draft) = object.get("draft").filter(|value| value.is_object()) {
        item.insert("draft".to_owned(), draft.clone());
    }
    item.insert("updatedAt".to_owned(), Value::String(now.to_owned()));
    Ok(())
}

fn delete_item(state: &mut Value, object: &Map<String, Value>) -> Result<(), ApiError> {
    let id = object.get("id").cloned().unwrap_or(Value::Null);
    let removed = state["items"].as_array_mut().is_some_and(|items| {
        let before = items.len();
        items.retain(|item| item.get("id") != Some(&id));
        items.len() != before
    });
    if !removed {
        return Err(item_not_found(&id));
    }
    if let Some(metrics) = state["metrics"].as_array_mut() {
        metrics.retain(|metric| metric.get("itemId") != Some(&id));
    }
    Ok(())
}

fn add_style(state: &mut Value, object: &Map<String, Value>) {
    let name = text(object.get("name"), 40);
    if name.is_empty() {
        return;
    }
    let style_id = new_id("st");
    let style = json!({
        "id": style_id.as_str(),
        "name": name,
        "tone": text(object.get("tone"), 500),
        "audience": text(object.get("audience"), 500),
        "rules": text(object.get("rules"), 4_000),
    });
    if let Some(styles) = state["styles"].as_array_mut() {
        styles.insert(0, style);
    }
    // Python 的 `setdefault`：只在键不存在时写（默认 state 里它总在）。
    if state.get("activeStyleId").is_none() {
        state["activeStyleId"] = Value::String(style_id);
    }
}

fn set_active_style(state: &mut Value, object: &Map<String, Value>) {
    let id = object.get("id").cloned().unwrap_or(Value::Null);
    let known = state["styles"]
        .as_array()
        .is_some_and(|styles| styles.iter().any(|style| style.get("id") == Some(&id)));
    // `id` 缺失 / null 时 dsalpha 也会写 null（清空当前风格）。
    if id.is_null() || known {
        state["activeStyleId"] = id;
    }
}

fn add_metric(state: &mut Value, object: &Map<String, Value>) {
    let item_id = match object.get("itemId") {
        Some(value) if value.is_string() => value.clone(),
        _ => Value::Null,
    };
    let metric = json!({
        "id": new_id("me"),
        "itemId": item_id,
        "platform": non_empty(text(object.get("platform"), 40))
            .unwrap_or_else(|| DEFAULT_PLATFORM.to_owned()),
        "date": text(object.get("date"), 10),
        "views": count(object.get("views")),
        "likes": count(object.get("likes")),
        "comments": count(object.get("comments")),
        "saves": count(object.get("saves")),
    });
    if let Some(metrics) = state["metrics"].as_array_mut() {
        metrics.insert(0, metric);
        metrics.truncate(MAX_METRICS);
    }
}

fn delete_metric(state: &mut Value, object: &Map<String, Value>) {
    let id = object.get("id").cloned().unwrap_or(Value::Null);
    if let Some(metrics) = state["metrics"].as_array_mut() {
        metrics.retain(|metric| metric.get("id") != Some(&id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_shapes_are_accepted() {
        let wrapped =
            parse_request(r#"{"revision":3,"ops":[{"op":"add_item","title":"x"}]}"#.as_bytes())
                .expect("包装形状");
        assert_eq!(wrapped.revision, 3);
        assert_eq!(wrapped.ops.len(), 1);

        let single = parse_request(r#"{"revision":0,"op":"add_item","title":"x"}"#.as_bytes())
            .expect("单个 op 对象");
        assert_eq!(single.revision, 0);
        assert_eq!(single.ops.len(), 1);

        let bare = parse_request(r#"[{"op":"publish"}]"#.as_bytes()).expect("裸数组（旧客户端）");
        assert_eq!(bare.revision, 0);
    }

    #[test]
    fn unknown_ops_report_the_seven_known_ops() {
        let request =
            parse_request(r#"{"revision":0,"ops":[{"op":"generate"}]}"#.as_bytes()).expect("解析");
        let error = validate_ops(&request.ops).expect_err("generate 不该被接受");
        let detail = error.detail_json();
        assert_eq!(detail["code"], "unsupported_op");
        assert_eq!(detail["op"], "generate");
        assert_eq!(
            detail["known_ops"].as_array().expect("数组").len(),
            KNOWN_OPS.len()
        );
        assert_eq!(KNOWN_OPS.len(), 7);
    }

    #[test]
    fn ops_mutate_the_document() {
        let request = parse_request(
            r#"{"revision":0,"ops":[
                {"op":"add_item","title":"周报","status":"ready","tags":["a","b"]},
                {"op":"add_style","name":"新风格"},
                {"op":"add_metric","views":-3,"likes":5},
                {"op":"add_item","title":"第二条"}
            ]}"#
            .as_bytes(),
        )
        .expect("解析");
        validate_ops(&request.ops).expect("都是已知 op");
        let state = apply_ops(default_state(), &request.ops).expect("应用");

        let items = state["items"].as_array().expect("items");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["title"], "第二条");
        assert_eq!(items[1]["title"], "周报");
        assert_eq!(items[1]["status"], "ready");
        assert_eq!(items[1]["tags"], json!(["a", "b"]));
        assert_eq!(items[1]["scheduledAt"], Value::Null);
        assert_eq!(items[1]["url"], Value::Null);

        assert_eq!(state["styles"].as_array().expect("styles").len(), 2);
        assert_eq!(state["styles"][0]["name"], "新风格");

        let metrics = state["metrics"].as_array().expect("metrics");
        assert_eq!(metrics[0]["views"], 0, "负数压到 0");
        assert_eq!(metrics[0]["likes"], 5);
    }

    #[test]
    fn delete_removes_the_item_and_its_metrics() {
        let request = parse_request(
            r#"{"revision":0,"ops":[
                {"op":"add_item","title":"要删的"},
                {"op":"add_item","title":"留着的"}
            ]}"#
            .as_bytes(),
        )
        .expect("解析");
        let state = apply_ops(default_state(), &request.ops).expect("应用");
        let id = state["items"][1]["id"].clone();
        let request = parse_request(
            &serde_json::to_vec(&json!({
                "revision": 0,
                "ops": [
                    {"op": "add_metric", "itemId": id, "views": 1},
                    {"op": "delete_item", "id": id}
                ]
            }))
            .expect("序列化"),
        )
        .expect("解析");
        let state = apply_ops(state, &request.ops).expect("应用");
        assert_eq!(state["items"].as_array().expect("items").len(), 1);
        assert_eq!(state["items"][0]["title"], "留着的");
        assert!(state["metrics"].as_array().expect("metrics").is_empty());
    }
}
