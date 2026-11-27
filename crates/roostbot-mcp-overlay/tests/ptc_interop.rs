//! overlay 与 PTC 解释器的共存：`execute_code` 里也能 `import tools.<server>`。
//!
//! 这一层不测 `ExecuteCode` 工具本身（那是 `roostbot-tools` 的测试），只把 PTC 真正
//! 用的三块东西拼起来跑一次子进程：`sitecustomize_source()`、`build_env()` 给的
//! `ROOSTBOT_AGENTS_PATH`、以及 `code_argv()` 的 `python3 -I -B -c <bootstrap>`。
//! `-I` 会忽略 `PYTHONPATH`，所以"`.agents` 在 sys.path 上"只能靠 sitecustomize
//! 显式追加——这条测试就是钉住这个接线。

use std::path::Path;

use roostbot_mcp_overlay::install::{OverlayTarget, install};
use roostbot_mcp_overlay::reconcile::python;
use roostbot_mcp_overlay::spec::{ExcludedTools, McpServerSpec, McpToolSpec};
use roostbot_tools::code_exec::{CapabilitySet, build_env, code_argv, sitecustomize_source};
use serde_json::json;

fn demo_server() -> McpServerSpec {
    let mut server = McpServerSpec::stdio("demo", python());
    server.args = vec![
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("assets")
            .join("mcp")
            .join("demo_server.py")
            .to_string_lossy()
            .into_owned(),
    ];
    server.tools = vec![McpToolSpec::new(
        "echo",
        Some("Return the given text unchanged.".to_owned()),
        json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        }),
    )];
    server
}

#[tokio::test]
async fn execute_code_bootstrap_can_import_the_overlay_tools_package() {
    if !roostbot_mcp_overlay::python_available() {
        eprintln!("skipping: `{}` 不可用", python());
        return;
    }
    let temp = tempfile::tempdir().expect("临时目录");
    let root = temp.path();
    install(
        &OverlayTarget::local(root),
        "ws-ptc",
        &[demo_server()],
        &ExcludedTools::default(),
    )
    .await
    .expect("安装 overlay");

    // PTC 的 SDK 目录（真实实现会把 roostbot_tools.py 也写进去；这里只关心
    // sitecustomize 与 sys.path）。
    let sdk = root.join(".roostbot/sdk");
    std::fs::create_dir_all(&sdk).expect("sdk 目录");
    std::fs::write(sdk.join("sitecustomize.py"), sitecustomize_source()).expect("sitecustomize");

    let code = root.join(".roostbot/runs/run-1/code.py");
    std::fs::create_dir_all(code.parent().expect("父目录")).expect("runs 目录");
    std::fs::write(&code, "from tools.demo import echo\nprint(echo('hi'))\n").expect("code.py");

    let workspace = root.to_string_lossy().into_owned();
    let sdk_path = sdk.to_string_lossy().into_owned();
    let env = build_env(
        &workspace,
        &sdk_path,
        &CapabilitySet::read_only(),
        None,
        None,
    );
    let argv = code_argv(&code.to_string_lossy(), &sdk_path);

    let mut command = std::process::Command::new(&argv[0]);
    command.args(&argv[1..]).current_dir(root).env_clear();
    for (key, value) in &env {
        command.env(key, value);
    }
    let output = command.output().expect("运行 PTC 引导串");
    assert!(
        output.status.success(),
        "execute_code 形态下 import tools 失败: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "hi");
}
