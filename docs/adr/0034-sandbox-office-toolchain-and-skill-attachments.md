# ADR 0034：沙箱镜像装 Office 工具链，交付技能随二进制发布

- 状态：接受（issue #184）
- 日期：2026-11-30
- 关联：#96、#184、ADR 0027

## 结论

两条各自被 #96 记成「非目标」的东西，在 #184 里一起翻案：

1. **镜像装 Office 工具链**：`deploy/sandbox/Dockerfile` 增加 LibreOffice
   （Writer / Calc / Impress / Draw，headless `soffice`）、npm 全局
   `pptxgenjs` + `docx`、以及 Python venv 的
   `python-pptx / reportlab / pdfplumber / ironcalc / pillow`。理由：交付链路里
   所有自检都要把产物渲染成图像再判读（`render.py` 调 `soffice` +
   `pdftoppm`），`xlsx` 的公式重算要 `ironcalc`（缺了才退回 `soffice`）。
   没有这两样，"生成 → 自检 → 修"这条环路在沙箱里断掉，只能靠人眼在面板上
   看一遍。
2. **交付技能从「只有 SKILL.md」变成「SKILL.md + scripts/ + references/」**：
   `assets/skills/` 里 8 个交付类技能带上游的脚本与参考文件，
   `PlatformSkill` 从「一份正文」扩成「一组文件」，物化时整棵树写进
   `.agents/skills/<name>/`，清单 hash 也改成对整棵树取值。

注意这不是「把 Office 当渲染服务」：`soffice` 只在沙箱内被脚本调用，
控制面不新增任何 Office 依赖，宿主机也不需要装 Office。

## 代价

- **镜像体积**：LibreOffice 全套是这一层里最大的一块，未压缩大约
  400–700 MB（`libreoffice-core` + writer/calc/impress/draw + 字体与 Java
  依赖）；只装 `-writer/-calc/-impress/-draw/-core` 而不装
  `libreoffice` 元包与 `libreoffice-java-common` 可以压住上半区。npm 全局两个
  包与 `ironcalc` 量级在 10–40 MB。实际数字由
  `.github/workflows/sandbox-image.yml` 的「镜像体积」步骤在 CI 上打出
  （本机没有 docker daemon，测不了），填进
  `docs/design/sandbox-providers.md` §10 的表格。
- **构建时间**：apt 层新增一块，首次构建多约 2–4 分钟；之后命中 gha cache。
  镜像层顺序保持「apt 在最前」，让 Office 那一层和 Node/Python 解耦。
- **冷启动**：不影响 `docker run` 到 ready 的时延（没有常驻服务，`CMD` 仍是
  `sleep infinity`），但 `soffice` 首次调用会多 1–3 秒（profile 初始化）。
  一次回合里连续多次渲染会明显便宜，因为 profile 已经热了。
- **交付技能体积**：`assets/skills/` 从约 213 KB（44 份 SKILL.md）增加约
  1.1 MB（8 个包的脚本与参考文件）。每个工作区首次物化多写约 40 个文件；
  单技能仍在 `MAX_SKILL_BYTES`（1 MiB）与 `MAX_SKILL_FILES`（64）以内。
- **`run_command` 仍然拒绝 `.agents/`**（ADR 0030）：技能脚本不能从
  `.agents/skills/<x>/scripts/` 直接执行。SKILL.md 的调用口径因此统一成
  「`read_file` 读脚本 → `write_file` 落到 `<task>/scripts/<name>.py` →
  `run_command python <task>/scripts/<name>.py`」。多一次复制，换来的是
  脚本可改、可重跑、路径不出工作区。
- **`data_ref` 暂缓**：`show_widget` 的内联数据有 500 KB 上限，超过
  `_INLINE_ARTIFACT_CAP`（32 KB）时本 PR 仍整体内联，没有做内容寻址的
  blob 落盘（见 PR 里的限制说明）。等真的出现大 GeoJSON 再看。

## 何时重估

- 镜像体积成为拉取/冷启动瓶颈（例如超过 4 GB）时：把 Office 拆成可选层或
  独立的「交付镜像」，`ROOSTBOT_SANDBOX_IMAGE` 让部署侧挑。
- `soffice` 在沙箱里被证明是渲染噪声的主要来源（跨平台字体差异）时：
  换成只用 `ironcalc` + `python-pptx` 的纯库渲染路径。
- 平台技能总量接近单工作区物化预算时（当前 44 个技能、约 1.3 MB）：
  改成按需解包（`load_skill` 命中时才写脚本），而不是回合开始全量铺开。
- `ExecServer` 支持二进制读写后，`show_widget` 的 `data_ref` 可以真正落盘，
  不必再内联。
