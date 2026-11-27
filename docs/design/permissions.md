# 权限与审批：设计

> 参照 dsalpha 的实测语义（`src/tools/secretary/_commands.py`、`models/bot.py`、
> `app/threads/messaging.py`、`migrations/versions/061_trading_permissions.py`），
> 结合我们 items-as-truth 的架构。本文是**实现前的完整方案**。

## 0. 结论先行

```
① 只拦"不可逆 / 花真钱 / 改变用户结构"的动作；日常命令与写文件不弹卡
② 日常操作的边界交给 sandbox policy（workspace-write + 网络默认关），不是审批
③ 永久允许是**用户级严格布尔**，不是逐工具开关；读取点在"模型提出调用时"
④ pending 审批留在我们自己的 approvals 表（比图检查点好查、可清扫），
   作答仍走 POST /approvals/{id}/answer + 续跑，不改成 hitl_response
⑤ 领域授权单独建模（交易协议 / 出网目的地），不塞进通用审批
```

## 1. 为什么要改

现在的问题（实测）：`write_file` / `run_command` / `execute_code` **每次都弹卡**，
而真正不可逆的 `publish_artifact` 混在同一张名单里；结果是"天天用的被拦、
真危险的没区分"。

dsalpha 的做法相反：日常执行不问，只对秘书类动作（交棒、建/删工作区、删会话）
和订单弹卡；网络出站另由 `egress_grants`（目的地级）管。

## 2. 动作分类（ActionKind）

`ActionKind` 是审批的唯一分类维度，写进 item、审批行、interrupt payload：

| kind | 触发者 | 是否弹卡 | 说明 |
|---|---|---|---|
| `tool_approval` | 工具层标记为危险的工具 | ✅ | 目前只有 `publish_artifact` 与带审批的 MCP 直连工具 |
| `workspace_create` | 未来 `manage_workspaces` 工具 | ✅ | 建工作区（结构变更）|
| `workspace_delete` | 同上 | ✅ | 删工作区（不可逆）|
| `thread_delete` | 未来 `manage_threads` 工具 | ✅ | 删会话 |
| `delegate` | 未来交棒工具 | ✅ | 把活交给别的分析师 |
| `order` | 券商工具（v1 不做） | ✅ | **keyed**，按 `attempt_id` 作答 |
| `egress` | 沙箱出站 | ❌ 不走审批 | 走 [egress 授权](#8-领域授权单独建模)|
| `credit_pause` | 配额闸 | ❌ 不是审批 | 独立的可恢复暂停（另议）|

**默认弹卡的 kind 集合**（配置项 `ROOSTBOT_GUARDED_ACTIONS`，逗号分隔）：
`tool_approval,workspace_create,workspace_delete,thread_delete,delegate`。

`tool_approval` 的**工具名单**（`ROOSTBOT_GUARDED_TOOLS`）默认只留
`publish_artifact`（以及后续新增的危险工具），并遵循一条覆盖规则：

```
执行面 = 沙箱（docker / daytona） → run_command / execute_code 不进名单
执行面 = local（ROOSTBOT_ALLOW_LOCAL_EXEC=1，开发用）→ 两者保留在名单里
```

理由：沙箱里命令的边界由 sandbox policy（workspace-write、网络默认关）兜底；
本地执行直接作用在宿主上，没有被隔离的边界，才需要逐次点头。

## 3. 数据结构

### 3.1 item（历史真相）

```rust
ItemKind::ApprovalRequest {
    kind: ActionKind,              // 新增
    action: String,                // 工具名 / 动作名
    reason: String,                // 人读的说明
    payload: Value,                // 动作参数
    decision: Option<String>,      // null=pending / approve / deny / timeout / cancelled
    message: Option<String>,       // 新增：用户拒绝时填的理由
    tool_call_id: Option<String>,  // 新增：真实 tool_call id（不再是 approval id 冒充）
}
```

`decision` 保留字符串（线上已用），`message` 与 `tool_call_id` 是**加性**字段。

### 3.2 `approvals` 表（迁移 0037）

```sql
alter table approvals
  add action_kind text not null default 'tool_approval',
  add tool_call_id text,
  add decision_message text,
  add attempt_id uuid;          -- 订单类 keyed 决策（v1 先留空）

-- 决策值域扩大：取消也成为一种终态
alter table approvals drop constraint if exists approvals_decision_check;
alter table approvals add constraint approvals_decision_check
  check (decision in ('approve','deny','approve_always','timeout','cancelled'));

create index approvals_pending_by_owner_action
  on approvals (thread_id, action_kind) where status = 'pending';
```

### 3.3 interrupt payload（wire，SSE `interrupt` 事件）

```json
{
  "kind": "tool_approval",
  "approval_id": "…",
  "action": "publish_artifact",
  "tool_call_id": "call_00_…",
  "reason": "工具 publish_artifact 需要确认",
  "payload": { },
  "index": 0,
  "count": 1,
  "action_requests": [
    {
      "approval_id": "…",
      "kind": "tool_approval",
      "action": "publish_artifact",
      "tool_call_id": "call_00_…",
      "args": { },
      "description": "发布制品到工作区外"
    }
  ]
}
```

`index`/`count` 只为前端排版；作答按 `approval_id` 逐个进行（见 §5）。

### 3.4 作答请求

保持我们自己的端点（不抄 `hitl_response`，理由见 §5）：

```
POST /api/v1/approvals/{approval_id}/answer
{ "decision": "approve" | "approve_always" | "deny", "message": "可选，拒绝理由" }

202 Accepted
Content-Location: /api/v1/runs/{run_id}
```

### 3.5 永久允许（用户级）

**不加列**：两个严格布尔键放 `user_preferences.payload`（`PUT /users/me/preferences`
整对象替换，DTO 层校验值必须是 JSON bool，非 bool 回 400 `invalid_preference`）：

```json
{ "auto_approve_delegate": true, "auto_approve_workspace_create": false }
```

- 缺省 / `false` / 非 bool（字符串 `"yes"`、数字 `1`）= **每次问**（不猜用户意图）；
- 键名对齐 dsalpha（`auto_approve_handoffs` / `auto_approve_workspace_creation`）；
- 选择 `payload` 而不是列（P2 已拍板）：只有两个键、且**先全局**（不按工作区）；
  将来加"生效范围"或第三个动作时不必改表。

**读取时机**：`ApprovalGate` 判定**提出调用时**一次——`TurnCtx.user_id`
（线程所有者）→ `ApprovalPreferences::auto_approved(user_id, kind)` → 命中就
`Flow::Continue`，**不落审批行、不发 ApprovalRequested**。读取失败按"每次问"。

**不读执行时**：中断后续跑会不会重跑工具？不会——我们的续跑回合由
`ResumeCall` 明确执行一次，不存在“重跑时设置变了”的窗口。但为了与 dsalpha 的
教训一致，仍在**提出时**求值（同一次调用只判定一次）。

### 3.6 线程级规则（保留，降级）

`approval_rules(thread_id, tool)` 继续保留，语义改为“**本线程**不再询问此工具”，
用于“这个会话里我信任它”的临时场景；跨线程的长期信任走 §3.5 用户偏好。

## 4. 状态机

```text
模型发起调用
  ├─ kind 不在 guarded_actions / 工具不在 guarded_tools → 执行
  ├─ 用户偏好已允许该 kind      → 执行
  ├─ 线程规则已允许该工具        → 执行
  └─ 否则 → 落 pending 审批行 + 发 ApprovalRequested + Flow::Interrupt
                → 回合终态 Interrupted（不占 run 槽）

作答 approve        → 续跑：执行调用 → 落 tool_call+tool_result → 新回合继续
作答 approve_always → 同 approve，并写线程规则（本线程此工具不再问）
作答 deny + message → 续跑：不执行，落 ok=false 的 tool_result（含理由）
超时（expires_at）  → 清扫标 timeout；再作答 → 409 approval_decided
线程删除            → 级联删 pending（已有）
```

不变量：任何时刻 `project()` 出来的消息里，每个 `assistant.tool_calls[*].id`
都有对应 `tool` 消息（中断 → 续跑必须成对补上，已有测试守）。

## 5. 为什么不抄 `hitl_response`

dsalpha 把作答塞回 `POST /messages`，因为它要从 LangGraph 检查点恢复图。
我们的真相是 items：审批行在 DB、历史在 items，`/approvals/{id}/answer`
是**唯一动作**，语义清晰且可审计。

保留的兼容点：`interrupt` 事件形状、`decision`/`message` 字段、`action_requests[]`
与 dsalpha 一致，前端卡片不需要两套代码。

## 6. 批量审批

模型一次响应可能发多个危险调用（例如同时 publish 两个制品）。规则：

```
一个中断带全部需要审批的调用（action_requests[] 有多条）
每条各自 pending + 各自 item（id 稳定，不重复）
作答逐个推进：答一个就续跑一次；未答的仍是 pending
不做"批状态机"：前端只是把 N 张卡渲染在同一个 interrupt 下
```

## 7. 审计与清理

- `approvals` 行保留终态（approve/deny/timeout/cancelled），不删；
- worker 每轮清扫：`expires_at < now()` 的 pending → `expired` + `decision='timeout'`；
- 用户拒绝理由写 `decision_message`，也进 item 的 `message`（前端卡片显示）；
- 指标：`approvals_pending` gauge、`approval_wait_seconds{decision}`（已有）；
  新增 `approvals_total{kind,decision}` 便于看"哪类动作最常被拦"。

## 8. 领域授权（单独建模）

| 领域 | 结构 | 语义 |
|---|---|---|
| **交易** | `trading_permissions(user_id PK, level, agreement_version, agreed_at)` + append-only 事件表 | `no_trading / approve_each / plan_first / autonomous`；跳过审批的档位必须记协议版本 |
| **出网** | `egress_grants(user, workspace, credential_ref, destination, kind)` | 授权到**精确目的地**；存引用不存凭据，撤销立即生效 |
| **订单** | `order_attempts` | 无审批下单的追责证据（v1 不做，仅保留设计） |

这三者**不进**通用审批表：它们的生命周期、失效条件、审计要求都不同。

## 9. 迁移与兼容

1. 新增迁移 `0037_permissions.sql`：审批行的 `action_kind` / `tool_call_id` /
   `decision_message` / `attempt_id`、决策值域加 `cancelled`、
   `approvals_pending_by_owner_action` 索引；**用户偏好不加列**（§3.5）；
2. `DEFAULT_GUARDED_TOOLS` 从 ["write_file","run_command","execute_code","publish_artifact"]
   收敛为 ["publish_artifact"]；本地执行面（`ROOSTBOT_ALLOW_LOCAL_EXEC=1` 生效）自动把
   `run_command`、`execute_code` 加回去（入口在 `bot_resolver::guarded_tools`，
   判定在 `sandbox::is_local_exec_surface`）；
3. 旧数据：已有 pending 审批的 `action_kind` 默认 `tool_approval`，`tool_call_id` 为空
   （续跑时回退到"审批 id 作为 call_id"，与今天行为一致）；
4. 前端：卡片读 `kind`/`message`/`tool_call_id`，作答带 `message`；`action`/`payload`/
   `decision` 的旧形状不变；
5. `approve_always` 仍写线程规则——保留；用户偏好是新增的第二层，不冲突。

## 10. 测试矩阵

| 场景 | 断言 |
|---|---|
| 日常 write_file / run_command（沙箱执行面） | 不产生审批行，直接执行 |
| 同一命令（本地执行面） | 仍弹卡（名单自动加回）|
| `publish_artifact` | 工作区内发布不弹；跨出工作区才弹 |
| 用户偏好 `auto_approve_workspace_create=true` | 该类动作不弹卡；false/缺省弹 |
| 偏好值非 bool | 400 `invalid_preference`，不猜 |
| 偏好读取时机 | 提出调用时求值一次，作答后不二次判定 |
| 批量 2 个危险调用 | 一个 interrupt 两条 action_request；`index/count` 正确 |
| 逐个作答 | 答 A 后续跑 A，B 仍 pending |
| deny + message | tool_result 含理由，`decision_message` 落库、item 同步 |
| 真实 `tool_call_id` | 续跑 item 的 call_id 与模型调用一致 |
| 超时后作答 | 409 `approval_expired` |
| 取消 | 中断回合 `/cancel` → 200 `no_active_run` |
| 历史不变量 | 中断→续跑后 `project()` 无悬挂 tool_call |
| 配置解析 | `ROOSTBOT_GUARDED_ACTIONS` 覆盖 / 非法值启动失败 |
| 旧数据兼容 | `action_kind` 缺省 = tool_approval，message/tool_call_id 为 None |
| `approve_always` | 写线程规则，后续同工具不再弹 |
| 权限隔离 | 别人的审批 → 403（契约）/ 线程不存在 → 404 |

## 11. 分批实施

```
P1（已落地）：ActionKind + 守卫名单收敛 + message/tool_call_id + 迁移 0037
P2（已落地）：用户级永久允许（payload 严格布尔 + 提出时求值 + 设置页字段）
P3（另批）：egress_grants（出网目的地级授权，接 sandbox policy 的 network）
P4（另批）：交易协议 / 订单审批（v1 不做，保留设计）
```

## 12. 未决问题（已拍板）

1. **本地执行面的默认值**：要求显式 `ROOSTBOT_ALLOW_LOCAL_EXEC=1` 才把
   `run_command` / `execute_code` 加回审批名单。理由：本地命令没有隔离边界；
   开关没开时 local provider 本身不可用，不会出现"能跑但不问"的窗口。
2. **`publish_artifact` 的边界**：只有**跨出当前工作区**才弹卡。判定复用
   `roostbot-tools` 的 `is_within_workspace`（`LocalFs::resolve` 唯一一套路径边界：
   绝对路径/`..`/NUL/符号链接逃逸都算跨出）。
3. **用户偏好的生效范围**：**先全局**（`user_preferences.payload`，不按工作区）；
   需要时再加范围列 / 对象。

## 13. 实现状态（P1+P2）

**已落地**：

- `roostbot-core::ActionKind`（protocol re-export）：`tool_approval` /
  `workspace_create` / `workspace_delete` / `thread_delete` / `delegate`；
  item 的 `kind` 缺省 = `tool_approval`；
- `ApprovalRequest` item 加 `kind` / `message` / `tool_call_id`（加性、默认 None）；
- 名单收敛：`DEFAULT_GUARDED_TOOLS = ["publish_artifact"]`，本地执行面加回
  `run_command` / `execute_code`；`ROOSTBOT_GUARDED_ACTIONS` 严格解析
  （非法值 = 启动失败，`apps/server` 校验）；
- interrupt payload：`kind` / `approval_id` / `action` / `tool_call_id` /
  `reason` / `payload` / `index` / `count` + `action_requests[*]`（含 `kind` 与
  真实 `tool_call_id`）；
- 作答：`POST /approvals/{id}/answer` 接受 `message`（≤500 字），deny 文案
  `用户拒绝执行 {action}：{message}`；`decision_message` 落库、审批 item 同步；
  续跑 `ToolCall.id` 取审批行的真实 `tool_call_id`（旧行回退审批 id）；
- 用户级永久允许：`ApprovalPreferences` 在 `ApprovalGate` 提出调用时读一次，
  命中直接 Continue（不落行、不发 item）；`PUT /users/me/preferences` 严格
  bool 校验；
- `publish_artifact` 边界：`PublishArtifactBoundary` 用 `is_within_workspace`
  判定，工作区内发布不弹卡。

**延后**：

- `workspace_delete` / `thread_delete` / `delegate` 目前**没有工具产生**，只有
  枚举、判定路径与单测（测试注入的假调用）；真实工具留给对应的
  `manage_workspaces` / `manage_threads` / 交棒批次；
- `attempt_id`（订单 keyed 决策）只有列，v1 不写；
- P3 `egress_grants`、P4 交易协议 / 订单审批；
- 前端设置页的两个开关（本批只保证后端契约与校验）。

