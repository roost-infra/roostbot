# ADR 0030：远端 provider 以沙箱为工作区唯一权威

- 状态：接受（issue #174）
- 日期：2026-11-29

## 结论

远端 provider（当前是 daytona，见 `docs/design/sandbox-providers.md` §9）下，
**沙箱是工作区内容的唯一权威**：回合内文件工具与 HTTP 文件面（`/workspaces/{id}/files`
的列表 / 读 / 写 / 删 / 单次上传）共用 `workspace_composite_fs` 选出的同一个
`SandboxFs` 默认后端；`create` 时宿主 → 沙箱的上行同步只保留为**冷启动种子**，
之后宿主不再写工作区副本。local / docker / 注入执行器仍以宿主目录为默认后端，
行为不变。

`.agents/*`（用户记忆、工作区记忆、技能）**永远**是宿主 `CompositeFs` 挂载点，
不进沙箱；沙箱 shell 里 `ls .agents` 返回 404 是设计如此，不是路径 bug。

## 代价

- 远端 provider 的 HTTP 文件面对沙箱可用性变成硬依赖：`create` 失败时文件面板
  报错，而不再展示一份可能过期的宿主副本。
- 仍直接操作宿主目录的端点（流式/签名下载、分片上传、路径解析、备份）暂时不跟随
  沙箱；`ExecServer` 目前只有文本 read/write，需要先加二进制 / 元数据接口才能迁移
  （见 `sandbox-providers.md` §15 的已知限制）。
- 宿主不再保存工作区副本：备份/导出必须显式做，v1 的 `/files/backup` 仍扫宿主，
  远端 provider 下覆盖不到沙箱里的新文件。

## 何时重估

- `ExecServer` 增加二进制读写 / stat 后，把剩余 HTTP 端点迁到沙箱。
- provider 改成本地 bind mount 语义（宿主与沙箱同一份文件）时，可退回宿主默认后端。
- 若产品要求"沙箱不可用时仍能看/改宿主旧副本"，需要另立显式的只读降级方案，
  不能靠 HTTP 面悄悄读宿主。
