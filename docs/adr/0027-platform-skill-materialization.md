# ADR 0027：平台技能物化到工作区，清单记在 `.roostbot/skills-manifest.json`

- 状态：**已采纳（S1 / #91）**
- 日期：2026-11-28
- 关联：#63、#91、ADR 0017

## 结论

44 个平台技能写进 `<workspace>/.agents/skills/<name>/SKILL.md`（sha256 相同则不重写）。
目录清单只记在 `.roostbot/skills-manifest.json`。用户/工作区 DB 同名技能覆盖平台文件与清单。
GC 只删除这份清单里登记过、且不再属于当前平台集合的目录。文件工具拒绝改这些目录。

## 代价

- 每个工作区多 44 个小文件和一次回合开始时的 hash 比对。
- 平台目录与用户目录共用 `.agents/skills/`，所有权必须写在清单和 lock 里，不能靠"没有 DB 行就删"。
- `load_skill` 在文件已经物化后会先读磁盘；内置资产仍是文件缺失时的兜底。

## 何时重估

<!-- coderabbit-ai-generated:v1 -->

<!-- coderabbit-ai-generated-section:v1:b9406b9f45fd61d518270284623bb53285d4a937d4a146710efb9e15ce12acb9 -->

- S2（读触发）或 S3（工具门控）要改清单分节或 `allowed_tools` 的消费方式时。
- 平台技能数量或单文件体积大到回合开始的全量比对不合适时。

## S2 补记：从根挂载位置识别读触发

结论：仅识别 `read_file` 接受的根相对路径 `.agents/skills/<name>/SKILL.md`，按挂载点和入口文件的实际拼写匹配；技能名仍转为小写。
代价：嵌套副本和绝对路径不再记为已加载；清单提供的相对路径用法不变。
何时重估：文件工具开始接受绝对路径，或技能挂载位置、入口文件约定改变时。

<!-- /coderabbit-ai-generated:v1 -->
