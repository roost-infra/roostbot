//! 随二进制一起编译进来的沙箱客户端（T2 产物）。
//!
//! 客户端不是"生成的"：它是一份可 lint、可单测的静态模块，由 overlay 原样拷进
//! `<ws>/.agents/tools/mcp_client.py`。`include_str!` 而不是运行时读文件，是为了
//! 让安装器在只部署二进制、不带源码树的机器上也能工作。

/// `assets/mcp/mcp_client.py` 的源码。
pub const CLIENT_SOURCE: &str = include_str!("../../../assets/mcp/mcp_client.py");

/// 客户端源码（wrap 一层是为了文档里读起来是"产物"而不是一个裸 `const`）。
#[must_use]
pub const fn client_source() -> &'static str {
    CLIENT_SOURCE
}
