//! OpenAI 兼容适配器（DeepSeek / OpenRouter / xAI / Groq / Ollama / vLLM）。
//!
//! **传输、鉴权、SSE 解析、重试全部交给 `async-openai`**；我们只做两件事：
//!
//! 1. 把 `ModelRequest` 映射成 chat-completions 请求体；
//! 2. 把 chunk / response 映射回 `ModelResponse`。
//!
//! 为什么用 `byot`（bring your own types）而不是 SDK 的默认类型：
//! DeepSeek 的 `reasoning_content` 不在 OpenAI schema 里，SDK 的类型会把它丢掉。
//! `byot` 让我们用自己的 DTO 复用 SDK 的 HTTP/SSE 管线——仍然不写一行传输代码。

use async_openai::Client;
use async_openai::config::OpenAIConfig;
use async_trait::async_trait;
use futures_util::StreamExt;
use roostbot_agent::message::{Message, Role};
use roostbot_agent::model::{
    Model, ModelError, ModelRequest, ModelResponse, PieceSink, RetryReason, StreamPiece, Usage,
};
use serde::Deserialize;
use serde_json::{Value, json};

/// 连接配置。`Debug` 会把 api_key 打码——它绝不能出现在日志里。
#[derive(Clone)]
pub struct OpenAiCompatConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// 额外 HTTP 头：OpenRouter 的 `HTTP-Referer` / `X-Title`、代理鉴权等。
    pub extra_headers: Vec<(String, String)>,
    /// 透传给 provider 的额外顶层字段（`reasoning_effort`、`parallel_tool_calls`…）。
    pub extra: Value,
    /// 是否带 `prompt_cache_key`（前缀指纹，改善缓存路由亲和；默认开）。
    pub prompt_cache_key: bool,
}

impl OpenAiCompatConfig {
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
            extra_headers: Vec::new(),
            extra: Value::Null,
            prompt_cache_key: true,
        }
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

impl std::fmt::Debug for OpenAiCompatConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiCompatConfig")
            .field("base_url", &self.base_url)
            .field("api_key", &redact(&self.api_key))
            .field("model", &self.model)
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

fn redact(secret: &str) -> String {
    if secret.is_empty() {
        "<未设置>".to_owned()
    } else {
        format!("<已设置 {} 字符>", secret.chars().count())
    }
}

/// 构造 SDK 的 client config：请求头在**构造期**校验，坏配置不会拖到第一次请求才炸。
fn build_sdk_config(config: &OpenAiCompatConfig) -> Result<OpenAIConfig, ModelError> {
    let mut sdk = OpenAIConfig::new()
        .with_api_base(config.base_url.trim_end_matches('/'))
        .with_api_key(&config.api_key);
    for (name, value) in &config.extra_headers {
        let header = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|err| ModelError::Config(format!("非法请求头名 {name}: {err}")))?;
        sdk = sdk
            .with_header(header, value.clone())
            .map_err(|err| ModelError::Config(format!("非法请求头 {name}: {err}")))?;
    }
    Ok(sdk)
}

pub struct OpenAiCompatModel {
    client: Client<OpenAIConfig>,
    model: String,
    extra: Value,
    /// 带不带 `prompt_cache_key`（见 [`prompt_cache_key_from_env`]）。
    prompt_cache_key: bool,
    /// 运行时探测：这个网关明确拒绝过 `prompt_cache_key`（400）。一旦置位就不再发。
    ///
    /// 为什么需要：该字段是 OpenAI 的新增字段，严格网关会 400。默认开是为了命中率，
    /// 但不能因为一个可选字段让整个部署不可用——所以第一次被拒就永久降级，
    /// 并且**这一回合的那次调用本身**也要能成功（下面重试一次）。
    cache_key_rejected: std::sync::atomic::AtomicBool,
}

impl std::fmt::Debug for OpenAiCompatModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiCompatModel")
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl OpenAiCompatModel {
    pub fn new(config: &OpenAiCompatConfig) -> Result<Self, ModelError> {
        if config.model.trim().is_empty() {
            return Err(ModelError::Config("model 不能为空".to_owned()));
        }
        Ok(Self {
            // 注入自己的 client：`ROOSTBOT_PROVIDER_NO_PROXY=1` 时绕开环境代理
            // （代理缓冲流式响应会让首包慢 1–3 秒，见 `crate::NO_PROXY_ENV`）。
            client: Client::with_config(build_sdk_config(config)?)
                .with_http_client(crate::http_client()?),
            model: config.model.clone(),
            extra: config.extra.clone(),
            prompt_cache_key: config.prompt_cache_key,
            cache_key_rejected: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// 请求体。`without_cache_key`：重试路径用（网关刚拒过这个字段）。
    fn body_ex(&self, request: &ModelRequest, stream: bool, without_cache_key: bool) -> Value {
        let mut body = json!({
            "model": self.model,
            "messages": request.messages.iter().map(to_sdk_message).collect::<Vec<_>>(),
            "stream": stream,
        });

        if !request.tools.is_empty() {
            body["tools"] = Value::Array(
                request
                    .tools
                    .iter()
                    .map(|spec| {
                        json!({
                            "type": "function",
                            "function": {
                                "name": spec.name,
                                "description": spec.description,
                                "parameters": spec.parameters,
                            }
                        })
                    })
                    .collect(),
            );
        }
        if let Some(system) = &request.system {
            // OpenAI 兼容层用一条 system 消息表达；它是列表第一项。
            if let Some(items) = body["messages"].as_array_mut() {
                items.insert(0, json!({"role": "system", "content": system}));
            }
        }
        if let Some(temperature) = request.temperature {
            body["temperature"] = json!(temperature);
        }
        if let Some(max_tokens) = request.max_output_tokens {
            body["max_completion_tokens"] = json!(max_tokens);
        }
        if stream {
            // 不声明这个，多数 provider 不会在流末尾给 usage。
            body["stream_options"] = json!({"include_usage": true});
        }
        if self.should_send_cache_key() && !without_cache_key {
            // 缓存键标识**前缀**而不是会话：同一段 system+tools 的请求必须落在同一台
            // 机器上才能命中同一份前缀缓存。所以用它们（+ 模型名）的指纹，而不是
            // thread/run id —— 那样同一前缀的不同线程会被打散到不同机器。
            body["prompt_cache_key"] = json!(prefix_fingerprint(&self.model, request));
        }
        if let Value::Object(extra) = &self.extra {
            for (key, value) in extra {
                body[key] = value.clone();
            }
        }
        body
    }
}

/// 把我们的消息映射成 chat-completions 的 wire 形状。
///
/// `pub(crate)`：transcript 的请求指纹也用它，保证"回放匹配的字节"与
/// "真正发给 provider 的字节"同源（与 `PrefixDiag` 用 `wire_content` 同理）。
pub(crate) fn to_sdk_message(message: &Message) -> Value {
    match message.role {
        Role::System => json!({"role": "system", "content": message.content}),
        // 无图 → 字符串（与加图片之前逐字节相同）；有图 → content parts。
        // 形状由 `Message::wire_content` 唯一决定（前缀指纹也用它）。
        Role::User => json!({"role": "user", "content": message.wire_content()}),
        Role::Tool => json!({
            "role": "tool",
            "tool_call_id": message.tool_call_id.clone().unwrap_or_default(),
            "content": message.content,
        }),
        Role::Assistant => {
            let mut value = json!({"role": "assistant", "content": message.content});
            // 思考模式要求"接着工具结果继续说"时回传上一步的 `reasoning_content`
            // （DeepSeek：缺了会整条 400）。只在**上游给过**推理时才回传——非思考
            // 模型的 `Message::reasoning` 恒为 `None`，请求体逐字节不变。
            if let Some(reasoning) = &message.reasoning
                && !reasoning.is_empty()
            {
                value["reasoning_content"] = json!(reasoning);
            }
            if !message.tool_calls.is_empty() {
                value["tool_calls"] = Value::Array(
                    message
                        .tool_calls
                        .iter()
                        .map(|call| {
                            json!({
                                "id": call.id,
                                "type": "function",
                                "function": {
                                    "name": call.name,
                                    "arguments": call.args.to_string(),
                                }
                            })
                        })
                        .collect(),
                );
            }
            value
        }
    }
}

// ---------------------------------------------------------------------------
// 响应 DTO（故意宽松：provider 之间有差异，未知字段忽略而不是报错）
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct ChatResponse {
    #[serde(default)]
    choices: Vec<Choice>,
    usage: Option<UsageDto>,
}

#[derive(Debug, Default, Deserialize)]
struct Choice {
    message: Option<ResponseMessage>,
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ResponseMessage {
    content: Option<String>,
    /// DeepSeek 扩展字段；非流式响应里也有。
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ResponseToolCall>,
}

#[derive(Debug, Default, Deserialize)]
struct ResponseToolCall {
    id: Option<String>,
    function: Option<FunctionCall>,
}

#[derive(Debug, Default, Deserialize)]
struct FunctionCall {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ChatChunk {
    #[serde(default)]
    choices: Vec<ChunkChoice>,
    usage: Option<UsageDto>,
}

#[derive(Debug, Default, Deserialize)]
struct ChunkChoice {
    #[serde(default)]
    delta: Delta,
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Delta {
    content: Option<String>,
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ToolCallDelta>,
}

#[derive(Debug, Default, Deserialize)]
struct ToolCallDelta {
    #[serde(default)]
    index: u32,
    id: Option<String>,
    function: Option<FunctionCall>,
}

#[derive(Debug, Default, Deserialize)]
struct UsageDto {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    prompt_tokens_details: Option<PromptDetails>,
}

#[derive(Debug, Default, Deserialize)]
struct PromptDetails {
    #[serde(default)]
    cached_tokens: u64,
}

/// 提示词缓存路由键的开关（`ROOSTBOT_OPENAI_PROMPT_CACHE_KEY=0|false|no|off` 关掉）。
///
/// **默认开**：`prompt_cache_key` 是 OpenAI 兼容层的标准字段，作用是"把前缀相同的
/// 请求路由到同一台机器"，直接影响前缀缓存的命中率。不认识这个字段的实现通常会
/// 忽略它；遇到会 400 的严格网关时用这个开关关掉。
#[must_use]
pub fn prompt_cache_key_from_env() -> bool {
    !matches!(
        std::env::var("ROOSTBOT_OPENAI_PROMPT_CACHE_KEY")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("0" | "false" | "no" | "off")
    )
}

/// 前缀指纹：`model` + `system` + `tools` 的稳定哈希（前 16 个 hex 字符）。
///
/// 只覆盖**跨回合不变**的部分：消息历史每回合都在长，把它算进去等于每回合换一个键，
/// 路由亲和就没了。
fn prefix_fingerprint(model: &str, request: &ModelRequest) -> String {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(model.as_bytes());
    hasher.update([0u8]);
    if let Some(system) = &request.system {
        hasher.update(system.as_bytes());
    }
    hasher.update([0u8]);
    // `ToolSpec` 的字段顺序固定，序列化结果稳定；工具表在回合内也不变。
    if let Ok(tools) = serde_json::to_vec(&request.tools) {
        hasher.update(&tools);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn usage_from(dto: Option<&UsageDto>) -> Usage {
    dto.map_or_else(
        || Usage {
            estimated: true,
            ..Usage::default()
        },
        |usage| Usage {
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
            cache_read_tokens: usage
                .prompt_tokens_details
                .as_ref()
                .map_or(0, |details| details.cached_tokens),
            cache_write_tokens: 0,
            estimated: false,
            // 单次 provider 响应不知道自己在回合里第几步、也不带计时；
            // 这两个字段只有引擎的回合汇总有值。
            ..Usage::default()
        },
    )
}

/// 流式拼装：文本、reasoning、按 index 累积的工具调用、usage、finish_reason。
#[derive(Debug, Default)]
pub(crate) struct Accumulator {
    text: String,
    reasoning: String,
    tool_calls: std::collections::BTreeMap<u32, ToolCallBuilder>,
    usage: Option<Usage>,
    finish_reason: Option<String>,
    saw_any: bool,
}

#[derive(Debug, Default)]
struct ToolCallBuilder {
    id: Option<String>,
    name: String,
    arguments: String,
}

impl Accumulator {
    pub(crate) fn push(&mut self, chunk: &ChatChunk) -> Vec<StreamPiece> {
        let mut pieces = Vec::new();
        if let Some(usage) = chunk.usage.as_ref() {
            self.usage = Some(usage_from(Some(usage)));
        }
        let Some(choice) = chunk.choices.first() else {
            return pieces;
        };
        if let Some(reason) = &choice.finish_reason {
            self.finish_reason = Some(reason.clone());
        }
        if let Some(text) = &choice.delta.content
            && !text.is_empty()
        {
            self.saw_any = true;
            self.text.push_str(text);
            pieces.push(StreamPiece::Text(text.clone()));
        }
        if let Some(reasoning) = &choice.delta.reasoning_content
            && !reasoning.is_empty()
        {
            self.saw_any = true;
            self.reasoning.push_str(reasoning);
            pieces.push(StreamPiece::Reasoning(reasoning.clone()));
        }
        for delta in &choice.delta.tool_calls {
            self.saw_any = true;
            let entry = self.tool_calls.entry(delta.index).or_default();
            if let Some(id) = &delta.id {
                entry.id = Some(id.clone());
            }
            if let Some(function) = &delta.function {
                if let Some(name) = &function.name {
                    entry.name.push_str(name);
                }
                if let Some(arguments) = &function.arguments {
                    entry.arguments.push_str(arguments);
                }
            }
        }
        pieces
    }

    pub(crate) fn finish(self) -> ModelResponse {
        let tool_calls = self
            .tool_calls
            .into_iter()
            .map(|(index, builder)| roostbot_agent::message::ToolCall {
                id: builder.id.unwrap_or_else(|| format!("call_{index}")),
                name: builder.name,
                args: serde_json::from_str(&builder.arguments).unwrap_or(Value::Null),
            })
            .collect();
        ModelResponse {
            text: (!self.text.is_empty()).then_some(self.text),
            reasoning: (!self.reasoning.is_empty()).then_some(self.reasoning),
            // OpenAI 兼容协议没有"带签名、必须原样回传"的块：`reasoning_content`
            // 是明文旁路字段，由 `Message::reasoning` 保管并在 `to_sdk_message`
            // 里原样写回 wire（DeepSeek 思考模式的工具续跑要求）。
            opaque: Vec::new(),
            tool_calls,
            usage: self.usage.unwrap_or(Usage {
                estimated: true,
                ..Usage::default()
            }),
            finish_reason: self.finish_reason,
        }
    }
}

#[async_trait]
impl Model for OpenAiCompatModel {
    fn label(&self) -> Option<&str> {
        // 只暴露 model_id：base_url / key 可能是高基数值或敏感值。
        Some(&self.model)
    }

    async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        match self.complete_once(request, false).await {
            Err(err) if self.is_rejected_cache_key(&err) => {
                self.note_cache_key_rejected();
                self.complete_once(request, true).await
            }
            other => other,
        }
    }

    async fn stream(
        &self,
        request: &ModelRequest,
        sink: PieceSink<'_>,
    ) -> Result<ModelResponse, ModelError> {
        match self.stream_once(request, sink, false).await {
            Err(err) if self.is_rejected_cache_key(&err) => {
                self.note_cache_key_rejected();
                self.stream_once(request, sink, true).await
            }
            other => other,
        }
    }
}

impl OpenAiCompatModel {
    /// 请求体（测试用；正式路径走 `body_ex`，以便重试时不带缓存键）。
    #[cfg(test)]
    #[must_use]
    pub(crate) fn body(&self, request: &ModelRequest, stream: bool) -> Value {
        self.body_ex(request, stream, false)
    }

    /// 这次要不要带 `prompt_cache_key`：开关开着、且没被这个网关拒过。
    fn should_send_cache_key(&self) -> bool {
        self.prompt_cache_key
            && !self
                .cache_key_rejected
                .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 400 且正文点名这个字段：说明网关不认识它（而不是我们的请求有别的毛病）。
    fn is_rejected_cache_key(&self, err: &ModelError) -> bool {
        if !self.prompt_cache_key || !self.should_send_cache_key() {
            return false;
        }
        let text = err.to_string();
        text.contains("prompt_cache_key") || (text.contains("unknown") && text.contains("field"))
    }

    fn note_cache_key_rejected(&self) {
        if !self
            .cache_key_rejected
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            tracing::warn!(
                model = %self.model,
                "网关拒绝 prompt_cache_key（400）：本进程后续请求不再带该字段\
                 （命中率略低，但请求可用）"
            );
        }
    }

    async fn complete_once(
        &self,
        request: &ModelRequest,
        without_cache_key: bool,
    ) -> Result<ModelResponse, ModelError> {
        let body = self.body_ex(request, false, without_cache_key);
        let response: ChatResponse = self
            .client
            .chat()
            .create_byot(body)
            .await
            .map_err(map_openai_error)?;
        let choice = response.choices.into_iter().next().unwrap_or_default();
        let message = choice.message.unwrap_or_default();
        Ok(ModelResponse {
            text: message.content,
            reasoning: message.reasoning_content,
            // 与流式路径同口径：OpenAI 兼容协议没有 provider 不透明块。
            opaque: Vec::new(),
            tool_calls: message
                .tool_calls
                .into_iter()
                .map(|call| roostbot_agent::message::ToolCall {
                    id: call.id.unwrap_or_else(|| "call_0".to_owned()),
                    name: call
                        .function
                        .as_ref()
                        .and_then(|f| f.name.clone())
                        .unwrap_or_default(),
                    args: call
                        .function
                        .and_then(|f| f.arguments)
                        .and_then(|raw| serde_json::from_str(&raw).ok())
                        .unwrap_or(Value::Null),
                })
                .collect(),
            usage: usage_from(response.usage.as_ref()),
            finish_reason: choice.finish_reason,
        })
    }

    async fn stream_once(
        &self,
        request: &ModelRequest,
        sink: PieceSink<'_>,
        without_cache_key: bool,
    ) -> Result<ModelResponse, ModelError> {
        let body = self.body_ex(request, true, without_cache_key);
        let mut stream = self
            .client
            .chat()
            .create_stream_byot::<Value, ChatChunk>(body)
            .await
            .map_err(map_openai_error)?;

        let mut acc = Accumulator::default();
        while let Some(item) = stream.next().await {
            let chunk = item.map_err(map_openai_error)?;
            for piece in acc.push(&chunk) {
                sink(piece);
            }
        }
        Ok(acc.finish())
    }
}

// ---------------------------------------------------------------------------
// 错误映射
// ---------------------------------------------------------------------------

const CONTEXT_MARKERS: &[&str] = &[
    "context_length_exceeded",
    "maximum context",
    "context window",
    "too many tokens",
    "prompt is too long",
    "input is too long",
];

const FILTER_MARKERS: &[&str] = &[
    "content_filter",
    "content policy",
    "content_policy_violation",
    "content management policy",
];

fn has_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

fn classify(status: u16, body: &str) -> ModelError {
    let lower = body.to_ascii_lowercase();
    if has_any(&lower, CONTEXT_MARKERS) {
        return ModelError::ContextOverflow(format!("{status}: {body}"));
    }
    if has_any(&lower, FILTER_MARKERS) {
        return ModelError::Refused(format!("{status}: {body}"));
    }
    if status == 429 {
        return ModelError::upstream(RetryReason::RateLimit, format!("{status}: {body}"));
    }
    if status >= 500 {
        return ModelError::upstream(RetryReason::Server, format!("{status}: {body}"));
    }
    ModelError::Config(format!("{status}: {body}"))
}

pub(crate) fn map_openai_error(error: async_openai::error::OpenAIError) -> ModelError {
    use async_openai::error::OpenAIError;
    match error {
        OpenAIError::ApiError(response) => classify(
            response.status_code.as_u16(),
            &response.api_error.to_string(),
        ),
        OpenAIError::Reqwest(err) => {
            let reason = if err.is_timeout() {
                RetryReason::Timeout
            } else {
                RetryReason::Network
            };
            ModelError::upstream(reason, format!("网络错误: {err}"))
        }
        OpenAIError::StreamError(err) => {
            ModelError::upstream(RetryReason::Network, format!("流中断: {err}"))
        }
        OpenAIError::InvalidArgument(message) => ModelError::Config(message),
        other => ModelError::Config(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_agent::message::{MessageImage, ToolCall};
    use roostbot_agent::tool::ToolSpec;

    fn config() -> OpenAiCompatConfig {
        OpenAiCompatConfig::new(
            "https://api.deepseek.com/v1",
            "sk-secret-value",
            "deepseek-chat",
        )
    }

    fn model_with_cache_key(prompt_cache_key: bool) -> OpenAiCompatModel {
        let mut config = config();
        config.prompt_cache_key = prompt_cache_key;
        OpenAiCompatModel::new(&config).expect("构造模型")
    }

    /// 带 system + 一个工具的最小请求（前缀键的测试用它）。
    fn sample_request() -> ModelRequest {
        ModelRequest {
            system: Some("你是交易助理".to_owned()),
            messages: vec![roostbot_agent::message::Message::user("现在能不能买")],
            tools: vec![ToolSpec {
                name: "read_file".to_owned(),
                description: "读文件".to_owned(),
                parameters: json!({"type": "object"}),
            }],
            temperature: None,
            max_output_tokens: None,
        }
    }

    fn model() -> OpenAiCompatModel {
        OpenAiCompatModel::new(&config()).expect("构造模型")
    }

    fn chunk(json: &str) -> ChatChunk {
        serde_json::from_str(json).expect("chunk 应可解析")
    }

    #[test]
    fn debug_never_leaks_the_api_key() {
        let printed = format!("{:?}", config());
        assert!(
            !printed.contains("sk-secret-value"),
            "api_key 泄漏: {printed}"
        );
        assert!(printed.contains("已设置"), "应说明已设置但不打印内容");
        assert!(!format!("{:?}", model()).contains("sk-secret-value"));
    }

    #[test]
    fn extra_headers_reach_the_sdk_and_stay_out_of_debug() {
        use async_openai::config::Config as _;

        let headers_config = config()
            .with_extra_header("HTTP-Referer", "https://roostbot.example")
            .with_extra_header("X-Title", "roostbot");
        let sdk = build_sdk_config(&headers_config).expect("合法请求头应通过校验");
        let headers = sdk.headers();
        assert_eq!(
            headers
                .get("HTTP-Referer")
                .and_then(|value| value.to_str().ok()),
            Some("https://roostbot.example")
        );
        assert_eq!(
            headers.get("X-Title").and_then(|value| value.to_str().ok()),
            Some("roostbot")
        );
        assert_eq!(
            headers
                .get(reqwest::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok()),
            Some("Bearer sk-secret-value"),
            "api_key 必须真的进了 Authorization 头"
        );

        let printed = format!("{headers_config:?}");
        assert!(printed.contains("HTTP-Referer"), "头名可以出现");
        assert!(
            !printed.contains("https://roostbot.example"),
            "头值不进 Debug: {printed}"
        );

        // 非法头名在构造期就失败，不拖到请求时。
        let bad = config().with_extra_header("bad header", "x");
        assert!(matches!(build_sdk_config(&bad), Err(ModelError::Config(_))));
    }

    #[test]
    fn body_maps_messages_tools_and_extra() {
        let model =
            OpenAiCompatModel::new(&config().with_extra(json!({"reasoning_effort": "high"})))
                .unwrap();
        let request = ModelRequest {
            system: Some("你是助理".to_owned()),
            messages: vec![
                Message::user("下单"),
                Message::assistant(
                    "好的",
                    vec![ToolCall {
                        id: "call_1".to_owned(),
                        name: "place_order".to_owned(),
                        args: json!({"qty": 1}),
                    }],
                ),
                Message::tool_result("call_1", "ok"),
            ],
            tools: vec![ToolSpec {
                name: "place_order".to_owned(),
                description: "下单".to_owned(),
                parameters: json!({"type": "object"}),
            }],
            temperature: Some(0.2),
            max_output_tokens: Some(512),
        };
        let body = model.body(&request, true);

        assert_eq!(body["model"], "deepseek-chat");
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"]["include_usage"], true);
        assert!((body["temperature"].as_f64().unwrap() - 0.2).abs() < 1e-6);
        assert_eq!(body["max_completion_tokens"], 512);
        // system 被插到最前面
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["role"], "user");
        // assistant 的工具调用按 OpenAI 形状序列化参数
        assert_eq!(
            body["messages"][2]["tool_calls"][0]["function"]["name"],
            "place_order"
        );
        assert_eq!(
            body["messages"][2]["tool_calls"][0]["function"]["arguments"],
            "{\"qty\":1}"
        );
        assert_eq!(body["messages"][3]["tool_call_id"], "call_1");
        assert_eq!(body["tools"][0]["function"]["name"], "place_order");
        // provider 专属字段透传
        assert_eq!(body["reasoning_effort"], "high");
    }

    /// 思考模式：assistant 消息带 `reasoning` 时，wire 上必须出现
    /// `reasoning_content`（DeepSeek 在"以工具结果结尾"的请求里强制要求）。
    #[test]
    fn assistant_reasoning_reaches_the_wire_as_reasoning_content() {
        let model = model();
        let mut request = sample_request();
        let assistant = roostbot_agent::message::Message::assistant(
            "",
            vec![roostbot_agent::message::ToolCall {
                id: "call_1".to_owned(),
                name: "read_file".to_owned(),
                args: json!({"path": "a.rs"}),
            }],
        )
        .with_reasoning("先读文件再回答");
        request.messages.push(assistant);

        let body = model.body(&request, false);
        let messages = body["messages"].as_array().expect("messages");
        let last = messages.last().expect("最后一条");
        assert_eq!(last["reasoning_content"], "先读文件再回答");
        assert_eq!(last["tool_calls"][0]["id"], "call_1");

        // 没有 reasoning 的消息不能凭空多出这个字段（非思考模型请求体不变）。
        let plain = model.body(&sample_request(), false);
        assert!(!plain.to_string().contains("reasoning_content"));
    }

    /// 缓存键：同一段前缀 → 同一个键；system 变了 → 键也变。
    #[test]
    fn prompt_cache_key_is_the_prefix_fingerprint() {
        let model = model_with_cache_key(true);
        let request = sample_request();
        let first = model.body(&request, false)["prompt_cache_key"]
            .as_str()
            .expect("有键")
            .to_owned();
        assert_eq!(first.len(), 16, "8 字节 hex");

        // 同一前缀（消息历史长度不同也算同一前缀）→ 同一个键。
        let mut longer = sample_request();
        longer
            .messages
            .push(roostbot_agent::message::Message::user("再加一句"));
        assert_eq!(
            model.body(&longer, false)["prompt_cache_key"]
                .as_str()
                .expect("有键"),
            first,
            "消息历史不该影响前缀键（否则每回合都在换键，路由亲和就没了）"
        );

        // system 变了 → 键必须变（那是另一段前缀）。
        let mut other_system = sample_request();
        other_system.system = Some("换一个 system".to_owned());
        assert_ne!(
            model.body(&other_system, false)["prompt_cache_key"]
                .as_str()
                .expect("有键"),
            first
        );

        // tools 变了 → 键必须变。
        let mut other_tools = sample_request();
        other_tools.tools.push(ToolSpec {
            name: "extra".to_owned(),
            description: "x".to_owned(),
            parameters: json!({"type": "object"}),
        });
        assert_ne!(
            model.body(&other_tools, false)["prompt_cache_key"]
                .as_str()
                .expect("有键"),
            first
        );
    }

    /// 关掉时不发这个字段（严格网关会 400）。
    #[test]
    fn prompt_cache_key_can_be_disabled() {
        let model = model_with_cache_key(false);
        assert!(
            model
                .body(&sample_request(), false)
                .get("prompt_cache_key")
                .is_none()
        );
    }

    /// 无图请求体**逐字节不变**：整个对象做快照（多/少一个字段都会失败）。
    ///
    /// 这是"图片是加性能力"的硬约束：老的文本请求不能因为 message 上多了
    /// `images` 字段而出现 `content: []` / 空数组之类的形状漂移。
    #[test]
    fn body_without_images_is_byte_identical_to_the_old_shape() {
        // 这条测的是"图片是加性能力"（多/少 `images` 不该改变文本请求形状）。
        // 缓存键是另一件事，且有自己的一组测试，这里关掉以免快照混入无关字段。
        let model = model_with_cache_key(false);
        let request = ModelRequest {
            system: Some("你是助理".to_owned()),
            messages: vec![Message::user("下单")],
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: None,
        };
        assert_eq!(
            model.body(&request, false),
            json!({
                "model": "deepseek-chat",
                "messages": [
                    {"role": "system", "content": "你是助理"},
                    {"role": "user", "content": "下单"},
                ],
                "stream": false,
            })
        );
    }

    /// 有图 → OpenAI 兼容 content parts：text + image_url（data URL 原样透传）。
    #[test]
    fn body_with_images_uses_content_parts() {
        let model = model();
        let request = ModelRequest {
            system: None,
            messages: vec![Message::user_with_images(
                "GOOGL 1D 图表怎么样",
                vec![MessageImage {
                    media_type: "image/png".to_owned(),
                    path: ".agents/uploads/a.png".to_owned(),
                    description: "GOOGL 1D 图表".to_owned(),
                    data_url: "data:image/png;base64,AAAA".to_owned(),
                }],
            )],
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: None,
        };
        let body = model.body(&request, false);
        assert_eq!(
            body["messages"][0]["content"],
            json!([
                {"type": "text", "text": "GOOGL 1D 图表怎么样"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
            ])
        );
        // 图片消息不改变请求的其它字段。
        assert_eq!(body["model"], "deepseek-chat");
        assert_eq!(body["stream"], false);
    }

    /// 图片 base64 不能经由 `Debug` 进日志（`ModelRequest` 也会被 tracing 打印）。
    #[test]
    fn debug_never_leaks_image_bytes() {
        let request = ModelRequest {
            system: None,
            messages: vec![Message::user_with_images(
                "看图",
                vec![MessageImage {
                    media_type: "image/png".to_owned(),
                    path: ".agents/uploads/a.png".to_owned(),
                    description: "图".to_owned(),
                    data_url: "data:image/png;base64,c2VjcmV0".to_owned(),
                }],
            )],
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: None,
        };
        let printed = format!("{request:?}");
        assert!(
            !printed.contains("c2VjcmV0"),
            "图片字节进了 Debug: {printed}"
        );
        assert!(printed.contains(".agents/uploads/a.png"));
    }

    #[test]
    fn accumulator_assembles_fragmented_tool_calls() {
        let mut acc = Accumulator::default();
        let mut pieces = Vec::new();
        for raw in [
            r#"{"choices":[{"delta":{"content":"看一"}}]}"#,
            r#"{"choices":[{"delta":{"content":"下"}}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"先确认路径"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ] {
            pieces.extend(acc.push(&chunk(raw)));
        }
        let response = acc.finish();

        assert_eq!(response.text.as_deref(), Some("看一下"));
        assert_eq!(response.reasoning.as_deref(), Some("先确认路径"));
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].id, "call_a");
        assert_eq!(response.tool_calls[0].name, "read_file");
        assert_eq!(response.tool_calls[0].args, json!({"path": "a.rs"}));
        assert_eq!(response.finish_reason.as_deref(), Some("tool_calls"));
        assert!(pieces.contains(&StreamPiece::Text("看一".to_owned())));
        assert!(pieces.contains(&StreamPiece::Reasoning("先确认路径".to_owned())));
    }

    #[test]
    fn usage_maps_cached_tokens() {
        let mut acc = Accumulator::default();
        acc.push(&chunk(
            r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":20,
                "prompt_tokens_details":{"cached_tokens":64}}}"#,
        ));
        let usage = acc.finish().usage;
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.output_tokens, 20);
        assert_eq!(usage.cache_read_tokens, 64);
        assert!(!usage.estimated, "provider 上报的用量不是估算");
    }

    #[test]
    fn missing_usage_is_marked_estimated() {
        let mut acc = Accumulator::default();
        acc.push(&chunk(r#"{"choices":[{"delta":{"content":"hi"}}]}"#));
        let usage = acc.finish().usage;
        assert!(usage.estimated);
        assert_eq!(usage.billable(), 0, "估算值不能计费");
    }

    #[test]
    fn error_classification_matches_retryability() {
        // 429 / 5xx → 可重试，且带**有限分类**的重试原因（指标 label 用）。
        let rate_limited = classify(429, "rate limited");
        assert_eq!(rate_limited.retry_reason(), "rate_limit");
        assert!(matches!(
            rate_limited,
            ModelError::UpstreamClassified {
                reason: RetryReason::RateLimit,
                ..
            }
        ));
        let server_error = classify(503, "upstream down");
        assert_eq!(server_error.retry_reason(), "server");
        assert!(matches!(
            server_error,
            ModelError::UpstreamClassified {
                reason: RetryReason::Server,
                ..
            }
        ));
        assert!(classify(429, "rate limited").is_retryable());

        let overflow = classify(400, "context_length_exceeded: max 8192");
        assert!(matches!(overflow, ModelError::ContextOverflow(_)));
        assert!(!overflow.is_retryable(), "上下文超长重试没意义");

        let refused = classify(400, "content_filter triggered");
        assert!(matches!(refused, ModelError::Refused(_)));
        assert!(!refused.is_retryable());

        let config = classify(401, "invalid api key");
        assert!(matches!(config, ModelError::Config(_)));
        assert!(!config.is_retryable(), "凭据错误重试无意义");
    }

    #[test]
    fn empty_model_name_is_rejected() {
        let bad = OpenAiCompatConfig::new("https://x", "k", "   ");
        assert!(matches!(
            OpenAiCompatModel::new(&bad),
            Err(ModelError::Config(_))
        ));
    }
}
