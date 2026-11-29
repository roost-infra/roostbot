//! 读触发加载的持久化端（issue #92 / #63 S2）。
//!
//! `roostbot-agent::SkillsReadMiddleware` 只做"识别哪次 read 命中了技能入口 + 按
//! 本回合清单过滤 + 去重"，不知道线程、也不知道存储。这个模块补上落点：
//! 把名字**合并**进线程设置（`ThreadSettings.skills_loaded`，见
//! [`roostbot_store::ThreadStore::add_skills_loaded`]）。
//!
//! 失败只记日志，不拦回合：加载状态是增强，一次存储抖动不该把成功的工具结果
//! 变成回合错误；下一回合的清单里最多"这次没标已加载"，不影响正文已经进了上下文。

use std::sync::Arc;

use async_trait::async_trait;
use roostbot_agent::SkillLoadedRecorder;
use roostbot_core::ThreadId;
use roostbot_store::ThreadStore;

/// 把"某个技能已加载"合并进线程设置。
#[derive(Debug)]
pub(crate) struct ApiSkillRecorder {
    store: Arc<dyn ThreadStore>,
    thread_id: ThreadId,
}

impl ApiSkillRecorder {
    pub(crate) fn new(store: Arc<dyn ThreadStore>, thread_id: ThreadId) -> Self {
        Self { store, thread_id }
    }
}

#[async_trait]
impl SkillLoadedRecorder for ApiSkillRecorder {
    async fn record_loaded(&self, name: &str) {
        // 名字已经由中间件归一化（小写、且在清单里）；存储层做并集去重，
        // 重复读不会写第二条。
        if let Err(err) = self
            .store
            .add_skills_loaded(self.thread_id, &[name.to_owned()])
            .await
        {
            tracing::warn!(
                thread_id = %self.thread_id,
                skill = name,
                error = %err,
                "记录已加载技能失败（不拦回合）"
            );
        }
    }
}
