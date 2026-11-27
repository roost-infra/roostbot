//! 工作区 MCP overlay：把"这个工作区启用了哪些 MCP server"变成沙箱里 agent 能
//! `import` 的真实模块。
//!
//! # 两级
//!
//! ```text
//! <ws>/.agents/.internal/tools/   机器级并集：本机各工作区启用过的 wrapper/文档
//!                                 + claim 账本 + config_version。agent 够不到
//!                                 （不在 sys.path）。
//! <ws>/.agents/tools/             工作区级：agent 能 `import` 的 `tools` 包——
//!                                 相对符号链接指向并集里的 wrapper，config 只列
//!                                 本工作区启用的 server。
//! ```
//!
//! 三条不变量：
//! 1. 禁用的 server 没有链接、没有文档、没有配置条目；
//! 2. 两级的变更都在沙箱内**一把 flock** 里完成（账本是多个工作区共享的
//!    读-改-写文件，宿主侧合并会丢掉后落地的那个工作区的声明）；
//! 3. `config_version` 在锁内写（它是合并的结果，锁外只能猜）。
//!
//! # 两次往返
//!
//! 第一趟：批量上传 wrapper / 文档 / 客户端 / `__init__.py` / reconcile 参数；
//! 第二趟：沙箱内跑 [`reconcile`] 的脚本（合并 claim → 清扫并集 → 清扫工作区 →
//! 重建链接 → 锁内戳版本）。本地 provider 直写宿主目录并用宿主 `python3` 跑第二趟；
//! docker / daytona 走 [`roostbot_exec::ExecServer`]。
//!
//! # 与 dsalpha 的差
//!
//! - wrapper 的导入是 `from tools.mcp_client import call_tool`（我们不在 sys.path
//!   里放 `_internal/src`；客户端与 wrapper 同在 `tools` 包内）；
//! - 客户端是 T2 的静态模块（`assets/mcp/mcp_client.py`），不是"合成源码 + 配置
//!   epilogue"；
//! - `held`（本轮没探测到的 server 保留原状）、跨工作区死 claim 回收尚未做；
//! - `binding=direct` 的工具通过 [`ExcludedTools`] 参数排除，绑定判定本身是 T1 的
//!   唯一实现（本批次调用点传空集，留 `TODO(mcp-binding)`）。

pub mod assets;
pub mod config;
pub mod install;
pub mod layout;
pub mod plan;
pub mod reconcile;
pub mod sanitize;
pub mod spec;
pub mod wrapper;

pub use assets::client_source;
pub use config::{CONFIG_SCHEMA_VERSION, generate_workspace_config};
pub use install::{
    InstallOutcome, OverlayError, OverlayTarget, install, install_plan, python_available,
};
pub use layout::{
    AGENTS_DIR, CLIENT_BASENAME, CONFIG_BASENAME, DOCS_DIRNAME, INTERNAL_DIR, OverlayLayout,
    TOOLS_DIR, TOOLS_INIT_BASENAME, TOOLS_INIT_BODY, UNION_DOCS_DIR, UNION_LEDGER, UNION_LOCK,
    UNION_TOOLS_DIR, relative_link_target,
};
pub use plan::{OVERLAY_CODEGEN_VERSION, OverlayFile, OverlayPlan, build_plan, digest};
pub use reconcile::{ReconcileReport, parse_report};
pub use sanitize::{sanitize_tool_name, sanitize_tool_set, sanitize_tool_text};
pub use spec::{ExcludedTools, McpServerSpec, McpToolSpec, Transport, is_excluded};
pub use wrapper::{
    CLIENT_IMPORT, GeneratedServer, generate_server, generate_tool_documentation, py_literal,
};
