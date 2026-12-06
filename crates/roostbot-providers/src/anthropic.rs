//! Anthropic Messages API 适配器（Claude 直连，以及自称兼容 Messages API 的网关）。
//!
//! 为什么手写而不引 SDK：`async-openai` 只覆盖 chat-completions，而 Messages API
//! 的差异是结构性的——`content` 是 block 数组、`system` 是顶层字段、流式用带名字的
//! SSE 事件（`message_start` / `content_block_delta` / `message_delta`）、思维链是
//! 独立的 `thinking` block。硬套一层"OpenAI 形状转换"会把这些差异藏起来，出问题时
//! 更难定位（见 `docs/contracts/model-layer.md` §1 的选型结论）。
//!
//! 传输层不自己写：HTTP 用 crate 统一的 `reqwest` client（含
//! `ROOSTBOT_PROVIDER_NO_PROXY` 口径），SSE 分帧用 `eventsource-stream`
//! （`async-openai` 的传递依赖，不引入新包）。本文件只做三件事：
//!
//! 1. `ModelRequest` → Messages 请求体；
//! 2. 响应体 / SSE 事件 → `ModelResponse`（含 usage 归一与工具调用拼装）；
//! 3. 失败 → [`ModelError`]（重试分类与 openai 适配器同一口径）。

use async_trait::async_trait;
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use roostbot_agent::message::{Message, ProviderOpaqueBlock, Role, ToolCall};
use roostbot_agent::model::{
    Model, ModelError, ModelRequest, ModelResponse, PieceSink, RetryReason, StreamPiece, Usage,
};
use serde::Deserialize;
use serde_json::{Value, json};

/// 不传版本头 Anthropic 会直接 400，所以它属于"协议形状"而不是可选配置。
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// 连接配置。`Debug` 会把 api_key 打码——它绝不能出现在日志里。
#[derive(Clone)]
pub struct AnthropicCompatConfig {
    /// 允许写成 `https://api.anthropic.com` 或 `.../v1`（后者见
    /// `docs/contracts/model-catalog.md` 的既有清单形状），拼接见 [`messages_endpoint`]。
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// 上层没有给 `ModelRequest::max_output_tokens` 时的输出上限。
    pub max_tokens: u32,
    /// 额外 HTTP 头：网关鉴权、`anthropic-beta` 之类。
    pub extra_headers: Vec<(String, String)>,
    /// 透传的额外顶层字段（`thinking`、`top_k`、`metadata`…）。
    pub extra: Value,
    /// 是否给请求打 `cache_control` 缓存断点（默认开；见 [`prompt_cache_from_env`]）。
    pub prompt_cache: bool,
}

impl AnthropicCompatConfig {
    #[must_use]
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            model: model.into(),
            // Anthropic 必须显式给 max_tokens；8192 是各代 Claude 都接受的值，
            // 比"猜一个 4096"更不容易截断长回答。
            max_tokens: 8192,
            extra_headers: Vec::new(),
            extra: Value::Null,
            prompt_cache: true,
        }
    }

    #[must_use]
    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    #[must_use]
    pub fn with_extra_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    #[must_use]
    pub fn with_extra(mut self, extra: Value) -> Self {
        self.extra = extra;
        self
    }
}

impl std::fmt::Debug for AnthropicCompatConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnthropicCompatConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &redact(&self.api_key))
            .field("model", &self.model)
            .field("max_tokens", &self.max_tokens)
            .field(
                "extra_headers",
                &self
                    .extra_headers
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

/// 与 `openai::redact` 同一口径：只说"有没有、多长"，永不打印内容。
fn redact(secret: &str) -> String {
    if secret.is_empty() {
        "<未设置>".to_owned()
    } else {
        format!("<已设置 {} 字符>", secret.chars().count())
    }
}

/// `base_url` 收敛成 Messages 端点，两种常见写法都行。
///
/// 模型清单里 Anthropic 的 `base_url` 历来带 `/v1`（`https://api.anthropic.com/v1`），
/// 而官方文档给的是不带 `/v1` 的形式。这里两种都接受：少一条"部署时记得别带 /v1"
/// 的隐性规则，比让线上 404 一次便宜。
fn messages_endpoint(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        format!("{trimmed}/messages")
    } else {
        format!("{trimmed}/v1/messages")
    }
}

/// 提示词缓存的开关（`ROOSTBOT_ANTHROPIC_PROMPT_CACHE=0|false|no` 关掉）。
///
/// **默认开**：不打点就一次都命中不了（Anthropic 要求显式 `cache_control`），
/// 而打点的代价只是"缓存写入按 1.25 倍计费"——缓存读则是 0.1 倍。
/// 低于最小可缓存长度（Sonnet/Opus 1024、Haiku 2048 token）时上游会直接忽略，
/// 不会报错。
///
/// 关掉它的场景：一次性短请求（永远不读缓存，只付写入溢价）。
#[must_use]
pub fn prompt_cache_from_env() -> bool {
    !matches!(
        std::env::var("ROOSTBOT_ANTHROPIC_PROMPT_CACHE")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("0" | "false" | "no" | "off")
    )
}

/// 一个可缓存文本块。
fn text_block(text: &str, cache: bool) -> Value {
    if cache {
        json!({ "type": "text", "text": text, "cache_control": ephemeral() })
    } else {
        json!({ "type": "text", "text": text })
    }
}

/// `cache_control` 的固定形状（5 分钟 TTL）。
fn ephemeral() -> Value {
    json!({ "type": "ephemeral" })
}

/// 把请求里的 `cache_control` 断点裁到 `budget` 个以内。
///
/// 让位顺序（先让"我们自动加的"）：最后一条消息的尾块 → 最后一个工具 → system。
/// `extra` 里手动写的断点（例如自定义 system 块）优先级最高，不会被裁。
fn trim_cache_breakpoints(body: &mut Value, budget: usize) {
    fn count(value: &Value) -> usize {
        match value {
            Value::Object(map) => {
                usize::from(map.contains_key("cache_control"))
                    + map.values().map(count).sum::<usize>()
            }
            Value::Array(items) => items.iter().map(count).sum(),
            _ => 0,
        }
    }
    let mut excess = count(body).saturating_sub(budget);
    if excess == 0 {
        return;
    }
    // 1) 最后一条消息的最后一个块
    if let Some(last_block) = body["messages"]
        .as_array_mut()
        .and_then(|messages| messages.last_mut())
        .and_then(|message| message["content"].as_array_mut())
        .and_then(|blocks| blocks.last_mut())
        && let Some(map) = last_block.as_object_mut()
        && map.remove("cache_control").is_some()
    {
        excess -= 1;
    }
    if excess == 0 {
        return;
    }
    // 2) 最后一个工具
    if let Some(last_tool) = body["tools"]
        .as_array_mut()
        .and_then(|tools| tools.last_mut())
        && let Some(map) = last_tool.as_object_mut()
        && map.remove("cache_control").is_some()
    {
        excess -= 1;
    }
    if excess == 0 {
        return;
    }
    // 3) system 的最后一块
    if let Some(last_system) = body["system"]
        .as_array_mut()
        .and_then(|blocks| blocks.last_mut())
        && let Some(map) = last_system.as_object_mut()
    {
        let _ = map.remove("cache_control");
    }
}

pub struct AnthropicCompatModel {
    client: reqwest::Client,
    endpoint: String,
    /// 请求头在**构造期**装好：坏头名/坏密钥在这一步失败，不拖到第一次请求。
    headers: HeaderMap,
    model: String,
    max_tokens: u32,
    extra: Value,
    /// 打不打 `cache_control` 断点（Anthropic 的提示词缓存必须**显式**声明，
    /// 不打点则永远不会命中，`cache_read_input_tokens` 恒为 0）。
    prompt_cache: bool,
}

impl std::fmt::Debug for AnthropicCompatModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // 故意不打 endpoint / headers：前者可能含网关内网地址，后者含密钥。
        f.debug_struct("AnthropicCompatModel")
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl AnthropicCompatModel {
    pub fn new(config: &AnthropicCompatConfig) -> Result<Self, ModelError> {
        if config.model.trim().is_empty() {
            return Err(ModelError::Config("model 不能为空".to_owned()));
        }
        let mut headers = HeaderMap::new();
        // Anthropic 用 `x-api-key` 而不是 `Authorization: Bearer`；写错头是
        // 401 而不是"模型没反应"，所以这里显式构造并在构造期校验。
        let api_key = HeaderValue::from_str(&config.api_key)
            .map_err(|err| ModelError::Config(format!("非法 api_key: {err}")))?;
        headers.insert(HeaderName::from_static("x-api-key"), api_key);
        headers.insert(
            HeaderName::from_static("anthropic-version"),
            HeaderValue::from_static(ANTHROPIC_VERSION),
        );
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        for (name, value) in &config.extra_headers {
            let header = HeaderName::from_bytes(name.as_bytes())
                .map_err(|err| ModelError::Config(format!("非法请求头名 {name}: {err}")))?;
            let value = HeaderValue::from_str(value)
                .map_err(|err| ModelError::Config(format!("非法请求头值 {name}: {err}")))?;
            headers.insert(header, value);
        }
        Ok(Self {
            client: crate::http_client()?,
            endpoint: messages_endpoint(&config.base_url),
            headers,
            model: config.model.clone(),
            max_tokens: config.max_tokens,
            extra: config.extra.clone(),
            prompt_cache: config.prompt_cache,
        })
    }

    /// 构造请求体。`stream` 同时决定 `stream` 字段与响应解析路径。
    ///
    /// 单独抽成函数是为了能离网断言形状（见 tests 的 `body_*`）——请求体错了，
    /// 线上只会看到 provider 的 400 原文，很难查。
    /// 这道守卫把"会坏但看起来能用"的组合挡在发请求之前。
    ///
    /// 开了 `thinking`（只能从 `extra` 进）时，Anthropic 要求把**带工具结果的
    /// 那条 assistant 消息**里的 thinking 块连同签名原样带回。适配器现在会保存
    /// 并回放它们；这里只兜底"历史里确实没有签名"的情况（旧数据、被裁剪、
    /// 或从别的 provider 切过来）——发一轮注定 400 的请求，不如给出明确原因。
    fn validate_thinking_tool_loop(&self, request: &ModelRequest) -> Result<(), ModelError> {
        // 只有**真的开启**思考才检查：`{"type": "disabled"}` 是显式关闭，
        // 那种请求本来就不需要回传签名块，工具循环可以照常跑。
        let thinking_enabled = self
            .extra
            .get("thinking")
            .and_then(|value| value.get("type"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|kind| kind == "enabled");
        if !thinking_enabled {
            return Ok(());
        }
        // 找到"已经有工具结果"的最近一条 assistant：它是本轮工具循环要续上的
        // 那一轮。更早的回合是否有 thinking 不由这次请求决定。
        let answered: std::collections::BTreeSet<&str> = request
            .messages
            .iter()
            .filter(|message| message.role == Role::Tool)
            .filter_map(|message| message.tool_call_id.as_deref())
            .collect();
        let Some(assistant) = request.messages.iter().rev().find(|message| {
            message.role == Role::Assistant
                && message
                    .tool_calls
                    .iter()
                    .any(|call| answered.contains(call.id.as_str()))
        }) else {
            return Ok(());
        };
        if assistant
            .opaque
            .iter()
            .any(ProviderOpaqueBlock::is_replayable)
        {
            return Ok(());
        }
        Err(ModelError::Config(
            "anthropic 扩展思考 + 工具循环需要回传上一轮 assistant 的 thinking 签名块，\
             但历史里没有可回放的 provider 不透明内容（旧数据 / 历史被裁剪 / 换了 provider）。\
             请重新开始该工具循环，或去掉 extra.thinking。"
                .to_owned(),
        ))
    }

    fn body(&self, request: &ModelRequest, stream: bool) -> Value {
        // system 在 Anthropic 是顶层字段，且 messages 里不接受 system 角色。
        let mut system = request.system.clone().unwrap_or_default();
        let mut messages: Vec<Value> = Vec::with_capacity(request.messages.len());
        for message in &request.messages {
            let Some((role, blocks)) = to_wire_message(message) else {
                // 消息流里的 system 段按顺序并进顶层 system（多条用空行分隔）。
                if !system.is_empty() {
                    system.push_str("\n\n");
                }
                system.push_str(&message.content);
                continue;
            };
            push_wire_message(&mut messages, role, blocks);
        }

        let mut body = json!({
            "model": self.model,
            // max_tokens 是 Anthropic 的必填项；上层给了就以它为准。
            "max_tokens": request.max_output_tokens.unwrap_or(self.max_tokens),
            "messages": messages,
            "stream": stream,
        });
        if !system.is_empty() {
            if self.prompt_cache {
                // 要挂 `cache_control` 就必须用**块数组**形态（字符串形态挂不上）。
                body["system"] = json!([text_block(&system, true)]);
            } else {
                body["system"] = json!(system);
            }
        }
        if !request.tools.is_empty() {
            // Anthropic 的工具 schema 叫 `input_schema`，没有 `function` 包一层。
            let mut tools: Vec<Value> = request
                .tools
                .iter()
                .map(|spec| {
                    json!({
                        "name": spec.name,
                        "description": spec.description,
                        "input_schema": spec.parameters,
                    })
                })
                .collect();
            if (self.prompt_cache)
                && let Some(last) = tools.last_mut()
            {
                // 断点打在**最后一个工具**上：缓存前缀到这里为止（工具表 + 之前的全部）。
                last["cache_control"] = ephemeral();
            }
            body["tools"] = Value::Array(tools);
        }
        if self.prompt_cache
            && let Some(last_message) = body["messages"]
                .as_array_mut()
                .and_then(|messages| messages.last_mut())
            && let Some(last_block) = last_message["content"]
                .as_array_mut()
                .and_then(|blocks| blocks.last_mut())
        {
            // 断点打在**最后一条消息的最后一个块**：整段会话前缀命中。
            // 下一回合这轮变成"中间"，前缀仍然可读——这是增量缓存的关键。
            last_block["cache_control"] = ephemeral();
        }
        if let Some(temperature) = request.temperature {
            body["temperature"] = json!(temperature);
        }
        // 与 openai 适配器同口径：`extra` 最后叠加，可以覆盖上面任何字段
        // （`thinking`、`top_k`、`tool_choice` 都从这里进）。
        if let Value::Object(extra) = &self.extra {
            for (key, value) in extra {
                body[key] = value.clone();
            }
        }
        // 断点预算是硬上限（Anthropic 最多 4 个），超了整条请求 400。
        // 调用方可以通过 `extra` 自己塞带 `cache_control` 的 system 块，所以必须在
        // **合并之后**统一结算：先让手动断点站着，自动断点从尾部往前让位。
        if self.prompt_cache {
            trim_cache_breakpoints(&mut body, 4);
        }
        // `stream` 决定**响应是 SSE 还是普通 JSON**，是调用形态的一部分：
        // `extra` 覆盖它会让 `stream()` 收到 JSON / `complete()` 收到 SSE，两条
        // 路都解析不了。所以它是唯一不允许被 overlay 的字段。
        body["stream"] = json!(stream);
        body
    }

    /// 发一次请求；非 2xx 在这里就转成 [`ModelError`]（错误分类只看状态码 + 正文）。
    async fn send(&self, body: Value) -> Result<reqwest::Response, ModelError> {
        let response = self
            .client
            .post(&self.endpoint)
            .headers(self.headers.clone())
            .json(&body)
            .send()
            .await
            .map_err(|error| map_reqwest_error(&error))?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        // 错误正文就是分类依据（Anthropic 的 `{"type":"error","error":{...}}` 也在这里）。
        // 读失败（连接中途断）不该盖掉状态码：退回空正文，至少保住 status 分类。
        //
        // 只读前 [`MAX_ERROR_BODY_BYTES`]：分类只看标记词与状态码，不需要整段正文，
        // 而"provider 返回一个巨大的错误正文"是现成的内存放大面。
        let (detail, _) = read_capped_body(response, MAX_ERROR_BODY_BYTES).await;
        Err(classify(status.as_u16(), &detail))
    }
}

// ---------------------------------------------------------------------------
// 请求映射：我们的 Message → Anthropic 的 {role, content blocks}
// ---------------------------------------------------------------------------

/// 把一条消息映射成 `{role, content}`。`None` = 这是 system 消息，
/// 必须由调用方并进顶层 `system`（messages 里放 system 会被 400 拒绝）。
fn to_wire_message(message: &Message) -> Option<(&'static str, Vec<Value>)> {
    match message.role {
        Role::System => None,
        Role::User => {
            let mut blocks = Vec::new();
            if !message.content.is_empty() {
                blocks.push(json!({"type": "text", "text": message.content}));
            }
            blocks.extend(image_blocks(message));
            // 退化情况（空文本、无图）：给一个空的 text block，而不是产出 `content: []`
            // ——空 block 数组是非法请求，provider 的报错会指向别处。
            if blocks.is_empty() {
                blocks.push(json!({"type": "text", "text": message.content}));
            }
            Some(("user", blocks))
        }
        Role::Assistant => {
            let mut blocks = Vec::new();
            if !message.content.is_empty() {
                blocks.push(json!({"type": "text", "text": message.content}));
            }
            for call in &message.tool_calls {
                // `ToolCall::args` 在我们的形状里已经是 JSON，Anthropic 的
                // `input` 也正好是对象——不需要再序列化成字符串。
                blocks.push(json!({
                    "type": "tool_use",
                    "id": call.id,
                    "name": call.name,
                    "input": call.args,
                }));
            }
            // provider 不透明块按**原始下标**插回：thinking 通常在上一次响应的
            // text / tool_use 之前，签名必须逐字节原样回放（Anthropic 会校验）。
            let mut opaque: Vec<(u32, Value)> = message
                .opaque
                .iter()
                .filter_map(|block| opaque_wire_block(block).map(|wire| (block.index(), wire)))
                .collect();
            opaque.sort_by_key(|(index, _)| *index);
            for (index, block) in opaque {
                let at = usize::try_from(index)
                    .unwrap_or(usize::MAX)
                    .min(blocks.len());
                blocks.insert(at, block);
            }
            if blocks.is_empty() {
                blocks.push(json!({"type": "text", "text": message.content}));
            }
            Some(("assistant", blocks))
        }
        // 工具结果在 Anthropic 里是**user 回合**里的 `tool_result` block，
        // 不是独立角色。
        Role::Tool => Some((
            "user",
            vec![json!({
                "type": "tool_result",
                "tool_use_id": message.tool_call_id.clone().unwrap_or_default(),
                "content": message.content,
            })],
        )),
    }
}

/// 把 provider 不透明块还原成 Anthropic 的线上 block 形状。
///
/// 只回放**可回放**的块（thinking 有签名 / redacted 有 data）：没有签名的
/// thinking 回给上游会被拒绝，而它的正文已经以 `reasoning` 展示过了。
fn opaque_wire_block(block: &ProviderOpaqueBlock) -> Option<Value> {
    if !block.is_replayable() {
        return None;
    }
    match block {
        ProviderOpaqueBlock::Thinking {
            thinking,
            signature,
            ..
        } => signature.as_ref().map(|signature| {
            json!({
                "type": "thinking",
                "thinking": thinking,
                "signature": signature,
            })
        }),
        ProviderOpaqueBlock::RedactedThinking { data, .. } => Some(json!({
            "type": "redacted_thinking",
            "data": data,
        })),
    }
}

/// 图片按 Anthropic 的 base64 source 形状发：`{"type":"image","source":{...}}`。
///
/// 我们手上是 `data:<mime>;base64,<payload>` 的 data URL，必须拆开重装——
/// 直接把 data URL 塞进 `source.data` 会被 provider 拒绝。没解析成功的图片
/// （`is_ready() == false`）跳过：宁可不发图，也不发半张。
fn image_blocks(message: &Message) -> Vec<Value> {
    message
        .images
        .iter()
        .filter(|image| image.is_ready())
        .filter_map(|image| {
            let (prefix, payload) = image.data_url.split_once(',')?;
            prefix.contains("base64").then(|| {
                json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": image.media_type,
                        "data": payload,
                    },
                })
            })
        })
        .collect()
}

/// 相邻同角色消息合并成一条。
///
/// Anthropic 要求 user / assistant 交替，而我们的历史里工具结果可能**连续多条**
/// （每个 `tool_result` 一条消息）。不合并会被 400 "roles must alternate" 拒绝。
fn push_wire_message(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if let Some(last) = messages.last_mut()
        && last["role"] == role
        && let Some(items) = last["content"].as_array_mut()
    {
        items.extend(blocks);
        return;
    }
    messages.push(json!({"role": role, "content": blocks}));
}

// ---------------------------------------------------------------------------
// 响应 DTO（故意宽松：provider 之间有差异，未知字段忽略而不是报错）
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct MessagesResponse {
    #[serde(default)]
    content: Vec<ContentBlock>,
    stop_reason: Option<String>,
    /// 缺字段 = provider 没上报 → `estimated = true`（不能拿去计费）。
    usage: Option<AnthropicUsage>,
}

#[derive(Debug, Default, Deserialize)]
struct ContentBlock {
    #[serde(rename = "type", default)]
    kind: String,
    text: Option<String>,
    /// `thinking` block 的正文：只能进 `reasoning`，绝不混进 `text`。
    thinking: Option<String>,
    /// `thinking` block 的签名：provider 不透明内容，原样回放。
    /// 放在独立字段里，绝不拼进正文。
    signature: Option<String>,
    /// `redacted_thinking` block 的密文（同样必须原样回放）。
    data: Option<String>,
    id: Option<String>,
    name: Option<String>,
    /// `tool_use` 的参数（非流式时一次给全）。
    input: Option<Value>,
}

/// Anthropic 的 usage：缓存读/写是**独立字段**（不并进 `input_tokens`）。
///
/// 与 OpenAI 的 `prompt_tokens` 含缓存部分不同，所以这里原样映射而不是相加：
/// 相加会重复计费。
// 字段名逐字照抄 Messages API 的线上字段：改名会让"这个数对应哪一项"变模糊，
// 而映射错一项就是计费错误。`tokens` 后缀是 provider 的形状，不是我们的命名习惯。
#[allow(clippy::struct_field_names)]
#[derive(Debug, Default, Deserialize)]
struct AnthropicUsage {
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    cache_read_input_tokens: u64,
    #[serde(default)]
    cache_creation_input_tokens: u64,
}

fn usage_from(dto: Option<&AnthropicUsage>) -> Usage {
    dto.map_or_else(
        || Usage {
            estimated: true,
            ..Usage::default()
        },
        |usage| Usage {
            // **口径统一**：Anthropic 的 `input_tokens` **不含**缓存命中/写入部分，
            // 而 OpenAI 兼容家的 `prompt_tokens` 含。上层（命中率、总量、计费）只认
            // 后者，所以这里把三段合成"总输入"。
            input_tokens: usage
                .input_tokens
                .saturating_add(usage.cache_read_input_tokens)
                .saturating_add(usage.cache_creation_input_tokens),
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_input_tokens,
            // `cache_creation_input_tokens` 就是"写进缓存"的输入量。
            cache_write_tokens: usage.cache_creation_input_tokens,
            estimated: false,
            // 单次响应不知道自己在回合里第几步、也不带计时（与 openai.rs 同口径）。
            ..Usage::default()
        },
    )
}

/// 非流式响应体 → `ModelResponse`。抽出来是为了离网断言（tests 直接喂 fixture）。
fn parse_completion(body: &str) -> Result<ModelResponse, ModelError> {
    let parsed: MessagesResponse = serde_json::from_str(body).map_err(|err| {
        // 200 却给了半截/坏 JSON，更像传输问题；重试一次通常就好，
        // 所以归到可重试的 Network 而不是不可重试的 Config。
        ModelError::upstream(RetryReason::Network, format!("响应体不是合法 JSON: {err}"))
    })?;

    let mut text = String::new();
    let mut reasoning = String::new();
    let mut opaque = Vec::new();
    let mut tool_calls = Vec::new();
    for (position, block) in parsed.content.iter().enumerate() {
        let index = u32::try_from(position).unwrap_or(u32::MAX);
        match block.kind.as_str() {
            "text" => {
                if let Some(chunk) = &block.text {
                    text.push_str(chunk);
                }
            }
            // 思维链单独落 reasoning：混进 text 会污染下一轮的上下文与缓存前缀。
            "thinking" => {
                if let Some(chunk) = &block.thinking {
                    reasoning.push_str(chunk);
                }
                // 签名只进 opaque：没有签名的 thinking 不能回放给上游。
                if block.signature.as_ref().is_some_and(|sig| !sig.is_empty()) {
                    opaque.push(ProviderOpaqueBlock::Thinking {
                        index,
                        thinking: block.thinking.clone().unwrap_or_default(),
                        signature: block.signature.clone(),
                    });
                }
            }
            "redacted_thinking" => {
                if let Some(data) = &block.data
                    && !data.is_empty()
                {
                    opaque.push(ProviderOpaqueBlock::RedactedThinking {
                        index,
                        data: data.clone(),
                    });
                }
            }
            "tool_use" => {
                let tool_index = tool_calls.len();
                tool_calls.push(ToolCall {
                    id: block
                        .id
                        .clone()
                        .unwrap_or_else(|| format!("toolu_{tool_index}")),
                    name: block.name.clone().unwrap_or_default(),
                    args: block
                        .input
                        .clone()
                        .filter(|value| !value.is_null())
                        .unwrap_or_else(|| json!({})),
                });
            }
            // 未来的新 block 类型：不进上下文。
            _ => {}
        }
    }

    // `stop_reason: "max_tokens"` 时最后一条 `tool_use` 的 `input` 可能是半截的：
    // 引擎只看 `tool_calls`、不看 `finish_reason`，交给它就会拿残缺参数去执行。
    // 这里直接丢掉这些调用（正文仍保留），让回合以"输出被截断"结束而不是跑坏工具。
    if parsed.stop_reason.as_deref() == Some("max_tokens") && !tool_calls.is_empty() {
        tracing::warn!(
            dropped = tool_calls.len(),
            "输出被 max_tokens 截断，工具调用参数可能不完整，已丢弃"
        );
        tool_calls.clear();
    }

    // `stop_reason: "refusal"` 是 HTTP 200 的正常结束：内容被拒。它不是"成功但空回复"，
    // 必须变成**不可重试**的 `Refused`，否则这一轮会拿半句话当真答案继续跑
    // （引擎也不会为 `Refused` 降级，那是对的：换模型也是同一段上下文）。
    if parsed.stop_reason.as_deref() == Some("refusal") {
        return Err(ModelError::Refused(format!(
            "模型拒绝（stop_reason=refusal）：{text}"
        )));
    }

    Ok(ModelResponse {
        text: (!text.is_empty()).then_some(text),
        reasoning: (!reasoning.is_empty()).then_some(reasoning),
        opaque,
        tool_calls,
        usage: usage_from(parsed.usage.as_ref()),
        finish_reason: parsed.stop_reason,
    })
}

// ---------------------------------------------------------------------------
// 流式解析：SSE 事件 → StreamPiece + 增量累积
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct StreamEvent {
    #[serde(rename = "type", default)]
    kind: String,
    /// 工具调用按 block index 累积；`content_block_delta` 靠它找到对应的 block。
    index: Option<u32>,
    message: Option<MessageStart>,
    content_block: Option<ContentBlock>,
    delta: Option<StreamDelta>,
    usage: Option<AnthropicUsage>,
    error: Option<StreamErrorBody>,
}

#[derive(Debug, Default, Deserialize)]
struct MessageStart {
    usage: Option<AnthropicUsage>,
    stop_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct StreamDelta {
    /// `text_delta` / `thinking_delta` / `input_json_delta` / `signature_delta`。
    #[serde(rename = "type", default)]
    kind: String,
    text: Option<String>,
    thinking: Option<String>,
    /// `signature_delta` 的签名（provider 不透明内容，原样回放）。
    signature: Option<String>,
    /// 工具参数的 JSON **片段**（不是合法 JSON，攒完才是）。
    partial_json: Option<String>,
    /// 只在 `message_delta` 里出现。
    stop_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct StreamErrorBody {
    #[serde(rename = "type", default)]
    kind: String,
    message: Option<String>,
}

/// 流式攒出来的 provider 不透明块（按 content block index 归档）。
#[derive(Debug)]
enum OpaqueBuilder {
    Thinking { thinking: String, signature: String },
    Redacted { data: String },
}

impl OpaqueBuilder {
    fn finish(self, index: u32) -> Option<ProviderOpaqueBlock> {
        match self {
            Self::Thinking {
                thinking,
                signature,
            } => (!signature.is_empty()).then_some(ProviderOpaqueBlock::Thinking {
                index,
                thinking,
                signature: Some(signature),
            }),
            Self::Redacted { data } => {
                (!data.is_empty()).then_some(ProviderOpaqueBlock::RedactedThinking { index, data })
            }
        }
    }
}

#[derive(Debug, Default)]
struct ToolUseBuilder {
    id: Option<String>,
    name: String,
    /// `content_block_start` 里给的初始 input（无参工具是 `{}`）。
    initial_input: Option<Value>,
    /// `input_json_delta` 拼出来的参数原文。
    arguments: String,
}

impl ToolUseBuilder {
    fn args(self) -> Value {
        if self.arguments.trim().is_empty() {
            // 没有 delta：参数就是初始 input（无参工具 → `{}`）。
            return self.initial_input.unwrap_or_else(|| json!({}));
        }
        // 有增量就以**增量**为准。拼接失败时不要回落到 `initial_input`：那会把
        // "参数解析失败"伪装成"无参调用"，让工具拿错参数继续跑（比失败更危险）。
        serde_json::from_str(&self.arguments).unwrap_or_else(|err| {
            // 只记长度与错误：参数原文可能带用户数据 / 路径，不该进日志。
            tracing::warn!(
                error = %err,
                bytes = self.arguments.len(),
                "工具参数不是合法 JSON，按空对象处理"
            );
            json!({})
        })
    }
}

/// 流式拼装器：文本、思维链、按 index 累积的工具调用、usage、finish_reason。
///
/// 与 `openai::Accumulator` 同形但**不复用**：两者的事件模型完全不同
/// （一个是 chat chunk，一个是带名字的 SSE 事件），共用只会让两边互相牵制。
#[derive(Debug, Default)]
struct StreamAccumulator {
    text: String,
    reasoning: String,
    /// provider 要求原样回传的块：index → 正在攒的 thinking / redacted。
    opaque: std::collections::BTreeMap<u32, OpaqueBuilder>,
    tool_calls: std::collections::BTreeMap<u32, ToolUseBuilder>,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    /// 只要收到过 usage 字段，用量就是 provider 上报的、可以计费。
    usage_seen: bool,
    finish_reason: Option<String>,
    /// 已累计的字节数（正文 + 思考 + 全部工具参数）。
    ///
    /// 用累加计数器而不是每次重算：`push_sse` 每个事件都会查上限，
    /// 重算就是 O(事件数 × 已收字节) = 平方级（CodeRabbit round 2）。
    buffered: usize,
    /// 收到过 `message_stop` = 这次流**正常结束**。
    ///
    /// 没有它就是被截断（网关提前关连接 / 反代超时）：已经吐出去的增量收不回来，
    /// 但这一轮不能算"成功完成"，否则半句话会被当成完整答案。
    saw_message_stop: bool,
}

/// 一次流式响应最多累计多少字节（正文 + 思考 + 工具参数）。
///
/// 16 MiB ≈ 400 万汉字，远大于任何正常输出（`max_tokens` 上限 32k token），
/// 但足以挡住"上游无限吐增量"这种内存放大（CWE-400）。
/// 超过就按**可重试**的传输错误结束，让引擎的重试/降级去处理，而不是 OOM。
const MAX_STREAM_BYTES: usize = 16 * 1024 * 1024;

/// 非流式响应正文的读取上限（防"provider 返回超大 JSON"吃内存）。
const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

impl StreamAccumulator {
    /// 吃一个 SSE 事件，返回本次应该回调出去的增量。
    ///
    /// `event_name` 只在 data 里没有 `type` 时兜底：官方两种都给，但有的网关
    /// 只给 `event:` 名字。
    fn push_sse(&mut self, event_name: &str, data: &str) -> Result<Vec<StreamPiece>, ModelError> {
        let event: StreamEvent = serde_json::from_str(data).map_err(|err| {
            ModelError::upstream(
                RetryReason::Network,
                format!("SSE 事件不是合法 JSON（{event_name}）: {err}"),
            )
        })?;
        let kind = if event.kind.is_empty() {
            event_name
        } else {
            event.kind.as_str()
        };
        let mut pieces = Vec::new();
        match kind {
            "message_start" => {
                if let Some(message) = &event.message {
                    self.finish_reason.clone_from(&message.stop_reason);
                    self.note_usage(message.usage.as_ref());
                }
            }
            "content_block_start" => {
                let index = event.index.unwrap_or(0);
                if let Some(block) = &event.content_block {
                    self.start_block(index, block, &mut pieces);
                }
            }
            "content_block_delta" => {
                let index = event.index.unwrap_or(0);
                if let Some(delta) = &event.delta {
                    self.push_delta(index, delta, &mut pieces);
                }
            }
            // 工具参数攒完、或 text/thinking block 结束：没有新内容要发，
            // 累积器在 `finish` 时统一产出（工具调用必须整体可用，不能半个）。
            //
            // `ping` 是心跳：任何字段都不该进上下文。
            "content_block_stop" | "ping" => {}
            // 流正常结束（usage 已在 message_start / message_delta 收齐）。
            // 记下来是为了区分"正常收尾"与"被截断"，见 `saw_message_stop`。
            "message_stop" => self.saw_message_stop = true,
            "message_delta" => {
                if let Some(delta) = &event.delta {
                    self.finish_reason.clone_from(&delta.stop_reason);
                }
                self.note_usage(event.usage.as_ref());
            }
            // 流内错误（HTTP 已经 200）。分类规则与 HTTP 状态码路径共用一套标记。
            "error" => {
                let error = event.error.unwrap_or_default();
                return Err(classify_stream_error(
                    &error.kind,
                    error.message.as_deref().unwrap_or_default(),
                ));
            }
            // 未知事件按 provider 的向后兼容处理：忽略而不是中断整轮。
            other => {
                tracing::debug!(event = other, "忽略未知 Anthropic SSE 事件");
            }
        }
        if self.buffered > MAX_STREAM_BYTES {
            return Err(ModelError::upstream(
                RetryReason::Network,
                format!("流式响应超过 {MAX_STREAM_BYTES} 字节上限，已中止"),
            ));
        }
        Ok(pieces)
    }

    fn start_block(&mut self, index: u32, block: &ContentBlock, pieces: &mut Vec<StreamPiece>) {
        match block.kind.as_str() {
            "tool_use" => {
                let builder = self.tool_calls.entry(index).or_default();
                builder.id.clone_from(&block.id);
                builder.name = block.name.clone().unwrap_or_default();
                builder.initial_input = block.input.clone().filter(|value| !value.is_null());
            }
            // 官方在 start 里给的是空串（增量都在 delta 里），但有的网关一次给全；
            // 两种都接住，免得丢内容。
            "text" => {
                if let Some(text) = &block.text
                    && !text.is_empty()
                {
                    self.text.push_str(text);
                    self.buffered = self.buffered.saturating_add(text.len());
                    pieces.push(StreamPiece::Text(text.clone()));
                }
            }
            "thinking" => {
                // 有的网关在 start 里一次给全，有的只给空串；两种都接住。
                let entry = self
                    .opaque
                    .entry(index)
                    .or_insert_with(|| OpaqueBuilder::Thinking {
                        thinking: String::new(),
                        signature: String::new(),
                    });
                if let OpaqueBuilder::Thinking {
                    thinking: buffered,
                    signature,
                } = entry
                {
                    if let Some(sig) = &block.signature
                        && !sig.is_empty()
                    {
                        signature.clone_from(sig);
                    }
                    if let Some(thinking) = &block.thinking
                        && !thinking.is_empty()
                    {
                        buffered.push_str(thinking);
                        self.reasoning.push_str(thinking);
                        self.buffered = self.buffered.saturating_add(thinking.len());
                        pieces.push(StreamPiece::Reasoning(thinking.clone()));
                    }
                } else {
                    // 同一 index 先出现过别的类型：以最新的 start 为准。
                    *entry = OpaqueBuilder::Thinking {
                        thinking: block.thinking.clone().unwrap_or_default(),
                        signature: block.signature.clone().unwrap_or_default(),
                    };
                }
            }
            // 正文被隐去，但 `data` 必须原样回传。
            "redacted_thinking" => {
                self.opaque.insert(
                    index,
                    OpaqueBuilder::Redacted {
                        data: block.data.clone().unwrap_or_default(),
                    },
                );
            }
            _ => {}
        }
    }

    fn push_delta(&mut self, index: u32, delta: &StreamDelta, pieces: &mut Vec<StreamPiece>) {
        match delta.kind.as_str() {
            "text_delta" => {
                if let Some(text) = &delta.text
                    && !text.is_empty()
                {
                    self.text.push_str(text);
                    self.buffered = self.buffered.saturating_add(text.len());
                    pieces.push(StreamPiece::Text(text.clone()));
                }
            }
            "thinking_delta" => {
                if let Some(thinking) = &delta.thinking
                    && !thinking.is_empty()
                {
                    self.reasoning.push_str(thinking);
                    self.buffered = self.buffered.saturating_add(thinking.len());
                    let entry =
                        self.opaque
                            .entry(index)
                            .or_insert_with(|| OpaqueBuilder::Thinking {
                                thinking: String::new(),
                                signature: String::new(),
                            });
                    match entry {
                        OpaqueBuilder::Thinking {
                            thinking: buffered, ..
                        } => buffered.push_str(thinking),
                        other @ OpaqueBuilder::Redacted { .. } => {
                            *other = OpaqueBuilder::Thinking {
                                thinking: thinking.clone(),
                                signature: String::new(),
                            };
                        }
                    }
                    pieces.push(StreamPiece::Reasoning(thinking.clone()));
                }
            }
            "input_json_delta" => {
                if let Some(fragment) = &delta.partial_json {
                    self.buffered = self.buffered.saturating_add(fragment.len());
                    self.tool_calls
                        .entry(index)
                        .or_default()
                        .arguments
                        .push_str(fragment);
                }
            }
            // thinking 的签名：与正文分开存，回放时按协议原样带回。
            // 签名可能分片到达，所以用追加而不是覆盖。
            "signature_delta" => {
                if let Some(signature) = &delta.signature
                    && !signature.is_empty()
                {
                    let entry =
                        self.opaque
                            .entry(index)
                            .or_insert_with(|| OpaqueBuilder::Thinking {
                                thinking: String::new(),
                                signature: String::new(),
                            });
                    match entry {
                        OpaqueBuilder::Thinking { signature: buf, .. } => {
                            buf.push_str(signature);
                        }
                        other @ OpaqueBuilder::Redacted { .. } => {
                            *other = OpaqueBuilder::Thinking {
                                thinking: String::new(),
                                signature: signature.clone(),
                            };
                        }
                    }
                }
            }
            // 未来新增的 delta：不影响已识别的内容。
            _ => {}
        }
    }

    fn note_usage(&mut self, usage: Option<&AnthropicUsage>) {
        let Some(usage) = usage else {
            return;
        };
        self.usage_seen = true;
        // `message_delta` 报的是**累计**输出量（不是增量），所以取 max 而不是相加；
        // input / cache 只在 `message_start` 出现一次，取 max 同样最稳。
        self.input_tokens = self.input_tokens.max(usage.input_tokens);
        self.output_tokens = self.output_tokens.max(usage.output_tokens);
        self.cache_read_tokens = self.cache_read_tokens.max(usage.cache_read_input_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .max(usage.cache_creation_input_tokens);
    }

    fn usage(&self) -> Usage {
        Usage {
            // 与 `parse_completion` 同一口径：上游 `input_tokens` 不含缓存，
            // 上层要"输入含命中"，所以三段合成总输入（否则命中率会 >100%）。
            input_tokens: self
                .input_tokens
                .saturating_add(self.cache_read_tokens)
                .saturating_add(self.cache_write_tokens),
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            // 一个 usage 字段都没见到 → 估算，不能计费。
            estimated: !self.usage_seen,
            ..Usage::default()
        }
    }

    fn finish(self) -> ModelResponse {
        // 先算 usage / finish_reason：后面的 `into_iter` 会部分移动 `self`，
        // 之后再借 `&self` 就编译不过（而且这两个值本来也跟移动无关）。
        let usage = self.usage();
        let finish_reason = self.finish_reason.clone();
        let opaque = self
            .opaque
            .into_iter()
            .filter_map(|(index, builder)| builder.finish(index))
            .collect();
        ModelResponse {
            text: (!self.text.is_empty()).then_some(self.text),
            reasoning: (!self.reasoning.is_empty()).then_some(self.reasoning),
            opaque,
            tool_calls: self
                .tool_calls
                .into_iter()
                .map(|(index, builder)| ToolCall {
                    id: builder
                        .id
                        .clone()
                        .unwrap_or_else(|| format!("toolu_{index}")),
                    name: builder.name.clone(),
                    args: builder.args(),
                })
                .collect(),
            usage,
            finish_reason,
        }
    }
}

#[async_trait]
impl Model for AnthropicCompatModel {
    fn label(&self) -> Option<&str> {
        // 只暴露 model_id：base_url / key 可能是高基数值或敏感值。
        Some(&self.model)
    }

    async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        self.validate_thinking_tool_loop(request)?;
        let response = self.send(self.body(request, false)).await?;
        let (body, truncated) = read_capped_body(response, MAX_RESPONSE_BYTES).await;
        if truncated {
            // 超大正文宁可当传输故障（可重试），也不要拼出半截 JSON 再猜。
            return Err(ModelError::upstream(
                RetryReason::Network,
                format!("响应正文超过 {MAX_RESPONSE_BYTES} 字节上限"),
            ));
        }
        parse_completion(&body)
    }

    async fn stream(
        &self,
        request: &ModelRequest,
        sink: PieceSink<'_>,
    ) -> Result<ModelResponse, ModelError> {
        self.validate_thinking_tool_loop(request)?;
        let response = self.send(self.body(request, true)).await?;
        // `eventsource-stream` 负责 SSE 分帧（多行 data、BOM、UTF-8 边界），
        // 我们只按事件名分发——手写分帧是上一个项目的 bug 温床。
        let mut events = response.bytes_stream().eventsource();
        let mut acc = StreamAccumulator::default();
        while let Some(event) = events.next().await {
            let event = event.map_err(|err| {
                // 连接中途断/分帧失败：可重试的传输错误，不是模型拒绝。
                ModelError::upstream(RetryReason::Network, format!("流中断: {err}"))
            })?;
            for piece in acc.push_sse(&event.event, &event.data)? {
                sink(piece);
            }
        }
        // 没等到 `message_stop` 就 EOF：算传输中断（可重试），而不是"成功但很短"。
        if !acc.saw_message_stop {
            return Err(ModelError::upstream(
                RetryReason::Network,
                "SSE 流在 message_stop 之前结束（上游或反代提前关闭）".to_owned(),
            ));
        }
        let mut response = acc.finish();
        // 截断的工具调用与拒绝一样，都在 HTTP 200 里报告。
        if response.finish_reason.as_deref() == Some("max_tokens")
            && !response.tool_calls.is_empty()
        {
            tracing::warn!(
                dropped = response.tool_calls.len(),
                "输出被 max_tokens 截断，工具调用参数可能不完整，已丢弃"
            );
            response.tool_calls.clear();
        }
        // 流式路径的拒绝也落在 `stop_reason` 上（HTTP 已经 200）。
        if response.finish_reason.as_deref() == Some("refusal") {
            return Err(ModelError::Refused(format!(
                "模型拒绝（stop_reason=refusal）：{}",
                response.text.unwrap_or_default()
            )));
        }
        Ok(response)
    }
}

// ---------------------------------------------------------------------------
// 错误映射（与 openai.rs 的重试语义一致：只有 Upstream/UpstreamClassified 可重试）
// ---------------------------------------------------------------------------

const CONTEXT_MARKERS: &[&str] = &[
    "context_length_exceeded",
    "maximum context",
    "context window",
    "too many tokens",
    "prompt is too long",
    "input is too long",
    "max_tokens",
];

const FILTER_MARKERS: &[&str] = &[
    "content_filter",
    "content policy",
    "content_policy_violation",
    "refusal",
];

fn has_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

fn classify(status: u16, body: &str) -> ModelError {
    let lower = body.to_ascii_lowercase();
    // 顺序很重要：**先认明确的、可重试的状态码**。429 / 5xx 的正文里偶尔也会出现
    // `max_tokens`、`refusal` 之类的词，先匹配正文会把一次抖动或限流误判成
    // "不可重试"，顺带掐掉引擎的重试与降级。
    if status == 429 {
        return ModelError::upstream(RetryReason::RateLimit, format!("{status}: {body}"));
    }
    // 529（Anthropic 的 overloaded）落在 >= 500 里。
    if status >= 500 {
        return ModelError::upstream(RetryReason::Server, format!("{status}: {body}"));
    }
    // 剩下的 4xx 才看正文里的语义标记。
    if (400..500).contains(&status) {
        if has_any(&lower, CONTEXT_MARKERS) {
            // 重试还是同一段上下文，重试没意义。
            return ModelError::ContextOverflow(format!("{status}: {body}"));
        }
        if has_any(&lower, FILTER_MARKERS) {
            return ModelError::Refused(format!("{status}: {body}"));
        }
    }
    // 401/403/404/400 参数错误：凭据或请求形状不对，重试只会重复烧钱。
    ModelError::Config(format!("{status}: {body}"))
}

/// 流内 `error` 事件（HTTP 已经是 200，没有状态码可用）。
fn classify_stream_error(kind: &str, message: &str) -> ModelError {
    let lower = message.to_ascii_lowercase();
    if has_any(&lower, CONTEXT_MARKERS) {
        return ModelError::ContextOverflow(format!("{kind}: {message}"));
    }
    if has_any(&lower, FILTER_MARKERS) {
        return ModelError::Refused(format!("{kind}: {message}"));
    }
    match kind {
        "rate_limit_error" => {
            ModelError::upstream(RetryReason::RateLimit, format!("{kind}: {message}"))
        }
        "timeout_error" => ModelError::upstream(RetryReason::Timeout, format!("{kind}: {message}")),
        // `overloaded_error` 是 Anthropic 的 529 等价物；`api_error` 是笼统的服务端故障。
        "overloaded_error" | "api_error" => {
            ModelError::upstream(RetryReason::Server, format!("{kind}: {message}"))
        }
        "request_too_large" => ModelError::ContextOverflow(format!("{kind}: {message}")),
        "invalid_request_error"
        | "authentication_error"
        | "permission_error"
        | "not_found_error" => ModelError::Config(format!("{kind}: {message}")),
        // 没见过的错误类型：更像网关/代理的瞬时故障。用已有的 `Unknown` 分类
        // 归到可重试上游（重试有上限），比一上来就把整轮判死更划算。
        _ => ModelError::upstream(RetryReason::Unknown, format!("{kind}: {message}")),
    }
}

/// 非 2xx 正文的读取上限：分类只看标记词，8 KiB 足够（且挡住内存放大）。
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;

/// 读响应正文，最多 `limit` 字节。返回 `(正文, 是否被截断)`。
///
/// 一满就**立刻**退出循环：原来的写法在"某一块正好填满上限"时要等下一块才醒，
/// 网关不结束正文的话连限流分类都会跟着卡住（CodeRabbit round 2）。
async fn read_capped_body(response: reqwest::Response, limit: usize) -> (String, bool) {
    let mut body = Vec::new();
    let mut truncated = false;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            // 连接中途断：保留已经读到的部分（至少能保住状态码分类）。
            break;
        };
        let remaining = limit.saturating_sub(body.len());
        if remaining == 0 {
            truncated = true;
            break;
        }
        if chunk.len() > remaining {
            body.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        body.extend_from_slice(&chunk);
        if body.len() >= limit {
            truncated = true;
            break;
        }
    }
    (String::from_utf8_lossy(&body).into_owned(), truncated)
}

fn map_reqwest_error(error: &reqwest::Error) -> ModelError {
    let reason = if error.is_timeout() {
        RetryReason::Timeout
    } else {
        RetryReason::Network
    };
    ModelError::upstream(reason, format!("网络错误: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_agent::tool::ToolSpec;

    fn config() -> AnthropicCompatConfig {
        AnthropicCompatConfig::new(
            "https://api.anthropic.com",
            "sk-ant-secret-value",
            "claude-opus-5-5",
        )
    }

    fn model() -> AnthropicCompatModel {
        AnthropicCompatModel::new(&config()).expect("构造模型")
    }

    fn model_with_cache(prompt_cache: bool) -> AnthropicCompatModel {
        let mut config = config();
        config.prompt_cache = prompt_cache;
        AnthropicCompatModel::new(&config).expect("构造模型")
    }

    /// 数请求体里出现了几个 `cache_control`（Anthropic 上限是 4 个断点）。
    fn count_breakpoints(value: &Value) -> usize {
        fn walk(value: &Value) -> usize {
            match value {
                Value::Object(map) => {
                    usize::from(map.contains_key("cache_control"))
                        + map.values().map(walk).sum::<usize>()
                }
                Value::Array(items) => items.iter().map(walk).sum(),
                _ => 0,
            }
        }
        walk(value)
    }

    /// 打点位置：system + 最后一个工具 + 最后一条消息的最后一个块。
    ///
    /// 这三处正好是"工具表 / 会话头 / 当前尾部"，增量缓存靠它们逐层命中。
    #[test]
    fn prompt_cache_marks_system_last_tool_and_tail() {
        let model = model_with_cache(true);
        let body = model.body(&sample_request(), true);
        assert_eq!(
            body["system"][0]["cache_control"],
            json!({"type": "ephemeral"})
        );
        let tools = body["tools"].as_array().expect("有工具");
        assert_eq!(
            tools.last().expect("有工具")["cache_control"],
            json!({"type": "ephemeral"})
        );
        let messages = body["messages"].as_array().expect("messages");
        let tail = messages.last().expect("有消息");
        assert_eq!(
            tail["content"]
                .as_array()
                .expect("blocks")
                .last()
                .expect("块")["cache_control"],
            json!({"type": "ephemeral"})
        );
        assert!(
            count_breakpoints(&body) <= 4,
            "Anthropic 最多 4 个断点，实际 {}: {body}",
            count_breakpoints(&body)
        );
    }

    /// 调用方通过 `extra` 自带断点时，总数不能超 4（超了整条请求 400）。
    #[test]
    fn prompt_cache_trims_manual_breakpoints_to_the_budget() {
        // 手动塞 4 个带断点的 system 块 + 我们自动加的工具/消息断点 = 6 → 必须裁到 4。
        let mut config = config();
        config.extra = json!({
            "system": [
                {"type": "text", "text": "a", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "b", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "c", "cache_control": {"type": "ephemeral"}},
                {"type": "text", "text": "d", "cache_control": {"type": "ephemeral"}}
            ]
        });
        let model = AnthropicCompatModel::new(&config).expect("构造");
        let body = model.body(&sample_request(), true);
        assert_eq!(count_breakpoints(&body), 4, "断点必须裁到上限: {body}");
        // 手动那四个优先保留（system 里块的断点不动）。
        let system = body["system"].as_array().expect("system 是数组");
        assert!(
            system.iter().all(|b| b.get("cache_control").is_some()),
            "手动断点不该被裁: {system:?}"
        );
        // 自动加的（工具 / 消息尾）先让位。
        let tools = body["tools"].as_array().expect("tools");
        assert!(tools.last().expect("t").get("cache_control").is_none());
    }

    /// 关掉时不发任何 `cache_control`，system 回到字符串形态（老报文形状）。
    #[test]
    fn prompt_cache_disabled_sends_no_breakpoints() {
        let model = model_with_cache(false);
        let body = model.body(&sample_request(), true);
        assert_eq!(count_breakpoints(&body), 0, "关掉后不该有断点");
        assert!(body["system"].is_string(), "system 回到字符串形态");
    }

    /// 断点必须落在**最后一个**工具上：放错位置会让缓存前缀变短。
    #[test]
    fn prompt_cache_breakpoint_is_only_on_the_last_tool() {
        let model = model_with_cache(true);
        let mut request = sample_request();
        request.tools = vec![
            ToolSpec {
                name: "a".to_owned(),
                description: "a".to_owned(),
                parameters: json!({"type": "object"}),
            },
            ToolSpec {
                name: "b".to_owned(),
                description: "b".to_owned(),
                parameters: json!({"type": "object"}),
            },
        ];
        let body = model.body(&request, true);
        let tools = body["tools"].as_array().expect("tools");
        assert!(
            tools[0].get("cache_control").is_none(),
            "第一个工具不该有断点"
        );
        assert_eq!(tools[1]["cache_control"], json!({"type": "ephemeral"}));
    }

    fn signed_thinking(text: &str) -> ProviderOpaqueBlock {
        ProviderOpaqueBlock::Thinking {
            index: 0,
            thinking: text.to_owned(),
            signature: Some("sig-abc".to_owned()),
        }
    }

    fn sample_request() -> ModelRequest {
        ModelRequest {
            system: Some("你是交易助理".to_owned()),
            messages: vec![
                Message::system("额外规则：先确认行情"),
                Message::user("现在能不能买"),
                Message::assistant(
                    "先看盘口",
                    vec![ToolCall {
                        id: "toolu_1".to_owned(),
                        name: "read_file".to_owned(),
                        args: json!({"path": "a.rs"}),
                    }],
                ),
                Message::tool_result("toolu_1", "开盘 10.5"),
            ],
            tools: vec![ToolSpec {
                name: "read_file".to_owned(),
                description: "读文件".to_owned(),
                parameters: json!({"type": "object", "properties": {}}),
            }],
            temperature: Some(0.2),
            max_output_tokens: Some(512),
        }
    }

    /// 逐条喂 SSE 事件并收集回调出来的增量（离网：只有字符串，没有 socket）。
    fn feed(acc: &mut StreamAccumulator, events: &[(&str, &str)]) -> Vec<StreamPiece> {
        let mut pieces = Vec::new();
        for (name, data) in events {
            pieces.extend(acc.push_sse(name, data).expect("事件应可解析"));
        }
        pieces
    }

    /// 验收第 3 条：思维链**不混进 content**。
    ///
    /// `thinking_delta` 必须落 `StreamPiece::Reasoning`，`text_delta` 落 `Text`；
    /// 最终 `text` 里一个思考字都不能有（否则下一轮请求的前缀被污染）。
    #[test]
    fn thinking_and_text_deltas_land_in_separate_buckets() {
        let mut acc = StreamAccumulator::default();
        let pieces = feed(
            &mut acc,
            &[
                (
                    "message_start",
                    r#"{"type":"message_start","message":{"id":"msg_1","role":"assistant",
                        "content":[],"usage":{"input_tokens":42,"cache_read_input_tokens":0,
                        "cache_creation_input_tokens":0,"output_tokens":1}}}"#,
                ),
                (
                    "content_block_start",
                    r#"{"type":"content_block_start","index":0,
                        "content_block":{"type":"thinking","thinking":""}}"#,
                ),
                (
                    "content_block_delta",
                    r#"{"type":"content_block_delta","index":0,
                        "delta":{"type":"thinking_delta","thinking":"先看盘口再决定"}}"#,
                ),
                (
                    "content_block_delta",
                    r#"{"type":"content_block_delta","index":0,
                        "delta":{"type":"signature_delta","signature":"sig-abc"}}"#,
                ),
                (
                    "content_block_stop",
                    r#"{"type":"content_block_stop","index":0}"#,
                ),
                (
                    "content_block_start",
                    r#"{"type":"content_block_start","index":1,
                        "content_block":{"type":"text","text":""}}"#,
                ),
                (
                    "content_block_delta",
                    r#"{"type":"content_block_delta","index":1,
                        "delta":{"type":"text_delta","text":"现在是 10.5，"}}"#,
                ),
                (
                    "content_block_delta",
                    r#"{"type":"content_block_delta","index":1,
                        "delta":{"type":"text_delta","text":"建议观望"}}"#,
                ),
                ("ping", r#"{"type":"ping"}"#),
                (
                    "message_delta",
                    r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},
                        "usage":{"output_tokens":12}}"#,
                ),
                ("message_stop", r#"{"type":"message_stop"}"#),
            ],
        );
        let response = acc.finish();

        assert_eq!(
            pieces
                .iter()
                .filter(|piece| matches!(piece, StreamPiece::Reasoning(_)))
                .count(),
            1,
            "思维链只应回调一次: {pieces:?}"
        );
        assert!(pieces.contains(&StreamPiece::Reasoning("先看盘口再决定".to_owned())));
        assert!(pieces.contains(&StreamPiece::Text("现在是 10.5，".to_owned())));

        assert_eq!(response.reasoning.as_deref(), Some("先看盘口再决定"));
        assert_eq!(response.text.as_deref(), Some("现在是 10.5，建议观望"));
        let text = response.text.unwrap_or_default();
        assert!(!text.contains("先看盘口"), "思考正文混进了 content: {text}");
        assert!(!text.contains("sig-abc"), "thinking 签名不属于任何输出字段");
    }

    /// 工具参数是分片 JSON：`input_json_delta` 必须被拼成完整对象。
    #[test]
    fn fragmented_tool_arguments_are_assembled() {
        let mut acc = StreamAccumulator::default();
        feed(
            &mut acc,
            &[
                (
                    "content_block_start",
                    r#"{"type":"content_block_start","index":0,
                        "content_block":{"type":"tool_use","id":"toolu_9","name":"read_file",
                        "input":{}}}"#,
                ),
                (
                    "content_block_delta",
                    r#"{"type":"content_block_delta","index":0,
                        "delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#,
                ),
                (
                    "content_block_delta",
                    r#"{"type":"content_block_delta","index":0,
                        "delta":{"type":"input_json_delta","partial_json":"\"a.rs\",\"lines\":3}"}}"#,
                ),
                (
                    "content_block_stop",
                    r#"{"type":"content_block_stop","index":0}"#,
                ),
                (
                    "message_delta",
                    r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},
                        "usage":{"output_tokens":9}}"#,
                ),
            ],
        );
        let response = acc.finish();

        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].id, "toolu_9");
        assert_eq!(response.tool_calls[0].name, "read_file");
        assert_eq!(
            response.tool_calls[0].args,
            json!({"path": "a.rs", "lines": 3})
        );
        assert_eq!(response.finish_reason.as_deref(), Some("tool_use"));
        assert_eq!(response.text, None, "工具调用不是文本");
    }

    /// usage 映射（含缓存字段）；**缺 usage 一律 estimated 且不可计费**。
    #[test]
    fn usage_is_mapped_and_missing_usage_is_estimated() {
        // 流式：message_start 给输入/缓存，message_delta 给累计输出。
        let mut acc = StreamAccumulator::default();
        feed(
            &mut acc,
            &[
                (
                    "message_start",
                    r#"{"type":"message_start","message":{"usage":{"input_tokens":200,
                        "cache_read_input_tokens":150,"cache_creation_input_tokens":30,
                        "output_tokens":1}}}"#,
                ),
                (
                    "message_delta",
                    r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},
                        "usage":{"output_tokens":20}}"#,
                ),
            ],
        );
        let usage = acc.finish().usage;
        // 上游 `input_tokens` 200 **不含**缓存；上层口径是"输入含命中" → 200+150+30。
        assert_eq!(usage.input_tokens, 380);
        assert_eq!(usage.output_tokens, 20);
        assert_eq!(usage.cache_read_tokens, 150);
        assert_eq!(usage.cache_write_tokens, 30);
        assert!(!usage.estimated, "provider 上报的用量不是估算");
        // 可计费 = 总输入 + 输出；cache 已含在输入里，不能再加一遍。
        assert_eq!(usage.billable(), 400);

        // 非流式：一次给全。
        let response = parse_completion(
            r#"{"id":"msg_1","type":"message","role":"assistant",
                "content":[{"type":"text","text":"好"}],
                "stop_reason":"end_turn",
                "usage":{"input_tokens":100,"output_tokens":50,
                         "cache_read_input_tokens":64,"cache_creation_input_tokens":8}}"#,
        )
        .expect("响应应可解析");
        assert_eq!(response.usage.input_tokens, 172, "100 + 64 + 8");
        assert_eq!(response.usage.output_tokens, 50);
        assert_eq!(response.usage.cache_read_tokens, 64);
        assert_eq!(response.usage.cache_write_tokens, 8);
        assert!(!response.usage.estimated);

        // 没有 usage 字段 → 估算，不能计费（非流式 / 流式两条路径都要成立）。
        let bare = parse_completion(
            r#"{"content":[{"type":"text","text":"好"}],"stop_reason":"end_turn"}"#,
        )
        .expect("响应应可解析");
        assert!(bare.usage.estimated);
        assert_eq!(bare.usage.billable(), 0);

        let mut silent = StreamAccumulator::default();
        feed(
            &mut silent,
            &[
                (
                    "content_block_delta",
                    r#"{"type":"content_block_delta","index":0,
                        "delta":{"type":"text_delta","text":"hi"}}"#,
                ),
                ("message_stop", r#"{"type":"message_stop"}"#),
            ],
        );
        let silent = silent.finish();
        assert!(silent.usage.estimated);
        assert_eq!(silent.usage.billable(), 0);
    }

    /// 错误分类表：只有上游失败可重试，且分类是稳定小写 label。
    #[test]
    fn error_classification_matches_retryability() {
        let rate_limited = classify(429, r#"{"error":{"type":"rate_limit_error"}}"#);
        assert_eq!(rate_limited.retry_reason(), "rate_limit");
        assert!(rate_limited.is_retryable());

        // 529 是 Anthropic 的 overloaded，和 500 一样归 server。
        for status in [529, 500, 503] {
            let overloaded = classify(status, "overloaded");
            assert_eq!(overloaded.retry_reason(), "server", "status {status}");
            assert!(overloaded.is_retryable(), "status {status}");
        }

        let overflow = classify(400, "prompt is too long: 209715 tokens > 200000");
        assert!(matches!(overflow, ModelError::ContextOverflow(_)));
        assert!(!overflow.is_retryable(), "上下文超长重试没意义");
        assert!(matches!(
            classify(
                400,
                "input length and `max_tokens` exceed context limit: 210000 + 8192 > 200000"
            ),
            ModelError::ContextOverflow(_)
        ));

        let refused = classify(400, "content_filter triggered");
        assert!(matches!(refused, ModelError::Refused(_)));
        assert!(!refused.is_retryable());
        assert!(matches!(
            classify(400, r#"{"stop_reason":"refusal"}"#),
            ModelError::Refused(_)
        ));

        for status in [401, 403, 404] {
            let config = classify(status, "invalid api key");
            assert!(matches!(config, ModelError::Config(_)), "status {status}");
            assert!(!config.is_retryable(), "status {status}");
        }

        // 流内 error 事件走另一条入口，语义必须一致。
        let stream_overloaded = classify_stream_error("overloaded_error", "Overloaded");
        assert!(stream_overloaded.is_retryable());
        assert_eq!(stream_overloaded.retry_reason(), "server");
        let stream_auth = classify_stream_error("authentication_error", "invalid x-api-key");
        assert!(matches!(stream_auth, ModelError::Config(_)));
        assert!(!stream_auth.is_retryable());

        // 事件级错误真的会让 stream 提前失败（不是静默丢内容）。
        let mut acc = StreamAccumulator::default();
        let err = acc
            .push_sse(
                "error",
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
            )
            .expect_err("error 事件必须变成 Err");
        assert!(err.is_retryable());
        assert_eq!(err.retry_reason(), "server");
    }

    /// 扩展思考 + 工具循环：带签名的历史可以继续；缺签名才明确拒绝（否则上游 400）。
    #[test]
    fn thinking_tool_loop_requires_replayable_signature() {
        let thinking = AnthropicCompatModel::new(&config().with_extra(json!({
            "thinking": {"type": "enabled", "budget_tokens": 1024},
        })))
        .unwrap();
        // 列表里有 assistant 的 tool_calls + 对应 tool 结果 = 工具循环的第二轮。
        // 旧历史没有 opaque（例如从别的 provider 切过来）→ 明确报 Config。
        assert!(matches!(
            thinking.validate_thinking_tool_loop(&sample_request()),
            Err(ModelError::Config(_))
        ));

        // 带签名的 thinking 是完整支持路径：校验通过，后面由 body 原样回放。
        let mut signed = sample_request();
        signed.messages[2].opaque = vec![signed_thinking("先看盘口")];
        assert!(
            thinking.validate_thinking_tool_loop(&signed).is_ok(),
            "带签名的工具循环不该被拒"
        );

        // 只有 unsigned thinking（没有签名）仍然不能回放。
        let mut unsigned = sample_request();
        unsigned.messages[2].opaque = vec![ProviderOpaqueBlock::Thinking {
            index: 0,
            thinking: "先看盘口".into(),
            signature: None,
        }];
        assert!(matches!(
            thinking.validate_thinking_tool_loop(&unsigned),
            Err(ModelError::Config(_))
        ));

        // 纯文本 + thinking（还没发工具结果）不涉及回放，永远允许。
        let mut single_turn = sample_request();
        single_turn.messages.retain(|m| m.tool_calls.is_empty());
        assert!(
            thinking.validate_thinking_tool_loop(&single_turn).is_ok(),
            "纯文本 + thinking 不该被拒"
        );

        // 没开 thinking 时工具循环照常（默认路径不受影响）。
        let plain = AnthropicCompatModel::new(&config()).unwrap();
        assert!(plain.validate_thinking_tool_loop(&sample_request()).is_ok());
        assert!(plain.validate_thinking_tool_loop(&signed).is_ok());
    }

    #[test]
    fn body_maps_system_messages_tools_and_extra() {
        let model = AnthropicCompatModel::new(&config().with_extra(json!({
            "thinking": {"type": "enabled", "budget_tokens": 1024},
        })))
        .unwrap();
        let body = model.body(&sample_request(), true);

        assert_eq!(body["model"], "claude-opus-5-5");
        assert_eq!(body["stream"], true);
        // 上层给了 max_output_tokens 就以它为准（覆盖 config 的默认值）。
        assert_eq!(body["max_tokens"], 512);
        // request.system 与消息流里的 system 合并到顶层，且不再出现在 messages 里。
        // 打缓存断点时 system 必须是**块数组**形态（字符串形态挂不上 `cache_control`）。
        assert_eq!(
            body["system"],
            json!([{
                "type": "text",
                "text": "你是交易助理\n\n额外规则：先确认行情",
                "cache_control": {"type": "ephemeral"},
            }])
        );
        let messages = body["messages"].as_array().expect("messages 是数组");
        assert_eq!(messages.len(), 3, "system 不该占一条 message: {messages:?}");
        for message in messages {
            assert_ne!(message["role"], "system");
        }
        assert_eq!(
            messages[0],
            json!({"role": "user", "content": [{"type": "text", "text": "现在能不能买"}]})
        );
        // assistant 的文本与 tool_use 是同一回合里的两块。
        assert_eq!(
            messages[1],
            json!({"role": "assistant", "content": [
                {"type": "text", "text": "先看盘口"},
                {"type": "tool_use", "id": "toolu_1", "name": "read_file",
                 "input": {"path": "a.rs"}},
            ]})
        );
        // 工具结果是 user 回合里的 tool_result block（最后一条消息的最后一个块带缓存断点）。
        assert_eq!(
            messages[2],
            json!({"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "toolu_1", "content": "开盘 10.5",
                 "cache_control": {"type": "ephemeral"}},
            ]})
        );
        // 工具 schema 用 input_schema，没有 OpenAI 的 function 包层。
        assert_eq!(body["tools"][0]["name"], "read_file");
        assert_eq!(
            body["tools"][0]["input_schema"],
            json!({"type": "object", "properties": {}})
        );
        assert!(body["tools"][0].get("function").is_none());
        assert!(body["tools"][0].get("parameters").is_none());
        assert!((body["temperature"].as_f64().unwrap() - 0.2).abs() < 1e-6);
        // extra 是最后叠加的顶层字段（thinking 只能从这里进）。
        assert_eq!(body["thinking"]["budget_tokens"], 1024);

        // 非流式：同一个 body 构造只翻 stream 标志。
        assert_eq!(model.body(&sample_request(), false)["stream"], false);
    }

    /// 默认 max_tokens、连续同角色合并、图片 block 的形状。
    #[test]
    fn body_defaults_merges_turns_and_encodes_images() {
        let model = model();
        let request = ModelRequest {
            system: None,
            messages: vec![
                Message::user("第一句"),
                Message::user("第二句"),
                Message::user_with_images(
                    "看图",
                    vec![roostbot_agent::message::MessageImage {
                        media_type: "image/png".to_owned(),
                        path: ".agents/uploads/a.png".to_owned(),
                        description: "盘口".to_owned(),
                        data_url: "data:image/png;base64,AAAA".to_owned(),
                    }],
                ),
            ],
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: None,
        };
        let body = model.body(&request, false);

        assert_eq!(body["max_tokens"], 8192, "config 的默认输出上限");
        assert!(body.get("system").is_none(), "没有 system 就不要空字段");
        assert!(body.get("tools").is_none(), "没有工具就不要空数组");
        let messages = body["messages"].as_array().expect("messages 是数组");
        assert_eq!(messages.len(), 1, "连续 user 必须合并: {messages:?}");
        assert_eq!(
            messages[0]["content"],
            json!([
                {"type": "text", "text": "第一句"},
                {"type": "text", "text": "第二句"},
                {"type": "text", "text": "看图"},
                {"type": "image", "source": {
                    "type": "base64", "media_type": "image/png", "data": "AAAA",
                }, "cache_control": {"type": "ephemeral"}},
            ])
        );
    }

    /// 端点：`base_url` 带不带 `/v1` 都要落在 `/v1/messages` 上。
    #[test]
    fn endpoint_normalises_the_version_segment() {
        assert_eq!(
            messages_endpoint("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            messages_endpoint("https://api.anthropic.com/v1"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            messages_endpoint("https://gw.example/anthropic/"),
            "https://gw.example/anthropic/v1/messages"
        );
    }

    /// api_key 绝不进 Debug；非法头在构造期就失败。
    #[test]
    fn debug_never_leaks_the_api_key() {
        let printed = format!("{:?}", config());
        assert!(
            !printed.contains("sk-ant-secret-value"),
            "api_key 泄漏: {printed}"
        );
        assert!(printed.contains("已设置"), "应说明已设置但不打印内容");
        assert!(!format!("{:?}", model()).contains("sk-ant-secret-value"));

        let with_headers = config()
            .with_extra_header("anthropic-beta", "prompt-caching-2024-07-31")
            .with_extra_header("x-tenant", "roostbot");
        let printed = format!("{with_headers:?}");
        assert!(printed.contains("anthropic-beta"), "头名可以出现");
        assert!(!printed.contains("roostbot"), "头值不进 Debug: {printed}");

        // 头名/头值非法 → 构造期 Config 错误，不拖到第一次请求。
        let bad_name = config().with_extra_header("bad header", "x");
        assert!(matches!(
            AnthropicCompatModel::new(&bad_name),
            Err(ModelError::Config(_))
        ));
        let empty_model = AnthropicCompatConfig::new("https://api.anthropic.com", "k", "   ");
        assert!(matches!(
            AnthropicCompatModel::new(&empty_model),
            Err(ModelError::Config(_))
        ));
    }

    /// 非流式响应：text/thinking/tool_use 分桶，stop_reason 原样透传。
    #[test]
    fn completion_response_keeps_thinking_out_of_text() {
        let response = parse_completion(
            r#"{
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "先算一下仓位", "signature": "sig"},
                    {"type": "text", "text": "仓位建议 30%"},
                    {"type": "tool_use", "id": "toolu_2", "name": "place_order",
                     "input": {"qty": 1}}
                ],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }"#,
        )
        .expect("响应应可解析");

        assert_eq!(response.text.as_deref(), Some("仓位建议 30%"));
        assert_eq!(response.reasoning.as_deref(), Some("先算一下仓位"));
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].args, json!({"qty": 1}));
        assert_eq!(response.finish_reason.as_deref(), Some("tool_use"));
        assert_eq!(
            response.opaque,
            vec![ProviderOpaqueBlock::Thinking {
                index: 0,
                thinking: "先算一下仓位".into(),
                signature: Some("sig".into()),
            }],
            "签名必须落在 opaque，而不是正文/reasoning"
        );
        assert!(
            !response.text.unwrap_or_default().contains("先算一下"),
            "思维链不得混进正文"
        );

        // label 只用 model_id（低基数），不暴露 base_url / key。
        assert_eq!(model().label(), Some("claude-opus-5-5"));
    }

    /// 非流式往返：响应里的 thinking + signature → assistant 消息 → 下一轮请求体
    /// 必须原样回放（thinking 在前，text / tool_use 在后）。
    #[test]
    fn non_streaming_signed_thinking_round_trips_into_the_follow_up_request() {
        let response = parse_completion(
            r#"{
                "content": [
                    {"type": "thinking", "thinking": "先算仓位", "signature": "sig-123"},
                    {"type": "text", "text": "看一下盘口"},
                    {"type": "tool_use", "id": "toolu_9", "name": "quote",
                     "input": {"symbol": "AAPL"}}
                ],
                "stop_reason": "tool_use",
                "usage": {"input_tokens": 10, "output_tokens": 5}
            }"#,
        )
        .expect("响应应可解析");
        assert_eq!(
            response.opaque,
            vec![ProviderOpaqueBlock::Thinking {
                index: 0,
                thinking: "先算仓位".into(),
                signature: Some("sig-123".into()),
            }]
        );

        let assistant = Message::assistant(
            response.text.clone().unwrap_or_default(),
            response.tool_calls.clone(),
        )
        .with_opaque(response.opaque.clone());
        let request = ModelRequest {
            system: None,
            messages: vec![
                Message::user("AAPL 现在能买吗"),
                assistant,
                Message::tool_result("toolu_9", "205.5"),
            ],
            tools: vec![ToolSpec {
                name: "quote".to_owned(),
                description: "报价".to_owned(),
                parameters: json!({"type": "object"}),
            }],
            temperature: None,
            max_output_tokens: None,
        };

        let thinking = AnthropicCompatModel::new(&config().with_extra(json!({
            "thinking": {"type": "enabled", "budget_tokens": 1024},
        })))
        .unwrap();
        assert!(thinking.validate_thinking_tool_loop(&request).is_ok());
        let body = thinking.body(&request, false);
        let assistant_blocks = body["messages"][1]["content"]
            .as_array()
            .expect("assistant content 是数组");
        assert_eq!(
            assistant_blocks,
            &vec![
                json!({"type": "thinking", "thinking": "先算仓位", "signature": "sig-123"}),
                json!({"type": "text", "text": "看一下盘口"}),
                json!({"type": "tool_use", "id": "toolu_9", "name": "quote",
                       "input": {"symbol": "AAPL"}}),
            ],
            "thinking 签名必须按原顺序回放"
        );
        // 签名不能出现在用户可见正文里（assistant 的 text block 只有正文）。
        assert_eq!(assistant_blocks[1]["text"], "看一下盘口");
    }

    /// 流式往返：`thinking_delta` + `signature_delta` + 工具调用参数分片，
    /// 攒完之后同样能拼出可回放的 assistant 请求体。
    #[test]
    fn streaming_signed_thinking_round_trips_into_the_follow_up_request() {
        let mut acc = StreamAccumulator::default();
        feed(
            &mut acc,
            &[
                (
                    "content_block_start",
                    r#"{"type":"content_block_start","index":0,
                        "content_block":{"type":"thinking","thinking":""}}"#,
                ),
                (
                    "content_block_delta",
                    r#"{"type":"content_block_delta","index":0,
                        "delta":{"type":"thinking_delta","thinking":"先算仓位"}}"#,
                ),
                (
                    "content_block_delta",
                    r#"{"type":"content_block_delta","index":0,
                        "delta":{"type":"signature_delta","signature":"sig-"}}"#,
                ),
                (
                    "content_block_delta",
                    r#"{"type":"content_block_delta","index":0,
                        "delta":{"type":"signature_delta","signature":"stream"}}"#,
                ),
                (
                    "content_block_start",
                    r#"{"type":"content_block_start","index":1,
                        "content_block":{"type":"text","text":""}}"#,
                ),
                (
                    "content_block_delta",
                    r#"{"type":"content_block_delta","index":1,
                        "delta":{"type":"text_delta","text":"看一下盘口"}}"#,
                ),
                (
                    "content_block_start",
                    r#"{"type":"content_block_start","index":2,
                        "content_block":{"type":"tool_use","id":"toolu_9",
                        "name":"quote","input":{}}}"#,
                ),
                (
                    "content_block_delta",
                    r#"{"type":"content_block_delta","index":2,
                        "delta":{"type":"input_json_delta",
                        "partial_json":"{\"symbol\":\"AAPL\"}"}}"#,
                ),
                ("message_stop", r#"{"type":"message_stop"}"#),
            ],
        );
        let response = acc.finish();
        assert_eq!(
            response.opaque,
            vec![ProviderOpaqueBlock::Thinking {
                index: 0,
                thinking: "先算仓位".into(),
                signature: Some("sig-stream".into()),
            }],
            "分片的签名要拼起来"
        );
        assert_eq!(response.reasoning.as_deref(), Some("先算仓位"));
        assert_eq!(response.text.as_deref(), Some("看一下盘口"));
        assert_eq!(response.tool_calls.len(), 1);

        let assistant = Message::assistant(
            response.text.clone().unwrap_or_default(),
            response.tool_calls.clone(),
        )
        .with_opaque(response.opaque.clone());
        let request = ModelRequest {
            system: None,
            messages: vec![
                Message::user("AAPL 现在能买吗"),
                assistant,
                Message::tool_result("toolu_9", "205.5"),
            ],
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: None,
        };
        let thinking = AnthropicCompatModel::new(&config().with_extra(json!({
            "thinking": {"type": "enabled", "budget_tokens": 1024},
        })))
        .unwrap();
        let body = thinking.body(&request, true);
        assert_eq!(
            body["messages"][1]["content"][0],
            json!({"type": "thinking", "thinking": "先算仓位", "signature": "sig-stream"})
        );
        assert_eq!(body["messages"][1]["content"][1]["text"], "看一下盘口");
        assert_eq!(
            body["messages"][1]["content"][2]["type"], "tool_use",
            "工具调用仍按原形状回放"
        );
    }

    /// `redacted_thinking` 正文不可见，但 `data` 必须原样回放。
    #[test]
    fn redacted_thinking_is_preserved_as_opaque_content() {
        let response = parse_completion(
            r#"{
                "content": [
                    {"type": "redacted_thinking", "data": "ciphertext"},
                    {"type": "text", "text": "好"}
                ],
                "stop_reason": "end_turn"
            }"#,
        )
        .expect("响应应可解析");
        assert_eq!(
            response.opaque,
            vec![ProviderOpaqueBlock::RedactedThinking {
                index: 0,
                data: "ciphertext".into(),
            }]
        );
        let assistant = Message::assistant("好", Vec::new()).with_opaque(response.opaque);
        let request = ModelRequest {
            system: None,
            messages: vec![Message::user("hi"), assistant],
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: None,
        };
        let body = model().body(&request, false);
        assert_eq!(
            body["messages"][1]["content"][0],
            json!({"type": "redacted_thinking", "data": "ciphertext"})
        );
    }
}
