# ADR 0011：agent 执行放进"一个 workspace 一个容器"

- 状态：接受
- 日期：2026-11-26

## 背景

dsalpha 的 loop 与 API 同进程、多租户共享 DB；它为此建了 `WriterGuard`（每 run 一条物理连接、
同时承载 advisory lock + 终态 SQL + 该 run 的 saver）、30 个部分唯一索引、17 种 outbox job、
跨 worker 取消广播、恢复扫描器。这些**不是 LangGraph 带来的**，是"多租户共享进程 + 共享 DB"带来的。

## 决策

1. **控制面不执行 agent 代码**：只做鉴权、回合账本、事件落库、SSE 扇出、token 签发。
2. **执行在 runner 里**，一个 workspace 一个容器；native loop 与 ACP harness 都在 runner 内。
3. **runner 不连数据库**：事件推给控制面落库。
4. **只有一个代码路径**：自托管时容器退化为本机子进程，协议不变。

## 代价

- 要建 runner 协议（4 个端点）、workspace token、镜像与发布流程。
- 冷启动：容器拉起有延迟（roost-cloud 用 `ready` 文件 + readinessProbe 解决）。

## 迁移路径

MVP 可先在 API 进程内跑 native loop，但必须：事件走 `RuntimeSink`、账本在控制面、
取消按 `turn_id`。三条满足后，切到容器只需替换 `AgentSession` 的实现。

## 何时重估

- 如果单机自托管成为主要形态（部署成本压过隔离收益），可把默认改为 B（独立子进程）。
- 如果多租户安全要求提高，把容器换成 gVisor / Kata / 微虚拟机，协议不变。
