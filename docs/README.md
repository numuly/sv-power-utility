# docs/ — 设计文档（当前/历史标注，代码为准）

> **唯一层级（r116；2026-12-07 r224 复看无需改动）**：`README.md` = 当前使用/现状；本文件 = 文档索引与时效；
> `ROADMAP.md` = 历史/阶段证据；`DESIGN.md` = 设计史；`docs/archive/` = 冻结历史。
> 当前任务只在任务书（`mint/sv-tasks`）。

这些文档来自 2026-10 的工作区仓（现合并进 `mint/sv-legacy` 的 `legacy/sv1/docs/`）。
**时效按下面“时效”列区分**：标“当前”的跟代码一起维护，标“历史”的只作参考；冲突一律以代码为准
（见 `AGENTS.md`「文档与真相来源」）。

| 文件 | 时效 | 内容 |
|---|---|---|
| `GLOSSARY.md` | 当前（r116 去掉易腐行号，按符号名定位；r224 复看无需改动） | 词汇表：两个 Mode、档位四个名字、三个风扇来源、四个“关”、两个 autostart、两套客户端的决定、平台判定 |
| `PLATFORMS.md` | 当前（r147） | **平台支持只有 CFSV1\***；配置只选风扇档名；新机型真正需要什么；老 nagi 资料只是起点 |
| `FINDINGS.md` | 半当前 | EC 寄存器/读路径的现场实测与 `iasl` 反编译结论 |
| `OWNERSHIP.md` | 半当前 | 外部写者（PPD、内核 `platform_profile`）的所有权协议 |
| `ROADMAP.md` | 历史（阶段计划/实验记录；**不是当前状态**） | 阶段计划、实验记录、窗口叙事；当前状态看 `README.md`，当前任务看任务书 |
| `SKIN-THERMAL.md` | 半当前 | 皮肤温度控制、风扇常数标定、硬线依据 |
| `sv-spec.md` | 历史 | 早期规格草案（部分已被 Rust 实现取代） |
| `GATES.md` | 当前 | 门禁与验收判据（`scripts/run-all-tests.sh` 跑什么、最后一行意味着什么；热/功率分层红线；soak 证据字段语义） |
| `man/sv.1` | 当前 | hand-written man page（`deploy.sh` 安装；选项以 `sv help` 的实际输出为准） |
| `archive/` | 历史 | 已冻结的历史文档：HISTORY、BENCHMARK、TASKS、UI-DESIGN、REVIEW 等 |
| `archive/legacy-scripts/` | 历史 | 退役的 Python 执行器补丁与 `stack-ab.py`（r212 从 `scripts/` 归档；不进包） |
| `archive/upstream-patches/` | 历史 | 上游 `panasonic-laptop` platform_profile 补丁系列（2026-10） |

代码结构（2026-11-09 重构后）：`sv-core` 的运行时状态在
`fan`/`pl`/`curve`/`policy_state`/`publish_state`/`sensor_runtime` 六个控制器里，`engine` 只是
`sv_core::engine::STEPS`（16）步编排器；行为基线是 `crates/sv-sim/traces/`（平时只比较，`UPDATE_TRACE=1` 才改写）。

`docs/` 之外的当前文档（同样跟代码维护）：

| 文件 | 内容 |
|---|---|
| `systemd/README.md` | 单元的安装路径、默认配置 vs 自定义、沙箱收紧与接受的例外 |
| `packaging/README.md` | 路径覆盖入口、打包时必须替换的字面路径、acpi_call 预检、发布资产 |
| `tests/README.md` | 历史验收证据（`bench/`、`shadow-summary.jsonl`）与当前测试入口 |

不在本目录的东西：

- **EC 证据**（196 份采样、标定脚本、参考表）：`mint/sv-legacy` 的 `legacy/sv1/ec/`。
- **上游 LKML 线程原件**（截图、原始压缩包、SSDT dump，约 2.7 MB）：
  `mint/sv-legacy` 的 `legacy/sv1/docs/upstream-lkml-20261011/`。
- **本机的活采样数据**：`/root/sv1/ec/evidence/`（由 `sv-soak` 持续写入，不入库）。

入库时有意排除了上述三类：开发仓库只保留读得完的文字文档。
