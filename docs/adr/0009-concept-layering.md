# ADR 0009：三套设计的分层与可见性

- 状态：接受
- 日期：2026-11-26

## 背景

我们同时引入了三个来源的设计：dsalpha（资源与租户）、Codex（thread/turn/item、策略对象）、
roost-cloud（四层运行时：Provider × Adapter）。担心的是"抄了这么多，接口还连贯吗"。

## 决策

按**可见性**分三层，并且只让第一层进 API：

1. **前端可见**：Thread / Turn / Item / Workspace / User + 5 个事件 + 9 个错误码 + capabilities。
2. **内部可观测**：Run、Provider、Adapter、SandboxPolicy、ExecPolicy、Job、Outbox。
3. **完全内部**：checkpoint、ACP 帧、exec-server UDS、配置分层、advisory lock。

具体裁决：`run` 不进 API（对外只有 turn）；`workspace` 是产品名词、`runtime` 是部署形态；
`SandboxPolicy` 简化成三值 `Workspace.access`。

## 代价

- 需要在适配层做"概念翻译"（例如把 provider 名从日志里剥掉），多一层心智负担。
- 某些有用的内部信息（如具体的 `excluded` 路径）前端看不到，排障要查服务端日志。

## 何时重估

如果前端需要"高级沙箱设置"面板（用户自定义 writable_roots），就升级 `Workspace.access`
为一个带可选细节的对象，并升 `/v2`。
