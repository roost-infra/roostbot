//! 核心 pack：除金融领域外的全部路由。
//!
//! 阶段 0 只做归属，不搬实现；`packs::modules()` 按原顺序把 core 与 finance 拼回去，
//! 保证 `--dump-routes` 逐字节不变。

use crate::routes::Module;

/// 金融 pack 之前的核心路由（顺序即 `routes::modules` 的原始顺序）。
#[must_use]
pub fn modules_before_finance() -> Vec<Module> {
    vec![
        crate::routes::health::module(),
        crate::routes::models::module(),
        // P0.2：dsalpha 调的 `/api/auth/*` 别名（模型权益 / 邀请码 / 连接应用）。
        crate::routes::auth_aliases::module(),
        crate::routes::workspaces::module(),
        // issue #193（ADR 0032）：工作区级工具面配置（工具/MCP 启停 + 暴露模式）。
        crate::routes::workspace_tool_surface::module(),
        // P2.2 阶段 2：工作区跨电脑迁移（POST/GET /move、POST /move/cancel）。
        crate::routes::workspace_moves::module(),
        crate::routes::files::module(),
        crate::routes::users::module(),
        // 批次 2b：用户中心进阶（持仓 / 自选股 / 事件流 / 头像 / 偏好重置）。
        crate::routes::user_center::module(),
        crate::routes::threads::module(),
        // 批次 3.5：线程生命周期（CRUD / interrupt / 反馈 / 唤醒 / liveness）。
        crate::routes::thread_lifecycle::module(),
        crate::routes::approvals::module(),
        crate::routes::artifacts::module(),
        crate::routes::reviews::module(),
        // issue #333：workspace 多仓库发现 + 当前 changes/status/worktree diff。
        crate::routes::git::module(),
        // 订单尝试账本（只读，issue #201）。
        crate::routes::orders::module(),
        // SEC 文档代理（白名单 + 安全响应头，issue #201）。
        crate::routes::sec_proxy::module(),
        crate::routes::mcp::module(),
        // MCP 第三方 OAuth 的 5 条（start-pending / upload / callback /
        // refresh-schemas / disconnect）。
        crate::routes::mcp_oauth::module(),
        crate::routes::automations::module(),
        // Workflow（#180）：定义 CRUD + run 账本 + SSE。
        crate::routes::workflows::module(),
        crate::routes::mcp_vault::module(),
    ]
}

/// 金融 pack 之后的核心路由。
#[must_use]
pub fn modules_after_finance() -> Vec<Module> {
    vec![
        crate::routes::news::module(),
        // 财报研究：转发行情上游的同名路径（未配置 → 503，上游 4xx 透传）。
        crate::routes::research::module(),
        // 每日市场洞察（#202）：today / generate / detail，幂等键在数据库。
        crate::routes::insights::module(),
        crate::routes::bots::module(),
        crate::routes::rooms::module(),
        crate::routes::dm::module(),
        // 批次 8b：记忆（挂载点）与技能，memo/knowledge 是它们的文件面。
        crate::routes::memory::module(),
        crate::routes::memo::module(),
        crate::routes::knowledge::module(),
        crate::routes::skills::module(),
        // 批次 9a：分享链接（写面）+ 匿名公开面 + 只读集成。
        crate::routes::share_links::module(),
        crate::routes::public::module(),
        crate::routes::features::module(),
        crate::routes::providers::module(),
        crate::routes::subagents::module(),
        // 子代理任务面板：/threads/{id}/tasks/{task_id}/{status,history,messages,cancel}。
        crate::routes::subagent_tasks::module(),
        crate::routes::keys::module(),
        // 批次 10：沙箱控制面（start / stop / stats / packages / preview）。
        crate::routes::sandbox::module(),
        // PTC 控制面回连（一次性 token）：远端沙箱的 RPC 入口，见 docs/contracts/ptc.md §7。
        crate::routes::ptc::module(),
        // 浏览器批次 2：3 条 sandbox/browser-*（观看 / 接管 / 导航）。
        crate::routes::browser::module(),
        // 浏览器批次 3：WS 帧流 + 截图兜底（共享帧缓存、输入回传、出口审计）。
        crate::routes::browser_stream::module(),
        // 批次 12a：外部账号集成。
        crate::routes::wechat::module(),
        crate::routes::oauth::module(),
        crate::routes::connected_apps::module(),
        crate::routes::calendar::module(),
        // 批次 12b：插件 / 市场 / 页面插件 / 内容台 / 计费转发。
        crate::routes::plugins::module(),
        crate::routes::marketplace::module(),
        crate::routes::page_plugins::module(),
        crate::routes::content_desk::module(),
        crate::routes::billing::module(),
        // 批次 11：电脑（机器）与 SSH 自带机；桌面入口在模块内统一 501。
        crate::routes::computers::module(),
        // 批次 1b：工作区管理（复制 / 刷新 / 变更流 / 文件授权）。
        crate::routes::workspace_ops::module(),
        // 图表标注列表（agent 画的标注，前端 MarketView 同步）。
        crate::routes::chart_annotations::module(),
        // Coding（issue #181）：GitHub 连接 + PR 列表 / diff / review 评论 / task。
        crate::routes::coding::module(),
    ]
}
