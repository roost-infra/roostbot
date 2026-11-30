# ADR 0040：启动模型角色（background / compaction / fetch / fallback）

- 状态：**已定（Accepted）**
- 日期：2026-11-30
- 关联：#244、#187、[ADR 0031](0031-model-fallback-chain.md)、
  `crates/roostbot-models/src/catalog.rs`、`docs/contracts/model-catalog.md`

## 结论

1. `models.json` 顶层新增 `background` / `compaction` / `fetch` / `fallback` 四个字段。
   角色为空按回退规则展开，旧清单不用改一个字：
   - `background` → `default`；
   - `compaction` → `default`（会话自己的模型）；
   - `fetch` → `background`；
   - `fallback` 为空 = 只用条目自己的 `fallbacks`。
2. **所有角色 / 部署级 `fallback` 引用必须存在且可见，否则启动失败**（沿用 #187
   「坏链 = 启动失败」）。`fallback` 内重复同样失败。
3. 部署级 `fallback` 追加在每个模型的条目级 `fallbacks` **之后**，按 key 去重并跳过
   主模型；链仍不传递（不展开候选自己的 `fallbacks`）。
4. provider 段在启动时校验：模型引用的 provider 必须存在；非空 `base_url` 必须是
   `http(s)://host…`；非 local / 非 replay 的 `api_key_env` 不能是空变量名。
   **不要求密钥已设置**（密钥缺失仍是运行期 `available: false` / `key_missing`）；
   空 `base_url` 保留为运行期 `provider_unconfigured`，只 WARN，不启动失败。
5. `GET /api/v1/models` 的 `system_defaults` 暴露展开后的
   `background_model` / `compaction_model` / `fetch_model` / `fallback_models`，
   形状与前端 `SystemDefaults` 一致。

## 代价

- 校验比旧清单严格：模型引用不存在的 provider、非空但非 http(s) 的 `base_url`、
  空 `api_key_env` 现在会让启动失败。部署前需要核对一次 `models.json`。
- `resolve_chain` 的候选集从「条目自己的 fallbacks」变成「条目 + 部署级」；全局
  候选对每个模型都生效，不想全局兜底的部署必须留空。
- 本次只做**启动配置 + 解析 API**：标题生成仍是首条消息的启发式截断，压缩仍复用
  回合主模型，用户级的 `preferred_background_model` 覆盖属于 #238，尚未接线。
  新角色通过 `ModelCatalog::role_key` / `resolve_role_chain` 提供给后续消费者。

## 何时重估

- 标题 / 摘要 / 压缩真正切到角色模型、需要每角色独立上下文窗口或独立 provider 约束时；
- 需要按用户偏好覆盖部署角色（#238）时，把 preference 作为 `role_key` 之前的一层输入；
- 需要清单版本 / 热加载（#241 或运维要求 SIGHUP）时，再考虑 `version` 字段与 hash。
