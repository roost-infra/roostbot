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
- **push 目标**：目标地址由服务端从 `<git-base>/<owner>/<repo>.git` 构造后直接写进
  argv，不再经过仓库里的 `origin` / `remote.origin.pushurl`；agent 改 `.git/config`
  也无法把私有提交发到别的主机。
- **凭据注入**：经 `GIT_CONFIG_KEY_0=http.<url>.extraHeader` 注入，按 URL
  subsection 生效；同时强制 `http.<url>.sslVerify=true`，仓库配置不能关证书校验。
  token 不进 argv，也不写 `.git/config`。
- **仓库本地配置**：`repo_dir` 在写操作前读取 `git config --local --name-only`，
  拒绝 `filter.*` / `url.*` / `credential.*` / `http.*` / `include.*` / `includeIf.*` /
  `push.*` / `core.sshCommand` 等可执行、可改写传输、推送或证书校验的键（含
  `*.pushurl`、`extensions.worktreeConfig`）。
- **push 选项**：显式 `--no-follow-tags`，`push.followTags` 不会把附注标签一起发布。
- **执行面**：逐项 argv、不经 shell；`core.hooksPath=/dev/null`、
  `core.fsmonitor=false`、`--no-verify`、`--no-ext-diff`/`--no-textconv`；
  clone 带 `--no-recurse-submodules`。
- **路径**：`create_dir_all` 之前从工作区根逐级 canonicalize 已存在的祖先，缺失目录
  才逐级创建，符号链接只有在解析后仍在根内时才允许；受管 worktree 目录本身不允许
  是符号链接。clone 先写独占暂存目录，成功后再原子 rename 发布，崩溃不会留下空
  目标；解析结果越界时只报错、不删除解析后的路径。
- **超时与回收**：每条 git 命令总时限 300 秒；无论正常退出还是超时，都清理 git
  进程组，避免后代进程持有管道让读线程无限阻塞。
- **不 force push**：refspec 固定 `HEAD:refs/heads/<branch>`；禁止 push
  `main`/`master`。
- **输出有界**：stdout / stderr 各 64 KiB，错误信息按 token 与 base64 双重脱敏；
  `git worktree list` 输出被截断时返回错误，不把不完整列表当成功。
- **清理所有权**：创建 worktree 时在 `<repo>/.roostbot/tasks/` 记录 branch + path；
  目录已不存在时，只有记录匹配才 `git branch -D`，否则拒绝删除。


## 错误码语义

错误出口统一在 `crates/roostbot-api/src/error/coding.rs`（AGENTS.md 第 5 条）。
`detail` 是对象时形如 `{"code": "...", "message": "..."}`；字符串 form 只放可读文案。

| 状态码 | `detail.code` | 何时 |
|---|---|---|
| 400 | （字符串） | 仓库名 / 分支名 / task_id / path / HEAD、PR 字段非法；空提交；`http://` 上游；仓库本地配置含不允许的执行 / 传输键；cleanup 时本地分支仍存在但缺所有权记录（worktree / 记录 / 分支都不存在则 200 幂等）。 |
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

## 已知残余风险

- 配置扫描与后续 git 命令是不同进程，仓库是 agent 可写状态；扫描后配置若被
  并发改写，仍存在 TOCTOU。当前依赖「工作区同一时间只有一个写者」的部署假设，
  彻底隔离需要把 Git 元数据移到 agent 不可写的位置（后续工作）。
- 任务所有权记录存放在 `<repo>/.roostbot/tasks/`，能写工作区的 agent 也能改它；
  它是「本 API 创建」的辅助证明，不是对抗恶意 workspace 写者的安全边界。
- commit / push 没有把请求绑定到不可变 Git 对象：提交后重新读 HEAD、推送结果由
  git 输出决定，并发写者仍可能改变最终观测值（不改变授权范围）。

## 测试

契约测试在 `apps/server/tests/api_coding_git.rs`（临时裸仓库 + 假 GitHub，全离网），
断言状态码 + 响应体 + 关键响应头（含 `Content-Type` / `Content-Location`）。
`roostbot-coding` 另有纯函数单测（分支/路径/凭据/符号链接越界/配置拒绝/所有权记录）。
