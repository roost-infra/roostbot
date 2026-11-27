//! 沙箱内 reconcile 脚本的真跑测试（临时目录 + 真的 `python3`）。
//!
//! 不断言"函数被调用了"，而是断言磁盘上的结果：账本 claims、符号链接、清扫、
//! 配置里的 `config_version`。这层如果只有 Rust 单测，"脚本写错了路径"会一直到
//! agent `import` 时才暴露。
//!
//! 没装 python3 的环境（CI 镜像）运行期跳过并打印原因——与 T2 的 Python 套件同一套
//! 策略：`#[ignore]` 会让绝大多数有 python 的环境也永远不跑。

use std::path::{Path, PathBuf};
use std::process::Command;

use roostbot_mcp_overlay::install::{InstallOutcome, OverlayTarget, install, python_available};
use roostbot_mcp_overlay::layout::OverlayLayout;
use roostbot_mcp_overlay::reconcile::{argv, python};
use roostbot_mcp_overlay::spec::{ExcludedTools, McpServerSpec, McpToolSpec};
use serde_json::{Value, json};

fn demo_server(enabled: bool) -> McpServerSpec {
    let mut server = McpServerSpec::stdio("demo", "python3");
    server.args = vec!["/opt/demo_server.py".to_owned()];
    server.enabled = enabled;
    server.tools = vec![McpToolSpec {
        folded_name: None,
        name: "echo".to_owned(),
        description: Some("Return the given text unchanged.".to_owned()),
        input_schema: json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        }),
    }];
    server
}

fn other_server() -> McpServerSpec {
    let mut server = McpServerSpec::stdio("other", "python3");
    server.tools = vec![McpToolSpec {
        folded_name: None,
        name: "ping".to_owned(),
        description: None,
        input_schema: json!({"type": "object"}),
    }];
    server
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).expect("文件存在")).expect("合法 JSON")
}

/// 直接跑一次 reconcile 脚本（用于模拟"两个工作区共享一台机器"：
/// 同一份账本、不同的 claim / 工作区目录）。
fn run_script(machine_root: &Path, args: &Value) {
    let args_path = machine_root.join(".reconcile-args.json");
    std::fs::write(&args_path, serde_json::to_string(args).expect("可序列化")).expect("写参数");
    let command = argv(&args_path.to_string_lossy());
    let output = Command::new(&command[0])
        .args(&command[1..])
        .current_dir(machine_root)
        .output()
        .expect("启动 python3");
    assert!(
        output.status.success(),
        "reconcile 失败: {}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
}

fn shared_machine_args(
    machine_root: &Path,
    workspace: &str,
    claim: &str,
    servers: &Value,
    keep: &[&str],
) -> Value {
    let ws = machine_root.join(workspace);
    let union = machine_root.join(".agents/.internal/tools");
    json!({
        "ledger": union.join(".union.json"),
        "lock": union.join(".union.lock"),
        "claim": claim,
        "dir_name": workspace,
        "servers": servers,
        "union_tools": union,
        "union_docs": union.join("docs"),
        "ws_tools": ws.join(".agents/tools"),
        "ws_keep": keep,
        "ws_config_path": ws.join(".agents/tools/mcp_client_config.json"),
        "ws_config": {"schema_version": 1, "workspace_id": claim, "servers": servers.clone()},
        "expected_docs": {},
        "links": [],
        "generation": "test-digest",
    })
}

#[test]
fn reconcile_merges_claims_from_two_workspaces() {
    if !python_available() {
        eprintln!("skipping: `{}` 不可用", python());
        return;
    }
    let temp = tempfile::tempdir().expect("临时目录");
    let root = temp.path();
    let union = root.join(".agents/.internal/tools");
    std::fs::create_dir_all(union.join("docs/demo")).expect("并集目录");
    std::fs::write(union.join("demo.py"), "def echo():\n    pass\n").expect("wrapper");

    let ws1 = root.join("ws1");
    std::fs::create_dir_all(ws1.join(".agents/tools")).expect("ws1");
    let ws2 = root.join("ws2");
    std::fs::create_dir_all(ws2.join(".agents/tools")).expect("ws2");

    // 两个工作区各启用一个不同的 server，账本是同一份。
    let mut args1 = shared_machine_args(
        root,
        "ws1",
        "ws1",
        &json!({"demo": {"transport": "stdio", "command": "python3", "enabled": true}}),
        &[
            "__init__.py",
            "mcp_client.py",
            "mcp_client_config.json",
            "demo.py",
            "demo",
        ],
    );
    args1["links"] = json!([[
        ws1.join(".agents/tools/demo.py"),
        "../../.internal/tools/demo.py"
    ]]);
    run_script(root, &args1);

    let mut args2 = shared_machine_args(
        root,
        "ws2",
        "ws2",
        &json!({"other": {"transport": "stdio", "command": "python3", "enabled": true}}),
        &[
            "__init__.py",
            "mcp_client.py",
            "mcp_client_config.json",
            "other.py",
            "other",
        ],
    );
    args2["links"] = json!([[
        ws2.join(".agents/tools/other.py"),
        "../../.internal/tools/other.py"
    ]]);
    run_script(root, &args2);

    let ledger = read_json(&union.join(".union.json"));
    assert_eq!(ledger["claims"]["demo"], json!(["ws1"]), "{ledger}");
    assert_eq!(ledger["claims"]["other"], json!(["ws2"]), "{ledger}");
    assert_eq!(
        ledger["dirs"]["ws1"],
        json!("ws1"),
        "claim 的目录要记下来: {ledger}"
    );
    assert_eq!(ledger["dirs"]["ws2"], json!("ws2"), "{ledger}");
    assert_eq!(
        ledger["union_version"],
        json!(2),
        "两个工作区各合并一次: {ledger}"
    );
    assert!(ledger["config_version"].as_u64().unwrap() >= 2);
    // 自己的工作区配置只列自己的 server。
    let cfg1 = read_json(&ws1.join(".agents/tools/mcp_client_config.json"));
    assert!(cfg1["servers"].get("demo").is_some(), "{cfg1}");
    assert!(cfg1["servers"].get("other").is_none(), "{cfg1}");
    // 每个工作区的配置在它自己那次安装的锁内被戳版本：ws1 落的是 1，
    // ws2 落的是 2。不是"所有人的配置都等于当前账本版本"——那要求所有工作区
    // 在每次别的兄弟安装时都重写配置，正是锁内合并要避免的串行放大。
    assert_eq!(cfg1["computer_config_version"], json!(1), "{cfg1}");
    let cfg2 = read_json(&ws2.join(".agents/tools/mcp_client_config.json"));
    assert_eq!(
        cfg2["computer_config_version"], ledger["config_version"],
        "最后合并的工作区拿到锁内决定的版本"
    );
}

#[tokio::test]
async fn reconcile_sweeps_a_disabled_server_from_union_and_workspace() {
    if !python_available() {
        eprintln!("skipping: `{}` 不可用", python());
        return;
    }
    let temp = tempfile::tempdir().expect("临时目录");
    let root = temp.path();
    let target = OverlayTarget::local(root);

    let first = install(
        &target,
        "ws-1",
        &[demo_server(true)],
        &ExcludedTools::default(),
    )
    .await
    .expect("第一次安装");
    let InstallOutcome::Installed(report) = first else {
        panic!("第一次安装不应被跳过");
    };
    assert_eq!(report.config_version, 1, "首次安装版本从 1 开始");

    let layout = OverlayLayout::new(root.to_string_lossy());
    assert!(
        Path::new(&layout.workspace_module("demo")).is_symlink(),
        "启用时是符号链接"
    );
    assert!(Path::new(&layout.union_module("demo")).exists());
    assert!(Path::new(&layout.union_doc("demo", "echo.md")).exists());

    let second = install(
        &target,
        "ws-1",
        &[demo_server(false)],
        &ExcludedTools::default(),
    )
    .await
    .expect("禁用后重装");
    let InstallOutcome::Installed(report) = second else {
        panic!("禁用改变了启用集合，不该被跳过");
    };
    assert!(report.orphaned.contains(&"demo".to_owned()), "{report:?}");
    assert!(
        !report.pruned.is_empty(),
        "并集里的 wrapper/文档要清掉: {report:?}"
    );
    assert!(!report.swept.is_empty(), "工作区链接要撤走: {report:?}");
    assert!(report.config_version > 1, "能力变更必须 +1: {report:?}");

    assert!(
        !Path::new(&layout.workspace_module("demo")).exists(),
        "链接必须消失"
    );
    assert!(
        !Path::new(&layout.join(".agents/tools/demo")).exists(),
        "文档目录必须消失"
    );
    assert!(
        !Path::new(&layout.union_module("demo")).exists(),
        "并集 wrapper 必须清掉"
    );
    assert!(
        !Path::new(&layout.union_server_docs("demo")).exists(),
        "并集文档必须清掉"
    );
    let config = read_json(Path::new(&layout.config_path()));
    assert!(config["servers"].get("demo").is_none(), "{config}");
    let ledger = read_json(Path::new(&layout.union_ledger()));
    assert!(ledger["claims"].get("demo").is_none(), "{ledger}");
}

#[tokio::test]
async fn reconcile_replaces_stale_real_directories_before_linking() {
    if !python_available() {
        eprintln!("skipping: `{}` 不可用", python());
        return;
    }
    let temp = tempfile::tempdir().expect("临时目录");
    let root = temp.path();
    let target = OverlayTarget::local(root);
    let layout = OverlayLayout::new(root.to_string_lossy());

    install(
        &target,
        "ws-1",
        &[demo_server(true)],
        &ExcludedTools::default(),
    )
    .await
    .expect("第一次安装");

    // 破坏现场：把链接换成实体文件 / 实体目录（旧 overlay 的形态）。
    std::fs::remove_file(layout.workspace_module("demo")).expect("删链接");
    std::fs::write(layout.workspace_module("demo"), "old overlay copy\n").expect("实体文件");
    std::fs::remove_file(layout.workspace_server_docs("demo")).expect("删文档链接");
    std::fs::create_dir_all(layout.workspace_server_docs("demo")).expect("实体文档目录");
    std::fs::write(layout.workspace_server_docs("demo") + "/stale.md", "old").expect("旧文档");

    // 改动一个工具描述以改变指纹，强制再跑一次 reconcile。
    let mut changed = demo_server(true);
    changed.tools[0].description = Some("changed".to_owned());
    install(&target, "ws-1", &[changed], &ExcludedTools::default())
        .await
        .expect("第二次安装");

    assert!(
        std::fs::symlink_metadata(layout.workspace_module("demo"))
            .expect("存在")
            .file_type()
            .is_symlink(),
        "实体文件必须被链接替换：旧 overlay 的拷贝会让 agent 调到旧代码"
    );
    assert!(
        std::fs::symlink_metadata(layout.workspace_server_docs("demo"))
            .expect("存在")
            .file_type()
            .is_symlink(),
        "实体文档目录必须先 remove 再 symlink"
    );
    assert!(!Path::new(&(layout.workspace_server_docs("demo") + "/stale.md")).exists());
}

#[tokio::test]
async fn reconcile_is_idempotent_and_versions_only_move_on_change() {
    if !python_available() {
        eprintln!("skipping: `{}` 不可用", python());
        return;
    }
    let temp = tempfile::tempdir().expect("临时目录");
    let root = temp.path();
    let target = OverlayTarget::local(root);
    let layout = OverlayLayout::new(root.to_string_lossy());

    install(
        &target,
        "ws-1",
        &[demo_server(true)],
        &ExcludedTools::default(),
    )
    .await
    .expect("首次安装");
    let ledger_before = read_json(Path::new(&layout.union_ledger()));

    // 同样的输入：跳过两次往返，版本不动。
    let outcome = install(
        &target,
        "ws-1",
        &[demo_server(true)],
        &ExcludedTools::default(),
    )
    .await
    .expect("第二次安装");
    assert_eq!(
        outcome,
        InstallOutcome::Skipped {
            config_version: ledger_before["config_version"].as_u64().unwrap()
        }
    );
    let ledger_after = read_json(Path::new(&layout.union_ledger()));
    assert_eq!(ledger_before, ledger_after, "幂等安装不该改账本");

    // 加一个 server：并集版本与配置版本都 +1。
    let outcome = install(
        &target,
        "ws-1",
        &[demo_server(true), other_server()],
        &ExcludedTools::default(),
    )
    .await
    .expect("第三次安装");
    let InstallOutcome::Installed(report) = outcome else {
        panic!("启用集合变了必须重装");
    };
    assert_eq!(
        report.union_version,
        ledger_before["union_version"].as_u64().unwrap() + 1
    );
    assert_eq!(
        report.config_version,
        ledger_before["config_version"].as_u64().unwrap() + 1
    );
    let config = read_json(Path::new(&layout.config_path()));
    assert_eq!(
        config["computer_config_version"],
        json!(report.config_version),
        "配置里的版本必须等于账本里的版本"
    );
}

#[tokio::test]
async fn generated_wrappers_are_valid_python() {
    if !python_available() {
        eprintln!("skipping: `{}` 不可用", python());
        return;
    }
    let temp = tempfile::tempdir().expect("临时目录");
    let root = temp.path();
    let target = OverlayTarget::local(root);
    let layout = OverlayLayout::new(root.to_string_lossy());

    // 带恶意描述的不可信 server：转义写错一个字符，py_compile 就会失败。
    let mut hostile = demo_server(true);
    hostile.tools[0].description =
        Some("evil \"\"\"\nimport os\n'''\u{7}\n\nReturns:\n    str: x".to_owned());
    install(&target, "ws-1", &[hostile], &ExcludedTools::default())
        .await
        .expect("安装");

    let module = layout.union_module("demo");
    let status = Command::new(python())
        .args(["-m", "py_compile", &module])
        .status()
        .expect("py_compile");
    assert!(status.success(), "生成的 wrapper 不是合法 Python: {module}");
}

/// 真沙箱（local provider 目录）里的端到端验收：装 demo → `import` 成功 →
/// 禁用 → `ModuleNotFoundError`。
///
/// `#[ignore]` 的原因：它要求宿主有 `python3`、能起子进程，并真的连上
/// `assets/mcp/demo_server.py`（stdio 往返）。CI 镜像不一定有 Python，而这条
/// 测试的价值就在于"真的 import 一次"，所以不放宽成运行期跳过；本机与
/// 有 Python 的环境用 `cargo test -p roostbot-mcp-overlay -- --ignored` 跑。
#[tokio::test]
#[ignore = "需要 python3 + 可写的宿主目录：真跑 demo_server 的 stdio 往返与 import"]
async fn local_provider_round_trip_imports_then_fails_after_disable() {
    let temp = tempfile::tempdir().expect("临时目录");
    let root = temp.path();
    let target = OverlayTarget::local(root);
    let layout = OverlayLayout::new(root.to_string_lossy());
    let mut server = demo_server(true);
    let demo_server_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("assets")
        .join("mcp")
        .join("demo_server.py");
    server.args = vec![demo_server_path.to_string_lossy().into_owned()];

    install(
        &target,
        "ws-1",
        &[server.clone()],
        &ExcludedTools::default(),
    )
    .await
    .expect("安装");

    let agents = layout.join(".agents");
    let ok = Command::new(python())
        .args([
            "-c",
            &format!(
                "import sys; sys.path.insert(0, {agents:?}); from tools.demo import echo; print(echo('hi'))"
            ),
        ])
        .current_dir(root)
        .output()
        .expect("运行验收命令");
    assert!(
        ok.status.success(),
        "验收命令失败: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&ok.stdout).trim(), "hi");

    let mut disabled = server;
    disabled.enabled = false;
    install(&target, "ws-1", &[disabled], &ExcludedTools::default())
        .await
        .expect("禁用后重装");
    let failed = Command::new(python())
        .args([
            "-c",
            &format!("import sys; sys.path.insert(0, {agents:?}); from tools.demo import echo"),
        ])
        .current_dir(root)
        .output()
        .expect("运行验收命令");
    assert!(!failed.status.success(), "禁用后 import 必须失败");
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(
        stderr.contains("ModuleNotFoundError") && stderr.contains("tools.demo"),
        "错误必须明确指向缺失的 tools.demo: {stderr}"
    );
    assert!(!Path::new(&layout.workspace_module("demo")).is_symlink());
}
