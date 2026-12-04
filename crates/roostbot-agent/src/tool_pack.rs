//! 工具面的**注册扩展点**：让领域包自己贡献工具，而不是让控制面认识每个包。
//!
//! # 为什么需要它
//!
//! 工具注册发生在**每一轮**（它取决于这一轮的线程 / bot / 工作区），所以不能像
//! 数据库连接那样在启动时搬到 `apps/*`。而在搬不动的前提下，控制面如果直接写
//!
//! ```ignore
//! let registry = roostbot_finance_tools::with_market_tools(registry, market_deps(&state));
//! ```
//!
//! 那么"谁实现工具"和"谁能调用工具"就被绑死了——控制面为了注册工具，必须依赖每个
//! pack 的实现 crate（C → D）。
//!
//! [`ToolPack`] 把这件事反过来：控制面只认识这个 trait，pack 由装配根注册进来。
//!
//! # 为什么在 H 面（harness）而不是 K
//!
//! 签名里有 `Arc<dyn Tool>`，而 [`Tool`](crate::Tool) 是 harness 的类型。K 面不许依赖 H，
//! 所以任何引用它的 trait 按定义就是 H。这也是 `ModelMode` 搬迁时验证过的判断法：
//! **看签名里"面外类型"最高在哪个面，trait 就落在那个面**。
//!
//! # ctx 的边界
//!
//! [`ToolBuildCtx`] 只放**跨面都需要的最小事实**（5 项）。不要往里加 `Arc<dyn X>` 或
//! 控制面的状态结构：类型越大越难搬，一旦被各 pack 依赖，改一个字段要同时改 N 个包。
//! pack 自己的运行时依赖由它在**构造时**接收（`apps` 装配），不经过 ctx。

use std::path::Path;
use std::sync::Arc;

use roostbot_core::WorkspaceId;

use crate::Tool;

/// 本轮可用的能力开关。
///
/// 用来表达"这个部署 / 这一轮有没有 X"——pack 据此决定注册哪些工具。
/// 注册一个必然失败的工具只会让模型反复重试。
// 一堆 bool 就是它的语义（能力位），不是"参数太多"。
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capabilities {
    /// 有执行面（能跑命令 / 读写远端文件）。
    pub exec: bool,
    /// 有端口预览能力。
    pub preview: bool,
    /// 有桌面能力。
    pub desktop: bool,
    /// 有后台任务（jobs）。
    pub jobs: bool,
    /// 工作区在远端（远端 provider 的文件不在宿主上）。
    pub remote_workspace: bool,
}

/// 本轮的构建上下文（**稳定 ABI**）。
#[derive(Debug)]
pub struct ToolBuildCtx<'a> {
    /// 这一轮归属的主体。
    pub user_id: &'a str,
    /// 工作区；有些回合（例如还没绑定工作区的对话）没有。
    pub workspace_id: Option<WorkspaceId>,
    /// 宿主上的工作区根（远端工作区时是种子目录）；没有工作区时是数据目录。
    pub workspace_root: &'a Path,
    /// 这个 bot 启用了哪些 pack（`finance` / `coding` / …）。
    pub enabled_packs: &'a [String],
    /// 能力开关。
    pub capabilities: Capabilities,
}

impl ToolBuildCtx<'_> {
    /// 这个 bot 有没有启用某个 pack。
    ///
    /// **空列表 = 没有配置（不过滤，一切可用的 pack 都注册）**——这是为了保持
    /// pack 化之前的行为：那时候控制面只看能力开关（网关在不在），没有"按 bot 启停"。
    /// 只有列表非空时才是显式白名单。
    ///
    /// 这一条曾经写错（空列表被当成"一个都没启用"），后果是行情 / SEC 工具在所有
    /// 回合里静默消失——`pack_contract` 的工具面快照当场抓到。
    #[must_use]
    pub fn has_pack(&self, id: &str) -> bool {
        self.enabled_packs.is_empty() || self.enabled_packs.iter().any(|p| p == id)
    }
}

/// 收工具的地方。控制面把 `ToolRegistry` 包一层实现它，pack 只看到这一个方法。
pub trait ToolSink {
    /// 注册一个工具。同名的后注册者覆盖先注册者（与 `ToolRegistry::register` 一致）。
    fn register(&mut self, tool: Arc<dyn Tool>);
}

/// 一个领域包对工具面的贡献。
///
/// 实现方在**数据面**（`roostbot-finance-tools` / `roostbot-coding` / …），
/// 注册方在**装配根**（`apps/*`），调用方在控制面——三方都只依赖本 trait。
pub trait ToolPack: Send + Sync + std::fmt::Debug {
    /// 稳定标识，与 bot 设置里的 pack 名一致。
    fn id(&self) -> &'static str;

    /// 贡献本轮的工具。
    ///
    /// 实现里应当先用 [`ToolBuildCtx::has_pack`] 判断这个 bot 有没有启用自己；
    /// 没启用的 pack 不该注册任何工具。
    fn contribute(&self, ctx: &ToolBuildCtx<'_>, sink: &mut dyn ToolSink);
}
