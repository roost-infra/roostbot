//! 导航历史：控制面为每个浏览器（工作区）记一份 **URL 栈**。
//!
//! 设计见 `docs/design/browser.md` §10。Playwright MCP 0.0.86 没有稳定的
//! `browser_navigate_back` / `browser_navigate_forward` 动作，所以 `back` /
//! `forward` 由控制面自己算目标地址，再走同一个 `browser_navigate`：
//!
//! ```text
//! open a ─▶ [a]            index 0
//! open b ─▶ [a, b]         index 1
//! open c ─▶ [a, b, c]      index 2
//! back   ─▶ navigate b     index 1
//! back   ─▶ navigate a     index 0   （再 back 是边界）
//! open d ─▶ [a, d]         index 1   （浅/前向分支被截断）
//! forward──▶ 边界（index 已在末尾）
//! reload ─▶ navigate 当前项（表单状态不保留）
//! ```
//!
//! # 约定
//!
//! 1. **只有成功的导航才写历史**：运行时拒绝 / 页面打不开时游标不动；下一次
//!    `back` 仍指向同一个目标。
//! 2. **`open` 同一地址不重复入栈**：连续打开当前页不制造"后退一步还是同一页"
//!    的死点（刷新请用 `reload`）。
//! 3. **边界 / 空历史是显式错误**：调用方据此回 409（`browser_no_history` /
//!    `browser_history_boundary`），不静默什么都不做。
//! 4. **有界**：每个工作区最多 [`MAX_HISTORY_ENTRIES`] 条；超出时丢最旧的一条并
//!    左移游标。表是进程内 `Mutex`；与 `ControlLease` 一样不跨副本（同一时刻的
//!    浏览器只在一个沙箱里）。
//! 5. **并发**：`begin` 只**读出**目标，成功后由 [`BrowserHistory::commit`] 在
//!    游标仍是当时那一格时才移动。两条请求交错时，慢的一条不会把游标拽回去。
//!
//! # 已知限制
//!
//! 历史是**控制面**的导航日志：前端地址栏、`back` / `forward` / `reload` 都经过
//! 这里，但 agent 直接用 MCP `browser__browser_navigate` 的导航不经过控制面。
//! 那部分历史（以及从页面里点链接造成的跳转）不会出现在栈里——这是"只记我们
//! 发起的导航"的诚实边界，写进文档，不假装是浏览器的完整 session history。

use std::collections::HashMap;
use std::sync::Mutex;

use roostbot_core::WorkspaceId;
use serde::Serialize;

/// 每个工作区保留的历史条数上限（防御性内存上限）。
///
/// 浏览器的真实历史可以很长，但控制面只需要"回到刚才那几页"；64 条足够覆盖
/// 一次会话里的来回，且每条只是一个 URL 字符串。
pub const MAX_HISTORY_ENTRIES: usize = 64;

/// 三个历史动作（`open` 不是历史动作，它**写入**历史）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryAction {
    /// 回到上一条。
    Back,
    /// 回到下一条（先前 back 之后又 open 会清空前向分支）。
    Forward,
    /// 重新导航当前项。
    Reload,
}

impl HistoryAction {
    /// 稳定的字符串形式（日志 / 错误体 / 测试断言）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Back => "back",
            Self::Forward => "forward",
            Self::Reload => "reload",
        }
    }
}

/// 历史动作做不了时的稳定分类（路由映射 409）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HistoryError {
    /// 控制面还没有这个浏览器的任何导航记录（`back` / `forward` / `reload` 都没有目标）。
    #[error("没有导航历史")]
    Empty,
    /// 已经在历史的开头（`back`）或末尾（`forward`）。
    #[error("已经在导航历史的边界")]
    Boundary,
}

impl HistoryError {
    /// 稳定的机器可读码（`detail.code`）。
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Empty => "browser_no_history",
            Self::Boundary => "browser_history_boundary",
        }
    }

    /// 给用户看的一句话（按动作区分：边界只对 back / forward 有意义）。
    #[must_use]
    pub const fn message(self, action: HistoryAction) -> &'static str {
        match (self, action) {
            (Self::Empty, _) => "控制面还没有这个浏览器的导航历史；先用 open 打开一个地址",
            (Self::Boundary, HistoryAction::Back) => "已经在导航历史的开头，不能再后退",
            (Self::Boundary, HistoryAction::Forward) => "已经在导航历史的末尾，不能再前进",
            // reload 不会到边界：空历史已经由 Empty 回答。
            (Self::Boundary, HistoryAction::Reload) => "当前没有可刷新的页面",
        }
    }
}

/// 前端 / 错误体看到的历史快照。
///
/// 序列化后字段是 **snake_case**（与路由的其余 JSON 一致）：前端
/// `BrowserHistoryState` 按 camelCase 读，转换在 `sandbox.ts` 做。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HistoryState {
    /// 当前项下标；空历史为 0。
    pub index: usize,
    /// 条目数；0 表示没有任何记录。
    pub length: usize,
    /// 当前项 URL；空历史为 `null`。
    pub url: Option<String>,
    /// 是否还能 `back`（`index > 0`）。
    pub can_go_back: bool,
    /// 是否还能 `forward`（`index + 1 < length`）。
    pub can_go_forward: bool,
}

impl Default for HistoryState {
    fn default() -> Self {
        Self {
            index: 0,
            length: 0,
            url: None,
            can_go_back: false,
            can_go_forward: false,
        }
    }
}

/// 一次历史动作的目标；`begin` 读出，导航成功后才由 [`BrowserHistory::commit`] 游标移动。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavigationTarget {
    /// 要导航到的地址（已经过出口校验，取自历史）。
    pub url: String,
    /// `begin` 时的当前下标：`commit` 只在游标还是它时才移动。
    from_index: usize,
    /// 成功后要落在的下标（`reload` 与 `from_index` 相同）。
    to_index: usize,
}

impl NavigationTarget {
    /// 目标下标（测试 / 日志用）。
    #[must_use]
    pub const fn to_index(&self) -> usize {
        self.to_index
    }
}

/// 一个工作区的历史栈。
#[derive(Debug, Default)]
struct History {
    urls: Vec<String>,
    index: usize,
}

impl History {
    fn state(&self) -> HistoryState {
        HistoryState {
            index: self.index,
            length: self.urls.len(),
            url: self.urls.get(self.index).cloned(),
            can_go_back: self.index > 0,
            can_go_forward: self.index + 1 < self.urls.len(),
        }
    }

    fn record_open(&mut self, url: &str) {
        let Some(current) = self.urls.get(self.index) else {
            // 空历史：第一条就是当前页。
            self.urls.push(url.to_owned());
            self.index = 0;
            return;
        };
        if current == url {
            // 打开当前页不新增条目：否则 back 会退到同一个 URL，像没反应。
            return;
        }
        // 新导航截断前向分支（标准浏览器语义）。
        self.urls.truncate(self.index + 1);
        self.urls.push(url.to_owned());
        if self.urls.len() > MAX_HISTORY_ENTRIES {
            // 丢最旧的一条，游标跟着左移；满栈时游标必在末尾，所以不会越界。
            self.urls.remove(0);
        }
        self.index = self.urls.len() - 1;
    }

    fn begin(&self, action: HistoryAction) -> Result<NavigationTarget, HistoryError> {
        if self.urls.is_empty() {
            return Err(HistoryError::Empty);
        }
        match action {
            HistoryAction::Back => {
                if self.index == 0 {
                    return Err(HistoryError::Boundary);
                }
                Ok(NavigationTarget {
                    url: self.urls[self.index - 1].clone(),
                    from_index: self.index,
                    to_index: self.index - 1,
                })
            }
            HistoryAction::Forward => {
                if self.index + 1 >= self.urls.len() {
                    return Err(HistoryError::Boundary);
                }
                Ok(NavigationTarget {
                    url: self.urls[self.index + 1].clone(),
                    from_index: self.index,
                    to_index: self.index + 1,
                })
            }
            HistoryAction::Reload => Ok(NavigationTarget {
                url: self.urls[self.index].clone(),
                from_index: self.index,
                to_index: self.index,
            }),
        }
    }

    fn commit(&mut self, target: &NavigationTarget) {
        // 只在自己当时那一格还成立时移动：并发的 open / 另一个 step 改变过游标时，
        // 这次的历史推进已经过时，保持现状（页面已经被导航过，但游标不倒退）。
        if self.index == target.from_index && target.to_index < self.urls.len() {
            self.index = target.to_index;
        }
    }
}

/// 进程内的导航历史表：工作区 → URL 栈。
#[derive(Debug, Default)]
pub struct BrowserHistory {
    entries: Mutex<HashMap<WorkspaceId, History>>,
}

impl BrowserHistory {
    /// 空表。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 只读快照（路由响应 / 错误体）。
    #[must_use]
    pub fn state(&self, workspace_id: WorkspaceId) -> HistoryState {
        self.entries
            .lock()
            .expect("导航历史锁未被毒化")
            .get(&workspace_id)
            .map_or_else(HistoryState::default, History::state)
    }

    /// `open` 成功之后记一笔。同一 URL 不重复入栈（见模块文档约定 2）。
    pub fn record_open(&self, workspace_id: WorkspaceId, url: &str) {
        self.entries
            .lock()
            .expect("导航历史锁未被毒化")
            .entry(workspace_id)
            .or_default()
            .record_open(url);
    }

    /// 读出 `back` / `forward` / `reload` 的目标；空历史 / 边界返回稳定错误。
    ///
    /// # Errors
    ///
    /// 没有历史 → [`HistoryError::Empty`]；`back` 在开头 / `forward` 在末尾 →
    /// [`HistoryError::Boundary`]。
    pub fn begin(
        &self,
        workspace_id: WorkspaceId,
        action: HistoryAction,
    ) -> Result<NavigationTarget, HistoryError> {
        let entries = self.entries.lock().expect("导航历史锁未被毒化");
        entries
            .get(&workspace_id)
            .map_or(Err(HistoryError::Empty), |history| history.begin(action))
    }

    /// 目标导航成功之后推进游标；过时的 `target`（游标已被改动）不生效。
    pub fn commit(&self, workspace_id: WorkspaceId, target: &NavigationTarget) {
        let mut entries = self.entries.lock().expect("导航历史锁未被毒化");
        if let Some(history) = entries.get_mut(&workspace_id) {
            history.commit(target);
        }
    }

    /// 清掉一个工作区的历史（浏览器被显式关闭 / 测试用）。
    pub fn clear(&self, workspace_id: WorkspaceId) {
        self.entries
            .lock()
            .expect("导航历史锁未被毒化")
            .remove(&workspace_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace() -> WorkspaceId {
        WorkspaceId::now()
    }

    fn open(history: &BrowserHistory, workspace: WorkspaceId, url: &str) {
        history.record_open(workspace, url);
    }

    /// 三次 open 之后 back / forward 按栈走，且每次到的是正确的地址。
    #[test]
    fn back_and_forward_follow_the_open_order() {
        let history = BrowserHistory::new();
        let workspace = workspace();
        open(&history, workspace, "https://a.example/");
        open(&history, workspace, "https://b.example/");
        open(&history, workspace, "https://c.example/");
        assert_eq!(
            history.state(workspace),
            HistoryState {
                index: 2,
                length: 3,
                url: Some("https://c.example/".to_owned()),
                can_go_back: true,
                can_go_forward: false,
            }
        );

        let back = history.begin(workspace, HistoryAction::Back).expect("后退");
        assert_eq!(back.url, "https://b.example/");
        assert_eq!(back.to_index(), 1);
        // 目标确认之前游标不动。
        assert_eq!(history.state(workspace).index, 2);
        history.commit(workspace, &back);
        assert_eq!(history.state(workspace).index, 1);
        assert_eq!(
            history.state(workspace).url.as_deref(),
            Some("https://b.example/")
        );

        let forward = history
            .begin(workspace, HistoryAction::Forward)
            .expect("前进");
        assert_eq!(forward.url, "https://c.example/");
        history.commit(workspace, &forward);
        assert_eq!(history.state(workspace).index, 2);
    }

    /// back 之后 open 新地址：前向分支被截断（标准浏览器语义）。
    #[test]
    fn an_open_after_back_drops_the_forward_branch() {
        let history = BrowserHistory::new();
        let workspace = workspace();
        for url in [
            "https://a.example/",
            "https://b.example/",
            "https://c.example/",
        ] {
            open(&history, workspace, url);
        }
        let back = history.begin(workspace, HistoryAction::Back).expect("后退");
        history.commit(workspace, &back);
        open(&history, workspace, "https://d.example/");
        let state = history.state(workspace);
        assert_eq!(state.length, 3);
        assert_eq!(state.index, 2);
        assert_eq!(state.url.as_deref(), Some("https://d.example/"));
        assert!(!state.can_go_forward);
        // 再 back 回到 b（不是 c）。
        let back = history.begin(workspace, HistoryAction::Back).expect("后退");
        assert_eq!(back.url, "https://b.example/");
    }

    /// reload 读当前项，且不移动游标。
    #[test]
    fn reload_reads_the_current_page_and_keeps_the_cursor() {
        let history = BrowserHistory::new();
        let workspace = workspace();
        open(&history, workspace, "https://a.example/");
        open(&history, workspace, "https://b.example/");
        let reload = history.begin(workspace, HistoryAction::Reload).expect("刷新");
        assert_eq!(reload.url, "https://b.example/");
        assert_eq!(reload.to_index(), 1);
        history.commit(workspace, &reload);
        assert_eq!(history.state(workspace).index, 1);
        assert_eq!(history.state(workspace).length, 2);
    }

    /// 空历史与边界是显式错误，不是"什么都不做"。
    #[test]
    fn empty_and_boundaries_are_explicit_errors() {
        let history = BrowserHistory::new();
        let workspace = workspace();
        for action in [
            HistoryAction::Back,
            HistoryAction::Forward,
            HistoryAction::Reload,
        ] {
            assert_eq!(
                history.begin(workspace, action),
                Err(HistoryError::Empty),
                "{action:?}"
            );
        }
        assert_eq!(HistoryError::Empty.code(), "browser_no_history");
        assert_eq!(HistoryError::Boundary.code(), "browser_history_boundary");

        open(&history, workspace, "https://a.example/");
        assert_eq!(
            history.begin(workspace, HistoryAction::Back),
            Err(HistoryError::Boundary)
        );
        assert_eq!(
            history.begin(workspace, HistoryAction::Forward),
            Err(HistoryError::Boundary)
        );
        // reload 在唯一一页上仍然可以。
        assert_eq!(
            history
                .begin(workspace, HistoryAction::Reload)
                .expect("刷新")
                .url,
            "https://a.example/"
        );
    }

    /// 连续 open 同一地址不制造重复条目。
    #[test]
    fn opening_the_same_page_again_does_not_stack() {
        let history = BrowserHistory::new();
        let workspace = workspace();
        open(&history, workspace, "https://a.example/");
        open(&history, workspace, "https://a.example/");
        let state = history.state(workspace);
        assert_eq!(state.length, 1);
        assert_eq!(state.index, 0);
        assert!(!state.can_go_back);
    }

    /// 历史有上限；丢最旧的一条后游标仍在末尾，back 仍可用。
    #[test]
    fn history_is_capped_and_keeps_the_cursor_valid() {
        let history = BrowserHistory::new();
        let workspace = workspace();
        for index in 0..(MAX_HISTORY_ENTRIES + 5) {
            open(&history, workspace, &format!("https://example.com/{index}"));
        }
        let state = history.state(workspace);
        assert_eq!(state.length, MAX_HISTORY_ENTRIES);
        assert_eq!(state.index, MAX_HISTORY_ENTRIES - 1);
        assert_eq!(
            state.url.as_deref(),
            Some(format!("https://example.com/{}", MAX_HISTORY_ENTRIES + 4).as_str())
        );
        // 最旧的那条已经丢了：一路 back 到底也不会到 0 号。
        let mut actions = 0;
        while history.begin(workspace, HistoryAction::Back).is_ok() {
            let target = history.begin(workspace, HistoryAction::Back).expect("后退");
            history.commit(workspace, &target);
            actions += 1;
            assert!(actions < MAX_HISTORY_ENTRIES + 1);
        }
        assert_eq!(actions, MAX_HISTORY_ENTRIES - 1);
        assert_eq!(
            history.state(workspace).url.as_deref(),
            Some("https://example.com/5")
        );
    }

    /// 工作区之间互不影响。
    #[test]
    fn workspaces_have_separate_histories() {
        let history = BrowserHistory::new();
        let alice = workspace();
        let bob = workspace();
        open(&history, alice, "https://a.example/");
        assert_eq!(history.state(bob), HistoryState::default());
        assert_eq!(
            history.begin(bob, HistoryAction::Back),
            Err(HistoryError::Empty)
        );
        history.clear(alice);
        assert_eq!(history.state(alice), HistoryState::default());
    }

    /// 过时的 commit（游标已经被别的动作移走）不生效，游标不倒退。
    #[test]
    fn a_stale_commit_does_not_move_the_cursor() {
        let history = BrowserHistory::new();
        let workspace = workspace();
        for url in [
            "https://a.example/",
            "https://b.example/",
            "https://c.example/",
        ] {
            open(&history, workspace, url);
        }
        let back = history.begin(workspace, HistoryAction::Back).expect("后退");
        // 模拟并发的另一次 back 先 commit 了。
        let other = history.begin(workspace, HistoryAction::Back).expect("后退");
        history.commit(workspace, &other);
        assert_eq!(history.state(workspace).index, 1);
        history.commit(workspace, &back);
        assert_eq!(history.state(workspace).index, 1, "过时的目标不该把游标拽回去");
    }
}
