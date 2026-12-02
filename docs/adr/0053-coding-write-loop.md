# 0053：Coding 写闭环（clone / worktree / commit / push / PR）

> 结论：在 `roostbot-coding` 里新增本地 git 写操作（clone 到
> `<workspace>/repos/<owner>/<repo>`、任务级 worktree/branch、commit、push、开 PR），
> 由 API 层 `coding/repos/...` 六个接口暴露；凭据经 `GitHubTokenProvider` 抽象，
> 当前实现是工作区 PAT，后续 GitHub App 安装 token 只替换 provider。
> 安全边界沿用 ADR 0018：逐项 argv、路径 canonicalize 在 workspace 内、禁用
> hooks / ext-diff / textconv、输出有界、**不 force push**、禁止 push main/master。
>
> 代价：工作区磁盘会多一份 clone + 每个任务一份 worktree；PAT 模式下权限仍靠用户
> 签发时收窄，平台不做 repo admin；PR 只来自 `roostbot/` 分支，不覆盖"直接改主分支"
> 的工作流；GitHub App 的安装关系与 token 刷新在后续 PR（issue #340 的授权部分）。
>
> 何时重估：需要组织级安装、按 repo 细粒度授权或短期 token 自动刷新时，把
> `GitHubTokenProvider` 切换为安装 token 实现；需要多人并发同一任务时，再把
> worktree 分配收敛到数据库唯一约束。

## 决策

1. **写命令只接受受管 worktree**：commit / push / 开 PR 的 `worktree` 必须位于
   `<workspace>/.roostbot/worktrees/` 下，且是 git 工作树根；分支必须以 `roostbot/`
   开头。主工作树（main / master）不在写路径里。
2. **凭据不进 argv / `.git/config`**：clone / push 的 HTTPS 认证经
   `GIT_CONFIG_KEY_0=http.extraHeader` 注入；子进程 `env_clear()` 后只保留最小变量，
   错误输出按 token 与 base64 双重脱敏。
3. **执行面收窄**：`core.hooksPath=/dev/null`、`core.fsmonitor=false`、`--no-verify`、
   `--no-ext-diff` / `--no-textconv`，clone 加 `--no-recurse-submodules`；stdout /
   stderr 各 64 KiB 上限。
4. **失败可回滚**：clone 失败只删本次半成品目录；`DELETE .../worktrees` 移除本地
   worktree + 分支，**不删远端、不 force push**（远端分支由 PR 生命周期管理）。
5. **PR 是最后一步**：push 后 `POST .../pull-requests` 返回 GitHub 的 number / URL；
   平台不镜像 PR 状态（与 ADR 0041 的 source-of-truth 一致）。

## 接口

- `POST /api/v1/workspaces/{id}/coding/repos/{owner}/{repo}/clone`
- `POST .../worktrees`（`task_id` / 可选 `base_ref` / 可选 `branch`）
- `DELETE .../worktrees`（回滚本地 worktree + 分支）
- `POST .../commit`（`worktree` / `message` / 可选 `paths`）
- `POST .../push`（`worktree`）
- `POST .../pull-requests`（`title` / `body` / `base` / 可选 `head` 或 `worktree`）
- `GET .../status`（clone 状态 + worktree 列表）

契约测试在 `apps/server/tests/api_coding_git.rs`（临时裸仓库 + 假 GitHub，全离网）。
