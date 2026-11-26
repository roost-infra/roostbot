# ADR 0013：Computer 是一等对象（修正 ADR 0011 的"v1 不做 computer"）

- 状态：接受，**修正 ADR 0011 §"computer 层在 v1 不建模"**
- 日期：2026-11-27

## 背景

ADR 0011 当时把 `computers`（每用户一台机器，38 列）判为"v1 不建模"，
理由是：我们的执行模型是"一个 workspace 一个容器"，而 dsalpha 的 computer 层
（桌面、桌面会话、ssh、always-on、make-primary）是另一个产品。

现在明确：**computer 要做**。原因是产品语义，不是技术：

- 用户理解的"我的文件在哪"是**一台机器**，不是散落的 workspace 目录；
- `always-on`、`resource_tier`、`make-primary`、`ssh` 自带机这些能力没有 computer 就无处安放；
- 工作区（目录）与机器（计算）分离后，同一个机器上可以有多个项目，
  资源与生命周期跟着机器走，不会被"删工作区"误伤。

## 决策

**Computer 成为一等对象，关系是 `users → computers → workspaces → threads`。**

```text
user
 └─ computer(id, kind, provider_ref, status, resource_tier, is_always_on, root_dir, …)
     ├─ workspace A (root_dir/A)
     │    ├─ thread …
     │    └─ files …
     └─ workspace B (root_dir/B)
```

四条约束（照 dsalpha `migrations/versions/046_computers.py`）：

1. `unique (kind, provider_ref) where provider_ref is not null and status <> 'deleted'`
   —— 一个供应商沙箱只绑一台机器，tombstone（`status='deleted'`）不占名额；
2. `unique (user_id) where is_primary and status <> 'deleted'` —— 每人恰好一台主机器；
3. `resource_tier` × `is_always_on` 决定资源与计费（计费在 `roost-console`）；
4. 机器可被回收（`stopped` / `archived`），**工作区与文件留在卷上**，重新 `start` 后还在。

## 对既有设计的影响

| 位置 | 变化 |
|---|---|
| `Workspace` 对象 | 增加 `computer_id`；`root_path` 从"宿主机绝对路径"变成"机器内路径" |
| 文件接口 | 经 `SandboxProvider` 的 `ExecServer` 读写，不再假设 `LocalFs`（自托管仍可 `computer_id = null`） |
| `SandboxProvider` | 从"执行面内部细节"升级为 **computer 的实现层**：docker/daytona/e2b/ssh 各对应一种 `kind` |
| 批次计划 | 批次 10 拆成 **10 执行面**（runner/run_command/PTC）与 **11 电脑**（computer 产品层 25 条） |
| `GET /v1/models` 的 `plan_tier` | 仍来自 `roost-console`；与 computer 的 `resource_tier` 是两个维度 |

## 代价

- 多一层对象：每个请求要解析"工作区在哪台机器"，多一次查询（可缓存）。
- 迁移要回填：已有 `workspaces` 行需要一台默认机器（v1 先 `computer_id = null` 表示控制面本地）。
- 自托管形态保留：`kind = local` 且 `computer_id` 为空时等于"在控制面机器上直接跑"。

## 何时重估

- 如果 `always-on` 的成本无法被套餐覆盖 → 重新设计 tier；
- 如果一个用户经常需要多台机器并行 → 引入"机器组"（超出 v1）。
