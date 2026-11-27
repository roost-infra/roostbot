//! 目录形态（已裁定，与 dsalpha 同形、`_internal` 收进 `.agents` 下）。
//!
//! ```text
//! <ws>/.agents/tools/                        ← 本身就是 Python 包 `tools`（sys.path 加 `.agents`）
//!   __init__.py                              ← 只有 docstring，不放任何 import
//!   mcp_client.py                            ← 从 assets/mcp/mcp_client.py 拷入的真实文件
//!   mcp_client_config.json                   ← 本工作区启用集合（reconcile 在锁内写版本）
//!   <server>.py                              ← 符号链接 → ../../.internal/tools/<server>.py
//!   <server>/docs                            ← 符号链接 → ../../.internal/tools/docs/<server>
//! <ws>/.agents/.internal/tools/              ← 机器级并集（agent 够不到，不进 sys.path）
//!   <server>.py
//!   docs/<server>/<tool>.md
//!   .union.json                              ← claim 账本 + config_version
//!   .union.lock
//! ```

/// 工作区里的 agent 状态目录（与 PTC 的 `.roostbot/` 并列，互不覆盖）。
pub const AGENTS_DIR: &str = ".agents";
/// 工作区级 `tools` 包目录。
pub const TOOLS_DIR: &str = ".agents/tools";
/// 机器级并集的根目录。
pub const INTERNAL_DIR: &str = ".agents/.internal";
/// 机器级 wrapper 并集。
pub const UNION_TOOLS_DIR: &str = ".agents/.internal/tools";
/// 机器级文档并集。
pub const UNION_DOCS_DIR: &str = ".agents/.internal/tools/docs";
/// claim 账本（含 `config_version`）。
pub const UNION_LEDGER: &str = ".agents/.internal/tools/.union.json";
/// 账本锁（`flock` 的目标文件）。
pub const UNION_LOCK: &str = ".agents/.internal/tools/.union.lock";
/// 沙箱客户端文件名（T2 产物）。
pub const CLIENT_BASENAME: &str = "mcp_client.py";
/// 本工作区的启用集合。
pub const CONFIG_BASENAME: &str = "mcp_client_config.json";
/// `tools` 包的 `__init__.py`。
pub const TOOLS_INIT_BASENAME: &str = "__init__.py";
/// 每个 server 的文档子目录名（`<server>/docs/`）。
pub const DOCS_DIRNAME: &str = "docs";
/// `tools/__init__.py` 的内容：只有 docstring，**不放任何 import**（隐式 import 会让
/// `import tools` 拉起整个 overlay，也把 host 侧的生成错误变成 agent 的 ImportError）。
pub const TOOLS_INIT_BODY: &str =
    "\"\"\"Tool wrappers for the MCP servers this workspace enabled.\"\"\"\n";

/// 一次 overlay 的根：沙箱里（或 local provider 的宿主上）的工作区目录。
///
/// 路径一律按 POSIX 拼接：沙箱是 Linux；local provider 在 macOS/Linux 宿主上也用
/// `/`。Windows 不作为 local 宿主支持（容器里仍是 Linux）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayLayout {
    root: String,
}

impl OverlayLayout {
    /// `root` 是工作区根目录（local：宿主路径；容器：`/workspace`）。
    #[must_use]
    pub fn new(root: impl Into<String>) -> Self {
        let mut root = root.into();
        while root.len() > 1 && root.ends_with('/') {
            root.pop();
        }
        Self { root }
    }

    /// 工作区根（不含尾部 `/`，根目录本身除外）。
    #[must_use]
    pub fn root(&self) -> &str {
        &self.root
    }

    /// 拼一个相对路径（`relative` 以 `/` 分隔，不以 `/` 开头）。
    #[must_use]
    pub fn join(&self, relative: &str) -> String {
        let relative = relative.trim_start_matches('/');
        if self.root == "/" {
            format!("/{relative}")
        } else if relative.is_empty() {
            self.root.clone()
        } else {
            format!("{}/{relative}", self.root)
        }
    }

    /// 工作区级 `tools` 包目录。
    #[must_use]
    pub fn tools_dir(&self) -> String {
        self.join(TOOLS_DIR)
    }

    /// `tools/__init__.py`。
    #[must_use]
    pub fn tools_init(&self) -> String {
        self.join(&format!("{TOOLS_DIR}/{TOOLS_INIT_BASENAME}"))
    }

    /// `tools/mcp_client.py`（真实文件，不是链接）。
    #[must_use]
    pub fn client_path(&self) -> String {
        self.join(&format!("{TOOLS_DIR}/{CLIENT_BASENAME}"))
    }

    /// `tools/mcp_client_config.json`。
    #[must_use]
    pub fn config_path(&self) -> String {
        self.join(&format!("{TOOLS_DIR}/{CONFIG_BASENAME}"))
    }

    /// 机器级 wrapper 并集目录。
    #[must_use]
    pub fn union_tools_dir(&self) -> String {
        self.join(UNION_TOOLS_DIR)
    }

    /// 机器级文档并集目录。
    #[must_use]
    pub fn union_docs_dir(&self) -> String {
        self.join(UNION_DOCS_DIR)
    }

    /// 账本路径。
    #[must_use]
    pub fn union_ledger(&self) -> String {
        self.join(UNION_LEDGER)
    }

    /// 锁文件路径。
    #[must_use]
    pub fn union_lock(&self) -> String {
        self.join(UNION_LOCK)
    }

    /// 机器级 wrapper 路径。
    #[must_use]
    pub fn union_module(&self, server: &str) -> String {
        self.join(&format!("{UNION_TOOLS_DIR}/{server}.py"))
    }

    /// 机器级某个 server 的文档目录。
    #[must_use]
    pub fn union_server_docs(&self, server: &str) -> String {
        self.join(&format!("{UNION_DOCS_DIR}/{server}"))
    }

    /// 机器级某个工具的文档文件。
    #[must_use]
    pub fn union_doc(&self, server: &str, file_name: &str) -> String {
        self.join(&format!("{UNION_DOCS_DIR}/{server}/{file_name}"))
    }

    /// 工作区级 wrapper 链接路径。
    #[must_use]
    pub fn workspace_module(&self, server: &str) -> String {
        self.join(&format!("{TOOLS_DIR}/{server}.py"))
    }

    /// 工作区级文档链接路径（`<server>/docs`）。
    #[must_use]
    pub fn workspace_server_docs(&self, server: &str) -> String {
        self.join(&format!("{TOOLS_DIR}/{server}/{DOCS_DIRNAME}"))
    }

    /// reconcile 参数文件的路径（每次安装唯一，成功后脚本自己删）。
    #[must_use]
    pub fn args_path(&self) -> String {
        self.join(&format!(
            "{INTERNAL_DIR}/.union_args.{}.json",
            uuid::Uuid::now_v7()
        ))
    }
}

/// 相对符号链接目标：链接**按自身位置**拼相对路径，不用绝对路径。
///
/// 绝对目标只在"恢复进一个根不同的机器"时失效——镜像里存的是链接目标的原文，
/// 恢复后那条绝对路径指向不存在的地方。相对链接跟着目录走。
#[must_use]
pub fn relative_link_target(link_path: &str, target_path: &str) -> String {
    let from: Vec<&str> = link_path
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    let to: Vec<&str> = target_path
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    // `from` 的最后一段是链接名本身：从它的父目录出发。
    let from_dir = &from[..from.len().saturating_sub(1)];
    let common = from_dir
        .iter()
        .zip(to.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let mut parts: Vec<String> =
        std::iter::repeat_n("..".to_owned(), from_dir.len() - common).collect();
    parts.extend(to[common..].iter().map(|part| (*part).to_owned()));
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_paths_match_the_agreed_tree() {
        let layout = OverlayLayout::new("/tmp/ws");
        assert_eq!(layout.tools_dir(), "/tmp/ws/.agents/tools");
        assert_eq!(layout.union_tools_dir(), "/tmp/ws/.agents/.internal/tools");
        assert_eq!(
            layout.union_ledger(),
            "/tmp/ws/.agents/.internal/tools/.union.json"
        );
        assert_eq!(
            layout.union_module("demo"),
            "/tmp/ws/.agents/.internal/tools/demo.py"
        );
        assert_eq!(
            layout.workspace_server_docs("demo"),
            "/tmp/ws/.agents/tools/demo/docs"
        );
        // 尾部斜杠折叠，避免拼出 `//`。
        assert_eq!(
            OverlayLayout::new("/tmp/ws/").tools_dir(),
            "/tmp/ws/.agents/tools"
        );
    }

    #[test]
    fn relative_targets_survive_a_moved_root() {
        assert_eq!(
            relative_link_target("/a/b/link.py", "/a/c/d.py"),
            "../c/d.py"
        );
        assert_eq!(
            relative_link_target("/a/tools/demo/docs", "/a/.internal/tools/docs/demo"),
            "../../.internal/tools/docs/demo"
        );
        // 链接与目标同目录时退化成文件名。
        assert_eq!(relative_link_target("/a/x.py", "/a/y.py"), "y.py");
    }
}
