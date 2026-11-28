//! 推送层的错误。

/// 推送层错误。
///
/// 调用方（`roostbot-api`）只关心"能不能用"：Redis 连不上、上游失败、快照
/// 解析不了都会让一次操作失败，但**不会**把 HTTP 行情读接口拖下水——轮询
/// 路径照常工作，这就是降级边界。
#[derive(Debug, thiserror::Error)]
pub enum StreamError {
    /// 开关没开 / 没有行情 provider：这个部署没有实时推送。
    #[error("行情推送不可用: {0}")]
    Unavailable(String),
    /// Redis 命令失败（连接断开、超时、脚本错误）。
    #[error("Redis 错误: {0}")]
    Redis(#[from] redis::RedisError),
    /// 行情上游失败（源链熔断 / 解析失败）。
    #[error("行情上游错误: {0}")]
    Market(#[from] roostbot_market::MarketError),
    /// 上游返回了无法识别的形状。
    #[error("行情推送响应解析失败: {0}")]
    Parse(String),
    /// 环境变量取值非法：启动期直接报错，不静默用默认值。
    #[error("行情推送配置非法: {0}")]
    Config(String),
}
