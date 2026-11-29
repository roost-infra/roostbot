---
name: remote-coder
description: 把边界清晰的 GitHub issue 交给远程 coder（Daytona 沙箱 + Claude Code/DeepSeek）实现并开 PR；用于把本地 worker 的编码负载卸载到云端。
---

# remote-coder

## 何时用

- issue 边界清晰、单 crate/少量文件（如补端点、加校验、单点修复）
- 本地 worker 排队/内存紧张，需要并行
- 不适合：跨多 crate 的架构改动、需要大量交互调试、镜像/交付链路类大改

## 流程

1. `remote_coder_start({ issue })` → 返回 `job_id`
2. 轮询 `remote_coder_status({ job_id })`，看 `status`（queued/running/done/failed）
3. `done` 后拿 `prUrl`，按正常 PR 流程等 CI + review
4. 卡住/不需要了：`remote_coder_stop({ job_id })` 删沙箱

## 规则

- 只对单点任务用；大任务仍交本地 worker
- 产出必须过 CI 与 reviewer，不自动 merge
- 任务失败看 `log_tail`；必要时加 `instructions` 重跑
- 每个任务一个沙箱，注意并发额度
