//! MCP 工具参数的本地校验。
//!
//! MCP 工具的参数由 server 的 `inputSchema` 描述，过去只检查"是不是 JSON 对象"，
//! 必填缺失/类型错误/越界都要等远端 server 回（多一次往返，且"参数错"与
//! "server 坏"混在一起）。这里在**调用上游之前**按 schema 校验：
//!
//! - 参数违约 → [`ToolError::Coded`]（`invalid_tool_arguments`，带 JSON Pointer），
//!   请求不会发出去；
//! - schema 自身编译失败 → 记录警告并**降级**为只检查对象：一个坏的 server
//!   schema 不该让本来可用的工具完全不可调用（fail open 的一侧，但与旧的
//!   "只查对象"行为一致）。
//!
//! 校验器本身在 `roostbot_tools::tool_args`（编译缓存与错误形状都在那边）。

use roostbot_agent::tool::ToolError;
use roostbot_tools::tool_args::validate_args;
use serde_json::Value;

/// 按 MCP `inputSchema` 校验一次 `tools/call` 的参数。
///
/// # Errors
///
/// 参数不是对象，或参数违反 schema（[`ToolError::Coded`] `invalid_tool_arguments`）。
pub(crate) fn validate_mcp_arguments(
    tool_name: &str,
    schema: &Value,
    args: &Value,
) -> Result<(), ToolError> {
    // 对象检查保留：它是旧行为，也是 schema 坏掉时的兜底。
    if !args.is_object() {
        return Err(ToolError::InvalidArgs(
            "MCP 工具参数必须是 JSON 对象".to_owned(),
        ));
    }
    match validate_args(schema, args) {
        Ok(()) => Ok(()),
        Err(error) if error.is_schema_error() => {
            tracing::warn!(
                tool = tool_name,
                error = %error,
                "MCP 工具 schema 无法编译；本地校验降级为只检查 JSON 对象"
            );
            Ok(())
        }
        Err(error) => Err(ToolError::from(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {"symbol": {"type": "string", "minLength": 1}},
            "required": ["symbol"],
        })
    }

    #[test]
    fn valid_arguments_pass() {
        validate_mcp_arguments("t", &schema(), &json!({"symbol": "AAPL"})).expect("合法参数");
    }

    #[test]
    fn invalid_arguments_get_the_stable_code_and_pointer() {
        let error = validate_mcp_arguments("t", &schema(), &json!({})).expect_err("缺必填");
        match error {
            ToolError::Coded { code, message } => {
                assert_eq!(code, "invalid_tool_arguments");
                assert!(message.contains("required"), "{message}");
            }
            other => panic!("应是 Coded，得到 {other:?}"),
        }
    }

    #[test]
    fn non_object_is_still_rejected() {
        let error =
            validate_mcp_arguments("t", &schema(), &json!([1, 2])).expect_err("数组不是对象");
        assert!(matches!(error, ToolError::InvalidArgs(_)), "{error:?}");
    }

    /// 坏 schema 不应把工具打死：降级为只检查对象。
    #[test]
    fn invalid_schema_falls_back_to_object_check() {
        let bad = json!({"type": "object", "required": "symbol"});
        validate_mcp_arguments("t", &bad, &json!({"anything": true}))
            .expect("schema 坏时降级，合法对象仍放行");
    }
}
