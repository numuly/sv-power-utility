# docs/ — 设计文档（历史参考，代码为准）

这些文档来自 2026-10 的工作区仓（现合并进 `mint/sv-legacy` 的 `legacy/sv1/docs/`），
**是设计与测量的历史记录，不是当前的规格说明**。代码与 README 的运行时状态表更新时，
这里可能落后；冲突一律以代码为准（见 `AGENTS.md`「文档与真相来源」）。

| 文件 | 内容 |
|---|---|
| `FINDINGS.md` | EC 寄存器/读路径的现场实测与 `iasl` 反编译结论 |
| `OWNERSHIP.md` | 外部写者（PPD、内核 `platform_profile`）的所有权协议 |
| `ROADMAP.md` | 阶段计划、实验记录、项目完结说明 |
| `SKIN-THERMAL.md` | 皮肤温度控制、风扇常数标定、硬线依据 |
| `sv-spec.md` | 早期规格草案（部分已被 Rust 实现取代） |
| `archive/` | 已冻结的历史文档：HISTORY、BENCHMARK、TASKS、UI-DESIGN、REVIEW 等 |
| `archive/upstream-patches/` | 上游 `panasonic-laptop` platform_profile 补丁系列（2026-10） |

不在本目录的东西：

- **EC 证据**（196 份采样、标定脚本、参考表）：`mint/sv-legacy` 的 `legacy/sv1/ec/`。
- **上游 LKML 线程原件**（截图、原始压缩包、SSDT dump，约 2.7 MB）：
  `mint/sv-legacy` 的 `legacy/sv1/docs/upstream-lkml-20261011/`。
- **本机的活采样数据**：`/root/sv1/ec/evidence/`（由 `sv-soak` 持续写入，不入库）。

入库时有意排除了上述三类：开发仓库只保留读得完的文字文档。
