# 文件工具（issue #153）

模型对工作区的全部文件操作都走 `roostbot-tools` 的 [`fs`](../../crates/roostbot-tools/src/fs/mod.rs)
模块。本仓的工具面与 dsalpa 的 `Read` / `Edit` / `Write` / `Grep` 对齐：

| 工具 | 作用 | 平行等价物 |
|---|---|---|
| `read_file` | 按行读取，`offset` / `limit` 分页，超限截断并报总行数 | `Read` |
| `write_file` | 整份原子写入（同目录临时文件 + rename），上限 1 MiB | `Write` |
| `edit_file` | 精确替换一段文本，默认必须恰好匹配 1 次 | `Edit` |
| `grep` | 按字面子串搜索内容，输出 `path:line: text` | `Grep` |
| `list_dir` | 列目录（最多 500 项，跳过噪声目录） | `LS` / `Glob` 的一部分 |

## 1. 共同的安全边界

- **路径一律相对工作区根**：拒绝空串、绝对路径（含 Windows 盘符）、任一分量是
  `..`、含 NUL；本地后端再用 `canonicalize` 校验前缀，符号链接逃逸会被拦下。
- **写权限只由 `SandboxPolicy::allows_write` 判定**：`write_file` / `edit_file` /
  `remove` 都走同一条检查；平台技能目录（清单登记过的）额外只读。
- **不泄露宿主绝对路径**：错误信息只回显模型给的相对路径。
- **审批不在这里**：工具只执行，审批由 `ApprovalGate` 按工具名拦截。

## 2. `edit_file`

参数：

```json
{
  "path": "src/main.rs",
  "old_string": "    old();",
  "new_string": "    new();",
  "replace_all": false
}
```

语义：

1. 整份读取文件（上限 1 MiB，与 `write_file` 一致；二进制 / 非 UTF-8 拒绝）；
2. 统计 `old_string` 的匹配次数：
   - `0` → `InvalidArgs`，明确提示先用 `read_file` 确认原文；
   - `> 1` 且 `replace_all=false` → `InvalidArgs`，报匹配次数，提示给更长的唯一片段
     或显式 `replace_all=true`；
   - 恰好 `1` → 替换；`replace_all=true` → 全部替换（输出仍报实际处数）；
3. 原子写回（仍走 `FileSystem::write_file`，不是就地打补丁）；
4. 输出：`已替换 N 处；文件共 M 行: <path>`。

`old_string` 不能为空；与 `new_string` 相同时也直接拒绝（避免无意义的写盘）。
文件超过 1 MiB 时 `read_whole_file` 报错，而不是拿半份内容去替换。

**为什么不是 patch / 行号替换**：模型更擅长复制原文；行号会随任何一次编辑漂移，
精确字符串匹配是 dsalpa `Edit` 已经验证过的交互方式。

## 3. `grep`

参数：

```json
{ "pattern": "spawn_agent", "path": "src", "glob": "*.rs" }
```

- `pattern`：**字面子串**、区分大小写（不引正则依赖；需要正则时用 `run_command`）。
  `""` 直接拒绝。
- `path`：可选，默认 `.`；可以是目录，也可以是单个文件。
- `glob`：可选，按路径过滤文件。支持 `*`（不跨 `/`）、`?`、`**`（跨目录）；
  不含 `/` 的模式只匹配文件名（`*.rs`），含 `/` 的匹配相对路径（`src/**/*.rs`）。

行为：

- 目录按 BFS 遍历，每层单独 `list_dir(.., 1)`；`list_dir` 已跳过
  `.git` / `node_modules` / `target`；
- 最多返回 **200** 条 `path:line: text`，达到上限后附一行截断提示；
- 跳过二进制（含 NUL / 非 UTF-8）、大于 1 MiB 的文件、符号链接；
- 单个文件读失败只跳过它，不中断整次搜索；
- **无匹配返回空结果**（`Ok` + 空串），不是错误——调用方不必为"没找到"做错误分支；
- 相对路径从工作区根算起，与本仓其它文件工具一致。

实现上它和 `edit_file` 一样是 `FileSystem` trait 的默认方法，只依赖
`list_dir` + `read_whole_file`，所以 **local / sandbox 行为一致**。

## 4. sandbox（Daytona / 远端）

`SandboxFs` 覆盖 `read_whole_file`：相对路径经 `ExecServer::map_path` /
`map_workspace_path` 映射到沙箱内路径，再走 `read_file`；写回走 `write_file`。
`edit_file` / `grep` 的算法本身不重复实现，因此宿主与沙箱共用同一套匹配、截断与
glob 规则。`.agents/*` 记忆/技能挂载点仍在宿主侧（`CompositeFs` 前缀路由），
`CompositeFs` 也覆盖了 `read_whole_file` 以保持同样的大文件上限。

## 5. 测试

- `fs::tests`：精确替换 / 0 次 / 多次 / `replace_all` / 空 `old_string` /
  二进制拒绝 / 越界路径 / 符号链接不跟随；grep 命中行号 / 无匹配 / glob 过滤 /
  单文件路径 / 二进制跳过 / 200 条上限 / 越界路径。
- `fs::sandbox::tests`：`edit_file` 与 `grep` 的沙箱路径映射、拒绝路径不触达执行器。
- `roostbot-api`：工具面唯一性与数量（`bot_tool_names`），`with_fs_tools` 注册出
  5 个文件工具（`routes/workspaces`）。
