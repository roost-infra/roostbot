# T5 prompt：egress relay（per-session grant）

> 前置：T1 合并；T3 可并行（relay 凭据文件由它写进沙箱）。可与 T4 同时做。

---

你负责 **T5：控制面 egress relay**——沙箱不持有 vendor 凭据，只拿 per-session grant 调用。

## 工作目录

```bash
cd /Users/hjx/roostbot && ./scripts/wt.sh new mcp-t5-relay
cd /Users/hjx/roostbot-wt/mcp-t5-relay
export CARGO_TARGET_DIR=/Users/hjx/roostbot-wt/.target-mcp-t5-relay
```

## 第一步：先读 dsalpha，再动手（硬性）

1. `/Users/hjx/dsalpha/src/server/services/egress/__init__.py`（包说明 + `fold_tool_name`）
2. `/Users/hjx/dsalpha/src/server/services/egress/relay.py`（**全文**：authenticate → authorize →
   attach credential → stream；**header allowlist 双向**）
3. `.../egress/{jsonrpc.py,limits.py,grant_scope.py,credentials.py,relay_jwt.py,session_binding.py}`
4. `/Users/hjx/dsalpha/src/server/app/egress_relay.py`（`POST /v1/egress/{grant_id}` 入口）
5. `.../egress/direct_tools.py` 里 "the host dials its own relay on loopback with a relay JWT"
6. 我们：`docs/design/mcp-implementation-plan.md` T5、`crates/roostbot-api/src/secrets.rs`（签名原语）

汇报里先写"我读到了什么"，重点：
**为什么 relay 必须解析 JSON-RPC 而不是做通用 HTTP 代理**；header allowlist 两个方向各防什么。

## 第二步：实现

### 数据

迁移 `0030_egress_grants.sql`：

```sql
egress_grants(grant_id uuid pk, user_id, workspace_id, server_name,
              destination text,        -- grant 创建时锁定的唯一目标
              credential_ref text,     -- vault 里的 secret 名（值不落库）
              created_at, expires_at, revoked_at)
```

### 端点

`POST /v1/egress/{grant_id}`：
- **认证是 relay JWT，不是用户 JWT**：`Authorization: Bearer <relay_jwt>`，
  内容 `{workspace_id, grant_id, exp}`，用 `ROOSTBOT_EGRESS_RELAY_SECRET` HMAC 签名；
  token 由宿主每次会话重新签发（**不许长期有效**，≤1h）；
- **授权**：grant 行的 `destination` 必须与请求目标一致（grant 创建时锁定，之后不可改）；
- **请求体必须严格 JSON-RPC 规范化**：拒绝 batch、重复键、非对象帧；重新紧凑序列化后再转发
  （vendor 永远看不到客户端原始字节）；`MAX_BODY_BYTES = 256 KiB`；
- **工具策略在 body 上执行**：`tools/call` 的 `name` 折叠后：
  - 若该工具绑定为 `direct`-only → **403 `tool_not_sandboxable`**（这是 relay 的第二职责）；
  - 若在 denial 清单 → 403 `tool_denied`；
- **凭据**：每次请求从 vault 新解析（轮换/吊销即时生效）；附着 header；
- **header allowlist 双向**：沙箱的 relay `Authorization` 不转发给 vendor；
  vendor 的 `Set-Cookie` / `WWW-Authenticate` 不回给沙箱；
- **限流**：按 grant 的 RPM 120 / 并发 4；**存储不可达时 fail open**（限流是保护不是安全边界，文档写明）；
- 响应透传 vendor 状态码与 body（不吞 4xx/5xx）。

### 沙箱侧凭据

宿主每次会话写 `<ws>/.agents/tools/.egress_relay.json`：

```json
{"relay_base_url": "...", "token": "...", "grants": {"<server>": "<grant_id>"}}
```

权限 0600、run 结束删除。T2 的客户端读它（`_resolve_relay` 的等价物）。

## 测试（≥12）

1. 无 token / 过期 token → 401
2. token 里 workspace 不匹配 → 403
3. grant 目标被改（请求打到别的 host）→ 403 `grant_mismatch`
4. `direct`-only 工具 → 403 `tool_not_sandboxable`
5. denial 工具 → 403 `tool_denied`
6. batch 请求 / 重复键 / 非对象 → 400 `invalid_jsonrpc`
7. body >256 KiB → 413
8. 凭据轮换后下一次调用用新值（用假 vault）
9. vendor 的 `Set-Cookie` 不出现在响应
10. 沙箱的 relay Authorization 不转发（假 vendor 断言收到的 header）
11. 限流：超过 RPM → 429 + `Retry-After`
12. 吊销 grant 后立即 401/403

## 门禁

```bash
cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```
不要跑 pg-smoke。

## 汇报（≤14 行）

- 分支 + commit、测试数
- **"我读到了什么"**（JSON-RPC 解析的必要性、header 双向白名单）
- token 签发与校验的落点
- 工具策略在 relay 上怎么判定（与 T1 的绑定共用哪段代码）
- 与 dsalpha 的差异（诚实：Redis 限流 → 我们用什么、fail-open 取舍）
