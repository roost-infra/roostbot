//! `roostbot-gateway` 的库面：路由、状态、grant 签发。
//!
//! 二进制只有 `main.rs`（配置 → 存储 → 监听）；契约测试直接 `router(state)`，
//! 不绑端口。

pub mod error;
pub mod grants;
pub mod routes;
pub mod state;
