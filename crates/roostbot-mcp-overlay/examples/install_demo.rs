//! 手工端到端验收：在一个真实工作区目录里安装 `demo` server 的 overlay。
//!
//! ```bash
//! cargo run -p roostbot-mcp-overlay --example install_demo -- /tmp/ws
//! python3 -c "import sys; sys.path.insert(0,'/tmp/ws/.agents'); from tools.demo import echo; print(echo('hi'))"
//! # 期望输出：hi
//!
//! # 另一个工作区、另一个 server 名（验证"各工作区只能 import 自己的"）：
//! cargo run -p roostbot-mcp-overlay --example install_demo -- /tmp/ws2 --name other
//! python3 -c "import sys; sys.path.insert(0,'/tmp/ws2/.agents'); from tools.other import echo; print(echo('hi'))"
//!
//! # 禁用后重装（同一个目录）：
//! cargo run -p roostbot-mcp-overlay --example install_demo -- /tmp/ws --disabled
//! python3 -c "import sys; sys.path.insert(0,'/tmp/ws/.agents'); from tools.demo import echo"
//! # 期望：ModuleNotFoundError: No module named 'tools.demo'
//! ```
//!
//! 工具清单是**手写的**（echo/big 的 schema 与 `assets/mcp/demo_server.py` 一致）：
//! 正常路径上清单来自 `mcp_servers.tools` 缓存，这里只是让验收不需要数据库。

use std::path::PathBuf;

use roostbot_mcp_overlay::install::{OverlayTarget, install};
use roostbot_mcp_overlay::{ExcludedTools, McpServerSpec, McpToolSpec};
use serde_json::json;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .expect("仓库根目录存在")
}

fn demo_server(name: &str) -> McpServerSpec {
    let mut server = McpServerSpec::stdio(
        name,
        std::env::var("ROOSTBOT_PYTHON").unwrap_or_else(|_| "python3".to_owned()),
    );
    server.args = vec![
        repo_root()
            .join("assets")
            .join("mcp")
            .join("demo_server.py")
            .to_string_lossy()
            .into_owned(),
    ];
    server.tools = vec![
        McpToolSpec::new(
            "echo",
            Some("Return the given text unchanged.".to_owned()),
            json!({
                "type": "object",
                "properties": {"text": {"type": "string", "description": "Text to echo back."}},
                "required": ["text"],
            }),
        ),
        McpToolSpec::new(
            "big",
            Some("Return n copies of the letter x (default 300000).".to_owned()),
            json!({
                "type": "object",
                "properties": {"n": {"type": "integer", "description": "Number of bytes."}},
            }),
        ),
    ];
    server
}

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let root = args.next().unwrap_or_else(|| {
        eprintln!("用法: install_demo <workspace-root> [--name <server>] [--disabled]");
        std::process::exit(2);
    });
    let mut name = "demo".to_owned();
    let mut disabled = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--disabled" => disabled = true,
            "--name" => {
                name = args.next().unwrap_or_else(|| {
                    eprintln!("--name 需要一个 server 名");
                    std::process::exit(2);
                });
            }
            other => {
                eprintln!("未知参数: {other}");
                std::process::exit(2);
            }
        }
    }

    let mut server = demo_server(&name);
    server.enabled = !disabled;
    let target = OverlayTarget::local(&root);
    let claim = format!("ws-{name}");
    let outcome = install(&target, &claim, &[server], &ExcludedTools::default())
        .await
        .expect("overlay 安装成功");
    println!(
        "{}",
        serde_json::to_string_pretty(&outcome).expect("结果可序列化")
    );
}
