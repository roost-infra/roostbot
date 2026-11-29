# remote-coder

在 **Daytona 沙箱**里用 Claude Code（DeepSeek 后端）实现 GitHub issue，push 分支并开 PR。
作为 MCP server 挂进 DSH / DS Bot，工具面：

```
remote_coder_start   起一个远程编码任务（issue 号 + 可选指令）
remote_coder_status  查状态、分支、PR、日志尾部
remote_coder_list    最近任务
remote_coder_stop    停任务并删沙箱
```

## 环境变量

| 变量 | 必填 | 说明 |
|---|---|---|
| `DAYTONA_TOKEN` | 是 | Daytona API token |
| `DEEPSEEK_API_KEY` | 是 | Claude Code 的 `ANTHROPIC_AUTH_TOKEN`（DeepSeek key） |
| `GH_TOKEN` | 是 | push 分支 + 开 PR 用（bot token，repo 权限） |
| `REMOTE_CODER_REPO` | 否 | 默认 `roost-infra/roostbot` |
| `REMOTE_CODER_SNAPSHOT` | 否 | 默认 `roostbot-rust-4c8g-v2` |
| `REMOTE_CODER_MAX_RUNNING` | 否 | 默认 3，超出拒绝新任务 |
| `REMOTE_CODER_STATE` | 否 | 默认 `~/.roostbot/remote-coder` |

## MCP 注册（DSH / 支持 MCP 的 host）

stdio：

```json
{
  "mcpServers": {
    "remote-coder": {
      "command": "node",
      "args": ["/Users/hjx/roostbot/plugins/remote-coder/server.mjs"],
      "env": {
        "DAYTONA_TOKEN": "$DSH_SECRET_DAYTONA_TOKEN",
        "DEEPSEEK_API_KEY": "$DSH_SECRET_DEEPSEEK_API_KEY",
        "GH_TOKEN": "$DSH_SECRET_GH_TOKEN"
      }
    }
  }
}
```

密钥用平台的 secret 机制注入；不要把值写进文件。

## 流程

```
start → 后台 worker
  1. 创建 4c8g Daytona 沙箱（rust 1.92 snapshot）
  2. clone repo、切 agent/remote-<issue>-<ts>
  3. Claude Code 读 issue + AGENTS.md 实现，cargo fmt/check
  4. commit → push 分支
  5. GitHub API 开 PR（Closes #N）
  6. 删除沙箱；状态/日志写 ~/.roostbot/remote-coder
```

## 限制

- 每个任务一个沙箱；并发受 Daytona 配额和 `MAX_RUNNING` 限制
- 冷启动 1–2 分钟；cargo 首次依赖 3–5 分钟
- 产出必须过 CI + review（脚本不 merge）
- 沙箱 10GB 系统盘；不要在里面跑全量 `cargo test --workspace`
