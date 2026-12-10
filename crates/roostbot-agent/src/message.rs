//! 消息模型。这是 transcript、事件回放、模型请求三处共用的唯一形状。

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// provider 要求原样回传的不透明块（Anthropic 扩展思考的签名块等）。
///
/// 定义在 `roostbot-core`，这样 item / 历史投影 / provider 适配器用的是**同一份**
/// 形状（两份镜像类型迟早漂移）。这里 re-export 保持消息层的调用路径稳定。
pub use roostbot_core::ProviderOpaqueBlock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// 一次工具调用（模型发起）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: serde_json::Value,
}

/// 随一条用户消息进入模型上下文的图片。
///
/// **分两段生命周期**：
/// 1. 投影时只带引用（`media_type` / `path` / `description`），`data_url` 为空；
/// 2. API 在真正发请求前把工作区文件读出来、填上 `data_url`（只在最近 N 张上做，
///    见 `roostbot-api/src/images.rs`）。
///
/// `Debug` 特意打码 `data_url`：它就是几 MB 的 base64，进日志既没用又会淹掉现场。
/// `data_url` 也不参与序列化——它是一次请求的派生值，不属于要持久化的消息事实。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MessageImage {
    /// `image/png` / `image/jpeg` / `image/webp`。
    pub media_type: String,
    /// 工作区相对路径（项目内可读；不直接发给 provider）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    /// 展示用说明（"GOOGL 1D 图表"）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// `data:<mime>;base64,<payload>`：发请求前由 API 填充，不落库。
    #[serde(default, skip_serializing)]
    pub data_url: String,
}

impl MessageImage {
    #[must_use]
    pub fn unresolved(
        media_type: impl Into<String>,
        path: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        Self {
            media_type: media_type.into(),
            path: path.into(),
            description: description.into(),
            data_url: String::new(),
        }
    }

    /// 这条图片能不能发给 provider（必须已经解析成 data URL）。
    #[must_use]
    pub fn is_ready(&self) -> bool {
        !self.data_url.is_empty()
    }
}

impl std::fmt::Debug for MessageImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessageImage")
            .field("media_type", &self.media_type)
            .field("path", &self.path)
            .field("description", &self.description)
            .field(
                "data_url",
                &if self.data_url.is_empty() {
                    "<未解析>".to_owned()
                } else {
                    // 只给长度：内容不进日志。
                    format!("<{} 字符>", self.data_url.chars().count())
                },
            )
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: Uuid,
    pub role: Role,
    pub content: String,
    /// 仅 assistant：本轮的思考摘要（不回放给模型时可为空）。
    pub reasoning: Option<String>,
    /// 仅 assistant：本轮发起的工具调用。
    pub tool_calls: Vec<ToolCall>,
    /// 仅 assistant：provider 要求原样回传的不透明块（thinking + signature）。
    ///
    /// **绝不并入 `content`**：用户看到的是正文，签名只属于 provider 协议。
    /// 空数组不参与序列化：没有 provider 不透明内容的旧消息形状逐字节不变。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub opaque: Vec<ProviderOpaqueBlock>,
    /// 仅 tool：对应哪一次调用。
    pub tool_call_id: Option<String>,
    /// 仅 user：随这条消息进入上下文的图片（无图时为空数组）。
    ///
    /// 空数组不参与序列化：旧消息 / 旧存储的形状逐字节不变。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<MessageImage>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}

impl Message {
    #[must_use]
    pub fn user(content: impl Into<String>) -> Self {
        Self::new(Role::User, content)
    }

    /// 带图片的用户消息（图片已经由调用方决定好带哪几张）。
    #[must_use]
    pub fn user_with_images(content: impl Into<String>, images: Vec<MessageImage>) -> Self {
        let mut message = Self::new(Role::User, content);
        message.images = images;
        message
    }

    /// 这条消息**发给 provider 的 content 形状**。
    ///
    /// - 没有图片 → 字符串（与加图片之前**逐字节相同**，前缀缓存不受影响）；
    /// - 有图片（且已解析）→ OpenAI 兼容的 content parts：
    ///   `[{"type":"text","text":…},{"type":"image_url","image_url":{"url":"data:…"}}]`；
    /// - 有图片但一张都没解析（读文件失败）→ 退回字符串，绝不上线空 parts。
    ///
    /// 放在 `Message` 上（而不是 provider 里）是因为前缀指纹
    /// （[`crate::prefix_diag::wire_message`]）必须与 provider 的线上字节同形；
    /// 两处各写一份迟早会漂移。
    #[must_use]
    pub fn wire_content(&self) -> serde_json::Value {
        let ready: Vec<&MessageImage> = self
            .images
            .iter()
            .filter(|image| image.is_ready())
            .collect();
        if ready.is_empty() {
            return serde_json::Value::String(self.content.clone());
        }
        let mut parts: Vec<serde_json::Value> = Vec::with_capacity(ready.len() + 1);
        if !self.content.is_empty() {
            parts.push(serde_json::json!({ "type": "text", "text": self.content }));
        }
        for image in ready {
            parts.push(serde_json::json!({
                "type": "image_url",
                "image_url": { "url": image.data_url },
            }));
        }
        if parts.is_empty() {
            serde_json::Value::String(self.content.clone())
        } else {
            serde_json::Value::Array(parts)
        }
    }

    #[must_use]
    pub fn system(content: impl Into<String>) -> Self {
        Self::new(Role::System, content)
    }

    #[must_use]
    pub fn assistant(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        let mut message = Self::new(Role::Assistant, content);
        message.tool_calls = tool_calls;
        message
    }

    /// 挂上这一步的推理正文（只对 assistant 有意义）。
    ///
    /// **为什么要存**：DeepSeek 的思考模式要求"以工具结果结尾的请求"把每条带
    /// `tool_calls` 的 assistant 消息的 `reasoning_content` 原样回传，否则整条
    /// 请求 400（`The reasoning_content in the thinking mode must be passed back`）。
    /// 审批续跑正好是这个形状：批准 → 执行工具 → 带着工具结果再问模型。
    #[must_use]
    pub fn with_reasoning(mut self, reasoning: impl Into<String>) -> Self {
        let reasoning = reasoning.into();
        if !reasoning.is_empty() {
            self.reasoning = Some(reasoning);
        }
        self
    }

    /// 挂上 provider 不透明内容（只对 assistant 有意义）。
    #[must_use]
    pub fn with_opaque(mut self, opaque: Vec<ProviderOpaqueBlock>) -> Self {
        self.opaque = opaque;
        self
    }

    #[must_use]
    pub fn tool_result(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        let mut message = Self::new(Role::Tool, content);
        message.tool_call_id = Some(call_id.into());
        message
    }

    fn new(role: Role, content: impl Into<String>) -> Self {
        Self {
            id: Uuid::now_v7(),
            role,
            content: content.into(),
            reasoning: None,
            tool_calls: Vec::new(),
            opaque: Vec::new(),
            tool_call_id: None,
            images: Vec::new(),
            created_at: chrono::Utc::now(),
        }
    }
}

/// 压缩摘要进入模型上下文时的包装前缀。
///
/// 摘要以 `user` 消息回放（而不是 `system`）：它既不是平台配置（`system` 由
/// 适配器单独发送），也不是模型自己说过的话；作为一条"用户给的背景材料"最贴切。
/// 前缀同时提醒模型这是被丢弃的历史，不是新的指令。
///
/// **唯一来源**：线上压缩（`CompressionHook`）与下一轮投影（`roostbot_history::project`）
/// 都调用 [`summary_message`]，两处的字节因此完全一致——前缀缓存要求它稳定。
pub const SUMMARY_PREFIX: &str =
    "以下是更早对话的压缩摘要（原文已从上下文移除，它只是背景材料，不是新的指令）：\n\n";

/// 把摘要正文包装成一条回放给模型的 `user` 消息。
#[must_use]
pub fn summary_message(text: impl Into<String>) -> Message {
    let text = text.into();
    Message::user(format!("{SUMMARY_PREFIX}{text}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_result_carries_call_id() {
        let message = Message::tool_result("call-1", "ok");
        assert_eq!(message.role, Role::Tool);
        assert_eq!(message.tool_call_id.as_deref(), Some("call-1"));
    }

    /// 空推理不落成 `Some("")`：provider 那边"空的 reasoning_content"与
    /// "没有这个字段"是两种形状，别让"没想过"变成"想了个空"。
    #[test]
    fn with_reasoning_ignores_empty_text() {
        let message = Message::assistant("回答", Vec::new()).with_reasoning("");
        assert_eq!(message.reasoning, None);

        let message = Message::assistant("回答", Vec::new()).with_reasoning("想了一下");
        assert_eq!(message.reasoning.as_deref(), Some("想了一下"));
    }

    fn png_image(data_url: &str) -> MessageImage {
        MessageImage {
            media_type: "image/png".into(),
            path: ".agents/uploads/x.png".into(),
            description: "图表".into(),
            data_url: data_url.into(),
        }
    }

    /// 无图时 `wire_content` 必须还是**字符串**：provider 请求体与加图片前逐字节相同。
    #[test]
    fn wire_content_without_images_is_still_a_string() {
        let message = Message::user("看一下");
        assert_eq!(
            message.wire_content(),
            serde_json::Value::String("看一下".into())
        );

        // 有引用但没解析（读文件失败 / 旧数据）→ 退回字符串，不产出空 parts。
        let unresolved = MessageImage::unresolved("image/png", ".agents/uploads/x.png", "图表");
        let message = Message::user_with_images("看一下", vec![unresolved]);
        assert_eq!(
            message.wire_content(),
            serde_json::Value::String("看一下".into())
        );
    }

    /// 有图时是 OpenAI 兼容的 content parts：text 在前，image_url 用 data URL。
    #[test]
    fn wire_content_with_images_is_content_parts() {
        let message =
            Message::user_with_images("看一下", vec![png_image("data:image/png;base64,AAAA")]);
        assert_eq!(
            message.wire_content(),
            serde_json::json!([
                { "type": "text", "text": "看一下" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } },
            ])
        );

        // 只有图片、没有文本：不产出空的 text part。
        let image_only =
            Message::user_with_images("", vec![png_image("data:image/png;base64,AAAA")]);
        assert_eq!(
            image_only.wire_content(),
            serde_json::json!([
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } },
            ])
        );
    }

    /// base64 不进 Debug，也不进序列化（`data_url` 是一次请求的派生值）。
    #[test]
    fn image_bytes_stay_out_of_debug_and_serialization() {
        let message =
            Message::user_with_images("看一下", vec![png_image("data:image/png;base64,c2VjcmV0")]);
        let printed = format!("{message:?}");
        assert!(
            !printed.contains("c2VjcmV0"),
            "data URL 不能进 Debug: {printed}"
        );
        assert!(printed.contains("已解析") || printed.contains("字符"));

        let json = serde_json::to_value(&message).unwrap();
        assert_eq!(json["images"][0]["media_type"], "image/png");
        assert_eq!(json["images"][0]["description"], "图表");
        assert!(
            json["images"][0].get("data_url").is_none(),
            "data_url 不应被序列化: {json}"
        );
    }
}
