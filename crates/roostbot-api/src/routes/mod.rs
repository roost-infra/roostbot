//! 路由模块表：每个模块自己拥有并注册路由。
//!
//! 新模块只需要：
//! 1. 新建 `routes/<module>.rs`，暴露 `pub const ROUTES: &[Route]` 与 `module()`；
//! 2. 在 [`modules`] 里加一行。
//!
//! `contract::declared()`（`--dump-routes`）与 [`crate::router::router`] 都只从
//! 这张表展开，**不存在第二份路由清单**——否则接口实现与契约校验会漂移。

pub mod approvals;
pub mod artifacts;
pub mod auth_aliases;
pub mod automations;
pub mod billing;
pub mod bots;
pub mod browser;
pub mod browser_stream;
pub mod calendar;
pub mod chart_annotations;
pub mod computers;
pub mod connected_apps;
pub mod content_desk;
pub mod dm;
pub mod features;
pub mod files;
pub mod health;
pub mod insights;
pub mod keys;
pub mod knowledge;
pub mod market;
pub mod market_data;
// 技术指标（ADR 0019 §6）：`/market-data/indicators/{symbol}`，日线复用
// `market_data` 的取数链路，指标算法在 `roostbot-market::indicators`。
pub mod market_indicators;
// A 股看板聚合（ADR 0019 / #157）：`/market-data/ashare/{breadth,rank,sectors,volume-surge}`。
pub mod market_ashare;
// 行情实时推送（WS）：兴趣集合 + poller + 首帧/增量（见
// docs/design/market-streaming.md）；未启用时 503 `market_ws_unavailable`。
pub mod market_ws;
pub mod marketplace;
pub mod mcp;
pub mod mcp_oauth;
pub mod mcp_vault;
pub mod memo;
pub mod memory;
pub mod models;
pub mod news;
pub mod oauth;
pub mod orders;
pub mod page_plugins;
pub mod plugins;
pub mod providers;
pub mod ptc;
pub mod public;
pub mod research;
pub mod reviews;
pub mod rooms;
pub mod sandbox;
pub mod sec_proxy;
pub mod share_links;
pub mod skills;
pub mod subagent_tasks;
pub mod subagents;
pub mod thread_lifecycle;
pub mod threads;
pub mod user_center;
pub mod users;
pub mod wechat;
pub mod workspace_moves;
pub mod workspace_ops;
pub mod workspace_tool_surface;
pub mod workspaces;

use axum::http::Method;
use axum::routing::MethodRouter;

use crate::state::AppState;

/// 一条路由：方法 + 路径 + 构造 `MethodRouter` 的闭包。
///
/// 用 `fn` 指针而不是 `MethodRouter` 值，是为了让各模块的表是 `const`，
/// 也方便同一路径的多个方法在组装时合并。
pub struct Route {
    pub method: Method,
    pub path: &'static str,
    pub make: fn() -> MethodRouter<AppState>,
}

/// 构造一条路由（`const` 上下文可用）。
pub const fn route(
    method: Method,
    path: &'static str,
    make: fn() -> MethodRouter<AppState>,
) -> Route {
    Route { method, path, make }
}

/// 一个模块拥有的路由集合。
#[derive(Clone, Copy)]
pub struct Module {
    routes: &'static [Route],
}

impl Module {
    #[must_use]
    pub const fn new(routes: &'static [Route]) -> Self {
        Self { routes }
    }

    #[must_use]
    pub const fn routes(self) -> &'static [Route] {
        self.routes
    }
}

/// 全部模块，**顺序即路由顺序**（`--dump-routes` 逐字节依赖它）。
///
/// 新增模块只在这里加一行。
#[must_use]
pub fn modules() -> Vec<Module> {
    vec![
        health::module(),
        models::module(),
        // P0.2：dsalpha 调的 `/api/auth/*` 别名（模型权益 / 邀请码 / 连接应用）。
        auth_aliases::module(),
        workspaces::module(),
        // issue #193（ADR 0032）：工作区级工具面配置（工具/MCP 启停 + 暴露模式）。
        workspace_tool_surface::module(),
        // P2.2 阶段 2：工作区跨电脑迁移（POST/GET /move、POST /move/cancel）。
        workspace_moves::module(),
        files::module(),
        users::module(),
        // 批次 2b：用户中心进阶（持仓 / 自选股 / 事件流 / 头像 / 偏好重置）。
        user_center::module(),
        threads::module(),
        // 批次 3.5：线程生命周期（CRUD / interrupt / 反馈 / 唤醒 / liveness）。
        thread_lifecycle::module(),
        approvals::module(),
        artifacts::module(),
        reviews::module(),
        // 订单尝试账本（只读，issue #201）。
        orders::module(),
        // SEC 文档代理（白名单 + 安全响应头，issue #201）。
        sec_proxy::module(),
        mcp::module(),
        // MCP 第三方 OAuth 的 5 条（start-pending / upload / callback /
        // refresh-schemas / disconnect）。
        mcp_oauth::module(),
        automations::module(),
        mcp_vault::module(),
        market_data::module(),
        // 技术指标：`/market-data/indicators/{symbol}`（比行情接口多一层"算出来的线"）。
        market_indicators::module(),
        // A 股看板聚合：全市场涨跌分布 / 排行 / 板块 / 放量榜。
        market_ashare::module(),
        // 行情实时推送：`/ws/v1/market-data/{market}` + `status`。
        // `{market}` 与 `status` 是同一前缀下的兄弟路由（静态段优先）。
        market_ws::module(),
        market::module(),
        news::module(),
        // 财报研究：转发行情上游的同名路径（未配置 → 503，上游 4xx 透传）。
        research::module(),
        // 每日市场洞察（#202）：today / generate / detail，幂等键在数据库。
        insights::module(),
        bots::module(),
        rooms::module(),
        dm::module(),
        // 批次 8b：记忆（挂载点）与技能，memo/knowledge 是它们的文件面。
        memory::module(),
        memo::module(),
        knowledge::module(),
        skills::module(),
        // 批次 9a：分享链接（写面）+ 匿名公开面 + 只读集成。
        share_links::module(),
        public::module(),
        features::module(),
        providers::module(),
        subagents::module(),
        // 子代理任务面板：/threads/{id}/tasks/{task_id}/{status,history,messages,cancel}。
        subagent_tasks::module(),
        keys::module(),
        // 批次 10：沙箱控制面（start / stop / stats / packages / preview）。
        sandbox::module(),
        // PTC 控制面回连（一次性 token）：远端沙箱的 RPC 入口，见 docs/contracts/ptc.md §7。
        ptc::module(),
        // 浏览器批次 2：3 条 sandbox/browser-*（观看 / 接管 / 导航）。
        browser::module(),
        // 浏览器批次 3：WS 帧流 + 截图兜底（共享帧缓存、输入回传、出口审计）。
        browser_stream::module(),
        // 批次 12a：外部账号集成。
        wechat::module(),
        oauth::module(),
        connected_apps::module(),
        calendar::module(),
        // 批次 12b：插件 / 市场 / 页面插件 / 内容台 / 计费转发。
        plugins::module(),
        marketplace::module(),
        page_plugins::module(),
        content_desk::module(),
        billing::module(),
        // 批次 11：电脑（机器）与 SSH 自带机；桌面入口在模块内统一 501。
        computers::module(),
        // 批次 1b：工作区管理（复制 / 刷新 / 变更流 / 文件授权）。
        workspace_ops::module(),
        // 图表标注列表（agent 画的标注，前端 MarketView 同步）。
        chart_annotations::module(),
    ]
}

/// 按模块顺序展开的全部路由。
pub fn all_routes() -> impl Iterator<Item = &'static Route> {
    modules().into_iter().flat_map(Module::routes)
}
