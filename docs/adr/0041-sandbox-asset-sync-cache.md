# ADR 0041：沙箱资产 / 技能同步用签名 + 30s TTL 缓存

- 状态：接受（issue #215）
- 日期：2026-11-30
- 关联：ADR 0030（远端 provider 以沙箱为工作区唯一权威）

## 结论

Daytona provider 的宿主 → 沙箱同步在冷启动种子之外加一层**可跨进程**的缓存：

- 签名 = SHA-256(`workspace_id` + 排序后的 `SandboxSpec.env` + 排序后的上传清单
  `相对路径 / size / mtime_ns`)；平台技能 manifest、MCP 配置版本、资产版本由
  控制面放进 `env` 即可参与签名。
- 缓存在**沙箱内**：`.roostbot/.asset-sync-<sandbox-id>.json`
  （`workspace_id, signature, synced_at_ms, files`），控制面重启 / 多副本共享同一台
  沙箱时仍然有效。
- 已初始化沙箱再次 `create`：签名一致且 `now - synced_at_ms < 30s` → 跳过上传
  （日志 `cached`）；否则执行一次同步，但**只补宿主侧新增、缓存里没有的文件**，
  不覆盖沙箱已存在的文件。缓存在沙箱里按 `workspace_id` 隔离，不匹配时只重建基线。
- 并发 `create` 共用按 sandbox id 的 `seed_locks` + 沙箱内 `done` 标记，保证每个
  沙箱只上传一次；31s 边界按严格小于判定（正好 30s 视为过期）。

## 代价

- **只补缺失，不推送已有文件的新内容**：宿主修改一个已在沙箱里的文件不会触发覆盖
  （ADR 0030 的权威性优先）。需要这种能力的资产应走独立、可判定的资产路径，
  而不是把整个工作区当同步面。
- TTL 到期本身不重传同一份字节；它触发一次"重新核对清单 + 补缺失"。vault /
  connector secret 没有版本号的问题在当前 provider 层仍未解决（env 只在 create
  传，见 `docs/design/sandbox-providers.md` §11），TTL 只是给未来密钥下发留的失效
  窗口。
- 每次已初始化沙箱的 `create` 都要扫一遍宿主清单（只读 metadata，不发上传请求）；
  2000 文件上限内的成本可接受。
- 缓存写失败不阻塞 `create`（`done` 标记才是正确性依据），代价是下一次会走保守路径
  重建基线。

## 何时重估

- 平台把 skills / MCP 配置做成独立、带版本的资产目录后，签名直接取资产版本，
  TTL 可以放宽或去掉。
- provider 支持运行时 env / secret 更新（`update_secrets`）后，TTL 是否保留取决于
  密钥系统是否有版本号。
- 若产品要求宿主修改同步到已初始化沙箱，需要另立显式冲突策略（双向 / 用户确认），
  不能靠扩大上传范围悄悄覆盖。
