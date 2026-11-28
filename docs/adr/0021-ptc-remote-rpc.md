# ADR 0021：PTC 控制面 RPC 走主 HTTP 路由回连（远端沙箱）

- 状态：接受
- 日期：2026-11-28

## 背景

PTC（`execute_code`）里脚本调用控制面工具的唯一通道是控制面起的一个**回环 HTTP 桥**：
`start_rpc_bridge` 在 `127.0.0.1:<随机端口>` 监听，把 `http://127.0.0.1:<port>/call`
连同一次性 bearer token 写进沙箱 env。

这个假设只在"脚本与控制面共享网络命名空间"时成立。Daytona 沙箱在**另一台机器**上，
脚本眼里的 `127.0.0.1` 是沙箱自己，于是 `urllib` 拿到 `Errno 111 Connection refused`
（issue #105），而错误信息完全没告诉模型"这条路本来就不存在"。

## 决策

1. **回连入口并入控制面的主 HTTP 服务**：`POST /api/v1/ptc/call`，body
   `{token, tool, args}`，鉴权是**一次性 token**（`Authorization: Bearer` 或 body，
   两者都给就必须一致），不是用户 Bearer——沙箱里没有用户会话。
2. **两条通道共用一份派发**：把原来关在 `serve_rpc` 里的逻辑抽成
   `RpcSession::dispatch`，回环桥与主路由都调它。脚本看到的 `ok` / `error.code`
   逐字节一致，不会因为部署方式而改变。
3. **会话是进程内的**：`RpcSession` 捏着本次运行的 `ToolSurface` / `ToolCtx`
   （不可序列化），注册在 `roostbot-tools` 的一张 `token → session` 表里，
   `RpcBridge::drop` 立刻注销。所以 token 的寿命 = 一次 `execute_code` 调用。
4. **传输方式由 provider 决定，不由工具自己猜**：`sandbox::ptc_rpc_transport`
   把 local/docker 判成 `Loopback`、daytona/e2b/ssh 判成 `Remote`。
5. **有 `ROOSTBOT_PUBLIC_BASE_URL` 就用它**；远端 provider 没配基址时**不起通道**，
   env 带 `ROOSTBOT_RPC_REACHABLE=0`，SDK 立刻抛"本次运行没有回连通道"，
   而不是让脚本等一次 `Errno 111`。
6. **状态码只表达通道层拒绝**：401（token 不认识/不一致）、403（surface 外工具、
   `execute_code` 递归）、429（每次运行 1000 次上限）、400（请求体非法）。
   工具自己的失败（`invalid_args`…）仍是 200 + `ok:false`——沿用契约 §8
   "代码错误不是 HTTP 错误"。

## 代价

- **粘性要求**：回连请求必须落在发起这次运行的那个进程上。当前部署是单进程 API，
  但一旦多实例，ingress 必须按 run 粘住（或后面把会话搬进 Redis/共享存储）。
  这是一个真实的运维约束，写进契约 §7 了。
- 多一条公网可达的路由：安全完全押在"256 bit 一次性 token + 只在运行期间存在 +
  只认本次 surface"上。token 泄露的影响面被 `MAX_RPC_CALLS` 与 surface 白名单夹住，
  但仍等于"那一次运行的只读工具面"。
- `ROOSTBOT_PUBLIC_BASE_URL` 成了远端 PTC 的前置条件：没配 = PTC 里不能调控制面工具
  （本地文件工具与 `print` 仍可用）。
- 回环桥保留（本地 dev 与测试不依赖对外基址），于是"两条通道"需要一直保持同形，
  靠 `RpcSession::dispatch` 单点收敛。

## 何时重估

- 上多实例且拿不到按 run 的粘性路由时：会话要外置（Redis 存 token → run_id，
  dispatch 回到拥有这次 run 的 worker），这条路由就得变成"转发"而不是"本地派发"。
- 需要跨重启续用回连通道（长跑 kernel / 持久会话）时：一次性 token 的前提消失，
  要重新设计成"run 级租约 + 可撤销"，并写进 `docs/contracts/ptc.md`。
- 若 docker 也出现"够不着控制面回环"的部署形态（远端 docker daemon），
  把 docker 一并判成 `Remote`，并把 host-gateway 那条路删掉。
