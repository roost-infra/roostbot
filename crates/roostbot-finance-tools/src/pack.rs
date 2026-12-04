//! 金融 pack 的**注册实现**：让控制面不必认识本 crate。
//!
//! 控制面（`roostbot-api`）每轮只做一件事：遍历注册进来的 [`ToolPack`]，
//! 让它们往 `ToolSink` 里塞工具。它不需要知道行情工具从哪来、SEC 工具怎么鉴权。
//!
//! 装配在 `apps/*`：那里构造本 pack（注入真正的行情 / SEC 网关实现），
//! 再把它注册进控制面。

use std::sync::Arc;

use roostbot_agent::{ToolBuildCtx, ToolPack, ToolSink};

use crate::SecGateway;
use crate::sec::sec_tools;
use crate::{MarketGateway, market_tools};

/// 本 pack 在 bot 设置里的名字。
pub const PACK_ID: &str = "finance";

/// 金融 pack：行情 + SEC 两族工具。
///
/// 两个网关都是 `Option`：`None` = 这个部署没有配置该上游，对应那族工具**一个都不注册**
/// （注册一个必然失败的工具只会让模型反复重试）。
#[derive(Debug)]
pub struct FinanceToolPack {
    market: Option<Arc<dyn MarketGateway>>,
    sec: Option<Arc<dyn SecGateway>>,
}

impl FinanceToolPack {
    /// 两族都不可用（部署没配上游）。
    #[must_use]
    pub fn unavailable() -> Self {
        Self {
            market: None,
            sec: None,
        }
    }

    /// 注入行情网关。
    #[must_use]
    pub fn with_market(mut self, gateway: Arc<dyn MarketGateway>) -> Self {
        self.market = Some(gateway);
        self
    }

    /// 注入 SEC 网关。
    #[must_use]
    pub fn with_sec(mut self, gateway: Arc<dyn SecGateway>) -> Self {
        self.sec = Some(gateway);
        self
    }
}

impl ToolPack for FinanceToolPack {
    fn id(&self) -> &'static str {
        PACK_ID
    }

    fn contribute(&self, ctx: &ToolBuildCtx<'_>, sink: &mut dyn ToolSink) {
        // bot 没启用金融 pack（或它已被禁用）时一个都不注册。
        if !ctx.has_pack(PACK_ID) {
            return;
        }
        if let Some(gateway) = &self.market {
            for tool in market_tools(Arc::clone(gateway)) {
                sink.register(tool);
            }
        }
        if let Some(gateway) = &self.sec {
            for tool in sec_tools(Arc::clone(gateway)) {
                sink.register(tool);
            }
        }
    }
}
