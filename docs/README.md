# docs/ — 设计文档索引

> `README.md` = 当前使用/现状；本文件 = 文档索引；`ROADMAP.md` = 历史/阶段证据；
> `DESIGN.md` = 设计史；`docs/archive/` = 冻结历史。标“当前”的跟代码维护，标“历史”的只作参考。


| 文件 | 时效 | 内容 |
|---|---|---|
| `GLOSSARY.md` | 当前 | 词汇表：两个 Mode、档位四个名字、三个风扇来源、四个“关”、两个 autostart、两套客户端的决定、平台判定 |
| `PLATFORMS.md` | 当前 | **平台支持只有 CFSV1\***；配置只选风扇档名；新机型真正需要什么；老 nagi 资料只是起点 |
| `FINDINGS.md` | 半当前 | EC 寄存器/读路径的现场实测与 `iasl` 反编译结论 |
| `OWNERSHIP.md` | 半当前 | 外部写者（PPD、内核 `platform_profile`）的所有权协议 |
| `ROADMAP.md` | 历史 | 阶段计划、实验记录、窗口叙事 |
| `SKIN-THERMAL.md` | 半当前 | 皮肤温度控制、风扇常数标定、硬线依据 |
| `sv-spec.md` | 历史 | 早期规格草案（部分已被 Rust 实现取代） |
| `GATES.md` | 当前 | 门禁与验收判据（`scripts/run-all-tests.sh` 跑什么、最后一行意味着什么） |
| `man/sv.1` | 当前 | hand-written man page（`deploy.sh` 安装；选项以 `sv help` 的实际输出为准） |
| `archive/` | 历史 | 已冻结的历史文档：HISTORY、BENCHMARK、TASKS、UI-DESIGN、REVIEW 等 |
| `archive/upstream-patches/` | 历史 | 上游 `panasonic-laptop` platform_profile 补丁系列（2026-10） |

代码结构（2026-11-09 重构后）：`sv-core` 的运行时状态在
`fan`/`pl`/`curve`/`policy_state`/`publish_state`/`sensor_runtime` 六个控制器里，`engine` 只是
`sv_core::engine::STEPS`（16）步编排器；行为基线是 `crates/sv-sim/traces/`（平时只比较，`UPDATE_TRACE=1` 才改写）。

不在本目录的东西：

- **EC 证据**（196 份采样、标定脚本、参考表）与**上游 LKML 线程原件**在私有归档仓。
- **活采样数据**由 `sv-soak` 持续写入运行时目录，不入库。

入库时有意排除了上述内容：开发仓库只保留读得完的文字文档。
