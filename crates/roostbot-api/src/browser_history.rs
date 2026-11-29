//! 浏览器导航历史（issue #84 方案 A）。
//!
//! Playwright MCP 0.0.86 只有 `browser_navigate(url)`，没有 back/forward/reload
//! 动作。方案 A 在**控制面**维护一个按工作区的导航栈：back/forward 时把目标
//! URL 交给 `browser_navigate`，reload 重新导航当前 URL。
//!
//! # 已知边界（必须如实对外说明）
//!
//! - 历史只记录**控制面发起且成功**的导航（`open` / WS 的 `navigate`）。页面里
//!   点的链接、JS `history.pushState`、重定向都不会进来；因此栈是近似的，不是
//!   浏览器的真实 session history。
//! - back/forward 到边界是 **no-op**（`done:true`）：与浏览器按钮在栈顶/栈底
//!   不可用一致，不伪造一次导航。
//! - reload 用 `browser_navigate(当前 URL)` 实现：**表单状态不保留**。HTTP 响应
//!   会带 `form_state:"reset"`（增量字段，前端当前忽略；前端契约见 #110）。
//!   如果这个工作区没有记录过当前 URL（例如浏览器是别的路径打开的），reload
//!   无法知道地址，会返回 `done:false, reason:"failed"`，不瞎猜。
//!
//! 历史存在进程内存：重启后清零；工作区数量有界（每工作区最多
//! [`MAX_ENTRIES`] 条），不做持久化（它不是 run 的事实，只是 UI 的近似栈）。

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use roostbot_core::WorkspaceId;

use crate::browser_input::PageAction;

/// 每个工作区最多保留多少条导航记录。
pub const MAX_ENTRIES: usize = 50;

/// 一个工作区的导航栈。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct NavHistory {
    entries: Vec<String>,
    /// 当前页在 `entries` 里的下标；`None` = 还没有记录。
    index: Option<usize>,
}

impl NavHistory {
    /// 记录一次成功导航：截断 forward 分支，再 push；重复当前 URL 不重复入栈。
    pub fn record(&mut self, url: &str) {
        if self.current() == Some(url) {
            return;
        }
        if let Some(index) = self.index {
            self.entries.truncate(index + 1);
        }
        self.entries.push(url.to_owned());
        if self.entries.len() > MAX_ENTRIES {
            self.entries.remove(0);
        }
        self.index = Some(self.entries.len() - 1);
    }

    /// 当前页 URL。
    #[must_use]
    pub fn current(&self) -> Option<&str> {
        let index = self.index?;
        self.entries.get(index).map(String::as_str)
    }

    /// back 的目标（不改变 index；导航成功后再 [`Self::commit`]）。
    #[must_use]
    pub fn back_target(&self) -> Option<&str> {
        let index = self.index?;
        index
            .checked_sub(1)
            .and_then(|prev| self.entries.get(prev))
            .map(String::as_str)
    }

    /// forward 的目标。
    #[must_use]
    pub fn forward_target(&self) -> Option<&str> {
        let index = self.index?;
        self.entries.get(index + 1).map(String::as_str)
    }

    /// 导航成功后移动当前页。
    pub fn commit(&mut self, action: PageAction) {
        match action {
            PageAction::Back => {
                if let Some(index) = self.index
                    && index > 0
                {
                    self.index = Some(index - 1);
                }
            }
            PageAction::Forward => {
                if let Some(index) = self.index
                    && index + 1 < self.entries.len()
                {
                    self.index = Some(index + 1);
                }
            }
            PageAction::Reload | PageAction::Open => {}
        }
    }

    /// 这个工作区的历史（测试/诊断用）。
    #[must_use]
    pub fn entries(&self) -> &[String] {
        &self.entries
    }
}

static HISTORY: LazyLock<Mutex<HashMap<WorkspaceId, NavHistory>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn with_history<T>(workspace_id: WorkspaceId, f: impl FnOnce(&mut NavHistory) -> T) -> T {
    let mut histories = HISTORY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f(histories.entry(workspace_id).or_default())
}

/// 记录一次成功导航。
pub fn record(workspace_id: WorkspaceId, url: &str) {
    with_history(workspace_id, |history| history.record(url));
}

/// back/forward/reload 的目标 URL。`Open` 返回 `None`（由调用方带 url）。
#[must_use]
pub fn target(workspace_id: WorkspaceId, action: PageAction) -> Option<String> {
    with_history(workspace_id, |history| match action {
        PageAction::Back => history.back_target().map(str::to_owned),
        PageAction::Forward => history.forward_target().map(str::to_owned),
        PageAction::Reload => history.current().map(str::to_owned),
        PageAction::Open => None,
    })
}

/// 导航成功后推进栈（reload/open 不移动）。
pub fn commit(workspace_id: WorkspaceId, action: PageAction) {
    with_history(workspace_id, |history| history.commit(action));
}

/// 丢弃一个工作区的历史（测试用）。
pub fn clear(workspace_id: WorkspaceId) {
    if let Ok(mut histories) = HISTORY.lock() {
        histories.remove(&workspace_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> WorkspaceId {
        WorkspaceId::now()
    }

    #[test]
    fn record_back_forward_and_truncation() {
        let mut history = NavHistory::default();
        history.record("https://a.example/");
        history.record("https://b.example/");
        history.record("https://c.example/");
        assert_eq!(history.current(), Some("https://c.example/"));
        assert_eq!(history.back_target(), Some("https://b.example/"));
        history.commit(PageAction::Back);
        assert_eq!(history.current(), Some("https://b.example/"));
        assert_eq!(history.back_target(), Some("https://a.example/"));
        assert_eq!(history.forward_target(), Some("https://c.example/"));
        history.commit(PageAction::Forward);
        assert_eq!(history.current(), Some("https://c.example/"));
        assert_eq!(history.forward_target(), None);

        // 在中间打开新页：forward 分支被截断。
        history.commit(PageAction::Back);
        history.record("https://d.example/");
        assert_eq!(
            history.entries(),
            [
                "https://a.example/",
                "https://b.example/",
                "https://d.example/"
            ]
        );
        assert_eq!(history.forward_target(), None);
    }

    #[test]
    fn boundaries_are_no_ops_and_reload_keeps_index() {
        let mut history = NavHistory::default();
        assert_eq!(history.back_target(), None);
        assert_eq!(history.current(), None);
        history.record("https://a.example/");
        assert_eq!(history.back_target(), None, "栈底 back 是 no-op");
        history.commit(PageAction::Back);
        assert_eq!(history.current(), Some("https://a.example/"));
        assert_eq!(history.forward_target(), None);

        // reload 目标 = 当前 URL；commit 不动 index。
        let reload = crate::browser_history::target(workspace(), PageAction::Reload);
        assert_eq!(reload, None, "全局 store 里这个工作区还没有历史");

        history.commit(PageAction::Reload);
        assert_eq!(history.current(), Some("https://a.example/"));
    }

    #[test]
    fn duplicate_url_is_not_pushed_twice() {
        let mut history = NavHistory::default();
        history.record("https://a.example/");
        history.record("https://a.example/");
        assert_eq!(history.entries(), ["https://a.example/"]);
    }

    #[test]
    fn history_is_bounded() {
        let mut history = NavHistory::default();
        for index in 0..(MAX_ENTRIES + 10) {
            history.record(&format!("https://example.com/{index}"));
        }
        assert_eq!(history.entries().len(), MAX_ENTRIES);
        assert_eq!(
            history.current(),
            Some(format!("https://example.com/{}", MAX_ENTRIES + 9).as_str())
        );
    }

    #[test]
    fn global_store_is_per_workspace() {
        let first = workspace();
        let second = workspace();
        clear(first);
        clear(second);
        record(first, "https://a.example/");
        assert_eq!(
            target(first, PageAction::Reload).as_deref(),
            Some("https://a.example/")
        );
        assert_eq!(target(second, PageAction::Reload), None);
        clear(first);
        assert_eq!(target(first, PageAction::Reload), None);
    }
}
