# ADR 0049：插件 URL 安装支持 forge tree URL（archive + subdir）

- 状态：**已采纳（issue #312）**
- 日期：2026-12-01
- 关联：[`0039-plugin-installer-p2`](0039-plugin-installer-p2.md)、
  [`docs/contracts/plugins.md`](../contracts/plugins.md) §3.1

## 结论

`POST /api/v1/plugins` 的 `{source_url}` 在下载前先做来源归一化：

1. **forge URL → archive 端点**。GitHub `/tree/{ref}/{path}`、GitLab
   `/-/tree/{ref}/{path}`、Codeberg `/src/branch/{ref}/{path}`、Bitbucket
   `/src/{ref}/{path}` 换成对应站点（GitHub `/archive/{ref}.tar.gz`、GitLab
   `/-/archive/{ref}/{name}-{ref}.tar.gz`、Codeberg `/archive/{ref}.tar.gz`、
   Bitbucket `/get/{ref}.tar.gz`）；裸 repo 用 `HEAD` 取默认分支。tree 的
   `{path}` 作为 `subdir` 传给 `validate_package`，`#subdir=` 显式覆盖它。
2. **forge archive 的唯一顶层包装目录**。四个站点的归档都把仓库包在
   `<repo>-<ref>/` 里；`select_subdir` 先按归档根试，失败后在唯一顶层目录下再试
   一次，使 tree path 始终相对仓库根。
3. **直接归档不变**。以 `.zip` / `.tar.gz` / `.tgz` 结尾的 URL（含 forge 的
   release / archive 资源）原样下载；非 forge host 也保持既有行为。
4. **不再把 forge HTML 当归档**。forge host 上无法识别的路径（如 GitHub
   `blob` 页面）返回 400 `invalid_source_url`（`reason:
   "unsupported_forge_path"`），连下载都不发起。
5. **出站闸门收紧到 https + 逐跳重定向校验**。禁用 reqwest 自动跟随，手动最多
   5 跳；每跳重新校验 scheme、字面量地址、DNS 结果并重新钉住，禁止跳到私网 /
   localhost。总超时 30 s（建连 10 s）。URL 下载上限 64 MiB（流式截断），与解包
   上限对齐；multipart 上传仍是 8 MiB。

## 代价

- 仓库分支名带 `/` 时，tree URL 无法只靠字符串判断 ref 边界（需要 API 查询
  refs）；v1 把 `tree/` 后第一段当 ref，其余当 subdir。带斜杠的分支需要用户
  改用 `?`/commit SHA 或直接 archive URL。
- GitLab / Codeberg / Bitbucket 的 archive 端点仍由站点自己决定重定向到对象
  存储；安装器必须允许跨 host 3xx，因此重定向逻辑比"一律拒绝"更复杂（每跳
  校验 + 钉住已覆盖）。
- 64 MiB URL 下载会比 8 MiB 上传占用更多内存 / 阻塞线程；解包仍有
  `MAX_UNPACKED_BYTES` / `MAX_PACKAGE_FILES` 兜底。
- forge host 只认 `github.com` / `gitlab.com` / `codeberg.org` /
  `bitbucket.org`；自建 Gitea / GitLab 仍可按直接归档 URL 安装。

## 何时重估

- 需要支持带 `/` 的分支名时：对 GitHub / GitLab 增加 refs API 探测（会多一次
  网络往返，失败时退回"第一段即 ref"）。
- 需要自建 forge 时：把 host 列表做成可配置，并保留同样的 archive / tree 规则。
- 64 MiB 仍不够（monorepo 归档）时：改为边下边解 / 临时文件，而不是继续抬高
  内存上限。
