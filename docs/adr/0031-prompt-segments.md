# ADR 0031：系统提示词按段注册，按 role 组合

- 状态：接受
- 日期：2026-11-29

## 决策

把会话 system 从一个 Rust 常量拆成**段注册表**（`roostbot-api/src/system_prompt.rs`
的 `SEGMENTS`）：每段有稳定 id、适用 role、渲染函数，按注册顺序拼成一条 system。
静态段正文放 `crates/roostbot-api/prompts/*.md`，编译期 `include_str!` 嵌入，
只做 `{{name}}` 路径占位符替换；不引入模板引擎或任何新依赖。

现有段迁移为 base / runtime_context / citation / output / bot_identity /
investing_profile / skills。`analyst` 与 `chief_of_staff` 保持组件化前的逐字节
输出；`subagent` 使用更短的组合；未知 role 按 `analyst` 处理。会话链路继续把
整条渲染结果的 hash 存进 `ThreadSettings.skills_hash`，变化时沿用 T8b 的
"只追加、不改头部"语义。

## 代价

- 段正文从 Rust 常量挪到资源文件：跨文件跳转多一步，改文案要同时跑打包校验
  （单测用旧字节黄金串锁住）。
- 新增动态段仍要加一个渲染函数变体；只有纯静态段是"加文件 + 注册一行"。
- 组合差异只按 role 生效，暂不支持 workspace 级用户自定义段（P2）。

## 何时重估

当需要按场景（不只有 bot role）或 workspace 级覆盖来组合段时，把 `PromptContext`
扩成显式的 scenario/override 输入；若段数量继续增长到需要条件表达式，再评估
是否引入最小模板引擎（届时须单独 ADR 与依赖审查）。
