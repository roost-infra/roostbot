# 0041：GitHub 连接器与 coding 最小闭环

> 结论：新增 `roostbot-coding` crate，用**按工作区存储的 Bearer token** 提供 GitHub
> PR 列表 / diff / review 评论 / CI 状态的只读面，并允许把行内评论写回 GitHub；
> agent 通过 `github_pr_read` / `github_pr_comment` 两个工具使用同一连接器。
> **本阶段不 clone、不 commit、不 push、不开 PR**，代码改动只发生在工作区，由现有
> 文件工具与 code-review（ADR 0018）呈现 diff。
>
> 代价：不是 GitHub App，token 权限只能靠用户签发时自行收窄；评论不做平台侧镜像，
> GitHub 不可用时读不到历史评论；每个工作区只能绑一个 GitHub 账号；工作区级 token
> 从 `integration_accounts` 解封后进入进程内存（与现有集成一致）。
>
> 何时重估：需要多仓库/组织安装、按 repo 细粒度授权或推送分支时，改为 GitHub App
> 安装 token（JWT 签发 + installation token 刷新）并加分支保护校验；需要离线评论
> 历史时再考虑在平台侧落一份只读镜像。
>
> **更新（issue #340）**：写闭环（clone / worktree / commit / push / PR）已由
> ADR 0053 落地；本 ADR 的只读 + 评论部分仍然有效，凭据仍按工作区存 PAT，
> GitHub App 安装 token 经 `GitHubTokenProvider` 替换。

## 背景

issue #181 要求"金融之外的第二领域"：连 GitHub → 在 workspace 里用 agent 改代码 →
平台内看 diff / 评论 / PR。仓库已有：

- 本地 git review（ADR 0018，`code-reviews`）：工作区 worktree 的 diff 与行内评论，
  以及"把评论发给 agent 改代码"的 `send`；
- 工作区文件面与沙箱（`read_file` / `edit_file` / `run_command` / `execute_code`）；
- 集成账号存储（`integration_accounts` + `SecretBox`，provider 维度复用）。

缺的是 GitHub 这一端：PR / diff / 评论的读面与评论回写。

## 决策

1. **领域代码放新 crate**：`crates/roostbot-coding` 只依赖 `roostbot-agent`
   （工具协议）与 workspace 已有的 `reqwest` / `serde` / `schemars`，不引入
   octokit / ORM / agent 框架。HTTP 实现与工具都在这里，API 层只做凭据与路由。
2. **token 按工作区存**：`integration_accounts.provider = "github"`，
   `account_ref = workspace_id`，`meta.login` 用于展示。连接时必须先调 `GET /user`
   验证；无效 token 不落库。响应永不回显 token。
3. **GitHub 是 PR 与评论的 source of truth**：平台不另存评论副本；详情页每次读
   `pulls/{n}`、`pulls/{n}/files`、`pulls/{n}/comments`、`commits/{sha}/check-runs`。
   评论写回用 `pulls/{n}/comments`（行内）或 `issues/{n}/comments`（会话）。
4. **最小工具面**：
   - `github_pr_read`（只读 + 网络，可并行）：list / get / diff / comments / checks；
   - `github_pr_comment`（网络 + 不可逆 + 串行）：必须经审批门才会真的发到 GitHub。
   工作区没连 GitHub 时两个工具都不注册（不暴露注定失败的工具）。
5. **agent 入口是普通回合**：`POST .../pull-requests/{n}/task` 把 PR 摘要 + review
   评论拼成用户消息，在调用方指定的线程里 `start_turn`。agent 用现有文件工具改工作区
   代码，用 `github_pr_read` 看上下文、`github_pr_comment` 回复。
6. **权限双保险（本阶段能做的部分）**：平台不提供 push/开 PR 能力，因此"只读 token
   无法 push"是一条**代码路径不存在**的保证；token 的写权限只在评论这一条路径上
   使用。main 分支保护属于 GitHub 侧安装策略，平台不做 repo admin，也不保存
   admin token。

## 非目标

- GitLab / Gitea / code-server 嵌入、自建 git 托管；
- GitHub App / OAuth 授权回调（本阶段用用户提供的 token；OAuth UI 复用的是现有
  connected-apps 的另一条上游，不在这里改）；
- 平台侧评论镜像、通知、未读计数；
- 自动 push 分支 / 开 PR（下一阶段：worktree 分支 + PR-only 交付）。

## 与现有模块的关系

- `roostbot-api/src/routes/coding.rs` 只解包请求、校验 workspace 归属；
  错误统一经 `error/coding.rs` 翻成 `ApiError`（AGENTS.md 第 5 条）。
- `conversation.rs` 的装配点在研究工具之后、身份窄化之前；读连接失败只降级为少两个
  工具，不拦回合。
- 前端未动（AGENTS.md 第 1 条）：本 PR 只加后端形状。`web/` 现有 code-review 调用点
  仍是平台 diff/评论 UI 的消费方；GitHub 路由的契约由
  `apps/server/tests/api_coding.rs` 固定。
