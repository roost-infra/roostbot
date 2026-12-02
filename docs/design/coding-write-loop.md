# Coding 写闭环（clone / worktree / commit / push / PR）

> 结论：coding 的写操作只在工作区沙箱里跑本地 git；凭据经
> `GitHubTokenProvider` 取，当前实现是工作区 PAT，GitHub App 安装 token 由
> PR #342 单独补齐。ADR：`docs/adr/0053-coding-write-loop.md`、`docs/adr/0045-github-coding-connector.md`。

本文记录**请求字段、校验规则与错误码语义**（`contract/README.md` 约定请求体不进
fixture）。路由清单见 `contract/implemented-routes.json`。

## 路由

全部挂在 `/api/v1/workspaces/{workspace_id}/coding/repos/{owner}/{repo}` 下；
工作区是授权边界，`owner/repo` 只允许 GitHub 仓库名形状（单段、无 `..`）。

| 方法 | 路径 | 请求 | 成功响应 |
|---|---|---|---|
| POST | `/clone` | —（token 来自工作区连接） | 201 `{repo, path, relative_path, branch}` + `Content-Location: .../status` |
| POST | `/worktrees` | `{task_id, base_ref?, branch?}` | 200 `{repo, path, relative_path, branch, base_ref}` |
| DELETE | `/worktrees` | `{worktree}` | 200 `{repo, worktree, worktree_removed, branch_deleted}` |
| POST | `/commit` | `{worktree, message, paths?}` | 200 `{repo, worktree, commit, branch}` |
| POST | `/push` | `{worktree}` | 200 `{repo, worktree, branch, remote}` |
| POST | `/pull-requests` | `{title, body?, base?, head?, worktree?}` | 201 `{repo, number, url, title, base, head}` + `Content-Location: .../coding/github/repos/{owner}/{repo}/pull-requests/{number}` |
| GET | `/status` | — | 200 `{repo, cloned, repo_path?, branch?, worktrees[]}` |

## 校验规则

| 字段 | 规则 |
|---|---|
| `task_id` | 1..=64 字符，只允许 `A-Za-z0-9._-`，不以 `.` 开头/结尾，无 `.lock` 后缀。**生成的分支名还要再走一遍分支规则**：`build..docs` 会生成含 `..` 的分支，直接 400，不落到 `git worktree add` 的上游故障。 |
| `branch` | 1..=200 字符；必须是合法 git ref（无空白 / 控制字符，无 `~ ^ : ? * [ \` 这些字符，无 `..` / `//` / `@{`，不以 `-` / `/` / `.` 结尾，组件不以 `.` 开头，无 `.lock` 后缀）；agent 分支必须以 `roostbot/` 开头。 |
| `base_ref` | 先按分支规则校验，再解析成提交；解析失败 → 400。缺省 `HEAD`。 |
| `worktree` | 相对路径按工作区根解释；canonicalize 后必须落在工作区内、位于 `<repo>/.roostbot/worktrees/` 下、是 git 工作树根，且 **git common dir 正好是 URL 指定仓库的 `.git`**（防止拿仓库 B 的 worktree 操作仓库 A）。 |
| `message` | trim 后非空，≤ 10,000 字符。 |
| `paths` | 省略 = 提交全部改动；显式给出时每项必须是非绝对、无 `..`/`\`/`-` 前缀的相对路径。显式 `paths` 用 `git commit -- <paths>`（`--only` 语义）**只提交这些路径**，暂存区里其他文件原样保留。 |
| `title` | trim 后非空，≤ 256 字符。 |
| `base` / `head` | 都要过分支名校验；`base != head`。`base` 缺省 `main`；`head` 缺省从 `worktree` 的当前分支推导（此时才要求 worktree 属于 URL 仓库）。`head` 必须是 `roostbot/` 分支且不能是 `main`/`master`。 |
| PR `body` | ≤ 30,000 字符。 |
| `task_id` 目录/分支 | 同一 task 可重复建 worktree；短 id 混入时间纳秒，撞名概率极低。 |

## 安全边界

- **git 上游协议**：只接受 `https://`（注入凭据）与 `file://`（离线测试，**不注入**凭据）。
  `http://` 明文地址直接 400 —— Basic 凭据 base64 不是加密。
- **push 目标**：`origin` 必须正好等于 `<git-base>/<owner>/<repo>.git`；agent 可以改
  worktree 里的 remote，不校验就等于把工作区 token 和代码发给任意主机。
- **凭据注入**：经 `GIT_CONFIG_KEY_0=http.<origin-url>.extraHeader` 注入，按 URL
  subsection 生效，重定向到其他主机不会带上；token 不进 argv，也不写 `.git/config`。
- **执行面**：逐项 argv、不经 shell；`core.hooksPath=/dev/null`、
  `core.fsmonitor=false`、`--no-verify`、`--no-ext-diff`/`--no-textconv`；
  clone 带 `--no-recurse-submodules`。
- **路径**：`create_dir_all` 之前从工作区根逐级 canonicalize 已存在的祖先，缺失目录
  才逐级创建，符号链接只有在解析后仍在根内时才允许；clone 目标用 `create_dir`
  原子抢占，并发 clone 只有一个成功，失败清理只删自己创建的目录。
- **超时**：每条 git 命令总时限 300 秒；超时杀掉 git 进程组并回收读线程，不在
  blocking worker 上无限等待。
- **不 force push**：refspec 固定 `HEAD:refs/heads/<branch>`；禁止 push
  `main`/`master`。
- **输出有界**：stdout / stderr 各 64 KiB，错误信息按 token 与 base64 双重脱敏。

## 错误码语义

错误出口统一在 `crates/roostbot-api/src/error/coding.rs`（AGENTS.md 第 5 条）。
`detail` 是对象时形如 `{"code": "...", "message": "..."}`；字符串 form 只放可读文案。

| 状态码 | `detail.code` | 何时 |
|---|---|---|
| 400 | （字符串） | 仓库名 / 分支名 / task_id / path / HEAD、PR 字段非法；空提交；`http://` 上游；push 目标不是目标仓库。 |
| 401 | （字符串） | GitHub token 无效或过期。 |
| 403 | `github_forbidden` | token 权限不足以操作目标仓库。 |
| 404 | （字符串） | GitHub 资源不存在。 |
| 409 | `coding_conflict` | 本地目标已存在：重复 clone、worktree 目录已存在。 |
| 409 | `github_not_connected` | 工作区没有已连接（`connected`）的 GitHub 凭据；固定文案「这个工作区还没有连接 GitHub」。 |
| 429 | （字符串 + `Retry-After`） | GitHub 主限流 / 二级限流 / 反滥用（403/422 的 message 命中 secondary rate limit / abuse / spam）。 |
| 502 | `github_unavailable` | 真正的上游故障（网络、5xx、未知 4xx）。 |
| 502 | `github_invalid_response` | 上游回包无法解析。 |
| 503 | （字符串） | 本地集成账号存储不可用（不是上游故障）。 |
| 500 | （字符串） | 本地凭据解封 / 处理失败（不是上游故障）。 |

**422 的区分**：GitHub 把 PR `base` 分支不存在等请求校验失败返回 422，映射为
400（调用方改请求可解决）；若 message 命中二级限流 / 反滥用，仍映射 429，不能
让调用方误以为改请求有用。

## GH App 安装令牌

本 PR 的 token provider 只读取工作区已保存的 PAT 连接；GitHub App 安装令牌
（App id / private key / installation token 刷新）由 PR #342 实现，两条路径共用
`GitHubTokenProvider`。因此本 PR 的标题与验收范围只覆盖写闭环，不宣称 App 授权。

## 测试

契约测试在 `apps/server/tests/api_coding_git.rs`（临时裸仓库 + 假 GitHub，全离网），
断言状态码 + 响应体 + 关键响应头（含 `Content-Type` / `Content-Location`）。
`roostbot-coding` 另有纯函数单测（分支/路径/凭据/符号链接越界）。
