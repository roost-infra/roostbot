//! 插件清单（`plugin.json`）的**宽容 schema**与校验（批次 12c）。
//!
//! 形状（Agent Plugins 规范 / `docs/contracts/plugins.md` §1）：
//!
//! ```jsonc
//! {
//!   "name": "market-brief",        // 必填，`[a-z0-9-]{1,64}`
//!   "version": "1.2.0",            // 必填，1–64 位字母/数字/.+-
//!   "description": "…",            // 可选
//!   "author": "…",                 // 可选
//!   "license": "MIT",              // 可选
//!   "keywords": ["行情", "简报"]    // 可选
//! }
//! ```
//!
//! 与批次 12b 的严格 schema 相反：**未知顶层字段一律容忍并原样保留**。
//! 插件规范仍在演进，一个新字段不该让旧构建拒绝整个包；真正致命的是
//! `name` / `version` 缺失或格式非法（→ 422 `invalid_plugin_manifest`，带 `field`）。
//!
//! 注意这里**没有 tools / commands / permissions**：插件不是工具宿主，而是
//! 分发包装——工具属于 MCP server，技能属于 skill 行（见迁移 `0023` 与
//! `plugin_fanout`）。清单只回答"这个包叫什么、谁写的、怎么描述自己"。

use serde_json::{Map, Value};
use thiserror::Error;

/// 插件名（进 URL 路径）：与迁移 `0018_plugins.sql` 的 check 约束同一份定义。
pub const PLUGIN_NAME_PATTERN: &str = "^[a-z0-9-]{1,64}$";

/// `plugin.json` 上限：256 KiB（**落库前**按收到的字节数判定）。
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;

/// 插件包（zip / tar.gz）上限：8 MiB。
pub const MAX_PACKAGE_BYTES: usize = 8 * 1024 * 1024;

/// 解包后的总字节上限（防 zip bomb）。
pub const MAX_UNPACKED_BYTES: usize = 64 * 1024 * 1024;

/// 包里的文件数上限（防"百万个空文件"）。
pub const MAX_PACKAGE_FILES: usize = 2_000;

/// README 原文上限（export 会原样回写，所以不能无限存）。
pub const MAX_README_BYTES: usize = 64 * 1024;

const MAX_VERSION_CHARS: usize = 64;
const MAX_DESCRIPTION_CHARS: usize = 2_000;

/// 清单校验错误。`field` 是出网的字段路径，`reason` 给人看。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("清单字段 {field} 非法: {reason}")]
pub struct ManifestError {
    pub field: String,
    pub reason: String,
}

impl ManifestError {
    #[must_use]
    pub fn new(field: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            field: field.into(),
            reason: reason.into(),
        }
    }

    /// 整个清单位于哪个字段（解析失败 / 超限 / 不是对象）。
    #[must_use]
    pub fn manifest(reason: impl Into<String>) -> Self {
        Self::new("manifest", reason)
    }
}

/// 校验过的插件清单。原文整体保留（未知字段也保留），export 直接回写。
#[derive(Debug, Clone, PartialEq)]
pub struct PluginManifest {
    pub name: String,
    pub version: String,
    pub description: Option<String>,
    pub author: Option<String>,
    pub license: Option<String>,
    pub keywords: Vec<String>,
    /// `plugin.json` 的完整原文（含未知顶层字段）。
    raw: Value,
}

impl PluginManifest {
    /// 从**原始字节**解析：先判 256 KiB 上限，再判 JSON，最后判必填字段。
    pub fn parse_bytes(bytes: &[u8]) -> Result<Self, ManifestError> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(ManifestError::manifest(format!(
                "plugin.json 超过 {MAX_MANIFEST_BYTES} 字节上限（收到 {}）",
                bytes.len()
            )));
        }
        let value: Value = serde_json::from_slice(bytes)
            .map_err(|err| ManifestError::new("plugin.json", format!("不是合法 JSON: {err}")))?;
        Self::parse(&value)
    }

    /// schema 校验。纯函数：不读文件、不查库。未知字段**不报错**。
    pub fn parse(value: &Value) -> Result<Self, ManifestError> {
        let object = value
            .as_object()
            .ok_or_else(|| ManifestError::new("plugin.json", "plugin.json 必须是 JSON 对象"))?;

        let name = required_str(object, "name")?;
        if !is_valid_plugin_name(&name) {
            return Err(ManifestError::new(
                "name",
                format!("必须匹配 {PLUGIN_NAME_PATTERN}，收到 {name:?}"),
            ));
        }
        let version = required_str(object, "version")?;
        if !is_valid_version(&version) {
            return Err(ManifestError::new(
                "version",
                format!(
                    "必须是 1–{MAX_VERSION_CHARS} 位字母/数字/.+-（例如 1.2.0），收到 {version:?}"
                ),
            ));
        }
        let description = optional_str(object, "description")?;
        if let Some(description) = &description
            && description.chars().count() > MAX_DESCRIPTION_CHARS
        {
            return Err(ManifestError::new(
                "description",
                format!("最多 {MAX_DESCRIPTION_CHARS} 个字符"),
            ));
        }
        let author = optional_str(object, "author")?;
        let license = optional_str(object, "license")?;
        let keywords = optional_str_list(object, "keywords")?;

        Ok(Self {
            name,
            version,
            description,
            author,
            license,
            keywords,
            raw: value.clone(),
        })
    }

    /// 回写成可再导入的 JSON：**原文**，未知字段也在（export round-trip）。
    #[must_use]
    pub fn to_value(&self) -> Value {
        self.raw.clone()
    }
}

/// 插件名是否合法（与数据库 check 约束同一套规则）。
#[must_use]
pub fn is_valid_plugin_name(name: &str) -> bool {
    (1..=64).contains(&name.chars().count())
        && name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
}

pub fn is_valid_version(version: &str) -> bool {
    (1..=MAX_VERSION_CHARS).contains(&version.chars().count())
        && version
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '+' | '-'))
}

fn required_str(object: &Map<String, Value>, field: &str) -> Result<String, ManifestError> {
    match object.get(field) {
        None | Some(Value::Null) => Err(ManifestError::new(field, "必填")),
        Some(Value::String(value)) if value.trim().is_empty() => {
            Err(ManifestError::new(field, "不能为空"))
        }
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(ManifestError::new(field, "必须是字符串")),
    }
}

fn optional_str(object: &Map<String, Value>, field: &str) -> Result<Option<String>, ManifestError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if value.trim().is_empty() => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(ManifestError::new(field, "必须是字符串")),
    }
}

fn optional_str_list(
    object: &Map<String, Value>,
    field: &str,
) -> Result<Vec<String>, ManifestError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let item = item.as_str().ok_or_else(|| {
                    ManifestError::new(format!("{field}[{index}]"), "必须是字符串")
                })?;
                out.push(item.to_owned());
            }
            Ok(out)
        }
        Some(_) => Err(ManifestError::new(field, "必须是字符串数组")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn minimal() -> Value {
        json!({
            "name": "market-brief",
            "version": "1.0.0",
            "description": "每日行情简报",
        })
    }

    #[test]
    fn valid_manifest_round_trips_with_unknown_fields_kept() {
        let mut value = minimal();
        value["x-future-field"] = json!({"nested": [1, 2, 3]});
        value["author"] = json!("Roost");
        value["license"] = json!("MIT");
        value["keywords"] = json!(["行情", "简报"]);

        let manifest = PluginManifest::parse(&value).expect("合法清单");
        assert_eq!(manifest.name, "market-brief");
        assert_eq!(manifest.author.as_deref(), Some("Roost"));
        assert_eq!(manifest.license.as_deref(), Some("MIT"));
        assert_eq!(manifest.keywords, vec!["行情", "简报"]);

        // 未知顶层字段必须原样保留（export 回写的结构与上传的一致）。
        let exported = manifest.to_value();
        assert_eq!(exported["x-future-field"], json!({"nested": [1, 2, 3]}));
        assert_eq!(
            PluginManifest::parse(&exported).expect("导出的清单可再导入"),
            manifest
        );
    }

    #[test]
    fn missing_required_field_names_the_field() {
        let mut value = minimal();
        value.as_object_mut().expect("对象").remove("version");
        let err = PluginManifest::parse(&value).expect_err("缺 version");
        assert_eq!(err.field, "version");

        let mut value = minimal();
        value.as_object_mut().expect("对象").remove("name");
        let err = PluginManifest::parse(&value).expect_err("缺 name");
        assert_eq!(err.field, "name");
    }

    #[test]
    fn bad_name_and_version_are_rejected() {
        for name in ["Market_Brief", "", "a".repeat(65).as_str(), "行情", "-ok_"] {
            let mut value = minimal();
            value["name"] = json!(name);
            let err = PluginManifest::parse(&value).expect_err("非法名");
            assert_eq!(err.field, "name", "{name:?}");
        }
        for version in ["", "a".repeat(65).as_str(), "1.0 0"] {
            let mut value = minimal();
            value["version"] = json!(version);
            let err = PluginManifest::parse(&value).expect_err("非法版本");
            assert_eq!(err.field, "version", "{version:?}");
        }
    }

    #[test]
    fn wrong_optional_types_are_rejected() {
        let mut value = minimal();
        value["author"] = json!({"name": "x"});
        assert_eq!(
            PluginManifest::parse(&value)
                .expect_err("author 不是字符串")
                .field,
            "author"
        );

        let mut value = minimal();
        value["keywords"] = json!([1, 2]);
        assert_eq!(
            PluginManifest::parse(&value)
                .expect_err("keywords 里有非字符串")
                .field,
            "keywords[0]"
        );
    }

    #[test]
    fn oversized_manifest_is_rejected_before_parsing() {
        let bytes = vec![b'a'; MAX_MANIFEST_BYTES + 1];
        let err = PluginManifest::parse_bytes(&bytes).expect_err("超限");
        assert_eq!(err.field, "manifest");

        let err = PluginManifest::parse_bytes(b"{not json").expect_err("坏 JSON");
        assert_eq!(err.field, "plugin.json");
    }

    #[test]
    fn plugin_name_matches_the_database_check() {
        assert!(is_valid_plugin_name("market-brief"));
        assert!(is_valid_plugin_name("a"));
        assert!(is_valid_plugin_name(&"a".repeat(64)));
        assert!(!is_valid_plugin_name(""));
        assert!(!is_valid_plugin_name(&"a".repeat(65)));
        assert!(!is_valid_plugin_name("Market"));
        assert!(!is_valid_plugin_name("a_b"));
    }
}
