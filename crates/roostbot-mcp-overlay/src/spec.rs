//! 生成 overlay 的**输入形态**。
//!
//! 这些结构是域层（`roostbot-store` 的 `McpServer` / `UserMcpServer`）与生成器之间的
//! 唯一接缝：生成器不依赖存储 crate，因此可以用一条缓存的工具清单在测试里完整构造
//! 一棵 overlay，而不需要数据库或 HTTP 面。
//!
//! **只有引用，没有密钥值**：`env` / `headers` 里是 `"${vault:NAME}"`（工作区级
//! server）或非敏感字面量；真正的值由沙箱里的受限 vault 文件解析（见
//! `assets/mcp/README.md` §3）。

use std::collections::BTreeMap;

use roostbot_core::mcp::fold_tool_name;
use serde_json::Value;

/// MCP 传输方式。与 `roostbot_store::McpTransport` 一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Transport {
    Stdio,
    Sse,
    Http,
}

impl Transport {
    /// 写进 `mcp_client_config.json` 的字符串。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Sse => "sse",
            Self::Http => "http",
        }
    }

    /// 只接受存储层的三个值；未知值返回 `None`（调用方 fail closed）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "stdio" => Some(Self::Stdio),
            "sse" => Some(Self::Sse),
            "http" => Some(Self::Http),
            _ => None,
        }
    }
}

/// 一个 MCP 工具（快照/缓存里的一行）。
#[derive(Debug, Clone, PartialEq)]
pub struct McpToolSpec {
    pub name: String,
    /// T1 快照落库的折叠名（`mcp_tool_snapshots.folded_name`）。
    ///
    /// 读路径**不重算**：库里那一列是唯一键，重算的结果与索引约束的键可能不一致，
    /// 那正是"两条同名工具各有一条绑定"的来源。`None` 只出现在手工构造的测试输入里，
    /// 那时才退回 [`fold_tool_name`]。
    pub folded_name: Option<String>,
    pub description: Option<String>,
    /// server 原样给的 JSON Schema。
    pub input_schema: Value,
}

impl McpToolSpec {
    /// 手工构造（测试 / 示例）：折叠名按 T1 的唯一实现算一次。
    #[must_use]
    pub fn new(name: impl Into<String>, description: Option<String>, input_schema: Value) -> Self {
        let name = name.into();
        let folded_name = Some(fold_tool_name(&name));
        Self {
            name,
            folded_name,
            description,
            input_schema,
        }
    }

    /// 折叠后的名字：**唯一**用于去重与绑定查找的键。
    ///
    /// 快照行带了列就直接用；否则只许调 `roostbot_core::mcp::fold_tool_name`
    /// （不允许在任何读者里再写一套折叠）。
    #[must_use]
    pub fn folded_name(&self) -> String {
        self.folded_name
            .clone()
            .unwrap_or_else(|| fold_tool_name(&self.name))
    }
}

/// 一个工作区启用的 server 及其工具清单。
///
/// `tools` 就是 `mcp_servers.tools` 缓存的内容（T1 快照表合并后换成快照）。
#[derive(Debug, Clone, PartialEq)]
pub struct McpServerSpec {
    pub name: String,
    pub transport: Transport,
    pub command: Option<String>,
    pub args: Vec<String>,
    /// 环境变量。stdio server 用它；值只能是 vault 引用或普通字面量。
    pub env: BTreeMap<String, String>,
    pub url: Option<String>,
    /// HTTP 头。http/sse server 用它。
    pub headers: BTreeMap<String, String>,
    /// 是否在工作中启用。**禁用的 server 不进 config、不生成 wrapper/文档**。
    pub enabled: bool,
    /// 不可信 server：工具名要校验/去重，描述要 sanitize（本仓库的 server 全部由
    /// 用户配置，因此调用点一律 `true`，fail closed）。
    pub untrusted: bool,
    pub tools: Vec<McpToolSpec>,
}

impl McpServerSpec {
    /// 最小的 stdio server（测试与本地 demo 用）。
    #[must_use]
    pub fn stdio(name: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            transport: Transport::Stdio,
            command: Some(command.into()),
            args: Vec::new(),
            env: BTreeMap::new(),
            url: None,
            headers: BTreeMap::new(),
            enabled: true,
            untrusted: true,
            tools: Vec::new(),
        }
    }

    /// 最小的 http server（测试用）。
    #[must_use]
    pub fn http(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            transport: Transport::Http,
            command: None,
            args: Vec::new(),
            env: BTreeMap::new(),
            url: Some(url.into()),
            headers: BTreeMap::new(),
            enabled: true,
            untrusted: true,
            tools: Vec::new(),
        }
    }

    /// 生成端的入口都要先过滤：禁用的 server 不存在于任何一层。
    #[must_use]
    pub fn enabled_servers(servers: &[Self]) -> Vec<&Self> {
        servers.iter().filter(|server| server.enabled).collect()
    }
}

/// 不生成 wrapper 的工具：`(server, 折叠后的工具名)`。
///
/// 与 dsalpha `split_server_tools` 的 `direct_tools` 对应：`binding=direct` 的工具
/// **不**生成沙箱 wrapper（它只进模型的 JSON 工具面）。
///
/// T1（快照 + 绑定）尚未合并，本批次调用点传空集并留 `TODO(mcp-binding)`；
/// 合并后由绑定层把 `direct`-only 的折叠名填进来，不需要第二份绑定判定。
pub type ExcludedTools = std::collections::HashSet<(String, String)>;

/// 这个工具是否被排除（按折叠名比较，大小写/全半角变体不会漏网）。
#[must_use]
pub fn is_excluded(excluded: &ExcludedTools, server: &str, tool: &McpToolSpec) -> bool {
    excluded.contains(&(server.to_owned(), tool.folded_name()))
}
