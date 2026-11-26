# Postgres 集成冒烟：0001–0007 与连库端到端

- 日期：2026-11-27
- 主干：`fc6b18b`（`main`，工作区另有未提交的 `contract/coverage-budget.json`）
- 脚本：[`scripts/pg-smoke.sh`](../../scripts/pg-smoke.sh)（可重复执行）
- 结论：**七个迁移在空库上全部按序 apply，幂等重启无重复 apply；端到端的读接口、
  回合、SSE、runs 终态都通，但 4 条断言失败**（2 条外键缺失、历史丢首条、409 失效），
  另有 2 条 PG 独有的实现差异。失败项是**应用层/迁移缺陷**，本次未改代码（原因见 §7）。

## 1. 环境

| 项 | 值 |
| --- | --- |
| 宿主机 | macOS（Apple Silicon） |
| Docker | 27.3.1（Docker Desktop，Linux VM） |
| 镜像 | `postgres:16-alpine`，容器内 `PostgreSQL 16.16 on aarch64-unknown-linux-musl` |
| 库端口 | `127.0.0.1:55432` → 容器 `5432` |
| API 端口 | `127.0.0.1:18080` |
| 迁移执行方式 | `apps/server` 启动时 `sqlx::migrate!("./migrations")`，不手写迁移逻辑 |
| psql | **宿主机没有 psql**，全部 SQL 走 `docker exec <container> psql` |
| 模型 | `models.json` 的默认 `echo`（provider `local`），不需要外部密钥 |

> 第一次起库时 Docker Desktop 的 Linux VM 已停止（`com.docker.virtualization`
> 不存在，VM 日志 `Power down`），`docker ps` 挂起；重启 Docker Desktop 后恢复。
> 与本次验证对象无关，记录在此避免误判。

## 2. 迁移清单与实际 apply 顺序

空库首次启动，`_sqlx_migrations` 实际内容（`execution_time` 是首次 apply 的耗时）：

| version | description | success | execution_time |
| --- | --- | --- | --- |
| 1 | init | t | 25.3 ms |
| 2 | items | t | 6.9 ms |
| 3 | thread seq | t | 4.4 ms |
| 4 | workspaces | t | 7.9 ms |
| 5 | users and preferences | t | 11.6 ms |
| 6 | artifacts | t | 13.8 ms |
| 7 | mcp | t | 6.2 ms |

- 顺序是 sqlx 按文件名数字前缀排序的 `1..7`，**没有出现**"0004 晚于 0006/0007
  导致 `workspaces` 不存在"的问题。`0004` 在 `0006`/`0007` 之前，`mcp_servers`
  与 `mcp_vault_secrets` 的 `workspace_id` 外键都能建出来。
- 重启服务再跑一次：日志只有 `relation "_sqlx_migrations" already exists, skipping`
  与「数据库就绪」，`_sqlx_migrations` 仍是 7 行、版本仍是 `1,2,3,4,5,6,7`，
  没有重复 apply，也没有「迁移失败」。
- `cargo run -p roostbot-server -- --dump-routes` 正常（编译期嵌入迁移，不需要库）。

### 数据库对象核对

17 张表（含 `_sqlx_migrations`），16 张业务表：`threads`、`runs`、`events`、`jobs`、
`items`、`workspaces`、`users`、`user_preferences`、`user_api_keys`、
`user_trading_permission`、`artifacts`、`artifact_versions`、`artifact_comments`、
`artifact_reads`、`mcp_servers`、`mcp_vault_secrets`。

三个关键索引都在：

```text
public | items_thread_seq            | index | items
public | runs_one_running_per_thread | index | runs
public | workspaces_one_home_per_user| index | workspaces
```

`pg_constraint` 里 13 条外键。任务点名的几条：

| 期望外键 | 实际 |
| --- | --- |
| `items.thread_id → threads` | ✅ `items_thread_id_fkey` |
| `artifacts.bound_thread_id → threads` | ✅ `artifacts_bound_thread_id_fkey` |
| `mcp_servers.workspace_id → workspaces` | ✅ `mcp_servers_workspace_id_fkey` |
| `artifacts.workspace_id → workspaces` | ❌ **不存在** |
| `approval_rules.thread_id → threads` | ⚠️ 主干没有 `approval_rules` 表；`0008_approvals.sql` 只在 `feat/batch3-approvals` 分支，本次无法验证 |

另外 `threads.workspace_id` 也没有外键（0003 建列时 0004 还不存在）。

## 3. 端到端（连库，`store: postgres`）

所有请求带 `Authorization: Bearer t`（脚本里是 `Bearer smoke`）。

### 3.1 读接口

| 请求 | 实际结果 |
| --- | --- |
| `GET /health/ready` | `{"status":"ready","store":"postgres"}` |
| `POST /workspaces {"name":"smoke"}` | **201**，`id=01a218aa-…`，`root_path=<data_dir>/workspaces/<id>`，`quota.storage_bytes=5368709120` |
| `GET /workspaces` | `{"items":[…刚建的工作区…],"next_cursor":null}` |
| `GET /users/me` | `{"id":"user-t","plan_tier":0,…}`（`0005` 的 `users` 表已落库） |
| `GET /models` | `default=echo`；`echo.available=true`；`deepseek-v4.1-flash.available=false`（未配 key） |
| `POST /workspaces/home` ×2 | 两次返回**同一个 id**（`workspaces_one_home_per_user` 生效） |
| `POST …/mcp/servers {"name":"smoke-srv","transport":"stdio","command":"echo"}` | **201** + `Content-Location`；DB 行 `workspace_id, smoke-srv, stdio, echo` 正确（`0007` 端到端通） |

### 3.2 两个回合 + SSE + runs

第一轮：

```http
POST /api/v1/threads/5b97d554-…/messages  {"message":"你好"}
HTTP/1.1 202 Accepted
content-location: /api/v1/runs/01a218ab-0385-76f2-9141-6217d382f1ea
{"run_id":"01a218ab-0385-76f2-9141-6217d382f1ea","status":"running","thread_id":"5b97d554-…"}
```

`GET /api/v1/runs/<run>` 轮询约 40 ms 后：

```json
{"run_id":"01a218ab-0385-…","thread_id":"5b97d554-…","status":"completed","error":null}
```

第二轮（复用线程）：

```json
{"run_id":"01a218ab-4ebd-76b2-9754-5c6eb14fa91e","status":"running","thread_id":"5b97d554-…"}
```

两轮 `runs.status` 最终都是 `completed`，`finished_at` 非空。**没有出现永远
`running` 的状态**。

SSE（`GET /threads/<id>/events?run_id=…`，**必须带 Bearer**）回放 5 帧：

```text
id: run:01a218ab-4ebd-…-5c6eb14fa91e#1   event: turn_started
id: run:01a218ab-4ebd-…-5c6eb14fa91e#2   event: item_started
id: run:01a218ab-4ebd-…-5c6eb14fa91e#3   event: item_delta
id: run:01a218ab-4ebd-…-5c6eb14fa91e#4   event: item_completed
id: run:01a218ab-4ebd-…-5c6eb14fa91e#5   event: turn_completed
```

带 `id: run:<run_id>#<seq>`，与契约 §SSE 一致。不带 `Authorization` 时是
`401 {"detail":"缺少 Bearer 凭据"}`——任务里给的 SSE 示例没带 auth，照着打会 401。

### 3.3 历史与 seq（断言失败）

DB 里两轮一共 4 条 item，seq 从 0 连续到 3：

```text
 seq |     kind      |     text
-----+---------------+--------------
   0 | user_message  | 你好
   1 | agent_message | 收到：你好
   2 | user_message  | 第二轮
   3 | agent_message | 收到：第二轮
```

但 `GET /api/v1/threads/<id>` 只返回 3 条，**seq=0 的第一轮 user message 永远读不到**：

```json
{"items":[
  {"id":"01a218ab-03d6-…","seq":1,"type":"agent_message","text":"收到：你好"},
  {"id":"01a218ab-4f03-…","seq":2,"type":"user_message","text":"第二轮"},
  {"id":"01a218ab-4f24-…","seq":3,"type":"agent_message","text":"收到：第二轮"}
], "next_cursor":null}
```

服务端日志也印证第二轮只拿到 1 条历史：`history_messages: 1`（第一轮是 0）。
即"第二轮能读到第一轮"只成立一半：能看到第一轮的**回答**，看不到第一轮的**问题**；
`seq` 在 DB 里连续，但 API 输出不连续（从 1 开始）。

### 3.4 同线程并发（断言失败）

先做真实并发（4 个几乎同时的 POST，新线程）：

```text
req1 → 503 {"detail":"存储不可用: … items_run_id_fkey"}
req2 → 503 同上
req3 → 503 同上
req4 → 202 {"run_id":"01a218ab-6559-…","status":"running"}
runs 表只有 req4 那一行，最终 completed
```

再用确定性的方式复现（先直接在 `runs` 插一行 `running`，再 POST）：

```text
POST → 503 {"detail":"存储不可用: … violates foreign key constraint \"items_run_id_fkey\""}
```

期望是 `409 {"detail":{"code":"turn_in_progress","turn_id":…}}`。数据库层本身没问题：

```sql
insert into runs (thread_id, status) values ('…','running');  -- 第二次
ERROR: duplicate key value violates unique constraint "runs_one_running_per_thread"
```

即**索引是好的，是应用层把唯一冲突吞掉了**（见 §4 P0-1）。

## 4. 发现的问题

### P0-1 同线程第二个回合返回 503，409 契约失效

- **现象**：已有 `running` 的 run 时，第二个 `POST …/messages` 返回
  `503 {"detail":"存储不可用: … items_run_id_fkey"}`，不是 409；并发爆发时
  3/4 个请求都是这个 503。库里部分唯一索引 `runs_one_running_per_thread`
  本身能正常拒绝第二次 `running`（23505）。
- **根因**：`crates/roostbot-db/src/repo/runs.rs:80` 的
  `insert into runs … on conflict do nothing` **没有写冲突目标**。它会把
  "主键重复"和"部分唯一索引冲突"一起静默跳过：`RunRepo::start_with_id`
  返回 `Ok`，`PgThreadStore::begin_run`（`crates/roostbot-store/src/pg.rs:103`）
  因此永远走不到 `StoreError::Conflict` 分支；随后 `items.run_id` 的外键
  才把错误暴露成 503。
- **影响**：契约 `docs/contracts/api-v1.md` §4 的 409 `turn_in_progress`
  在 Postgres 下不可达；前端会把并发冲突当服务端故障重试。内存实现
  （`crates/roostbot-store/src/memory.rs:124` 显式检查 `entry.running`）是对的，
  所以单测全绿掩盖了这个问题。
- **建议**：把 `on conflict do nothing` 改成 `on conflict (id) do nothing`
  （保留"重放 TurnStarted 幂等"的语义，同时让部分唯一索引冲突冒泡成
  23505 → `StoreError::Conflict` → 409）。补一个 `#[ignore]` 的 PG 并发测试。
  本次未改：不在允许的改动范围内（非迁移文件）。

### P0-2 `GET /threads/{id}` 永远丢掉 seq=0 的首条 item

- **现象**：DB 里 `items` 是 seq 0..3 连续四条，API 只返回 1..3；每个线程的
  第一条 user message 对所有读者不可见。第二轮请求的 `history_messages`
  也只有 1（只剩第一轮的 assistant 回答）。
- **根因**：`crates/roostbot-db/src/repo/items.rs:40` 分配序号用
  `returning next_seq - 1`，线程的第一条拿到 **0**；而
  `crates/roostbot-db/src/repo/items.rs:110` 的列表条件是
  `seq > $2`，`after` 缺省被 `after.unwrap_or(0)` 变成 0，于是 `seq=0`
  被排除。内存实现从 **1** 开始（`crates/roostbot-store/src/memory.rs:97`，
  单测明确断言"seq 必须从 1 开始"），所以内存模式看不到这个 bug。
- **影响**：多轮上下文永久缺第一轮 user message；`?after=0` 也取不到首条；
  `seq` 作为游标在"从 0 开始"和"从 1 开始"之间不自洽。
- **建议**：二选一——(a) `next_seq` 返回自增后的值（`returning next_seq`，
  即 seq 从 1 开始，和内存实现/单测对齐），或 (b) 列表缺省游标用 -1 而不是 0。
  (a) 改动更小且与内存实现一致；同时给 `ItemRepo::list_by_thread` 补
  `after=None` 与 `after=Some(0)` 的 PG 测试。本次未改：同上，非迁移文件。

### P1-3 `artifacts.workspace_id` 没有外键（0006 的已知 TODO 未回填）

- **现象**：`insert into artifacts (id, workspace_id, …)` 用任意不存在的
  workspace UUID 也能成功；`artifacts_workspace_id_fkey` 不存在。
- **根因**：`crates/roostbot-db/migrations/0006_artifacts.sql:10` 的注释写明
  "0004 在其它分支，因此这里不建 workspace_id 的外键，等 0004 合并后补一条
  新迁移"。0004 已合并，但补约束的迁移一直没加。对比 `0007` 的
  `mcp_servers.workspace_id` 外键是完整的。
- **影响**：可以落出指向不存在工作区的制品；删工作区不会级联清制品。
- **建议**：在 approvals 的 `0008` 合并后加一条 **0009**（不要在主干直接
  新增 0008，会和 `feat/batch3-approvals` 的 `0008_approvals.sql` 撞版本号）：
  `alter table artifacts add constraint artifacts_workspace_id_fkey
   foreign key (workspace_id) references workspaces (id) on delete cascade;`
  加之前先清理孤儿行。**不要改 0006 本身**：sqlx 会校验已 apply 迁移的
  checksum，改文件会让所有已部署库启动失败。

### P1-4 `threads.workspace_id` 既没有外键、也从来没被写入，读出来还是随机 UUID

- **现象**：同一线程连续两次 `GET /threads/{id}`，`thread.workspace_id` 不同
  （`01a218ab-08be-…` → `01a218ab-53bb-…`）；DB 里该列一直是 NULL。
- **根因**：`ThreadRepo::upsert`（`crates/roostbot-db/src/repo/threads.rs:33`）
  的 insert 根本不写 `workspace_id`；而 `thread_from_row`
  （`crates/roostbot-store/src/pg.rs:142`）对 NULL 用 `WorkspaceId::now()`
  兜底，每次读生成一个新 UUID。0003 建列时 0004 还不存在，所以也没有外键。
- **影响**：`thread.workspace_id` 不可信——按它做文件权限/制品归属会随机
  指向不存在的工作区；内存实现保留了创建时传入的 nil UUID，行为不一致。
- **建议**：`POST /threads` 落地时把 `workspace_id` 写进 `ThreadRepo::upsert`，
  并加 `threads_workspace_id_fkey`（同样放到 approvals 之后的新迁移里）；
  在那之前，读侧对 NULL 返回 `nil` 或 `None`，不要用 `now()` 伪造。
- 顺带：`threads.workspace_id` 在本次 7 个迁移里没有任何外键，孤儿线程同样
  可以存在。

### P1-5 `0003` 在"已经跑到 0002、且 items 非空"的库上会失败（升级路径）

- **现象**：模拟旧部署：手工 apply `0001`/`0002`，写入同一线程的 2 条 items，
  再让服务端继续迁移，结果：

  ```text
  Error: 迁移失败
  Caused by: … while executing migration 3: …
  could not create unique index "items_thread_seq"
  ```

  失败后 `_sqlx_migrations` 停在 2（0003 的 DDL 在事务里回滚），重试同样失败。
- **根因**：`0003` 先 `alter table items add column seq bigint not null default 0`
  （`0003_thread_seq.sql:18`），所有旧行都拿到 0，随后
  `create unique index items_thread_seq on items (thread_id, seq)` 必然撞车。
- **影响**：从"只跑过 0001–0002"的库升级会卡死部署；空库/全新环境不受影响。
  如果 0003 从未单独发布过（0001–0003 同批上线），实际风险低，但这是
  "迁移不可重放"的典型陷阱。
- **建议**：如果确认没有只跑到 0002 的部署，记录为已知限制即可；否则不要
  改已经 apply 过的 0003（checksum 会变），单独准备一次性的数据修正：
  先加可空 `seq`，用 `row_number() over (partition by thread_id order by position)`
  回填，再 `set not null` + 建索引（需要人工在新库上执行，或先发布一个修复版
  0003 并接受 checksum 变更）。同时把 `items.seq` 的 `default 0` 去掉：
  省略 seq 的插入（手工修数据、未来仓储）会直接撞 `items_thread_seq`。

### P2-6 `turns` 是派生的，`run_id` / `thread_id` 全是 nil

- **现象**：`GET /threads/{id}` 的 `turns[]` 里
  `"run_id":"00000000-…","thread_id":"00000000-…"`，`index` 是按顺序现编的。
- **根因**：PG 没有 `turns` 表，`derive_turns`
  （`crates/roostbot-api/src/routes/threads.rs:487`）只能用 items 的
  `turn_id` 分组，`run_id`/`thread_id` 取默认值；内存实现有完整的 `turns`。
- **影响**：前端若用 `turn.run_id` 关联 run（例如打断/重连）会拿到 nil。
- **建议**：`derive_turns` 从同 turn 的 item 行补 `run_id`（`items.run_id` 有值），
  或在 `Item` 投影里带上 run_id。

### P2-7 只读接口的 `updated_at` 格式与内存模式不同

- **现象**：PG 的 `thread.updated_at` 是 `"2026-11-26 16:23:29.838483+00"`
  （SQL `updated_at::text`），不是 RFC 3339；内存模式是空串/`to_rfc3339`。
- **影响**：前端 `new Date(...)` 在部分浏览器上解析失败；契约里写的是
  `"updated_at": "..."` 没规定格式，但同一个 API 两种存储两种格式。
- **建议**：SQL 用 `to_char(updated_at at time zone 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')`
  或在 Rust 侧统一转 RFC 3339。

### P3-8 SSE 必须带 `Authorization`

- 不是 bug（`stream_events` 也取 `Principal`），但任务给的
  `curl …/events?run_id=…` 示例没带 Bearer，直接打会 401。文档/脚本已按带
  auth 的方式跑通。

## 5. 与内存模式的差异（只在 PG 下暴露）

| 行为 | 内存模式 | Postgres | 后果 |
| --- | --- | --- | --- |
| 同线程并发第二回合 | 显式 `Conflict` → 409 | `on conflict do nothing` 吞掉 → 503 | P0-1，单测全绿但线上 409 不可达 |
| item seq 起点 | 1 开始 | 0 开始（`next_seq - 1`） | P0-2，API 丢首条 |
| `turns` | 有完整 turn 记录（run_id/thread_id 正确） | 无 `turns` 表，按 items 派生，run_id/thread_id = nil | P2-6 |
| `thread.workspace_id` | 创建时传入的 nil UUID | 列 NULL，读侧每次 `now()` 随机 | P1-4 |
| `updated_at` | `""` / RFC 3339 | SQL `::text`（非 RFC 3339） | P2-7 |
| 迁移/约束 | 无 | 部分唯一索引、外键、check 才真正生效 | 本文件的所有 FK/索引断言的来源 |

## 6. 复现

```bash
./scripts/pg-smoke.sh          # 起库 → 迁移 → 端到端 → 清理；失败退出 1
PG_PORT=55433 API_PORT=18081 ./scripts/pg-smoke.sh   # 端口冲突时
```

脚本行为：

- 容器名 `roostbot-pg-smoke-$$`，端口默认 55432/18080，被占用自动向后找 10 个；
- `trap` 里 `kill` 服务端 + `docker rm -f` 容器 + 删临时目录，失败时额外打印
  `server.log` 末尾；结束 `docker ps -a` 不留容器；
- 断言：7 个迁移/16 张表/3 个索引/6 条外键、ready、workspace（201）、users、
  models、home 幂等、两轮消息、SSE 5 帧、runs=completed、GET 历史 4 条且
  seq 0..3、并发 409、重启幂等；
- 数据目录挂 `tmpfs`：每次都是全新库，也不会留下 postgres 镜像声明的匿名
  volume（第一版没加，跑完留下 6 个匿名 volume，已清理并修脚本）；**可重复执行**。

实测（同一台机，完整跑了四次；中间有一次被起库竞态打断）：

| 次数 | 库端口/API 端口 | 结果 | 说明 |
| --- | --- | --- | --- |
| 1 | 55432 / 18081 | PASS=25 FAIL=5 | 18080 被别的进程占着，自动改 18081；`POST /workspaces` 断言按 200 写，实际 **201**（脚本已修） |
| — | — | 启动即失败（exit 2） | `pg_isready` 撞上官方 entrypoint 的**临时 init 实例** shutdown 窗口（`database system is shutting down`）；已改为等正式 postmaster 的日志标记 |
| 2 | 55432 / 18080 | PASS=26 FAIL=4 | 修掉 201 断言与起库等待逻辑 |
| 3 | 55432 / 18080 | PASS=26 FAIL=4 | 与第 2 次**逐项一致**，退出码 1，容器已清理 |
| 4 | 55432 / 18080 | PASS=26 FAIL=4 | 改用 tmpfs 后仍**逐项一致**；`docker volume ls` 不新增，容器已清理 |

第 2–4 次的 4 个 FAIL 固定为：`artifacts.workspace_id` 无外键、
`threads.workspace_id` 无外键、GET 历史丢 seq=0、并发返回 503 而非 409。
两个 WARN 是 `thread.workspace_id` 落库 NULL / 每次读取都变。
等 §4 的缺陷修掉后，脚本应变成退出码 0。

## 7. 本次未修改迁移文件（及原因）

任务允许在 `crates/roostbot-db/migrations/` 内修迁移错误，但本次**一条都没改**：

1. `0006` / `0003` 已经在已部署库上 apply 过。sqlx 会把迁移文件的 SHA-384
   checksum 记在 `_sqlx_migrations` 里，改文件会让这些库启动时报
   "previously applied but has been modified"。补外键必须用**新迁移**。
2. 新迁移在主干只能叫 `0008`，但 `feat/batch3-approvals` 分支已经有
   `0008_approvals.sql`；合并后会出现两个 version 8，sqlx 直接报重复版本。
   因此正确做法是等审批分支合并后，用 0009（或统一重编号）补
   `artifacts.workspace_id` / `threads.workspace_id` 的外键。
3. P0-1/P0-2 的根因在 `crates/roostbot-db/src/repo/{runs,items}.rs` 和
   `crates/roostbot-store/src/pg.rs`，不属于"迁移文件"，也不在本次
   "只新增脚本+文档"的改动集内，留给对应批次的负责人修。

`cargo test --workspace` 退出码 0（含 doctests）；本次改动只新增了脚本与本文档，
没有触碰任何 Rust 源码或迁移文件。
