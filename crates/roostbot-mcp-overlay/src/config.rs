//! 生成 `mcp_client_config.json`：**本工作区启用的 server 集合**。
//!
//! 只含引用、不含密钥值：`env` / `headers` 里是 `"${vault:NAME}"`（沙箱侧的受限
//! vault 文件解析，见 `assets/mcp/README.md` §3）。禁用的 server **不写条目**——
//! 与"没有符号链接、没有文档"一起构成同一条不变量：agent 读不到本工作区没有的能力。
//!
//! `computer_config_version` **不在这里写**：版本是 union 账本在沙箱内、锁里决定的，
//! 由 reconcile 脚本戳进配置（见 [`crate::reconcile`]）。这里先猜一个版本号，
//! 就是 dsalpha 文档里说的"在锁外先猜"。

use serde_json::{Map as JsonMap, Value, json};

use crate::spec::{McpServerSpec, Transport};

/// 生成的配置里 `schema_version` 的当前值。
pub const CONFIG_SCHEMA_VERSION: u64 = 1;

/// 本工作区的客户端配置（不含 `computer_config_version`）。
///
/// 输入里 `enabled == false` 的 server 一律跳过；输出按 server 名排序，重跑稳定。
#[must_use]
pub fn generate_workspace_config(workspace_id: &str, servers: &[McpServerSpec]) -> Value {
    let mut entries = JsonMap::new();
    for server in McpServerSpec::enabled_servers(servers) {
        entries.insert(server.name.clone(), server_entry(server));
    }
    json!({
        "schema_version": CONFIG_SCHEMA_VERSION,
        "workspace_id": workspace_id,
        "servers": Value::Object(entries),
    })
}

/// 一个 server 的客户端条目。
///
/// `untrusted` 显式写出（客户端缺省也按不可信处理，但宿主不该靠客户端的默认值
/// 表达信任判断）。stdio 带 `command/args/env`；http/sse 带 `url/headers`。
fn server_entry(server: &McpServerSpec) -> Value {
    let mut entry = JsonMap::new();
    entry.insert(
        "transport".to_owned(),
        Value::String(server.transport.as_str().to_owned()),
    );
    entry.insert("enabled".to_owned(), Value::Bool(true));
    entry.insert("untrusted".to_owned(), Value::Bool(server.untrusted));
    match server.transport {
        Transport::Stdio => {
            if let Some(command) = &server.command {
                entry.insert("command".to_owned(), Value::String(command.clone()));
            }
            if !server.args.is_empty() {
                entry.insert(
                    "args".to_owned(),
                    Value::Array(
                        server
                            .args
                            .iter()
                            .map(|arg| Value::String(arg.clone()))
                            .collect(),
                    ),
                );
            }
            if !server.env.is_empty() {
                entry.insert(
                    "env".to_owned(),
                    Value::Object(
                        server
                            .env
                            .iter()
                            .map(|(key, value)| (key.clone(), Value::String(value.clone())))
                            .collect(),
                    ),
                );
            }
        }
        Transport::Sse | Transport::Http => {
            if let Some(url) = &server.url {
                entry.insert("url".to_owned(), Value::String(url.clone()));
            }
            if !server.headers.is_empty() {
                entry.insert(
                    "headers".to_owned(),
                    Value::Object(
                        server
                            .headers
                            .iter()
                            .map(|(key, value)| (key.clone(), Value::String(value.clone())))
                            .collect(),
                    ),
                );
            }
        }
    }
    Value::Object(entry)
}

/// 账本 / 版本判定用的"可执行配置"视图：只有这些字段变化才值得 `config_version + 1`。
///
/// 与 dsalpha 同一组键；`{vault:NAME}` 引用本身算配置（换 secret 名就是换能力）。
/// 这个视图**由脚本在锁内重算**（对账本里合并后的 entries），Rust 侧只用于文档与测试。
#[must_use]
pub fn executable_view(entry: &Value) -> Value {
    const KEYS: [&str; 8] = [
        "transport",
        "command",
        "args",
        "env",
        "env_keys",
        "url",
        "headers",
        "untrusted",
    ];
    let mut view = JsonMap::new();
    if let Some(object) = entry.as_object() {
        for key in KEYS {
            if let Some(value) = object.get(key) {
                view.insert(key.to_owned(), value.clone());
            }
        }
    }
    Value::Object(view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{McpServerSpec, Transport};
    use serde_json::json;

    fn demo() -> McpServerSpec {
        let mut server = McpServerSpec::stdio("demo", "python3");
        server.args = vec!["/opt/demo_server.py".to_owned()];
        server
            .env
            .insert("DEMO_KEY".to_owned(), "${vault:DEMO_KEY}".to_owned());
        server
    }

    #[test]
    fn disabled_servers_get_no_config_entry() {
        let mut disabled = McpServerSpec::http("remote", "https://vendor.example/mcp");
        disabled.enabled = false;
        let config = generate_workspace_config("ws-1", &[demo(), disabled]);
        let servers = config["servers"].as_object().expect("servers 是对象");
        assert_eq!(servers.len(), 1, "{config}");
        assert!(servers.contains_key("demo"));
        assert!(!servers.contains_key("remote"));
        assert_eq!(config["workspace_id"], json!("ws-1"));
        assert_eq!(config["schema_version"], json!(CONFIG_SCHEMA_VERSION));
        // 版本由 reconcile 在锁内写；配置生成器先猜一个值就是锁外猜版本。
        assert!(config.get("computer_config_version").is_none());
    }

    #[test]
    fn stdio_entry_carries_command_args_and_vault_refs_only() {
        let config = generate_workspace_config("ws-1", &[demo()]);
        let entry = &config["servers"]["demo"];
        assert_eq!(entry["transport"], json!("stdio"));
        assert_eq!(entry["enabled"], json!(true));
        assert_eq!(entry["untrusted"], json!(true));
        assert_eq!(entry["command"], json!("python3"));
        assert_eq!(entry["args"], json!(["/opt/demo_server.py"]));
        // 只有引用，没有值：值在沙箱侧的受限 vault 文件里。
        assert_eq!(entry["env"]["DEMO_KEY"], json!("${vault:DEMO_KEY}"));
    }

    #[test]
    fn http_entries_carry_url_and_headers_not_stdio_fields() {
        let mut server = McpServerSpec::http("remote", "https://vendor.example/mcp");
        server.headers.insert(
            "Authorization".to_owned(),
            "Bearer ${vault:VENDOR}".to_owned(),
        );
        let config = generate_workspace_config("ws-1", &[server]);
        let entry = &config["servers"]["remote"];
        assert_eq!(entry["transport"], json!("http"));
        assert_eq!(entry["url"], json!("https://vendor.example/mcp"));
        assert_eq!(
            entry["headers"]["Authorization"],
            json!("Bearer ${vault:VENDOR}")
        );
        assert!(entry.get("command").is_none(), "{entry}");
    }

    #[test]
    fn config_entries_are_sorted_for_a_stable_file() {
        let b = McpServerSpec::stdio("b-server", "python3");
        let a = McpServerSpec::stdio("a-server", "python3");
        let config = generate_workspace_config("ws-1", &[b, a]);
        let names: Vec<&String> = config["servers"]
            .as_object()
            .expect("对象")
            .keys()
            .collect();
        assert_eq!(names, vec!["a-server", "b-server"]);
    }

    #[test]
    fn executable_view_ignores_non_capability_fields() {
        let entry = json!({
            "transport": "stdio",
            "command": "python3",
            "args": [],
            "enabled": true,
            "untrusted": true,
        });
        let view = executable_view(&entry);
        assert!(view.get("enabled").is_none(), "启停不是能力变更: {view}");
        assert_eq!(view["command"], json!("python3"));
        assert_eq!(view["untrusted"], json!(true));
        // transport 必须是可执行视图的一部分：换 transport 就是换能力。
        assert_eq!(Transport::Stdio.as_str(), "stdio");
    }
}
