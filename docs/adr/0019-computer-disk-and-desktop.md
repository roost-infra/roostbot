# ADR 0019：运行中的机器现场读磁盘，桌面状态跟 computeruse 走

- 状态：接受
- 日期：2026-11-28

## 结论

`GET /computers` 与 `GET /computers/{id}/storage` 对**正在跑**且不是 `ssh` 的机器执行 `df -kP /`（storage 再对每个工作区 `du -sb`），填 `disk` / `disk_free_bytes`。读数缓存 30 秒；刷新失败保留上一份并标 `stale`，列表不等待过期读数的重测。

Daytona 的 `desktop_state` / `desktop_transport` 只在桌面运行时确认有 computeruse 时才填（`transport=screenshot`，即 #47 的截图 WS）。没有桌面时这两个字段是 `null`，接管回 **501** `desktop_unavailable`，`message` 写明缺什么。不给可点的死按钮。

## 代价

- 每台正在跑的机器，列表冷启动最多多等一次 1.5 秒的 `df`（与已有 metadata 超时同级，并行）。
- `level` 由本服务按剩余字节和占比分档（见 `docs/design/computers.md`），不再等 provider metadata 自带。
- 没有 computeruse 的 snapshot（`daytonaio/sandbox:0.9.0`）接管不了，只能 501。

## 何时重估

- 若 dsalpha 的分档阈值与这里不一致，并且告警误报 → 改 `disk_level` 一处。
- 若桌面改走 noVNC 而不是截图 WS → `desktop_transport` 从 `screenshot` 换成前端已有的 `novnc` / `vnc-ws`。
