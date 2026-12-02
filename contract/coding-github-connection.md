# coding / GitHub 连接契约（`/api/v1/workspaces/{workspace_id}/coding/github`）

- 相关：issue #181 / #340、`crates/roostbot-api/src/routes/coding.rs`、
  `crates/roostbot-api/src/coding.rs`、`crates/roostbot-coding/src/app.rs`。
- 完整设计 / 信任模型 / 仓库范围规则：`docs/design/github-coding-auth.md`。
- 前端状态：`web/` 与 `contract/api-contract.json` 目前没有 coding 调用点；
  本契约由 `apps/server/tests/api_coding.rs` 固定，属于**行为参考**，不是前端
  硬预算。

## 1. 连接（`GET|PUT|DELETE .../github/connection`）

响应 `ConnectionView`：

```jsonc
{
  "connected": true,
  "workspace_id": "01a2…",
  "login": "acme-bot",
  "mode": "app"        // "pat" | "app"；未连接时不返回
}
```

`PUT` 请求体：

```jsonc
{ "token": "ghp_…" }                                  // PAT（mode 省略或 "pat"）
{ "mode": "app", "installation_id": 42 }              // 整个 installation（repos = []）
{ "mode": "app", "repo": "acme/app" }                 // 反查 installation，记单仓范围
{ "mode": "app", "installation_id": 42, "repo": "acme/app" }
```

- 一个工作区一份连接（`integration_accounts`，`account_ref = workspace_id`）。
- `app` 连接不落 token / 私钥；`meta.repos` 空 = installation 下全部仓库。
- 同一 installation 再连指定仓库时保留已有范围；已有「全仓」连接添加仓库后仍是
  全仓（不能收窄成单仓）。
- installation 从 `ROOSTBOT_GITHUB_APP_INSTALLATION_IDS` 移除后，已有连接按
  「未连接」处理（读路径 409、`installation_for_repo` 不再解析出 installation）。

## 2. 错误码（app 相关）

| HTTP | `detail.code` | 触发条件 |
|---|---|---|
| 503 | `github_app_unconfigured` | 部署没配 App id / 私钥（启动时配置非法也按未配置处理），或没配受信 installation 列表。未配置场景返回固定说明，不暴露启动配置细节；运行时直接映射 `CodingError::AppConfig`（例如明文基地址被拒）才保留原始说明。 |
| 403 | `github_forbidden` | installation 不在部署受信列表；仓库不属于该 installation（GitHub 反查 installation 返回 404 也统一成 403）；installation token 无仓库权限。 |
| 409 | `github_not_connected` | 没连接；installation 已被移出受信列表；或目标仓库不在该工作区 App 连接的 `repos` 范围内。 |
| 400 | （字符串 detail） | `mode` 非法、app 模式既没给 `installation_id` 也没给 `repo`、repo 格式不对。 |

受信 installation 列表与仓库归属检查都在**写连接之前**完成；被拒绝的请求不会
留下连接行。response 永不回显 token / 私钥 / JWT。

## 3. 仓库范围

- REST 路径（列 PR / 读详情 / 评论 / task）都对 app 连接做 `meta.repos` 检查；
  越界与"未连接"同形：409 `github_not_connected`。
- agent 工具 `github_pr_read` / `github_pr_comment` 使用**同一份范围**；工具参数
  里的 `repo` 越界返回 coded error `github_repo_out_of_scope`。
