//! 沙箱内 MCP 客户端的 Python 测试（stdio + http + 超时 + 落盘 + 折叠 + overlay 验收）。
//!
//! 被测产物是 `assets/mcp/mcp_client.py`（T3 overlay 会把它写进
//! `<ws>/.agents/tools/`），测试入口是 `assets/mcp/tests/`。
//!
//! 运行：
//!
//! ```bash
//! cargo test -p roostbot-tools --test mcp_client_python
//! # 或直接：
//! python3 -m unittest discover assets/mcp/tests -v
//! ```
//!
//! 关于 `#[ignore]`：这里**运行期探测** python3，而不是整条 ignore——CI 镜像
//! 没有 `python3` 时打印原因并跳过（`cargo test` 仍绿），有 python3 的环境
//! 则每次都真跑。用 `#[ignore]` 会让绝大多数有 python 的环境也永远不跑，
//! 等于把端到端验收变成摆设。可用 `ROOSTBOT_PYTHON` 指定解释器。
//!
//! 高负载下（并行 `cargo test`）Python 子进程的 `initialize` 可能超过客户端
//! 生产默认的 30s，所以 Python 侧把测试用的启动预算放宽到 180s、subprocess
//! 墙钟放宽到 240s（见 `assets/mcp/tests/test_mcp_client.py`），不靠 ignore。

use std::path::PathBuf;
use std::process::Command;

/// 仓库根：`crates/roostbot-tools/` 往上两级。
fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn python() -> String {
    std::env::var("ROOSTBOT_PYTHON").unwrap_or_else(|_| "python3".to_owned())
}

/// python3 是否可用（含解释器能不能启动）。
fn python_available(program: &str) -> bool {
    Command::new(program)
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

#[test]
fn python_mcp_client_suite_passes() {
    let python = python();
    if !python_available(&python) {
        eprintln!(
            "skipping: `{python}` 不可用（CI 镜像没装 Python）。\
             MCP 客户端的端到端测试需要 Python 3；装了之后这条测试会真跑。"
        );
        return;
    }

    let tests_dir = repo_root().join("assets").join("mcp").join("tests");
    assert!(
        tests_dir.is_dir(),
        "缺少 {}：MCP 客户端测试应随仓库提交",
        tests_dir.display()
    );

    let output = Command::new(&python)
        .args(["-m", "unittest", "discover", "-s"])
        .arg(&tests_dir)
        .arg("-v")
        .env_remove("ROOSTBOT_MCP_CONFIG")
        .env_remove("ROOSTBOT_MCP_VAULT_FILE")
        .env_remove("ROOSTBOT_ALLOWED_MCP_SERVERS")
        .env_remove("ROOSTBOT_TURN_CWD")
        .output()
        .unwrap_or_else(|err| panic!("无法运行 {python}: {err}"));

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{python} 的 MCP 客户端测试失败\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
    // unittest 把进度和 "Ran N tests" 写在 stderr；确保真的跑了用例，
    // 而不是 discover 找不到测试却返回 0。
    assert!(
        stderr.contains("Ran ") && !stderr.contains("Ran 0 tests"),
        "MCP 客户端测试似乎没有运行：\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    );
    println!("{stdout}\n{stderr}");
}
