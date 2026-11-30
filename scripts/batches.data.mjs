// 批次规格的**唯一来源**：gen-batch-docs.mjs 与 gen-progress.mjs 都从这里读。
//
// patterns 是路径正则；叙述部分（目标/约束/验收/风险）是人的决策，
// 所以放在代码里而不是从文档反解析。

/** 每个批次的完整规格。patterns 是路径子串匹配；order 决定文档顺序。 */
export const BATCHES = [
  {
    id: '01',
    slug: 'workspaces-files',
    title: '工作区与文件',
    status: '已完成',
    patterns: [
      /^\/api\/v1\/workspaces(\/home)?$/,
      /^\/api\/v1\/workspaces\/\{workspace_id\}(\/files.*)?$/,
      // 工作区管理类（复制/移动/重排/刷新/事件/授权/批注）归批次 1b

    ],
    goal:
      '让用户拥有"一个能放文件的地方"，并让 HTTP 面能列目录、读、写、删、上传。\n' +
      '文件不建表：磁盘是真相，DB 只记 `root_path`。',
    tables: [
      '`workspaces(id, user_id, name, description, access, root_path, status, created_at, updated_at)`',
      '`workspaces_one_home_per_user`（部分唯一索引：每人一间 home）',
    ],
    constraints: [
      '`root_path` **必须服务端决定**（`<data_dir>/workspaces/<id>`）；请求体里出现该字段要忽略。',
      '所有文件操作走 `roostbot-tools::FileSystem`（异步 trait），复用它的路径校验：拒绝绝对路径、`..`、NUL，canonicalize 后校验前缀（防符号链接逃逸）。',
      '`access` 三值映射到 `SandboxPolicy` 只在 `workspace_fs()` 一处做：`read_only` / `workspace_write` / `full`。',
      '上传 v1 只做单次 JSON（`content_base64`，≤1 MiB），**不做分片**；分片是独立工程。',
      '错误一律对象 detail：`path_invalid` / `write_denied` / `directory_not_empty`。',
    ],
    acceptance: [
      '`POST /workspaces` → 201，`root_path` 由服务端生成',
      '`GET/POST /workspaces/home` 两次返回同一 id（唯一索引生效）',
      '`write → read` 往返一致；`../../etc/passwd` 被拒且错误里不含宿主绝对路径',
      '`read_only` 工作区写入 → 403 `write_denied`；删非空目录 → 409',
    ],
    risks: [
      '不要实现 `/workspaces/quota`——配额已移交 `roost-console`。',
      '本批**没有** `POST /threads`；线程由发消息时创建并挂到 home 工作区。',
    ],
    deps: '无（本批是其它工作区级批次的前置）',
    outOfScope: ['分片上传 5 条', 'move/duplicate/reorder/refresh', 'sandbox/* 11 条（等容器）', 'skills/share-links/artifacts 子路由'],
  },
  {
    id: '01b',
    slug: 'workspace-files-advanced',
    title: '工作区与文件（进阶）',
    status: '未开始',
    patterns: [
      /^\/api\/v1\/workspaces\/\{workspace_id\}\/(duplicate|move|move\/cancel|reorder|refresh|events|file-grant|chart-annotations)$/,
      /^\/api\/v1\/workspaces\/reorder$/,
      /^\/api\/v1\/workspaces\/\{workspace_id\}\/files\/(uploads|download|download-url|resolve)/,
      /^\/api\/v1\/workspaces\/\{workspace_id\}\/artifacts/,
    ],
    goal:
      '把工作区与文件补齐到前端能真正用：分片上传、下载与大文件下载链接、路径解析、' +
      '工作区复制/重排/刷新/事件流、文件授权、图表批注、工作区级制品列表。',
    tables: [
      '`file_uploads(id, workspace_id, path, size_bytes, part_size, parts jsonb, status, created_at)`',
      '`file_grants(token, workspace_id, path, expires_at, created_at)`',
      '`chart_annotations(id, workspace_id, chart_id, payload jsonb, created_at)`',
      '`workspace_events(id, workspace_id, kind, payload jsonb, created_at)`',
    ],
    constraints: [
      '分片上传：`init` 返回 `upload_id` 与 `part_size`；`parts` 必须**按 part 号幂等**（重传同号覆盖）；' +
        '`complete` 前校验**全部 part 到齐且 sha256 一致**，缺片 409 `upload_incomplete`。',
      '`download` 走流式（不要整文件读进内存）；`download-url` 返回**带签名的临时 URL**（有效期 ≤5 分钟），' +
        '签名密钥来自 `SecretBox`，URL 里不出现宿主绝对路径。',
      '`resolve` 把"用户输入的路径"解析成规范形态（相对 workspace root），越界 → 400 `path_invalid`，' +
        '响应只给相对路径。',
      '`duplicate` 复制整棵目录树，**排除 `.agents/`**（记忆不随工作区复制）；单次上限 5 000 文件 / 200 MiB。',
      '`refresh` 只重算体积与文件数（不重建目录），返回 `{files, bytes}`。',
      '`file-grant` 是**只读、限定单文件、带过期**的令牌；不能授予目录、不能写。',
      '`events` 返回工作区变更流（上传/写入/删除/复制），分页用 `?after=`；不做 SSE（用轮询）。',
      '`chart-annotations` 按 `chart_id` 分组，PATCH 语义是整条替换。',
    ],
    acceptance: [
      '分片上传 3 片 → complete → 文件内容与 sha256 一致；缺一片 → 409 upload_incomplete',
      'download 大文件（>8 MiB）不 OOM（流式），Content-Length 正确',
      'download-url 过期后 → 403 `url_expired`；URL 里不含宿主路径',
      'resolve 传 `../../etc/passwd` → 400 且错误里不含宿主路径',
      'duplicate 后新工作区不含 `.agents/`',
      'file-grant 只能读一个文件、过期后 403',
      'events 分页 `after` 正确、`reorder` 改变列表顺序',
    ],
    risks: [
      '分片上传的并发 complete 与重传要防重复合并；用 upload 行做 CAS。',
      '`download-url` 的签名 URL 一旦泄露等同于只读授权，有效期必须短。',
      'chart-annotations 与渠道前端强耦合，字段以契约里的调用点为准。',
    ],
    deps: '批次 1（工作区与文件）+ 批次 4（制品）',
    outOfScope: [
      '分片上传的断点续传（v1 允许客户端重传整片）',
      'files/backup 三条（暂缓：需要对象存储与恢复流程）',
      'workspaces/move 两条（暂缓：跨机器移动依赖批次 11 的 computers）',
      'workspaces/quota（移交 roost-console）',
    ],
  },
  {
    id: '02',
    slug: 'users',
    title: '用户中心',
    status: '已完成',
    patterns: [
      /^\/api\/v1\/users(\/me.*)?$/,
      /^\/api\/auth\/models$/,
      /^\/api\/v1\/auth\/sync$/,
      /^\/api\/v1\/models$/,
    ],
    goal: '用户的资料、偏好、BYOK 密钥、交易权限。其中 BYOK 是"用户自带模型 key"的地基。',
    tables: [
      '`users(id, display_name, avatar_url, plan_tier, created_at, updated_at)`',
      '`user_preferences(user_id, payload jsonb)`',
      '`user_api_keys(user_id, provider, ciphertext, fingerprint)`',
      '`user_trading_permission(user_id, level)`',
    ],
    constraints: [
      '**明文 key 只用于加密一次**，任何日志 / Debug / 错误体 / 响应都不得包含明文。响应只回 `{provider, fingerprint, created_at}`。',
      '`SecretBox` 的 v1 实现必须显式注释「**这不是加密，v1 占位，接 KMS 前不得用于生产**」。',
      '指纹格式统一 `sha256:<hex16>`（带算法前缀，将来换 KMS 时自解释）。',
      '`plan_tier` 从 `users.plan_tier` 读；`GET /v1/models` 的 `locked` 与发消息校验共用同一个取值点。',
    ],
    acceptance: [
      '首次 `GET /users/me` 自动建行；`PUT` 更新资料幂等',
      'preferences 不同用户互不影响',
      'api-keys 列表不含明文、不含密文；`Debug` 也不含',
      '`plan_tier=0` 用户看到 tier 3 的模型是 `locked: true`',
    ],
    risks: ['密钥加密是占位实现，上线前必须换 KMS；这条写在代码注释里而不是只写在文档里。'],
    deps: '无',
    outOfScope: ['avatar（对象存储）', 'portfolio / watchlists（交易域）'],
  },
  {
    id: '02b',
    slug: 'user-center',
    title: '用户中心（进阶）',
    status: '已完成',
    patterns: [
      /^\/api\/v1\/users\/me\/(avatar|portfolio|watchlists|thread-events)/,
      /^\/api\/v1\/users\/me\/preferences$/,
      /^\/api\/v1\/users$/,
      /^\/api\/auth\/sync$/,
    ],
    goal:
      '把用户中心补全：头像、持仓、自选股、线程事件流、偏好重置、用户创建与 auth 同步。' +
      '17 条里 portfolio/watchlists 是交易域的**用户数据**（持仓与关注），不含券商连接。',
    tables: [
      '`portfolio_holdings(id, user_id, symbol, shares, cost_basis, currency, created_at, updated_at)`',
      '`watchlists(id, user_id, name, position, created_at)` + `watchlist_items(id, watchlist_id, symbol, position, note)`',
      '`thread_events(id, user_id, thread_id, kind, payload jsonb, created_at)`',
      'users 表补 `avatar_path text`',
    ],
    constraints: [
      '**持仓不做行情估值**：没有 mark price 时 `market_value` 与 `unrealized_pnl` 返回 null，' +
        '不要用成本价冒充市价（批次 8a 的行情有 `as_of` 才可用）。',
      '自选股 `unique (watchlist_id, symbol)`：重复添加是**幂等 200**，不是 409。',
      '`avatar` 是 base64，≤256 KiB、只接受 png/jpeg；落 `<data_dir>/avatars/<user_id>.<ext>`，' +
        '响应只给 `avatar_url`，不回显文件系统路径。',
      '`DELETE /users/me/preferences` 是**重置为默认**（等于 PUT 一份默认值），不是删行。',
      '`POST /auth/sync` 必须幂等：以 auth 提供的 `sub` 为准 upsert，**不让请求体改 plan_tier**。',
      '`POST /users` 只做 ensure（已存在返回 200），不允许客户端指定 `id` 以外的敏感字段。',
      '`thread-events` 是用户级变更流（thread 创建/回合结束/归档），分页 `?after=`。',
    ],
    acceptance: [
      'PUT 持仓 → GET 列表包含它；symbol 重复创建 → 409 `holding_exists`',
      'GET portfolio 在无行情时 `market_value` 为 null（不是 0）',
      '自选股重复添加 → 200 且列表仍只有一条',
      '自选股条目重排后 GET 顺序正确',
      '头像上传 257 KiB → 413；jpeg/png 均可、其它 415',
      'DELETE preferences 后 GET 返回默认值',
      'auth/sync 两次 → 只有一行、plan_tier 没被请求体改动',
      'thread-events 分页正确、只返回自己的',
    ],
    risks: [
      'portfolio 与批次 12 的 connected-apps 有概念重叠：持仓是用户手填/导入，不来自券商 API。',
      'watchlists 与 market-data 的联动（带价格的自选股）留在批次 8 的行情接口里，本批只存列表。',
    ],
    deps: '批次 2（users/preferences）',
    outOfScope: ['券商连接与真实持仓同步', '自选股的实时报价', '头像裁剪/多尺寸'],
  },
  {
    id: '03',
    slug: 'threads-approvals',
    title: '线程、回合与审批',
    status: '已完成',
    patterns: [/^\/api\/v1\/threads/, /^\/api\/v1\/runs/, /^\/api\/v1\/approvals/],
    goal:
      '对话闭环：线程 / 回合 / item / SSE，以及"agent 想动手先问人"的审批。\n' +
      '事件即真相：`items` 是跨回合历史，SSE 帧只是它的投影。',
    tables: [
      '`threads(id, user_id, title, workspace_id, settings jsonb, next_seq)`',
      '`items(thread_id, item_id, run_id, turn_id, seq, status, kind, payload)`',
      '`runs(id, thread_id, status, error, started_at, finished_at)` + `runs_one_running_per_thread`',
      '`approvals` + `approval_rules`',
    ],
    constraints: [
      '`seq` **每线程无空洞、从 1 开始**（内存与 PG 必须一致）。upsert 不消耗序号。',
      '同线程并发回合靠 `runs_one_running_per_thread` 挡：插入 run 时 `on conflict (id) do nothing`，**不能**裸写（会吞掉唯一冲突）。',
      '违反时返回 409 `turn_in_progress`（对象 detail），不是 503。',
      '审批超时 = 拒绝但 `decision` 区分 `timeout` 与 `deny`；超时清扫由 worker 的 `approval_timeout_sweep` 做，**不要用进程内定时器**。',
      '`approve_always` 落 `approval_rules(thread_id, tool)`：作用域是线程，不是全局。',
    ],
    acceptance: [
      '两轮对话：第二轮请求里带第一轮 user + assistant；`GET /threads/{id}` 的 seq 从 1 连续',
      'SSE 帧序 `turn_started → item_* → turn_completed`，游标 `run:<id>#<seq>`',
      '同线程第二个 POST → 409 `turn_in_progress`',
      'guarded 工具在无人作答时超时 → 回合 Stop、工具未执行、item `decision=timeout`',
    ],
    risks: [
      '拒绝后"回合继续、把拒绝当工具结果回模型"目前做不到：`before_tool` 的 Flow 无法注入结果，需要给引擎加钩子（另开批次）。',
      '跨实例审批靠 DB 1 秒轮询；单实例是 v1 受支持形态。',
    ],
    deps: '依赖批次 1 的 `workspaces`（线程挂在 home 工作区）',
    outOfScope: ['线程重命名/归档/列表（`POST /v1/threads` 等，仍缺）', '审批规则撤销端点'],
  },
  {
    id: '04',
    slug: 'artifacts',
    title: '制品',
    status: '已完成',
    patterns: [/^\/api\/v1\/artifacts/, /^\/api\/v1\/workspaces\/\{workspace_id\}\/artifacts/],
    goal: '工作区里的文件 → 可分享的制品：版本快照、分享码、绑定线程、评论。',
    tables: [
      '`artifacts(id, workspace_id, path, name, code, shared_at, keep_updated, latest_seq, bound_thread_id, origin_thread_id)`',
      '`artifact_versions(artifact_id, seq, entry_path, byte_len, sha256, origin)`',
      '`artifact_comments` / `artifact_reads`',
      '批次 4b：`artifact_comment_messages` / `artifact_comment_reads` / `artifact_left_out` / `artifact_grants`',
    ],
    constraints: [
      '发布 = **快照复制**到 `<data>/artifacts/<id>/<seq>/`，不是引用；之后工作区改文件不影响已发布版本。',
      '`sha256` 相同 → 不新增版本（幂等）；`unshare` 后再次发布**生成新分享码**。',
      '目录制品上限：200 文件 / 50 MiB，超限 400 `artifact_too_large`；`.agents/`、单文件 > 10 MiB、二进制不进快照，记进 left-out。',
      '分享码 8 位 base32，字符集去掉易混字符；不可枚举。',
      'destinations 按 binding → `other_preference.artifact_comment_destination`（beside/creator/new）→ new 解析；没有可用目标时 `configured:false`，**不编造**目标。',
      '`grant` 只允许只读、必须带过期；同一目标重复授权幂等。',
    ],
    acceptance: [
      'publish 产生 version + code；重复 publish 同内容不新增版本',
      'unshare 后旧码失效、再 publish 换新码',
      '非作者改/删评论 → 403；不存在的制品 → 404 对象 detail',
      '评论回复 seq 递增；单条已读幂等且只减少该条的未读',
      'status：有版本 = ready，无版本 = failed `version_missing`；queued-comments 按 `?after=` 分页、跨用户 404',
      'destinations：有/无 binding、有/无 creator、偏好三种取值都解析正确；binding 不可用线程 409 `destination_unavailable`',
      '评论省略 delivery/thread 时按默认目标排队；显式 thread_id 单条覆盖；send 点名评论进本轮上下文并置 sent',
    ],
    risks: ['`artifacts.workspace_id` 的外键在 0009 才补，之前只有裸 uuid。'],
    deps: '依赖批次 1（工作区目录）；binding 依赖批次 3（线程）',
    outOfScope: ['公开访问限流'],
  },
  {
    id: '05',
    slug: 'mcp',
    title: 'MCP（工作区级 + 用户级 + 内置目录）',
    status: '已完成（配置面）',
    patterns: [/^\/api\/v1\/mcp/, /^\/api\/v1\/workspaces\/\{workspace_id\}\/mcp/],
    goal:
      'MCP server 进程跑在用户沙箱里；配置分**工作区级**与**用户级**（跨工作区），内置目录是部署静态清单 + 每用户开关；控制面只存配置、转发、缓存工具清单。',
    tables: [
      '`mcp_servers(scope, workspace_id/user_id, name, transport, command/args/env_refs, url/header_refs, enabled, new_workspaces, tools, tools_synced_at)`：`scope=user` 行 `workspace_id is null`',
      '`mcp_vault_secrets(workspace_id, name, ciphertext, fingerprint)`',
      '`mcp_builtin_enabled(user_id, name, enabled)`：内置服务清单不落库，只有每用户开关',
    ],
    constraints: [
      '密钥**只存引用**：`env_refs` / `header_refs` 里是 secret 名，值在 vault（密文 + 指纹），永不回显；`reveal` 永不做。',
      '`discover` / `probe` / 内置 `tools` 在沙箱未就绪时返回 **503 `sandbox_not_ready`**，**不许伪造工具清单**。',
      '工具清单缓存 10 分钟或配置变更即失效；单作用域 server 上限 20。',
      '`import` 整体原子：任一条非法则全部不落库，返回第一个错误位置。',
      'server 配置变更要撤销该 server 的 `approval_rules`（换进程 = 换能力）。',
      '用户级可见性：工作区列表 = 自有 + `new_workspaces=true` 的用户级（后者 `source:"user"`），同名以自有为准。',
      '`binding` 只接受 vault 里已存在的 secret 名：不存在 → 400 `secret_not_found`；用户级没有独立 vault。',
      '`oauth/start` 无部署配置 → 503 `mcp_oauth_unconfigured`；回调 / token / 刷新不做。',
    ],
    acceptance: [
      'stdio 缺 command / sse 缺 url → 400；非法 name → 400',
      'vault 明文不出现在响应、列表、Debug',
      'discover 返回 503 且带 workspace_id',
      'import 第 3 条非法 → 一条都没落库（工作区级与用户级都要）',
      '`new_workspaces=false` 不出现在工作区列表；`=true` 出现且 `source:"user"`',
      'binding 引用不存在的 secret → 400 `secret_not_found`',
      'builtin 清单不存在 → 200 空列表；tools → 503；oauth/start 未配置 → 503',
      'brokerages 3 条与 reveal 不存在（统一 404）',
    ],
    risks: [
      '执行面（真连、工具注入 ToolSurface、runner 的 `/mcp/call`、内置 tools）要等容器，属 5c。',
      '本仓库 vault 仍是工作区级：用户级 server 的引用只校验"任一工作区存在"，跨工作区解析可能失败。',
    ],
    deps: '依赖批次 1（workspaces 外键）；执行依赖容器（ADR 0011）',
    outOfScope: [
      'brokerages 3 条（券商连接不在本项目范围；路由不存在 → 404）',
      'vault/secrets/{name}/reveal（密钥永不回显）',
      'oauth 5 条：start-pending / upload / callback / disconnect / refresh-schemas（需要三方 OAuth 应用与回调域名）',
    ],
  },
  {
    id: '06',
    slug: 'multi-agent',
    title: '多智能体（bot / room / dm）',
    status: '未开始',
    patterns: [/^\/api\/v1\/bots/, /^\/api\/v1\/rooms/, /^\/api\/v1\/dm/],
    goal: '把"一个人和一个 agent 对话"扩展成"多个 agent 在一个房间里协作"，以及 agent 之间的私信。',
    tables: [
      '`bots(id, user_id, name, role, runtime, model, created_at)`',
      '`rooms(id, owner_id, name, created_at)` + `room_members(room_id, bot_id)`',
      '`dm_threads / dm_contacts / dm_invites`',
    ],
    constraints: [
      'bot 是**持久身份**，线程是它的会话；不要用线程代替 bot。',
      '房间消息走 thread/turn/item 协议，不另起一套事件流。',
      'dm 的每段对话是一条 thread，`parent_thread_id` 不用来表达 DM。',
      '与 `subagents`（引擎内的临时子代理）区分开：bot 是用户可见的、持久的。',
    ],
    acceptance: [
      '建 bot → 建 room → 拉 bot 进 room → 发消息 → 成员能看到 item 流',
      'dm：邀请 → 接受 → 双向发消息；被拉黑后发送 403',
    ],
    risks: ['房间并发回合的准入粒度（每房间还是每 bot）需要先定。'],
    deps: '依赖批次 3（线程）；引擎的子代理能力（ADR 0006）',
    outOfScope: ['群公告/置顶', 'bot 市场'],
  },
  {
    id: '06b',
    slug: 'bot-identity',
    title: 'bot 身份层（对齐 dsalpha）',
    status: '未开始',
    patterns: [],
    goal:
      '把 bot 从"产品对象"补成 dsalpha 的**会话层身份**：bot 拥有 persona/model/tools/approval/' +
      'memory_scopes，线程挂在 bot 上，每个回合由 resolver 决定"以谁的身份跑"。' +
      '（dsalpha `112_bots_rooms.py` 头注释：the identity layer over threads。）',
    tables: [
      'bots 补列：workspace_id, persona, avatar, provider, skills, tools_allow, tools_deny, approval, memory_scopes, status, primary_thread_id, created_by',
      'threads.bot_id（可空；回填：每个工作区一个 analyst，Home 归 Chief of Staff）',
    ],
    constraints: [
      '**resolver 是每回合入口**：线程有 bot 用它；否则用工作区默认 bot；Home 用懒创建的 Chief of Staff；' +
        '都没有 → None（legacy 行为，不报错）。',
      'bot 决定回合的 model / ToolSurface（allow/deny）/ 审批档（ask|edits|auto|full）/ 记忆范围，' +
        '**不是只挂在列表里给人看**。',
      '`status = paused` 时发送 409 `bot_paused`，线程仍可读（照 dsalpha resolver 的语义）。',
      'legacy 线程第一次被读到时**盖一次** bot_id，之后不再写（避免每回合一次写）。',
      'tools_allow 为空 = 不限制；非空 = 只允许这些；tools_deny 永远优先。',
      'approval 档位映射到现有 ApprovalGate：ask=全部 guarded 工具都要批，edits=只批写，auto/full=不批。',
    ],
    acceptance: [
      '新建线程后 threads.bot_id 非空且指向该工作区默认 bot',
      'PATCH bot 改 model → 下一回合真的用新模型',
      'tools_deny 含 write_file → ToolSurface 里没有它',
      'approval=full → 写文件不产生审批 item；approval=ask → 产生',
      'paused bot 的线程发送 → 409 bot_paused，GET 仍 200',
      '老线程（无 bot_id）首次读取后被盖一次，第二次不再写',
    ],
    risks: [
      '回合装配被 bot 覆盖后，模型不可变语义要重新表述：线程的 model 与 bot 的 model 谁优先要写清。',
      '审批档位从全局配置迁到 bot 级，会影响既有 ROOSTBOT_GUARDED_TOOLS 的行为。',
    ],
    deps: '批次 6（bots/rooms/dm）+ 批次 3（审批）+ 批次 8b（记忆范围）',
    outOfScope: ['真实 SubAgentSpawner（批次 6c）', 'bot 市场'],
  },
  {
    id: '07',
    slug: 'automations',
    title: '自动化',
    status: '未开始',
    patterns: [/^\/api\/v1\/automations/],
    goal: '定时或事件触发的任务：到点自动开一个回合/给 bot 派活。',
    tables: ['`automations(id, user_id, target_kind, target_id, cron, prompt, enabled, next_run_at)`'],
    constraints: [
      '调度权威在数据库（`next_run_at` + `SKIP LOCKED` 认领），不在进程内存。',
      '每次触发要么落一条 `runs`，要么写 `jobs`；不要直接在线程里跑。',
      '必须有"连续失败自动停用"的熔断，否则一个坏 cron 会烧穿配额。',
    ],
    acceptance: ['建自动化 → 下一分钟触发一次 → runs 里有记录', '停用后不再触发', '连续失败 3 次自动停用'],
    risks: ['依赖批次 3 的回合创建；cron 解析需要引依赖或手写（建议手写最小子集）。'],
    deps: '批次 3（线程/回合） + 批次 6（bot 目标）',
    outOfScope: ['事件触发的复杂编排（v1 只做定时）'],
  },
  {
    id: '08',
    slug: 'market-memory',
    title: '行情、记忆与技能',
    status: '未开始',
    patterns: [
      /^\/api\/v1\/market/, /^\/api\/v1\/memo/, /^\/api\/v1\/memory/,
      /^\/api\/v1\/knowledge/, /^\/api\/v1\/skills/, /^\/api\/v1\/insights/,
      /^\/api\/v1\/research/, /^\/api\/v1\/news/,
      // 工作区级技能
      /^\/api\/v1\/workspaces\/\{workspace_id\}\/skills/,
    ],
    goal:
      '行情数据代理（外部转发 + 缓存）、跨回合记忆（挂载点模型）、用户/工作区级技能。\n' +
      '记忆与技能**不引入新工具**：模型用普通 read/write 访问 `.agents/*` 挂载点。',
    tables: [
      '`memory_entries(user_id, workspace_id, path, content, updated_at)`（或对象存储）',
      '`skills(id, user_id, workspace_id, name, content)`',
    ],
    constraints: [
      '行情只是**代理 + 缓存**，不做自己的行情库；限流与退避在这一层做。',
      '记忆挂载 `CompositeFs`：`.agents/user/` 与 `.agents/workspace/`，按最长前缀路由到不同后端。',
      '`CompositeFs` **每请求按 principal 构造**，禁止缓存到 `AppState` 跨请求（会串用户）。',
      '记忆容量：单条 256 KiB、user 层总计 8 MiB；超限明确报错，不要静默截断。',
      '写记忆要过工作区 `access` 策略（`read_only` 时禁止写）。',
    ],
    acceptance: [
      '行情接口在数据源不可用时返回 503 且不返回陈旧数据（或明确标注 as-of）',
      '写 `.agents/user/a.md` → 新线程里 read 得到；另一用户读不到',
      '超过 8 MiB 写入被拒且错误可读',
    ],
    risks: [
      'skills 的正确顺序是先有 `CompositeFs`，否则路径/容量/安全逻辑要写两遍。',
      'ts 语义：行情缓存命中率与新旧程度的可观测性要先定。',
    ],
    deps: '批次 1（工作区）+ 批次 3（线程）',
    outOfScope: ['向量检索 / embedding', 'memo 的 PDF 抽取与索引重建', '跨用户共享记忆'],
  },
  {
    id: '09',
    slug: 'integrations',
    title: '支线集成（无需外部账号）',
    status: '已完成',
    // 9a 只含"不需要外部账号"的部分；需要三方账号的模块归批次 12。
    patterns: [
      /^\/api\/v1\/(public|share-links|features|keys|providers|subagents)/,
      /^\/api\/v1\/workspaces\/\{workspace_id\}\/share-links/,
    ],
    goal: '外部渠道与生态集成：微信、插件、OAuth 应用、Claude Code 桥接、分享、日历、计费。',
    tables: ['按集成各自建表；v1 只有 `share_links` 与 `connected_apps` 需要持久化'],
    constraints: [
      '所有外部凭据与 `user_api_keys` 同等级处理：密文 + 指纹，永不回显。',
      '外部回调必须验签；没有验签的 webhook 一律 401。',
      '`claude-code` 侧的 CLI 调用在沙箱内执行，不在控制面起进程。',
      '计费相关端点归 `roost-console`，这里只做转发，不建计费表。',
    ],
    acceptance: ['一条真实端到端（例如分享链接匿名可读、撤销后 404）', '外部凭据不出现在任何响应'],
    risks: ['这一批高度依赖三方文档与账号，成本最不可控；建议按需单独开批次。'],
    deps: '批次 1–5 全部 + 容器（claude-code）',
    outOfScope: ['orders/portfolio/trading-permission（券商域，待确认）'],
  },

  {
    id: '10',
    slug: 'container-exec',
    title: '容器与执行面',
    status: '进行中（provider 层已完成）',
    patterns: [
      // 执行面：工作区起停 + 沙箱运维（不含电脑产品层）
      /^\/api\/v1\/workspaces\/\{workspace_id\}\/(start|stop)$/,
      /^\/api\/v1\/workspaces\/\{workspace_id\}\/sandbox\/(stats|packages|preview-url|preview-health)$/,
    ],
    goal:
      '把 agent 从"只能读写文件"变成"能跑命令、能跑代码"。' +
      'provider 层（docker/daytona/local）已于 sandbox-providers 分支落地；' +
      '本批做**接线**：run_command 工具、长命令交棒、沙箱 HTTP 接口。',
    tables: [
      '`command_jobs(id, thread_id, run_id, turn_id, argv, started_at, ended_at, exit_code, stdout_tail, status)`',
      '`sandboxes(workspace_id, provider_kind, handle_id, state, last_seen_at)`（可与 computers 合并，见批次 11）',
    ],
    constraints: [
      'provider 只管"机器从哪来"，工具层只认 `ExecServer`（薄接口）；两者不能混。',
      '`run_command` 收 **shell 字符串**（容器内 `/bin/bash -lc`），argv 版留内部 API；' +
        '安全靠 `ExecPolicy` + 审批，不靠"不给 shell"（dsalpha 的 bash 也是 shell 串）。',
      '**长命令必须交棒**：等待上限（默认 300s）到了就写 `command_jobs`，工具立刻返回，' +
        'worker 的 watcher 结束后把输出回写成 item。否则一条 `npm install` 会卡死回合。',
      '**mount_guard**：命令若触达 `.agents/**`（记忆/技能挂载点）直接拒绝，' +
        '提示改用文件工具——否则沙箱写入会绕过 CompositeFs 的容量与越权检查。',
      'docker 默认 provider；`local` 默认拒绝，需 ROOSTBOT_ALLOW_LOCAL_EXEC=1 且逐命令过 ExecPolicy。',
      '`run_command` 必须在 `ROOSTBOT_GUARDED_TOOLS` 默认集合里（审批先行）。',
      '超时要在 provider 侧终止（docker kill / sandbox stop），不能只 drop future。',
    ],
    acceptance: [
      '建工作区 → 起容器 → run_command 返回 exit_code/stdout/stderr',
      '`ls -la | head`、`cd x && npm test` 这类 shell 组合能跑',
      '危险命令触发审批，拒绝后工具未执行',
      '超过等待上限的命令转 job 并立即返回 job_id；worker 结束后 item 里能看到输出',
      '命令里出现 `.agents/user/x` → 拒绝并提示走文件工具',
      '容器超时被杀，回合能继续（工具失败回模型）',
    ],
    risks: [
      '交棒机制是新东西：job 与回合的生命周期、取消语义都要定清楚（取消回合是否杀 job）。',
      'Daytona 无 Rust SDK，只能按 REST 抄 Python SDK 的端点；字段变更需回归。',
      'mount_guard 只能做字符串/路径检查，绕过（如 base64 解码后写）挡不住——文档要写明这是"防误写"不是"安全边界"。',
    ],
    deps: '批次 1（工作区）+ 批次 3（审批）+ feat/sandbox-providers（已合并）',
    outOfScope: ['PTC（沙箱内跑模型生成的 Python）', 'desktop / noVNC', 'browser runtime', 'preview proxy', '磁盘度量'],
  },
  {
    id: '11',
    slug: 'computers',
    title: '电脑（Computer 产品层）',
    status: '未开始',
    patterns: [
      /^\/api\/v1\/computers/,
      /^\/api\/v1\/workspaces\/\{workspace_id\}\/sandbox\/browser/,
      /^\/api\/v1\/claude-code/,
      /^\/ws\/v1\//,
    ],
    goal:
      '把"一台机器"做成用户可见的产品对象（1 台机器:N 个工作区，见 ADR 0014）：创建/启停/回收、主机器、always-on、' +
      '资源档位、桌面会话、ssh 自带机、claude-code 的机器绑定。',
    tables: [
      '`computers(computer_id, user_id, kind, provider_ref, name, is_primary, status, resource_tier, is_always_on, root_dir, provider_config jsonb, last_activity_at, stopped_at, …)`',
      '唯一索引：`(kind, provider_ref) where status<>deleted`、`(user_id) where is_primary and status<>deleted`',
      '`workspaces.computer_id`（0015 回填，null = 控制面本地）',
    ],
    constraints: [
      'provider 层只实现"机器从哪来"；computer 是产品对象，两者不能混（见 ADR 0014）。',
      '`provider_ref` / `provider_config` 是内部字段，**任何响应都不得回显**（含凭据引用）。',
      '主机器唯一；切换 primary 用 CAS，不是先删后建。',
      'always-on 按人计数并受 tier 限制；超限 409 `always_on_quota`。',
      '回收（stop/archive）不删卷；`delete` 才是销毁，且要先解绑工作区。',
      '桌面（noVNC/截图）放到 11b，先做生命周期与文件/exec。',
    ],
    acceptance: [
      '建机器 → 建工作区（落在该机器）→ 读写文件走 provider 而非本地路径',
      '同一供应商沙箱不能绑两台机器（唯一索引）',
      'stop 后 start，工作区文件仍在',
      '切换主机器后，新工作区默认落在新主机器',
    ],
    risks: [
      'provider_ref 的生命周期与供应商侧可能漂移（沙箱被平台回收），需要 reconcile。',
      '桌面相关依赖 noVNC 与端口代理，成本独立评估。',
    ],
    deps: '批次 10（执行面/Provider） + feat/sandbox-providers',
    outOfScope: ['机器组（一用户多机并行）', '跨机器迁移工作区（move 另算）'],
  },

  {
    id: '12',
    slug: 'external-integrations',
    title: '外部集成（除 claude-code）',
    status: '未开始',
    patterns: [
      /^\/api\/v1\/wechat/,
      /^\/api\/v1\/oauth/,
      /^\/api\/v1\/connected-apps/,
      /^\/api\/v1\/calendar/,
      /^\/api\/v1\/plugins/,
      /^\/api\/v1\/marketplace/,
      /^\/api\/v1\/page-plugins/,
      /^\/api\/v1\/content-desk/,
      /^\/api\/v1\/billing/,
    ],
    goal:
      '把需要外部账号的集成做成"有配置就通、没配置就诚实 503"的控制面。' +
      '范围：微信扫码绑定、OAuth（含 Claude 登录回调）、连接应用、财报日历、' +
      '插件安装/启停/导出、市场、页面插件、内容台、计费查询。' +
      'claude-code 的机器绑定不在本批（属批次 11）。',
    tables: [
      '`integration_accounts(user_id, provider, account_ref, ciphertext, fingerprint, status, created_at)`（微信 / OAuth / 连接应用共用）',
      '`plugins(id, user_id, workspace_id, name, version, manifest jsonb, enabled, installed_at)`',
      '`page_plugins(id, user_id, plugin_id, enabled, config jsonb)`',
      '`content_desk_state(user_id, payload jsonb)`（v1 单行 upsert）',
    ],
    constraints: [
      '**没配置就 503 `integration_unconfigured`，绝不返回假成功或空数组**；' +
        '上游地址与凭据全部来自配置（`ROOSTBOT_<PROVIDER>_BASE_URL` / `_CLIENT_ID` / `_SECRET`）。',
      '外部凭据与 `user_api_keys` 同级：密文 + 指纹，永不回显；响应只给 `account_ref` 与状态。',
      '所有 webhook / callback **必须验签**；没有验签或验签失败一律 401（含 `oauth/*/callback`）。',
      '第三方调用要有超时与退避；429 按 `Retry-After` 冷却，窗口内不再打上游（照批次 8a 的做法）。',
      '`billing/*` 只转发 `roost-console`（`ROOSTBOT_CONSOLE_BASE_URL`），**不建计费表**。',
      '插件的 `manifest` 需要严格 schema（name/version/tools[]），非法清单 400 `invalid_manifest`；' +
        '插件工具只有 `enabled` 时才进 ToolSurface。',
      '`plugins/{name}/sse-upgrades` 是流式升级日志：未实现时返回 501，不要伪造进度。',
    ],
    acceptance: [
      '未配置微信 → GET /wechat/status 返回 configured=false，POST /wechat/qrcode 503',
      'OAuth callback 缺签名 → 401；签名正确但 state 不匹配 → 400 `invalid_state`',
      '连接应用列表不含任何密文/凭据；删除账号后列表少一条',
      '插件上传非法 manifest → 400 invalid_manifest；合法 → 201 且 GET 列表可见',
      '插件 enabled=false 时其工具不出现在 ToolSurface',
      'GET /billing/roost 在未配 console 时 503；配了则转发并原样返回',
      '所有集成路由在 `features` 里按配置反映可用性',
    ],
    risks: [
      '微信扫码登录有真实账号依赖，测试只能靠假上游（扫码轮询状态机要单独测）。',
      '插件工具进 ToolSurface 会扩大攻击面：manifest 里的命令/URL 必须过策略与审批。',
      'OAuth 的 device flow 与 callback 两条路径状态机不同，别混用。',
    ],
    deps: '批次 2（用户/密钥）+ 批次 5（工作区级配置）+ 批次 9a（features 开关）',
    outOfScope: ['claude-code 的机器绑定与登录流程（批次 11）', '真实第三方账号的联调', '计费逻辑本体（roost-console）'],
  },
];
