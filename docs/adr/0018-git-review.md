# ADR 0018：Git review 是 workspace 级资源，review 结论回到 turn

- 状态：**提议（Proposed，设计稿，未实现）**
- 日期：2026-11-28
- 关联：ADR 0008（thread/turn/item）、ADR 0013（items 是历史真相）、
  ADR 0015（bot 是身份）、ADR 0016（子代理运行层）、批次 06、`docs/contracts/artifacts.md`
- 前端设计：`docs/design/git-review-ui.md`

## 背景

Orca 的 Git 接入值得借鉴的不是 diff 渲染，而是下面这条闭环：

```text
task
→ 独立 worktree
→ 改代码
→ 相对 base ref 的 diff
→ 人在具体行上 review
→ comment 回到 agent 的下一轮
→ commit / PR / CI
```

roostbot 现在的模型是：

```text
Bot（持久身份）
  └── Thread
        └── Turn
              └── Item
```

已有 workspace、artifacts、artifact comments、审批和 thread/turn/item 事件，
但没有“代码变更 + 行级评审 + 评审回流”的第一等对象。

这里要先划清边界：**bot 不是 Orca 的 worker**。Orca 的 worker 是临时执行体，
伴随 worktree/terminal 生命周期；roostbot 的 bot 是跨会话的持久身份。
因此本 ADR 只借 Orca 的 **review 闭环**，不引入它的 task/dispatch/worktree 编排模型。

## 决策

### 1. Git review 是 workspace 的可选能力，不是每个 bot 的默认生命周期

只有满足以下条件的 workspace 才启用：

- workspace 内有一个受支持的 Git 仓库；
- 线程属于该 workspace；
- 调用方有 workspace 读权限。

金融 bot、room、DM 不因为引入 review 而改变行为。该能力可以由 feature flag
（例如 `ROOSTBOT_CODE_REVIEW=1`）逐步打开。

### 2. Review 是独立的 `code_reviews` 资源，不复用 `artifacts`

语义上，review 对前端和线程来说像一个“可评审的 artifact”；
存储上不能塞进 `artifacts`：

- artifacts 是“工作区文件 + 发布快照 + 分享码 + 评论”；
- 它没有 base/head、diff、行锚点、resolved 状态；
- review 不应因为发布/分享/保留策略而产生文件快照；
- 给 `artifact_comments` 强行加 `path/blob_sha/line` 会把两种评论语义永久混在一起。

因此新增两张表，review 仍通过 item 和 thread 进入现有产品模型。

### 2.1 报表评论是语义参考，不是存储复用

dsalpha 的报表评论已经跑通了一条和 code review 几乎同形的闭环：

```text
根评论 + 回复线程 + 已读 + queued comments + 发送到 thread（artifact_comment_ids）
```

这部分**要复用**：

- `CommentView` 的对外形状（根评论、`messages[]`、`unread`）；
- 评论 composer / thread / resolve / 已读交互；
- “把评论作为一条普通消息发给 bot”的语义。

但**不复用 `artifact_comments` 表**：

- 报表评论锚定的是 `artifact_id + version_seq`，是整篇/整个版本；
- code review 需要 `path + side + line + blob_sha`；
- 报表评论没有 diff 生命周期、没有 base/head。

所以代码 review 的评论是：

```text
报表评论的 UX / 协议 / 发送闭环
        +
代码 diff 的行锚点
```

实现上先抽一个共享的 comment service（根评论、回复、已读、发送），
`code_review_comments` 只负责 review 特有的锚点。等第三类可评论对象出现时，
再把“comment target”泛化成通用表；v1 不为抽象而抽象。

### 3. Review 冻结一个可复现的提交快照

创建 review 时必须确定：

```text
base_ref      评审基准（例如 origin/main）
base_sha      解析后的基准提交
head_sha      被评审的提交
```

v1 **只评审已提交的 head**，不隐式 review 未提交工作区：

- head 为空时使用当前 `HEAD`；
- 工作区有未提交改动：`409 worktree_dirty`，提示先提交或显式生成 checkpoint；
- 不自动 `git add` / `commit` / `stash`，不暗中改变用户仓库；
- base/head 在 review 生命周期内冻结；代码继续变化时创建新的 review，而不是让
  旧 review 的锚点漂移。

未提交工作区、自动 checkpoint、多 commit range 后续再扩展。

### 4. 行级评论使用稳定锚点

评论不能只存 `line`。行号会随 diff 上下文和后续提交变化。

每条评论至少存：

```text
path + side(old|new) + line + blob_sha
```

`blob_sha` 是该侧文件在 review 快照中的 Git blob id。文件整体评论可以没有
`line/side`，但仍保留 `path`。

### 5. Review 不是新的事件流

review 创建本身只是写入 `code_reviews` 资源，**不创建 turn，也不单独产生 item**：
没有 turn 时，item 没有可归属的回合。评审面板和侧栏通过 review 列表/详情读取它。

发送 review 时，创建一个**普通的用户 turn**；该 turn 里加入一个
`ItemKind::CodeReview` 快照，让历史和实时流都能定位到这次评审：

```rust
CodeReview {
    review_id: Uuid,
    base_sha: String,
    head_sha: String,
    file_count: u32,
    open_comments: u32,
}
```

- diff 不放进 item（可能很大），客户端用 review id 拉取；
- 评论本身不是 SSE 事件；评论是 review 资源，读取走 HTTP；
- `send` 的评论作为该 turn 的结构化输入；
- 不新增独立 SSE 通道，也不新增 `review_*` 事件类型。重连、回放、取消仍由
  `thread/turn/item` 负责；
- 如果 review 未绑定线程，`send` 返回 `409 review_unbound`，不隐式创建线程。

### 6. “发送 review”就是把人的意见变成 bot 的下一轮输入

`POST /v1/workspaces/{workspace_id}/code-reviews/{review_id}/send` 的语义：

```text
冻结当前未发送的 review comments
→ 在 review.thread_id 上发起一个普通 turn
→ 输入消息包含 review_id + 每条评论的 path/side/line/body
→ 标记 review.sent_at，重复发送幂等
```

该 turn 走现有的准入、bot resolver、审批、预算和事件链路。
review 不是绕过 bot 身份的特殊执行路径。

v1 **只允许每个 review 发送一次**；后续要支持增量发送时，增加
`sent_seq` / `last_sent_comment_seq`，不改变“发送 = turn”的语义。

### 7. Git 操作只读、参数化、受 workspace 边界约束

服务端只执行只读命令：

```text
git rev-parse
git diff --no-ext-diff --no-textconv --no-color
git diff --name-status
git cat-file
```

约束：

- 不通过 shell 拼接；argv 逐项传入；
- `base_sha/head_sha` 必须是仓库内可解析的 commit；
- 路径必须 canonicalize 后仍在 workspace 内；
- 创建 review 的 `repo_path` 必须指向 workspace 内的 git 工作树根目录（见“接口”节）；
- 禁止 `--ext-diff`、`textconv`、外部 driver；
- diff 有文件数、单文件字节数、总字节数上限；二进制文件只返回元信息；
- 在沙箱执行的 workspace 通过现有 execution placement/exec server 运行，
  不在 API 进程直接读沙箱外的仓库。

### 8. 权限与审批

| 动作 | 规则 |
|---|---|
| 读 review / diff | workspace 读权限；未授权一律 404，不泄露存在性 |
| 创建 review | workspace 写权限；只能 review 该 workspace 的仓库 |
| 评论 / resolve | workspace 读权限；作者只能改自己的评论 |
| 发送 review | review 所属线程的写权限；走普通 turn 准入 |
| Git diff 执行 | 不触发 write/network 审批；只读命令 |

review 本身不是危险动作；它不会自动改代码、推送或合并。真正的写操作
仍由 bot 的调用的写工具触发现有审批。

## 数据模型

迁移文件按当时下一个编号创建，示意：

```sql
create table code_reviews (
    id              uuid primary key,
    workspace_id    uuid not null references workspaces (id) on delete cascade,
    thread_id       uuid not null references threads (id) on delete cascade,
    bot_id          uuid references bots (id) on delete set null,
    repo_path       text not null default '.',
    base_ref        text not null,
    base_sha        text not null,
    head_sha        text not null,
    status          text not null default 'open'
                    check (status in ('open', 'sent', 'closed')),
    created_by      text not null,
    created_at      timestamptz not null default now(),
    sent_at         timestamptz,
    closed_at       timestamptz,
    unique (thread_id, base_sha, head_sha)
);
create index code_reviews_by_workspace on code_reviews (workspace_id, created_at desc);
create index code_reviews_by_thread on code_reviews (thread_id, created_at desc);

create table code_review_comments (
    id              uuid primary key,
    review_id       uuid not null references code_reviews (id) on delete cascade,
    path            text not null,
    side            text check (side in ('old', 'new')),
    line            integer check (line is null or line > 0),
    blob_sha        text,
    body            text not null,
    author          text not null,
    resolved_at     timestamptz,
    created_at      timestamptz not null default now(),
    updated_at      timestamptz not null default now()
);
create index code_review_comments_by_review on code_review_comments (review_id, created_at);

-- 与报表评论同形：根评论的回复线程 + 单条已读。
create table code_review_comment_messages (
    id          uuid primary key,
    review_id   uuid not null references code_reviews (id) on delete cascade,
    comment_id  uuid not null references code_review_comments (id) on delete cascade,
    seq         integer not null check (seq >= 1),
    author      text not null,
    body        text not null,
    created_at  timestamptz not null default now(),
    unique (comment_id, seq)
);
create table code_review_comment_reads (
    user_id     text not null,
    comment_id  uuid not null references code_review_comments (id) on delete cascade,
    read_at     timestamptz not null default now(),
    primary key (user_id, comment_id)
);
```

不建 `code_review_versions`：review 本身已由 base/head 冻结；代码变化就新建 review。
已发送 review 的评论不修改正文，只允许 resolve/追加说明，避免“发给 bot 的内容和
数据库里的内容不一致”。

## 接口（v1 最小面）

```text
POST   /v1/workspaces/{workspace_id}/code-reviews
GET    /v1/workspaces/{workspace_id}/code-reviews?thread_id=
GET    /v1/workspaces/{workspace_id}/code-reviews/{review_id}
GET    /v1/workspaces/{workspace_id}/code-reviews/{review_id}/diff?path=&unified=
GET    /v1/workspaces/{workspace_id}/code-reviews/{review_id}/comments
POST   /v1/workspaces/{workspace_id}/code-reviews/{review_id}/comments
PATCH  /v1/workspaces/{workspace_id}/code-reviews/{review_id}/comments/{comment_id}
POST   /v1/workspaces/{workspace_id}/code-reviews/{review_id}/comments/{comment_id}/messages
POST   /v1/workspaces/{workspace_id}/code-reviews/{review_id}/comments/{comment_id}/read
POST   /v1/workspaces/{workspace_id}/code-reviews/{review_id}/send
```

创建请求示意：

```json
{
  "thread_id": "…",
  "bot_id": "…",
  "repo_path": ".",
  "base_ref": "origin/main",
  "head_sha": "…"
}
```

`repo_path` 是创建 review 的**必填**字段（v1，issue #333 / PR #336 起）：

- 值是 workspace 内 git 仓库**根目录**相对 workspace 根的规范化路径；workspace
  根本身是仓库时显式传 `.`，不能省略。
- 省略 / 空串 / 纯空白 → `400`（`detail.message = "repo_path 必填"`）；相对路径
  不合法（绝对路径、含 `..`、不存在）或越界 → `400`；路径存在但不是 git 工作树
  根目录 → `400`（`detail.message = "repo_path 不是工作区内的 git 仓库根目录"`）。
- **不兼容变化**：旧客户端省略该字段会收到 `400`（旧行为是默认 `.`）；根仓库的
  调用方必须显式传 `.`。
- 契约测试：`apps/server/tests/api_workspace_git.rs::create_review_requires_repo_path_contract`；
  前端形状与当前 P0 固定传 `.` 的说明见 `docs/design/git-review-ui.md` §2.4。

diff 响应只返回评审所需信息：

```json
{
  "base_sha": "…",
  "head_sha": "…",
  "files": [
    {
      "path": "src/lib.rs",
      "old_path": null,
      "status": "modified",
      "old_blob_sha": "…",
      "new_blob_sha": "…",
      "additions": 3,
      "deletions": 1,
      "binary": false,
      "patch": "@@ ..."
    }
  ]
}
```

评论请求示意：

```json
{
  "path": "src/lib.rs",
  "side": "new",
  "line": 42,
  "blob_sha": "…",
  "body": "这里没有处理空输入"
}
```

## 为什么不用其他方案

### 复用 artifacts + artifact_comments

拒绝。artifacts 是文件发布视图，评论是整体/版本级；review 需要 diff 基准、
行锚点和 resolved 状态。混用会让分享、版本快照、保留策略和评审语义互相污染。

### 新建一套 review SSE

拒绝。ADR 0008/0013 已确定 thread/turn/item 是唯一线上模型；新增事件流会让
重连、回放和 UI reducer 出现第二套状态机。

### 只做 GitHub PR 评论

拒绝作为唯一方案。roostbot 是 local-first，workspace 不一定有 GitHub remote；
PR 集成应作为 P2 的一个来源/目的地，而不是 review 的前置条件。

### 每个 review 一个 worktree

不作为 v1 要求。workspace + 冻结 commit 已足够定位变更；worktree 是为多个
并发写者隔离，不是 review 的必要条件。未来出现“同一 workspace 并行改代码”
时再引入，并服从 ADR 0011 的 execution placement。

## 代价

- 新增两张表、6 条接口、一个 Git 只读 adapter；需要迁移、契约测试和权限测试。
- 需要处理 Git 路径、blob、二进制、超大 diff 和 sandbox 执行差异。
- review 与 artifacts 是两套概念，前端需要一个新的评审面板；不能靠现有
  artifact 卡片直接渲染。
- v1 不支持未提交工作区，用户/agent 必须先提交或生成 checkpoint；这是有意的
  限制，用来换取稳定行锚点。
- 行锚点仍可能因为 force-push / rebase 后的新 review 失效；旧 review 保留，
  不尝试自动重锚。

## 实施顺序

1. **P0**：migration + `code_reviews` 仓储 + Git 只读 adapter + create/get/diff。
2. **P0**：行级 comments + resolve + 权限/路径边界测试。
3. **P1**：`send`（复用 turn；发送时写入 `ItemKind::CodeReview` 快照）+ 前端评审面板。
4. **P2**：GitHub PR / CI check 作为 review 来源和结果回执。

验收至少覆盖：

```text
create review → diff 文件/行正确
create review 的 repo_path：省略/空值/非仓库根 → 400，根仓库显式传 `.`
line comment → 锚定 blob，不因展示上下文变化而漂移
报表评论的回复 / 已读 / unread 语义在 code review 上一致
send → 生成一个普通 turn，bot 在上下文中看到评论
重复 send → 幂等，不重复开 turn
越权 workspace / 路径穿越 → 404 或 400
dirty worktree → 409 worktree_dirty
超大/二进制 diff → 有界响应
```

## 明确不做

- 不在 v1 引入 Orca 的 Task/Dispatch/DAG；多 bot 任务图等有真实需求再写 ADR。
- 不把 bot 改成 worker，不引入 tmux/terminal 作为运行时。
- 不自动 commit/push/merge，不绕过现有审批。
- 不做 GitHub 专属 review 数据模型；GitHub 只是后续适配器。

## 何时重估

- 用户确实需要 review 未提交工作区 → 增加 `head_kind=worktree` 和内容锚点。
- 同一 workspace 需要并行多写者 → 引入 worktree，并重估 execution placement。
- review 量导致 diff 拉取过慢 → 增加缓存/预计算 patch，而不是改冻结语义。
- 需要增量发送或多人实时协作 → 增加 `sent_seq` / 评论事件，但仍复用 item 流。
- 需要跨仓库 workspace 或 GitHub 双向同步 → 重新评估 `repo_path` 与外部 adapter 边界。

## 参考

- Orca 的 worktree / diff review / PR 反馈闭环是设计灵感来源，但本 ADR 不复制其
  Electron、terminal 或 task/dispatch 运行时。
- 本文与 ADR 0008（item 模型）、ADR 0013（items 为历史真相）、ADR 0015（bot 身份）
  和 artifacts 契约共同构成 review 的边界。
