# 契约：PTC（programmatic tool calling）

> 状态：**已定稿，待实现**（批次 13）
> 依赖：批次 10（执行面 / `ExecServer` / 交棒）、批次 11（Computer / 沙箱）
> 参考：dsalpha `src/ptc_agent/core/sandbox/`（`execution.py`、`mcp_client_runtime.py`、
> `turn_cwd_sitecustomize.py`）

---

## 1. 它解决什么

模型直接调用工具时，每次调用的**全部结果**都进上下文：

```
读 5000 行 CSV → 上下文爆掉
循环 200 个标的算指标 → 200 次工具调用
画一张图 → 只能拿到"已保存"这句话
```

PTC 让模型**写一段 Python 在沙箱里跑**，Python 里去调工具、做循环、画图，
只有**最终结论**（几十行）回到上下文。

```python
# 模型写的一段代码（在沙箱里执行）
import pandas as pd
from roostbot_tools import get_stock_data

bars = get_stock_data("AAPL", interval="1d", days=365)   # 工具调用发生在沙箱内
df = pd.DataFrame(bars)
df["ma20"] = df["close"].rolling(20).mean()
df.to_csv("aapl.csv")                                    # 落在工作区目录
print(df.tail(3).to_string())                             # ← 只有这 3 行进上下文
```

**关键**：工具调用不再经过模型，而是经过 Python。

---

## 2. 非目标（明确不做）

| 不做 | 原因 |
|---|---|
| 持久 kernel / REPL 会话 | 每次执行是一个**新进程**（dsalpha 同款）；状态靠文件 |
| 把 stdout 全量回传 | 只回尾部 N KB，其余进 job 账本 |
| 在控制面执行模型写的代码 | 永远只在沙箱里 |
| 交互式审批（脚本中途弹窗） | 脚本不是交互式会话，见 §6 |
| 自研包管理 | 用沙箱里的 `pip` / `npm`（批次 10 的 `sandbox/packages`） |

---

## 3. 执行模型

```
控制面                          沙箱
──────                          ─────
execute_code 工具
  ├ 校验：代码 ≤ 64 KiB、capabilities 合法
  ├ 写 <workspace>/.roostbot/runs/<run_id>/code.py
  └─ 调 runner ────────────────→ 新进程：
                                   python -I -B <code.py>
                                   cwd = 工作区目录
                                   env = 白名单 + ROOSTBOT_* （见 §5）
                                   sitecustomize 注入 roostbot_tools
                                 ←── 流式 stdout/stderr + 产物清单 + 退出码
  └ 只把尾部输出 + 产物列表回给模型
```

**每次执行一个新进程**（dsalpha `mcp_client_runtime.py:46` 的原话：
"each execute_code is a fresh process, NOT a persistent kernel/session"）。
理由是隔离与可重放：上一个进程的全局状态不会污染下一次。

---

## 4. 工具面：`roostbot_tools`

沙箱内注入一个 Python 模块，函数名 = 工具名（`snake_case`），签名由工具的 JSON Schema 生成。

### 4.1 三类工具的去向

| 类别 | 例子 | 调用路径 |
|---|---|---|
| **沙箱本地** | `read_file`、`write_file`、`list_dir` | 直接走文件系统（含 `.agents/` 挂载） |
| **MCP 工具** | `get_stock_data`、`search_filings` | 沙箱内 MCP 客户端连本地/远程 server（dsalpha 同款） |
| **控制面工具** | `plan`、审批、`publish_artifact` | 经 unix socket → runner → 控制面 RPC |

前两类不经过控制面，**这是 PTC 快的原因**。第三类必须经过，因为它们要写库或要人点头。

### 4.2 生成规则

```python
# roostbot_tools.py —— 由控制面按 ToolSurface 生成，写进 .roostbot/sdk/
def get_stock_data(symbol: str, interval: str = "1day", days: int = 30) -> list[dict]:
    """...docstring 来自工具 description..."""
```

- 只导出**本次运行可用**的工具（受 bot 的 `tools_allow`/`tools_deny` 过滤，见批次 6b）；
- 工具名冲突时保留 `snake_case`，冲突则加模块前缀（`market_get_stock_data`）；
- 生成的模块在 `sitecustomize.py` 里预先 import 到 `builtins` 之外（显式 `from roostbot_tools import ...`），
  **不做隐式全局**——显式导入让代码可读、也避免和用户变量撞名。

### 4.3 返回值

- 结构化（dict/list）→ 直接返回；
- 超过 **256 KiB** → 落临时文件并返回 `{"truncated": true, "path": ...}`；
- 二进制（图片）→ 只返回路径，**不把字节塞进 Python 对象**。

---

## 5. 环境与安全

### 5.1 环境变量白名单

只注入：`PATH`、`HOME=<workspace>`、`LANG`、`ROOSTBOT_TURN_CWD`、
`ROOSTBOT_SDK_PATH`、以及**本次运行显式声明的** `env`。
**不继承控制面的环境**（否则 API key 全泄漏）。

### 5.2 能力声明（capabilities）

`execute_code` 接受一个显式能力清单，**在运行前一次性审批**：

```jsonc
{
  "code": "...",
  "timeout_s": 300,
  "capabilities": ["fs:write:workspace", "net:market-data"]
}
```

- 缺省能力 = 只读工作区 + 不联网；
- 需要写文件 → 必须声明 `fs:write:workspace`；
- 需要访问行情 MCP → 声明 `net:market-data`；
- 声明超出 bot 的允许范围 → 400 `capability_denied`。

**为什么不在脚本中途弹审批**：脚本不是交互式会话，中途阻塞会挂死整个 run。
所以把"要不要允许"提前到调用前一次决定——这也是 dalpha 的做法（工具在沙箱里直接调，
控制面只做能力边界）。

### 5.3 资源限制

| 项 | 值 |
|---|---|
| 代码体积 | ≤ 64 KiB |
| 运行时长 | 默认 120s，上限 900s（超时 kill 进程组） |
| stdout/stderr 回传 | 各 32 KiB 尾部，全量进 job 账本（批次 10 的 `command_jobs`） |
| 产物 | 单文件 50 MiB、每次运行 200 MiB |
| 网络 | 默认禁；按 capability 放行到具体域名 |

### 5.4 与审批的关系

PTC 内部**不触发审批**——审批是给"模型直接动手"用的。PTC 的安全边界是
**能力清单 + 沙箱**，不是逐次审批。

这是有意的取舍：`execute_code` 本身就是 guarded 工具，**它的调用**要审批
（`ask`/`edits` 档下），批准的就是"这段代码 + 这组能力"。

---

## 6. 产物回传

运行结束后：

1. 沙箱返回**产物清单**（新增/修改的文件，按 mtime + size 判断）；
2. 控制面把清单里的文件与工作区原有文件对比；
3. 命中 `capabilities` 里 `artifact:publish` 的，**不自动发布**——仍由模型显式调
   `publish_artifact`（避免"跑个脚本就多了一堆制品"）；
4. 输出尾部 + 产物路径作为工具结果回给模型。

---

## 7. 协议（runner 侧）

控制面 → runner 一个端点：

```
POST /v1/exec/code
  { run_id, turn_id, workspace_dir, code, capabilities, timeout_s,
    env, sdk: {...}, stdout_limit, stderr_limit }
→ SSE:
  event: stdout   data: {"chunk": "..."}
  event: stderr   data: {"chunk": "..."}
  event: exit     data: {"code": 0, "duration_ms": 1234, "artifacts": [...]}
  event: killed   data: {"reason": "timeout"}
```

与 `ExecServer::exec` 的关系：PTC 是 `exec` 的一个特化（同一套 provider、沙箱、取消）。
**不要**为 PTC 另建一套沙箱生命周期。

---

## 8. 错误码

| 场景 | 状态 | `detail.code` |
|---|---|---|
| 代码超 64 KiB | 400 | `code_too_large` |
| 能力未声明却使用 | 400 | `capability_denied` |
| 沙箱未就绪 | 503 | `sandbox_not_ready` |
| 超时被杀 | 200（结果里 `killed: true`） | — |
| 语法错/异常 | 200（`exit_code != 0` + stderr 尾部） | — |

**代码错误不是 HTTP 错误**——它和"命令退出码非 0"同类，是工具结果的一部分。

---

## 9. 验收

1. `execute_code("print(1+1)")` → stdout `2`
2. 读 5000 行 CSV 做聚合 → 上下文只收到聚合结果（断言工具返回体 < 8 KiB）
3. `import matplotlib` 画图 → 图片落工作区、产物清单里有它、上下文里没有 base64
4. 未声明 `fs:write:workspace` 却写文件 → 400 `capability_denied`
5. 超时（`while True`）→ `killed: true`，进程组被清理（`ps` 无残留）
6. 两个并发 `execute_code` 互不干扰（不同 cwd、不同进程）
7. 生成 `from roostbot_tools import read_file` 可用；被 `tools_deny` 的工具**不可导入**
8. 脚本里 `os.environ` 不含控制面的 `ROOSTBOT_MARKET_BASE_URL` 等敏感变量

---

## 10. 待定

1. **持久 kernel 是否要做**：v1 每次新进程，冷启动约 300ms；如果画图/建模经常要
   加载 1GB 数据，可能需要"每次运行复用同一进程"的模式（dsalpha 也没做）。
2. **MCP server 在沙箱内的协议版本协商**（dsalpha 支持 modern/legacy 两代，我们要不要跟）。
3. **产物去重**：同一脚本跑两次产生同名文件，是否自动版本化。
