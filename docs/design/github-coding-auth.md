# GitHub coding 连接与 App 安装授权（#181 / #340）

> 状态：**已实现**（GitHub App 只做授权；写闭环见后续 issue）。
> 路由真相：`crates/roostbot-api/src/routes/coding.rs` 的 `ROUTES`；
> 领域实现：`crates/roostbot-api/src/coding.rs` + `crates/roostbot-coding/src/app.rs`；
> 决策记录：`docs/adr/0045-github-coding-connector.md`、
> `docs/adr/0053-github-app-installation-auth.md`。

## 1. 两种连接方式

连接按**工作区**存：`integration_accounts(provider = "github",
account_ref = <workspace_id>)`，一个工作区一份连接。响应只回
`connected / mode / login`，永不回显 token / 私钥。

| `mode` | 凭据 | 落库内容 | 仓库范围 |
|---|---|---|---|
| `pat`（默认、兼容路径） | 用户提供的 PAT / OAuth token | `SecretBox` 封装后的 token | 由 GitHub token 自身决定；平台不限制 |
| `app` | 部署级 GitHub App 私钥换 installation token | `installation_id` / `login` / `repos`；**不落 token** | `repos` 非空时只允许列出的仓库；空 = 该 installation 下全部仓库 |

`PUT .../connection` 请求体：

```jsonc
// PAT
{ "token": "ghp_…" }                    // mode 省略或 "pat"
// GitHub App（installation_id / repo 任意给一个）
{ "mode": "app", "installation_id": 42 }
{ "mode": "app", "repo": "acme/app" }   // 反查 installation 并记单仓范围
```

## 2. GitHub App 部署配置

| 环境变量 | 必填 | 说明 |
|---|---|---|
| `ROOSTBOT_GITHUB_APP_ID` | 配 App 时必填 | GitHub App id（正整数；`0` 视为配置错误，启动即按未配置处理）。 |
| `ROOSTBOT_GITHUB_APP_PRIVATE_KEY` | 二选一 | PEM 内容（可由 vault 注入；支持一行 `\n` 写法）。 |
| `ROOSTBOT_GITHUB_APP_PRIVATE_KEY_PATH` | 二选一 | PEM 文件路径。两项都配时优先直接内容。 |
| `ROOSTBOT_GITHUB_APP_INSTALLATION_IDS` | 配 App 时必填 | **受信 installation id 列表**（逗号分隔）。未配置 = app 连接入口关闭。 |
| `ROOSTBOT_GITHUB_API_BASE_URL` | 否 | 与只读连接器共用；默认 `https://api.github.com`。 |

App id / 私钥只配一半、私钥无法解析、installation 列表不是正整数时：App 模式
关闭并 warn，不影响 PAT 与启动。私钥 / JWT / installation token 都不进
`Debug`、日志与错误消息。

## 3. 信任模型（安全不变量）

1. **受信 installation**：App 凭据是部署级的，连接只接受
   `ROOSTBOT_GITHUB_APP_INSTALLATION_IDS` 里的 installation。未配置列表 →
   503 `github_app_unconfigured`；列表外的 installation → 403
   `github_forbidden`，且**在写连接之前**拒绝。否则任意登录用户都能把别的
   租户的 installation 绑到自己的工作区，读取其私有仓库（CWE-863）。
   代码强制的是受信 installation 列表；「部署里所有用户属于同一信任域」由部署
   的认证 / 接入边界保证（代码无法验证）。列表**不**证明用户对 installation 的
   权限，也不做多租户隔离；多租户需要 GitHub App OAuth 安装回调（见 ADR 0053
   「何时重估」）。
2. **撤权**：installation 从受信列表移除（或列表整体关闭）后，**已有连接也
   失效**：读路径把行当作未连接（409 `github_not_connected`），
   `installation_for_repo` 也不再解析出 installation。不能因为 GitHub 侧安装
   仍有权限就继续访问。
3. **仓库归属**：给了 `repo` 时必须证明它属于该 installation——用
   `GET /repos/{owner}/{repo}/installation` 反查 installation 并比较 id。
   installation token 的 `GET /repos/{owner}/{repo}` 200 **不能**当归属证明：
   公开仓库即使不在安装范围也能匿名读成功。归属成立后，再用 installation
   token 调 PR 列表确认产品真正需要的 `Pull requests: read` 权限——只给了
   `Metadata: read` 的安装读仓库元数据也会成功，但 PR 列表会 403。
   反查 404（App 没装在该仓库）统一映射为 403 `github_forbidden`。
4. **仓库范围两处一致**：工作区 `meta.repos` 同时约束 REST 路径与 agent 工具
   （`github_pr_read` / `github_pr_comment`）。工具调用里的 `repo` 参数不能借
   installation token 的可见范围绕出 `meta.repos`；越界返回工具错误
   `github_repo_out_of_scope`。空 `repos` 表示"installation 全仓"（或 PAT），
   `RepoScope` 对空范围短路为不限制；再次连接同一 installation 的指定仓库时
   保留空列表，不能收窄。
5. **明文传输**：GitHub 凭据（App JWT / installation token / PAT）只允许发往
   HTTPS；`http://` 仅放行**回环 IP 字面量**（`127.0.0.0/8` / `::1`，供契约
   测试与本地假上游）。不接受 `localhost` / `*.localhost` 等需要解析的主机名
   （hosts / 解析器可能把它指到非回环地址）；非回环明文基地址在发请求前
   返回错误。判断放在共用位置（`crates/roostbot-coding/src/github.rs`），
   App 传输与只读 PR / 评论客户端**同一条规则**，避免两处分叉。回环明文
   客户端构造时 `.no_proxy()` 强制直连（HTTPS 仍走部署代理）；客户端构造
   失败返回错误，不回退到默认客户端。

## 4. 错误码

| HTTP | `detail.code` | 场景 |
|---|---|---|
| 503 | `github_app_unconfigured` | 部署没配 App 凭据（启动时配置非法也按未配置处理），或没配受信 installation 列表。未配置场景返回固定说明，不暴露启动配置细节；只有运行时直接映射 `CodingError::AppConfig`（例如明文基地址被拒）才保留原始说明。 |
| 403 | `github_forbidden` | installation 不在受信列表；仓库不属于该 installation（GitHub 反查 installation 返回 404 也统一成 403）；installation token 无仓库权限。 |
| 409 | `github_not_connected` | 没连接，或仓库不在工作区 App 连接的 `repos` 范围内。 |
| 502 | `github_unavailable` / `github_invalid_response` | 上游不可用 / 回包形状不对。 |

GitHub 主限流（`x-ratelimit-remaining: 0`）与二级限流（403 且带
`Retry-After`，或 message 里声明 secondary rate limit / abuse detection）都
映射成 429 `Retry-After`；installation token 被 GitHub 撤销（401）时只清掉
**本次被拒的那个 token**（并发请求已换新时不误删），下一次重新签发。

工具面用 coded error 表达同一语义：`github_repo_out_of_scope`（仓库不在工作区
范围）、`github_forbidden`、`github_unauthorized`、`github_rate_limited`、
`github_unavailable`。

## 5. 读路径与工具装配

- REST 读/写/评论/task 都走 `require_connection_for_repo`：app 连接按
  `meta.repos` 收窄，越界是 409。
- agent 回合装配时，`coding::attach` 把连接的仓库范围注入两个工具；工具在解析
  `repo` 后先校验范围，再发上游请求。
- 连接读取失败只降级为"本回合少两个工具"，不拦回合。

## 6. 未覆盖 / 后续

- clone / worktree / commit / push / 开 PR 的写闭环（后续 issue）；本阶段
  `installation_for_repo` 已给写闭环留了"按 workspace + repo 解析 installation"
  的入口。
- 多租户安装回调；cross-instance token 缓存。
- 前端：`web/` 无改动，`contract/api-contract.json` 里还没有 coding 调用点；
  本阶段契约由 `apps/server/tests/api_coding.rs` 固定。
