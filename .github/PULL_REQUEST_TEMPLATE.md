## 改了什么

<!-- 一句话说清范围；关联 issue / ADR 用 #id。 -->

## 怎么验证

<!-- 本地跑过的命令、观察到的结果；涉及接口的贴 curl / 探针输出。 -->

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo check --workspace --all-targets`
- [ ] 受影响 crate 的 `cargo test -p <crate>`
- [ ] 路由/形状变更：`--dump-routes` 已重新生成并提交
- [ ] 前端变更：`pnpm --dir apps/web typecheck`

## 风险与回滚

<!-- 破坏性变更、迁移、配置项；怎么退回。没有就写“无”。 -->

## 备注

<!-- 已知未做、后续批次、依赖的其它 PR。 -->
