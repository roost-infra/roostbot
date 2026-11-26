//! 工具协议。
//!
//! 两种工具共用一套接口：
//! - **本地工具**：直接在服务端执行（memory 读写、行情查询…）；
//! - **沙箱工具**：把调用转成沙箱里的一次执行（PTC 模式），实现细节在 provider 层。

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// 工具对模型暴露的签名。`parameters` 是 JSON Schema。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

impl ToolSpec {
    /// 用 `schemars` 从参数类型生成 schema。
    #[must_use]
    pub fn from_schema<T: schemars::JsonSchema>(
        name: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        let schema = schemars::schema_for!(T);
        Self {
            name: name.into(),
            description: description.into(),
            parameters: serde_json::to_value(schema).unwrap_or(serde_json::Value::Null),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    /// 回给模型的文本（会被截断/逐出策略处理，由中间件负责）。
    pub content: String,
    /// 给前端展示的简短预览。
    pub preview: String,
    /// 工具想顺带发出的内部事件（计划更新、制品产出…）。
    ///
    /// 引擎会在 `ToolCallFinished` 之前按顺序发出。工具自己拿不到 sink，
    /// 所以走"返回值捎带"这条路，而不是给工具注入事件通道。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<crate::event::AgentEvent>,
}

impl ToolOutput {
    #[must_use]
    pub fn text(content: impl Into<String>) -> Self {
        let content = content.into();
        let preview = content.chars().take(200).collect();
        Self {
            content,
            preview,
            events: Vec::new(),
        }
    }

    /// 捎带一个事件（例如计划更新）。
    #[must_use]
    pub fn with_event(mut self, event: crate::event::AgentEvent) -> Self {
        self.events.push(event);
        self
    }
}

#[derive(Debug, Error)]
pub enum ToolError {
    #[error("参数无效: {0}")]
    InvalidArgs(String),
    #[error("工具执行失败: {0}")]
    Failed(String),
    #[error("工具被拒绝: {0}")]
    Refused(String),
    #[error("超时")]
    Timeout,
}

/// 调用上下文：工具可能需要知道自己在哪个线程/回合里。
#[derive(Debug, Clone)]
pub struct ToolCtx {
    pub thread_id: roostbot_core::ThreadId,
    pub run_id: roostbot_core::RunId,
    pub call_id: String,
}

#[async_trait]
pub trait Tool: Send + Sync + std::fmt::Debug {
    fn spec(&self) -> ToolSpec;

    /// 能否与其他工具调用**并发**执行。
    ///
    /// 默认 `true`：大多数工具是只读的（读文件、查行情、搜索），并发没有副作用。
    /// 有共享可变状态、或要求"同回合按调用顺序执行"的工具必须返回 `false`——
    /// 引擎会把它放进写锁，既串行、又与并发批互斥。
    fn supports_parallel(&self) -> bool {
        true
    }

    async fn call(&self, ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError>;
}

/// 按名字索引的工具集合。
#[derive(Debug, Default, Clone)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.spec().name;
        self.tools.insert(name, tool);
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    #[must_use]
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|t| t.spec()).collect()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
    struct EchoArgs {
        /// 要回显的文本
        text: String,
    }

    #[derive(Debug)]
    struct Echo;

    #[async_trait]
    impl Tool for Echo {
        fn spec(&self) -> ToolSpec {
            ToolSpec::from_schema::<EchoArgs>("echo", "回显文本")
        }

        async fn call(
            &self,
            _ctx: &ToolCtx,
            args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            let parsed: EchoArgs =
                serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
            Ok(ToolOutput::text(parsed.text))
        }
    }

    #[test]
    fn registry_indexes_by_spec_name() {
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(Echo));
        assert_eq!(registry.len(), 1);
        let spec = &registry.specs()[0];
        assert_eq!(spec.name, "echo");
        assert!(spec.parameters.get("properties").is_some());
    }
}
