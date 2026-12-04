//! 应用状态。所有 handler 只拿这一个东西。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use roostbot_agent::model::Model;
use roostbot_core::{Integrations, Settings, WorkspaceId};
use roostbot_ports::ExecServer;
use roostbot_ports::sandbox::SandboxProvider;
use roostbot_sandbox::DesktopRuntime;
use roostbot_store::{
    ApprovalStore, ArtifactStore, AutomationStore, BlobStore, BotMarketStore, BotStore,
    ChartAnnotationStore, CodeReviewStore, ComputerStore, DesktopSessionStore, DiskMemoryStore,
    InboxStore, InsightStore, IntegrationStore, KnowledgeStore, LocalBlobStore, MarketStore,
    McpSnapshotStore, McpStore, MemoryApprovalStore, MemoryArtifactStore, MemoryAutomationStore,
    MemoryBotMarketStore, MemoryBotStore, MemoryChartAnnotationStore, MemoryCodeReviewStore,
    MemoryComputerStore, MemoryDesktopSessionStore, MemoryInboxStore, MemoryInsightStore,
    MemoryIntegrationStore, MemoryKnowledgeStore, MemoryMarketStore, MemoryMcpSnapshotStore,
    MemoryMcpStore, MemoryOrderStore, MemoryPluginStore, MemoryShareLinkStore, MemorySkillStore,
    MemoryStore, MemorySubAgentStore, MemoryThreadMetaStore, MemoryThreadStore,
    MemoryUserCenterStore, MemoryUserMcpStore, MemoryUserStore, MemoryUserSubAgentStore,
    MemoryWorkflowStore, MemoryWorkspaceFilesStore, MemoryWorkspaceStore, OrderStore,
    PgApprovalStore, PgArtifactStore, PgAutomationStore, PgBotMarketStore, PgBotStore,
    PgChartAnnotationStore, PgCodeReviewStore, PgComputerStore, PgDesktopSessionStore,
    PgInboxStore, PgInsightStore, PgIntegrationStore, PgKnowledgeStore, PgMarketStore,
    PgMcpSnapshotStore, PgMcpStore, PgOrderStore, PgPluginStore, PgShareLinkStore, PgSkillStore,
    PgSubAgentStore, PgThreadMetaStore, PgThreadStore, PgUserCenterStore, PgUserMcpStore,
    PgUserStore, PgUserSubAgentStore, PgWorkflowStore, PgWorkspaceFilesStore, PgWorkspaceStore,
    PluginStore, ShareLinkStore, SkillStore, SubAgentStore, ThreadMetaStore, ThreadStore,
    UserCenterStore, UserMcpStore, UserStore, UserSubAgentStore, WorkflowStore,
    WorkspaceFilesStore, WorkspaceStore,
};
use roostbot_tools::{CommandJobStore, PtcRunStore};
use sqlx::PgPool;

use crate::admission::Admission;
use crate::artifacts::{ArtifactBlobs, ArtifactSource, DirArtifactBlobs, DirWorkspaceSource};
use crate::browser::{BrowserRuntime, SandboxBrowserRuntime};
use crate::browser_egress::BrowserEgress;
use crate::browser_frames::{FrameCache, FrameSource};
use crate::browser_history::BrowserHistory;
use crate::browser_lease::ControlLease;
use crate::browser_mcp::BrowserMcpConfig;
use crate::cancels::Cancels;
use crate::catalog::{FixedModelFactory, LocalOnlyModelFactory, ModelCatalog, ModelFactory};
use crate::gateway::GrantIssuer;
use crate::mcp_oauth::{HttpMcpDiscovery, McpToolDiscovery};
use crate::mcp_surface::{BuiltinMcpCatalog, McpOAuthConfig};
use crate::runs::RunHub;
use crate::sec_fetch::{HttpSecFetcher, SecFetcher};
use crate::secrets::{SecretBox, V2SecretBox, VAULT_KEY_ENV};
use crate::tier::TierCache;

/// 默认沙箱 provider：按环境配置构造注册表；配置坏掉时退回 docker。
///
/// 所有持久化存储的集合。
///
/// **新模块只加这里的字段**（外加 [`Stores::from_settings`] 里的一行），不再动
/// [`AppState`] 本体——这样多个批次同时合入时不会在 `state.rs` 的结构体上互相冲突。
#[derive(Clone)]
pub struct Stores {
    /// 历史事实（线程 / 回合 / items）。
    pub thread: Arc<dyn ThreadStore>,
    /// 工作区元数据。
    pub workspace: Arc<dyn WorkspaceStore>,
    /// 制品元数据（分享码、版本、评论）。
    pub artifact: Arc<dyn ArtifactStore>,
    /// Git review 与行级评论。
    pub review: Arc<dyn CodeReviewStore>,
    /// MCP 配置与 vault 密钥（工作区级，批次 5a）。
    pub mcp: Arc<dyn McpStore>,
    /// 用户级 MCP（跨工作区）与内置服务的每用户开关。批次 5b 新增。
    ///
    /// **只加这一个字段**：用户级 server 与内置开关共享同一套归属校验（`user_id`）
    /// 与同一张表的两半，拆成两个字段只会让 `state.rs` 再次成为合并冲突点。
    pub mcp_user: Arc<dyn UserMcpStore>,
    /// MCP 工具快照 + server 行上的绑定设置（T1）。
    ///
    /// 工作区级与用户级共用同一张 `mcp_tool_snapshots` 表，靠
    /// [`roostbot_store::McpServerKey`] 区分，所以只加这一个字段。
    pub mcp_snapshots: Arc<dyn McpSnapshotStore>,
    /// 用户中心（资料 / 偏好 / BYOK key / 交易权限）。
    pub user: Arc<dyn UserStore>,
    /// 用户中心进阶（批次 2b）：持仓、自选股、线程事件流、头像路径。
    ///
    /// 为什么是一个 trait 而不是四个：它们都属于"这个用户自己的数据"，
    /// 共享同一套归属校验与错误形状；拆开会让 `Stores` 每批多三行，
    /// 而这四个模块的合并冲突面几乎重叠。
    pub user_center: Arc<dyn UserCenterStore>,
    /// 审批与线程级放行规则。
    pub approval: Arc<dyn ApprovalStore>,
    /// 自动化（定时任务）。
    pub automations: Arc<dyn AutomationStore>,
    /// 多智能体：bot 身份、房间、私信。
    pub bots: Arc<dyn BotStore>,
    /// 内置 Bot 市场的安装 journal（迁移 0043）。目录本身编在二进制里。
    pub bot_market: Arc<dyn BotMarketStore>,
    /// 行情 / 新闻代理层：上游响应缓存 + 上游健康度（不含行情事实）。
    pub market: Arc<dyn MarketStore>,
    /// 订单尝试账本（只读面，issue #201）。归属过滤在 SQL / 内存查询里。
    pub order: Arc<dyn OrderStore>,
    /// 记忆（挂载点后端；DiskMemoryStore，两种模式同一个实现）。
    pub memory: Arc<dyn MemoryStore>,
    /// 技能（用户级与工作区级）。
    pub skills: Arc<dyn SkillStore>,
    /// 插件 / 页面插件 / 内容台（三表共用一个 trait）。
    pub plugins: Arc<dyn PluginStore>,
    /// 分享链接（匿名只读入口的分享码）。批次 9a 新增。
    pub share_links: Arc<dyn ShareLinkStore>,
    /// 外部账号集成（微信 / OAuth / 连接应用）的凭据与上游退避窗口。
    /// 批次 12a 新增。
    pub integrations: Arc<dyn IntegrationStore>,
    /// 电脑（机器）与其 SSH 配对。批次 11 新增。
    pub computers: Arc<dyn ComputerStore>,
    /// 线程元数据（反馈 / 已读 / 定时唤醒 / 市场观察）。批次 3.5 新增。
    ///
    /// **只加这一个字段**：四个功能共用同一个 trait，避免每个批次都往
    /// `Stores` 里塞一行、合并时在同一处冲突。
    pub thread_meta: Arc<dyn ThreadMetaStore>,
    /// 工作区文件进阶元数据：分片上传 / 文件授权 / 事件流 / 备份清单（#20）。
    /// **只加这一个字段**：这几类数据生命周期相同（都跟着工作区走），
    /// 拆成多个 store 字段会让 `state.rs` 再次成为合并冲突点。
    pub files_meta: Arc<dyn WorkspaceFilesStore>,
    /// 图表标注（每条一行，`chart_id = SYMBOL:timeframe`）。迁移 0040。
    pub chart_annotations: Arc<dyn ChartAnnotationStore>,
    /// 子代理登记表（短名字 / 并发槽位 / 深度）。批次 6c 新增。
    ///
    /// 子代理线程本身仍在 `thread` 里；这里只是运行层的登记与并发不变量。
    pub subagent: Arc<dyn SubAgentStore>,
    /// 桌面会话（view / control 仲裁 + ticket）。迁移 0041。
    ///
    /// **只加这一个字段**：会话、ticket、历史都在同一张表 / 同一个生命周期里。
    pub desktop: Arc<dyn DesktopSessionStore>,
    /// 线程收件箱（T9：steering / queue / interrupt）。
    ///
    /// 与 `thread` 分开放：历史真相在 items，收件箱只是"还没进入历史"的暂存，
    /// 两者的生命周期与清理规则不同（收件箱行会被取消 / 消费掉）。
    pub inbox: Arc<dyn InboxStore>,
    /// 每日市场洞察（#202）：按用户缓存当日生成结果，幂等键在唯一索引上。
    pub insight: Arc<dyn InsightStore>,
    /// Workflow 定义与运行账本（#180）。内置定义不在这里，见 `roostbot_workflow::builtin`。
    pub workflow: Arc<dyn WorkflowStore>,
    /// 用户级子代理模版（#315）：custom / override 行。builtin base 编在二进制里。
    pub user_subagent: Arc<dyn UserSubAgentStore>,
    /// 知识库派生索引（#107 P1，ADR 0051）。文件是真相，这里只是可重建缓存。
    pub knowledge: Arc<dyn KnowledgeStore>,
}

impl Stores {
    /// 默认存储：**唯一的"Pg 还是内存"判定点**。
    ///
    /// 现有契约测试用 `database_url: None, db: None` 构造状态，必须落到内存实现，
    /// 因此 `cargo test` 不依赖数据库。
    #[must_use]
    pub fn from_settings(settings: &Settings, db: Option<&PgPool>) -> Self {
        // 记忆的真相是磁盘（`docs/design/memory.md` §4），两种模式同一个实现。
        let memory: Arc<dyn MemoryStore> = Arc::new(DiskMemoryStore::new(&settings.data_dir));
        if let (true, Some(pool)) = (settings.database_url.is_some(), db) {
            Self {
                thread: Arc::new(PgThreadStore::new(pool.clone())),
                workspace: Arc::new(PgWorkspaceStore::new(pool.clone())),
                artifact: Arc::new(PgArtifactStore::new(pool.clone())),
                review: Arc::new(PgCodeReviewStore::new(pool.clone())),
                mcp: Arc::new(PgMcpStore::new(pool.clone())),
                mcp_user: Arc::new(PgUserMcpStore::new(pool.clone())),
                mcp_snapshots: Arc::new(PgMcpSnapshotStore::new(pool.clone())),
                user: Arc::new(PgUserStore::new(pool.clone())),
                user_center: Arc::new(PgUserCenterStore::new(pool.clone())),
                approval: Arc::new(PgApprovalStore::new(pool.clone())),
                automations: Arc::new(PgAutomationStore::new(pool.clone())),
                bots: Arc::new(PgBotStore::new(pool.clone())),
                bot_market: Arc::new(PgBotMarketStore::new(pool.clone())),
                market: Arc::new(PgMarketStore::new(pool.clone())),
                order: Arc::new(PgOrderStore::new(pool.clone())),
                share_links: Arc::new(PgShareLinkStore::new(pool.clone())),
                integrations: Arc::new(PgIntegrationStore::new(pool.clone())),
                memory: memory.clone(),
                skills: Arc::new(PgSkillStore::new(pool.clone())),
                plugins: Arc::new(PgPluginStore::new(pool.clone())),
                computers: Arc::new(PgComputerStore::new(pool.clone())),
                desktop: Arc::new(PgDesktopSessionStore::new(pool.clone())),
                thread_meta: Arc::new(PgThreadMetaStore::new(pool.clone())),
                files_meta: Arc::new(PgWorkspaceFilesStore::new(pool.clone())),
                chart_annotations: Arc::new(PgChartAnnotationStore::new(pool.clone())),
                subagent: Arc::new(PgSubAgentStore::new(pool.clone())),
                inbox: Arc::new(PgInboxStore::new(pool.clone())),
                insight: Arc::new(PgInsightStore::new(pool.clone())),
                workflow: Arc::new(PgWorkflowStore::new(pool.clone())),
                user_subagent: Arc::new(PgUserSubAgentStore::new(pool.clone())),
                knowledge: Arc::new(PgKnowledgeStore::new(pool.clone())),
            }
        } else {
            let memory_snapshots = Arc::new(MemoryMcpSnapshotStore::new());
            Self {
                thread: Arc::new(MemoryThreadStore::new()),
                workspace: Arc::new(MemoryWorkspaceStore::new()),
                artifact: Arc::new(MemoryArtifactStore::new()),
                review: Arc::new(MemoryCodeReviewStore::new()),
                // 内存模式下三者在不同 Arc 里：配置变更要能清掉同一份快照/发现
                // 缓存，所以 mcp / mcp_user 拿 snapshot store 的共享句柄（issue #256）。
                // Postgres 模式在 update 的同一事务里清，不需要这层接线。
                mcp: Arc::new(MemoryMcpStore::new().with_snapshots(memory_snapshots.handle())),
                mcp_user: Arc::new(
                    MemoryUserMcpStore::new().with_snapshots(memory_snapshots.handle()),
                ),
                mcp_snapshots: memory_snapshots.clone(),
                user: Arc::new(MemoryUserStore::new()),
                user_center: Arc::new(MemoryUserCenterStore::new()),
                approval: Arc::new(MemoryApprovalStore::new()),
                automations: Arc::new(MemoryAutomationStore::new()),
                bots: Arc::new(MemoryBotStore::new()),
                bot_market: Arc::new(MemoryBotMarketStore::new()),
                market: Arc::new(MemoryMarketStore::new()),
                order: Arc::new(MemoryOrderStore::new()),
                share_links: Arc::new(MemoryShareLinkStore::new()),
                integrations: Arc::new(MemoryIntegrationStore::new()),
                memory,
                skills: Arc::new(MemorySkillStore::new()),
                plugins: Arc::new(MemoryPluginStore::new()),
                computers: Arc::new(MemoryComputerStore::new()),
                desktop: Arc::new(MemoryDesktopSessionStore::new()),
                thread_meta: Arc::new(MemoryThreadMetaStore::new()),
                files_meta: Arc::new(MemoryWorkspaceFilesStore::new()),
                chart_annotations: Arc::new(MemoryChartAnnotationStore::new()),
                subagent: Arc::new(MemorySubAgentStore::new()),
                inbox: Arc::new(MemoryInboxStore::new()),
                insight: Arc::new(MemoryInsightStore::new()),
                workflow: Arc::new(MemoryWorkflowStore::new()),
                user_subagent: Arc::new(MemoryUserSubAgentStore::new()),
                knowledge: Arc::new(MemoryKnowledgeStore::new()),
            }
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub settings: Arc<Settings>,
    /// 本地不连库时可以为 `None`（`/health` 与 SSE 演示仍可用）。
    pub db: Option<PgPool>,
    /// 背压：在飞回合与 SSE 连接共用的预算。
    pub admission: Admission,
    /// 在飞回合的事件扇出（传输层，不是持久化）。
    pub runs: RunHub,
    /// 在飞回合的取消登记表（`interrupt` 与引擎之间的握手点）。
    pub cancels: Cancels,
    /// 全部持久化存储。新模块只往 [`Stores`] 加字段。
    pub stores: Stores,
    /// 密钥封装器（用户 BYOK key 与 MCP vault 共用）。
    /// 默认是 [`V2SecretBox`]（AES-256-GCM）；生产入口显式注入同一实现，
    /// 非 dev 环境缺 `ROOSTBOT_VAULT_KEY` 时**启动失败**。接 KMS 时只换这一处。
    pub secrets: Arc<dyn SecretBox>,
    /// 起回合时的 grant 签发（ADR 0023）。`Some` = 配置了 `ROOSTBOT_GATEWAY_URL`；
    /// `None` = dev 的进程内路径（非 dev 由回合路径直接拒绝）。
    ///
    /// trait 而非常量：契约测试注入假实现，确定地数调用次数、制造"网关挂了"。
    pub grants: Option<Arc<dyn GrantIssuer>>,
    /// 启动时加载的模型目录（只读）。`GET /v1/models` 与回合校验都读它。
    pub catalog: Arc<ModelCatalog>,
    /// 内置 MCP 目录（部署静态清单 `builtin_mcp.json`，只读）。批次 5b。
    pub builtin_mcp: Arc<BuiltinMcpCatalog>,
    /// MCP OAuth 的最小部署配置；`None` = 这个部署没有 OAuth，
    /// `oauth/start` 回 503 `mcp_oauth_unconfigured`。批次 5b。
    pub mcp_oauth: Option<Arc<McpOAuthConfig>>,
    /// MCP 工具发现（`refresh-schemas` 用）。
    ///
    /// trait 而非常量：契约测试注入假实现（计数），生产默认 [`HttpMcpDiscovery`]。
    pub mcp_discovery: Arc<dyn McpToolDiscovery>,
    /// 模型工厂。生产实现走 provider 适配器；测试注入假工厂，避免打网络。
    pub model_factory: Arc<dyn ModelFactory>,
    /// 读工作区文件。批次 1 合并后可换成读 `workspaces.root_path`（见 `artifacts/source.rs`）。
    pub artifact_source: Arc<dyn ArtifactSource>,
    /// 快照落盘目录。
    pub artifact_blobs: Arc<dyn ArtifactBlobs>,
    /// 工作区备份的内容寻址 blob（`<data_dir>/blobs/<前两位>/<sha256>`）。
    ///
    /// 与 [`Self::artifact_blobs`] 分开：制品快照是"按版本整目录"，工作区备份
    /// 是"按摘要去重单文件"，两者的清理规则与去重方式不同。接 S3 时只换这个
    /// 字段的类型（见 [`roostbot_store::BlobStore`] 的 trait 缝）。
    pub workspace_blobs: Arc<dyn BlobStore>,
    /// 线程首次选定的模型。
    ///
    /// v1 的限制：`ThreadStore` 还没有写 `settings` 的接口，所以这里在进程内记录一份
    /// （内存存储同时也会把 `settings.model` 写进线程；Postgres 目前只读不写）。
    /// 沙箱 provider（控制面：开/停/查/预览）。
    ///
    /// `None` = 这个部署**没有配置执行面**（`ROOSTBOT_SANDBOX_PROVIDER` 空白）：
    /// 6 条 `sandbox/*` 接口返回 503，`run_command` 不注册。
    pub sandbox: Option<Arc<dyn SandboxProvider>>,
    /// 桌面能力（Daytona 真实现 / docker·local 诚实不可用）。
    ///
    /// `None` = 这个部署没有桌面能力：6 条桌面接口回 501 `desktop_unavailable`
    /// （与"机器没起来"的 409 分开，前端据此隐藏入口）。
    pub desktop: Option<Arc<dyn DesktopRuntime>>,
    /// 浏览器运行时（沙箱里的 Playwright MCP）。
    ///
    /// `None` = 这个部署没有浏览器能力：3 条 `sandbox/browser-*` 回 501
    /// `browser_unavailable`（与"机器没起来"的 503 分开，前端据此隐藏入口）。
    /// 能力开关 `features.browser` 是**另一条轴**：它管前端入口与 MCP 注册，
    /// 路由是否存在只看这里有没有运行时（见 `docs/design/browser.md` §5）。
    pub browser: Option<Arc<dyn BrowserRuntime>>,
    /// 浏览器页面接管的租约表（进程内，见 [`ControlLease`]）。
    ///
    /// 与桌面接管**共享语义、不共享代码**（设计文档 §3.1）。
    pub browser_lease: Arc<ControlLease>,
    /// 浏览器导航历史（进程内，工作区 → URL 栈，见 [`BrowserHistory`]）。
    ///
    /// Playwright MCP 没有稳定的 back / forward 动作，所以控制面记下每次成功的
    /// `open`，把 `back` / `forward` / `reload` 翻成一个 `browser_navigate`。
    pub browser_history: Arc<BrowserHistory>,
    /// 浏览器 MCP 的 streamable HTTP 端点（`ROOSTBOT_BROWSER_MCP_URL`）。
    ///
    /// `None` = 这个部署没配浏览器：不注册 `browser` 内置 MCP server、真实现
    /// 也构造不出来。**不等于**能力开关 `features.browser`：那个管前端入口与
    /// "接不接进工具面"（见 `crate::browser::browser_mcp_entry_for`）。
    pub browser_mcp: Option<Arc<BrowserMcpConfig>>,
    /// 浏览器帧的抓取入口（`browser` 就绪时才有）。
    ///
    /// WS 帧流与 REST 截图兜底**共用**这里的缓存：同一工作区同一时刻只有
    /// 一个连接真的去抓帧（见 [`FrameSource`]）。
    pub browser_frames: Option<Arc<FrameSource>>,
    /// 浏览器出口：拒绝审计 + 沙箱 Chromium 该用的代理 URL。
    ///
    /// 由 `apps/server` 在启动时构造（配了 `ROOSTBOT_BROWSER_EGRESS_PROXY_*`
    /// 就同时起代理）；测试用默认值（没代理、空审计表）。
    pub browser_egress: Arc<BrowserEgress>,
    /// 浏览器工具清单的进程内快照（内置 server 没有 `mcp_servers` 行）。
    ///
    /// 见 [`crate::browser_snapshot`]：同步之后 `resolve_direct_tools` 才能列出
    /// `browser__*`。失败有 60 秒负缓存，不会每个回合都等端点。
    pub browser_snapshots: Arc<crate::browser_snapshot::BrowserSnapshots>,
    /// 进程级执行器（显式注入 / local 单机）。
    ///
    /// docker / daytona 的回合在 `spawn_run` 里按**线程所属工作区**解析
    /// `provider.exec_server(handle)`：`ExecRequest` 里没有 workspace 字段，
    /// 一个全局执行器无法在多工作区之间路由。
    pub exec: Option<Arc<dyn ExecServer>>,
    /// 注册进来的工具 pack（`apps/*` 装配）。控制面只认 `ToolPack` 这个 trait，
    /// 不认识任何具体 pack 的实现 crate —— 见 `roostbot_agent::tool_pack`。
    tool_packs: ToolPacks,
    /// 交棒命令账本（`command_jobs`）。
    ///
    /// **故意不进 [`Stores`]**：它是任务账本（批次 11 会和 computers 一起收口），
    /// 不是领域存储；有数据库才有，没有数据库时交棒降级为"超时失败"。
    pub command_jobs: Option<Arc<dyn CommandJobStore>>,
    /// PTC 运行账本（`ptc_runs`，批次 13）。
    ///
    /// 与 [`AppState::command_jobs`] 同一取舍：任务账本，**不进 [`Stores`]**；
    /// 有数据库才有，没有数据库时 `execute_code` 只回尾部输出（全量不落库）。
    pub ptc_runs: Option<Arc<dyn PtcRunStore>>,
    /// 外部集成的部署配置（`ROOSTBOT_CONSOLE_BASE_URL` 等，批次 12b）。
    ///
    /// 与 [`Stores::integrations`] 不同：那个是账号存储，这个是部署配置。
    pub integrations: Arc<Integrations>,
    /// Console 服务间计费客户端（#231）。`None` = 这个部署没配置 Console，
    /// 不做 release / 沙箱上报 / charge（不是错误：OSS / 未接账单的部署就该惰性）。
    ///
    /// trait 而非常量：worker / 契约测试注入假实现，离网断言幂等与重试分类。
    pub billing: Option<Arc<dyn roostbot_billing::BillingBackend>>,
    /// Console `access_tier` 的进程内缓存（#234）。未命中 / 过期时，已认证请求
    /// 先用它的 Bearer 刷新（[`crate::tier::refresh_request`]）；只有 Console 未
    /// 配置或刷新失败才降级到本地 `users.plan_tier`。
    pub tiers: Arc<TierCache>,
    /// SEC 文档抓取（issue #201）。生产是 reqwest，契约测试注入假实现。
    pub sec_fetcher: Arc<dyn SecFetcher>,
    /// GitHub 连接器（issue #181）。默认按 `ROOSTBOT_GITHUB_API_BASE_URL` 构造；
    /// 契约测试注入假传输，离网断言 PR / diff / 评论路径。
    pub github_api: Arc<dyn roostbot_coding::GitHubApi>,
    /// GitHub App 安装式授权（issue #340）。
    ///
    /// `None` = 部署没有配 `ROOSTBOT_GITHUB_APP_ID` / 私钥：PAT 连接仍可用，
    /// app 安装入口返回 503 `github_app_unconfigured`。
    pub github_app: Option<Arc<roostbot_coding::GitHubAppAuth>>,
    /// Coding 写闭环的 git（smart HTTP）基地址（issue #340）。
    ///
    /// 默认 `https://github.com`；契约测试注入本地裸仓库，clone / push 全部离网。
    pub github_git_base: String,
    /// 原生行情数据源（东财 + 腾讯 / 新浪备源的源链）。
    ///
    /// `None` = 显式禁用（`ROOSTBOT_MARKET_DISABLED=1`）。未配置
    /// `ROOSTBOT_MARKET_BASE_URL` 时，`/api/v1/market-data/*` 与行情工具走它，
    /// 不再整块 503；配了上游时仍优先走代理层。
    ///
    /// 用 `dyn MarketProvider` 而不是具体类型：宿主 / 测试可以注入只实现
    /// 接口的 provider，生产是 [`roostbot_market::SourceChain`]。
    pub market_provider: Option<Arc<dyn roostbot_market::MarketProvider>>,
    /// 行情实时推送（`ROOSTBOT_MARKET_WS=1` + Redis）。
    ///
    /// `None` = 这个部署没有推送：`/ws/v1/market-data/*` 返回 503
    /// `market_ws_unavailable`，前端继续走 HTTP 轮询——**降级不是故障**，
    /// 行情读接口不受影响（见 `docs/design/market-streaming.md`）。
    ///
    /// 为什么不在 `build()` 里按环境变量构造：连 Redis 是异步的，而
    /// `build()` 是同步的。生产入口（`apps/server`）在 `build()` 之后注入；
    /// 测试直接赋内存后端（`MarketStream::memory`）。
    pub market_stream: Option<Arc<roostbot_market_stream::MarketStream>>,
    /// 构造失败的模型：下一次 `GET /v1/models` 标 `available: false`。
    failed_models: Arc<Mutex<HashSet<String>>>,
    /// 指标句柄（未配置 telemetry 时是 no-op）。
    ///
    /// 测试默认 `Telemetry::disabled()`，所以任何单测都不需要 collector 或端口。
    pub telemetry: roostbot_telemetry::Telemetry,
}

/// [`AppState`] 的构造器：字段都自带默认值，调用方只覆盖关心的那几个。
pub struct AppStateBuilder {
    /// 帧总线（按配置构造；`None` = 内存实现）。
    frames: Option<RunHub>,
    settings: Settings,
    db: Option<PgPool>,
    admission: Admission,
    thread: Option<Arc<dyn ThreadStore>>,
    workspace: Option<Arc<dyn WorkspaceStore>>,
    artifact: Option<Arc<dyn ArtifactStore>>,
    mcp: Option<Arc<dyn McpStore>>,
    user: Option<Arc<dyn UserStore>>,
    user_center: Option<Arc<dyn UserCenterStore>>,
    approval: Option<Arc<dyn ApprovalStore>>,
    market: Option<Arc<dyn MarketStore>>,
    order: Option<Arc<dyn OrderStore>>,
    /// 原生行情 provider（默认按配置构造；测试可注入假传输）。
    market_provider: Option<Arc<dyn roostbot_market::MarketProvider>>,
    integrations: Option<Arc<dyn IntegrationStore>>,
    /// 部署配置（与上面同名字段的区别见 [`AppState::integrations`]）。
    config_integrations: Option<Arc<Integrations>>,
    /// Console 服务间计费客户端；默认 `None`（未配置 Console = 惰性）。
    billing: Option<Arc<dyn roostbot_billing::BillingBackend>>,
    /// 档位缓存；默认生产 TTL，测试可注入零 TTL 验证"过期后重新刷新"。
    tiers: Option<Arc<TierCache>>,
    /// SEC 抓取实现；默认是真实 HTTP。
    sec_fetcher: Option<Arc<dyn SecFetcher>>,
    /// GitHub 连接器；默认真实 REST，测试可注入假传输。
    github_api: Option<Arc<dyn roostbot_coding::GitHubApi>>,
    /// GitHub App 授权；默认从环境构造，测试可注入假传输 / 固定时钟。
    github_app: Option<Arc<roostbot_coding::GitHubAppAuth>>,
    /// 显式关闭 GitHub App：测试要确定地命中 503，而不是碰运气看进程环境变量。
    github_app_disabled: bool,
    /// git 上游基地址；默认从环境变量读，测试可指向本地裸仓库。
    github_git_base: Option<String>,
    memory: Option<Arc<dyn MemoryStore>>,
    skills: Option<Arc<dyn SkillStore>>,
    catalog: Option<Arc<ModelCatalog>>,
    builtin_mcp: Option<Arc<BuiltinMcpCatalog>>,
    mcp_oauth: Option<Arc<McpOAuthConfig>>,
    /// 显式关闭 OAuth：测试要确定地命中 503，而不是碰运气看进程环境变量。
    mcp_oauth_disabled: bool,
    mcp_discovery: Option<Arc<dyn McpToolDiscovery>>,
    model_factory: Option<Arc<dyn ModelFactory>>,
    artifact_source: Option<Arc<dyn ArtifactSource>>,
    artifact_blobs: Option<Arc<dyn ArtifactBlobs>>,
    workspace_blobs: Option<Arc<dyn BlobStore>>,
    secrets: Option<Arc<dyn SecretBox>>,
    /// 网关 grant 签发；默认 `None`（dev 进程内路径 / 测试）。
    grants: Option<Arc<dyn GrantIssuer>>,
    /// 三态：`FromEnv`（默认）/ 显式关闭 / 显式注入。
    sandbox: SandboxChoice,
    /// 桌面运行时：默认跟随沙箱来源（环境变量），测试可显式注入 / 关闭。
    desktop: DesktopChoice,
    /// 浏览器运行时：默认从 `ROOSTBOT_BROWSER_MCP_URL` 构造，测试可显式注入 / 关闭。
    browser: BrowserChoice,
    /// 浏览器 MCP 端点（默认从环境变量读；测试可显式注入）。
    browser_mcp: Option<Arc<BrowserMcpConfig>>,
    /// 浏览器出口（默认空审计、无代理；`apps/server` 注入已启动的代理）。
    browser_egress: Option<Arc<BrowserEgress>>,
    exec: Option<Arc<dyn ExecServer>>,
    command_jobs: Option<Arc<dyn CommandJobStore>>,
    ptc_runs: Option<Arc<dyn PtcRunStore>>,
    computer: Option<Arc<dyn ComputerStore>>,
    thread_meta: Option<Arc<dyn ThreadMetaStore>>,
    files_meta: Option<Arc<dyn WorkspaceFilesStore>>,
    chart_annotations: Option<Arc<dyn ChartAnnotationStore>>,
    subagent: Option<Arc<dyn SubAgentStore>>,
    insight: Option<Arc<dyn InsightStore>>,
    /// 三态：默认 disabled（no-op），server/worker 用 `with_telemetry` 注入。
    telemetry: roostbot_telemetry::Telemetry,
}

/// 沙箱 provider 的来源。
///
/// 三态的原因：`Option` 的 `None` 同时表示"没设置"与"显式关闭"，而这两件事
/// 在测试里必须能区分（一个要用环境变量，一个要断言 503）。
enum SandboxChoice {
    FromEnv,
    Disabled,
    Provider(Arc<dyn SandboxProvider>),
}

/// 桌面运行时的来源。
///
/// `FollowSandbox`：沙箱是环境变量构造的（生产）就按同一份 `sandbox:` 配置造桌面；
/// 沙箱是显式注入的（测试 / 单机）就**没有桌面**——测试要 501 就必须确定命中，
/// 不能碰运气看进程环境变量。
enum DesktopChoice {
    FollowSandbox,
    Disabled,
    Runtime(Arc<dyn DesktopRuntime>),
}

/// 浏览器运行时的来源。
///
/// `FromEnv`：配了 `ROOSTBOT_BROWSER_MCP_URL` 就构造真实现（生产）。
/// `Disabled`：显式声明没有浏览器——测试要确定命中 501，不能碰运气看进程环境。
enum BrowserChoice {
    FromEnv,
    Disabled,
    Runtime(Arc<dyn BrowserRuntime>),
}

impl AppStateBuilder {
    /// 显式注入准入预算（测试把上限压到 1 时用）。
    #[must_use]
    pub fn with_admission(mut self, admission: Admission) -> Self {
        self.admission = admission;
        self
    }

    #[must_use]
    pub fn with_thread_store(mut self, store: Arc<dyn ThreadStore>) -> Self {
        self.thread = Some(store);
        self
    }

    #[must_use]
    pub fn with_workspace_store(mut self, store: Arc<dyn WorkspaceStore>) -> Self {
        self.workspace = Some(store);
        self
    }

    #[must_use]
    pub fn with_artifact_store(mut self, store: Arc<dyn ArtifactStore>) -> Self {
        self.artifact = Some(store);
        self
    }

    #[must_use]
    pub fn with_mcp_store(mut self, store: Arc<dyn McpStore>) -> Self {
        self.mcp = Some(store);
        self
    }

    #[must_use]
    pub fn with_user_store(mut self, store: Arc<dyn UserStore>) -> Self {
        self.user = Some(store);
        self
    }

    /// 显式注入用户中心进阶存储（测试用内存实现）。
    #[must_use]
    pub fn with_user_center_store(mut self, store: Arc<dyn UserCenterStore>) -> Self {
        self.user_center = Some(store);
        self
    }

    /// 显式注入洞察存储（测试用内存实现）。
    #[must_use]
    pub fn with_insight_store(mut self, store: Arc<dyn InsightStore>) -> Self {
        self.insight = Some(store);
        self
    }

    #[must_use]
    pub fn with_approval_store(mut self, store: Arc<dyn ApprovalStore>) -> Self {
        self.approval = Some(store);
        self
    }

    #[must_use]
    pub fn with_market_store(mut self, store: Arc<dyn MarketStore>) -> Self {
        self.market = Some(store);
        self
    }

    /// 显式注入订单账本（测试用内存实现 / 隔离数据）。
    #[must_use]
    pub fn with_order_store(mut self, store: Arc<dyn OrderStore>) -> Self {
        self.order = Some(store);
        self
    }

    /// 显式注入原生行情 provider（测试用：注入假 HTTP 传输，离网跑面板接口）。
    #[must_use]
    pub fn with_market_provider(
        mut self,
        provider: Arc<dyn roostbot_market::MarketProvider>,
    ) -> Self {
        self.market_provider = Some(provider);
        self
    }

    /// 显式注入集成账号存储（测试隔离上游退避窗口时用）。
    #[must_use]
    pub fn with_integration_store<S>(mut self, store: Arc<S>) -> Self
    where
        S: IntegrationStore + 'static,
    {
        self.integrations = Some(store);
        self
    }

    /// 显式注入外部集成的部署配置。
    #[must_use]
    pub fn with_config_integrations(mut self, integrations: Arc<Integrations>) -> Self {
        self.config_integrations = Some(integrations);
        self
    }

    /// 显式注入档位缓存（测试用：零 TTL 验证过期后重新刷新 Console）。
    #[must_use]
    pub fn with_tier_cache(mut self, tiers: Arc<TierCache>) -> Self {
        self.tiers = Some(tiers);
        self
    }

    /// 显式注入 SEC 抓取实现（契约测试离网跑成功路径）。
    #[must_use]
    pub fn with_sec_fetcher(mut self, fetcher: Arc<dyn SecFetcher>) -> Self {
        self.sec_fetcher = Some(fetcher);
        self
    }

    /// 显式注入 GitHub 连接器（契约测试离网跑成功路径）。
    #[must_use]
    pub fn with_github_api(mut self, api: Arc<dyn roostbot_coding::GitHubApi>) -> Self {
        self.github_api = Some(api);
        self
    }

    /// 显式注入 GitHub App 授权（契约测试离网跑安装式授权路径）。
    #[must_use]
    pub fn with_github_app(mut self, app: Arc<roostbot_coding::GitHubAppAuth>) -> Self {
        self.github_app = Some(app);
        self
    }

    /// 显式关闭 GitHub App：不读环境变量。
    ///
    /// 测试要确定地断言 503 `github_app_unconfigured`，不能因为开发机恰好配了
    /// 有效的 App id / 私钥就走上真实 HTTP 传输。
    #[must_use]
    pub fn without_github_app(mut self) -> Self {
        self.github_app = None;
        self.github_app_disabled = true;
        self
    }

    /// 显式指定 git 上游（契约测试用本地裸仓库，离网跑 clone / push）。
    #[must_use]
    pub fn with_github_git_base(mut self, base: impl Into<String>) -> Self {
        self.github_git_base = Some(base.into());
        self
    }

    /// 显式注入记忆后端（测试用小容量夹具）。
    #[must_use]
    pub fn with_memory_store(mut self, store: Arc<dyn MemoryStore>) -> Self {
        self.memory = Some(store);
        self
    }

    /// 显式注入技能存储（测试用内存实现）。
    #[must_use]
    pub fn with_skill_store(mut self, store: Arc<dyn SkillStore>) -> Self {
        self.skills = Some(store);
        self
    }

    #[must_use]
    pub fn with_model_factory(mut self, model_factory: Arc<dyn ModelFactory>) -> Self {
        self.model_factory = Some(model_factory);
        self
    }

    #[must_use]
    pub fn with_catalog(mut self, catalog: Arc<ModelCatalog>) -> Self {
        self.catalog = Some(catalog);
        self
    }

    /// 显式注入内置 MCP 目录（测试隔离静态清单）。
    #[must_use]
    pub fn with_builtin_mcp_catalog(mut self, catalog: Arc<BuiltinMcpCatalog>) -> Self {
        self.builtin_mcp = Some(catalog);
        self
    }

    /// 显式注入 OAuth 部署配置（测试"已配置"分支）。
    #[must_use]
    pub fn with_mcp_oauth_config(mut self, config: Arc<McpOAuthConfig>) -> Self {
        self.mcp_oauth = Some(config);
        self.mcp_oauth_disabled = false;
        self
    }

    /// 显式关闭 OAuth（不读环境变量），让 `oauth/start` 稳定回 503。
    #[must_use]
    pub fn without_mcp_oauth(mut self) -> Self {
        self.mcp_oauth = None;
        self.mcp_oauth_disabled = true;
        self
    }

    /// 显式注入工具发现（测试用计数假实现，避免打网络）。
    #[must_use]
    pub fn with_mcp_discovery(mut self, discovery: Arc<dyn McpToolDiscovery>) -> Self {
        self.mcp_discovery = Some(discovery);
        self
    }

    /// 显式注入制品来源（测试用假实现）。
    #[must_use]
    pub fn with_artifact_source<S>(mut self, source: Arc<S>) -> Self
    where
        S: ArtifactSource + 'static,
    {
        self.artifact_source = Some(source);
        self
    }

    /// 显式注入快照落盘实现（测试用假实现）。
    #[must_use]
    pub fn with_artifact_blobs<B>(mut self, blobs: Arc<B>) -> Self
    where
        B: ArtifactBlobs + 'static,
    {
        self.artifact_blobs = Some(blobs);
        self
    }

    /// 显式注入工作区备份的 blob 存储（测试指向临时目录，或注入假实现）。
    #[must_use]
    pub fn with_workspace_blobs<B>(mut self, blobs: Arc<B>) -> Self
    where
        B: BlobStore + 'static,
    {
        self.workspace_blobs = Some(blobs);
        self
    }

    /// 显式注入密钥封装器（测试或换 KMS 实现时用）。
    #[must_use]
    pub fn with_secret_box(mut self, secrets: Arc<dyn SecretBox>) -> Self {
        self.secrets = Some(secrets);
        self
    }

    /// 注入网关签发入口（`apps/server` 按 `ROOSTBOT_GATEWAY_URL` 构造；
    /// 契约测试注入假实现）。
    #[must_use]
    pub fn with_grant_issuer(mut self, issuer: Arc<dyn GrantIssuer>) -> Self {
        self.grants = Some(issuer);
        self
    }

    /// 显式注入沙箱 provider（测试/自托管：不读环境变量）。
    #[must_use]
    pub fn with_sandbox(mut self, provider: Arc<dyn SandboxProvider>) -> Self {
        self.sandbox = SandboxChoice::Provider(provider);
        self
    }

    /// 显式关闭执行面：6 条 `sandbox/*` 接口返回 503，`run_command` 不注册。
    #[must_use]
    pub fn without_sandbox(mut self) -> Self {
        self.sandbox = SandboxChoice::Disabled;
        self
    }

    /// 显式注入桌面运行时（测试的假实现；生产默认按沙箱配置构造）。
    #[must_use]
    pub fn with_desktop_runtime(mut self, runtime: Arc<dyn DesktopRuntime>) -> Self {
        self.desktop = DesktopChoice::Runtime(runtime);
        self
    }

    /// 显式声明这个部署没有桌面能力（6 条桌面接口回 501）。
    #[must_use]
    pub fn without_desktop_runtime(mut self) -> Self {
        self.desktop = DesktopChoice::Disabled;
        self
    }

    /// 显式注入浏览器运行时（测试的假实现，或宿主自定义实现）。
    #[must_use]
    pub fn with_browser_runtime(mut self, runtime: Arc<dyn BrowserRuntime>) -> Self {
        self.browser = BrowserChoice::Runtime(runtime);
        self
    }

    /// 显式声明这个部署没有浏览器能力（3 条 `sandbox/browser-*` 回 501）。
    #[must_use]
    pub fn without_browser_runtime(mut self) -> Self {
        self.browser = BrowserChoice::Disabled;
        self
    }

    /// 显式注入浏览器 MCP 端点（测试 / 嵌入式构造；生产从环境变量读）。
    ///
    /// 只配端点**不会**自动挂运行时：运行时来源仍是 [`BrowserChoice::FromEnv`]
    /// （生产）或显式注入的假实现（测试）。
    #[must_use]
    pub fn with_browser_mcp_config(mut self, config: BrowserMcpConfig) -> Self {
        self.browser_mcp = Some(Arc::new(config));
        self
    }

    /// 注入浏览器出口（`apps/server` 起了代理就把同一份审计表交进来）。
    ///
    /// 不注入时是"没代理 + 空审计表"的本机直连形态：导航仍判策略，但页面自己
    /// 发起的请求拦不住（见 [`BrowserEgress`] 的模块文档）。
    #[must_use]
    pub fn with_browser_egress(mut self, egress: Arc<BrowserEgress>) -> Self {
        self.browser_egress = Some(egress);
        self
    }

    /// 显式注入执行器（测试的假 `ExecServer`，或 local 单机部署）。
    #[must_use]
    pub fn with_exec(mut self, exec: Arc<dyn ExecServer>) -> Self {
        self.exec = Some(exec);
        self
    }

    /// 显式注入交棒账本（测试用内存实现；生产由 `db` 自动构造）。
    #[must_use]
    pub fn with_command_jobs(mut self, jobs: Arc<dyn CommandJobStore>) -> Self {
        self.command_jobs = Some(jobs);
        self
    }

    /// 注入按配置构造好的帧总线（启动期由 `Runs::from_settings` 产生）。
    #[must_use]
    pub fn with_frames(mut self, frames: RunHub) -> Self {
        self.frames = Some(frames);
        self
    }

    /// 显式注入 PTC 运行账本（测试用内存实现；生产由 `db` 自动构造）。
    #[must_use]
    pub fn with_ptc_runs(mut self, runs: Arc<dyn PtcRunStore>) -> Self {
        self.ptc_runs = Some(runs);
        self
    }

    /// 显式注入电脑存储（测试用内存实现）。
    #[must_use]
    pub fn with_computer_store(mut self, store: Arc<dyn ComputerStore>) -> Self {
        self.computer = Some(store);
        self
    }
    /// 显式注入线程元数据存储（测试隔离反馈 / 唤醒等状态时用）。
    #[must_use]
    pub fn with_thread_meta_store(mut self, store: Arc<dyn ThreadMetaStore>) -> Self {
        self.thread_meta = Some(store);
        self
    }

    /// 显式注入沙箱 provider（测试用假实现；生产注入注册表）。
    #[must_use]
    pub fn with_sandbox_provider(mut self, sandbox: Arc<dyn SandboxProvider>) -> Self {
        self.sandbox = SandboxChoice::Provider(sandbox);
        self
    }

    /// 显式声明**这个部署没有执行面**（`ROOSTBOT_SANDBOX_PROVIDER=` 空白）。
    ///
    /// 与"没调用 `with_sandbox_provider`"等价，但意图写在调用点：不是漏配，是选择。
    #[must_use]
    pub fn without_sandbox_provider(mut self) -> Self {
        self.sandbox = SandboxChoice::Disabled;
        self
    }

    /// 显式注入工作区文件进阶元数据存储（测试用小夹具 / 隔离事件流）。
    #[must_use]
    pub fn with_files_meta_store(mut self, store: Arc<dyn WorkspaceFilesStore>) -> Self {
        self.files_meta = Some(store);
        self
    }

    /// 显式注入图表标注存储（测试隔离 / 跨工作区断言）。
    #[must_use]
    pub fn with_chart_annotation_store(mut self, store: Arc<dyn ChartAnnotationStore>) -> Self {
        self.chart_annotations = Some(store);
        self
    }

    /// 显式注入子代理登记表（测试隔离并发槽位时用）。
    #[must_use]
    pub fn with_subagent_store(mut self, store: Arc<dyn SubAgentStore>) -> Self {
        self.subagent = Some(store);
        self
    }

    /// 注入指标句柄（`apps/server` / `apps/worker` 在 `init` 之后调用）。
    ///
    /// 不调用 = no-op；测试不需要任何 collector。
    #[must_use]
    pub fn with_telemetry(mut self, telemetry: roostbot_telemetry::Telemetry) -> Self {
        self.telemetry = telemetry;
        self
    }

    /// 注入 Console 计费客户端（#231）。不调用 = 不做 release / 沙箱上报 / charge。
    #[must_use]
    pub fn with_billing_backend(
        mut self,
        billing: Arc<dyn roostbot_billing::BillingBackend>,
    ) -> Self {
        self.billing = Some(billing);
        self
    }

    #[must_use]
    pub fn build(self) -> AppState {
        // 制品来源与工作区文件同源：`ROOSTBOT_WORKSPACES_DIR` 优先（历史部署），
        // 否则 `<data_dir>/workspaces`——`AppState::workspace_root` 用后者。
        // 两处不一致时"从工作区路径发布"会读到另一个目录（批次 1b 的 2 条接口）。
        let artifact_root = std::env::var(crate::artifacts::WORKSPACES_DIR_ENV)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map_or_else(|| self.settings.data_dir.join("workspaces"), PathBuf::from);
        let mut stores = Stores::from_settings(&self.settings, self.db.as_ref());
        if let Some(store) = self.thread {
            stores.thread = store;
        }
        if let Some(store) = self.workspace {
            stores.workspace = store;
        }
        if let Some(store) = self.artifact {
            stores.artifact = store;
        }
        if let Some(store) = self.mcp {
            stores.mcp = store;
        }
        if let Some(store) = self.user {
            stores.user = store;
        }
        if let Some(store) = self.user_center {
            stores.user_center = store;
        }
        if let Some(store) = self.approval {
            stores.approval = store;
        }
        if let Some(store) = self.market {
            stores.market = store;
        }
        if let Some(store) = self.order {
            stores.order = store;
        }
        if let Some(store) = self.integrations {
            stores.integrations = store;
        }
        if let Some(store) = self.memory {
            stores.memory = store;
        }
        if let Some(store) = self.skills {
            stores.skills = store;
        }
        if let Some(store) = self.computer {
            stores.computers = store;
        }
        if let Some(store) = self.thread_meta {
            stores.thread_meta = store;
        }
        if let Some(store) = self.files_meta {
            stores.files_meta = store;
        }
        if let Some(store) = self.chart_annotations {
            stores.chart_annotations = store;
        }
        if let Some(store) = self.subagent {
            stores.subagent = store;
        }
        if let Some(store) = self.insight {
            stores.insight = store;
        }

        // 桌面跟随沙箱来源：生产（FromEnv）按同一份配置构造，测试注入的 provider
        // 不会偷偷读环境变量。判定要在 `self.sandbox` 被移走之前做。
        let sandbox_from_env = matches!(self.sandbox, SandboxChoice::FromEnv);
        let sandbox = match self.sandbox {
            SandboxChoice::Provider(provider) => Some(provider),
            SandboxChoice::Disabled => None,
            SandboxChoice::FromEnv => crate::sandbox::provider_from_env(),
        };
        let desktop = match self.desktop {
            DesktopChoice::Runtime(runtime) => Some(runtime),
            DesktopChoice::Disabled => None,
            DesktopChoice::FollowSandbox if sandbox_from_env => {
                roostbot_sandbox::desktop_runtime_from_env()
            }
            DesktopChoice::FollowSandbox => None,
        };
        // 交棒账本只在有数据库时存在（内存模式没有"另一个进程"来收命令）。
        let command_jobs = self.command_jobs.or_else(|| {
            self.db.as_ref().map(|pool| {
                Arc::new(crate::command_jobs::PgCommandJobStore::new(pool.clone()))
                    as Arc<dyn CommandJobStore>
            })
        });
        // PTC 运行账本与交棒账本同源：有数据库才有（全量输出要落库）。
        let ptc_runs = self.ptc_runs.or_else(|| {
            self.db.as_ref().map(|pool| {
                Arc::new(crate::ptc_runs::PgPtcRunStore::new(pool.clone())) as Arc<dyn PtcRunStore>
            })
        });

        // 默认封装器：非 dev 环境缺 `ROOSTBOT_VAULT_KEY` 时 fail closed，
        // 绝不悄悄退回 base64 占位实现（生产入口还会先给出可读的启动错误）。
        let env = self.settings.env;
        let secrets: Arc<dyn SecretBox> =
            self.secrets.unwrap_or_else(|| {
                Arc::new(V2SecretBox::from_env(env).unwrap_or_else(|err| {
                    panic!("初始化 vault 加密失败（{VAULT_KEY_ENV}）: {err}")
                }))
            });

        // 先算制品来源（它需要 stores.workspace 与 data_dir，不能放进结构体字面量
        // 之后——那时两样都已经被移走了）。
        let data_dir = self.settings.data_dir.clone();
        let blobs_root = data_dir.join("blobs");
        let artifact_source = self.artifact_source.unwrap_or_else(|| {
            // 显式配置了 `ROOSTBOT_WORKSPACES_DIR`（历史部署）就仍按
            // `<root>/<id>` 读；否则跟着 workspaces 表解析根目录，与
            // `AppState::workspace_root` 永远一致（P2.2 的目录名 / 按用户隔离）。
            if std::env::var(crate::artifacts::WORKSPACES_DIR_ENV)
                .is_ok_and(|value| !value.trim().is_empty())
            {
                Arc::new(DirWorkspaceSource::new(artifact_root))
            } else {
                Arc::new(crate::artifacts::StoreWorkspaceSource::new(
                    Arc::clone(&stores.workspace),
                    data_dir,
                ))
            }
        });

        let market_provider = self
            .market_provider
            .or_else(|| native_market_provider(self.settings.market_disabled));

        // 浏览器端点：显式注入优先；否则只有"按环境构造运行时"时才读
        // `ROOSTBOT_BROWSER_MCP_URL`（显式关掉浏览器 / 注入假实现时不该被进程
        // 环境意外打开）。非法端点在 `apps/server` 已经让启动失败；这里退化成
        // 能力关闭，测试与嵌入式构造不会 panic。
        let browser_mcp = self.browser_mcp.or_else(|| match self.browser {
            BrowserChoice::FromEnv => match crate::browser_mcp::browser_mcp_config_from_env() {
                Ok(config) => config.map(Arc::new),
                Err(err) => {
                    tracing::warn!(error = %err, "浏览器 MCP 端点非法；浏览器能力关闭");
                    None
                }
            },
            BrowserChoice::Disabled | BrowserChoice::Runtime(_) => None,
        });

        let mut state = AppState {
            settings: Arc::new(self.settings),
            db: self.db,
            admission: self.admission,
            runs: self.frames.unwrap_or_default(),
            cancels: Cancels::new(),
            stores,
            integrations: self
                .config_integrations
                .unwrap_or_else(|| Arc::new(Integrations::default())),
            billing: self.billing,
            tiers: self.tiers.unwrap_or_else(|| Arc::new(TierCache::new())),
            sec_fetcher: self
                .sec_fetcher
                .unwrap_or_else(|| Arc::new(HttpSecFetcher::new())),
            github_api: self
                .github_api
                .unwrap_or_else(|| Arc::new(roostbot_coding::HttpGitHubApi::from_env())),
            github_app: self.github_app.or_else(|| {
                if self.github_app_disabled {
                    return None;
                }
                match roostbot_coding::GitHubAppAuth::from_env() {
                    Ok(app) => app.map(Arc::new),
                    Err(err) => {
                        // 配置非法只关掉 app 模式，不拦启动：PAT / 只读连接器仍可用。
                        tracing::warn!(error = %err, "GitHub App 配置无效；app 安装入口关闭");
                        None
                    }
                }
            }),
            github_git_base: self
                .github_git_base
                .unwrap_or_else(roostbot_coding::git::GitWorkspace::from_env_base_url),
            market_provider,
            // 推送层由入口 / 测试在 `build()` 之后注入（连 Redis 是异步的）。
            market_stream: None,
            secrets,
            grants: self.grants,
            catalog: self.catalog.unwrap_or_else(|| Arc::new(load_catalog())),
            builtin_mcp: self
                .builtin_mcp
                .unwrap_or_else(|| Arc::new(BuiltinMcpCatalog::from_env())),
            mcp_oauth: self.mcp_oauth.or_else(|| {
                (!self.mcp_oauth_disabled)
                    .then(McpOAuthConfig::from_env)
                    .flatten()
                    .map(Arc::new)
            }),
            mcp_discovery: self
                .mcp_discovery
                .unwrap_or_else(|| Arc::new(HttpMcpDiscovery::new())),
            // 默认只认进程内的 `local` provider（测试与本地开发）；
            // 真实 provider 必须由装配根注入（`apps/assembly`），否则第一次构造即报错。
            model_factory: self
                .model_factory
                .unwrap_or_else(|| Arc::new(LocalOnlyModelFactory)),
            artifact_source,
            artifact_blobs: self
                .artifact_blobs
                .unwrap_or_else(|| Arc::new(DirArtifactBlobs::from_env())),
            workspace_blobs: self
                .workspace_blobs
                .unwrap_or_else(|| Arc::new(LocalBlobStore::new(blobs_root))),
            sandbox,
            desktop,
            browser: None,
            browser_lease: Arc::new(ControlLease::new()),
            browser_history: Arc::new(BrowserHistory::new()),
            browser_mcp: browser_mcp.clone(),
            browser_frames: None,
            browser_egress: self
                .browser_egress
                .unwrap_or_else(|| Arc::new(BrowserEgress::default())),
            browser_snapshots: Arc::new(crate::browser_snapshot::BrowserSnapshots::new()),
            exec: self.exec,
            command_jobs,
            ptc_runs,
            failed_models: Arc::new(Mutex::new(HashSet::new())),
            telemetry: self.telemetry,
            tool_packs: ToolPacks::default(),
        };
        // 浏览器运行时最后挂：先用 `browser: None` 的状态 clone 一份交给运行时的
        // 内层快照，再把运行时挂到外层。反过来会形成 `AppState → runtime → AppState`
        // 的 Arc 环，整份状态永远不释放（见 `SandboxBrowserRuntime` 的文档）。
        state.browser = match self.browser {
            BrowserChoice::Disabled => None,
            BrowserChoice::Runtime(runtime) => Some(runtime),
            BrowserChoice::FromEnv => browser_mcp.map(|config| {
                let inner = state.clone();
                Arc::new(SandboxBrowserRuntime::new(inner, config)) as Arc<dyn BrowserRuntime>
            }),
        };
        // 帧抓取入口跟着运行时走：没有运行时的部署没有帧可抓（WS / 截图回 501）。
        state.browser_frames = state
            .browser
            .clone()
            .map(|runtime| Arc::new(FrameSource::new(runtime, Arc::new(FrameCache::new()))));
        state
    }
}

/// 注册进来的工具 pack 集合。
///
/// 用 `OnceLock` 而不是构造参数：pack 的网关实现要拿到 `AppState`（代理层转发、
/// SEC 抓取都用它），所以只能**先建状态、再装 pack**。装配根按这个顺序调用即可。
#[derive(Debug, Clone, Default)]
pub struct ToolPacks(Arc<std::sync::OnceLock<Vec<Arc<dyn roostbot_agent::ToolPack>>>>);

impl ToolPacks {
    /// 注册（只允许一次；重复调用保留第一次的内容）。
    pub fn install(&self, packs: Vec<Arc<dyn roostbot_agent::ToolPack>>) {
        let _ = self.0.set(packs);
    }

    /// 本轮要询问的 pack。
    #[must_use]
    pub fn all(&self) -> &[Arc<dyn roostbot_agent::ToolPack>] {
        self.0.get().map_or(&[], Vec::as_slice)
    }
}

impl AppState {
    /// 安装工具 pack（装配根调用；重复调用是 no-op）。
    pub fn install_tool_packs(&self, packs: Vec<Arc<dyn roostbot_agent::ToolPack>>) {
        self.tool_packs.install(packs);
    }

    /// 已安装的工具 pack。
    #[must_use]
    pub fn tool_packs(&self) -> &[Arc<dyn roostbot_agent::ToolPack>] {
        self.tool_packs.all()
    }

    /// 用默认存储、目录、工厂构造（生产入口）。
    #[must_use]
    pub fn new(settings: Settings, db: Option<PgPool>) -> Self {
        Self::with_admission(settings, db, Admission::from_env())
    }

    /// 显式注入准入预算（测试把上限压到 1 时用）。
    #[must_use]
    pub fn with_admission(settings: Settings, db: Option<PgPool>, admission: Admission) -> Self {
        Self::builder(settings, db)
            .with_admission(admission)
            .build()
    }

    /// 兼容旧调用方（测试）：固定返回同一个模型，目录用默认加载结果。
    #[must_use]
    pub fn with_components(
        settings: Settings,
        db: Option<PgPool>,
        admission: Admission,
        store: Arc<dyn ThreadStore>,
        model: Arc<dyn Model>,
    ) -> Self {
        Self::builder(settings, db)
            .with_admission(admission)
            .with_thread_store(store)
            .with_model_factory(Arc::new(FixedModelFactory::new(model)))
            .build()
    }

    /// 兼容旧调用方：制品存储按默认规则构造。
    #[must_use]
    pub fn with_model_factory(
        settings: Settings,
        db: Option<PgPool>,
        admission: Admission,
        store: Arc<dyn ThreadStore>,
        catalog: Arc<ModelCatalog>,
        model_factory: Arc<dyn ModelFactory>,
    ) -> Self {
        Self::builder(settings, db)
            .with_admission(admission)
            .with_thread_store(store)
            .with_catalog(catalog)
            .with_model_factory(model_factory)
            .build()
    }

    /// 显式注入全部组件（测试用：内存存储 + 自定义目录 + 假工厂）。
    #[must_use]
    pub fn with_artifacts(
        settings: Settings,
        db: Option<PgPool>,
        admission: Admission,
        store: Arc<dyn ThreadStore>,
        artifacts: Arc<dyn ArtifactStore>,
        catalog: Arc<ModelCatalog>,
        model_factory: Arc<dyn ModelFactory>,
    ) -> Self {
        Self::builder(settings, db)
            .with_admission(admission)
            .with_thread_store(store)
            .with_artifact_store(artifacts)
            .with_catalog(catalog)
            .with_model_factory(model_factory)
            .build()
    }

    /// 构造器入口：字段自带默认值，只覆盖关心的那几个。
    #[must_use]
    pub fn builder(settings: Settings, db: Option<PgPool>) -> AppStateBuilder {
        AppStateBuilder {
            frames: None,
            settings,
            db,
            admission: Admission::from_env(),
            thread: None,
            workspace: None,
            artifact: None,
            mcp: None,
            user: None,
            user_center: None,
            approval: None,
            market: None,
            order: None,
            market_provider: None,
            grants: None,
            integrations: None,
            config_integrations: None,
            tiers: None,
            sec_fetcher: None,
            github_api: None,
            github_app: None,
            github_app_disabled: false,
            github_git_base: None,
            memory: None,
            skills: None,
            catalog: None,
            builtin_mcp: None,
            mcp_oauth: None,
            mcp_oauth_disabled: false,
            mcp_discovery: None,
            model_factory: None,
            artifact_source: None,
            artifact_blobs: None,
            workspace_blobs: None,
            secrets: None,
            subagent: None,
            insight: None,
            sandbox: SandboxChoice::FromEnv,
            desktop: DesktopChoice::FollowSandbox,
            browser: BrowserChoice::FromEnv,
            browser_mcp: None,
            browser_egress: None,
            billing: None,
            exec: None,
            command_jobs: None,
            ptc_runs: None,
            computer: None,
            thread_meta: None,
            files_meta: None,
            chart_annotations: None,
            telemetry: roostbot_telemetry::Telemetry::disabled(),
        }
    }

    /// 取执行面；没配置时给 503 `sandbox_not_ready`。
    ///
    /// 批次 10 与批次 11 的口径统一在这里：`sandbox: Option<..>` 表示"这个部署
    /// 没有执行面"，调用方要么显式处理 `None`，要么用这个访问器拿到 503。
    pub fn sandbox_provider(&self) -> Result<&Arc<dyn SandboxProvider>, crate::error::ApiError> {
        self.sandbox
            .as_ref()
            .ok_or_else(|| crate::error::ApiError::Structured {
                status: axum::http::StatusCode::SERVICE_UNAVAILABLE,
                message: "执行面未配置".to_owned(),
                detail: serde_json::json!({ "code": "sandbox_not_ready" }),
            })
    }

    /// 记下"这个模型构造失败"；列表接口据此标 `available: false`。
    pub fn mark_model_unavailable(&self, key: &str) {
        self.failed_models
            .lock()
            .expect("失败模型表锁未被毒化")
            .insert(key.to_owned());
    }

    #[must_use]
    pub fn is_model_unavailable(&self, key: &str) -> bool {
        self.failed_models
            .lock()
            .expect("失败模型表锁未被毒化")
            .contains(key)
    }

    /// 工作区根目录（控制面看到的路径）。
    ///
    /// **服务端决定**，不接受客户端传——让客户端决定根目录等于让它决定
    /// 要读写宿主机的哪个目录。
    ///
    /// - 新行：`<data_dir>/workspaces/<owner>/<dir_name>`。**按用户隔离**：目录名
    ///   只在同一用户内唯一（`Research` 与 `research` 已经是冲突），不同用户的
    ///   同名工作区不能共用一个目录，否则一个用户的文件会出现在另一个用户的
    ///   工作区里。
    /// - 旧行（`dir_name` 为空或等于 id，`0034_workspace_dir_name.sql` 的回填）：
    ///   `<data_dir>/workspaces/<id>`，路径**不变**。
    ///
    /// `dir_name` 是工作区名字的规范化拼写（[`crate::workspace_names`]）。
    #[must_use]
    pub fn workspace_root(&self, workspace: &roostbot_protocol::Workspace) -> PathBuf {
        self.workspace_root_parts(workspace.id, &workspace.owner_id, &workspace.dir_name)
    }

    /// [`Self::workspace_root`] 的零件版：给"还没有 Workspace 对象"的调用点用。
    #[must_use]
    pub fn workspace_root_parts(
        &self,
        workspace_id: WorkspaceId,
        owner_id: &str,
        dir_name: &str,
    ) -> PathBuf {
        workspace_root_in(&self.settings.data_dir, workspace_id, owner_id, dir_name)
    }

    /// 按 id 取工作区根目录（读不到时按旧布局处理）。
    ///
    /// 给只有 `workspace_id` 的调用面用（沙箱 / MCP overlay / vault）：它们的
    /// 主键是工作区 id，路径却需要 owner + 目录名。**不缓存**：改名会换目录名，
    /// 缓存会让旧路径活过一次请求。
    pub async fn workspace_root_for_id(&self, workspace_id: WorkspaceId) -> PathBuf {
        match self.stores.workspace.get(workspace_id).await {
            Ok(Some(workspace)) => self.workspace_root(&workspace),
            Ok(None) => self.workspace_root_parts(workspace_id, "", ""),
            Err(err) => {
                tracing::warn!(%workspace_id, error = %err, "读工作区失败，路径按 id 处理");
                self.workspace_root_parts(workspace_id, "", "")
            }
        }
    }

    /// 按 id 取工作区的目录名（读不到时返回空串 = 按 id 处理）。
    pub async fn workspace_dir_name(&self, workspace_id: WorkspaceId) -> String {
        match self.stores.workspace.get(workspace_id).await {
            Ok(Some(workspace)) => workspace.dir_name,
            Ok(None) => String::new(),
            Err(err) => {
                tracing::warn!(%workspace_id, error = %err, "读工作区失败，路径按 id 处理");
                String::new()
            }
        }
    }

    /// 分片上传的临时片根目录：`<data_dir>/uploads/<upload_id>/`。
    ///
    /// 与工作区目录分开：未完成的上传**不是**工作区文件，取消时整目录删掉即可，
    /// 不会污染用户的文件浏览视图（`GET /files` 看不到 `.parts`）。
    #[must_use]
    pub fn uploads_root(&self) -> PathBuf {
        self.settings.data_dir.join("uploads")
    }

    pub fn db(&self) -> Result<&PgPool, crate::ApiError> {
        self.db
            .as_ref()
            .ok_or_else(|| crate::ApiError::ServiceUnavailable("数据库未配置".to_owned()))
    }
}

/// 工作区根目录的**唯一**计算式（`AppState` 与制品来源共用）。
///
/// - 旧布局（`dir_name` 为空或等于 id）：`<data_dir>/workspaces/<id>`；
/// - 新布局：`<data_dir>/workspaces/<owner>/<dir_name>`（按用户隔离）。
#[must_use]
pub fn workspace_root_in(
    data_dir: &std::path::Path,
    workspace_id: WorkspaceId,
    owner_id: &str,
    dir_name: &str,
) -> PathBuf {
    let legacy = dir_name.is_empty() || dir_name == workspace_id.to_string();
    if legacy {
        return data_dir.join("workspaces").join(workspace_id.to_string());
    }
    data_dir
        .join("workspaces")
        .join(owner_component(owner_id))
        .join(dir_name)
}

/// 用户目录成分：安全字符原样 + 短哈希。
///
/// 哈希保证"两个不同的 owner 不会在替换非法字符后撞到同一个目录"（否则就是
/// 跨用户读写）；用户 id 来自 token 的 subject，不能假设它只含安全字符。
fn owner_component(owner_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let safe: String = owner_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '-'
            }
        })
        .collect();
    let safe = safe.trim_matches('.').trim_matches('-');
    let safe = if safe.is_empty() { "user" } else { safe };
    let digest = Sha256::digest(owner_id.as_bytes());
    let hex = digest
        .iter()
        .take(8)
        .fold(String::with_capacity(16), |mut out, byte| {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
            out
        });
    format!("{safe}-{hex}")
}

/// 加载清单。**不因为文件缺失而启动失败**：开发模式回退到进程内 echo，
/// 保证 `cargo run` 零配置能发消息；生产环境应始终部署 `models.json`。
///
/// issue #187 之后**入口不再走这里**：`apps/server` 用
/// [`ModelCatalog::load_strict`]，坏清单（例如 `fallbacks` 指向不存在的 key）
/// 直接启动失败。这个宽松版本只服务 `AppState::build()`（测试装配 / 零配置开发），
/// 以及"没有清单也应该能发消息"的本地体验。
fn load_catalog() -> ModelCatalog {
    match ModelCatalog::load_strict() {
        Ok(catalog) => catalog,
        Err(err) => {
            tracing::error!(
                error = %err,
                "模型清单加载失败；回退到进程内 echo 模型（仅限开发 / 测试装配）"
            );
            ModelCatalog::dev_echo()
        }
    }
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("env", &self.settings.env.as_str())
            .field("db", &self.db.is_some())
            .field("max_inflight", &self.admission.limit())
            .field("active_runs", &self.runs.len())
            .field("models", &self.catalog.is_empty())
            .field("builtin_mcp", &self.builtin_mcp.servers().len())
            .field("browser", &self.browser.is_some())
            .field("browser_mcp", &self.browser_mcp.is_some())
            .field("mcp_oauth", &self.mcp_oauth.is_some())
            .field("sandbox", &self.sandbox.as_ref().map(|p| p.kind()))
            .field("desktop", &self.desktop.is_some())
            .field("command_jobs", &self.command_jobs.is_some())
            .field("ptc_runs", &self.ptc_runs.is_some())
            .field("telemetry", &self.telemetry.enabled())
            .finish_non_exhaustive()
    }
}

/// 进程内共享的原生行情 provider（默认是东财 + 腾讯 / 新浪的源链）。
///
/// 共享的原因：reqwest 连接池只建一次，报价缓存 / 熔断状态也能跨请求复用；
/// provider 的构造不触网（只在 `ROOSTBOT_MARKET_SOURCES` 非法时启动报错），
/// 所以任何 `AppState`（包括单测）都可以安全地拿到它。
/// `ROOSTBOT_MARKET_DISABLED=1` 时返回 `None`，能力位回到"只有上游可用"。
fn native_market_provider(disabled: bool) -> Option<Arc<dyn roostbot_market::MarketProvider>> {
    if disabled {
        return None;
    }
    static PROVIDER: OnceLock<Arc<dyn roostbot_market::MarketProvider>> = OnceLock::new();
    Some(
        PROVIDER
            .get_or_init(|| {
                // 东财链是兜底；US quote/daily 优先走 ginlix / FMP（有 key 时）。
                let native: Arc<dyn roostbot_market::MarketProvider> =
                    Arc::new(roostbot_market::SourceChain::from_env());
                Arc::new(roostbot_market::routing::RoutedMarketProvider::from_env(
                    native,
                ))
            })
            .clone(),
    )
}
