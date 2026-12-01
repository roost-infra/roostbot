# Git Review UI

> 对应 [ADR 0018](../adr/0018-git-review.md)。本文定前端形状；请求体与错误码契约以
> ADR 0018 为准，§2.4 记录创建 review 的 `repo_path` 必填变化。

## 1. 目标

让“代码变更 → 人 review → 意见回到 bot”在 chat 里自然发生，而不是跳到另一个 Git 客户端。

三个不可妥协的点：

1. **review 不是独立页面孤岛**：从聊天里的 review 卡片能进来，回到同一个 thread。
2. **评论必须贴着 diff 行**：不是纯文本列表，也不是 artifact 的整篇评论。
3. **发送后必须看见 bot 接手**：发送是一个普通 turn，聊天里要出现对应的用户消息和 bot 流式回复。

## 2. 入口

### 2.1 发送后的 CodeReview item

review 创建时**不往聊天里塞卡片**：没有 turn，item 没有归属。  
用户发送 review 后，thread 里才出现一张卡片：

```text
┌──────────────────────────────────────────────┐
│ Review · 3 files · 5 open comments           │
│ origin/main → 7c1e9a2                         │
│ [Open review]                    [sent ✓]     │
└──────────────────────────────────────────────┘
```

卡片可点击重新打开右侧 Review tab；已发送的卡片只读，显示“已发送”。

创建但尚未发送的 review 从 FilePanel 的 Review tab / review 下拉列表进入，
不依赖聊天卡片。发送成功后才由后端写入 `ItemKind::CodeReview`。

### 2.2 FilePanel 的“Review changes”

工作区有 Git 仓库且有变更时，FilePanel 的 `+` 菜单增加：

```text
Review changes
```

打开创建 review 的小表单：

```text
Base:  origin/main
Head:  HEAD (7c1e9a2)
Diff:  3 files · +42 / -8

[Cancel]  [Create review]
```

工作区 dirty 时不创建，直接显示：

```text
工作区有未提交改动
先让 bot 提交检查点，或使用后续的 worktree review
```

v1 不自动 commit / stash。

> 创建接口要求显式 `repo_path`（根仓库传 `.`），见 §2.4。

### 2.3 已存在的 review

一个 thread 可能有多个 review。FilePanel 的 Review tab 可以切换：

```text
Review 7c1e9a2   ▾
```

下拉列出同一 thread 的 review：时间、base/head、状态。

### 2.4 创建 review：`repo_path` 必填（v1）

多仓库 workspace 下，创建 review 必须指定评审哪个仓库。`POST …/code-reviews`
的 `repo_path` **必填**：值是 workspace 内 git 仓库**根目录**相对 workspace 根的
路径；workspace 根本身是仓库时显式传 `.`，不能省略（旧版有默认 `.`，本版移除）。

| 输入 | 结果 |
|---|---|
| 省略 `repo_path` / 空串 / 纯空白 | `400`，`detail.message = "repo_path 必填"` |
| 相对路径不合法（绝对路径、含 `..`、不存在）或越界 | `400`（`detail.message` 说明原因） |
| 路径存在但不是 git 仓库根目录 | `400`，`detail.message = "repo_path 不是工作区内的 git 仓库根目录"` |
| `repo_path = "."` 且 workspace 根是干净仓库 | `201`，响应 `repo_path` 回显 `.` |

这是**不兼容变化**：旧客户端省略该字段会从“默认 `.`”变成 `400`。当前 P0 前端固定显式
传 `.`（`apps/web/src/pages/ChatAgent/components/review/ReviewPanel.tsx` 的
`createReview(..., repo_path: '.')`），所以现有界面行为不变；多仓库选择属于 P1
（§9 “P0 不做：多仓库 / 多 base 选择”）。

> 请求体与错误码的完整契约见 [ADR 0018](../adr/0018-git-review.md) 的“接口（v1 最小面）”；
> 本文记录表单必须提供的字段与前端可见的失败状态。响应形状仍以
> `contract/fixtures/review_list.json` 为准。

## 3. 界面结构

### 3.1 桌面：FilePanel 里的 Review tab

不新开全屏路由。复用 `FilePanel` 的 tab 条和右侧面板：

```text
┌─ FilePanel ───────────────────────────────────────────────┐
│ [Review 3 files] [src/lib.rs] [README.md]          ✕     │
├───────────────────────────────────────────────────────────┤
│ origin/main → 7c1e9a2   3 files  +42 -8   [Send review]  │
├───────────────┬───────────────────────────────┬───────────┤
│ Files         │  src/lib.rs                   │ Comments  │
│ ● src/lib.rs  │  @@ -40,7 +40,9 @@            │ 2 open    │
│ ● src/api.rs  │  40  fn parse(...) {          │           │
│ ● tests/...   │  41 +    validate(input)?;    │           │
│               │  42 +    Ok(...)              │           │
│               │                               │           │
│               │  [Add comment on line]        │           │
└───────────────┴───────────────────────────────┴───────────┘
```

- 左侧文件栏：路径、状态、+/-，点击跳转；窄面板可折叠成顶部文件 chips。
- 中间 diff：unified 为默认；宽度足够时提供 split；每行有 old/new 行号和 +/− 标记。
- 右侧评论栏：整体评论和当前文件评论；**行级评论在 diff 行内展开**，右侧只做导航/汇总。
- 顶部 sticky：base/head、文件数、增删、状态、Send。
- 底部 sticky（评论多时）：`5 unresolved comments · Send review`。

> 不把 diff 塞进现有文件 viewer。review 是独立 tab body，复用样式 token，
> 不改造 `FilePanel` 的文件预览逻辑。

### 3.2 窄屏 / 手机

- Review 以 **全屏 sheet** 呈现，而不是挤在 chat 右侧。
- 顶部：返回、`origin/main → 7c1e9a2`、文件数、Send。
- 文件栏变成横向滚动 chips：`src/lib.rs +12 -3`。
- diff 横向滚动；行号固定。
- 点行 → 底部评论 composer；发送后回到 diff 原位。
- 底部安全区上方固定 `Send review`；未发送评论数可见。

### 3.3 视觉状态

| 状态 | 表现 |
|---|---|
| loading | 文件栏 skeleton，diff 中间 loading，不阻塞 chat |
| no changes | 空状态 + base/head，说明没有差异 |
| binary | 文件行显示 `Binary file · not rendered`，可评论文件级 |
| too large | 文件显示摘要和“只显示前 N 行”，可打开/下载 |
| dirty worktree | 不创建；显示 `worktree_dirty` 和“让 bot 提交检查点” |
| repo_path 缺失/非法 | 400；保留表单，按 `detail.message` 提示（见 §2.4） |
| unauthorized | 404，不泄露 review 存在性 |
| sent | 顶部 `Sent to bot`，评论只读；Send 变成 `Sent ✓` |
| stale | base/head 不可解析时只读，提示“创建新 review” |

## 4. 组件拆分

建议目录：

```text
src/pages/ChatAgent/components/review/
  ReviewPanel.tsx            // tab body，数据编排
  ReviewHeader.tsx           // base/head、状态、Send
  ReviewFileRail.tsx         // 文件列表 + 增删统计
  ReviewDiff.tsx             // unified / split，虚拟化
  ReviewHunk.tsx             // hunk header + lines
  ReviewLine.tsx             // 行号、diff 标记、行内评论入口
  ReviewCommentThread.tsx    // 行内评论 / resolve / 回复
  ReviewCommentComposer.tsx  // 写评论
  ReviewSendDialog.tsx       // 确认发送
  ReviewCreateDialog.tsx     // base/head + dirty 检查
  ReviewItemCard.tsx         // chat 里的卡片
  reviewTypes.ts             // 前端视图类型（非线上 DTO）
```

### 4.1 FileTab 扩展

在 `useFileTabs.ts` 的 `TabBody` 增加：

```ts
| { kind: 'review'; reviewId: string }
```

- 不加入 `EPHEMERAL_KINDS`：review 是持久资源，刷新后按 id 重新拉取；
- 不是 listing tab，不显示文件树；
- tab 标签：`Review · {fileCount} files`；
- 某 review 返回 404 时，tab 显示错误并允许关闭，不整条 strip 崩掉。

## 4.2 报表评论的复用

报表评论已有的交互直接复用：

```text
根评论
回复线程
已读 / unread
queued comments
把评论发给 bot
```

代码 review 只多一层“贴在 diff 行上”的容器：

```text
ReportCommentThread
  = 头像 + 正文 + 回复 + 已读

ReviewCommentThread
  = ReportCommentThread + path/side/line/blob_sha
```

建议先把根评论/回复/已读的 **纯展示部分** 抽成共享组件，
review 的行内容器只负责锚点和 diff 定位；不要在 review 里重写一套评论状态机。

## 5. 数据与状态

### 5.1 协议边界

所有路径只出现在 `src/lib/roostbot/endpoints.ts`：

```text
createCodeReview
getCodeReview
getCodeReviewDiff
listCodeReviewComments
createCodeReviewComment
createCodeReviewCommentMessage
markCodeReviewCommentRead
resolveCodeReviewComment
sendCodeReview
```

组件不直接拼 `/api/v1`。

### 5.2 Query 形状

```text
queryKeys.reviews.detail(reviewId)
queryKeys.reviews.diff(reviewId, { path, unified })
queryKeys.reviews.comments(reviewId)
queryKeys.reviews.list(threadId)
```

- review/diff/comments 用 TanStack Query；窗口 refocus 只刷新 comments，不重拉大 diff。
- comment create/resolve 用乐观更新，失败回滚并 toast。
- send 成功后：
  1. invalidate review detail；
  2. invalidate thread items（新 turn）；
  3. 保持 review tab 打开，显示已发送；
  4. 不自己往 chat 里插消息，等 SSE/历史投影。

### 5.3 评论锚点

前端提交评论时必须回传：

```json
{
  "path": "src/lib.rs",
  "side": "new",
  "line": 42,
  "blob_sha": "…",
  "body": "这里没处理空输入"
}
```

`blob_sha` 由 diff 响应给出，不在前端计算。前端不通过“当前显示的第 42 行”反推锚点。

### 5.4 CodeReview item 投影

`roostbot-protocol` 新增 `code_review` item 后：

- `frames.ts` 的 `RoostbotItemType` 增加 `'code_review'`；
- `projectFrame.ts` 映射为 `code_review` 事件；
- `projectHistory.ts` 用同一形状生成卡片；
- 未知字段忽略，旧前端不崩。

## 6. 交互流程

### 6.1 创建

1. FilePanel `+` → Review changes。
2. 表单拉取 base refs / HEAD / diff 统计，并带上 `repo_path`（P0 固定 `.`；多仓库选择 P1）。
3. 创建成功 → 打开 Review tab；此时只在 review 列表里可见，不产生 thread 卡片。
4. dirty / `repo_path` 不是仓库根 / 无变更 → 停留在表单，展示原因。

### 6.2 评论

1. hover/click diff 行 → 行尾 `+`。
2. 打开行内 composer；`Cmd/Ctrl+Enter` 提交，`Esc` 取消。
3. 提交后行内显示 comment thread；作者可 resolve。
4. 评论数更新到 header 和底部 Send bar。

### 6.3 发送

1. 点 Send → 确认框：

```text
Send 5 comments to 分析助手?
These comments will start a new turn in this thread.

[Cancel] [Send]
```

2. POST send；按钮进入 `sending`，禁止重复点击。
3. 成功后 review 进入 sent/read-only；chat 出现新 turn；bot 流式回复。
4. 失败：保留草稿，toast 显示错误；不把 review 标成 sent。

### 6.4 发送后

- Review tab 顶部：`Sent to bot · 20:31`；
- 评论置灰、不可编辑；
- chat 卡片：`Sent ✓`；
- 用户可以继续看 diff，但不能二次发送（v1）。

## 7. 可访问性与性能

- diff 行可键盘聚焦；`aria-label` 包含文件、old/new 行号、增删类型。
- 不只用红绿表达增删：`+`/`−`、行号、文字标签同时存在。
- comment composer 打开时焦点进入 textarea；关闭后焦点回到触发行。
- reduced motion：关闭 hunk 展开动画。
- diff 大文件虚拟化；语法高亮只处理可见行；`ReviewPanel` 懒加载。
- 文件栏和评论栏在窄宽度下可折叠，不出现三列挤压。

## 8. 测试

单元：

```text
diff parser：hunk/行号/old-new 对应
comment anchor：path + side + line + blob_sha
send disabled：无未发送评论 / 已发送
dirty / 404 / binary / too-large 状态
```

组件：

```text
ReviewPanel 打开/切换文件
行内评论创建 → resolve
发送确认 → 状态变化
CodeReview item 卡片打开 tab
```

契约：

```text
create review 后 item 形状
create review 的 repo_path 必填：省略/空值 → 400，根仓库显式传 `.`
send 后 thread 出现 user turn
重复 send 不重复开 turn
```

## 9. 分阶段

```text
P0  Review tab + file rail + unified diff + 行内评论 + send
P1  split view + 键盘导航 + 手机全屏 + 乐观更新
P2  GitHub PR / CI check / 多 review 对比
```

P0 不做：

- split diff
- 多仓库/多 base 选择
- review 内直接编辑代码
- GitHub PR 内联评论
- 实时多人光标

## 10. 与 Orca 的差异

Orca 的 review 发生在 worktree + terminal + IDE 里；roostbot 的 review 发生在
chat 的右侧面板里。

借它的：

```text
worktree/commit 作为隔离与基准
diff 对 base
行级 comment
comment 回到 agent 下一轮
```

不借它的：

```text
Electron / terminal 布局
worktree 选择器
task/dispatch 编排 UI
```

roostbot 的主对象仍然是 **bot + thread**，review 只是 thread 上的一种可操作产物。
