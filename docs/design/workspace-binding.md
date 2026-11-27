# 工作区 ↔ 电脑绑定与目录名（P2.2）

状态：阶段 1（绑定 + 命名 + 路径）已实现；阶段 2（跨电脑迁移）见
`workspace-move`（迁移 `0035_workspace_moves.sql`）。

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

## 6. 没做的

- **跨 provider 的目录语义**：`<computer.root_dir>/<dir_name>` 是电脑内的约定
  （`files-backup` 与阶段 2 的迁移都用它）；docker 的文件目前仍由控制面的
  `<data_dir>/workspaces/<dir_name>` bind mount 提供，两者是 P2 后续批次要合并
  的语义，本批不动。
- Home 绑定（见 §1）。
- 改名历史（`previous_dir_names`）。
