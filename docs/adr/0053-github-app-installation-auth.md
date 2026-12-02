# ADR 0053：GitHub App 安装式授权（只做授权）

- **结论**：coding 的 GitHub 凭据增加 GitHub App installation token 路径：
  部署配置 app id + RSA 私钥（env / env 指向的文件），现签 RS256 JWT 换
  installation token，进程内按 installation 缓存并在过期前 5 分钟刷新；PAT
  保留为兼容 / fallback。安装关系复用 `integration_accounts`
  （`provider = github`、`account_ref = workspace_id`），`meta` 记
  `mode = "app"` / `installation_id` / `login` / `repos`（空 = 该 installation
  下全部仓库），不新增表、不落 token。
- **代价**：私钥是部署级高价值凭据，必须由 vault / secret 管理注入环境；
  installation token 是短命的，每次进程重启后要重新换一次（多一次上游请求）。
  `jsonwebtoken` 需要 `use_pem` 解析 PEM（新增两个小的传递依赖）。
- **边界**：本 ADR 只覆盖授权 / 连接与 repo 级校验，不包含 clone / worktree /
  commit / push / 开 PR 的写闭环，也不改前端。
- **何时重估**：需要 cross-instance token 缓存（多副本共享）、GitHub App
  OAuth 安装回调、或写闭环落地时。
