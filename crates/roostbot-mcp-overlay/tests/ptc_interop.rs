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
    if !output.status.success() {
        // CI（Linux）曾报 ModuleNotFoundError: tools；把 overlay 的实际产物列出来，
        // 才能区分"没写出来"与"路径没进 sys.path"。
        let mut listing = String::new();
        #[allow(clippy::format_push_string, clippy::items_after_statements)]
        fn walk(dir: &std::path::Path, prefix: &str, out: &mut String) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            let mut items: Vec<_> = entries.filter_map(Result::ok).collect();
            items.sort_by_key(std::fs::DirEntry::file_name);
            for entry in items.iter().take(40) {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                let kind = if path.is_symlink() {
                    "link".to_owned()
                } else if path.is_dir() {
                    "dir".to_owned()
                } else {
                    "file".to_owned()
                };
                out.push_str(&format!("{prefix}{name} [{kind}]\n"));
                if kind == "dir" {
                    walk(&path, &format!("{prefix}  "), out);
                }
            }
        }
        let agents = root.join(".agents");
        walk(&agents, "  ", &mut listing);
        // 再跑一次解释器，问它自己看到了什么：站点钩子有没有把 .agents 加进
        // sys.path、环境变量到没到。Linux 上只在 CI 失败，靠这段区分。
        let probe_code = format!(
            "import os,sys,runpy;sys.path.insert(0,{});\
             runpy.run_path({},run_name='__roostbot_sitecustomize__');\
             print('AGENTS=',os.environ.get('ROOSTBOT_AGENTS_PATH'));\
             print('ISDIR=',os.path.isdir(os.environ.get('ROOSTBOT_AGENTS_PATH') or ''));\
             print('PATH=',sys.path);",
            serde_json::to_string(&sdk_path).expect("sdk path"),
            serde_json::to_string(&format!(
                "{}/sitecustomize.py",
                sdk_path.trim_end_matches('/')
            ))
            .expect("sitecustomize path")
        );
        let mut probe = std::process::Command::new(&argv[0]);
        probe
            .args(["-I", "-B", "-c", &probe_code])
            .current_dir(root)
            .env_clear();
        for (key, value) in &env {
            probe.env(key, value);
        }
        let probe_out = probe.output().map_or_else(
            |err| format!("probe 启动失败: {err}"),
            |out| {
                format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                )
            },
        );
        panic!(
            "execute_code 形态下 import tools 失败: {}\nagents tree:\n{}\nprobe:\n{}",
            String::from_utf8_lossy(&output.stderr),
            if listing.is_empty() {
                "（.agents 不存在或为空）".to_owned()
            } else {
                listing
            },
            probe_out
        );
    }
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "hi");
}
