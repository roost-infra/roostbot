//! 工具成功后的来源收集（issue #325）。
//!
//! 运行层（`Engine::execute_tool` 的唯一出口）拿得到工具名、参数与**完整结果**，
//! 所以在那里收集最可靠：工具实现不需要各自改返回类型，MCP / 研究工具 / 将来
//! 的 `web_fetch` 都走同一条路。
//!
//! 产出的是 [`ProvenanceRecord`]，由 `roostbot-wire` 逐条映射成前端 `provenance`
//! SSE 事件。**不是 item**：不进模型上下文，也不写 `items` 历史。
//!
//! 目前只覆盖两类真实存在、语义明确的来源：
//! - `web_search`：回包里的每条 `results[]`（URL / 标题 / 摘要 / provider）；
//! - `mcp_tool`：直接 MCP 工具（`<server>__<tool>`），identifier = `server:tool`。
//!
//! `web_fetch` 在本仓库还没有对应工具；这里仍按已知回包形状兜底（`url` +
//! 可选 `title`），将来工具落地时无需再改运行层。

use chrono::{SecondsFormat, Utc};
use roostbot_core::hash::sha256_hex;
use serde_json::Value;

use crate::event::ProvenanceRecord;

/// 单条记录的摘要上限：足够前端 hover 展示，不把整页正文塞进 SSE。
const SNIPPET_CHARS: usize = 500;
/// web_search 一条回包最多收集多少条来源（与工具的 `MAX_WEB_RESULTS` 同量级）。
const MAX_WEB_RESULTS: usize = 10;

/// `web_search` 的工具名（与 `roostbot-tools` 的常量同值，避免 agent 反向依赖）。
const WEB_SEARCH_TOOL: &str = "web_search";
/// 目前仓库没有 `web_fetch`；保留名字，工具落地时即刻生效。
const WEB_FETCH_TOOLS: &[&str] = &["web_fetch", "fetch_url"];

/// 收集一次成功工具调用的来源。没有可识别来源时返回空 vec。
#[must_use]
pub fn collect(
    tool_name: &str,
    mcp_server: Option<&str>,
    call_id: &str,
    args: &Value,
    output: &crate::tool::ToolOutput,
) -> Vec<ProvenanceRecord> {
    if let Some(server) = mcp_server {
        return vec![mcp_record(server, tool_name, call_id, args, output)];
    }
    if tool_name == WEB_SEARCH_TOOL {
        return web_search_records(call_id, args, &output.content);
    }
    if WEB_FETCH_TOOLS.contains(&tool_name) {
        return web_fetch_record(call_id, args, &output.content)
            .into_iter()
            .collect();
    }
    Vec::new()
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn new_record_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

/// 参数指纹：前端 `mcp_tool` 的 dedup 判别字段（`{"sha256": "..."}`）。
fn args_fingerprint(args: &Value) -> Value {
    let canonical = serde_json::to_string(args).unwrap_or_default();
    serde_json::json!({ "sha256": sha256_hex(canonical.as_bytes()) })
}

fn truncate_chars(input: &str, max: usize) -> String {
    input.chars().take(max).collect()
}

fn base_record(
    source_type: &str,
    identifier: String,
    call_id: &str,
    args: &Value,
    timestamp: &str,
) -> ProvenanceRecord {
    ProvenanceRecord {
        record_id: new_record_id(),
        timestamp: timestamp.to_owned(),
        source_type: source_type.to_owned(),
        identifier,
        title: None,
        url: None,
        detail: None,
        provider: None,
        tool_call_id: Some(call_id.to_owned()),
        args_fingerprint: Some(args_fingerprint(args)),
        args: None,
        result_sha256: None,
        result_size: None,
        result_snippet: None,
        sha256: None,
        retrieved_at: Some(timestamp.to_owned()),
    }
}

fn web_search_records(call_id: &str, args: &Value, content: &str) -> Vec<ProvenanceRecord> {
    let Ok(value) = serde_json::from_str::<Value>(content) else {
        return Vec::new();
    };
    let Some(results) = value.get("results").and_then(Value::as_array) else {
        return Vec::new();
    };
    let fallback_provider = value.get("provider").and_then(Value::as_str);
    let timestamp = now();
    let mut records = Vec::new();
    for result in results.iter().take(MAX_WEB_RESULTS) {
        let Some(url) = result
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty())
        else {
            continue;
        };
        let serialized = serde_json::to_string(result).unwrap_or_default();
        let sha = sha256_hex(serialized.as_bytes());
        let mut record = base_record("web_search", url.to_owned(), call_id, args, &timestamp);
        record.title = result
            .get("title")
            .and_then(Value::as_str)
            .map(str::to_owned);
        record.url = Some(url.to_owned());
        record.provider = result
            .get("provider")
            .and_then(Value::as_str)
            .or(fallback_provider)
            .map(str::to_owned);
        record.result_sha256 = Some(sha.clone());
        record.sha256 = Some(sha);
        record.result_size = Some(u64::try_from(serialized.len()).unwrap_or(u64::MAX));
        record.result_snippet = result
            .get("snippet")
            .and_then(Value::as_str)
            .map(|snippet| truncate_chars(snippet, SNIPPET_CHARS));
        // 搜索参数只有 query / limit，不含凭据；回放时前端可以直接展示。
        record.args = Some(args.clone());
        records.push(record);
    }
    records
}

fn web_fetch_record(call_id: &str, args: &Value, content: &str) -> Option<ProvenanceRecord> {
    let value = serde_json::from_str::<Value>(content).ok()?;
    let url = value
        .get("url")
        .or_else(|| value.get("final_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|url| !url.is_empty())?;
    let serialized = value.to_string();
    let sha = sha256_hex(serialized.as_bytes());
    let timestamp = now();
    let mut record = base_record("web_fetch", url.to_owned(), call_id, args, &timestamp);
    record.title = value
        .get("title")
        .and_then(Value::as_str)
        .map(str::to_owned);
    record.url = Some(url.to_owned());
    record.provider = value
        .get("provider")
        .and_then(Value::as_str)
        .map(str::to_owned);
    record.result_sha256 = Some(sha.clone());
    record.sha256 = Some(sha);
    record.result_size = Some(u64::try_from(serialized.len()).unwrap_or(u64::MAX));
    record.result_snippet = value
        .get("content")
        .or_else(|| value.get("text"))
        .and_then(Value::as_str)
        .map(|text| truncate_chars(text, SNIPPET_CHARS));
    record.args = Some(args.clone());
    Some(record)
}

fn mcp_record(
    server: &str,
    tool_name: &str,
    call_id: &str,
    args: &Value,
    output: &crate::tool::ToolOutput,
) -> ProvenanceRecord {
    // 直接工具的线上名是 `<server>__<tool>`；取分隔符后的部分作为工具名。
    // 规范化会收敛连续 `_`，所以第一个 `__` 一定是分隔符。
    let tool = tool_name
        .split_once("__")
        .map_or(tool_name, |(_, tool)| tool);
    let serialized = &output.content;
    let sha = sha256_hex(serialized.as_bytes());
    let timestamp = now();
    let mut record = base_record(
        "mcp_tool",
        format!("{server}:{tool}"),
        call_id,
        args,
        &timestamp,
    );
    record.provider = Some(format!("mcp:{server}"));
    record.result_sha256 = Some(sha.clone());
    record.sha256 = Some(sha);
    record.result_size = Some(u64::try_from(serialized.len()).unwrap_or(u64::MAX));
    record.result_snippet = Some(truncate_chars(serialized, SNIPPET_CHARS));
    // MCP 工具参数可能含用户凭据 / PII，只留不可逆指纹，不回显参数本身。
    record.args = None;
    record
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(content: &str) -> crate::tool::ToolOutput {
        crate::tool::ToolOutput::text(content)
    }

    #[test]
    fn web_search_expands_one_record_per_url() {
        let content = serde_json::json!({
            "query": "nvda",
            "provider": "tavily",
            "results": [
                {"title": "NVIDIA", "url": "https://example.com/a", "snippet": "chip maker", "provider": "tavily"},
                {"title": "NVDA news", "url": "https://example.com/b", "snippet": "earnings", "provider": "tavily"},
                {"title": "no url", "snippet": "skipped"}
            ]
        })
        .to_string();
        let records = collect(
            "web_search",
            None,
            "call-1",
            &serde_json::json!({"query": "nvda"}),
            &output(&content),
        );
        assert_eq!(records.len(), 2, "每个 URL 一条，缺 URL 的跳过");
        assert_eq!(records[0].source_type, "web_search");
        assert_eq!(records[0].identifier, "https://example.com/a");
        assert_eq!(records[0].title.as_deref(), Some("NVIDIA"));
        assert_eq!(records[0].url.as_deref(), Some("https://example.com/a"));
        assert_eq!(records[0].provider.as_deref(), Some("tavily"));
        assert_eq!(records[0].tool_call_id.as_deref(), Some("call-1"));
        assert!(records[0].result_sha256.is_some());
        assert_eq!(records[0].sha256, records[0].result_sha256);
        assert!(records[0].result_snippet.is_some());
        assert_ne!(records[0].record_id, records[1].record_id);
    }

    #[test]
    fn mcp_tool_records_server_and_tool_without_args() {
        let records = collect(
            "fundamentals__get_financial_statements",
            Some("fundamentals"),
            "call-2",
            &serde_json::json!({"symbol": "NVDA", "api_key": "secret"}),
            &output(r#"{"data":[1,2,3]}"#),
        );
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.source_type, "mcp_tool");
        assert_eq!(record.identifier, "fundamentals:get_financial_statements");
        assert_eq!(record.provider.as_deref(), Some("mcp:fundamentals"));
        assert!(record.args.is_none(), "凭据类参数不回显");
        assert!(record.args_fingerprint.is_some());
        assert_eq!(record.result_sha256, record.sha256);
        assert_eq!(record.tool_call_id.as_deref(), Some("call-2"));
    }

    #[test]
    fn unrelated_tools_do_not_emit_provenance() {
        let records = collect(
            "read_file",
            None,
            "call-3",
            &serde_json::json!({"path": "a.md"}),
            &output("hello"),
        );
        assert!(records.is_empty());
    }

    #[test]
    fn malformed_web_search_content_is_ignored() {
        assert!(collect("web_search", None, "c", &Value::Null, &output("not json")).is_empty());
    }
}
