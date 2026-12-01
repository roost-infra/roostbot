/**
 * 我们后端（roostbot）的路径常量。
 *
 * 前端其余部分一律不许出现 `/api/v1/...` 字面量——要新增端点，先加到这里。
 * 这样后端改路径时只改一个文件。
 */

/** 与 `vite.config.js` 的 proxy 对齐；生产走同源。 */
export const API_BASE: string = import.meta.env.VITE_API_BASE_URL ?? '';

export const paths = {
  /** GET：线程列表；POST：建线程（201 + `Content-Location: /api/v1/threads/{id}`）。 */
  threads: () => '/api/v1/threads',
  /** GET：历史（items 分页，游标是线程内 seq）。 */
  thread: (threadId: string) => `/api/v1/threads/${threadId}`,
  /** POST：发消息；202 + `Content-Location: /api/v1/runs/{run_id}`。 */
  messages: (threadId: string) => `/api/v1/threads/${threadId}/messages`,
  /** GET：某次 run 的帧（SSE，`?after=` 或 `Last-Event-ID` 续传）。 */
  events: (threadId: string) => `/api/v1/threads/${threadId}/events`,
  /** POST：重跑线程最新一个失败 run 的那次对话；202 + `Content-Location: /api/v1/runs/{id}`。 */
  retry: (threadId: string) => `/api/v1/threads/${threadId}/retry`,
  /** POST：打断当前回合。 */
  interrupt: (threadId: string, turnId: string) =>
    `/api/v1/threads/${threadId}/turns/${turnId}/interrupt`,
  /** GET：回合终态与用量（含缓存命中率）。 */
  run: (runId: string) => `/api/v1/runs/${runId}`,
  /** POST：回合内追加消息（steer / queue / interrupt）。 */
  inbox: (threadId: string) => `/api/v1/threads/${threadId}/inbox`,
  /** POST：审批作答（approve / approve_always / deny）；202 + `Content-Location: /api/v1/runs/{续跑 run}`。 */
  approvalAnswer: (approvalId: string) =>
    `/api/v1/approvals/${encodeURIComponent(approvalId)}/answer`,

  /**
   * GET：子代理列表。`parent_thread_id` 只看某个线程派生的子线程（issue #306
   * 刷新恢复卡片用）；不带它时是设置页看到的子代理清单。
   */
  subagents: (parentThreadId?: string) =>
    parentThreadId
      ? `/api/v1/subagents?parent_thread_id=${encodeURIComponent(parentThreadId)}`
      : '/api/v1/subagents',

  /** GET：工作区里发现的 git 仓库（多仓库容器）。 */
  workspaceRepos: (workspaceId: string) =>
    `/api/v1/workspaces/${encodeURIComponent(workspaceId)}/repos`,
  /** GET：某个仓库的 worktree 状态与改动文件（`?repo=` 相对 workspace 根）。 */
  workspaceGitStatus: (workspaceId: string) =>
    `/api/v1/workspaces/${encodeURIComponent(workspaceId)}/git/status`,
  /** GET：某个仓库内单个文件的 worktree diff（`?repo=&path=`）。 */
  workspaceGitDiff: (workspaceId: string) =>
    `/api/v1/workspaces/${encodeURIComponent(workspaceId)}/git/diff`,

  /** GET list / POST create: Git review，workspace 是授权边界。 */
  codeReviews: (workspaceId: string) =>
    `/api/v1/workspaces/${encodeURIComponent(workspaceId)}/code-reviews`,
  codeReview: (workspaceId: string, reviewId: string) =>
    `/api/v1/workspaces/${encodeURIComponent(workspaceId)}/code-reviews/${encodeURIComponent(reviewId)}`,
  codeReviewDiff: (workspaceId: string, reviewId: string) =>
    `/api/v1/workspaces/${encodeURIComponent(workspaceId)}/code-reviews/${encodeURIComponent(reviewId)}/diff`,
  codeReviewComments: (workspaceId: string, reviewId: string) =>
    `/api/v1/workspaces/${encodeURIComponent(workspaceId)}/code-reviews/${encodeURIComponent(reviewId)}/comments`,
  codeReviewComment: (workspaceId: string, reviewId: string, commentId: string) =>
    `/api/v1/workspaces/${encodeURIComponent(workspaceId)}/code-reviews/${encodeURIComponent(reviewId)}/comments/${encodeURIComponent(commentId)}`,
  codeReviewCommentMessages: (workspaceId: string, reviewId: string, commentId: string) =>
    `/api/v1/workspaces/${encodeURIComponent(workspaceId)}/code-reviews/${encodeURIComponent(reviewId)}/comments/${encodeURIComponent(commentId)}/messages`,
  codeReviewCommentRead: (workspaceId: string, reviewId: string, commentId: string) =>
    `/api/v1/workspaces/${encodeURIComponent(workspaceId)}/code-reviews/${encodeURIComponent(reviewId)}/comments/${encodeURIComponent(commentId)}/read`,
  codeReviewSend: (workspaceId: string, reviewId: string) =>
    `/api/v1/workspaces/${encodeURIComponent(workspaceId)}/code-reviews/${encodeURIComponent(reviewId)}/send`,
} as const;
