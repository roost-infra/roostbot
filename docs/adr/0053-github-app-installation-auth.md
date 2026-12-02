# ADR 0053：GitHub App 安装式授权（只做授权）

- **结论**：coding 的 GitHub 凭据增加 GitHub App installation token 路径：
  部署配置 app id + RSA 私钥（env / env 指向的文件），现签 RS256 JWT 换
  installation token，进程内按 installation 缓存并在过期前 5 分钟刷新；PAT
  保留为兼容 / fallback。安装关系复用 `integration_accounts`
  （`provider = github`、`account_ref = workspace_id`），`meta` 记
  `mode = "app"` / `installation_id` / `login` / `repos`（空 = 该 installation
  下全部仓库），不新增表、不落 token。
- **信任模型（代码强制受信 installation 列表）**：
  - 部署用 `ROOSTBOT_GITHUB_APP_INSTALLATION_IDS` 声明**受信 installation**；
    未配置 = app 连接入口关闭（503 `github_app_unconfigured`），配置了也不接受
    列表外的 installation（403 `github_forbidden`）。原因：App id / 私钥是
    部署级的，若接受任意 installation，任何登录用户都能把别的租户的
    installation 绑到自己的工作区，读取其私有仓库（CWE-863）。
    代码强制的是受信 installation 列表；「部署里所有用户属于同一信任域」由部署
    的认证 / 接入边界保证（代码无法验证）。列表不证明用户对 installation 的
    权限；多租户需要下文的 OAuth 安装回调。
  - 撤权：installation 被移出列表后，已有连接也失效（读路径当未连接，
    `installation_for_repo` 不再解析出 installation）。
  - 仓库归属用 `GET /repos/{owner}/{repo}/installation` 反查 installation 并
    比较 id；**不能**把 installation token 的 `GET /repos/{owner}/{repo}` 成功
    当成归属证明（公开仓库不在安装范围也能读成功）。反查 404（App 没装在
    该仓库）统一映射为 403 `github_forbidden`。仓库权限用 PR 列表接口确认
    `Pull requests: read`（只有 `Metadata: read` 不够）。
  - 工作区 `meta.repos` 是 REST 路径与 agent 工具**共用**的仓库范围；工具调用
    不能借 installation token 的可见范围绕出工作区。
- **传输**：GitHub 凭据（App JWT / installation token / PAT）只允许发往 HTTPS；
  明文 `http://` 只放行回环 IP 字面量（`127.0.0.0/8` / `::1`，契约测试 /
  本地假上游）。不接受 `localhost` 等需要解析的主机名（可能被 hosts / 解析器
  指到非回环地址），非回环明文地址在发请求前拒绝。App 传输与只读 PR / 评论
  客户端共用同一条判定；回环明文客户端 `.no_proxy()` 强制直连，客户端构造
  失败按配置错误处理、不回退默认客户端。PAT 也遵守同一运输规则（平台不限制
  PAT 的仓库范围，但不明文发凭据）。
- **代价**：私钥是部署级高价值凭据，必须由 vault / secret 管理注入环境；
  installation token 是短命的，每次进程重启后要重新换一次（多一次上游请求）。
  `jsonwebtoken` 需要 `use_pem` 解析 PEM（新增两个小的传递依赖）。受信
  installation 列表是人工维护的部署配置：App 新装到一个组织后需要更新环境变量
  并重启（单受信租户的代价）。
- **边界**：本 ADR 只覆盖授权 / 连接与 repo 级校验，不包含 clone / worktree /
  commit / push / 开 PR 的写闭环，也不改前端。
- **何时重估**：需要多租户（每个用户把自己的 App 安装到自己的组织）时，改为
  GitHub App OAuth 安装回调，用用户授权换取 installation 的归属证明，再放开
  受信列表；另在需要 cross-instance token 缓存（多副本共享）、或写闭环落地时
  重估。
