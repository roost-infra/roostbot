# 电脑：磁盘读数与桌面

对齐 dsalpha 的三件事：存储条显示已用/总量、有桌面才能接管、对话侧 FilePanel 有独立的「电脑」tab（不是浏览器）。

## 磁盘

对 `status=running` 且 `kind!=ssh` 的机器：

| 调用 | 命令 | 写入 |
|---|---|---|
| `GET /computers`、`GET /computers/{id}` | `df -kP /` | `disk`（`used_bytes` / `total_bytes` / `free_bytes` / `measured_at` / `level`）和 `disk_free_bytes` |
| `GET /computers/{id}/storage` | 同上，外加每个工作区目录 `du -sb` | 前端 `ComputerStorage`：`disk`、`workspaces[]`、`other_bytes`、`live`。旧字段 `used_bytes` / `quota_bytes` 仍在 |

`ssh` 不跑 `df`：那会量到用户自己机器的宿主盘，前端把这种机器当成「没有配额、不报告」。

缓存 30 秒。冷启动最多等 1.5 秒；超时或命令失败时，有上一份就原样返回并设 `disk.stale=true` / `storage.stale=true`，没有就 `disk: null`。过期缓存的列表请求先交旧值，刷新在后台做，不挡整页。

`level` 取剩余字节和占比里更严重的一档：

| level | 条件 |
|---|---|
| `critical` | 剩余 < 512MiB，或 < 5% |
| `warning` | 剩余 < 2GiB，或 < 10% |
| `notice` | 剩余 < 5GiB，或 < 20% |
| `healthy` | 其余 |

前端 `computerDiskUi` 只把 `level` 映射成颜色。有 `disk` 就显示「已用 / 总量」，不再显示 “Storage not measured yet”。

## 桌面

传输是 #47 的截图 WebSocket，不是 noVNC：`desktop_transport=screenshot`，`ws_url` 为 `/ws/v1/computers/{id}/desktop`。会话仍是 ticket + `ControlLease`（control 独占，takeover 结束旧 control）。noVNC 直连未做，原因与前置见 `browser.md` §7.3（#84）。

| 机器 | `desktop_state` | `desktop_transport` | 页面 |
|---|---|---|---|
| 非 Daytona，或部署没有桌面运行时 | `null` | `null` | 不给接管按钮 |
| Daytona，computeruse 在跑 | `ready` | `screenshot` | 预览 + 接管 |
| Daytona，端点在但进程没起来 | `off` | `screenshot` | 可启动桌面；接管会 `POST /computeruse/start` |
| Daytona，机器在 `starting` | `starting` | `screenshot` | 只显示启动中 |
| Daytona，`GET /computeruse/status` 404 且沙箱还在 | `null` | `null` | 不给按钮。`POST .../desktop/takeover` 回 **501** `desktop_unavailable`，`message` 说明缺 computeruse |

### Snapshot 前置条件

Daytona 桌面走 toolbox 的 `/computeruse/*`（状态、启动、PNG 截图、键鼠）。镜像里要有 X / VNC 和 computeruse 服务。

`daytonaio/sandbox:0.9.0` 是纯执行镜像，没有这条路由。对它接管会 501，文案点名这个 snapshot，不会画出一个点了没反应的按钮。换带 computeruse 的 desktop snapshot 之后，同一条 `GET /computers` 会变成 `desktop_state=ready`。

docker / local 的桌面实现固定 `DesktopError::Unavailable`（镜像里没有 Xvfb）。ssh 没有服务端桌面。

## FilePanel「电脑」tab

工作区有 computer，且 `desktop_state` 是 `off` / `starting` / `ready` 时，文件面板在「浏览器」旁边给出「电脑」：

- `off` 且机器没在跑：唤醒（`POST /computers/{id}/start`）
- `starting`：只显示启动中
- `ready`：`DesktopPreview` + 接管（同一条 desktop WS）

没有 computer，或 `desktop_state` 不是这三态（没有桌面是 `null`），不显示这个 tab。浏览器 tab 仍是 Chromium，不复用这块。

## 测试没覆盖的部分

CI 用假 exec / 假桌面运行时：`df` 解析、storage 形状、`ready` 时的 transport、没有 computeruse 时的 501 文案、FilePanel 三态。没有连真实的 Daytona desktop snapshot。上线前用带 computeruse 的 snapshot 看一次：`/computers` 的已用/可用、接管进得了桌面、对话侧「电脑」tab 能预览。
