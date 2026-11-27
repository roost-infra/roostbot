# T6 prompt：Vault 定稿（真加密 / 用户级 / 指纹收敛 / blueprints）

> 前置：无（可与 T3 并行）。T3 负责 overlay 写文件，本任务只提供"数据 + 每 run 的 vault 文件"。

---

你负责 **Vault 定稿**：把占位实现换成真加密，把作用域从工作区改为用户，并补上指纹收敛与 blueprints。

## 工作目录

```bash
cd /Users/hjx/roostbot && ./scripts/wt.sh new vault-finalize
cd /Users/hjx/roostbot-wt/vault-finalize
export CARGO_TARGET_DIR=/Users/hjx/roostbot-wt/.target-vault-finalize
```

## 第一步：先读 dsalpa，再动手（硬性）

1. `/Users/hjx/dsalpha/src/server/database/user_vault_secrets.py`（**全文**：pgcrypto 加解密、`MAX_SECRETS_PER_USER=50`、
   `_VAULT_FINGERPRINT`、`get_user_vault_snapshot` 的"一条语句读快照+指纹"、`reveal_user_secret`）
2. `/Users/hjx/dsalpha/src/ptc_agent/core/sandbox/vault_helper.py`（沙箱 `vault` 模块与"电脑根共享一个 vault"的由来）
3. `/Users/hjx/dsalpha/src/server/services/computer_manager/_mcp.py:85-115`（**指纹收敛循环**：发布后重读指纹、变了重取再发布）
4. `/Users/hjx/dsalpha/src/server/services/computer_manager/_provisioning.py:250-300`（vault 在资源同步里的位置）
5. `/Users/hjx/dsalpha/src/ptc_agent/config/core.py:262`（`VaultBlueprint` 元数据）
6. 我们：`crates/roostbot-api/src/secrets.rs`（`SecretBox`/`V1SecretBox`，base64 占位）、
   `crates/roostbot-api/src/routes/mcp_vault.rs`、`crates/roostbot-store/src/mcp/`、
   `assets/mcp/mcp_client.py`（T2 的 `${vault:NAME}` 解析与 `ROOSTBOT_MCP_VAULT_FILE`）

汇报里先写"我读到了什么"：为什么 dsalpa 把作用域从工作区改成用户；指纹为什么不解密就能算；收敛循环在解决什么竞态。

## 任务 A：真加密（`V2SecretBox`）

- 用 **`ring::aead::AES_256_GCM`**（`ring 0.17` 已在依赖里，见 `crates/roostbot-api/Cargo.toml`，不要引新 crate）；
- 密钥：`ROOSTBOT_VAULT_KEY`（32 字节 base64）。**prod 未配置 → 启动失败**；dev 未配置 → 用固定 dev key + WARN（写清"dev only"）；
- 密文格式 `v1:<nonce_b64>:<ct_b64>`；`seal/open` 幂等；
- **惰性升级**：`open()` 遇到旧 `v0:` 前缀 → 用 V1 解开并返回，同时在**下一次写入**时落成 `v1:`（读路径不写库）；
- 保留 `fingprint()` 语义（sha256:hex16），但**沙箱发布的指纹改用"库内密文聚合"**（见任务 C）。

## 任务 B：作用域改为用户级

- 迁移 `0030_user_vault.sql`：新表 `user_vault_secrets(user_id, name, value BYTEA, description, created_at, updated_at)`，
  `UNIQUE(user_id, name)`，上限 50；把现有 `mcp_vault_secrets` 的行**按 workspace 的 owner 上卷**到用户级
  （同名冲突取 updated_at 最新的，旧表保留只读一段时间，注释写清迁移策略）。
- HTTP 契约**不变**（仍是 `/mcp/vault/secrets` 那 4 条），但后端落用户级——在 docstring 里写明"路径沿用以兼容，
  语义已是用户级"。
- 工作区级 override：**v1 不做**，写进"明确不做"。

## 任务 C：指纹 + 发布收敛

- `vault_snapshot(user_id) -> (BTreeMap<String,String>, fingerprint)`：**一条 SQL** 同时取指纹与密文，
  指纹 = `md5(string_agg(name || ':' || md5(value) ORDER BY name))`（与 dsalpa 等价，不解密）；
- 发布：`publish_vault_for_run(state, user_id, server_refs, run_dir)`：
  只挑**该工作区启用 server 实际引用的 secret 名**（从 `mcp_servers.env_refs`/`header_refs` 收集，
  这是比 dsalpa 更严的最小权限），写入 `<run_dir>/mcp_vault_secrets.json`，权限 0600，
  目录 0700；run 结束删除；
- 收敛：发布后重读指纹，不一致则重取重发，最多 3 次，然后 WARN 留给下一次变更推送；
- 接线：`turn.rs` 起回合时调用（拿 `run_dir` 与 workspace 的 server 引用）；引用为空则不写文件。

## 任务 D：blueprints

`GET /api/v1/mcp/vault/blueprints`：从**插件 manifest**（`plugin_fanout` 已存 `mcpServers.env` 的键名）
与 builtin 清单收集 `{name, label?, description?, regex?, docs_url?, used_by: [server...], configured: bool}`；
没有 → 200 + 空列表。**不建表**，"recommended but not set" 来自现存的引用集合。

## 明确不做

- `GET /mcp/vault/secrets/{name}/reveal` —— **永不提供**（我们的不变量：明文永不出控制面）；
- 沙箱内的通用 `vault` Python 模块（`from vault import get`）—— dsalpa 有，我们**不给**：
  一段被注入的代码就能把用户全部密钥读进上下文。只允许 `${vault:NAME}` 引用；
- KMS（`V2` 只是自管密钥；换 KMS 时只改 `SecretBox` 一处）。

## 测试（≥14）

1. `V2` 加密/解密往返；错误密钥解不开（认证失败）
2. `v0:` 旧值能读，且下一次写入变 `v1:`
3. prod 无 `ROOSTBOT_VAULT_KEY` 启动失败；dev 有 WARN
4. 用户级唯一约束与 50 条上限
5. 迁移把工作区级行上卷到用户级（同名取最新）
6. 指纹：写入变化 → 指纹变；描述变更 → 指纹不变（如果实现 description 不在指纹里）
7. 只发布被引用的 secret（引用了 A 不引用 B → 文件里只有 A）
8. 文件权限 0600 / 目录 0700（断言 mode）
9. 无引用 → 不写文件
10. 收敛：第一次指纹不一致 → 重试后最终一致（用可注入的 store 假实现）
11. blueprints 形状 + `configured` 正确
12. list 不返回明文（只有 masked/fingerprint）
13. reveal 路由不存在（404）
14. 沙箱里 `import vault` 必须失败（我们没给这个模块——用 T2 的测试夹具断言）

## 门禁

```bash
cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```
基线 **874 测试**。**不要跑 pg-smoke**（Docker 目前不可用）。磁盘 ~38G。

## 汇报（≤14 行）

- 分支 + commit、测试数
- **"我读到了什么"**（作用域迁移理由、指纹原理、收敛竞态）
- V2 的密钥管理（prod/dev 差异）与 v0 惰性升级
- 只发布被引用密钥的实现（最小权限）
- 与 dsalpa 的差异（reveal 不给、通用 vault 模块不给、工作区 override 不做）
