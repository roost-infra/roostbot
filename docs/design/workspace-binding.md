# 工作区 ↔ 电脑绑定与目录名（P2.2）

状态：阶段 1（绑定 + 命名 + 路径）与阶段 2（跨电脑迁移）都已实现。

本文是**不变量**的单一说明处：改 `crates/roostbot-api/src/workspace_names.rs`、
`routes/workspaces.rs` 的创建/改名、或 `AppState::workspace_root` 之前先读这里。

## 1. 绑定：工作区跑在哪台电脑上

`workspaces.computer_id`（响应里的 `computer_id`）在**创建时**确定：

| 请求 | 结果 |
|---|---|
| 带 `computer_id` | 必须是**该用户的**机器；不是 / 不存在 → 404 `computer_not_found`（同形，不泄露存在性） |
| 不带 | 该用户的 `is_primary` 电脑 |
| 不带，且该用户一台都没有 | 自动建一台（走 `ComputerService::create` 的同一套校验；第一台按存储规则成为主电脑） |
| 不带，且部署**没有执行面**（`state.sandbox = None`） | `computer_id = null`，不伪造电脑 |

**不变量：有执行面的部署（配置了 sandbox provider）创建出来的工作区必须有
`computer_id`。** 没有 provider 的部署（本地 / 测试）允许 `null`；这不是"忘了
绑定"，是那个部署里没有可绑定的机器。不要为了本地模式造假一台电脑——假电脑会
让"这台工作区在哪"这个问题有两个答案。

Home（`name = 'home'` 的那间）不绑电脑：它是控制面"跨工作区"的入口，执行面在
回合里按线程解析。因此 Home 的 `computer_id` 恒为 `null`，上表只适用于新建的
普通工作区。

v1 **没有机器数上限**（只有 always-on 配额，见 `docs/contracts/computers.md`），
所以"自动建一台"不会再被数量拒绝；这条限制接套餐表之后再补。

## 2. 目录名（`dir_name`）

目录名 = 工作区名字的**规范化拼写**，规则照 dsalpha
`server/database/workspace_names.py`，顺序固定：

1. **NFC 归一**：`Café` 的组合形式与预组合形式是同一个名字；
2. 合并连续空白、去首尾空白；
3. 只替换会破坏路径 / PATH 式列表 / 引号 shell 词的字符为 `-`：
   `/`、`\`、`:`、`$`、`` ` ``、`"`、控制字符（`U+0000..U+001F`、`U+007F`）；
4. 去掉开头的 `.` / `-` / 空格（隐藏目录、看起来像命令行选项的目录）；
5. **255 字节**上限（`NAME_MAX`；CJK 一字 3 字节），按 UTF-8 字符边界截断；
6. 拒绝保留名（`home` + 电脑根目录里已有的项：`_internal`、`mcp_servers`、
   `.agents`、`.system`、`tools`、`code`、`.roostbot`）与空名。

实现：`workspace_names::workspace_folder_name` / `checked_workspace_name`。
错误码：`workspace_name_invalid`（400，`reason = empty|reserved`）与
`workspace_name_too_long`（400）。

**同一用户内大小写不敏感唯一**（`dir_name_key` = casefold）：Docker bind mount
在 macOS 上不区分大小写，`Research` 与 `research` 会是同一个目录，两行共用目录
会在清理一方时带走另一方。冲突 → 409 `workspace_name_taken`。

- 应用层：`workspace_names::dir_name_key`（完整 casefold，`ß → ss`、`ς → σ`）；
- 数据库兜底：`workspaces_user_dir_name` 唯一索引 `(user_id, lower(dir_name))`
  （`0034_workspace_dir_name.sql`）。Postgres 没有 Unicode casefold，所以索引只
  覆盖 `lower()`；并发下它以唯一冲突拒绝，API 仍翻译成 `workspace_name_taken`。

**Home 的目录名固定为 `home`**（`HOME_DIR_NAME`），不经过命名规则；Home 不允许
改名（409 `home_immutable`），但描述/权限可以改。

## 3. 路径

```
新行： <data_dir>/workspaces/<owner>/<dir_name>
旧行： <data_dir>/workspaces/<id>
```

**按用户隔离**是必须的，不只是整理：`dir_name` 只在同一用户内唯一
（`research` 与 `Research` 已经是冲突），不同用户的同名工作区不能共用一个目录
——否则一个用户的文件会出现在另一个用户的工作区里（Home 的目录名固定为
`home` 时更明显：所有用户会共用同一个目录）。

`<owner>` 是用户 id 的路径安全拼写 + 8 字节 SHA-256 短哈希：用户 id 来自 token
的 subject，不能假设只含安全字符；哈希保证替换非法字符后**不同用户不会撞到同一个
目录**。

`AppState::workspace_root(&Workspace)`（零件版 `workspace_root_parts`，
`state::workspace_root_in`）是**唯一**计算点；制品来源
（`StoreWorkspaceSource`）也调它，不再自己拼 `<root>/<id>`。`dir_name` 为空时
退回旧布局（防御：未知来源的行不该落到 `workspaces/` 根上）。

**旧数据路径不变**：迁移 `0034_workspace_dir_name.sql` 把 `dir_name` 的空值按
`id::text` 回填；老工作区的 `dir_name = id`，所以
`<data_dir>/workspaces/<id>` 原样保留——"改名即搬目录"不会在升级后被意外触发。
新建/改过名的工作区才用名字。

## 4. 改名 = 改目录

`PUT /api/v1/workspaces/{id}`（契约里没有单独的 PATCH；前端用 PUT）改 `name` 时：

1. 算新 `dir_name`；与同用户其它工作区 casefold 撞名 → 409 `workspace_name_taken`；
2. Home → 409 `home_immutable`；
3. 该工作区有 running 回合（`threads.workspace_id` + `runs.status = 'running'`）
   → 409 `workspace_busy`（目录正在被读写）；
4. **先挪目录、再写行**：`std::fs::rename`（同一 data_dir 内）；
5. 写行失败 → 把目录挪回旧名（尽力而为，失败只记 error 日志，不让 500 掩盖
   真正原因）；目录移动失败 → 不改行；
6. 新旧 `dir_name` 相同（只有大小写/空白/NFC 的拼写变化）→ 不搬目录。

目标目录已存在时不覆盖：按 `workspace_name_taken` 处理（那可能是上次失败留下的
目录，交给人工/后续清理，不静默删用户文件）。

## 5. API 形状

`GET /workspaces` 与 `GET /workspaces/{id}` 的 `computer_id` / `dir_name` 是
**真值**（不再是 P2.1 的占位）。`root_path` 跟着 `dir_name` 走。`total` / `offset`
行为不变（见 `routes/workspaces.rs` 的列表分页注释）。`previous_dir_names` 仍为
`[]`：改名历史没有落库，如实为空数组而不是编造。

## 6. 跨电脑迁移（阶段 2）

数据表 `workspace_moves`（迁移 `0035_workspace_moves.sql`，阶段 1 的目录名迁移是
`0034_workspace_dir_name.sql`）：`move_id / workspace_id / user_id /
source_computer_id / target_computer_id / phase / error_code / created_at /
updated_at`。部分唯一索引保证**同一工作区同时只有一个未结束的 move**。

端点：

| 方法 | 路径 | 行为 |
|---|---|---|
| POST | `/workspaces/{id}/move` | 校验目标归属(404 `computer_not_found`)、源≠目标(409 `same_computer`)、running 回合(409 `workspace_busy`)、重复接单(409 `move_in_progress`)；202 + move 行 |
| GET | `/workspaces/{id}/move` | 最新一次（没有则 `null`） |
| POST | `/workspaces/{id}/move/cancel` | 只取消 `committing` 之前；已结束原样返回；否则 409 `not_cancellable` |

执行（`crates/roostbot-api/src/workspace_move.rs`，worker 消费 `jobs` 的
`workspace_move`）：

```
claimed ──claim──▶ copying ──begin_commit──▶ committing ──finish_commit──▶ done
                     │                          │
                     └─ cancel / 失败 ─▶ cancelled / failed（清理目标临时目录；源不动）
```

1. `claim_move` 是 CAS（`claimed → copying`；`copying` 超过 120s 才允许接管）：
   job lease 过期后的第二个 worker 抢不到就退出；
2. 源机 `tar -cf <临时 tar> <dir_name>; base64 < 临时 tar` → 文本 stdout；
3. 目标机：`rm -rf <dir_name>.move-<move_id>` → 写 base64 → 解成 tar → 解包；
4. 校验：源/目标两侧 `(find -type f 计数, 所有文件字节数)` 必须相等；
5. 复制完、提交前重读 move 行：取消了就清目标临时目录返回（cancel 只在
   `committing` 之前有效）；然后 `begin_commit`（CAS）；
6. 目标机 `rm -rf <dir_name> && mv <临时>/<dir_name> <dir_name>`（同名旧目录是
   上一次失败的自己，覆盖）；
7. `finish_commit` 在**同一事务**里写 `workspaces.computer_id` + move 置 `done`；
   提交成功后才 `rm -rf` 源目录；
8. 失败/取消：只删目标临时目录，源不动，`phase + error_code` 落库。runner 死在
   中途时，下一次执行先按 `workspace.computer_id == target` 判断是否已提交，
   并把 `committing` 收口（幂等）。

### 简化与风险（相对 dsalpha）

- **没有强备份保证**：dsalpha 移动前把目录备份/搁置，留下"文件恢复"的兜底；我们
  的 provider 都可重建，所以只保证"失败不动源、提交才删源"。风险：提交事务之后、
  删源之前崩溃 → 源和目标各有一份（可用，多占空间）；目标机器在提交后立刻消失
  则两边都可能没有完整副本（v1 接受，靠重试/重建）。
- **数据通道是 tar + base64 走 `ExecServer` 文本 I/O**：大目录占内存、`exec` 的
  stdout 上限由 provider 决定；没有流式/二进制通道。
- **没有目录锁**：靠 `workspace_has_running_run` + move 行的 CAS；移动期间新起的
  回合不会被拦（只有 POST 时的检查），这是已知窗口。
- 机器 root_dir 的目录语义（`<root_dir>/<dir_name>`）仍是 `files-backup` 与迁移
  的约定；docker 的 bind mount 来自控制面 `data_dir`，两者还没有合并。

## 7. 没做的

- **跨 provider 的目录语义**：`<computer.root_dir>/<dir_name>` 是电脑内的约定
  （`files-backup` 与阶段 2 的迁移都用它）；docker 的文件目前仍由控制面的
  `<data_dir>/workspaces/<dir_name>` bind mount 提供，两者是 P2 后续批次要合并
  的语义，本批不动。
- Home 绑定（见 §1）。
- 改名历史（`previous_dir_names`）；改名/迁移都不记历史目录名。
- `make_primary` 触发的 Home 迁移、`from_backup` 迁移（dsalpha 的两种额外入口）。
- 迁移的"目标机同名目录冲突"只按"上一次失败的自己"覆盖；不提供人工合并。
