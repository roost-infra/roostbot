//! 插件清单（manifest）的**严格 schema**与校验。
//!
//! 形状（契约 `docs/contracts/plugins.md` §1）：
//!
//! ```jsonc
//! {
//!   "name": "market-brief",              // 必填，`[a-z0-9-]{1,64}`
//!   "version": "1.2.0",                  // 必填
//!   "description": "…",                  // 可选
//!   "tools": [{                          // 必填；单插件 ≤ 32
//!     "name": "fetch_quote",             // 必填，`[a-z0-9_-]{1,64}`
//!     "description": "…",               // 必填
//!     "parameters": {"type": "object"}   // 必填，JSON Schema 对象
//!   }],
//!   "commands": ["brief"],               // 可选
//!   "permissions": ["fs:read"]           // 可选；高危权限见 [`HIGH_RISK_PERMISSIONS`]
//! }
//! ```
//!
//! 三条硬约束（与 `routes/mcp.rs` 的 import 同一套做法：**先全量校验再落库**）：
//! 1. **未知字段一律拒绝**——拼错的 `premissions` 不能被静默忽略，
//!    否则用户以为授了权而实际没有；
//! 2. 每个错误都带**字段路径**（`tools[2].name`），前端能直接定位；
//! 3. 校验是纯函数：`parse` 不碰 I/O，store 只接收已校验的 [`PluginManifest`]，
//!    所以不存在"写了一半才失败"的清单。
//!
//! `permissions` 不做白名单（插件生态会出现新权限），只校验格式；
//! **高危权限改变工具的审批语义**：清单里出现 [`HIGH_RISK_PERMISSIONS`] 之一时，
//! 该插件的所有工具都进"必须审批"的工具面（见 `roostbot_api::plugin_tools`）。

use std::collections::HashSet;

use serde_json::{Map, Value};
use thiserror::Error;

/// 插件名（进 URL 路径）：与迁移 `0018_plugins.sql` 的 check 约束同一份定义。
pub const PLUGIN_NAME_PATTERN: &str = "^[a-z0-9-]{1,64}$";

/// 清单上限：256 KiB（**落库前**按收到的字节数判定）。
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;

/// 单次上传的文件上限：2 MiB（base64 解码后的字节数）。
pub const MAX_UPLOAD_BYTES: usize = 2 * 1024 * 1024;

/// 单插件工具上限。
pub const MAX_PLUGIN_TOOLS: usize = 32;

/// 单插件命令上限。
pub const MAX_COMMANDS: usize = 64;

/// 单插件权限上限。
pub const MAX_PERMISSIONS: usize = 32;

const MAX_VERSION_CHARS: usize = 64;
const MAX_DESCRIPTION_CHARS: usize = 2_000;
const MAX_TOOL_NAME_CHARS: usize = 64;
const MAX_COMMAND_CHARS: usize = 64;
const MAX_PERMISSION_CHARS: usize = 64;

/// 高危权限：出现任意一条，插件的工具调用**必须走审批**。
///
/// 判定的理由不是"这些字符串特殊"，而是它们对应的能力一旦被模型自动调用就无法
/// 事后撤销：写宿主文件、执行进程、出网、读密钥。v1 没有插件执行管线，
/// 所以这层判定落在工具面上（`Tool::requires_approval`），由 `ApprovalGate` 消费。
pub const HIGH_RISK_PERMISSIONS: &[&str] = &[
    "exec",
    "shell",
    "fs:write",
    "fs:delete",
    "net:outbound",
    "secrets:read",
];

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

    /// 整个清单位于哪个字段（解析失败 / 超限 / 未知结构）。
    #[must_use]
    pub fn manifest(reason: impl Into<String>) -> Self {
        Self::new("manifest", reason)
    }

    /// 把子字段错误挂到父路径下（`name` → `tools[0].name`）。
    fn under(mut self, prefix: &str) -> Self {
        self.field = format!("{prefix}.{}", self.field);
        self
    }
}

/// 清单里的一条工具声明。
#[derive(Debug, Clone, PartialEq)]
pub struct PluginTool {
    pub name: String,
    pub description: String,
    /// 原样的 JSON Schema；注入工具面时直接使用。
    pub parameters: Value,
}

impl PluginTool {
    #[must_use]
    pub fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("name".to_owned(), Value::String(self.name.clone()));
        object.insert(
            "description".to_owned(),
            Value::String(self.description.clone()),
        );
        object.insert("parameters".to_owned(), self.parameters.clone());
        Value::Object(object)
    }
}

/// 校验过的插件清单。
///
/// **只能**通过 [`PluginManifest::parse`] / [`PluginManifest::parse_bytes`] 构造，
/// 因此 store 拿到的清单一定是合法的。
#[derive(Debug, Clone, PartialEq)]
pub struct PluginManifest {
    pub name: String,
    pub version: String,
    pub description: Option<String>,
    pub tools: Vec<PluginTool>,
    pub commands: Vec<String>,
    pub permissions: Vec<String>,
}

impl PluginManifest {
    /// 从**原始请求体字节**解析：先判 256 KiB 上限，再判 JSON，最后判 schema。
    ///
    /// 顺序是刻意的：超限的请求不该被 JSON 解析器读进内存再报"字段非法"。
    pub fn parse_bytes(bytes: &[u8]) -> Result<Self, ManifestError> {
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(ManifestError::manifest(format!(
                "清单超过 {MAX_MANIFEST_BYTES} 字节上限（收到 {}）",
                bytes.len()
            )));
        }
        let value: Value = serde_json::from_slice(bytes)
            .map_err(|err| ManifestError::manifest(format!("不是合法 JSON: {err}")))?;
        Self::parse(&value)
    }

    /// schema 校验。纯函数：不读文件、不查库。
    pub fn parse(value: &Value) -> Result<Self, ManifestError> {
        let object = value
            .as_object()
            .ok_or_else(|| ManifestError::manifest("清单必须是 JSON 对象"))?;
        reject_unknown_fields(
            object,
            "manifest",
            &[
                "name",
                "version",
                "description",
                "tools",
                "commands",
                "permissions",
            ],
        )?;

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

        let tools = parse_tools(object)?;
        let commands = parse_string_list(
            object,
            "commands",
            MAX_COMMANDS,
            MAX_COMMAND_CHARS,
            is_valid_command,
            "小写字母/数字/-",
        )?;
        let permissions = parse_string_list(
            object,
            "permissions",
            MAX_PERMISSIONS,
            MAX_PERMISSION_CHARS,
            is_valid_permission,
            "小写字母/数字/:/_/-",
        )?;

        Ok(Self {
            name,
            version,
            description,
            tools,
            commands,
            permissions,
        })
    }

    /// 清单里是否声明了高危权限（决定工具是否必须走审批）。
    #[must_use]
    pub fn has_high_risk_permissions(&self) -> bool {
        self.permissions
            .iter()
            .any(|permission| is_high_risk_permission(permission))
    }

    /// 回写成可再导入的 JSON（`GET …/export` 用它，保证 round-trip）。
    #[must_use]
    pub fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("name".to_owned(), Value::String(self.name.clone()));
        object.insert("version".to_owned(), Value::String(self.version.clone()));
        if let Some(description) = &self.description {
            object.insert("description".to_owned(), Value::String(description.clone()));
        }
        object.insert(
            "tools".to_owned(),
            Value::Array(self.tools.iter().map(PluginTool::to_value).collect()),
        );
        object.insert(
            "commands".to_owned(),
            Value::Array(self.commands.iter().cloned().map(Value::String).collect()),
        );
        object.insert(
            "permissions".to_owned(),
            Value::Array(
                self.permissions
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
        Value::Object(object)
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

/// 权限是否属于高危集合。
#[must_use]
pub fn is_high_risk_permission(permission: &str) -> bool {
    HIGH_RISK_PERMISSIONS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(permission))
}

fn is_valid_version(version: &str) -> bool {
    (1..=MAX_VERSION_CHARS).contains(&version.chars().count())
        && version
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '+' | '-'))
}

fn is_valid_tool_name(name: &str) -> bool {
    (1..=MAX_TOOL_NAME_CHARS).contains(&name.chars().count())
        && name
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '_' | '-'))
}

fn is_valid_command(command: &str) -> bool {
    (1..=MAX_COMMAND_CHARS).contains(&command.chars().count())
        && command
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
}

fn is_valid_permission(permission: &str) -> bool {
    (1..=MAX_PERMISSION_CHARS).contains(&permission.chars().count())
        && permission.chars().all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, ':' | '_' | '-')
        })
}

fn reject_unknown_fields(
    object: &Map<String, Value>,
    prefix: &str,
    allowed: &[&str],
) -> Result<(), ManifestError> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ManifestError::new(
                if prefix == "manifest" {
                    key.clone()
                } else {
                    format!("{prefix}.{key}")
                },
                "未知字段",
            ));
        }
    }
    Ok(())
}

fn required_str(object: &Map<String, Value>, field: &str) -> Result<String, ManifestError> {
    match object.get(field) {
        None | Some(Value::Null) => Err(ManifestError::new(field, "必填")),
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(ManifestError::new(field, "必须是字符串")),
    }
}

fn optional_str(object: &Map<String, Value>, field: &str) -> Result<Option<String>, ManifestError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(ManifestError::new(field, "必须是字符串")),
    }
}

fn parse_tools(object: &Map<String, Value>) -> Result<Vec<PluginTool>, ManifestError> {
    let Some(value) = object.get("tools") else {
        return Err(ManifestError::new("tools", "必填"));
    };
    let array = value
        .as_array()
        .ok_or_else(|| ManifestError::new("tools", "必须是数组"))?;
    if array.len() > MAX_PLUGIN_TOOLS {
        return Err(ManifestError::new(
            "tools",
            format!("单插件工具上限 {MAX_PLUGIN_TOOLS}，收到 {}", array.len()),
        ));
    }

    let mut tools = Vec::with_capacity(array.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(array.len());
    for (index, item) in array.iter().enumerate() {
        let prefix = format!("tools[{index}]");
        let entry = item
            .as_object()
            .ok_or_else(|| ManifestError::new(&prefix, "必须是对象"))?;
        reject_unknown_fields(entry, &prefix, &["name", "description", "parameters"])?;

        let name = required_str(entry, "name").map_err(|err| err.under(&prefix))?;
        if !is_valid_tool_name(&name) {
            return Err(ManifestError::new(
                format!("{prefix}.name"),
                format!("必须是 1–{MAX_TOOL_NAME_CHARS} 位小写字母/数字/_/-，收到 {name:?}"),
            ));
        }
        if !seen.insert(name.clone()) {
            return Err(ManifestError::new(
                format!("{prefix}.name"),
                format!("工具名重复: {name}"),
            ));
        }
        let description = required_str(entry, "description").map_err(|err| err.under(&prefix))?;
        if description.chars().count() > MAX_DESCRIPTION_CHARS {
            return Err(ManifestError::new(
                format!("{prefix}.description"),
                format!("最多 {MAX_DESCRIPTION_CHARS} 个字符"),
            ));
        }
        let parameters = entry
            .get("parameters")
            .ok_or_else(|| ManifestError::new(format!("{prefix}.parameters"), "必填"))?;
        let parameters_object = parameters.as_object().ok_or_else(|| {
            ManifestError::new(format!("{prefix}.parameters"), "必须是 JSON Schema 对象")
        })?;
        if let Some(kind) = parameters_object.get("type")
            && kind.as_str() != Some("object")
        {
            return Err(ManifestError::new(
                format!("{prefix}.parameters.type"),
                "工具参数 schema 的 type 只能是 object",
            ));
        }

        tools.push(PluginTool {
            name,
            description,
            parameters: parameters.clone(),
        });
    }
    Ok(tools)
}

fn parse_string_list(
    object: &Map<String, Value>,
    field: &str,
    max_items: usize,
    max_chars: usize,
    is_valid: fn(&str) -> bool,
    allowed_hint: &str,
) -> Result<Vec<String>, ManifestError> {
    let Some(value) = object.get(field) else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let array = value
        .as_array()
        .ok_or_else(|| ManifestError::new(field, "必须是字符串数组"))?;
    if array.len() > max_items {
        return Err(ManifestError::new(
            field,
            format!("上限 {max_items} 条，收到 {}", array.len()),
        ));
    }
    let mut items = Vec::with_capacity(array.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(array.len());
    for (index, item) in array.iter().enumerate() {
        let raw = item
            .as_str()
            .ok_or_else(|| ManifestError::new(format!("{field}[{index}]"), "必须是字符串"))?;
        if !is_valid(raw) {
            return Err(ManifestError::new(
                format!("{field}[{index}]"),
                format!("必须是 1–{max_chars} 位{allowed_hint}，收到 {raw:?}"),
            ));
        }
        if !seen.insert(raw) {
            return Err(ManifestError::new(
                format!("{field}[{index}]"),
                format!("重复的条目: {raw}"),
            ));
        }
        items.push(raw.to_owned());
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn minimal() -> Value {
        json!({
            "name": "market-brief",
            "version": "1.0.0",
            "tools": [
                {
                    "name": "fetch_quote",
                    "description": "读一条行情",
                    "parameters": {"type": "object", "properties": {}}
                }
            ]
        })
    }

    #[test]
    fn valid_manifest_round_trips() {
        let manifest = PluginManifest::parse(&minimal()).expect("合法清单");
        assert_eq!(manifest.name, "market-brief");
        assert_eq!(manifest.tools.len(), 1);
        assert!(manifest.commands.is_empty());
        assert!(manifest.permissions.is_empty());
        assert!(!manifest.has_high_risk_permissions());

        // export → 再导入必须得到同一个清单（round-trip）。
        let exported = manifest.to_value();
        let again = PluginManifest::parse(&exported).expect("导出的清单可再导入");
        assert_eq!(again, manifest);
    }

    #[test]
    fn missing_required_field_names_the_field() {
        let mut value = minimal();
        value.as_object_mut().expect("对象").remove("version");
        let err = PluginManifest::parse(&value).expect_err("缺 version");
        assert_eq!(err.field, "version");
    }

    #[test]
    fn bad_name_is_rejected() {
        for name in ["Market_Brief", "", "a".repeat(65).as_str(), "行情", "-ok_"] {
            let mut value = minimal();
            value["name"] = json!(name);
            let err = PluginManifest::parse(&value).expect_err("非法名");
            assert_eq!(err.field, "name", "{name:?}");
        }
    }

    #[test]
    fn too_many_tools_is_rejected() {
        let tools: Vec<Value> = (0..=MAX_PLUGIN_TOOLS)
            .map(|index| {
                json!({
                    "name": format!("tool_{index}"),
                    "description": "d",
                    "parameters": {"type": "object"}
                })
            })
            .collect();
        let mut value = minimal();
        value["tools"] = Value::Array(tools);
        let err = PluginManifest::parse(&value).expect_err("工具过多");
        assert_eq!(err.field, "tools");
    }

    #[test]
    fn unknown_fields_are_rejected_not_ignored() {
        let mut value = minimal();
        value["premissions"] = json!(["exec"]);
        let err = PluginManifest::parse(&value).expect_err("拼错的字段");
        assert_eq!(err.field, "premissions");

        let mut value = minimal();
        value["tools"][0]["input_schema"] = json!({});
        let err = PluginManifest::parse(&value).expect_err("工具里的未知字段");
        assert_eq!(err.field, "tools[0].input_schema");
    }

    #[test]
    fn high_risk_permissions_mark_the_manifest() {
        let mut value = minimal();
        value["permissions"] = json!(["fs:read", "fs:write"]);
        let manifest = PluginManifest::parse(&value).expect("合法权限");
        assert!(manifest.has_high_risk_permissions());

        let mut value = minimal();
        value["permissions"] = json!(["fs:read", "ui:panel"]);
        assert!(
            !PluginManifest::parse(&value)
                .expect("合法权限")
                .has_high_risk_permissions()
        );
    }

    #[test]
    fn duplicate_tool_names_and_bad_parameters_are_rejected() {
        let mut value = minimal();
        value["tools"] = json!([
            {"name": "t", "description": "d", "parameters": {"type": "object"}},
            {"name": "t", "description": "d", "parameters": {"type": "object"}}
        ]);
        let err = PluginManifest::parse(&value).expect_err("重复工具名");
        assert_eq!(err.field, "tools[1].name");

        let mut value = minimal();
        value["tools"][0]["parameters"] = json!(["not", "an", "object"]);
        let err = PluginManifest::parse(&value).expect_err("参数不是对象");
        assert_eq!(err.field, "tools[0].parameters");

        let mut value = minimal();
        value["tools"][0]["parameters"] = json!({"type": "array"});
        let err = PluginManifest::parse(&value).expect_err("参数 type 不是 object");
        assert_eq!(err.field, "tools[0].parameters.type");
    }

    #[test]
    fn oversized_manifest_is_rejected_before_parsing() {
        let bytes = vec![b'a'; MAX_MANIFEST_BYTES + 1];
        let err = PluginManifest::parse_bytes(&bytes).expect_err("超限");
        assert_eq!(err.field, "manifest");

        let err = PluginManifest::parse_bytes(b"{not json").expect_err("坏 JSON");
        assert_eq!(err.field, "manifest");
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
