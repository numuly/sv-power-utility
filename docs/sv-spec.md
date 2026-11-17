# CF-SV1 EC 平台规格 v1（已冻结，2026-10-06） — sv 执行层（M4）的硬件契约基线

> **时效（r116）**：这是**历史规格**，记录 M4 落地前的硬件契约与当时的验证结论；
> 当前实现以 Rust 代码和 `README.md` 为准。§7 的“待办”、§9 的“未验证”是**当时**的清单，
> 不等于今天的任务；其中 `0x00`/曲线 `0x0D+`/窗口边界等属于 EC 逆向问题，不是产品任务。

> **状态：v1（冻结，2026-10-06）**。冻结依据：审阅方第五轮已批"可以冻结"（`REVIEW §11`），
> 条件为"补 W3 caveat + 修 X1"——**两者均已完成**（W3 caveat 见 §9 已验证段；X1 已修
> `crates/sv-hw/{Cargo.toml,src/main.rs}` 与 `systemd/sv-hw.service`）。
> 本文件是 **M4（Rust 执行层）——本项目声明的终点目标——的硬件契约基线**。
> 依据：T1 已通过（带 caveat，3 次开机含 OS cold boot）、T3.2/T4.1/T4.3 通过、审阅 V1–V8 落实。
> 未决项（`0x00` 直写、曲线 `0x0D+`、窗口边界、充电阈值等）见 §9，明确列为 open——
> **open 项不阻塞契约基线**，但不得在未完成时称"全绿"（沿用 `REVIEW §10` 的裁决）。
> 目标：把"完善 panafanpwr 的 SV1 部分"所需的硬件契约写清楚，供 Rust 化与 sv 深度融合。
> 实测机：`CFSV1-2` / BIOS V2.00L23 / `CF-SV1RDLVS`；内核 7.0.0-38。
> 证据与脚本：`/root/sv1/docs/FINDINGS.md`、`ecprobe.py`、`ec_bank.py`、`pl_experiment.py`
>（原始日志 `pl-experiment-2026-10-06.log`）。

## 1. 访问协议

EC 设备 `\_SB.PC00.LPCB.EC0`（PNP0C09）。所有访问经 `acpi_call` 调 AML，或 `ec_sys` 直读 RAM。

**邮箱**（EC RAM `0x04–0x07` = ER04..ER07）。`EC88(cmd, reg, lo, hi)`：
- `ECST==1` → `EC87`：写 ER05=reg、ER06=lo、ER07=hi、ER04=cmd；轮询 ER04 直到 0 或 0xFF；
  返回 `ER07<<24 | ER06<<16 | ER05<<8 | ER04`；ER04==0xFF → `0xFFFFFFFF`（错误）。
- 全表只用 4 个命令字节：`0xB5`、`0xC0`、`0x8C`、`0xEE`
  （**方法**：对 `dsl/*.dsl` 静态扫描全部 `EC88 (0x..` 调用点的第一个参数）。

**两个寄存器空间**：
| 空间 | 命令 | 语义 | 读法 |
|---|---|---|---|
| bank Y（数据） | `0xB5` | reg=数据寄存器（0x60-0xA5 传感器、0xCA/0xCB PL、0x77/0x79 风扇） | `EC44(reg,val,…)` = 写 val 后读回 `(ret>>8)&0xFFFF` |
| bank X（命令） | `0xC0` | 命令/选择子接口（电池信息、曲线读尝试等） | `EC88(0xC0,reg,sel,arg)`，payload 在 ER05/ER06 |

辅助方法：`EC44(reg,val16,arg2)`；`EC50(reg)=EC44(reg,0,0)&0xFFFF`（`==0xFFFF` 或 `>=0x1088`
丢弃，`<0x0AAC`→`0x0B10`；**有效输出范围** [10°C,150°C]）；
`EC89(reg,default)` 直读 EC RAM 16 位 LE；`A21B(a,b)` 任意 EC 地址读字节。

> **控制寄存器（0xCA/0xCB/0x77/0x79）没有非破坏性读回**：`0xB5` 读法会先写 0；
> `0xC0` 对 0x79 恒返回 `0xFFFFFFFF`。验证只能"看效果"（温度 + RAPL）。
> AML 变量（CEFM/EPLE/PEN1/PEN2）**可信**，前提是写入走 AML setter（SEFM/SEPL/SEFD）。

## 2. 温度传感器（`EC50(reg)`，deci-Kelvin）

| 传感器 | 名称 | 有效 | reg | 阈值 reg |
|---|---|---|---|---|
| SEN1 | Memory | ✅ | 0x66 | 0x67/0x68 |
| SEN2 | Skin1 | ✅ | 0x60 | 0x62/0x63 |
| SEN3 | Skin2 | ✅ | 0x61 | 0x64/0x65 |
| SEN4 | Vr | ✅ | 0x70 | 0x71/0x72 |
| SEN5 | Dgpu | ❌ | 0x9D | 0x9E/0x9F |
| SEN6 | Charger1 | ✅ | 0xA1 | 0xA2/0xA3 |
| SEN7 | Charger2 | ❌ | 0xA0 | — |

EC RAM 直读（`EC89`）：`0x80`(EC34，EC 用于 PL 降额的温度)、`0x82`(EC35)、`0x84`(EC36)、
`0x88`=SEN1、`0x8E`(EC3B)、`0x94`=SEN2。**（推断，待验证）** 多次采样中 `0x84/0x8E` 恒定
（疑为阈值）；`0x80/0x88/0x94` 随负载变化。

## 3. 功率限制

**固件表**（`\_SB.IETM.Pxxx`，`acpi_call` 可读；`CTOK(x)=x*10+2732`，单位 1W）：

| 场景（REPL 分支） | PL1 | PL2 | 热项 EPLT |
|---|---|---|---|
| eco 活跃 `EPLE==1` | P140=**10** | P143=**10** | CTN2(P142=1)=**10** |
| ↳ 若 `EC34()>CTOK(P145=75)` | P141=**7** | P143=10 | 10 |
| S0i1+电池 (`S0IX==1 && PWRS==0`) | P152=**7** | P154=**15** | CTN2(P153=28) |
| S0i3 (`S0IX==3`) | P164=**3** | P166=**7** | CTN2(P165=28) |
| perf / 其它 `EPLE==0` | `0xFF`（无限） | `0xFF` | — |

写入：`EC88(0xB5, 0xCA, PL1, EPLT)` + `EC88(0xB5, 0xCB, PL2, 0)`。

### 自定义 PL（本轮实测，重大能力）

原始证据（时间序列 + 满载方法 + 回滚步骤）：`/root/sv1/ec/evidence/pl-experiment-2026-10-06.log`
（含**两轮** run；第二轮覆盖 1/3/6/10/12/15/20 W），脚本 `/root/sv1/ec/scripts/pl_experiment.py`
（RAPL `energy_uj` 定窗测稳态封装功率，8 线程满载）。

| 操作 | RAPL 实测封装功率 |
|---|---|
| `SEPL(1)` eco 基线 | **9.96 W** |
| 直写 `0xCA=0xCB=3` | 3.73 W |
| 直写 `0xCA=0xCB=1` | 3.73 W（被平台地板 ~3.7W 托底） |
| 直写 `0xCA=0xCB=6` | **5.96 W** |
| 直写 `0xCA=0xCB=10` | **9.96 W** |
| 直写 `0xCA=0xCB=12` | **11.96 W** |
| 直写 `0xCA=0xCB=15` | **14.95 W** |
| 直写 `0xCA=0xCB=20` | 17.01 W（疑有二级限制，待查） |
| `SEPL(1)` 恢复 | **9.96 W** |

- **单位确认为 1W**（eco 表值 10 ↔ 实测 9.97W）；四舍五入到整数瓦。
- 重应用语义（**实测**，见 log）：自定义 PL=5W 在 `SEFM(1)`、`SEFD(0,1)` 之后仍为 4.96W；
  仅 `SEPL(1)`(REPL) 后回到 9.96W。→ 执行层在每次 `SEPL`/唤醒(WAK) 后重发自定义值即可稳定保持。
- 与内核 RAPL 无关：`constraint_0_power_limit_uw`=28W，EC 在其之上独立限功率（实测 ~10W）。
- PL1/PL2 独立性（**实测**）：稳态功率受 **min(PL1,PL2)** 支配（(5,15) 与 (15,5) 均 ≈5W）；
  PL1 为持续限、PL2 为短时限制。自定义时两者设同值（固件 eco 即 10/10）。
- 安全边界（**实测**）：1W/3W 都被接受且不锁死（被 ~3.7W 平台地板托底）；建议 [3W, 20W]。
  `0x00` **未测**（语义未知：0xFF=无限，0x00 可能 0W/锁死）——列为待办。EC 热保护仍是最终执行者。

注：`EPLT` 是 `REPL` 写入 `0xCA` 的高字节（eco = `CTN2(1)` = 10）；实测 `EPLT ∈ {0,10,30,60}`
对 RAPL 限值**无影响**；确切语义未知（待办）。自定义时沿用当前模式的热项。

## 4. 风扇

- 曲线 reg `0x79`：`0x00` cool / `0x05` quiet / `0x02` S0i3。写 `EC88(0xB5, 0x79, byte, 0)`。
- 转速覆盖 reg `0x77`：`0=交回曲线`，`1–100=%`。标准入口 `TFN1._FSL(n)` → `SEFD(n,1)` → `REFD` → `EC88(0xB5,0x77,n,0)`。
- AML 变量 `PEN1`/`PEN2` = 覆盖值（`_FST.Speed` 即返回 PEN1）。
- `IETM.P015=1`（fan1 使能）、`P056=0`（fan2 关）。
- **无 RPM/tach 读回**（本机不可观测）。证据（T4，已归档 `fan-negative-2026-10-06.log` +
  `fan-neg/snap_*.bin`）：风扇 100%↔释放交替 4 轮、每秒全 RAM 快照，**没有任何 EC RAM 字节随风扇状态切换**；
  唯一看似相关的 `0xEE` 经受控实验确证为**单调时间/事件计数器**（116→155 逐样本 +1，与风扇无关）。
  曲线读回 `0x79` 经 `0xC0` 恒 `0xFFFFFFFF`。

## 5. 状态变量 / 重应用

`CEFM`(曲线档)、`EPLE`(功率档)、`PEN1/PEN2`(覆盖)——**EC0 下**，仅反映最近一次 setter 调用。
平台级变量**不在 EC0**：`\S0IX`（DSDT 根级 `Name (S0IX, Zero)`；实测 `\S0IX`→0x0，`\_SB.PC00.LPCB.EC0.S0IX`→`AE_NOT_FOUND`）、
`\PWRS`（DSDT 根级 `GNVS` 字段，`SystemMemory 0x5F8FA000`；实测 `\PWRS`→0x1，EC0 下不存在）。
`REPL` 读的是 `\S0IX`/`\PWRS`（绝对路径）来选 S0i1/S0i3 分支。
`WAK` 唤醒时重应用 `REPL/REFM/REFD/SCGR(0)`——会覆盖自定义 PL/曲线/覆盖值，执行层需在唤醒后重发。

> **2026-10-06 实测细化**（`ROADMAP §7`；证据 `ec/evidence/wak-reapply-2026-10-06.log`，2/2 复现）：
> - **直写的自定义 PL 被 `REPL` 冲回 eco 表值**（直写 5W → 唤醒后 9.96W）→ **resume 后必须重发**。
> - **经 `TFN1._FSL` 走的转速覆盖被 `REFD` 自动保留**（10% → 10%）→ **无需重发**。
> - 直写 `0x79` 本方法不可观测（PL 钳制掩盖曲线热效应）；行动判据仍是无条件重写曲线。
> - 覆盖范围：本机 `mem` 即 `s2idle`（无 `deep`）；**`S4`/休眠本机不可用**（swap 512 MiB ≪ 内存 15 GiB、`/sys/power/resume` 未配置 → `systemctl hibernate` 不会成功；见 §9「本机不适用」）。

## 6. 一致性矩阵（命令 → 寄存器 → 可观测效果）

| 动作 | AML | EC 寄存器 | 可观测效果 | 状态 |
|---|---|---|---|---|
| 功率档 perf | `SEFM 0`,`SEPL 0` | 0x79→0x00*, 0xCA/0xCB→0xFF | RAPL 满载 >28W | 上游已验 |
| 功率档 eco | `SEFM 1`,`SEPL 1` | 0x79→0x05*, 0xCA/0xCB→10/10 | RAPL 满载 ≈10W | 本机实测 ✅ |
| 自定义 PL | `EC88 0xB5 0xCA p1 eplt`；`…0xCB p2 0` | 0xCA/0xCB | RAPL 满载 ≈p1 | 本机实测 ✅ |
| 曲线 quiet | `EC88 0xB5 0x79 0x05 0` | 0x79 | `cooling_device2`/EC 温度 | 上游已验 |
| 曲线 cool | `EC88 0xB5 0x79 0x00 0` | 0x79 | 同上 | 上游已验 |
| 转速覆盖 | `TFN1._FSL n` | 0x77 | `PEN1=n`；温升速率 | 上游已验 |
| 读温度 | `EC50 reg` | bank Y | deci-Kelvin | 本机实测 ✅ |
| 读状态 | `CEFM/EPLE/PEN1` | AML 变量 | — | 本机实测 ✅ |

\* SEFM 触发 REFM 重写 0x79；库/执行层需在换档后重写期望曲线。

## 7. 待办

1. 冷启动（#12）：已 3 次取数（含 1 次 **OS cold boot**，写入存活，未复现）；**仅剩边界测试** open
   （采样器/测量自动化已就绪：`/root/sv1/ec/coldboot/`）。
2. EPLT（0xCA 高字节）确切语义；是否随 PL 变化。
3. S0i3 曲线 `0x02` 能否固定；曲线字节 `0x0D+` 全扫。
4. 电池充电阈值（80%）——候选 EC RAM 0xA6/0xA7 功能位，需 Windows 侧佐证。
5. `TFN2` 映射。
6. 多 SKU/BIOS 表值差异。
7. `0x00` 直写 PL 的语义（本次因锁死风险未测）。

## 8. 修订记录（AI）

> 依据 `archive/REVIEW-2026-10-06.md` 的 F1–F8 审阅意见修复；只改文档/脚本，不改任何被审实测结论。
> 新增实验证据：`pl-experiment-2026-10-06.log`（脚本 `pl_experiment.py`）。

| # | 优先级 | 位置 | 修复 |
|---|---|---|---|
| F1 | P0 | §5 | `S0IX`/`PWRS` 明确为**平台级、不在 EC0**（`\S0IX`=DSDT 根级 Name；`\PWRS`=根级 GNVS 字段），附实测路径证据 |
| F2 | P0 | `coldboot/coldboot-probe.service` | 改 `Type=simple`、删 `Before=multi-user.target`、删弃用的 `udev-settle` → 不再阻塞开机 |
| F3 | P1 | `ec_bank.py`、`FINDINGS.md` | docstring 降级为"探索性、可能扰动 EC"，并写明 `restore()` 恢复面与局限 |
| F4 | P1 | §3 | "龙芯注" → "注" |
| F5 | P1 | §3 | 补全 PL 实测表（含 1W/3W 下界、20W）、归档原始 log、重应用实测证据、安全边界依据；`0x00` 列待办 |
| F6 | P2 | §3 | `EPLT` 统一表述（高字节；对限值无影响；语义未知） |
| F7 | P2 | §1 | `EC50` 钳位改为精确描述（丢弃/回退规则 + 有效输出范围） |
| F8 | P2 | §1/§2 | 命令集注明"静态扫描 `EC88 (0x..` 调用点"方法；`0x84/0x8E` 标注"推断/待验证" |

**第二轮（依据 `archive/REVIEW-2026-10-06.md` §6 的 R1–R3）**：

| # | 结论 | 处置 |
|---|---|---|
| R1 | **误报——不采纳** | 审阅称 `Name(S0IX)@45389` 属 `\_SB.WFDE`。**花括号匹配解析 + 实测**证伪：`Device(WFDE)` 于 45186 开、**45386 闭**；`Name(S0IX)`@45389 在**根作用域**（`\S0IX` 可读=0x0，`\_SB.S0IX`/`\_SB.WFDE.S0IX` 均 `AE_NOT_FOUND`）。原写法（DSDT 根级 Name）正确，保持不变 |
| R2 | ✅ 已修 | `15W/20W` 纳入归档：`pl_experiment.py` 循环扩为 `1/3/6/10/12/15/20`，log 第二轮已含（见上 §3 证据说明） |
| R3 | ✅ 已修 | `coldboot-probe.service`：保留 `Type=simple` 并**恢复 `Before=multi-user.target`**（Type=simple 只等"已启动"、不等 240s 窗口），采样起点提前 |

**推进名单（依据审阅 §7）**：

| 项 | 状态 | 证据 |
|---|---|---|
| T1 冷启动 #12 | ✅ 3 次取数（含 1 次 true cold boot） | `coldboot/logs/{boot1.log,boot2.log,boot3-cold.log,ANALYSIS.md}`。panafanpwrd 于 `t≈6.6s` apply eco；**写入存活**（PL 9.95/9.96/**9.20**(真冷启动,电池) W）；AML 无回退。**含真冷启动 #12 仍未复现**；窗口边界未直接测、曲线(0x79)不可观测 |
| T3.2 PL1/PL2 独立性 | ✅ | log §PL-independence（稳态受 `min(PL1,PL2)` 支配） |
| T4.1 风扇交替时序 | ✅ | `fan-negative-2026-10-06.log` + `fan-neg/snap_*.bin`（40 快照） |
| T4.3 `0xEE` 定性 | ✅ | 同上（单调 +1/样本，与风扇无关）→ 时间/事件计数器 |
| T4.2 曲线 `0x0D+` 扫描 | ⏳ 暂缓 | 需专门热基准会话（无 RPM，只能用温度稳态区分） |
| T5 充电阈值 | ⏳ | 需 Windows 侧佐证 |
| T6 跨 SKU/BIOS | ⏳ | 部分（本机表值 vs 上游 eco≈10W 一致） |
| T7 冻结 v1 | ◐ v1-**candidate**（待审阅确认 W1–W5） | 未决项 open（`0x00`/曲线 `0x0D+`/窗口边界/充电阈值） |

**第四轮修订（依据审阅 §9 的 V1–V8）**：

| # | 处置 |
|---|---|
| V1 | ✅ 措辞更正：`t≈2.9–3.0s` 是**内核 ACPI EC 驱动 + acpi_call 就绪**，**非 EC 固件 init**（后者在 POST、Linux 不可观测）。改于 `ANALYSIS.md`/`§8`/`§9`/`FINDINGS` |
| V2 | ✅ probe 现在自动归档每次开机的 journal（`archive_journal()`）；`boot2.journal.txt` 已存 |
| V3 | ✅ 新增 `coldboot/pl-survival.py`；已产出 `pl-survival-boot2.log`（9.96W） |
| V4 | ✅ 已完成 **true cold boot**（拔电重上电，第 3 次取数 `boot3-cold.log`）：写入存活（9.20W，电池上）、AML 无回退、**#12 仍未复现** |
| V5 | ✅ §7 待办 #1 与修订表对齐 |
| V6 | ✅ `ANALYSIS.md` 结论弱化：只证"normal startup 不撞窗口"，边界未测、#12 未在真冷启动上测 |
| V7 | ✅ `coldboot-probe.py` docstring 与行为统一（每次开机截断，另注"非 EC 固件 init"） |
| V8 | ✅ 日志重命名 `boot1.log`/`boot2.log`/`accumulated.log` |

**v1-candidate（2026-10-06，历史：审阅确认前的状态）**：T1 通过（带 caveat，3 次开机含 OS cold boot）、T3.2/T4.1/T4.3 通过、V1–V8 落实 →
本文件标 **v1-candidate**（**未冻结**，待审阅方确认 W1–W5 后转 v1），拟作 M4 Rust 执行层契约基线（见 §10）。未决项在 §9 明列。

**第五轮修订（依据审阅 §10 的 W1–W5）**：

| # | 处置 |
|---|---|
| W1 | ✅ 撤回"v1 冻结"，全面降级为 **v1-candidate（待审阅确认）** |
| W2 | ✅ 清理内部矛盾：§7 待办 #1（cold boot 已完成）、T7 行、`FINDINGS「未决缺口」`（删除已完成的"风扇交替未归档/`0xEE` 待实验/单次开机"） |
| W3 | ✅ probe `one()` 现记录 `\PWRS`/AC/`BAT1` 状态（W4 caveat 可显式落盘） |
| W4 | ✅ 措辞改为 **OS cold boot**（非 EC 硬上电复位），caveat 写入 `ANALYSIS.md`/§9 |
| W5 | ✅ probe docstring 明注"含一次 8 线程满载测量，非纯只读" |

## 9. 三态清单（历史：v1-candidate 时期）

**已验证（本机实测，逐条有证据）**
- EC 访问协议：邮箱 ER04–07、`EC88(0xB5/0xC0)`、`EC44`/`EC50`/`EC89`/`A21B`。
- 温度映射 SEN1–7（`EC50` reg 0x66/0x60/0x61/0x70/0x9D/0xA1/0xA0；与 thermal zone 逐位吻合）。
- 功率档 perf/eco（`SEFM`/`SEPL` → 0x79/0xCA/0xCB）。
- 自定义 PL：单位 1W、`min(PL1,PL2)` 支配稳态、仅被 `SEPL`(REPL) 覆盖、`EC50`/RAPL 验证。
- **挂起/唤醒 `WAK` 重应用**（2026-10-06 新完成）：直写 PL 被 `REPL` 冲回 eco（5W→9.96W，2/2 复现）；
  经 `_FSL` 的转速覆盖被 `REFD` 保留；证据 `ec/evidence/wak-reapply-2026-10-06.log`。
  范围：`s2idle`（本机唯一睡眠态）；`S4` 未测；直写曲线不可观测。
- 曲线 quiet/cool（0x79=0x05/0x00）；转速覆盖（0x77 via `_FSL`）。
- 状态变量 `CEFM/EPLE/PEN1/PEN2`（EC0）+ `\S0IX`/`\PWRS`（根）。
- 风扇无 RPM/tach 读回（交替时序 + 0xEE 受控实验，负结果）。
- 冷启动写入稳定性：**3 次开机（含 1 次 OS cold boot）**——Linux 侧 EC 访问 `t≈2.9–3.0s` 就绪，
  daemon 于 `t≈6.6s` apply 后写入存活（PL 9.95/9.96/9.20W，末次在电池上）；AML 无回退。**#12 未复现**；
  但窗口边界未直接测、曲线 `0x79` 不可观测。**caveat：本测试为 OS cold boot，非 EC 硬上电复位**
  （EC 常电域由电池供电，S5/关机不切断电源）。
  **caveat（W3，冻结前已落文）**：`boot3-cold.log` 由**旧版 probe**采集，**未记录 `\PWRS`/电池状态**，
  故"真冷启动运行在电池上"这一断言当时缺直接电源证据（间接证据：boot 间隔 128s、9.20W < 9.96W）。
  新版 probe 已前向修复（`one()` 现记录 `\PWRS`/AC/`BAT1`）；下次冷启动可直接补采。

**未验证（待做）**
- `0x00` 直写 PL；`EPLT` 确切语义。
- 曲线字节 `0x0D+`；S0i3 `0x02` 能否固定。
- 冷启动 `[0,~3.0s]` 窗口本身（写入会与 acpi_call 加载赛跑、且被 panafanpwrd 6.6s 重写掩盖）。
- 电池充电阈值（80%）；`TFN2` 映射；跨 SKU/BIOS 表值差异。

**不可观测（本机 Linux 侧不可及）**
- 风扇 RPM/tach。
- 控制寄存器（0x77/0x79/0xCA/0xCB）读回。
- SSDT5 MATBIOS 遥测（`CFSP`/`PENV`/平台功率/砖头功率/电池全分辨率电流）。

**本机不适用（非缺口；2026-10-10 判定）**
- **`S4`/休眠（hibernate，睡眠到硬盘）**：本机 swap 仅 **512 MiB**（内存 15 GiB 的 ~3%），且 `/sys/power/resume=0:0`、cmdline 无 `resume=`
  → 休眠**不会成功**（需 swap ≥ 镜像≈5.3 GiB 且 `resume=` 指向 swap）。本机唯一睡眠态是 `s2idle`（已测）。
  故「`S4` 未测」记为**现实不适用**，**不是待办**。若将来有人把 swap 扩到 ≥内存并启用 hibernate，届时再补测"休眠恢复后 PL/曲线/`_FSL` 是否需重发"。

## 10. M4 执行层契约（v1 冻结；§8 的 v1-candidate 是审阅前的历史状态）

给 Rust 执行层的稳定接口（对应上游 `PanasonicECPlatform`，扩展读/PL）：

**写（命令）**
- `SEFM(0|1)` → 曲线档（perf/eco），同时经 `REFM` 重写 `0x79`。
- `SEPL(0|1)` → 功率档（无限 / eco 表值），经 `REPL` 写 `0xCA/0xCB`。
- `SEFD(val, fan)` / `TFN1._FSL n` → 转速覆盖 `0x77`。
- 曲线直写：`EC88(0xB5, 0x79, byte, 0)`。
- 自定义 PL：`EC88(0xB5, 0xCA, pl1, eplt)` + `EC88(0xB5, 0xCB, pl2, 0)`（单位 1W；稳态受 `min(pl1,pl2)`）。

**读（观测）**
- 温度：`EC50(reg)`，reg ∈ {0x66 Mem, 0x60 Skin1, 0x61 Skin2, 0x70 Vr, 0xA1 Chg1}；
  `EC89(reg)` 直读 RAM（如 `0x80` = EC 降额温度）。
- 状态：`CEFM/EPLE/PEN1/PEN2`（EC0）+ `\S0IX`/`\PWRS`（根）。

**语义约束（执行层必须遵守）**
1. 控制寄存器（0x77/0x79/0xCA/0xCB）**无读回** → 只能"声明 + 效果验证"（RAPL/温度）。
2. 自定义 PL 会在 `SEPL`(REPL) 与唤醒(WAK) 后被覆盖 → **每次 SEPL/唤醒后需重发**。（唤醒部分
   **2026-10-06 实测确认**，2/2 复现：`ROADMAP §7` / `ec/evidence/wak-reapply-2026-10-06.log`。）
3. `SEFM` 会经 `REFM` 覆盖 `0x79` → 换档后需重写期望曲线。
4. 写入前先 `fan-speed 0` 释放 `0x77`，否则 EC 忽略 `0x79`。
5. 启动时序：Linux 侧 EC 访问 `t≈3.0s` 就绪；正常 daemon apply（`t≈6.6s`）稳定（3 次开机含真冷启动未复现 #12）。
6. 无 RPM/tach；fan 类的负结论/边界见 §9。

> 该契约对应上游 `research/CFSV1-2/CF-SV1RDLVS/README.md` 与研究脚本；上游 patch 由人撰写/署名。

**第六轮修订（2026-10-06，依据 `ROADMAP.md` v3 的 Stage A2 实测）**：

| 位置 | 处置 |
|---|---|
| §5 | 补 `WAK` 重应用的实测细化：直写 PL 被 `REPL` 冲回（必需重发）；`_FSL` 覆盖被 `REFD` 保留（无需重发）；`s2idle` 范围 caveat |
| §9 已验证 | 新增"挂起/唤醒 `WAK` 重应用"——G2 从 **未验证** 移入 **已验证** |
| §9 未验证 | 删除"挂起/唤醒 WAK 的实际重应用（需真挂起）" |
| §10 语义约束 #2 | 标注唤醒部分已由实测确认 |

> 本次修订不改任何既有实测结论，只把 G2 从推断升级为实测（2 次独立运行结论一致）。
> 路线层面的含义见 `docs/ROADMAP.md`（该文件取代 `REVIEW §12.4` 的推进顺序）。

**第七轮修订（2026-10-06，冻结）**：

| 项 | 处置 |
|---|---|
| 状态 | `v1-candidate` → **`v1`（冻结）**，依据 `REVIEW §11` 的批准与其两个条件 |
| W3 caveat | 已写入 §9 已验证段的冷启动条目：`boot3-cold.log` 由旧版 probe 采集、**未记录 `\PWRS`/电池**，故"在电池上"缺直接电源证据；新版 probe 已前向修复，下次冷启动可补采 |
| X1 | 已修：`crates/sv-hw/Cargo.toml`（description + `ppd` feature 注释 + 依赖注释）、`crates/sv-hw/src/main.rs`、`systemd/sv-hw.service` —— 五处"M4 可选/推荐不做"的措辞改为与 `DESIGN.md §13`（**M4 是既定目标、也是本项目终点**）一致，同时不夸大（明确写着尚未实现） |

> 冻结含义：**§1–§10 的接口与语义约束不再随实验漂移**；§9 的 open 项（`0x00`、曲线 `0x0D+`、
> 窗口边界、充电阈值、`TFN2`、跨 SKU）仍可各自推进，届时按修订记录追加，**不回退已冻结结论**。

**第八轮修订（2026-10-10，`S4` 判定）**：

| 位置 | 处置 |
|---|---|
| §5 caveat | `S4`/休眠由「未测」改为「**本机不可用**」（swap 512 MiB ≪ 内存 15 GiB、`/sys/power/resume` 未配置 → 不会休眠） |
| §9 | 新增「**本机不适用（非缺口）**」段：`S4`/休眠判定为**现实不适用**，**非待办** |

> 依据（本机实测）：`free -h` → Mem 15 GiB / Swap 512 MiB；`/sys/power/image_size=5735866368`（≈5.3 GiB）；
> `/sys/power/resume=0:0`；cmdline 无 `resume=`；`/sys/power/mem_sleep=[s2idle]`（无 `deep`）。
> 不改任何既有实测结论。
