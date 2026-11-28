//! 工具参数的运行时 JSON Schema 校验。
//!
//! ## 为什么需要这一层
//!
//! `schemars`（内置工具）与 MCP server 的 `inputSchema` 都只负责**生成/提供**
//! schema：它被原样交给模型看，但模型给的参数过去只经过两道路径——
//! serde 反序列化（只看类型）与 MCP 的"是不是 JSON 对象"检查。schema 里写的
//! `minimum` / `pattern` / `maxLength` / `required` 因此**从未生效**，错误也要么
//! 是 serde 的英文类型错误，要么要等远端 server 回。分工见
//! `docs/design/tool-validation.md`。
//!
//! 这一层做三件事：
//!
//! 1. **按 schema 校验**（[`validate_args`]），只返回第一个违约；
//! 2. **编译缓存**（[`SchemaCache`]）：同一份 schema 只编译一次，后续调用直接
//!    复用已编译的 validator；
//! 3. **稳定错误形状**（[`ToolArgumentError`]）：带 JSON Pointer
//!    `instance_path`、`keyword` 与稳定 code `invalid_tool_arguments`，
//!    不把 schema 路径等内部结构回给调用方。
//!
//! ## 缓存键为什么不是"工具名"
//!
//! 工具名不唯一对应一份 schema：MCP server 可以重新同步 `tools/list`，同名工具的
//! `inputSchema` 会变；按工具名缓存会把旧 validator 留给新 schema。这里用
//! **schema 的规范化 JSON** 做键：同一份 schema（无论来自哪个工具）只编译一次，
//! schema 变了自然落到新键。对稳定工具而言，这就是"每个工具一个编译结果"。

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use jsonschema::Validator;
use serde_json::{Value, json};

/// 参数不合法时对外的稳定 code（HTTP 400 / 工具结果共用）。
pub const INVALID_TOOL_ARGUMENTS: &str = "invalid_tool_arguments";

/// schema 自身不合法时的内部 code（不是调用方的错，不应回 400）。
pub const TOOL_SCHEMA_INVALID: &str = "tool_schema_invalid";

/// 单条错误信息的上限：`ValidationError` 会把违约的实例值拼进文案
/// （例如一个很长的数组），截断后再进工具结果，避免把 context 撑爆。
const MESSAGE_LIMIT: usize = 300;

/// 工具参数校验失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolArgumentError {
    /// 参数本身违约。`instance_path` 是 JSON Pointer（根为 `""`）。
    Invalid {
        /// 违约值在参数里的位置（JSON Pointer，例如 `/days`、`/symbols/3`）。
        instance_path: String,
        /// 违约的 JSON Schema 关键字（`minimum` / `pattern` / `required` …）。
        keyword: String,
        /// `jsonschema` 给出的说明；已截断到 [`MESSAGE_LIMIT`]。
        message: String,
    },
    /// 工具的 schema 编译失败。属于工具/部署问题，不是参数问题；
    /// 对外文案只给一句“工具参数 schema 不合法”，细节只进日志。
    Schema { message: String },
}

impl ToolArgumentError {
    /// 把 `jsonschema` 的第一条错误转成稳定形状。
    fn from_validation(error: &jsonschema::ValidationError<'_>) -> Self {
        let instance_path = error.instance_path().to_string();
        let keyword = error.kind().keyword().to_owned();
        let message = truncate(&error.to_string(), MESSAGE_LIMIT);
        Self::Invalid {
            instance_path,
            keyword,
            message,
        }
    }

    fn from_schema(message: impl Into<String>) -> Self {
        Self::Schema {
            message: truncate(&message.into(), MESSAGE_LIMIT),
        }
    }

    /// 稳定机器可读 code。
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Invalid { .. } => INVALID_TOOL_ARGUMENTS,
            Self::Schema { .. } => TOOL_SCHEMA_INVALID,
        }
    }

    /// HTTP 面该用的状态码：参数错是 400；schema 坏是服务端问题。
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::Invalid { .. } => 400,
            Self::Schema { .. } => 500,
        }
    }

    /// 是否是“schema 自身不合法”（调用方应降级而不是拒绝合法调用）。
    #[must_use]
    pub const fn is_schema_error(&self) -> bool {
        matches!(self, Self::Schema { .. })
    }

    /// 违约位置的 JSON Pointer（schema 错误时是空串）。
    #[must_use]
    pub fn instance_path(&self) -> &str {
        match self {
            Self::Invalid { instance_path, .. } => instance_path,
            Self::Schema { .. } => "",
        }
    }

    /// 违约关键字（schema 错误时是 `"schema"`）。
    #[must_use]
    pub fn keyword(&self) -> &str {
        match self {
            Self::Invalid { keyword, .. } => keyword,
            Self::Schema { .. } => "schema",
        }
    }

    /// 稳定的 HTTP `detail` 形状。
    ///
    /// **只回调用方需要的信息**：位置、关键字、可读说明。`schema_path` 之类的
    /// 内部结构刻意不出现（见 issue #54）。
    #[must_use]
    pub fn detail_json(&self) -> Value {
        match self {
            Self::Invalid {
                instance_path,
                keyword,
                message,
            } => json!({
                "code": INVALID_TOOL_ARGUMENTS,
                "message": "工具参数不合法",
                "instance_path": instance_path,
                "keyword": keyword,
                "reason": message,
            }),
            Self::Schema { .. } => json!({
                "code": TOOL_SCHEMA_INVALID,
                "message": "工具参数 schema 不合法",
            }),
        }
    }
}

impl fmt::Display for ToolArgumentError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid {
                instance_path,
                keyword,
                message,
            } => {
                if instance_path.is_empty() {
                    write!(f, "参数不满足 {keyword}：{message}")
                } else {
                    write!(f, "参数 {instance_path} 不满足 {keyword}：{message}")
                }
            }
            Self::Schema { message } => {
                write!(f, "工具参数 schema 无法编译（{message}）")
            }
        }
    }
}

impl std::error::Error for ToolArgumentError {}

/// 进工具协议：参数违约走 [`ToolError::Coded`]，保留稳定 code 与 JSON Pointer；
/// schema 坏属于内部问题，走 [`ToolError::Failed`]（不会被当成 400）。
impl From<ToolArgumentError> for roostbot_agent::tool::ToolError {
    fn from(error: ToolArgumentError) -> Self {
        match &error {
            ToolArgumentError::Invalid { .. } => Self::coded(error.code(), error.to_string()),
            ToolArgumentError::Schema { .. } => Self::Failed(error.to_string()),
        }
    }
}

/// 已编译 schema 的缓存。
///
/// 线程安全：`validate` 只在锁内做键查找/插入，校验本身在锁外跑（`Arc` 共享）。
/// 编译失败也会记住，避免每次调用都重试坏 schema。
#[derive(Debug, Default)]
pub struct SchemaCache {
    entries: Mutex<HashMap<String, Result<Arc<Validator>, String>>>,
    compiles: AtomicU64,
}

impl SchemaCache {
    /// 新建一个空缓存（测试用；生产用 [`global_cache`]）。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 按 schema 内容取已编译 validator；没有就编译并缓存。
    ///
    /// 返回 `Arc<Validator>`，校验在锁外进行，因此并发调用不会把工具执行串行化。
    ///
    /// # Errors
    ///
    /// schema 自身不合法时返回 [`ToolArgumentError::Schema`]。
    pub fn get_or_compile(&self, schema: &Value) -> Result<Arc<Validator>, ToolArgumentError> {
        let key = schema_key(schema);
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = entries.get(&key) {
            return match entry {
                Ok(validator) => Ok(Arc::clone(validator)),
                Err(message) => Err(ToolArgumentError::from_schema(message.clone())),
            };
        }

        // 编译时持锁：同一份 schema 的首次并发调用也只编译一次；编译内存 schema
        // 是纯 CPU、微秒级，锁争用远小于网络/工具本身的耗时。
        self.compiles.fetch_add(1, Ordering::Relaxed);
        let compiled = jsonschema::validator_for(schema)
            .map(Arc::new)
            .map_err(|error| error.to_string());
        entries.insert(key, compiled.clone());
        match compiled {
            Ok(validator) => Ok(validator),
            Err(message) => Err(ToolArgumentError::from_schema(message)),
        }
    }

    /// 校验参数，返回第一个违约。
    ///
    /// # Errors
    ///
    /// - 参数违约 → [`ToolArgumentError::Invalid`]；
    /// - schema 编译失败 → [`ToolArgumentError::Schema`]。
    pub fn validate(&self, schema: &Value, args: &Value) -> Result<(), ToolArgumentError> {
        let validator = self.get_or_compile(schema)?;
        validator
            .validate(args)
            .map_err(|error| ToolArgumentError::from_validation(&error))
    }

    /// 已编译次数（测试断言缓存命中用）。
    #[must_use]
    pub fn compilations(&self) -> u64 {
        self.compiles.load(Ordering::Relaxed)
    }
}

/// 进程级缓存：所有工具共用一份编译结果。
#[must_use]
pub fn global_cache() -> &'static SchemaCache {
    static CACHE: OnceLock<SchemaCache> = OnceLock::new();
    CACHE.get_or_init(SchemaCache::new)
}

/// 按 `schema` 校验 `args`，返回第一个违约。
///
/// 这是接入点的唯一入口：MCP 工具（`inputSchema` / 快照 schema）与内置工具
/// （`schemars` 生成的 `ToolSpec::parameters`）都调它。
///
/// # Errors
///
/// 参数违约或 schema 无法编译，见 [`ToolArgumentError`]。
pub fn validate_args(schema: &Value, args: &Value) -> Result<(), ToolArgumentError> {
    global_cache().validate(schema, args)
}

/// schema 的缓存键：规范化后的 JSON 文本。
///
/// `serde_json::Value` 是 `BTreeMap`/`Vec` 结构，同一份 schema 的序列化稳定；
/// 不同工具只要 schema 相同就共享一个编译结果。
fn schema_key(schema: &Value) -> String {
    serde_json::to_string(schema).unwrap_or_else(|_| schema.to_string())
}

/// 按字符边界截断，避免把 UTF-8 切坏。
fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut cut = text
        .char_indices()
        .nth(limit)
        .map_or(text.len(), |(index, _)| index);
    if cut == 0 {
        cut = text.len();
    }
    format!("{}…", &text[..cut])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "days": {"type": "integer", "minimum": 1},
                "symbol": {"type": "string", "pattern": "^[A-Z]+$", "maxLength": 8},
                "mode": {"type": "string", "enum": ["stocks", "indexes"]},
            },
            "required": ["symbol"],
            "additionalProperties": false,
        })
    }

    fn first_error(schema: &Value, args: &Value) -> ToolArgumentError {
        SchemaCache::new()
            .validate(schema, args)
            .expect_err("必须被拒")
    }

    #[test]
    fn legal_arguments_pass() {
        let cache = SchemaCache::new();
        cache
            .validate(
                &schema(),
                &json!({"symbol": "AAPL", "days": 30, "mode": "stocks"}),
            )
            .expect("合法参数必须通过");
    }

    #[test]
    fn minimum_violation_is_rejected_with_pointer() {
        let error = first_error(&schema(), &json!({"symbol": "AAPL", "days": 0}));
        assert_eq!(error.code(), INVALID_TOOL_ARGUMENTS);
        assert_eq!(error.status(), 400);
        assert_eq!(error.instance_path(), "/days");
        assert_eq!(error.keyword(), "minimum");
        assert!(error.to_string().contains("/days"), "{error}");
    }

    #[test]
    fn pattern_violation_is_rejected_with_pointer() {
        let error = first_error(&schema(), &json!({"symbol": "aapl"}));
        assert_eq!(error.instance_path(), "/symbol");
        assert_eq!(error.keyword(), "pattern");
    }

    #[test]
    fn max_length_violation_is_rejected() {
        let error = first_error(&schema(), &json!({"symbol": "ABCDEFGHI"}));
        assert_eq!(error.instance_path(), "/symbol");
        assert_eq!(error.keyword(), "maxLength");
    }

    #[test]
    fn required_violation_is_rejected_at_root() {
        let error = first_error(&schema(), &json!({"days": 3}));
        assert_eq!(error.instance_path(), "", "根级违约的 JSON Pointer 是空串");
        assert_eq!(error.keyword(), "required");
        assert!(error.to_string().contains("required"), "{error}");
    }

    #[test]
    fn additional_properties_violation_is_rejected() {
        let error = first_error(&schema(), &json!({"symbol": "AAPL", "surprise": true}));
        assert_eq!(error.instance_path(), "", "additionalProperties 在对象级报");
        assert_eq!(error.keyword(), "additionalProperties");
    }

    #[test]
    fn nested_array_pointer_is_exact() {
        let schema = json!({
            "type": "object",
            "properties": {
                "symbols": {
                    "type": "array",
                    "items": {"type": "string", "minLength": 1},
                }
            }
        });
        let error = first_error(&schema, &json!({"symbols": ["AAPL", ""]}));
        assert_eq!(error.instance_path(), "/symbols/1");
        assert_eq!(error.keyword(), "minLength");
    }

    #[test]
    fn detail_json_has_code_and_instance_path_and_no_schema_path() {
        let error = first_error(&schema(), &json!({"symbol": "aapl"}));
        let detail = error.detail_json();
        assert_eq!(detail["code"], INVALID_TOOL_ARGUMENTS);
        assert_eq!(detail["instance_path"], "/symbol");
        assert_eq!(detail["keyword"], "pattern");
        assert!(detail["message"].is_string());
        assert!(
            detail.get("schema_path").is_none(),
            "不泄露内部 schema 路径"
        );
    }

    /// 缓存：同一份 schema 两次调用只编译一次，第二次命中。
    #[test]
    fn schema_is_compiled_once() {
        let cache = SchemaCache::new();
        for _ in 0..2 {
            cache
                .validate(&schema(), &json!({"symbol": "AAPL"}))
                .expect("合法参数必须通过");
        }
        assert_eq!(cache.compilations(), 1, "两次调用只能编译一次");
    }

    /// schema 变了 → 新键、重新编译；旧键仍在（不同工具/版本各自一份）。
    #[test]
    fn changed_schema_gets_its_own_entry() {
        let cache = SchemaCache::new();
        cache
            .validate(&schema(), &json!({"symbol": "AAPL"}))
            .expect("第一版");
        let changed = json!({"type": "object", "required": ["symbol"]});
        cache
            .validate(&changed, &json!({"symbol": "AAPL"}))
            .expect("第二版");
        assert_eq!(cache.compilations(), 2);
    }

    /// 坏 schema 只编译一次；之后直接返回 schema 错误，不会每次重试。
    #[test]
    fn invalid_schema_is_cached_and_reported() {
        let cache = SchemaCache::new();
        let bad = json!({"type": "object", "required": "symbol"});
        for _ in 0..2 {
            let error = cache.validate(&bad, &json!({})).expect_err("schema 坏");
            assert!(error.is_schema_error(), "{error:?}");
            assert_eq!(error.code(), TOOL_SCHEMA_INVALID);
            assert_eq!(error.status(), 500);
        }
        assert_eq!(cache.compilations(), 1, "坏 schema 也只编译一次");
        assert_eq!(
            cache
                .validate(&bad, &json!({}))
                .expect_err("仍应报错")
                .detail_json()["code"],
            TOOL_SCHEMA_INVALID
        );
        assert!(
            !cache
                .validate(&bad, &json!({}))
                .expect_err("仍应报错")
                .detail_json()
                .to_string()
                .contains("required"),
            "schema 细节不回给调用方"
        );
    }

    /// 同一个缓存可以服务多份 schema；不同 schema 各编译一次。
    #[test]
    fn cache_serves_multiple_schemas() {
        let cache = SchemaCache::new();
        let a = json!({"type": "object", "required": ["a"]});
        let b = json!({"type": "object", "required": ["b"]});
        cache.validate(&a, &json!({"a": 1})).expect("a");
        cache.validate(&b, &json!({"b": 1})).expect("b");
        cache.validate(&a, &json!({"a": 2})).expect("a 命中");
        assert_eq!(cache.compilations(), 2);
    }

    #[test]
    fn truncate_keeps_utf8_boundaries() {
        let text = "中文".repeat(200);
        let cut = truncate(&text, 10);
        assert_eq!(cut.chars().count(), 11, "10 个字符 + 省略号");
        assert!(cut.ends_with('…'));
    }
}
