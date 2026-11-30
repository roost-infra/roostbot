//! 工具图片进上下文（多模态，issue #191）。
//!
//! 浏览器的 `browser_take_screenshot`、桌面的截图、以及任何在 `ToolOutput`
//! 里带 `type=image` 制品/内容块的工具，都把图片当作**工具结果**回给模型；
//! 但工具的文本结果只含路径/说明，图片本身不会自动进模型输入。本中间件补上
//! 这一步：
//!
//! 1. `after_tool`：从工具结果里收集图片（`artifact`、content JSON 里的
//!    `type=image` 块、MCP 的 `{type:"image", data, mimeType}` 块）；
//! 2. `before_model`：把上一批工具图片作为**一条追加的 user 消息**附到本步
//!    请求的末尾（请求级，不写回 `ctx.messages`，所以下一轮不会重复发送）；
//! 3. `after_model`：把本回合实际送出的图片数量/字节数写进 `Usage`。
//!
//! ## 预算与降级
//!
//! 每回合最多 [`ImageBudget::max_images`] 张、总字节
//! [`ImageBudget::max_total_bytes`]；单张超过 [`ImageBudget::max_image_bytes`]
//! 或最长边超过 [`ImageBudget::max_edge`] 时优先改用工具给出的缩略图
//! （`thumbnail` / `thumbnail_data`）。没有缩略图或预算不够时**不报错**：
//! 只留一条“路径 + 说明”的文字提示，回合继续跑。
//!
//! Agent 层不做像素解码/转码（不引入图片编解码依赖）：真正的缩放由工具或
//! 上游给出缩略图；这里负责选择与预算。图片是否支持由调用方按模型能力告诉
//! 中间件（[`ImageCapture::with_supports_images`]），不支持时同样只留文字提示。

use std::collections::HashSet;
use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::Value;

use crate::message::{Message, MessageImage};
use crate::middleware::{Flow, Middleware, TurnCtx};
use crate::model::{ModelRequest, ModelResponse};
use crate::tool::ToolOutput;

/// 每回合最多几张进模型输入。
pub const DEFAULT_MAX_IMAGES: usize = 4;
/// 每回合图片总字节预算。
pub const DEFAULT_MAX_TOTAL_BYTES: usize = 8 * 1024 * 1024;
/// 单张图片字节上限。
pub const DEFAULT_MAX_IMAGE_BYTES: usize = 3 * 1024 * 1024;
/// 单张图片最长边（需要缩略图的上限）。
pub const DEFAULT_MAX_EDGE: u32 = 1568;

/// 图片进入模型输入的预算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageBudget {
    pub max_images: usize,
    pub max_total_bytes: usize,
    pub max_image_bytes: usize,
    pub max_edge: u32,
}

impl Default for ImageBudget {
    fn default() -> Self {
        Self {
            max_images: DEFAULT_MAX_IMAGES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            max_image_bytes: DEFAULT_MAX_IMAGE_BYTES,
            max_edge: DEFAULT_MAX_EDGE,
        }
    }
}

impl ImageBudget {
    /// 显式配置四项预算。
    #[must_use]
    pub const fn new(
        max_images: usize,
        max_total_bytes: usize,
        max_image_bytes: usize,
        max_edge: u32,
    ) -> Self {
        Self {
            max_images,
            max_total_bytes,
            max_image_bytes,
            max_edge,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Thumbnail {
    media_type: String,
    data_url: String,
    bytes: usize,
}

/// 从工具结果里解析出的一张图片。
#[derive(Debug, Clone, PartialEq, Eq)]
struct CapturedImage {
    media_type: String,
    data_url: String,
    thumbnail: Option<Thumbnail>,
    path: String,
    description: String,
    width: Option<u32>,
    height: Option<u32>,
    bytes: usize,
    call_id: String,
}

impl CapturedImage {
    fn longest_edge(&self) -> Option<u32> {
        match (self.width, self.height) {
            (Some(width), Some(height)) => Some(width.max(height)),
            _ => None,
        }
    }

    fn label(&self) -> String {
        if !self.description.is_empty() {
            return self.description.clone();
        }
        if !self.path.is_empty() {
            return self.path.clone();
        }
        format!("工具 {} 的图片", self.call_id)
    }

    /// 降级提示里的一行：说明 + 路径 + 原因。
    fn degraded_line(&self, reason: &str) -> String {
        let location = if self.path.is_empty() {
            "无路径".to_owned()
        } else {
            format!("路径 {}", self.path)
        };
        format!(
            "- {}（{}，{} 字节，{reason}）",
            self.label(),
            location,
            self.bytes
        )
    }

    fn message_image(&self, media_type: &str, data_url: &str) -> MessageImage {
        MessageImage {
            media_type: media_type.to_owned(),
            path: self.path.clone(),
            description: self.label(),
            data_url: data_url.to_owned(),
        }
    }
}

#[derive(Debug, Default)]
struct State {
    /// 上次模型请求之后收集、还没送出的图片。
    pending: Vec<CapturedImage>,
    /// 本回合已经送出的图片数量/字节。
    used_images: usize,
    used_bytes: usize,
    /// 本步请求刚送出、等 `after_model` 记进 usage 的图片。
    in_flight_images: u32,
    in_flight_bytes: u64,
}

/// 把工具结果里的图片带进下一个模型请求。
#[derive(Debug)]
pub struct ImageCapture {
    budget: ImageBudget,
    supports_images: bool,
    state: Mutex<State>,
}

impl ImageCapture {
    #[must_use]
    pub fn new(budget: ImageBudget) -> Self {
        Self {
            budget,
            supports_images: true,
            state: Mutex::new(State::default()),
        }
    }

    /// 模型不支持图片输入时设为 `false`：图片只留文字提示，不发上线。
    #[must_use]
    pub fn with_supports_images(mut self, supports_images: bool) -> Self {
        self.supports_images = supports_images;
        self
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 本回合已送出多少张 / 多少字节（测试与装配方观测用）。
    #[must_use]
    pub fn sent(&self) -> (usize, usize) {
        let state = self.state();
        (state.used_images, state.used_bytes)
    }
}

#[async_trait]
impl Middleware for ImageCapture {
    fn name(&self) -> &'static str {
        "image_capture"
    }

    async fn after_tool(
        &self,
        _ctx: &mut TurnCtx<'_>,
        call_id: &str,
        output: &mut ToolOutput,
    ) -> Flow {
        let captured = extract_images(output, call_id);
        if !captured.is_empty() {
            self.state().pending.extend(captured);
        }
        Flow::Continue
    }

    async fn before_model(&self, _ctx: &mut TurnCtx<'_>, request: &mut ModelRequest) -> Flow {
        let pending = {
            let mut state = self.state();
            if state.pending.is_empty() {
                return Flow::Continue;
            }
            std::mem::take(&mut state.pending)
        };

        if pending.is_empty() {
            return Flow::Continue;
        }

        let mut notes = Vec::new();
        let mut images = Vec::new();
        let mut state = self.state();

        if self.supports_images {
            for image in &pending {
                if state.used_images >= self.budget.max_images {
                    notes.push(image.degraded_line("本回合图片数量已达上限"));
                    continue;
                }
                if image.bytes > self.budget.max_image_bytes
                    || image
                        .longest_edge()
                        .is_some_and(|edge| edge > self.budget.max_edge)
                {
                    // 原图超限：优先用工具给的缩略图；没有就只留路径。
                    match image.thumbnail.as_ref() {
                        Some(thumbnail)
                            if state.used_bytes + thumbnail.bytes
                                <= self.budget.max_total_bytes =>
                        {
                            state.used_images += 1;
                            state.used_bytes += thumbnail.bytes;
                            state.in_flight_images = state.in_flight_images.saturating_add(1);
                            state.in_flight_bytes =
                                state.in_flight_bytes.saturating_add(thumbnail.bytes as u64);
                            images.push(
                                image.message_image(&thumbnail.media_type, &thumbnail.data_url),
                            );
                            notes.push(image.degraded_line("原图超限，已改用缩略图"));
                        }
                        _ => notes.push(image.degraded_line("超出单张大小/尺寸上限，已省略原图")),
                    }
                    continue;
                }
                if state.used_bytes + image.bytes > self.budget.max_total_bytes {
                    notes.push(image.degraded_line("本回合图片总字节预算不足"));
                    continue;
                }

                state.used_images += 1;
                state.used_bytes += image.bytes;
                state.in_flight_images = state.in_flight_images.saturating_add(1);
                state.in_flight_bytes = state.in_flight_bytes.saturating_add(image.bytes as u64);
                images.push(image.message_image(&image.media_type, &image.data_url));
            }
        } else {
            for image in &pending {
                notes.push(image.degraded_line("当前模型不支持图片输入，已忽略"));
            }
        }
        drop(state);

        if images.is_empty() && notes.is_empty() {
            return Flow::Continue;
        }

        let mut text = if self.supports_images {
            format!(
                "以下是工具返回的图片（本回合最多 {} 张 / {} 字节；超出部分只保留路径）。",
                self.budget.max_images, self.budget.max_total_bytes
            )
        } else {
            format!(
                "当前模型不支持图片输入，已忽略 {} 张工具图片（只保留路径/说明）。",
                pending.len()
            )
        };
        if !notes.is_empty() {
            text.push('\n');
            text.push_str(&notes.join("\n"));
        }
        // 只追加到**本步请求**：`ctx.messages` 不变，下一轮不会重复发送同一张图。
        request
            .messages
            .push(Message::user_with_images(text, images));
        Flow::Continue
    }

    async fn after_model(&self, _ctx: &mut TurnCtx<'_>, response: &mut ModelResponse) -> Flow {
        let mut state = self.state();
        if state.in_flight_images > 0 || state.in_flight_bytes > 0 {
            response.usage.image_count = response
                .usage
                .image_count
                .saturating_add(state.in_flight_images);
            response.usage.image_bytes = response
                .usage
                .image_bytes
                .saturating_add(state.in_flight_bytes);
            state.in_flight_images = 0;
            state.in_flight_bytes = 0;
        }
        Flow::Continue
    }

    async fn after_turn(&self, _ctx: &TurnCtx<'_>) {
        let mut state = self.state();
        state.pending.clear();
        state.in_flight_images = 0;
        state.in_flight_bytes = 0;
    }
}

/// 从工具结果里收集所有图片。
///
/// 支持的形状（都容忍缺字段、坏 base64 直接跳过）：
/// - `artifact: {"type":"image","data":"data:image/png;base64,…", "path":…}`；
/// - `artifact.images[*]` / `artifact.artifact` 里的同一形状；
/// - content JSON 里的 MCP 块 `{ "type":"image", "data":"…", "mimeType":"image/png" }`；
/// - content JSON 顶层就是图片对象（或 `artifact` 键）。
fn extract_images(output: &ToolOutput, call_id: &str) -> Vec<CapturedImage> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    if let Some(artifact) = &output.artifact {
        collect_value(artifact, call_id, "", &mut found, &mut seen);
    }
    if let Ok(content) = serde_json::from_str::<Value>(&output.content) {
        collect_content(&content, call_id, &mut found, &mut seen);
    }
    found
}

fn collect_content(
    value: &Value,
    call_id: &str,
    found: &mut Vec<CapturedImage>,
    seen: &mut HashSet<String>,
) {
    let Some(object) = value.as_object() else {
        collect_value(value, call_id, "", found, seen);
        return;
    };

    // MCP `tools/call` 的结果：`content: [{type:"text"}, {type:"image"}]`。
    if let Some(blocks) = object.get("content").and_then(Value::as_array) {
        let description = blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        for block in blocks {
            collect_value(block, call_id, &description, found, seen);
        }
        return;
    }

    if let Some(artifact) = object.get("artifact") {
        collect_value(artifact, call_id, "", found, seen);
    }
    collect_value(value, call_id, "", found, seen);
}

fn collect_value(
    value: &Value,
    call_id: &str,
    inherited_description: &str,
    found: &mut Vec<CapturedImage>,
    seen: &mut HashSet<String>,
) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_value(item, call_id, inherited_description, found, seen);
            }
        }
        Value::Object(object) => {
            if let Some(images) = object.get("images").and_then(Value::as_array) {
                for image in images {
                    collect_value(image, call_id, inherited_description, found, seen);
                }
            }
            if let Some(image) = image_from_object(object, call_id, inherited_description)
                && seen.insert(image.data_url.clone())
            {
                found.push(image);
            }
            // `content` / `artifact` 之外的嵌套对象不是图片，不递归（避免误读任意 JSON）。
        }
        _ => {}
    }
}

fn image_from_object(
    object: &serde_json::Map<String, Value>,
    call_id: &str,
    inherited_description: &str,
) -> Option<CapturedImage> {
    let kind = object
        .get("type")
        .or_else(|| object.get("kind"))
        .and_then(Value::as_str);
    let looks_like_image = matches!(kind, Some("image" | "screenshot"));
    let data = object
        .get("data_url")
        .or_else(|| object.get("data"))
        .or_else(|| object.get("base64"))
        .and_then(Value::as_str);
    if !looks_like_image && data.is_none() {
        return None;
    }
    if !looks_like_image && object.get("media_type").is_none() && object.get("mimeType").is_none() {
        return None;
    }

    let mime_hint = object
        .get("media_type")
        .or_else(|| object.get("mime_type"))
        .or_else(|| object.get("mimeType"))
        .and_then(Value::as_str);
    let data = data?;
    let (media_type, data_url, bytes) = normalize_data_url(data, mime_hint)?;

    let path = object
        .get("path")
        .or_else(|| object.get("file_path"))
        .or_else(|| object.get("filename"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let description = object
        .get("description")
        .or_else(|| object.get("alt"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .unwrap_or(inherited_description)
        .to_owned();
    let width = object.get("width").and_then(Value::as_u64).and_then(to_u32);
    let height = object
        .get("height")
        .and_then(Value::as_u64)
        .and_then(to_u32);
    let thumbnail = object
        .get("thumbnail")
        .or_else(|| object.get("thumbnail_data"))
        .and_then(Value::as_str)
        .and_then(|data| normalize_data_url(data, mime_hint))
        .map(|(media_type, data_url, bytes)| Thumbnail {
            media_type,
            data_url,
            bytes,
        });

    Some(CapturedImage {
        media_type,
        data_url,
        thumbnail,
        path,
        description,
        width,
        height,
        bytes,
        call_id: call_id.to_owned(),
    })
}

/// `data:<mime>;base64,<payload>`（或裸 base64）→ 规范 data URL、MIME、解码后字节数。
fn normalize_data_url(raw: &str, mime_hint: Option<&str>) -> Option<(String, String, usize)> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let (media_type, payload) = if let Some(rest) = raw.strip_prefix("data:") {
        let (header, payload) = rest.split_once(',')?;
        let media_type = header.strip_suffix(";base64")?.to_ascii_lowercase();
        (media_type, payload)
    } else {
        let media_type = mime_hint
            .filter(|mime| supported_mime(mime))
            .unwrap_or("image/png")
            .to_ascii_lowercase();
        (media_type, raw)
    };
    if !supported_mime(&media_type) {
        return None;
    }
    let bytes = decoded_len(payload);
    if bytes == 0 {
        return None;
    }
    let data_url = if raw.starts_with("data:") {
        raw.to_owned()
    } else {
        format!("data:{media_type};base64,{payload}")
    };
    Some((media_type, data_url, bytes))
}

fn supported_mime(media_type: &str) -> bool {
    matches!(
        media_type.to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/webp"
    )
}

/// base64 payload 解码后的字节数（只需要做预算，不解码内容）。
fn decoded_len(payload: &str) -> usize {
    let trimmed = payload.trim_end_matches('=');
    trimmed.len().saturating_mul(3) / 4
}

fn to_u32(value: u64) -> Option<u32> {
    u32::try_from(value).ok()
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;

    use async_trait::async_trait;
    use roostbot_core::{RunId, ThreadId};
    use serde_json::json;

    use super::*;
    use crate::engine::Engine;
    use crate::event::AgentEvent;
    use crate::message::ToolCall;
    use crate::model::Usage;
    use crate::sink::MemorySink;
    use crate::tool::{Tool, ToolError, ToolRegistry, ToolSpec};

    fn image_artifact(data: &str) -> Value {
        json!({
            "type": "image",
            "media_type": "image/png",
            "data": data,
            "path": ".agents/screenshots/shot.png",
            "description": "登录页截图",
            "width": 1280,
            "height": 720,
        })
    }

    fn data_url(bytes: usize) -> String {
        format!("data:image/png;base64,{}", "A".repeat(bytes))
    }

    fn ctx(sink: &MemorySink) -> TurnCtx<'_> {
        TurnCtx::new(
            crate::event::AgentScope::root(ThreadId::now(), RunId::now()),
            vec![Message::user("hi")],
            sink,
        )
    }

    fn request() -> ModelRequest {
        ModelRequest {
            system: None,
            messages: vec![Message::user("hi")],
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: None,
        }
    }

    /// 工具 artifact 里的图片被收集；MCP `content` 里的 image 块也认。
    #[test]
    fn images_are_collected_from_artifacts_and_mcp_content() {
        let output = ToolOutput {
            content: json!({
                "content": [
                    {"type": "text", "text": "Took a screenshot"},
                    {"type": "image", "data": "REVG", "mimeType": "image/png"},
                ]
            })
            .to_string(),
            preview: "截图".to_owned(),
            events: Vec::new(),
            artifact: Some(image_artifact("QUJD")),
        };
        let images = extract_images(&output, "call-1");
        assert_eq!(images.len(), 2, "artifact 与 content 各一张（内容不同）");
        assert!(images.iter().all(|image| image.media_type == "image/png"));
        assert!(images.iter().any(|image| image.description == "登录页截图"));
        assert_eq!(images[0].bytes, 3, "QUJD → 3 字节");
    }

    /// 单张超限但有缩略图：送缩略图，不送原图。
    #[tokio::test]
    async fn oversized_image_falls_back_to_its_thumbnail() {
        let capture = ImageCapture::new(ImageBudget::new(4, 1024, 16, 2000));
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        let mut output = ToolOutput {
            content: "big".to_owned(),
            preview: String::new(),
            events: Vec::new(),
            artifact: Some(json!({
                "type": "image",
                "media_type": "image/png",
                "data": data_url(100),
                "thumbnail": data_url(8),
                "path": "shot.png",
            })),
        };
        capture.after_tool(&mut ctx, "call-1", &mut output).await;

        let mut request = request();
        capture.before_model(&mut ctx, &mut request).await;
        let user = request.messages.last().expect("追加了图片消息");
        let parts = user.wire_content();
        let parts = parts.as_array().expect("有图必须是 content parts");
        assert_eq!(parts[1]["image_url"]["url"], json!(data_url(8)));
        assert!(user.content.contains("缩略图"));
    }

    /// 超限且没有缩略图：只留路径文字，不炸上下文。
    #[tokio::test]
    async fn oversized_image_without_thumbnail_degrades_to_path_text() {
        let capture = ImageCapture::new(ImageBudget::new(4, 1024, 16, 2000));
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        let mut output = ToolOutput {
            content: String::new(),
            preview: String::new(),
            events: Vec::new(),
            artifact: Some(json!({
                "type": "image",
                "media_type": "image/png",
                "data": data_url(100),
                "path": "shot.png",
                "description": "大图",
            })),
        };
        capture.after_tool(&mut ctx, "call-1", &mut output).await;

        let mut request = request();
        capture.before_model(&mut ctx, &mut request).await;
        let user = request.messages.last().expect("追加了降级提示");
        assert!(
            matches!(user.wire_content(), Value::String(_)),
            "没有图片时 content 仍是字符串"
        );
        assert!(user.content.contains("已省略原图"));
        assert!(user.content.contains("shot.png"));
        assert_eq!(capture.sent(), (0, 0));
    }

    /// 每回合张数预算：第二张只留路径。
    #[tokio::test]
    async fn per_turn_image_count_budget_is_enforced() {
        let capture = ImageCapture::new(ImageBudget::new(1, 1024 * 1024, 1024 * 1024, 2000));
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        for (index, name) in ["a.png", "b.png"].iter().enumerate() {
            let mut output = ToolOutput {
                content: String::new(),
                preview: String::new(),
                events: Vec::new(),
                artifact: Some(json!({
                    "type": "image",
                    "media_type": "image/png",
                    "data": format!("data:image/png;base64,{}", "QUJD".repeat(index + 1)),
                    "path": name,
                })),
            };
            capture
                .after_tool(&mut ctx, &format!("call-{index}"), &mut output)
                .await;
        }

        let mut request = request();
        capture.before_model(&mut ctx, &mut request).await;
        let user = request.messages.last().expect("追加了图片消息");
        let parts = user.wire_content();
        assert_eq!(
            parts.as_array().map(Vec::len),
            Some(2),
            "只有 text + 一张图"
        );
        assert!(user.content.contains("b.png"));
        assert!(user.content.contains("数量已达上限"));
        assert_eq!(capture.sent().0, 1);
    }

    /// 总字节预算：第一张把预算吃满，第二张降级。
    #[tokio::test]
    async fn per_turn_byte_budget_is_enforced() {
        let capture = ImageCapture::new(ImageBudget::new(8, 10, 1024, 2000));
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        for (index, name) in ["a.png", "b.png"].iter().enumerate() {
            let mut output = ToolOutput {
                content: String::new(),
                preview: String::new(),
                events: Vec::new(),
                artifact: Some(json!({
                    "type": "image",
                    "media_type": "image/png",
                    "data": data_url(8),
                    "path": name,
                })),
            };
            capture
                .after_tool(&mut ctx, &format!("call-{index}"), &mut output)
                .await;
        }
        let mut request = request();
        capture.before_model(&mut ctx, &mut request).await;
        let user = request.messages.last().expect("追加了图片消息");
        assert_eq!(user.images.len(), 1);
        assert!(user.content.contains("总字节预算不足"));
        assert!(user.content.contains("b.png"));
    }

    /// 模型不支持图片：不产生 image part，结果里明确标注。
    #[tokio::test]
    async fn unsupported_model_degrades_to_a_text_note() {
        let capture = ImageCapture::new(ImageBudget::default()).with_supports_images(false);
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        let mut output = ToolOutput {
            content: String::new(),
            preview: String::new(),
            events: Vec::new(),
            artifact: Some(image_artifact("QUJD")),
        };
        capture.after_tool(&mut ctx, "call-1", &mut output).await;

        let mut request = request();
        capture.before_model(&mut ctx, &mut request).await;
        let user = request.messages.last().expect("追加了降级提示");
        assert!(user.images.is_empty(), "不支持图片时不产生 image part");
        assert!(matches!(user.wire_content(), Value::String(_)));
        assert!(user.content.contains("不支持图片输入"));
        assert!(user.content.contains("登录页截图"));
        assert_eq!(capture.sent(), (0, 0));
    }

    /// 送出的图片数量/字节数进本步 usage（引擎会再加进回合汇总）。
    #[tokio::test]
    async fn sent_images_are_reported_in_usage() {
        let capture = ImageCapture::new(ImageBudget::default());
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        let mut output = ToolOutput {
            content: String::new(),
            preview: String::new(),
            events: Vec::new(),
            artifact: Some(image_artifact("QUJD")),
        };
        capture.after_tool(&mut ctx, "call-1", &mut output).await;

        let mut request = request();
        capture.before_model(&mut ctx, &mut request).await;
        let mut response = ModelResponse::default();
        capture.after_model(&mut ctx, &mut response).await;
        assert_eq!(response.usage.image_count, 1);
        assert_eq!(response.usage.image_bytes, 3);
    }

    /// 端到端（fake model）：截图工具结果 → 下一次模型请求带 image_url。
    #[tokio::test]
    async fn screenshot_reaches_the_next_model_request() {
        #[derive(Debug)]
        struct ScreenshotTool;

        #[async_trait]
        impl Tool for ScreenshotTool {
            fn spec(&self) -> ToolSpec {
                ToolSpec::from_schema::<serde_json::Value>("screenshot", "截图")
            }

            async fn call(
                &self,
                _ctx: &crate::tool::ToolCtx,
                _args: Value,
            ) -> Result<ToolOutput, ToolError> {
                Ok(ToolOutput::text("已截图").with_artifact(image_artifact("QUJD")))
            }
        }

        #[derive(Debug)]
        struct RecordingModel {
            responses: Mutex<VecDeque<ModelResponse>>,
            requests: Mutex<Vec<ModelRequest>>,
        }

        #[async_trait]
        impl crate::model::Model for RecordingModel {
            async fn complete(
                &self,
                request: &ModelRequest,
            ) -> Result<ModelResponse, crate::model::ModelError> {
                self.requests
                    .lock()
                    .expect("锁未被毒化")
                    .push(request.clone());
                self.responses
                    .lock()
                    .expect("锁未被毒化")
                    .pop_front()
                    .ok_or_else(|| crate::model::ModelError::Upstream("脚本已耗尽".to_owned()))
            }
        }

        let model = Arc::new(RecordingModel {
            responses: Mutex::new(VecDeque::from(vec![
                ModelResponse {
                    tool_calls: vec![ToolCall {
                        id: "c1".to_owned(),
                        name: "screenshot".to_owned(),
                        args: json!({}),
                    }],
                    usage: Usage::default(),
                    ..ModelResponse::default()
                },
                ModelResponse {
                    text: Some("看到了".to_owned()),
                    usage: Usage::default(),
                    ..ModelResponse::default()
                },
            ])),
            requests: Mutex::new(Vec::new()),
        });

        let registry = ToolRegistry::new();
        registry.register(Arc::new(ScreenshotTool));
        let mut chain = crate::middleware::MiddlewareChain::new();
        chain.push(Arc::new(ImageCapture::new(ImageBudget::default())));
        let engine = Engine::new(model.clone(), Arc::new(registry), chain, 3);
        let sink = MemorySink::default();
        let mut ctx = ctx(&sink);
        engine.run(&mut ctx).await.expect("回合完成");

        let requests = model.requests.lock().expect("锁未被毒化");
        assert_eq!(requests.len(), 2);
        let second = &requests[1];
        let last_user = second
            .messages
            .iter()
            .rev()
            .find(|message| message.role == crate::message::Role::User)
            .expect("有 user 消息");
        let parts = last_user.wire_content();
        let parts = parts.as_array().expect("图片必须变成 content parts");
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(
            parts[1]["image_url"]["url"],
            json!("data:image/png;base64,QUJD")
        );

        let finished = sink.events().into_iter().find_map(|event| match event {
            AgentEvent::RunFinished { usage, .. } => Some(usage),
            _ => None,
        });
        let usage = finished.expect("有 RunFinished");
        assert_eq!(usage.image_count, 1);
        assert_eq!(usage.image_bytes, 3);
    }
}
