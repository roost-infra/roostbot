//! 金融 pack 的路由模块表。

use crate::routes::Module;

pub mod market;
pub mod market_ashare;
pub mod market_data;
pub mod market_indicators;
pub mod market_ws;

/// 顺序与原 `market_data / market_indicators / market_ashare / market_ws / market` 一致。
#[must_use]
pub fn modules() -> Vec<Module> {
    vec![
        market_data::module(),
        market_indicators::module(),
        market_ashare::module(),
        market_ws::module(),
        market::module(),
    ]
}
