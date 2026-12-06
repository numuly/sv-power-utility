# 能力矩阵 / Capability matrix（CF-SV1）

> **历史/冻结（docs/archive/）**：仅作历史参考；当前实现以代码与 `README.md` 为准。

> 目的（`M4-plan.md` Stage 0）：给出"⊇ 上游能力 + SV1 独有能力"的对照，作为"超越上游"的判据基线。
> 状态：2026-10-06 建立。证据列指向可复查的文件。

## 1. 上游（panafanpwr v0.3.3）具备的能力

| 能力 | 上游 | 本机现状 | 证据 |
|---|---|---|---|
| 风扇曲线档（quiet/cool） | ✅ `SEFM`/`REFM`、直写 `0x79` | ✅ | `nagi.service` 线上运行 |
| 转速覆盖（`_FSL` / `0x77`） | ✅ | ✅ | 同上 |
| 功率档 perf/eco（`SEFM`/`SEPL`） | ✅ | ✅ | `sv-spec §3` |
| PPD 换档跟随 | ✅ | ✅ | `panafanpwrd-ppd.service` |
| 挂起后重应用 | ✅ `panafanpwrd-resume.service` | ✅ | 上游 `DESIGN.md` §Resume |
| 多平台 SKU 表 | ✅ QV9/SR4/FV4 | ◐ 数据保留（`data/platforms.toml`，非 SV1 标 `experimental`） | `gen_platforms.py --check` → OK |
| 开环 profile→静态映射治理 | ✅ | ✅ 1:1 等价移植，影子对拍 100% | `tests/shadow-summary.jsonl` |

**结论：本机现状 = 上游能力的真超集（⊇）**，但**尚无任何上游不具备的能力**——这正是本项目要打破的状态。

## 2. SV1 独有（差异点）

| # | 能力 | 上游 | 现状 | 阻塞 |
|---|---|---|---|---|
| **D1** | **EC 读遥测**（温度 `EC50`、AML 状态 `CEFM/EPLE/PEN1/PEN2`、`\S0IX`/`\PWRS`） | ❌ 无读路径 | ✅ **已接入产品**：`nagi sensors`（经执行层只读 `state` 命令） | — |
| **D2** | **真功耗控制**（自定义 `PL1/PL2`） | ❌ 只切固件档 | ✅ **已接入产品**：`nagi pl`（执行层守卫式 `set-power-limits`）+ 专用 PL 心跳；**默认关闭** | — |
| **D3** | **闭环热-功耗治理** | ❌ 开环 | ✅ **已实现并真机验证**：目标温度 → PL 闭环（`docs/CLOSED-LOOP.md`）；实测以 **7 W 维持 42 °C**，上游同负载固定 10 W → 44–45 °C | — |
| — | 安全工程（热哨兵 / 影子灰度 / 秒级回滚 / 类型化契约） | ❌ | ✅ 已量产 | — |

## 3. 不可及边界（结案项，不再投入）

| 边界 | 结论 | 证据 |
|---|---|---|
| 风扇 RPM / tach | 本机不可观测 | `fan-negative-2026-10-06.log` + `fan-neg/` 40 快照；`0xEE` 为单调事件计数器 |
| 控制寄存器读回（`0x77/0x79/0xCA/0xCB`） | 无（`0xB5` 读法会先写 0；`0xC0` 对 `0x79` 恒 `0xFFFFFFFF`） | `sv-spec §1` |
| SSDT5 MATBIOS 遥测（`CFSP`/`PENV`/平台功率/砖头功率） | 本机 Linux 侧缺失（全为 `External` 引用，`AE_NOT_FOUND`） | `FINDINGS §4` |

## 4. Stage A 实测（A2 门槛实验 / A3 读遥测）

| 问题 | 结论 | 证据 |
|---|---|---|
| 直写的自定义 PL 能否跨挂起存活？ | **不能** —— 唤醒后被 `REPL` 冲回 eco 表值（5W → 9.96W，2/2 复现） | `ROADMAP §7`、`ec/evidence/wak-reapply-2026-10-06.log` |
| 经 `_FSL` 的转速覆盖？ | **能** —— `REFD` 按 AML 状态重发（10% → 10%） | 同上 |
| 直写曲线 `0x79`？ | **本方法不可观测**（行动判据无条件重写） | 同上 |
| 覆盖范围 | `s2idle`（本机唯一睡眠态）；`S4` 未测 | `/sys/power/mem_sleep` = `[s2idle]` |

**对 D2 的含义**：PL 控制器必须把"resume 后重发"当作契约的一部分（不是优化项）。

**A3（读遥测，已完成）**：`nagi sensors` 经执行层的只读 `state` 命令暴露
`EC50` 温度 + `CEFM/EPLE/PEN1/PEN2` + `\PWRS`/`\S0IX`。真机证据：与 `ecprobe.py`
背靠背 **5/5 传感器零偏差**；模拟上游重装后由 `ExecStartPre` 自动补回；门禁
`ALL GATES PASSED (clippy=ran, rustfmt=ran)`。详见 `ROADMAP §8`。

**A4（PL 控制器，已完成）**：`nagi pl <3-20>` / `pl --reset`，执行层守卫式
`set-power-limits`（越界**拒绝**且零写入，非 SV1 平台直接拒绝）。真机实测：eco 9.5W →
PL6W **6.11W** → 回滚 10.13W → PL20W **16.75W**。默认关闭（`pl_watts` 未设时治理器不碰
`0xCA/0xCB`）。详见 `ROADMAP §9`。

**Stage B 被控对象实测（已完成）**：8 线程满载、曲线钉 `cool` 下扫 PL 3–20W，
得 `t_pkg ≈ 34.2 + 1.29×PL`（R²=0.968），可达目标区间 **40–60 °C**，τ₆₃ ≈ 2–8 s，
**风扇在该区间全程 0%**（PL 是唯一有效热杠杆）。据此定的控制律与参数、以及可证伪预测，
见 `docs/CLOSED-LOOP.md`。

**Stage B 闭环真机验证（已完成，三次尝试）**：第 1 次**极限环**（用平均增益定参数不够，
须用工作点局部增益）→ 修 → 第 2 次稳态恰在带内、未触发限制路径 → 第 3 次（目标 42 °C）
**ALL PREDICTIONS HOLD**：`10→9→8→7 W` 单调收敛、稳态 **42 °C 恒定**、降温回到基线 10 W、
**0 次方向反转**。判定由 `ec/scripts/loop-verdict.py` 计算。详见 `ROADMAP §10`。

## 5. 诚实声明（基准口径，必须随任何基准报告一起出现）

- **噪声不可测**：本机无 RPM、无 MATBIOS。任何"更安静"的声称必须翻译成代理指标：
  **同温度下更低的占空比设定（`PEN1`）× 更低的稳态封装功率 × 更短的收敛时间**。
- **功率可测**：RAPL `energy_uj` 定窗法（`pl_experiment.py` 已标定，1W 分辨率可靠）。
- **温度可测**：`coretemp` TCPU + EC `EC50` SEN1/2/3/4/6。
- **曲线字节本身不可读**：只能测其热效应（慢、噪声大）。"曲线是否生效"类结论一律要求 ≥2 次独立运行。
- **单次运行不算数**（沿用 `REVIEW §7` 验收纪律）：关键写路径结论至少 2 次独立运行。
