//! 工具面契约：**这个 pack 到底注册了哪些工具**。
//!
//! # 为什么需要它
//!
//! 仓库里"路由"有护栏（`contract/implemented-routes.json` + `--dump-routes` diff），
//! 但**工具面一直没有**。而 pack 化（把工具从控制面搬进领域包）正好是最容易悄悄
//! 改变工具面的改动：漏注册一个工具、或注册了一个本该按能力门禁关掉的工具，
//! 都不会让任何测试变红——除了模型行为悄悄变了。
//!
//! 所以这里把"给定网关能力，本 pack 贡献的工具名集合"钉成快照。
//! 快照变了必须显式改这个文件，评审时一眼能看到工具面动了。
//!
//! 与路由护栏同构：
//! - 路由：`cargo run -p roostbot-server -- --dump-routes` vs `contract/implemented-routes.json`
//! - 工具：`ToolPack::contribute` 到一个记录用的 sink vs 本文下方的常量

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use roostbot_agent::{Capabilities, Tool, ToolBuildCtx, ToolPack, ToolSink};
    use roostbot_ports::market::{MarketGateway, MarketGatewayError, MarketReply, MarketRequest};
    use roostbot_ports::sec::{SecGateway, SecGatewayError};
    use serde_json::Value;

    use crate::pack::{FinanceToolPack, PACK_ID};

    /// 只记名字的 sink：工具面契约只关心"注册了哪些名字"。
    #[derive(Default)]
    struct NameSink(Vec<String>);

    impl ToolSink for NameSink {
        fn register(&mut self, tool: Arc<dyn Tool>) {
            self.0.push(tool.spec().name);
        }
    }

    #[derive(Debug)]
    struct NullMarket;

    #[async_trait]
    impl MarketGateway for NullMarket {
        async fn fetch(&self, _request: MarketRequest) -> Result<MarketReply, MarketGatewayError> {
            Err(MarketGatewayError::Unconfigured)
        }
    }

    #[derive(Debug)]
    struct NullSec;

    #[async_trait]
    impl SecGateway for NullSec {
        async fn fetch_json(&self, _url: &str) -> Result<Value, SecGatewayError> {
            Err(SecGatewayError::Unavailable {
                message: "contract test".to_owned(),
            })
        }

        async fn fetch_text(&self, _url: &str) -> Result<String, SecGatewayError> {
            Err(SecGatewayError::Unavailable {
                message: "contract test".to_owned(),
            })
        }
    }

    fn names(pack: &FinanceToolPack, enabled_packs: &[String]) -> BTreeSet<String> {
        let enabled = Mutex::new(enabled_packs.to_vec());
        let enabled = enabled.into_inner().unwrap();
        let ctx = ToolBuildCtx {
            user_id: "u-contract",
            workspace_id: None,
            workspace_root: std::path::Path::new("."),
            enabled_packs: &enabled,
            capabilities: Capabilities::default(),
        };
        let mut sink = NameSink::default();
        pack.contribute(&ctx, &mut sink);
        sink.0.into_iter().collect()
    }

    /// **工具面快照**：改这里等于改模型能看到的工具，必须是有意的。
    ///
    /// 两个网关注入后的完整集合（`MARKET_TOOL_NAMES` + SEC）。
    fn full_expected() -> BTreeSet<String> {
        let mut set: BTreeSet<String> = crate::MARKET_TOOL_NAMES
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        set.insert("get_sec_filing".to_owned());
        set
    }

    #[test]
    fn both_gateways_register_the_declared_surface() {
        let pack = FinanceToolPack::unavailable()
            .with_market(Arc::new(NullMarket))
            .with_sec(Arc::new(NullSec));
        assert_eq!(names(&pack, &[]), full_expected());
    }

    #[test]
    fn no_gateway_registers_nothing() {
        // 部署没配上游：一个工具都不该出现（注册必然失败的工具会让模型反复重试）。
        assert!(names(&FinanceToolPack::unavailable(), &[]).is_empty());
    }

    #[test]
    fn capability_gating_is_per_family() {
        // 只有 SEC：行情那一族必须整体缺席，而不是注册一半。
        let pack = FinanceToolPack::unavailable().with_sec(Arc::new(NullSec));
        let got = names(&pack, &[]);
        assert_eq!(got, BTreeSet::from(["get_sec_filing".to_owned()]));

        let pack = FinanceToolPack::unavailable().with_market(Arc::new(NullMarket));
        let got = names(&pack, &[]);
        assert!(
            got.iter().all(|n| n != "get_sec_filing"),
            "只有行情时不该有 SEC 工具：{got:?}"
        );
    }

    #[test]
    fn pack_id_matches_the_setting_name() {
        // bot 设置里用的是这个名字；改名等于改配置格式。
        assert_eq!(FinanceToolPack::unavailable().id(), PACK_ID);
        assert_eq!(PACK_ID, "finance");
    }

    #[test]
    fn disabled_by_bot_setting_registers_nothing() {
        // enabled_packs 里没有本 pack：一个都不注册。
        let pack = FinanceToolPack::unavailable()
            .with_market(Arc::new(NullMarket))
            .with_sec(Arc::new(NullSec));
        assert!(names(&pack, &["coding".to_owned()]).is_empty());
    }
}
