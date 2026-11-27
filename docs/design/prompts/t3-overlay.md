# T3 prompt：工作区 overlay 生成

> 等 T1（快照+绑定）、T2（沙箱客户端）合并后再派。派之前把 `<slug>` 换成实际分支名。

---

你负责 roostbot 的 **T3：工作区 MCP overlay 生成**——把"这个工作区启用了哪些 MCP server"
变成沙箱里 agent 能 `import` 的真实模块。

## 工作目录

```bash
cd /Users/hjx/roostbot && ./scripts/wt.sh new mcp-t3-overlay
cd /Users/hjx/roostbot-wt/mcp-t3-overlay
export CARGO_TARGET_DIR=/Users/hjx/roostbot-wt/.target-mcp-t3-overlay
```
提交到 `feat/mcp-t3-overlay`，不 merge/rebase/push。

## 第一步：先读 dsalpha，再动手（硬性，不许跳过）

1. `/Users/hjx/dsalpha/src/ptc_agent/core/sandbox/tool_overlay.py`（**637 行，全文**）——
   重点：文件头 1-16 行的两级与 flock 理由、`_SCRIPT`（156-470 行：`merge_ledger` 的 claim 账本、
   `prune_union` 的 sweep、`link_overlay` 的符号链接、`config_version` 在锁内戳）、
   `install_tool_modules`（480 行起：两次往返——先批量上传、再一次沙箱内 reconcile）
2. `/Users/hjx/dsalpha/src/ptc_agent/core/tool_generator.py`：
   `generate_tool_module`（117）、`generate_tool_documentation`（552）、
   `generate_client_config`（635）、`compose_mcp_client_code`（785）
   —— **我们与它不同**：wrapper 里用 `from tools.mcp_client import call_tool`
   （包内绝对导入；dsalpha 用顶层 `from mcp_client import ...`，因为它额外把
   `_internal/src` 放进了 sys.path，我们不这么做）
3. `/Users/hjx/dsalpha/src/ptc_agent/core/sandbox/mcp_sanitize.py`（`is_untrusted_server`、`sanitize_tool_name`）
4. `docs/design/mcp-connectors.md` §4、`docs/design/mcp-implementation-plan.md` 的 T3 小节（**目录形态已裁定**）
5. 我们现有 PTC：`crates/roostbot-tools/src/code_exec.rs`（`.roostbot/sdk/` + `sitecustomize` 的布置方式）

汇报里先写一段"我读到了什么"：两级 tier 各自装什么、claim 账本为什么必须在沙箱内合并、
`config_version` 为什么在锁内写。

## 第二步：实现（Rust 侧 + 沙箱脚本）

### 目录形态（已裁定）

```text
<ws>/.agents/tools/            ← 本身就是 Python 包 tools
  __init__.py
  mcp_client.py                ← 从 assets/mcp/mcp_client.py 拷入（T2 的产物）
  mcp_client_config.json
  <server>.py                  ← wrapper
  <server>/docs/<tool>.md
<ws>/.agents/.internal/tools/  ← 机器级并集（agent 够不到，不进 sys.path）
<ws>/.agents/.internal/tools/.union.json   ← claim 账本 + config_version
```

`sys.path` 加 `<ws>/.agents`（**不是** `.agents/tools`）。

### 要写的东西

1. **config 生成**（`mcp_client_config.json`）：
   ```json
   {"servers": {"<name>": {"transport":"stdio","command":"...","args":[...],
                           "env":{"KEY":"${vault:KEY}"},"enabled":true}},
    "computer_config_version": 7}
   ```
   只包含**本工作区启用**的 server；禁用的不写条目。

2. **wrapper 生成**（每 server 一个 `.py`）：照 `generate_tool_module`——
   docstring 用工具描述（untrusted server 要 sanitize）、参数按 JSON Schema 生成带类型注解的签名、
   函数体一行 `call_tool("<server>", "<tool>", {...})`；**文件头固定**是
   `from tools.mcp_client import call_tool`（不要 `from mcp_client import`——
   sys.path 里只有 `<ws>/.agents`）。`tools/__init__.py` 必须保持空（不放任何 import）。
   工具名冲突时按 `sanitize_tool_set` 去重。

3. **文档树**：每个工具一个 `.md`（名字、描述、参数、示例），写在 `<server>/docs/`。

4. **沙箱内 reconcile 脚本**（一次往返，`flock` 30s 超时）：
   输入 JSON（账本路径、锁文件、本工作区 claim、本工作区 server 集、链接计划）。
   做四件事：合并 claim（本工作区加入/退出）→ 清理全并集里没人 claim 的 wrapper 与文档 →
   重建工作区符号链接（**先 `remove` 再 `symlink`**，因为旧 overlay 的实体目录会让链接落进目录里）→
   在锁内写 `config_version`。

5. **Rust 侧入口**：`install_workspace_tools(state, workspace_id)`：
   - 读启用 server（工作区级 + 用户级 `new_workspaces`）→ 快照（T1）→ 生成文件；
   - **local provider**：直接写文件 + `std::process` 跑 reconcile（或者也用 shell）；
   - **docker/daytona**：`ExecServer::write` 批量上传 + `exec` 跑 reconcile；
   - 触发点：MCP 配置变更（create/update/enable/binding）、`start` 工作区、回合开始前（幂等，版本没变就跳过）。

6. **版本化**：账本里 `config_version: u64`，任何配置变更 +1；工作区 config 里写它；
   客户端据此判断"要不要重新发现工具"（T2 已留字段就接上）。

## 验收（端到端，必须真跑）

在 **local provider 的真实工作区目录**里：

```bash
# 1) 配一个 demo server（stdio，assets/mcp/demo_server.py）
# 2) 触发 install_workspace_tools
python3 -c "import sys; sys.path.insert(0,'/tmp/ws/.agents'); from tools.demo import echo; print(echo('hi'))"
# 必须输出 hi

# 3) 两个工作区共享同一台机器、各启用不同 server：
#    ws1 只能 import demo，ws2 只能 import other
# 4) 禁用 demo 后重新 install：
#    ws1 的 import 必须失败（ModuleNotFoundError），且 .agents/tools/demo.py 不再是链接
# 5) 账本：.agents/.internal/tools/.union.json 里 claims/dirs/config_version 正确
```

## 测试

- Rust：config 生成、wrapper 生成（含 untrusted sanitize）、链接计划、版本递增、禁用后不再出现（≥10 条）
- 一条 `#[ignore]` 的真沙箱集成（需要 local provider 目录），CI 里跳过并写明原因
- Python reconcile 脚本：至少 3 条（合并 claim、sweep、重建链接）——用临时目录跑

## 门禁

```bash
cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```
基线以当时 main 为准（T1/T2 合并后）。**不要跑 pg-smoke**。

## 汇报（≤14 行）

- 分支 + commit、测试数
- **"我读到了什么"**
- 两次往返怎么实现的（上传批次 / 沙箱内 reconcile）
- 禁用 server 后"import 失败"的实际输出
- 版本号与幂等判断的落点
- 与 dsalpha 的差异（诚实的：比如没做 `held` 机制、没做 docs sweep 的极端情况）
