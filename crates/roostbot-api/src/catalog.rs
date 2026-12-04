//! 模型目录：实现已移到 `roostbot-models`，这里保留 API 内的导入路径。

pub use roostbot_models::catalog::*;

// 生产工厂已搬到装配根（`apps/assembly`）：它要 providers 的构造器，
// 放在控制面就成了 C → D 违规。
