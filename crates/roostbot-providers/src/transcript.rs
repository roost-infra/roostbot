//! VCR / transcript：在 `Model` trait 边界录制与回放。
//!
//! 录制的是**引擎看到的东西**（`ModelRequest` / 流式片段 / `ModelResponse` /
//! `usage`），不是 provider 的原始 SSE。两个好处：
//!
//! - 回放与 provider 无关：换 SDK 不改 transcript；
//! - transcript 可读、可 review：一条请求对应一条响应，diff 能看出 prompt 漂移。
//!
//! provider 的 SSE → `ModelResponse` 映射仍由 `fixtures/openai/*` 单独覆盖；
//! 这一层只回答"引擎在给定请求下会得到什么"。
//!
//! 模式由 `ROOSTBOT_MODEL_MODE` 选择（默认 `live`）：
//!
//! - `record`：包住真实模型，每次调用后把 exchange 写进
//!   `contract/transcripts/<name>.json`；
//! - `replay`：只读 transcript。**缺失 / 不匹配一律报错，绝不回退到网络**。
//!
//! 匹配用请求指纹（见 [`request_digest`]）：消息 id / 时间戳这类每次运行都会变
//! 的字段不参与，真正发给 provider 的 system / messages / tools / 采样参数参与。
//! 所以同一段对话在两次运行里 uuid 不同也能命中。

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use roostbot_agent::model::{
    Model, ModelError, ModelRequest, ModelResponse, PieceSink, StreamPiece,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// 模型模式开关：`live`（默认）/ `record` / `replay`。
pub use roostbot_agent::MODEL_MODE_ENV;
pub use roostbot_agent::ModelMode;

/// transcript 目录。默认 `contract/transcripts`（相对进程工作目录）。
pub const TRANSCRIPT_DIR_ENV: &str = "ROOSTBOT_TRANSCRIPT_DIR";

/// transcript 名（不含 `.json`）。默认用模型 key。
pub const TRANSCRIPT_NAME_ENV: &str = "ROOSTBOT_TRANSCRIPT";

/// transcript 格式版本。字段形状变化时 +1；旧文件直接报错而不是猜。
pub const TRANSCRIPT_VERSION: u32 = 1;

const DEFAULT_TRANSCRIPT_DIR: &str = "contract/transcripts";

/// 一份 transcript：一条链路（回合）里的全部模型调用。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Transcript {
    /// 格式版本，与 [`TRANSCRIPT_VERSION`] 比对。
    pub version: u32,
    /// 链路名，与文件名同源。
    pub name: String,
    /// 录制时的厂商模型名（只作说明，不参与匹配）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 按调用顺序排列的 exchange。
    pub records: Vec<TranscriptRecord>,
}

/// 一次模型调用：请求 → 流式片段 → 完整响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptRecord {
    /// 请求指纹（忽略 uuid / 时间戳等易变字段）。
    pub request_digest: String,
    /// 完整请求，方便排查；**不参与匹配**。
    ///
    /// 消息 uuid / 时间戳在落盘前会被抹平（见 [`Transcript::push`]），
    /// 所以同一输入重复录制得到逐字节相同的 fixture。
    pub request: ModelRequest,
    /// 按到达顺序记录的流式片段。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pieces: Vec<StreamPiece>,
    /// 完整响应（含 usage）。
    pub response: ModelResponse,
}

impl Transcript {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            version: TRANSCRIPT_VERSION,
            name: name.into(),
            model: None,
            records: Vec::new(),
        }
    }

    /// 从 JSON 文本读入。`name` 是文件名兜底（旧文件可能没有 name）。
    pub fn from_json(json: &str, name: &str) -> Result<Self, ModelError> {
        let mut transcript: Self = serde_json::from_str(json)
            .map_err(|err| ModelError::Config(format!("transcript '{name}' 解析失败: {err}")))?;
        if transcript.version != TRANSCRIPT_VERSION {
            return Err(ModelError::Config(format!(
                "transcript '{}' 版本是 {}，当前只认 {TRANSCRIPT_VERSION}（重新录制）",
                transcript.name, transcript.version
            )));
        }
        if transcript.name.trim().is_empty() {
            name.clone_into(&mut transcript.name);
        }
        Ok(transcript)
    }

    pub fn from_path(path: &Path, name: &str) -> Result<Self, ModelError> {
        let json = std::fs::read_to_string(path).map_err(|err| {
            ModelError::Config(format!(
                "读不到 transcript {}（{err}）。{MODEL_MODE_ENV}=replay 不会回退到网络；\
                 请先录制（见 README「Deterministic replay」）",
                path.display()
            ))
        })?;
        Self::from_json(&json, name)
    }

    pub fn to_json(&self) -> Result<String, ModelError> {
        serde_json::to_string_pretty(self)
            .map_err(|err| ModelError::Config(format!("transcript 序列化失败: {err}")))
    }

    /// 追加一次调用。指纹由请求现算，调用方不需要知道算法。
    ///
    /// 落盘的 `request` 会抹掉消息 uuid / 时间戳：它们每次运行都不同，
    /// 留在 fixture 里只会制造无意义的 diff（本来也不参与匹配）。
    pub fn push(
        &mut self,
        request: &ModelRequest,
        pieces: Vec<StreamPiece>,
        response: &ModelResponse,
    ) {
        let mut request = request.clone();
        for message in &mut request.messages {
            message.id = uuid::Uuid::nil();
            message.created_at = chrono::DateTime::<chrono::Utc>::UNIX_EPOCH;
        }
        self.records.push(TranscriptRecord {
            request_digest: request_digest(&request),
            request,
            pieces,
            response: response.clone(),
        });
    }

    /// 原子写入：先写同目录临时文件，再 rename。
    pub fn save(&self, path: &Path) -> Result<(), ModelError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| {
                ModelError::Config(format!(
                    "创建 transcript 目录 {} 失败: {err}",
                    parent.display()
                ))
            })?;
        }
        let json = self.to_json()?;
        let temp = path.with_extension("json.tmp");
        std::fs::write(&temp, json).map_err(|err| {
            ModelError::Config(format!("写 transcript {} 失败: {err}", temp.display()))
        })?;
        std::fs::rename(&temp, path).map_err(|err| {
            ModelError::Config(format!("替换 transcript {} 失败: {err}", path.display()))
        })
    }

    #[must_use]
    pub fn records(&self) -> &[TranscriptRecord] {
        &self.records
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }
}

/// 请求指纹：只有真正发给 provider 的字节参与。
///
/// 排除 `Message.id` / `created_at`：这两个每次运行都变。消息正文的形状直接
/// 复用 `to_sdk_message`，与真实请求同源，避免两套映射漂移。
///
/// `reasoning` **参与**指纹——它现在真的上 wire（assistant 分支会写成
/// `reasoning_content`，见 `openai::to_sdk_message`）。旧 transcript 不受影响：
/// 那时 `Message::reasoning` 恒为 `None`，空值不写键，指纹逐字节不变。
///
/// `opaque`（Anthropic thinking + signature）同理**参与**指纹：它是真的会发给上游的
/// 字节，少了它回放就可能把"带签名 / 不带签名"的两条请求误判成同一条。
/// 没有这个字段的旧 transcript 指纹不变（空数组不写键）。
#[must_use]
pub fn request_digest(request: &ModelRequest) -> String {
    let wire = serde_json::json!({
        "system": request.system,
        "messages": request
            .messages
            .iter()
            .map(|message| {
                let mut wire = crate::openai::to_sdk_message(message);
                if !message.opaque.is_empty() {
                    wire["provider_opaque"] = serde_json::to_value(&message.opaque)
                        .expect("ProviderOpaqueBlock 的 JSON 序列化不会失败");
                }
                wire
            })
            .collect::<Vec<_>>(),
        "tools": request.tools,
        "temperature": request.temperature,
        "max_output_tokens": request.max_output_tokens,
    });
    let bytes = serde_json::to_vec(&wire).expect("请求指纹的 JSON 序列化不会失败");
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(&mut hex, "{byte:02x}").expect("写 String 不会失败");
    }
    hex
}

/// 按名字解析 transcript 路径（`$ROOSTBOT_TRANSCRIPT_DIR/<name>.json`）。
#[must_use]
pub fn transcript_path(name: &str) -> PathBuf {
    transcript_dir().join(format!("{name}.json"))
}

#[must_use]
pub fn transcript_dir() -> PathBuf {
    std::env::var_os(TRANSCRIPT_DIR_ENV)
        .map_or_else(|| PathBuf::from(DEFAULT_TRANSCRIPT_DIR), PathBuf::from)
}

/// 取 `ROOSTBOT_TRANSCRIPT`，空白时退回 `default`（通常是模型 key）。
#[must_use]
pub fn transcript_name(default: &str) -> String {
    std::env::var(TRANSCRIPT_NAME_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

/// 录制：包住真实模型，每次调用后把 exchange 追加写进文件。
///
/// 写文件发生在模型调用返回之后；写失败按模型调用失败处理（录不下来就不要
/// 假装录下来了）。多个实例同时写同一个文件会互相覆盖——录制是开发工具，
/// 一次录一条链路即可（见 README）。
#[derive(Debug)]
pub struct RecordingModel {
    inner: Arc<dyn Model>,
    path: PathBuf,
    state: Mutex<Transcript>,
}

impl RecordingModel {
    #[must_use]
    pub fn new(inner: Arc<dyn Model>, transcript: Transcript, path: impl Into<PathBuf>) -> Self {
        Self {
            inner,
            path: path.into(),
            state: Mutex::new(transcript),
        }
    }

    /// 从空 transcript 开始（覆盖旧文件）。
    #[must_use]
    pub fn create(inner: Arc<dyn Model>, name: &str, path: impl Into<PathBuf>) -> Self {
        Self::new(inner, Transcript::new(name), path)
    }

    /// 已有文件则续写，否则从空 transcript 开始。
    pub fn from_path(
        inner: Arc<dyn Model>,
        name: &str,
        path: impl Into<PathBuf>,
    ) -> Result<Self, ModelError> {
        let path = path.into();
        let transcript = if path.exists() {
            Transcript::from_path(&path, name)?
        } else {
            Transcript::new(name)
        };
        Ok(Self::new(inner, transcript, path))
    }

    #[must_use]
    pub fn transcript(&self) -> Transcript {
        self.state.lock().expect("锁未被毒化").clone()
    }

    fn record(
        &self,
        request: &ModelRequest,
        pieces: Vec<StreamPiece>,
        response: &ModelResponse,
    ) -> Result<(), ModelError> {
        let mut state = self.state.lock().expect("锁未被毒化");
        state.push(request, pieces, response);
        state.save(&self.path)
    }
}

#[async_trait]
impl Model for RecordingModel {
    fn label(&self) -> Option<&str> {
        // 录制包装不改变模型身份：标签跟随被包装的真实适配器。
        self.inner.label()
    }

    /// 能力也跟随被包装的适配器（issue #191）。
    fn supports_images(&self) -> bool {
        self.inner.supports_images()
    }

    async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        let response = self.inner.complete(request).await?;
        self.record(request, Vec::new(), &response)?;
        Ok(response)
    }

    async fn stream(
        &self,
        request: &ModelRequest,
        sink: PieceSink<'_>,
    ) -> Result<ModelResponse, ModelError> {
        let mut pieces = Vec::new();
        let response = {
            // tee：先记录，再原样转发给引擎。顺序与到达顺序一致。
            let mut tee = |piece: StreamPiece| {
                pieces.push(piece.clone());
                sink(piece);
            };
            self.inner.stream(request, &mut tee).await
        }?;
        self.record(request, pieces, &response)?;
        Ok(response)
    }
}

/// 回放：按顺序消费 transcript。缺失 / 不匹配都返回 `ModelError::Config`。
#[derive(Debug)]
pub struct TranscriptModel {
    transcript: Transcript,
    cursor: Mutex<usize>,
}

impl TranscriptModel {
    #[must_use]
    pub fn new(transcript: Transcript) -> Self {
        Self {
            transcript,
            cursor: Mutex::new(0),
        }
    }

    pub fn from_path(path: &Path, name: &str) -> Result<Self, ModelError> {
        Ok(Self::new(Transcript::from_path(path, name)?))
    }

    pub fn from_name(name: &str) -> Result<Self, ModelError> {
        Self::from_path(&transcript_path(name), name)
    }

    #[must_use]
    pub fn transcript(&self) -> &Transcript {
        &self.transcript
    }

    /// 已消费的调用数。
    #[must_use]
    pub fn position(&self) -> usize {
        *self.cursor.lock().expect("锁未被毒化")
    }

    fn next(&self, request: &ModelRequest) -> Result<TranscriptRecord, ModelError> {
        let digest = request_digest(request);
        let mut cursor = self.cursor.lock().expect("锁未被毒化");
        let index = *cursor;
        let Some(record) = self.transcript.records.get(index) else {
            return Err(ModelError::Config(format!(
                "transcript '{}' 只有 {} 次调用，缺少第 {} 次（{MODEL_MODE_ENV}=replay 不会联网；重新录制）",
                self.transcript.name,
                self.transcript.records.len(),
                index + 1
            )));
        };
        let recorded = if record.request_digest.is_empty() {
            request_digest(&record.request)
        } else {
            record.request_digest.clone()
        };
        if recorded != digest {
            return Err(ModelError::Config(format!(
                "transcript '{}' 第 {} 次请求不匹配（prompt / 工具 / 采样参数在录制后变了？）\
                 录制 {}，当前 {}。重新录制或修正调用方。",
                self.transcript.name,
                index + 1,
                short_digest(&recorded),
                short_digest(&digest)
            )));
        }
        *cursor += 1;
        Ok(record.clone())
    }
}

fn short_digest(digest: &str) -> &str {
    digest.get(..12).unwrap_or(digest)
}

#[async_trait]
impl Model for TranscriptModel {
    fn label(&self) -> Option<&str> {
        // transcript 里录下的厂商模型名（fixture 固定值，低基数）。
        self.transcript.model.as_deref()
    }

    async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        Ok(self.next(request)?.response)
    }

    async fn stream(
        &self,
        request: &ModelRequest,
        sink: PieceSink<'_>,
    ) -> Result<ModelResponse, ModelError> {
        let record = self.next(request)?;
        for piece in &record.pieces {
            sink(piece.clone());
        }
        Ok(record.response)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use roostbot_agent::message::Message;
    use roostbot_agent::model::Usage;

    fn request(content: &str) -> ModelRequest {
        ModelRequest {
            system: Some("你是测试".to_owned()),
            messages: vec![Message::user(content)],
            tools: Vec::new(),
            temperature: None,
            max_output_tokens: None,
        }
    }

    fn response(text: &str) -> ModelResponse {
        ModelResponse {
            text: Some(text.to_owned()),
            usage: Usage {
                input_tokens: 10,
                output_tokens: 2,
                ..Usage::default()
            },
            ..ModelResponse::default()
        }
    }

    #[test]
    fn mode_parsing_is_strict_about_unknown_values() {
        assert_eq!(ModelMode::parse(None).unwrap(), ModelMode::Live);
        assert_eq!(ModelMode::parse(Some("  ")).unwrap(), ModelMode::Live);
        assert_eq!(ModelMode::parse(Some("LIVE")).unwrap(), ModelMode::Live);
        assert_eq!(ModelMode::parse(Some("record")).unwrap(), ModelMode::Record);
        assert_eq!(ModelMode::parse(Some("replay")).unwrap(), ModelMode::Replay);
        assert!(ModelMode::parse(Some("playback")).is_err());
    }

    #[test]
    fn digest_ignores_volatile_message_fields() {
        let a = request("同一句话");
        let mut b = request("同一句话");
        // 新构造的 Message 自带不同的 uuid 与 created_at；user 消息上的 reasoning
        // 本来就不上 wire（`to_sdk_message` 只有 assistant 分支写 reasoning_content）。
        b.messages = vec![Message::user("同一句话")];
        b.messages[0].reasoning = Some("每次生成的思考都不一样".to_owned());
        assert_eq!(request_digest(&a), request_digest(&b));
    }

    /// assistant 的 `reasoning` 真的会以 `reasoning_content` 发给上游，所以它
    /// 必须进指纹；没有它就是旧形状，指纹不变（DeepSeek 思考模式的工具续跑
    /// 依赖这个字段，回放要能把"带 reasoning / 不带"判成两条请求）。
    #[test]
    fn digest_covers_assistant_reasoning_only_when_present() {
        let mut plain = request("问题");
        plain.messages.push(Message::assistant("回答", Vec::new()));
        let baseline = request_digest(&plain);

        let mut with_reasoning = plain.clone();
        with_reasoning.messages.last_mut().unwrap().reasoning = Some("想过一下".to_owned());
        assert_ne!(request_digest(&with_reasoning), baseline);

        // 纯文本 assistant 不携带 reasoning：与基线逐字节一致。
        let mut cleared = with_reasoning.clone();
        cleared.messages.last_mut().unwrap().reasoning = None;
        assert_eq!(request_digest(&cleared), baseline);
    }

    /// provider 不透明内容真的发给上游，因此必须进请求指纹；空数组不改变旧指纹。
    #[test]
    fn digest_covers_provider_opaque_content_only_when_present() {
        let mut plain = request("问题");
        plain.messages.push(Message::assistant("回答", Vec::new()));
        let baseline = request_digest(&plain);

        let mut with_opaque = plain.clone();
        with_opaque.messages.last_mut().unwrap().opaque =
            vec![roostbot_agent::message::ProviderOpaqueBlock::Thinking {
                index: 0,
                thinking: "想一下".into(),
                signature: Some("sig".into()),
            }];
        assert_ne!(request_digest(&with_opaque), baseline);

        let mut without = with_opaque.clone();
        without.messages.last_mut().unwrap().opaque.clear();
        assert_eq!(
            request_digest(&without),
            baseline,
            "没有不透明内容的请求指纹与旧形状一致"
        );
    }

    #[test]
    fn digest_covers_prompt_tools_and_sampling() {
        let base = request("问题");
        let mut changed = request("问题");
        changed.tools.push(roostbot_agent::tool::ToolSpec {
            name: "read_file".to_owned(),
            description: "读文件".to_owned(),
            parameters: serde_json::json!({"type": "object"}),
        });
        assert_ne!(request_digest(&base), request_digest(&changed));

        let mut temperature = request("问题");
        temperature.temperature = Some(0.2);
        assert_ne!(request_digest(&base), request_digest(&temperature));
    }

    #[test]
    fn transcript_json_round_trips() {
        let mut transcript = Transcript::new("round-trip");
        transcript.push(
            &request("hi"),
            vec![StreamPiece::Text("你".into())],
            &response("你好"),
        );
        let json = transcript.to_json().unwrap();
        let back = Transcript::from_json(&json, "fallback").unwrap();
        assert_eq!(back.name, "round-trip");
        assert_eq!(back.len(), 1);
        assert_eq!(back.records()[0].pieces, [StreamPiece::Text("你".into())]);
        assert_eq!(back.records()[0].response.text.as_deref(), Some("你好"));
    }

    #[test]
    fn missing_transcript_is_a_config_error_not_a_network_fallback() {
        let err = TranscriptModel::from_path(Path::new("/definitely/missing.json"), "missing")
            .unwrap_err()
            .to_string();
        assert!(err.contains("replay"), "{err}");
        assert!(err.contains("不会回退到网络"), "{err}");
    }

    #[test]
    fn version_mismatch_is_rejected() {
        let json = serde_json::json!({
            "version": TRANSCRIPT_VERSION + 1,
            "name": "future",
            "records": []
        });
        let err = Transcript::from_json(&json.to_string(), "future").unwrap_err();
        assert!(err.to_string().contains("版本"), "{err}");
    }

    #[tokio::test]
    async fn replay_emits_recorded_pieces_and_consumes_in_order() {
        let mut transcript = Transcript::new("two");
        transcript.push(
            &request("一"),
            vec![StreamPiece::Text("甲".into())],
            &response("甲"),
        );
        transcript.push(
            &request("二"),
            vec![StreamPiece::Text("乙".into())],
            &response("乙"),
        );
        let model = TranscriptModel::new(transcript);

        let mut pieces = Vec::new();
        let first = model
            .stream(&request("一"), &mut |piece| pieces.push(piece))
            .await
            .unwrap();
        assert_eq!(first.text.as_deref(), Some("甲"));
        assert_eq!(pieces, [StreamPiece::Text("甲".into())]);
        assert_eq!(model.position(), 1);

        let second = model.complete(&request("二")).await.unwrap();
        assert_eq!(second.text.as_deref(), Some("乙"));
        assert_eq!(model.position(), 2);
    }

    #[tokio::test]
    async fn replay_fails_on_request_drift_and_exhaustion() {
        let mut transcript = Transcript::new("strict");
        transcript.push(&request("一"), Vec::new(), &response("甲"));
        let model = TranscriptModel::new(transcript);

        let drift = model.complete(&request("不一样的问题")).await.unwrap_err();
        assert!(drift.to_string().contains("不匹配"), "{drift}");
        assert_eq!(model.position(), 0, "不匹配不推进游标");

        model.complete(&request("一")).await.unwrap();
        let exhausted = model.complete(&request("一")).await.unwrap_err();
        assert!(exhausted.to_string().contains("缺少第 2 次"), "{exhausted}");
    }

    /// 录制模型必须原样转发流式片段，并把完整 response / usage 写下来。
    #[tokio::test]
    async fn recording_model_tees_pieces_and_persists() {
        #[derive(Debug)]
        struct CountingModel {
            calls: AtomicUsize,
        }

        #[async_trait]
        impl Model for CountingModel {
            async fn complete(&self, _request: &ModelRequest) -> Result<ModelResponse, ModelError> {
                Ok(response("complete"))
            }

            async fn stream(
                &self,
                request: &ModelRequest,
                sink: PieceSink<'_>,
            ) -> Result<ModelResponse, ModelError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                sink(StreamPiece::Text("你".into()));
                sink(StreamPiece::Text("好".into()));
                let _ = request;
                Ok(response("你好"))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rec.json");
        let inner = Arc::new(CountingModel {
            calls: AtomicUsize::new(0),
        });
        let recorder = RecordingModel::create(inner, "rec", &path);
        let mut pieces = Vec::new();
        let reply = recorder
            .stream(&request("hi"), &mut |piece| pieces.push(piece))
            .await
            .unwrap();
        assert_eq!(reply.text.as_deref(), Some("你好"));
        assert_eq!(pieces.len(), 2, "转发不受录制影响");
        assert_eq!(recorder.transcript().len(), 1);
        assert!(path.exists(), "每次调用后都要落盘");

        let replay_model = TranscriptModel::from_path(&path, "rec").unwrap();
        let mut replayed = Vec::new();
        let replayed_reply = replay_model
            .stream(&request("hi"), &mut |piece| replayed.push(piece))
            .await
            .unwrap();
        assert_eq!(replayed_reply.text.as_deref(), Some("你好"));
        assert_eq!(replayed.len(), 2);
        assert_eq!(replayed_reply.usage.input_tokens, 10);
    }
}
