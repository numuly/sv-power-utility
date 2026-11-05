# SV 治理系统 — 历史证据与逐条结论

> **本文件是历史记录**（原 `ROADMAP.md` 的 §7–§31，按时间顺序，含实测证据、结论、自纠与逐条复核）。
> **计划与现状在 [`ROADMAP.md`](ROADMAP.md)**；本文只供追溯，不承担"当前状态"。
> 小节编号（§7–§31）保留原样，以便既有交叉引用仍然有效。
>
> 注：文中出现的 `nagi/`、`nagi-*`、`sv1*` 路径与 crate/单元名是**当时的命名**（后统一为 `sv*`，见 `ROADMAP.md`）；此处按历史原貌保留，**不要据此定位当前文件**。

---

## 7. A2 结论：直写的自定义 PL 在唤醒后被冲掉（实测，2/2 复现）

**实验**（`ec/scripts/wak_reapply_probe.py`）：隔离 = 停 `panafanpwrd-ppd.service`、`nagi.service` 保持运行；
施加 `_FSL 0` → 直写曲线 `0x79=0x00` → 直写 `PL1=PL2=5W` → `_FSL 10`；8 线程满载 + RAPL 8s 定窗；
`rtcwake -m mem` 挂起/唤醒后复测。证据：`ec/evidence/wak-reapply-2026-10-06.log`。

| 量 | 挂起前 | 唤醒后 | 判定 |
|---|---|---|---|
| 直写 PL=5W（稳态封装功率） | 4.96 / 4.97 W | **9.96 / 9.96 W** | **CLOBBERED** —— 回到 eco 表值 10/10 |
| `_FSL` 覆盖 10%（`PEN1` / `cur_state`） | 10 % | 10 % | **SURVIVED** —— `REFD` 按 AML 状态重发 |
| 直写曲线 `0x79` | — | — | **本方法不可观测**（见下） |

两次独立运行结果完全一致（`gap` 分别 5.5s / 23.3s，均为 `s2idle`）。

**混淆已排除**：`panafanpwrd-resume.service` 因 `Requires=panafanpwrd-ppd.service` 在整个过程中处于
`inactive dead`（未运行）；`nagi.service` 全程日志为 `daemon unreachable`（socket 已死，写不进去）。
故唤醒后的 9.96 W **只能**来自固件 `WAK → REPL` 链，而非任何用户态重写。

**设计后果（A4 控制器的契约）**：

1. **自定义 PL 必须每次 resume 重发** —— `sv-spec §10` 的"每次 `SEPL`/唤醒后需重发"由此从**推断升级为实测**。
2. **`_FSL` 覆盖无需重发** —— 只要经 `TFN1._FSL`（而非直写 `0x77`）走，`REFD` 就会按 `PEN1` 自动保留。
3. **直写 `0x79` 的行动判据是无条件的**（resume 后重写期望曲线）：本方法测不到它，
   但机理与上游在本机型族的独立实测一致（`REFM` 用 `CEFM` 派生值覆盖直写）。
   若将来要**观测**验证，需专门方法：撤销 PL 钳制、用稳态温度/功率差区分曲线档（分钟级、噪声大）。
4. **覆盖范围 caveat**：本机 `mem` 即 `s2idle`（`/sys/power/mem_sleep` 只有 `[s2idle]`，无 `deep`），
   这就是本机真实睡眠态；**`S4`/休眠路径未测**（`rtc_cmos` 报 `RTC can wake from S4`，可后补）。

**下一步**：A3（读遥测面）→ A4（PL 控制器，含上述守卫）。

## 8. A3 结论：读遥测已接入产品（2026-10-06）

**形态**：EC 遥测必须由**唯一的特权 EC 访问者**提供——`DESIGN §1.2-7` 要求 EC 访问串行，
而 `/proc/acpi/call` 是"写表达式再读回"的两步操作，两个进程并发就会互相抢答。
所以走的是**扩展现有执行层**，而不是另起一个特权助手进程（那会立刻打破单写者/单读者不变量）。

| 层 | 落地 |
|---|---|
| 执行层 | `nagi/scripts/panafanpwrd-state-patch`：给 `panafanpwrd` 加只读 `state` 命令（`EC50` 温度 + `CEFM/EPLE/PEN1/PEN2` + `\PWRS`/`\S0IX`）。随 `deploy.sh` 安装，并由 `nagi/systemd/panafanpwrd-ppd.service.d/40-state-patch-reassert.conf` 在每次 (re)start 重申 |
| 协议 | `nagi-ipc`：`ClientCommand::State` + 类型化 `EcState` / `parse_state`（形状漂移 → `None`，不 panic、不猜） |
| 客户端 | `nagi::client::Client::state_value()`——`None` 的语义是"**遥测不可用**"（执行层未打补丁或响应漂移），**不是**"没有传感器" |
| 产品面 | `nagi sensors`（只读 JSON） |

**只读保证**：`state` 只读**温度 bank** 寄存器（`0x66/0x60/0x61/0x70/0xA1`）；
控制寄存器（`0x77/0x79/0xCA/0xCB`）**永不入表**——它们的唯一读法会先写 0。
整个命令写入 0 个 EC 寄存器，且是**一次同步批调用、无 await**，故不破坏执行层的串行化。

**验证**：

- 离线单测：温度映射、上/下界钳位（含 `0x0AAC` 严格小于的边界语义）、非数值漂移 → `None`、
  平台级缺失降级为 `unavailable`、并且断言 EC50 只触碰温度寄存器集。
- **真机端到端**：`nagi sensors` 与 `ecprobe.py` 背靠背读数 **5/5 传感器零偏差**
  （memory 34.45 / skin1 31.05 / skin2 30.65 / vr 38.65 / charger1 33.45 °C）。
- **自愈**：模拟上游 `make install` 覆盖（→ 未打补丁）→ 重启执行层 → `ExecStartPre` 自动补回，`state` 恢复。
- **门禁**：`scripts/run-all-tests.sh` → `ALL GATES PASSED (lint: clippy=ran, rustfmt=ran)`，退出码 0。
- 回归：`state` 之外的命令、以及 `check_protocol` 依赖的 `status.value.fan` 均未变。

**回滚**：`/usr/local/bin/panafanpwrd-state-patch --revert`（首次打补丁时已存
`/usr/local/bin/.panafanpwrd.pre-state-patch`）；`deploy.sh --uninstall` 会一并回退。
`rollback.sh`（回到 Python 治理器）**有意不动**该补丁——回滚是临时态，且补丁只读无害。

**遗留**：`state` 目前只由 CLI 消费（`nagi sensors`）。治理器主循环尚未按 tick 记录它——
等 Stage B 有东西要相关分析时再接（避免现在制造无消费者的日志噪音）。

## 9. A4 结论：自定义 PL 已接入产品，且唤醒后会重发（实测）

**形态**：`nagi pl <3-20>` / `nagi pl --reset`；执行层由 `nagi/scripts/panafanpwrd-pl-patch`
提供守卫式 `set-power-limits`。

**守卫（在特权侧独立执行一遍，不信任客户端）**：

| 守卫 | 实现 |
|---|---|
| 3–20 W 包络 | 两侧都校验；**越界拒绝而非钳位**，且拒绝时零寄存器写入 |
| `0x00` / `0xFF` 永不写入 | 都在包络外（`0xFF` 是"无限"，不是我们能设的值） |
| 非 SV1 平台 | `_pl_envelope_watts` 只在 `CFSV1Platform` 定义；其它平台直接拒绝 |
| `min(PL1,PL2)` | 由构造保证：`pl_watts` 同时设两个限值（固件 eco 即 10/10） |
| SEPL/WAK 后重发 | 见下（这是 A4 最实质的一处） |
| 秒级回滚 | `nagi pl --reset` → 执行层 `reset` → 重应用功率档 → `REPL` 重新推导固件限值 |

**为什么 PL 需要自己的心跳**：自定义 PL 是**直写** `0xCA/0xCB`（绕过 `SEPL`），所以任何走
`REPL` 的路径都会冲掉它——不只是唤醒：`panafanpwrd-resume.service` 在**每次**唤醒都重应用
功率档（与睡眠时长无关），而短 s2idle 周期不触发 30s 的 resume-gap 检测；换档后若 claim 恰好
等于 `desired` 还会走 Noop。因此 PL 除"跟着曲线写"之外还有独立心跳（`pl_reassert`，默认 60s，
只写 PL、不动曲线），它同时覆盖 wake 与换档两个来源，且不依赖睡眠时长。

**实测（真机，两次独立挂起）**：

| 量 | 结果 |
|---|---|
| eco 基线 / 直写 6W / 回滚 | 9.5 W → **6.11 W** → 10.13 W |
| 直写 20W（上界） | **16.75 W**（与 `sv-spec §3` 记录的 17.0 W 吻合） |
| 挂起前（`pl_watts=6`） | 6.11 W |
| 唤醒后立即 | **6.10 W** |
| 唤醒后 +70 s | 6.13 W |
| `nagi pl --reset` 之后 | 10.12 W（回到固件 eco） |
| **归因实验**（`pl_reassert=3600`，心跳不可能触发） | 唤醒后 **6.09 W**；治理器日志 `gap 37s > 30s` + `temp=37C pl=6/6W (with curve write)` → **是 resume 路径重发的，不是心跳** |

证据：`ec/evidence/pl-resume-2026-10-06.log`；脚本 `ec/scripts/pl-resume-e2e.sh`、`ec/scripts/pl-resume-attribution.sh`。门禁 `ALL GATES PASSED (clippy=ran, rustfmt=ran)`，退出码 0。

**可审计性**：PL 写入在治理器日志里带 cause（`(with curve write)` / `(heartbeat)` / `[dry-run]`），
例行心跳由 `30-log-filter.conf` 降噪。对一个写不可读的寄存器，"为什么写"是唯一的审计线索。

**默认关闭**：`pl_watts` 未设时治理器**完全不碰** `0xCA/0xCB`。本次实测用临时配置启用，
测完已还原——机器现为固件 eco（10.1 W）、`pl=off`。

### 9.4 有意推迟的一项：温度守卫

A4 的守卫清单里列了"温度守卫"，我**没有实现**。这不是遗漏，理由：

- PL 是**上限**：把它调低不可能造成过热。过热方向由**曲线**与独立热哨兵负责
  （≥90 °C 强制 cool + 停治理器，已实测 7 例 + 真实挂起）。
- 真正需要"温度条件化"的是**动态 PL 策略**——"热的时候上限压到多少"。那正是 **Stage B** 的内容。
  现在加一个静态阈值守卫，只会得到一个既不是策略、又不覆盖任何已知故障的部件。

**留给 Stage B**：闭环里 PL 的取值由温度/功率约束推导，那时温度守卫才有明确语义
（例如"温度 ≥ X 时禁止把上限抬到 Y 以上"）。

### 9.5 遗留

- 治理器侧 PL 只在**写入时**记一行；没有按 tick 的 PL 遥测（PL 本就不可读，没有"状态"可报）。
- `pl_watts` 是单值（同时设 PL1/PL2）；per-limit 矩阵（G1）已按 §4 砍掉。

## 10. Stage B 结论：闭环功耗治理（目标温度 → PL）

**被控对象实测**（`ec/scripts/plant-probe.py`；8 线程满载、曲线钉 `cool`、AC、`no_turbo=1`；
证据 `ec/evidence/plant-2026-10-06.{log,jsonl}`，含逐秒时间序列）：

| PL 请求 | 实交付 | t_pkg 稳态 | τ₆₃ | mhz | 风扇 duty |
|---|---|---|---|---|---|
| 3 W | 4.70 W | 40.5 °C | 8 s | 400 | 0 % |
| 6 W | 6.29 W | 41.1 °C | 2 s | 875 | 0 % |
| 10 W | 10.48 W | 45.4 °C | 2 s | 1562 | 0 % |
| 15 W | 15.71 W | 54.6 °C | 5 s | 2250 | 0 % |
| 20 W | 18.65 W | 60.5 °C | 5 s | 2600 | 0 % |

`t_pkg ≈ 34.2 + 1.29 × PL`（R² = 0.968）→ 满载可达 **40–60 °C**、τ₆₃ 2–8 s、
**风扇在该区间全程 0%**（PL 是唯一有效热杠杆）。**请求 ≠ 真相**：PL=3W 实际交付 4.70W
（平台地板），PL=20W 只交付 18.65W（二级限制）——这正是闭环存在的理由。

**控制律**：纯函数 `nagi_core::pl_step`（死区 ±1 °C、每步 ≤1 W、20 s 一次、85 °C 硬反射到
地板、**恢复不超过基线**）。完整推导、参数依据与"为什么没有积分项"见 `docs/CLOSED-LOOP.md`。

### 10.1 第一次验证是失败的，而且失败得有价值

用**平均增益**（1.29 °C/W）定的参数（死区 1 °C、步长 2 W）在真机上**极限环振荡**：
`10W↔8W` 交替 6 次、温度 `43↔47 °C`（证据 `ec/evidence/loop-attempt1-limitcycle.log`）。

原因：工作点附近的**局部增益 ≈ 2 °C/W**（8→10W 是 1.0，10→12W 是 2.1），2 W 一步 = 4 °C
≫ 1 °C 死区 → 每次移动都跨过带、必然折返。

**由此得出的设计规则**：单步效应（`max_step_w × 局部增益`）必须与死区同量级。
**用平均增益定控制参数是不够的。** 修法：`max_step_w = 1`；防回归由
`shipped_defaults_do_not_limit_cycle_at_the_local_gain`（局部增益 2.0 仿真 + 断言收敛后零移动）守住。

### 10.2 第二次验证：限制路径未被触发（诚实记录）

`pl_target_c = 45` 下，同一负载的稳态是 **45 °C / 10 W**——误差恰在死区内，
所以闭环**一次都没移动**（证据 `ec/evidence/loop-attempt2-fixed.log`）。这证明
"只做限制"的形状正确（不无谓上爬、不振荡），但**没有触发限制路径**，
因此它本身不足以证明极限环已修——需要一次必然触发的验证（见 §10.3）。

**这也是一条实测结论**：这台机器在同负载下的温度水平**逐次不同**（首次 10W→47 °C，
第二次 10W→45 °C），所以"稳态落在哪个瓦数"不是稳定的预测对象；
**稳定的预测对象是"温度带 + 不上爬 + 不振荡"**。

### 10.3 第三次验证（决定性）：限制路径被触发，且不再振荡

把目标定到机器必然超出的 42 °C（同负载稳态约 44–45 °C），限制路径被真正触发：

| 阶段 | PL 轨迹 | 温度 / 结果 |
|---|---|---|
| 负载 | `10 → 9 → 8 → 7 W`（**单调**，3 次移动后停止） | 稳态 **42 °C 恒定**（最后 100 s 全是 42） |
| 降温 | `7 → 8 → 9 → 10 W` | **恰好回到基线 10 W 并停住**（不上爬） |
| 空闲 | 0 次移动 | ✓ |

判定由 `ec/scripts/loop-verdict.py --require-exercised` 计算（不靠肉眼）：
**ALL PREDICTIONS HOLD** —— P1 限制被触发且在带内 / P2 稳态 42±2 / P3 空闲不上爬 /
P4 恢复基线 / **P5 0 次方向反转**。证据 `ec/evidence/loop-attempt3-target42.log`。

**与上游的差（同负载、同曲线）**：上游固定 eco 10 W → 约 44–45 °C；本闭环以 **7 W** 维持
**42 °C**——更凉、更省，而且**目标温度可选**（上游没有这个自由度）。

**判据本身也修过一次**：第一版 P5 写成"后半段不许移动"，把 `10→9→8→7` 这种单调收敛
误报成振荡。极限环的正确判据是**反复换向**（方向反转次数），不是移动发生的早晚。

**操作教训（已修进脚本）**：验证脚本第一版没有兜底还原、也没做冒烟测试，一次解析错误
把机器留在"闭环开启 + 8 线程满载"的状态。现在它有 `trap ... EXIT`（杀负载 + 还原配置 +
重启治理器）、显式 PID 列表（不用 `jobs -p` / 裸 `wait`）、以及 `LOOP_FAST=1` 冒烟模式
（几十秒跑完整流程）。**机器改动类脚本必须先冒烟。**

## 11. 终点定义与排序修订（2026-10-06）

> 触发：用户 2026-10-06 明确终点目标——**"Rust 化，然后与 nagi 深度融合，最终成为一个新一代的
> SV1 专属 EC 调度工具"**。本节把这个终点写成**可检查的判据**，并据此修订排序。

### 11.1 终点（判据，而不是口号）

| # | 判据 | 现状 |
|---|---|---|
| E1 | **单一契约**：一个 socket、一套强类型 `Request`/`Push`，不再并存两套 | ❌ 现为 legacy JSON（`/run/panafanpwr.sock`） |
| E2 | **单一部署事务**：一个 systemd 编排（`PartOf`/`ExecStopPost`）、一个回滚动作 | ❌ 现为 nagi + panafanpwrd 两个单元，回滚脚本回到 Python |
| E3 | **共享领域模型**：`Curve`/`Observed`/`Event`/`WriteCause` 只在 `nagi-core` 定义一次，执行层复用 | ❌ 执行层是 Python，无共享模型 |
| E4 | **单一数据源**：平台表两份二进制共读 | ◐ `data/platforms.toml` 已有，但只有 nagi 读 |
| E5 | **退役 Python 执行层** | ❌ `panafanpwrd` 仍是唯一的特权 EC 写入者 |
| E6 | **能力不退化**：对照**已冻结的 `sv-spec` v1** 与已量化的基准，接管后温度/功率包络不劣化 | ❌ 尚无基准基线（见 §11.3） |

**E1–E5 就是"深度融合"的具体含义**；E6 是"接管"的验收条件。

### 11.2 开工条件：已经具备（我原排序的理由已经失效）

`DESIGN §13.1` 列的四条前置条件**现已全部满足**：

| 前置条件 | 现状 |
|---|---|
| M1–M3 完成、影子对拍 100%、灰度稳定 | ✅ 76 tick 100%（revision 51bd63b），线上运行中 |
| 热哨兵独立上线 | ✅ 7 例演练 + 真实挂起验证 |
| 秒级回滚演练通过 | ✅ 实测 1.9s（`DEPLOYMENT.md`） |
| 平台表生成脚本可用 | ✅ `gen_platforms.py --check` → OK |

我原先把 M4 排在 Stage B 之后的理由是"**契约要先停止变动**"。**这个条件现在也基本成立**：
今天新增的 `state`（A3）与 `set-power-limits`（A4）就是最后两处协议扩展；其余待办
（B4 曲线入环、B5 基准、B6 soak）**都不需要新协议**——曲线执行器 `fan-profile` 已存在，
B4 只是把决策从开环滞回换成温度驱动。

→ **结论：M4 的开工条件已经具备，不必等整个 Stage B 结束。**

### 11.3 但仍建议"基准先行"——理由从"契约"变成"风险"

M4 要换掉**热关键路径上唯一那个特权写入者**。换之前必须先有**基线**，否则"接管后没变差"
无法判定（`REVIEW §7`：关键结论需可复现证据）。因此排序修订为：

1. **C0（先做，短）**：把 `bench-sv1.py` 补成真正的 **A/B 基准协议**——nagi 闭环 vs 上游固定档，
   同负载比稳态温度/功率/收敛时间，结果归档 JSONL + 一句判词。**产出 M4 的对照基线。**
2. **C1**：M4 实现——执行层 + 深度融合（E1–E5）+ typed 协议冻结。
3. **C2**：退役 Python + ≥24h soak + 基准证明（E6）。
4. **并行/随时**：B4 曲线入环、G3 充电阈值——都不阻塞 M4。

### 11.4 对既有文档的影响

- `M4-plan.md` 的 Stage 2/4 检查表**重新生效为施工图**（顺序仍以本文件为准）。
- `sv-spec.md` 已冻结为 **v1**，即 C1 的硬件契约基线。
- `DESIGN.md §13` 的 M4 定位不变；本节只补"终点判据"与排序。

### 11.5 诚实的保留

- E1–E5 是**工程判据**，不等于"超越上游"；后者要 E6 的基准说话（止损条款仍然有效：
  基准证明不了优于上游 → 如实降级为"持平"）。
- M4 的收益仍是**所有权与类型安全**（`DESIGN §10`），不是效率；本节的排序修订不改变这一点。
- 退役 Python 之后，上游同步（新机型/PPD 修复）不再自动到达——这是 `DESIGN §11.2-2` 已记录的代价，
  由"自有 SV1 知识"（目前仍欠，见 §11.1 E4 与 `M4-plan` Stage 0）部分对冲。

### 11.6 C0 完成：基准协议与首次正式 A/B（2026-10-06）

`nagi/scripts/bench-ab.py`（协议）＋ `bench-sv1.py`（仪器）；协议定义、纪律与局限见
**`docs/BENCHMARK.md`**（含结果表）。首次正式结果：

| arm | 稳态功率 | 稳态温度 | 频率 | vs upstream |
|---|---|---|---|---|
| `upstream`（固件 eco 10W，上游等价） | 9.43 W [8.75, 10.12] | 45.1 °C [44.3, 46.0] | 1534 MHz | — |
| `loop42`（闭环 42 °C） | **7.10 W** | **42.1 °C** | 1069 MHz | **−2.33 W / −3.1 °C / −465 MHz** |
| `loop45`（闭环 45 °C） | 9.11 W | 44.5 °C | 1526 MHz | 噪声带内（等价） |

**判词**：`DOMINANCE DEMONSTRATED by loop42; loop45 is equivalent, which is expected for a
target at or above the machine's natural operating point at this load`。

- **E6 的基线就此产生**：M4 接管后对照这张表判定"不劣化"；若无法重现"同负载下更凉且更省"，
  按**止损条款**把"超越上游"如实降级为"持平"。
- **性能代价一并报出**：−465 MHz（−30%）。这是真实权衡，不是免费胜利。
- **有效性独立核验**：6 次测量窗口内均无闭环移动（唯一一次移动在窗口起点前 41–61 s）；
  轮间极差不可忽略（功率 8.75–10.12 W），故协议要求**交错 + 噪声带**，单对 A/B 会把漂移当效应。
- **协议自身修过两轮**：① 档案曾缺 `arm`/`rep`/`fan_claim` 等审计字段（证据不完整）；
  ② 判词曾把"某个目标等价"误判为整体失败（arms 是不同**目标**，不是竞争实现）。
  已加 `--from-archive` 使证据可**不重跑机器**地重判——这也是第二次修正零成本的原因。

### 11.7 C1 第一片完成：执行层纯逻辑 + 自有 typed 协议（2026-10-06）

**思路：由内向外。** 先落**无 I/O 的决策层**（可离线测试、不碰硬件），最后才接特权 I/O。
这样"要不要写 EC、写哪个寄存器、按什么顺序"在接线之前就已经被测试钉住。

| 层 | 落地 | 关键点 |
|---|---|---|
| 协议 | `nagi-ipc::typed` 增 `Request::State`、`Request::SetPowerLimits{pl1,pl2}` 与类型化 `Reply` | 补上 A3/A4 新增的两条命令（E1"单一契约"要求它覆盖）；`SetPowerLimits` 刻意用裸 `u8` 以便**越界可被显式拒绝**（而非在解析处被吞掉） |
| 传输 | `nagi-hw/src/acpi.rs`：`AcpiAction`（结构化枚举）＋ `Acpi` trait ＋ `ProcAcpi` ＋ `MockAcpi` | 动作**结构化而非预渲染**，所以调用点、参数编码**与顺序**都能被断言；`ProcAcpi` 同步、两次打开（对齐部署中的 Python） |
| 平台 | `nagi-hw/src/platform.rs`：SV1 常量 + **有序**动作序列 + `render` | **三条重应用约束就编码在这里**，每条旁边写着原因（见下） |
| 决策 | `nagi-hw/src/planner.rs`：`Request → Plan`（纯函数） | `Plan { actions, reply }`；`ReplyPlan::{Fixed,Read}` 区分"已知答复"与"需从读结果组装" |

**被测试钉住的三条约束**（`crates/nagi-hw/tests/contract.rs`，12 项全过）：

1. **写曲线前先释放 `_FSL`**：`EC ignores 0x79 while FSL != 0` → 序列必须是 `[_FSL 0, EC88 0x79 …]`（sv-spec v1 §6）。
2. **换档后重写期望曲线**：`SEFM` 的 `REFM` 用 `CEFM` 派生值覆盖 `0x79` → 序列 `[_FSL 0, SEFM, SEPL, EC88 0x79 <desired>]`，且写进去的是 **context 想要的曲线**而不是该档的默认值（§10 约束 3）。
3. **换档后重发自定义 PL**：`SEPL` 的 `REPL` 覆盖 `0xCA/0xCB` → 若有限值在生效，序列尾部追加 `[EC88 0xCA pl1 eplt, EC88 0xCB pl2 0]`（§10 约束 2，ROADMAP §7 实测）。

另外钉住的：越界限值**拒绝且零动作**，且拒绝措辞与部署中的 Python **逐字一致**
（`pl1=2 W is outside the safe envelope [3, 20] W; refused`）——两侧日志读起来是同一个故事；
`State` **只读温度寄存器**（0x66/0x60/0x61/0x70/0xA1，永不出现 0x77/0x79/0xCA/0xCB）；
`render` 输出与部署中的 Python **逐字一致**（`" ".join([method, *args])`、两位十六进制、
FSL 用十进制、根作用域不加 EC 前缀）——迁移是**替换**而不是新方言。

**尚未做**（C1 的后续片）：socket 服务端与执行循环、PPD 后端、`nagi-hw.service` 上线、
以及迁移三步（影子 → 双写对拍 → 接管）。当前二进制**明确声明尚未接管**，
`/usr/local/bin/panafanpwrd` 仍是唯一权威 EC 写入者。

### 11.8 C1 第二片完成：影子执行层（`DESIGN §13.5` 步骤 1）

`nagi-hw` 现在**能在真机上跑**，且**一个寄存器都不写**。

| 层 | 落地 |
|---|---|
| 决策/执行 | `executor.rs`：`Mode::{Shadow,Live}` + `run()`——**读总执行、写仅 Live**。mode 只在 `run()` 里被查一次，所以"影子不能写"是**结构性**的，不是约定 |
| 服务 | `server.rs`：unix socket、行式 JSON（与部署中的 legacy socket 同框法）、一行一回复；`Journal` 记录决策——影子的审计线索 |
| 组装 | `executor::state_from_readings`：读结果 → 类型化 `EcState`；`parse_acpi_int` 对齐 Python 的 `int(raw, 0)` |
| 协议 | `nagi-ipc::typed` 增 `Reply::Shadow{planned}`（"决定了但没执行"）与 `Reply::Status{mode,authoritative}`——影子期必须答 `authoritative:false`，否则是主动误导 |
| CLI | `main.rs`：**默认影子**；`--live` **被拒绝并说明原因**（不静默写）；启动时只回收**陈旧** socket（有活监听者就拒绝替换——绝不能碰部署中的那个） |

**真机 QA（5 条判据全过）**，证据 `ec/evidence/nagi-hw-shadow-qa-2026-10-06.log`：

| 判据 | 观测 |
|---|---|
| C1 真读 | 影子 `state` 的 5 路温度与 `ecprobe.py` 背靠背**逐位相同（delta 0.00 °C）** |
| C2 只记不写 | 同一场、同一负载：影子（未写）**9.42 W** vs 经部署路径真写 PL=6 **5.71 W**；部署执行层 `apply: power-limits` 计数**增量 0**；回复含两串精确载荷 |
| C3 拒绝 | 越界请求得到逐字一致的 `pl1=2 W is outside the safe envelope [3, 20] W; refused` |
| C4 无回归 | 三服务 active、治理器 0 条 warn/FATAL、`GATE_RC=0` |
| C5 边界 | 1 MiB 行 → `request line too long (1048576 > 65536 bytes)`；空行被**忽略且不脱同步**；之后新连接仍可答 |

**过程中我自己修掉的三处**（都记进了 notepad）：① Rust 的 `i64::from_str` 不接受 `0x` 前缀（Python 的
`int(raw, 0)` 接受）→ 所有真实读数都会被当成"无读数"，由测试抓出；② 第一版 socket 测试**挂死**
（客户端连接不关，服务端阻塞在 `read_line`，accept 循环永远到不了 stop 检查）→ 改为先关连接再停，
并加 `Drop` 兜底；③ 第一轮 QA 的 C5a **根本没执行**（1 MiB 行走了 shell argv，被内核拒绝），
C5b 判据写错（空行是"忽略"不是"拒绝"）→ 两者修正后复测。

**尚未做**：`nagi-hw.service` 上线（本片只跑手工实例）、与 `panafanpwrd` 的**并行双跑比对**
（§13.5 步骤 1 的后半）、双写对拍（步骤 2）。

### 11.9 C1 第三片完成：并行影子对账（DESIGN §13.5 步骤 1 的后半）

**仪器**：`nagi/scripts/executor-compare.py` —— 启动 `nagi-hw --shadow`，与**部署中的 Python 执行层**
**背靠背配对采样**，逐字段算出"影子期输入 100% 一致"的判定，不一致时以非零码退出。

**为什么采样必须串行**：`/proc/acpi/call` 是"写表达式→读回"两步，两个进程同时读会读到彼此的结果
（DESIGN §1.2-7 要求 EC 只有一个串行访问者）。所以 §13.5 的"并行"只能理解为**同时运行、不同时读**。
仪器把这条变成可验证的：它记录 `max_concurrency`（必须是 1），`--race-probe` 则是反向演示。

**字段映射（诚实口径，`--mapping` 会打印）**：

| 类别 | 字段 |
|---|---|
| 可比，必须**精确相等** | `state.aml`、`state.platform` |
| 可比，容差 0.5 °C | `state.temperatures_c`（5 路 EC50） |
| 按**一致性对**校验 | 部署侧 `status.value.fan` 声明 ⇄ 影子侧 `state.aml.PEN1`（`auto:*` ⇄ `0x0`） |
| **不可比（设计使然）** | 信封（`{"ok","item","value"}` vs `{"reply",…}`——这个差异**就是**判据 E1）；部署侧 PPD/DPTF 视图；影子的 `authoritative`（它必须是 `false`） |

**真机结果（5/5 判据 PASS）**：

| 判据 | 观测 | 证据 |
|---|---|---|
| C1 稳态遥测 | 20/20 `aml`、20/20 `platform` 精确相等；温度 20/20 在 0.5 °C 内，**最大偏差 0.0 °C** | `ec/evidence/nagi-hw-shadow-compare-20261006T154857Z.jsonl` |
| C2 声明/映射 | claim⇄PEN1 20/20；映射表由 `--mapping` 打印 | 同上 |
| C3 手动覆盖 | `fan-speed 60` → 部署 `override:60` ⇄ 影子 `PEN1 0x3c`（5/5）；释放 → `override:0` ⇄ `0x0`（5/5）；回执显示恢复 `auto:quiet`/`eco` | `…-c3-override.jsonl`、`…-c3-released.jsonl` |
| C4 单访问者 | `max_concurrency = 1`（仪器自证）；竞态探针：两侧各 40 次并发读，**0 错误 / 0 不可解析 / 0 交叉签名**；事后 EC 一致（ecprobe 与 `nagi sensors` 相符） | `…T155032Z.jsonl` |
| C5 无回归 | 三服务 active、治理器 0 条 warn/FATAL、`GATE_RC=0`、fan/PL 复原、`/tmp` 无残留 | 门禁日志 + `systemctl` |

**本片修掉的两处自己的缺陷**：① `PEN1` 我一开始从影子的 **status** 回复里读——那里只有
`{reply,mode,authoritative}`，AML 在 **state** 里，运行时 `KeyError` 抓出；② 仪器退出时只删了
socket、**把影子日志留在 `/tmp` 固定路径**（每次运行污染同一个文件）——现在日志默认落在 JSONL
旁边、随证据归档。

**未覆盖（诚实声明）**：§6 的四类场景里本片只做了**手动覆盖**；**挂起**与**传感器缺失**未做
（前者需真挂起，后者在真机上无法制造，已由执行层单测覆盖"读失败→拒绝"路径）。
**竞态探针只探了读-读**：真正危险的是**读-写**竞争（读的一方与写的一方抢同一个 mailbox），
那要到 §13.5 步骤 2（双写对拍）才会真实出现——那一步必须把这条不变式当头等约束。

## 12. 计划收敛：M4-plan 归并 + 接下来三片（2026-10-06）

> 触发：`M4-plan.md` 仍带 **24 个未勾选的 `- [ ]`**，而它的**阶段顺序**早已被本文件（v3）取代。
> 两套计划并存是真实的冗余——后来者很可能把那 24 个框当成真计划。本节把 24 条**逐条归并**到唯一
> 计划源（本文件），并把 `M4-plan.md` 标注为 archived。

### 12.1 M4-plan 的 24 条 → 现状（归并表）

| # | M4-plan 条目 | 现状 | 落在 |
|---|---|---|---|
| 1 | 冻结 sv-spec v1（W3 caveat + 修 X1） | ✅ | `sv-spec` v1 冻结；X1 五处已修 |
| 2 | capability matrix | ✅ | `capability-matrix.md` |
| 3 | 基准脚本（同散热比噪声 / 同噪声比温度 / 续航） | ✅ 且更强 | C0：`bench-ab.py` + `BENCHMARK.md`（含"噪声不可测"的诚实口径） |
| 4 | **自有 SV1 知识**（不依赖上游再生成） | ❌ **唯一未做的 Stage 0 项** | 债务 **D1** |
| 5 | 取消反哺上游 | ✅ | `docs/archive/`（不发送） |
| 6 | G2 真挂起重测 | ✅ 2/2 复现 | §7 |
| 7 | G1 自定义 PL 边界 | ⛔ 按 §4 **砍** | §4 |
| 8 | G3 充电阈值 | ⏳ 保留限时（终点能力之一） | 债务 **D2** |
| 9 | G4 曲线 0x0D+ | ⛔ 缓 | §4 |
| 10 | G5 冷启动窗口边界 | ⛔ 砍 | §4 |
| 11 | G6 TFN2 / G7 SKU·BIOS | ⛔ 缓到"要分发"那天 | §4 |
| 12 | G8 记录不可及边界 | ✅ 结案 | `capability-matrix §3` |
| 13 | 拆 lib.rs + main.rs | ✅ | `acpi/platform/planner/executor/server` + `main` |
| 14 | 自有 typed 协议 | ✅（legacy 仍在生产，迁移桥未撤） | `nagi-ipc::typed` |
| 15 | 顺序：写路径 → 读观测 → PL | ✅ 实际按"纯逻辑 → 传输 → 服务"更保守地做了 | §11.7 / §11.8 |
| 16 | 语义约束编码 | ✅ 三条全部编码，被 12 项契约测试钉住 | §11.7 |
| 17 | 影子 → 双写对拍 → 接管 | ◐ **影子完成**（执行层 + 治理器两侧）；步骤 2/3 未开始 | §11.8 / §11.9 + **N2/N3** |
| 18 | 门禁不弱化 / 回滚 < 60s | ✅ | `GATE_RC=0`；回滚实测 1.9s |
| 19 | 热-功耗联合治理 | ◐ **PL 闭环完成**；曲线未入环 | §10 + 债务 **D3** |
| 20 | 遥测/事件；电池保养 | ◐ 遥测 ✅（`nagi sensors`）；事件流 ❌；G3 ❌ | §8 + 债务 **D2/D4** |
| 21 | 退役 panafanpwrd + ≥24h soak | ❌ | **N3** |
| 22 | 基准证明优于上游 | ◐ **基线已有**（C0）；接管后证明未做 | §11.6 + **N3** |
| 23 | 止损：影子对拍不达标 → 停 | ◐ 两侧对拍均已达标，未触发 | §11.9 |
| 24 | 止损：接管后劣化 → 哨兵回滚 | ✅ 哨兵在线且已演练 | `DESIGN §11.3(a)` |

**统计**：✅ **12** · ◐ **5** · ❌/⏳ **3** · ⛔ 砍/缓 **4**（共 24）。

### 12.2 接下来三片（唯一计划源）

| 片 | 内容 | 为什么是这个顺序 | 完成判据 |
|---|---|---|---|
| **N1** | `nagi-hw` **配置面 + PPD 观察者**（影子只报不写） | 功能等价的最后一块：Python 有 PPD/D-Bus 与配置面，Rust 没有。不补它，N2 的"接管写路径"就只是半个执行层 | 配置有类型与校验（未知键拒绝）；PPD 在真机上被 `powerprofilesctl` 驱动并报出映射意图，**零 EC 写入** |
| **N2** | `DESIGN §13.5` **步骤 2：双写对拍** | 影子两侧都验完了，下一步就是让 Rust 真正写、Python 停写保留 | 逐命令比对 EC 效果（温度/功率响应）一致；**单访问者不变式（读-写竞争）**被处理并验证 |
| **N3** | 步骤 3 接管 + 步骤 4 退役 Python + ≥24h soak + E6 证明 | 前两步的前提是执行层完整 | 单一 socket；秒级拉起演练；soak 无热回归；对照 C0 基线证明不劣化 |

### 12.3 债务（归并后剩下的真开口）

- **D1「自有 SV1 知识」**：`data/platforms.toml` 仍由 `gen_platforms.py` 从上游 Python 再生成——
  与"不依赖上游"的裁决冲突（是数据而非逻辑）。归并后**唯一未做的 Stage 0 项**。
- **D2 G3 充电阈值**：终点能力之一，需 Windows 侧佐证，限时。
- **D3 曲线入环**：§10 的闭环目前只动 PL；"联合治理"的曲线那一半未做。
- **D4 事件流**：`Push::Event` 已定义但无人推送（在没有消费者之前不制造日志噪音）。

### 12.4 N1 进展（2026-10-06 晚）：PPD 完成并真机验证；配置面**未做**

**已完成：PPD 观察者**——这是 `nagi-hw` 与部署中 Python 执行层之间**最后一块能力缺口**。

| 层 | 落地 |
|---|---|
| 纯决策 | `ppd.rs`：`Profile`（三档；**未知值报错，不猜测**）、`Intent`（**携带 governor 想要的曲线**，因为换档会重导出 `0x79`）、`intent_for()` |
| 传输 | `ProfileSource` trait + `FixedProfileSource`（测试）+ `ZbusProfileSource`（`--features ppd`，读 `org.freedesktop.UPower.PowerProfiles` 的 `ActiveProfile`） |
| 观察 | `PpdView`（意图与**错误分开放**：坏总线不能伪装成"没有 PPD"）+ `observe()` 线程 |
| 产品面 | `nagi-hw --ppd`；`status` 报 `ppd` 与 `ppd_error`；`--ppd` 不可用时**拒绝启动**而不是静默降级 |

**真机 QA（零 EC 写入）**：`powerprofilesctl set power-saver|balanced|performance` 三档，
部署 Python 与 nagi-hw **报出同一个 profile**、零错误；期间 `apply: power-limits` 计数 **0**。

**未做：配置面**（`config.rs`）——`nagi-hw` 目前仍只有 CLI 开关，没有配置文件。
**设计决定（写给下一次）**：上游配置是 INI（`[daemon]` / `[platform.*]` / `[power-profile-backend.*]`），
而 `Ini` 解析器现居 `crates/nagi/src/config.rs`（治理器 crate）。**不要**在 `nagi-hw` 里再写一个解析器
（那就是我刚批评过的冗余）。正确做法：把**纯解析部分**（`Ini` + `parse` + `get`，无 I/O）提到
`nagi-core`，**文件读取**留在各消费者（`nagi-core` 的纯度契约要求"无文件系统访问"，不能被破坏）。

**债务 D5（新增）**：PPD 用**轮询 2 s** 而非订阅 `PropertiesChanged`（Python 侧是订阅）。
档位切换是用户动作、不是热路径，故当前可接受——但**这是与 Python 的显式行为差异**，不许当成等价。

### 12.5 N1 收尾：配置面完成（2026-10-06 深夜）——并把解析器**共享**而非复制

| 层 | 落地 |
|---|---|
| 共享解析器 | `nagi-core/src/ini.rs`：**纯**解析（`parse`/`get`/`keys`/`sections` + 行内注释剥离），**无文件 I/O**——`nagi-core` 的纯度契约禁止文件系统访问。治理器的私有副本**已删除**，`crates/nagi/src/config.rs` 改为 `pub use nagi_core::Ini` + 5 行 `load_ini` 文件读取。 |
| `nagi-hw` 配置面 | `config.rs`：`[daemon]` 的 socket/acpi/log/mode/ppd；`Config::resolve(file, Overrides)`（**CLI 旗标与参数顺序无关地覆盖文件**）；`validate()`；`Mode::parse` |
| CLI | `--config PATH`（默认 `/etc/nagi-hw.conf`）；CLI 值作为 *overrides* 收集，最后统一解析 |

**一处刻意的设计改动（原 todo 写的是"未知键拒绝"，实现为"未知键报告"）**：`nagi-hw` 必须能读部署中的
`/etc/panafanpwrd.conf` 作为 drop-in，而那份文件带着 `platform_id_override`、`experimental`、
`[platform.*]` ——**拒绝**它们会让 drop-in 不可能，**静默丢弃**则让操作者以为它们在生效。
所以：**具名警告 + 继续启动**；而*值*层面的错误（`mode = turbo`）被报告且**默认被保留**
（绝不静默变成 `live`）。

**真机冒烟**：① 只用文件 → socket 取自文件、`platform_id_override` 出现在警告里；
② CLI 覆盖 → socket 取自 CLI；③ `mode = turbo` → 被报告，`status` 仍答 `\"mode\":\"shadow\"`；
④ 清理干净、无残留进程。

**门禁教训**：`cargo test` 只把"重复 `#[test]` 属性"当**警告**（所以局部跑是绿的），
门禁的 `-D warnings` 把它变成**硬错误**——门禁抓到了它。已修。

## 13. 已裁定的加固路线（2026-10-07，两轮裁定后）

> 来源：一次外部提案与本项目现状的逐条对照，经两轮裁定。**结论：方向一致，增量是"一把锁 + 三处硬化"**。
> 本节只记录**裁定后的顺序与判据**，**不改 `DESIGN` 的架构决定**。

### 13.1 N2 的"无锁前提"：比"主写者停了"更严，且可验证

N2（`§13.5` 步骤 2）本身消除并发，**不需要锁**——但前提必须写准：

**前提 = 所有 Python 重应用路径都不可达**，而 `panafanpwrd-resume.service` 是其中一条：
它 `enabled`、`ExecStart=... reset --resume`、`WantedBy=sleep.target`，**每次唤醒都会重应用一次**。

**实测（2026-10-07）**：
- 今天 **08:19:50 与 08:33:38** 两次唤醒，它**确实运行了**（`status=0/SUCCESS`，CLI 打印 `eco (from balanced)`）；
- 而 A2 的两次真挂起（10-06 19:46 / 19:50）它**完全没动**——因为 A2 隔离时停掉了
  `panafanpwrd-ppd.service`，而 resume 单元 `Requires=panafanpwrd-ppd.service` → 依赖不满足即被跳过。

**精确表述**：只要 `panafanpwrd-ppd.service` 是被 **systemd 停掉**的（而不是"还在跑但被叫停写"），
`Requires=` 会**连带关掉 resume 路径** → 单写者成立、无需锁。
**若 N2 采用"daemon 继续跑但不写"的形态，或将来任何一条重应用路径不再依赖该单元，锁就是必需的**
——这就是引入锁的精确判据。

### 13.2 若引入锁：形状与失败模式

- **粒度是事务，不是调用**：一次 apply 是 `_FSL 0 → SEFM → SEPL → 曲线` 的多调用序列；只包 `Acpi::call`
  等于没包（两个序列仍会在调用之间交错）。锁必须由**序列所有者**持有（`executor::run()` 级）。
- **锁文件不存在 = 硬失败**：advisory 锁最坏的失败模式是"某条路径忘了加锁，看起来却安全"。
- **前置**：真的出现第二个写者（哨兵自写 EC，或 daemon-不写-但-resume-仍跑）。

### 13.3 哨兵兜底（先行，零架构）

`NAGI_SENTINEL_FALLBACK` 已存在但**默认未设置** → trip 时 `nagi fan-profile cool || true` 静默失败，
只剩 `systemctl stop nagi.service`。给它一个 drop-in 指向 `panafanpwrd-ppd.service` 即可恢复安全网。
**但"拉起"≠"能写"**：必须验证拉起后 socket 权限/组对得上、且确实能写成功。

### 13.4 fd 降权（待判定实验）

`/proc/acpi/call` 是 procfs，**权限改不动**（模块每次重建 `0660 root:root`），所以"以 root 打开 fd →
丢权 → 继续用该 fd"是唯一路径（权限在 **open 时**检查）。若成立，执行层运行时不再是 root——
**相对上游（两边都跑 root）是净改进**。判定问题：持 fd 反复 write→read 是否需要 seek、是否稳定。

### 13.5 并行推进（不阻塞 N2）

D1（自有 SV1 知识）与 D5（PPD 订阅化）是**质量/一致性**项，不改变 EC 效果 → 与 N2 **并行**，不挡在前面。
控制律（多约束 skin/vr、前馈、增益调度）属 Stage B 延续，排在 M4 之后。

### 13.6 受控写实验的纪律

§13.1/§13.4 里需要真跑 apply 序列的实验（例如"持锁者 vs 跳过锁者"的失败模式演示）**不是只读实验**：
必须走项目既有的**冒烟 + 秒级回滚 + 单寄存器纪律**（`ec/scripts/` 的探针规程：`finally` 还原、
限时、隔离唯一特权写者）。

### 13.7 判定结果（2026-10-07 实测）

**§13.3 哨兵兜底：已落地并验证（"拉起"确实"能写"）**

- drop-in：`nagi/systemd/nagi-sentinel.service.d/40-fallback.conf` → `NAGI_SENTINEL_FALLBACK=panafanpwrd-ppd.service`，
  已部署并确认**单元看得见**（`systemctl show -p Environment` 里有它）。
- **脚本顺序修正（本次发现的真缺陷）**：原来 `trip()` 是 *先写 cool、再停治理器、最后拉起 fallback* ——
  执行层已死时那次 cool **静默失败**（`|| true` 吞掉），fallback 拉起后也没人再写。现改为
  **先 fallback → 再停治理器 → 再写 cool**（顺序理由写在代码里），并在拉起后**有界等待 socket 出现**，
  写失败时**记 WARN 而不是吞掉**。
- **受控写实验**（隔离 state、显式恢复、无残留）：

| 步骤 | 观测 |
|---|---|
| 基线 | governor active、executor active、socket present → 写入 `rc=0` |
| 执行层已死 | executor inactive、**socket absent** → 写入 **`rc=1`**（旧代码在这里静默失败） |
| 触发 trip | 哨兵自己的账（journald）：`TRIP: ... -> starting fallback, stopping nagi.service, forcing cool` → `starting fallback unit panafanpwrd-ppd.service` → **`forced cool via /usr/local/bin/nagi`** |
| trip 之后 | executor **active**、socket **present** → 写入 **`rc=0`** |

**观测口径的诚实说明**：曲线 `0x79` **写不可读**（B1 约束），执行层**也不记录** `fan-profile` 的 apply
（与 `power-mode` 不同）。所以"写落盘"能被证明的最强形式是**"活着的执行层接受了这次请求"**（`rc=0`），
不是"读回了新值"——后者在这台硬件上不可能。

**§13.4 fd 降权：判定为可行（`ec/scripts/fd-depriv-probe.py`）**

以 root `O_RDWR` 打开 `/proc/acpi/call` → `setuid(65534)` → 在**持有的 fd** 上做 3 轮 write→read：
**3/3 成功**（读到 `0xc04` 这样的合法 EC50 值），且**带不带 seek 都一样**（procfs 自己重置偏移）。
只用温度寄存器读取，未触碰任何控制寄存器、未改变机器状态。

**结论**：执行层可以"启动时以 root 开 fd、随后丢权运行"，TCB 从**"root 进程"缩到"几毫秒的 root 窗口"**——
**相对上游（两边全程 root）是净改进**。落地形状：`ProcAcpi` 在构造时打开 fd 并立刻 `setuid` 到专用用户；
`nagi-hw.service` 从 `User=root` 改为该用户（保留 `CapabilityBoundingSet=` 与 seccomp）。

## 14. N2 完成：nagi-hw 接管写路径，效果与 Python 基线等价（2026-10-07）

**交付**：`nagi-hw --live` 从"拒绝"变成真模式，且**单写者不变式在启动时被强制**；
`nagi/scripts/double-write-compare.py` 是对拍的仪器（停写者 → live → 写入证明 → 效果对比 → 兜底还原）。

### 14.1 不变式从"架构保证"变成"启动即强制"

`--live` 启动前检查另一个执行层的 socket：**只要它应答就拒绝启动**（退出码 3），并在消息里点名该 socket。
理由写在代码里：两个写者在一个"写表达式→读回"的信箱上会读到彼此的结果（`DESIGN §1.2-7`）。
**陈旧 inode（存在但无人应答）不是写者**，放行。

**实测（C1）**：执行层在跑时 `nagi-hw --live` → `rc=3`，消息点名 `/run/panafanpwr.sock`，
另一侧 EC 调用计数 **173 → 173**（零 EC 调用），无残留 socket。

### 14.2 写入证明：用可读的 PEN1，而不是不可读的曲线

`0x79` 写不可读 ⇒ 曲线写入在这台硬件上**无法被证明**；而 `PEN1` 是**可读的 AML 镜像**。
所以证明用 `set-fan-speed 60` → 读回 `state.aml.PEN1 == 0x3c` → 释放 → `0x0`。

**实测（C2）**：`PEN1 0x3c -> 0x0` ✓ —— nagi-hw 在 live 模式下**真的写进了 EC**。

### 14.3 效果等价（对拍本身）

同一命令 `set-power-limits 6/6`，两条路各写一次，各在 8 线程满载下用 RAPL 定窗测量：

| 臂 | 交付功率 |
|---|---|
| 未限速（基线） | 8.27 W [8.04, 8.50] |
| **部署 Python 执行层** 写 6/6 | **6.09 W [6.09, 6.10]** |
| **nagi-hw live** 写 6/6 | **6.09 W [6.08, 6.10]** |

**delta = 0.00 W**，pooled spread 0.02 W → 在噪声带内；两臂都明显低于未限速基线 ✓。
**这是 N2 的核心结论：Rust 执行层与部署中的 Python 执行层对同一条命令产生了相同的 EC 效果。**

### 14.4 布置：严格单写者（运行中实测）

对拍期间**每一时刻只有一个写者进程**：停 `nagi.service`（否则它是第三个写者——它会把曲线写进它指向的 socket）、
停 `panafanpwrd-ppd.service`（经 `Requires=` 连带关掉 resume 路径）、停 `nagi-sentinel.timer`
（它的 fallback trip 会把 Python 执行层拉回来 = 第二个写者；虽然治理器 inactive 时它本不会 trip，
但靠这个等于靠运气）。Python 那一臂运行时 `nagi-hw` **不存活**、其 socket 已删——运行中实测确认。

### 14.5 我自己修掉的两处采集器缺陷（run 1 的 FAIL 是它们造成的）

① **nagi-hw 那一臂从没收到过上限写入** → 它量到的是未限速状态（8.31 W ≈ 未限速 8.68 W），
判定因此 FAIL——**数据自洽地印证了诊断**；② 布置不是严格单写者（nagi-hw 在 Python 那一臂仍存活）。
两处修好后复跑：delta 0.00 W。

### 14.6 还原与回归

三服务 active、`spp=power-saver` 复原、无 `nagi-hw` 进程/socket/日志残留、自定义 PL 已清
（实测回到 8.56 W）、`GATE_RC=0`。证据：`ec/evidence/nagi-hw-double-write-20261007T014446Z.jsonl`（run 2）
与 `…T014052Z.jsonl`（run 1，留档作为缺陷证据）。

### 14.7 N2 之后还差什么

- **N3**：接管（单一 socket、秒级拉起演练）+ 退役 Python + ≥24h soak + 对照 C0 基线证明不劣化（E6）。
- `--live` 目前是**手工启动**的；上线要等 N3（`nagi-hw.service` 安装 + socket 权限/组）。
- 曲线相关的命令（`fan-profile`）**效果不可观测**，所以本次对拍只能覆盖有可观测效果的命令
  （`fan-speed` 经 PEN1、`power-limits` 经 RAPL）——这是硬件的 B1 约束，不是对拍的取舍。

## 15. N3a：接管（2026-10-07）

**目标**：让 `nagi-hw` 成为权威 EC 写入者（`DESIGN §13.5` 步骤 3），并把**回滚做成一级路径**
（设计自己的验收就是"Python 执行层可秒级拉起"）。

### 15.1 接管要动四处，其中一处是隐蔽的耦合

| # | 位置 | 为什么 |
|---|---|---|
| 1 | `nagi-hw.service` | 从"草稿、别启用"变成真单元 |
| 2 | `/etc/nagi.conf` 的 `[governor] socket` | **治理器与 CLI 都读这一个键**——改它等于同时把两者指向新执行器 |
| 3 | 哨兵的 `NAGI_SENTINEL_FALLBACK` | **隐蔽耦合**：trip 的兜底必须指向**当前权威的那个执行器**。接管后若仍指向 Python 单元，一次 trip 就会在 nagi-hw 运行时**拉起第二个写者**——正是整个设计禁止的事 |
| 4 | `deploy.sh` | 它**从未安装过 nagi-hw**（只装治理器与哨兵） |

### 15.2 单元的三处修正（原文件是草稿，直接启用会坏）

- `Type=notify` + `WatchdogSec=30`：**二进制不说 sd_notify**，直接启用会挂/被杀 →
  改 `Type=simple` 并去掉 watchdog（**存活与温度是哨兵的职责**，不是一个没人发的 ping）。
- `ProtectSystem=strict` 下 **`/run` 是只读的** → 加 `RuntimeDirectory=nagi-hw`，
  socket 落在 `/run/nagi-hw/nagi.sock`（服务自有、随生命周期创建/清理）。
- `ExecStart` 补 `--live --ppd --other-socket /run/panafanpwr.sock`：
  **守卫指向 Python 执行器的路径**，所以"Python 还在跑"时它会拒绝启动。

### 15.3 接管与回滚是对称的

`scripts/takeover.sh` / `scripts/takeover.sh --rollback`：两者都做同一组事的**镜像**
（换 socket、换哨兵 fallback、启停执行器、重启治理器），并各自跑一次验证
（单元状态、当前 socket、`nagi status`、以及"写真的落盘"——`fan-speed 60` 后读 `PEN1`）。

### 15.4 待办（本片之后）

- **≥24h soak**（在接管状态下跑）+ 对照 C0 基线证明不劣化（E6）。
- 退役 Python 单元（soak 通过后）。
- **fd 降权**（`§13.4` 已判定可行）：接管稳定后再把 `User=root` 换成专用用户。

### 15.5 接管实测暴露的耦合（全部只在部署期现形）

逐条都是"单元测试与影子阶段完全看不见"的部署耦合：

| # | 缺陷 | 症状 | 修法 |
|---|---|---|---|
| 1 | 草稿单元的 `ExecStartPre=/sbin/modprobe acpi_call` | 本内核上 `acpi_call` **已载入但没有模块文件**，modprobe 退出 1 → 单元起不来 | 改为尽力而为（`-` 前缀）；二进制自己会检查 `/proc/acpi/call` |
| 2 | `nagi.service` 带 `Wants=panafanpwrd-ppd.service` | **每次重启治理器都会复活 Python 执行器** → 两个写者 | 去掉依赖：治理器只需要"有一个"执行器，它会重试 |
| 3 | `takeover.sh` 在 `set -e` 下先停 Python 再起 nagi-hw | nagi-hw 起不来时脚本中止 → **机器没有任何执行器** | ERR 陷阱：失败时把当前被停的那个执行器拉回来 |
| 4 | socket 属主 | 治理器以 `nagi:panafanpwr` 运行（它就是这样连上部署执行器的 `root:panafanpwr 0660`），而 nagi-hw 建的是 `0600 root:root`；症状却是 **"daemon unreachable"** | `publish_socket()`：gid 真不对时才 chown，再 chmod 0660；单元用 **`Group=panafanpwr`**（不是 `SetGid=`——systemd 没有这个指令），这样 socket 出生就在对的组，**不需要 CAP_CHOWN**（单元的能力集是空的） |
| 5 | 启动日志写死 | 即使在 live 模式也打印 `mode=shadow authoritative=false` | 打印真实模式（一个关于"到底在不在写"的日志撒谎，比没有日志更坏——它把我的一次诊断带偏了 20 分钟） |
| 6 | CLI 的默认配置是**另一个文件**（`/etc/panafanpwrd.conf`），而哨兵调用 CLI 时不带 `--config` | 接管后**哨兵的 fail-safe 写路径指向已不存在的旧 socket** | 正确修法在**哨兵侧**：给它的 `nagi` 调用加 `--config /etc/nagi.conf` |
| 7 | **我自己引入的**：我把 `[governor]` 段写进了 `/etc/panafanpwrd.conf` | **上游 daemon 拒绝启动** → 机器再次没有执行器 | 撤掉；教训：**永远不要往别的程序的配置文件里写东西**来让自己的工具找到自己 |

### 15.6 本片的状态（诚实）

- **回滚演练已达标并计时：4.7 s**（`takeover.sh --rollback`），且演练过程中真的用上了两次。
- **接管尚未完成**：机器已回滚到**健康态**（Python 执行器权威、治理器已连上并在治理、哨兵在线、fail-safe 可写）。
- **剩余两个阻塞**（写在这里给下一次）：① 哨兵/CLI 的 socket 解析（修法已定：哨兵带 `--config`）；② **治理器连不上 nagi-hw 的 socket**，而隔离验证显示身份（`nagi:panafanpwr`）、沙箱（用治理器同款属性起临时单元）、路径三者**单独都能连上**——所以还没找到根因，下一步应当把治理器的解析结果直接打印出来（例如给它一个只有 `[governor] socket` 的配置，看它抱怨哪个路径）。
- 机器当前：三服务 active、`spp=power-saver`、`fan=auto:cool`、无残留。

### 15.7 阻塞 ② 的根因：**双方说的不是同一种协议**（2026-10-07 定案）

隔离诊断（把治理器**二进制**单独指向一个探针 socket，root 与 `nagi:panafanpwr` 两种身份都试）：
两者都报 `daemon unreachable`。所以既不是身份、也不是沙箱、也不是路径。

证据（直接抓的对话）：

| 治理器发出（legacy） | nagi-hw 的回答 |
|---|---|
| `{"command":"status"}` | `{"reply":"status","mode":"live","authoritative":true,...}` |
| `{"command":"fan-profile","value":"cool"}` | `{"reply":"refused","note":"malformed request: unknown command \"fan-profile\""}` |

`crates/nagi/src/client.rs` 开篇自述：*"Client for the existing `/run/panafanpwr.sock` JSON protocol (M1–M3). Ported from the Python `send` / `status_value` / `apply_profile`"* —— 它用的是
`nagi_ipc::{ClientCommand, LegacyResponse}`，**legacy**。而 `nagi-hw` 提供的是 **typed** 契约。

于是：`status` 的**回复形状**对不上 → `LegacyResponse` 解码失败 → 治理器判"不可达"；
即使解码修好，**每一条写命令都会被拒**（名字不同）。

**结论（重要）**：接管**不可能**在协议迁移之前完成。这不是一个 bug，而是 **E1「单一契约」** 那件
事本身——治理器必须改说 typed（或 `nagi-hw` 长出 legacy 桥，`M4-plan` 里"legacy 仅迁移桥"的原意）。

**因此 N3 的顺序要修正**：

1. **先做 E1 的最后一块**：把治理器的客户端从 legacy 改到 typed（`client.rs` + 它的 mock 与测试）。
   这是接管的**真正前置**，之前把它排在 N3 之后是错的。
2. 再做 ①（哨兵给它的 `nagi` 调用加 `--config /etc/nagi.conf`，一行）。
3. 然后接管才值得再试——机制侧已经就绪（单元、脚本、**4.7 s 回滚**、7 处耦合已修）。

## 16. E1 的剩余工作：typed 契约必须**先补齐**（2026-10-07 定案，未实施）

§15.7 把接管的阻塞定为"双方协议不同"。继续往下摸之后，结论更精确：**不是翻译问题，是契约太窄**——
typed 契约目前**装不下治理器真正读的东西**。

### 16.1 治理器从 `status` 里究竟读什么（实测，不是猜）

| 消费者 | 读的字段 | typed 现状 |
|---|---|---|
| 对账循环 `parse_observed()` | `fan`（执行器的声明：`auto:quiet` / `auto:cool` / `override:N`） | ❌ 没有 |
| 变更指纹 `status_fingerprint()` | `profile_config`（档位→曲线的映射） | ❌ 没有 |
| 预检 `preflight()` | 期望字段的存在性 | ❌ 不适用 |
| CLI 展示 | `mode` / `fan` / `system_power_profile` | ◐ 只有执行器自己的 `mode`（live/shadow）与 `ppd`，**语义不同** |

而 typed 的 `Reply::Status` 只带 `mode`(执行器模式)/`authoritative`/`ppd`/`ppd_error` ——
**它回答的是"我是谁"，而治理器问的是"EC 现在是什么状态"**。这是两个不同的问题，
legacy 的 `status.value` 恰好把后者塞进了同一个回复里。

### 16.2 因此两条路都不通"快"

- **thin bridge（legacy→typed 翻译）不行**：翻译不出 `fan` 与 `profile_config`，除非**编造**——
  在一个安全系统里编造遥测是最坏的一种修法。
- **直接改客户端到 typed 也不行**：客户端改完，治理器就没有 `fan` 可读了 → 对账循环失去观测，
  它会退化成"永远 Unknown"。

**所以第一步必须是补契约**，而不是改调用方。

### 16.3 下一步（本片未做，规格已定）

1. **补 `Reply::Status`**（或新增一个 `Reply::ExecutorState`）：带 `fan`（执行器对 EC 的声明）、
   `profile_config`（档位映射）、以及治理器预检所需的字段。执行器侧要**真的跟踪**这个声明
   （现在 `Context` 只有 `desired_curve`，没有 override/声明字段 → 需要加状态，并保证
   `set-fan-speed` 与 `release` 都更新它）。
2. **迁移客户端**（`crates/nagi/src/client.rs` + CLI 的 `build_command` + `tests/client.rs` 的 mock）
   到 typed，并把 `daemon.rs` 的 status 解释改到新契约。
3. **原子性（重要）**：客户端一改，治理器就**只认 nagi-hw** ✗ 再也不能驱动部署中的 Python 执行器。
   所以**迁移与接管必须同一步落地**；安全网是 `scripts/rollback.sh`（恢复 Python 治理器与二进制，
   实测 <60 s）✓。**不要**先部署迁移后的治理器再接管——那中间会有一段既不能治理、又不能回滚的窗口。
4. 顺带一行：哨兵调用 `nagi` 时加 `--config /etc/nagi.conf`（§15.6 的阻塞 ①）。

### 16.4 为什么影子阶段没抓到这件事

影子对拍比的是**决策**（`planned` 载荷 vs Python 的实际动作），从来没有把治理器的**遥测需求**
喂给 nagi-hw。契约窄了一整圈，而两侧的测试各自都是绿的——这正是"单元测试全绿不等于能接管"的
又一个实例（与 §15.5 的七条同类）。

### 16.5 第一步已落地：typed 契约补齐（2026-10-07）

**改了契约**（`nagi-ipc::typed`）：`Reply::Status` 增加两个字段，以及新的
`ProfileFanConfig { fan_profile: Option<String> }`：

| 字段 | 为什么必须存在（实测出来的消费方） |
|---|---|
| `fan: String` | 治理器的对账循环只读它（`legacy::parse_observed`）。词表逐字对齐：`auto:<curve>` / `override:<n>` / 裸 `auto`（=Unknown） |
| `profile_config: BTreeMap<String, ProfileFanConfig>` | ① 变更指纹（`status_fingerprint`）；② **安全前置检查** `check_fan_profile_covers_profiles`——某档位没钉 `fan_profile`，切档时 REFM 会覆盖 `0x79` |

**执行器如实跟踪声明**（`planner::claim_for`，纯函数，与 `plan` 同源）：

| 命令 | 声明 |
|---|---|
| `set-fan-profile{quiet|cool}` | `auto:quiet` / `auto:cool` |
| `set-fan-speed{n}` | `override:n` |
| `release-fan-speed` | `auto`（交还固件 = Unknown，**不是**留下一个我们已经不持有的曲线） |
| `apply-system-power-profile` / `reset` / `resume` | `auto:<desired_curve>`（换档会重导出 `0x79`，序列里本来就重写曲线） |
| 读/表/拒绝 | 不变 |

**一条容易做错的细节（已编码 + 测到）**：**shadow 下声明不许动**——影子模式什么都没写进 EC，
若此时采用声明，就是在为一次从未发生的写入汇报遥测，而治理器会据此驱动风扇。

**配置来源**：`[platform.<id>.profile.<spp>] fan_profile` 从 **`/etc/panafanpwrd.conf` 只读**读入
（操作者本来就把它写在那里；**绝不写它**——§15.5 缺陷 7 就是这么把机器弄坏的）。
缺席/空值如实报成 `None`（危险情形必须可见，不能被"默认值"抹平）。

**真机验证**（shadow 探针，零写入）：`fan="auto"`、`profile_config` = 三个档位全是 `cool` ✓，
与操作者配置逐字一致。测试 36（含新增 6 项）+ 12 契约 + 1 socket 全绿；clippy `-D warnings` 干净。

## 17. E1 完成：治理器改说 typed 契约（2026-10-07）

**迁移面（先前枚举的 4 处 + 1 个开关）全部落地**：

| 处 | 改动 |
|---|---|
| `crates/nagi/Cargo.toml` | 开 `nagi-ipc/m4` —— 这是**开关级前提**：此前治理器根本看不见 typed 契约 |
| `crates/nagi/src/client.rs` | `Transport`/`Client` → `Request`/`Reply`；`status()` → `StatusView`；`state()` → `Reply::State`；写路径用 `ReleaseFanSpeed`（而不是 legacy 的 `fan-speed 0`） |
| `crates/nagi/src/daemon.rs` | 改用 `nagi_ipc::observe::*`（吃 `StatusView`）；`preflight` 的参数类型随之改变 |
| `crates/nagi/src/main.rs` | `build_command` → `Request`（`FanSpeed::try_from` 让越界**结构性不可表示**）；拒绝判定从 `ok` 字段改为 `Reply::Refused` |
| `tests/client.rs` / `tests/loop_integration.rs` | mock 与假执行器改到 typed（**每个用例的意图都保留**，见下） |

**顺带修掉的一处真缺陷**：`deploy.sh` 的 `save()` 只在目标**不存在**时快照（`[ ! -e "$to" ]`），
所以**当前在跑的（legacy 版）治理器二进制会被覆盖且没有备份** ✗ —— 而迁移后的治理器只认 typed，
一旦接管失败、想退回旧治理器就无路可走。因此本次事务**显式备份**了 `nagi`/`nagi-hw` 到
`/root/nagi-v2-backup/usr/local/bin/*.pre-e1-<stamp>` ✓。

**测试意图的保留（不是弱化）**：两处断言随契约改变而**换了钉法**，各自都更强或等价：
- 「非对象回复」在 typed 下**不可达**（transport 直接给 `None`）→ 改为钉「**不是 status 的回复**」
  （`Ack`/`Refused`/`Table` → `None`）；
- 「`set_power_limits` 非对象回复算失败」→ 改为钉「**回复类型不对不算成功**」；
  我自己第一版把 `Reply::Ack` 也列进"必须失败"里 —— **那是我的期望写错了**（ack 就是成功），
  跑出来才发现，改成 `Reply::State` ✓。

**`legacy` 模块保留**，因为 `nagi-ipc/tests/protocol.rs`（Python 协议 oracle）与 `gen_oracle.py` 仍在用
—— 这正是"legacy 仅迁移桥"的含义：它不再是治理器的协议，而是**读 Python 那一侧**的方言。

**门禁 `GATE_RC=0`**（中途一次失败只因为我的两处测试编辑没跑 `cargo fmt` —— 门禁抓到了，已修）。

## 18. 接管完成（2026-10-07）：Rust 治理器驱动 Rust 执行器

**事务**：备份旧治理器（`*.pre-e1-<stamp>`）→ `deploy.sh --build` → `takeover.sh`，失败即还原。
结果 `CUTOVER_RC=0`，`TAKEN OVER` ✓。

**验收（全部实测）**：

| 项 | 证据 |
|---|---|
| 迁移后的治理器**能驱动** nagi-hw | CLI（带 `--config`）拿到 nagi-hw 的 **typed** 状态：`mode=live`、`authoritative=true`、`ppd=power-saver` |
| **决策落到 EC** | nagi-hw 日志：`live: sent 2 action(s): _FSL 0 \| EC88 0xB5 0x79 0x05 0x00` —— `0x79 0x05` 正是 **quiet** 曲线，与治理器的 `-> quiet` 决策一致 |
| **声明往返**（E1 契约的落点） | 治理器日志 `reconcile: cur=cool -> desired=quiet`（读到真实声明）；执行器当前 `fan claim: auto:quiet` |
| 写入落盘 | `fan-speed 60` → **`PEN1 = 0x3c`**（可读的 EC 效果） |
| 遥测 | `sensors` 返回真实温度（`memory 38.15`、`vr 40.95` …） |
| 单写者 | 只有 `/run/nagi-hw/nagi.sock` 在监听；Python 单元 inactive |
| 哨兵 fail-safe 路径 | 已部署的脚本带 `--config "$GOV_CONF"` ✓ |

### 18.1 第 8 处耦合：`ProtectSystem=strict` 挡住了 EC 的**读**

`/proc/acpi/call` 的"读"本质是**往这个信箱写命令**。`ProtectSystem=strict` 让整个文件系统只读 →
这个写以 `EROFS` 失败 → **所有读（温度、`state`）失败，而写寄存器看起来却"成功"**。
修法：`ReadWritePaths=/proc/acpi/call` —— 精确重开一个路径，而不是放松整个沙箱。

### 18.2 同时修掉的一处**我自己的真缺陷**：执行器对失败的写撒谎

`run()` 原本是 `let _ = acpi.call(&expr); executed.push(expr);` —— **错误被丢弃，却仍上报"已发送"**。
这正是"绝不吞错误"的违例，且**只有在真开始写之后才可能暴露**。
现在：失败进 `Execution.failed` → 回复变 `Refused{note: "EC write failed: …"}` → 并且**声明不推进**
（不为没发生的写入汇报遥测）。这条与 §18.1 是同一个根因的两面：读失败被当成写成功，而写失败被当成没发生。

### 18.3 还剩什么

- **C9 基准对拍**（E6 前半）—— 正在跑。
- **≥24h soak** —— 日历时间，压不掉。
- **退役 Python 单元** —— soak 通过后。
- 债务 D1/D2/D3/D4/D5 + fd 降权（§13.4 已判定可行）。

### 18.4 C9 基准：**跑了，但不可作为 E6 的证据**（诚实结论）

接管后的栈（upstream 策略）实测：**8.36 W [8.25, 8.46] / 47.3 °C [46.6, 48.0] / 1398 MHz**；
C0 记录（Python 栈，同策略）：9.43 W [8.75, 10.12] / 45.1 °C [44.3, 46.0] / 1534 MHz。

看起来"更省电"，但同时**更热、更慢** —— 物理上不自洽，这正是它不可信的信号。逐条查证后确认**三个独立的不可比因素**：

| # | 问题 | 证据 |
|---|---|---|
| 1 | **协议参数不同** | C0 用 `--secs 25 --settle 70`；我用了默认 `settle=20` —— 而协议自己写着 settle 必须超过环路收敛（~3×`pl_step_interval`=60 s），否则量到的是瞬态 |
| 2 | **曲线策略未被控制** | 两次 run 的治理器分别 `desired=quiet` 与 `desired=cool` ✗。`pin_curve()` 钉的是**执行器的曲线**，**不是治理器的策略**——治理器在 run 中会重新断言自己的 `desired`，所以"钉 cool"实际钉不住 |
| 3 | **没有跨栈交错** | 仪器 `schedule = [arms[i % len(arms)] ...]` 只在**一个栈内**交错策略；它**没有"栈"这个维度**。而协议自己写着"这台机器在同一功率下的温度水平逐次不同"——**这正是它必须交错的原因**，而我的对照是拿**别的时间点记录的**数字比 |

**因此 E6 仍未证明** ✓ —— 我不会拿 8.36 < 9.43 去宣称"更好"，那正是项目明令禁止的无据主张。

**E6 要成立，需要一次跨栈交错的 A/B**：同一个策略、同一套参数（`--secs 25 --settle 70`），
把 `python-stack` 与 `rust-stack` **交错**跑，并且**同时控制曲线策略**（钉的是治理器的
`desired`，不是执行器的声明）。这是仪器的**新能力**，是一个独立的切片。

### 18.5 顺带修掉的第 9 处耦合：instrument 仍说 legacy + 硬编码旧 socket

`bench-ab.py` 的 `SOCKET = "/run/panafanpwr.sock"` 与 `{"command":"fan-speed","value":0}` —— 接管后
**仪器自己连不上、命令也会被拒**。已改为**读治理器的配置**取 socket（跟着接管走）并把命令改成 typed
（`release-fan-speed` / `set-fan-profile`，状态里的声明在顶层而非 `value` 下）。
我自己的两个仪器（`double-write-compare.py`、`executor-compare.py`）**本来就是 typed** ✓，无需改。

## 19. E6 的仪器与第 10 处耦合（2026-10-07）

**`scripts/stack-ab.py`**：跨**栈**交错（而不是像 `bench-ab.py` 那样在一个栈内交错策略）。
`old` = 迁移前的治理器（legacy 协议，来自 `*.pre-e1-*` 备份）+ 部署中的 Python 执行器；
`new` = 当前治理器（typed）+ `nagi-hw`。两者跑**同一策略**（不设 PL 控制），所以差异只能来自栈的更换。
它比第一次尝试多了三个控制：**交错**（不是拿别的时间点的数字比）、**曲线被控制且逐次记录**
（治理器的初始目标来自执行器的声明，所以曲线在启动治理器**之前**写入，并在测量时刻记下声明以便核对
曲线相等——`pin_curve()` 钉的是执行器的声明、不是治理器的 `desired`，这正是第一次尝试的缺陷 2）、
以及 **settle/window 与 C0 协议一致**（`--secs 25 --settle 70`）。

### 19.1 第 10 处耦合：`takeover.sh` 的"追加"留下了**重复键**

接管时为了让 CLI/哨兵跟着新 socket，我在 `/etc/nagi.conf` **追加**了一个 `[governor]` 块
（靠"解析器取最后一个值"生效）。它**当时确实工作**，但留下了**两条 `socket =` 行** ✗。
后果：任何"只改第一条"的工具都会**静默地**留下一条更靠后的过期覆盖 —— `stack-ab.py` 的 `old` 臂
就是这样把治理器指向了新 socket，量到了一个**瞎掉的治理器**（日志 `daemon unreachable`）。

**修法**：`takeover.sh` 改为**就地重写所有 `socket` 行**并清掉它曾经追加的块；`/etc/nagi.conf` 已清理为
**唯一一条** `socket = /run/nagi-hw/nagi.sock` ✓；`stack-ab.py` 同样改成重写**所有** socket 行 ✓。

**教训**：`ROADMAP §15.5` 里我已经写过"永远不要往别的程序的配置文件里写东西"；这一条是它的**姊妹**——
**也不要靠"后出现的键覆盖前面的键"来配置自己的程序**：它把一个显式覆盖变成了一条隐式优先级，
而隐式优先级会在别人（或未来的你）编辑文件时**无声地**翻转。

## 20. soak 被测量 + fd 降权落地（2026-10-07）

### 20.1 soak 从"机器恰好在跑"变成"被测量"

`nagi-soak.timer` 每 5 分钟跑 `nagi-soak.service` → `scripts/soak-sample.py` 追加一行
到 `ec/evidence/soak.jsonl`：单元状态、enabled 状态、模式、**声明**、温度、AML、可达性、错误计数。

两条它刻意遵守的规则（都是这个项目用代价换来的）：
- **走执行器的 socket 读 EC，绝不自己碰 `/proc/acpi/call`** —— 那是个"写命令→读结果"的信箱，
  整个设计建立在**恰好一个串行访问者**之上（`DESIGN §1.2-7`）；采样器直接去戳就是第二个访问者。
- **记录声明**，不只是数字：没有曲线就没有可比性（`§18.4`）。

### 20.2 fd 降权（`§13.4` 判定可行 → 落地）

`ProcAcpi` 从"每次调用两次 open"改为**持一个 fd**：权限在 **open 时**检查，`/proc/acpi/call` 是
procfs、每次重建 `0660 root:root`，所以**持有 fd 是非 root 进程能继续用它的唯一办法** ✓。
降权用 `nix` 的**安全 API**（`setgid`/`setuid`），因此 `#![forbid(unsafe_code)]` 保留 ✓。

**一个顺序要点（实现时才看清）**：降权必须在 **socket 发布之后** —— bind 与 chmod 发生在服务自有的
运行时目录里，降权后就做不到了。所以降权是**显式的一步**、顺序写在调用点：特权窗口 = 打开 EC 信箱
+ 发布 socket，仅此而已 ✓。

**它现在是"惰性"的**：配置里不设 `run_as` 就完全不变（仍 root ✓）——这正是"soak 期间不部署"的形状：
代码已落地并测过，**激活要等 soak 之后**（届时 `run_as = <专用用户>` + 重启；建议专用用户而非
`nagi`，把执行器与治理器的身份分开）。

**顺带修掉的缺陷**：`interpret()` 原来的裁剪是 `trim_end_matches('\0').trim()` —— **NUL 填充后面
还跟换行**时会漏掉填充（邮箱两种顺序都可能出现）。改为 `trim().trim_end_matches('\0').trim()` ✓，
并把**纯解释**从 I/O 里分出来（普通文件无法冒充信箱：往文件里写是**替换**答案，而信箱是**执行**写入
并存下结果），于是拒绝路径与裁剪规则可以单独测 ✓。

测试 38（含新增 3）+ 12 契约 + 1 socket 全绿；clippy `-D warnings` 干净；门禁 `GATE_RC=0`。

## 21. D1 结清：平台表成为**我们自己的**数据（2026-10-07）

**债务原话**："`data/platforms.toml` 仍由 `gen_platforms.py` 从上游 Python 再生成——与'不依赖上游'的裁决冲突（是数据而非逻辑）"。

查证后发现它比债务描述更具体，有三个独立问题：

| # | 问题 | 证据 |
|---|---|---|
| 1 | 表**没有任何消费者** | 全仓库只有 `gen_platforms.py` 自己引用 `platforms.toml`（Rust 的常量在 `platform.rs`） |
| 2 | 表被定义为"**上游说什么就是什么**" | 头部写着 "AUTO-GENERATED ... Do not hand-edit" |
| 3 | **门禁依赖一个上游备份文件存在** | `run-all-tests.sh` 跑 `gen_platforms.py --check`，而它读 `/root/nagi-backup/panafanpwrd.orig` —— 门禁会因备份被清理而**失败** |

**修法**：

- `data/platforms.toml` 的头部改为**"这是我们的数据"**（本地数据源 of record），上游解析器降级为**可选审计**；
- 新增 `scripts/check-platforms.py`：**自足**校验（`tomllib` 解析 + 形状 + 我们真正依赖的不变量 + **CFSV1-2 与冻结规范的逐值比对**）；
- 门禁改跑它 ✓；
- `gen_platforms.py` 的文档改为"可选审计：有上游副本时跑、`git diff`、把变化当作**关于上游的问题**，而不是覆盖我们知道的东西的命令"。

**验证（含变异检查，三次）**：

| 变异 | 结果 |
|---|---|
| `cool = "0x00"` → `0x02` | rc=1 ✓（复原后 rc=0 ✓） |
| CFSV1-2 的 `skus` 清空 | rc=1 ✓（"skus is empty; the machine reports CF-SV1RDLVS"） |
| `fan_register` 的 `0x79` → `0x78` | rc=1 ✓（"must be ['0xB5', '0x79'], got ['0xB5', '0x78']"） |

**"不依赖上游"是实测的，不是声明的**：把 `/root/nagi-backup/panafanpwrd.orig` **临时移开**，校验器仍 `rc=0` ✓✓。

**规范值为什么在校验器里重复一遍**：一个"从被测物推出期望"的检查不可能失败。`sv-spec.md` 是冻结的，所以这些值稳定，两边任何一侧要改都应当是一次**有意的**动作。

## 22. D5 结清：PPD 从轮询改为订阅（2026-10-07）

**债务原话**："PPD 用**轮询 2 s** 而非订阅 `PropertiesChanged`（Python 侧是订阅）—— 这是与 Python 的**显式行为差异**，不许当成等价"。

**修法**：新增 `ProfileWatcher` trait（`next_change(timeout)` ✓），`observe()` 改为**先读一次播种**（订阅只报告*变化*，启动时已在生效的那个档位不是变化 ✓），然后**等** `PropertiesChanged`；
真实实现走 zbus 的 `receive_signal` ✓，并且**按接口与属性名过滤**（`PropertiesChanged` 对任何属性都会发 ✓）。

**代价与取舍（写在代码里）**：zbus 的阻塞信号迭代器**没有超时** ✓，所以等待由调用方的循环用 deadline 包住 ✓ —— 这样 `stop` 仍然会被注意到、线程不会赖着不走 ✓。
真实实现需要**两条总线连接**（source 与 watcher 各一 ✓）：它们要在同一个对象上以两种 trait 出现 ✗，分开建最省事，代价是一次多余的连接 ✓。

**验证**：新增两项测试（脚本化 watcher 的播种+跟随+最后变化获胜 ✓；沉默 watcher 保留播种 ✓），39 单测 + 12 契约 + 1 socket 全绿 ✓，clippy `-D warnings` 干净 ✓。
**总线行为本身要等部署后才能验**（soak 期间不动运行栈 ✓）—— 代码已落地、可编译、有 mock 覆盖，但**"订阅真的收到信号"这件事现在还没有证据** ✓。

## 23. soak 判定 PASS + Python 执行层退役（2026-10-08）

### 23.1 soak：**PASS（13/13）**，而且是**算出来的**不是看出来的

`scripts/soak-verdict.py` 把采样行变成判定（可复现 ✓）。24.56 小时、175 个样本：

| 检查 | 结果 |
|---|---|
| 时长 ≥ 24 h | 24.56 h ✓ |
| **每个样本都够到执行器** | **175/175** ✓ |
| 无 journal 错误 | ✓ |
| 三个单元全程 active（无抖动） | ✓ |
| **Python 执行器全程 inactive + disabled** | ✓（"两个写者"的口子在整段里都是关的 ✓） |
| live + authoritative 全程 | ✓ |
| **治理器真的在动曲线** | claims = {`auto:cool`, `auto:quiet`} ✓（单一值 24 小时 = 卡死 ✗） |
| 声明不越出词表 | ✓ |
| 温度带正常 | mean 39.6 / max 46.5 °C ✓ |
| **每个采样缺口都有挂起解释** | 1 个 >6min 的缺口 = 一次 594 min（9.9 h）过夜挂起，与内核 `PM: suspend entry` 日志吻合 ✓ |

**覆盖率 59% 是如实报告的**：timer 是 `Persistent=false`，挂起会跳过样本——但那段时间机器也没在跑负载，
而且缺口是**与内核挂起日志交叉核对**过的，不是假设它无害 ✓。

### 23.2 E5：Python 执行层**退役**（mask，不只是 disable）

`scripts/retire-python.sh`：停 + disable + **mask** 两个单元 ✓。disable 只是去掉开机/唤醒的符号链接；
**mask 让单元根本无法启动**——所以"它不会变成第二个写者"从**巧合**变成了**系统属性** ✓。

**过程中我的验证抓到一个真失败**：第一次 mask 失败（`File '/etc/systemd/system/panafanpwrd-ppd.service' already exists`），
于是脚本随后"证明它起不来"的那一步**它真的起来了** ✗ —— 验证立刻把它停掉并报 FAIL ✓。
根因：本机在那个路径上有一个**本地 override 文件**（带着两条已文档化的上游 workaround ✓），而 `systemctl mask` 要在
同一路径写 `/dev/null` 符号链接 ✗。修法：先把 override **归档**到 `/root/nagi-v2-backup/retired/` 再 mask ✓，
`--unretire` 会把它还原 ✓。

**退役后的实测**：两个单元 `masked/inactive` ✓；`systemctl start` **被拒** ✓；栈照常治理（`mode live | authoritative True` ✓）；
**旧 socket 监听者 0** ✓。

### 23.3 fd 降权：激活时又暴露一件事

激活脚本写 `run_as` 后进程**仍是 root** ✗ —— 因为**已安装的二进制早于 fd 代码** ✓，
而它**自己说了出来**：`warning: [daemon] run_as is not implemented by nagi-hw (ignored); this slice reads socket, acpi, log, mode, ppd, other_executor_socket, socket_group` ✓✓
—— 这正是"未知键**报告**而不是静默忽略"那条设计在**替我发现问题** ✓（若当初是静默忽略，我只会看到一个"降权没生效"的谜）。
修法：重建并重装 release ✓（见 §24）。

## 24. fd 降权**激活并验证**（2026-10-08）

**结果**：执行器进程现在以 `nagi-hw`（uid 994）运行 ✓，**`CapEff = 0000000000000000`** ✓✓
（决定性证据：能力真的被内核清掉了 ✓），而 EC 仍能通过**持有的 fd**访问 ✓（`state` 正常返回温度 ✓），
治理器照常连通并决策 ✓。特权窗口 = "打开信箱 + 发布 socket"，仅此而已 ✓——
相对上游（全程 root）是**净改进** ✓。

**激活过程中抓到三个我自己的问题，每个都被实测或工具直接指出**：

| # | 问题 | 谁发现的 |
|---|---|---|
| 1 | 装的是**旧二进制**，根本没有 fd 代码 | **它自己**：`warning: [daemon] run_as is not implemented by nagi-hw (ignored); this slice reads socket, acpi, log, mode, ppd, other_executor_socket, socket_group` —— "未知键**报告**而不静默忽略"那条设计在替我干活 ✓ |
| 2 | 单元 `CapabilityBoundingSet=` 为空 → `setgid: EPERM`；修了 bounding 后 `setuid: EPERM`，因为我把 `AmbientCapabilities=` 也照抄成空 | **能力集读数**：`CapBnd=0xc0`（两个都有）但 **`CapEff=0x40`**（只有 SETGID）—— ambient 才是把能力放进 **effective** 集的东西 ✓ |
| 3 | 降权成功但进程立刻死：**EC fd 的 open 在 drop 之后** | **日志顺序**：`dropped privileges` → `start:` → `cannot open /proc/acpi/call: Permission denied` —— 而"持 fd"的全部意义就是 open 必须在前 ✓ |

**每次我都先把机器恢复到可用态再迭代** ✓（去掉 `run_as` + 重启 = 秒级 ✓），全程没有把栈留在坏状态 ✓。

**单元里的能力集为何是安全的**：`CapabilityBoundingSet=CAP_SETUID CAP_SETGID` + `AmbientCapabilities=CAP_SETUID CAP_SETGID` 只是**为了降权本身** ✓；
`setuid` 落到非 root uid 时内核会清掉 permitted/effective/ambient ✓，所以**真正服务的进程一个能力都没有** ✓ —— 这不是推理，是 `CapEff=0` 读出来的 ✓。

**证据卫生**：第一阶段 soak（`soak.jsonl`，175 行，验证的是**降权前**的配置）已归档为
`soak-phase1-pre-drop-20261008.jsonl` ✓，采样器已开始新的一份 —— **两套配置的证据不混在一起** ✓
（新的 soak 要再满 24 h 才能对**当前**配置下同样的判定 ✓）。

## 25. 一处**真实的纪律失败**：判定不可复现（2026-10-08，外部评审发现）

**评审的说法**："soak PASS、可复现"这条站不住 —— 拿归档文件重跑判定得到 FAIL 11/13。
**我自己复现了，他是对的** ✓：

| 事实 | 数值 |
|---|---|
| 归档文件行数 | **177**（判定时刻是 175） |
| 多出来的两行 | `10:16:05 enabled=masked`（E5 退役）与 `10:21:05 jerr=37`（fd 降权激活的崩溃余波） |
| 用仓库脚本重跑归档 | **FAIL (11/13)** ✓（与他的结果一致） |

**根因是我的**：我先跑了判定、**然后**才归档，而采样器仍在每 5 分钟追加 ✓ → 归档里混进了**判定之后**的两行 ✗。
更严重的是**我随后声称"可复现 ✓"却没有在归档上重跑** ✗ —— 那是**推断**，正是我自己写下的纪律
（"关键结论需可复现证据"、"绝不从推断宣布完成"）所禁止的 ✓。
评审点出的讽刺成立：这正是我反复强调的**证据卫生**同一类问题，而我**只做对了一半**（把旧 soak 另存 ✓，却没在判定点冻结 ✗）。

### 25.1 修法一：判定必须**声明窗口**

`soak-verdict.py` 新增 `--since` / `--until`，并且**判定输出里带上它覆盖的窗口** ✓：

`window: since=<file start> until=2026-10-08T10:11:04+00:00  (of 177 rows in the file)`

**重跑（这就是可复现）**：
`python3 scripts/soak-verdict.py --jsonl ec/evidence/soak-phase1-pre-drop-20261008.jsonl --until 2026-10-08T10:11:04+00:00`
→ **175 samples、24.56 h、PASS (13/13)、exit=0** ✓✓，输出存为
`soak-phase1-pre-drop-20261008.verdict.txt` ✓，**原始 JSONL 不动**（原始证据 + 声明窗口 = 诚实的形状 ✓）。

### 25.2 修法二：phase2 的时钟在**声明的稳定点**起算（而不是"跳过热身窗"）

评审建议"跳过一段热身窗"或"等稳定再计时"。我采用后者并把它**声明化** ✓，因为"跳过窗口"有可能
把真失败一起藏掉 ✗：

- phase2 的热身行（第一行 `jerr=26` = 降权激活时崩溃循环的余波 ✓）归档为 `soak-phase2-warmup-20261008.jsonl`
  并附 `.README.txt` 说明**为什么排除是正当的**（那是一次已诊断、已修、已提交的故障的尾巴，不是活故障 ✓）；
- **不删**，所以排除本身也有证据 ✓；
- phase2 时钟从最后一次配置变更稳定后的第一个样本起算：**`2026-10-08T10:31:14+00:00`，`jerr=0`** ✓。

**这条教训值得写进纪律**：`PASS` 从来不是"文件的一个属性"，而是"**一个被声明的窗口**的属性"。

## 26. 契约补上"当前功耗上限"，并由此查出一个更深的语义问题（2026-10-08）

**来源**：GUI 暴露的缺口 —— 面板有"PL W"控件，却**无法显示当前生效的上限**（`ROADMAP §25` 之后我把它写进了待办）。

**契约改动**（`nagi-ipc::typed`）：`Reply::Status` 增加 `limits: Option<LimitsInForce>`（`pl1`/`pl2`）✓。
**执行器**：`Server` 现在真的**跟踪**它施加过的上限（`applied_limits` ✓），并在 `status` 里如实报告 ✓ ——
之前 `ctx.desired_limits` 从构造起就是 `None` 且**永不更新** ✓，所以若直接把上下文报出去，那个字段会**永远撒谎** ✓。

### 26.1 一次"差点把测试改坏"的经历（这条比改动本身重要）

我顺手把 `reset` 改成"不重新施加自定义上限"（把 `Reset` 当作上限的**撤销** ✓），理由写在注释里、看起来很合理 ✓。
**已有的契约测试 `reset_and_resume_reapply_the_current_profile` 直接把我拦下了** ✓✓ —— 它钉的是：
`Reset` 与 `Resume` **都必须**重新施加上限 ✓，而这**忠于部署中的 Python** ✓（`SEPL` 会让固件重导出 `0xCA/0xCB`，
所以上限必须重写 ✓）。我那一改**不是修 bug，而是制造了一处与部署行为的背离** ✓，于是撤回 ✓，
并把我新加的测试删掉（它钉的是错的行为 ✓），只留下契约字段这个真修复 ✓。

**留下的教训**：我差点用"改测试让它变绿"的方式掩盖一次背离 —— 拦住我的正是**既有测试** ✓。
这就是"既有测试是行为的记录"那条规矩的价值所在 ✓。

### 26.2 由此查出的真问题：`pl --reset` 不是撤销

既然 `Reset` **重新施加**上限（忠于 Python ✓），那么 CLI 里把 `pl --reset` 映射到 `Reset`（帮助文本写着"撤销"）
**并没有撤销任何东西** ✗ —— 它只是**再写一遍同一个上限**。这是**先前就存在的语义问题**，不是我这轮引入的，
而且它一直**不可见**（因为上限从不被上报 ✗）；**现在它可见了** ✓✓ —— 面板与托盘都会明说当前生效的是什么 ✓。

**当前能真正撤销的方式**：`applied_limits` 是**执行器内存里的** ✓，所以**重启执行器**会忘掉它 ✓，之后一次换档/`reset` 就会把 `0xCA/0xCB` 交还固件 ✓。

**因此本轮的选择是**：不去改这个语义 ✗（那是与部署行为的背离 ✓），而是**把状态变可见** ✓ —— 操作者可以**看到**是否有自定义上限生效，
而不是靠记忆猜 ✓。真正的修法（给"撤销"一个自己的请求，或让 `pl --reset` 映射到别的东西）需要**先决定**
它是否也要改变部署中的 Python 行为 ✗ —— 那是一次独立的、有意的决定 ✓。

## 27. 一次**假阳性**：看着像验证过了，其实走的是兜底路径（2026-10-08）

补完 `limits` 字段后我重开面板截图 ✓，看到 `PL cap    firmware default (no custom cap in force)` ✓ —— **看起来**字段生效了 ✓。
随后我顺手直接问执行器要 `status`：

`keys: ['authoritative', 'fan', 'mode', 'ppd', 'ppd_error', 'profile_config', 'reply']` —— **没有 `limits`** ✗✗

**已安装的执行器二进制早于契约改动** ✓（我构建并测试了库 ✓，却从未重建/重装执行器 ✓）。
于是面板那句"firmware default"其实是 **`status.get("limits")` 返回 `None` 的兜底分支** ✗ ——
**就算真有限速在上，它也会照打同一句话** ✗✗。也就是说：**那次"肉眼验证"看着对，其实什么都没验证到** ✓。

修法：重建 + 重装执行器 + 重启 ✓ → 真机上字段出现 ✓（`keys` 里有 `limits` ✓，值 `null` = 真话 ✓），
面板这才是在读真字段 ✓；顺带确认重装没破坏降权（执行器仍是 `nagi-hw`、`CapEff=0` ✓）。

**这条与前面几次同源，所以写成了操作纪律**：**Rust 改动 ≠ 已部署** —— 不重建、不重装、不重启，跑着的系统仍是旧二进制 ✓。
这已经是第三次：① fd 降权的 `run_as`（旧二进制**自己说了**"not implemented" ✓）；② 本次 `limits`（**兜底冒充成功** ✗，最危险的一种）；
③ E1 切换当时。**结论**：声称行为前要**查部署物本身**（live 回复里的字段、已安装二进制里的字符串、运行进程的 `CapEff`），
而且**绝不让兜底路径充当"功能可用"的证据** ✓。

## 28. 名字去掉数字：**SV Power Utility**；GUI 简约化；三个可见性缺陷（2026-10-08）

### 28.1 命名：`sv1*` → **`sv*`**（项目全称 **SV Power Utility**）

**理由（用户提出，我采纳并拍板）**：目标不是"只服务 SV1"，而是**尽量覆盖 SV1–SV9 / 整个 SV 系列**，
未来甚至由**用户上传实测配置**来扩机型 ✓。那就**不能把数字写进名字** ✓ ——
数字会变成"只支持这一代"的承诺 ✗，而这个项目**已经具备**扩张的结构：
平台表是**我们自己的数据源** ✓（这正是 `§21` 债务 D1 的修复 ✓✓），
所以"支持新机型"= **加一条表项** ✓，不是改代码 ✓ —— 与"用户上传配置"的设想天然吻合 ✓。

| 角色 | 名字 |
|---|---|
| 项目全称 | **SV Power Utility** |
| 治理器 / EC 执行器 | `svd` / `sv-ec` |
| CLI / 托盘 / 面板 | `svctl` / `sv-tray` / `sv-panel` |
| 单元 / socket | `sv.service` · `sv-ec.service` · **`/run/sv/control.sock`** |

**GUI 两个产物已经按新名落地** ✓（`sv-panel`、`sv-tray` + 启动器与自启动条目 ✓）；
**服务/单元/socket 仍是 `nagi-*`** ✗ —— 那一次整体改名**仍未执行**（会让 soak 重启 ✓，见 `§25` 的纪律 ✓）。

### 28.2 GUI 简约化：一个大数字，一句人话，两个按钮

用户反馈"**太极客了，越简约越好**" ✓ —— 这是设计口味，以用户为准 ✓✓。改法是**折叠而不是删除** ✓：

- **正面**：一个**大号封装温度**（`45 C` ✓）、一句状态人话（`automatic, quiet` ✓，不再暴露 `auto:quiet` 这种协议词汇 ✓）、
  一条极简趋势线、**两个按钮 Quiet / Cool** ✓；
- **`> Details` 折叠**后面：5 路 EC 传感器、电源档、功耗上限、执行器/哨兵健康、手动转速与 PL 控件 ✓
  —— 需要时都在，不需要时看不见 ✓；
- 原来那些说明段落**降级成 tooltip** ✓（`0 = 交还自动治理`、`3-20 W 越低越凉越慢` ✓）。

### 28.3 三个缺陷（都由"去机器上看"发现，读代码看不出来）

| # | 现象 | 根因 | 修法 |
|---|---|---|---|
| 1 | 用户"看不到面板和图标" | **托盘根本没在跑** ✗ —— 我只装了自启动 ✓，而它**只在下次登录生效** ✓；我却没当场起起来 | 立刻启动 ✓ + 刷新 KDE 菜单缓存（`kbuildsycoca6` ✓）+ 启动器三主分类会重复出现 → 简化为 `Settings;` ✓ |
| 2 | 简约版面板**启动即死** ✗ | 我把信号名写成 `window-state-change` ✗，而它**不传 event 参数** ✓ → 处理函数抛异常 → PyGObject **中止整个应用** ✓（输出里就是 `unknown signal name` ✓） | 改回 `window-state-event` ✓ |
| 3 | （上一轮）"字段生效了"的假象 | 兜底路径冒充成功 ✓（`§27`） | 查部署物本身 ✓ |

**"看不到图标"这一条尤其值得记**：我**装好了却没启动**，等于把验证和交付都留给了"用户下次登录" ✗ ——
**交付一个可见的功能，就必须让它此刻可见** ✓。

## 29. GUI 第二刀：三档按钮 + 中文自适应（2026-10-08，按用户口味）

用户反馈：**"还是偏冗余复杂，像松下官方 app 一样简洁就行"**、**"曲线真没必要，就是普通办公本"**、
**"选项多了小白乱操作反而影响稳定性"**、**"文字都是英文，配套中文版自适应系统语言"** ✓。我采纳，并且**比用户说的再进一步** ✓。

### 29.1 正面只剩三样：一个温度、一句"自动/手动"、**三个按钮**

- **三档 = 系统电源档位（PPD）** ✓，不是另造一套模式 ✓：**安静 / 平衡 / 性能** 直接调 `powerprofilesctl` ✓——
  与桌面电池小程序**同一个旋钮** ✓✓，所以"小白按错"最多是切换到系统本来就提供的另一档 ✓，**破坏不了稳定性** ✓。
- **趋势线删掉** ✓（用户说得对：办公本不需要）。
- **手动转速与功耗上限从 GUI 里拿掉** ✓ —— 理由不是审美而是**风险**：本机上**功耗上限没有一键撤销** ✓（还回固件的表需要重启执行器 ✓，`§26.2`），
  把它摆在非极客面前是**隐患**而不是功能 ✓。它们仍在 CLI（`svctl pl` / `svctl fan-speed` ✓）。
- 技术细节全部进 **`详情`（默认折叠 ✓）**：传感器、电源档、功耗上限、执行器/哨兵 ✓。

**一个过程教训**：`Gtk.Expander` 在 `show_all()` 之后**会展开** ✗；只调一次 `set_expanded(False)` 不生效 ✗ ——
改成**显示前 + `GLib.idle_add` 各调一次** ✓ 才真的折叠 ✓（截图核对过 ✓）。

### 29.2 三档按钮的**授权边界**（重要且必须说清）

以真实用户点击时，`powerprofilesctl set` 走的是 polkit ✓：
`Not Authorized: org.freedesktop.UPower.PowerProfiles.switch-profile` ——
**需要"活动本地会话"的 polkit 授权** ✓。实测：**root 直接设 rc=0 ✓**；而我**从无会话的 shell 里以 kubuntu 设 → rc=1 被拒** ✗。
**所以这是"我的启动方式"的产物，不是用户点击的产物** ✓：在用户自己的会话里，这就是电池小程序同一调用 ✓。
**诚实边界：我无法在这里验证它** ✗ —— 需要用户在自己的会话里点一下 ✓（失败路径倒是验证过：面板**如实显示失败** ✓，没有假装成功 ✓）。

### 29.3 中文自适应

`LANG`/`LC_ALL`/`LC_MESSAGES` → `zh*` 用中文，否则英文 ✓（一个字典 ✓，零依赖 ✓）。
`--lang` 可强制，便于测试与截图 ✓。中文截图已核对 ✓：`49 C / 自动 / 安静 凉快 性能 / > 详情` ✓。

## 30. 三档按钮真正落地：改走**我们自己的契约**（2026-10-08，修正 §29 的判断）

用户实测反馈：**三个按钮点击无反应、名存实亡** ✗；**从图标启动面板不显示** ✗；
**档位名可能与松下官方不同**；**不要详情，直接展示每档的大意**；**TDP 功率简单无感地摆在温度附近**；**"自动"两字看不懂**。

### 30.1 我上一轮的判断是错的，特此更正

`§29.2` 我把按钮失效归因为"**我的启动方式造成**" ✓，并把它交回用户去验证 ✗。
用户点了 ✓ —— **仍然无反应** ✗，因为**我留下正在跑的那个 panel 实例本身就没有会话** ✓，
polkit 拒的正是它 ✗。**结论：不能把 GUI 的正确性押在 polkit 会话上** ✓✓ —— 这与"是否我的启动方式"无关，
**设计本身就不该依赖它** ✓。

### 30.2 修法：三档走**我们自己的执行器**（无 polkit）

契约新增两项（**加法**，Python 时代的每条命令行为不变 ✓）：
- `Reply::Status.power_mode`：**执行器实际施加的电源模式** ✓（`ppd` 是守护进程报的，客户端直接施加上一档之后两者会不一致 ✗ —— 这才是 UI 该读的那个 ✓）；
- `Request::ClearPowerLimits`：**把 `0xCA/0xCB` 交还固件** ✓ —— 因为 `set-power-limits` **在 Python 语义里没有逆** ✗（`reset` 与换档都会**重写**上限 ✓，`§26.2`），
  所以"设了却撤不掉"是既有缺口 ✓；`clear-power-limits` 补上它 ✓（而不是去改 `reset` 的语义 ✗ —— 那会背离部署行为 ✓）。

**三档的真实差异**（而不是三个名字）：

| 档 | 电源模式 | 功耗上限 | 观感 |
|---|---|---|---|
| **安静** | eco | **6 W** | 最凉最静 |
| **平衡** | eco | 固件自定 | 默认 |
| **性能** | **perf** | 固件自定 | 最强 |

**档位名用系统自己的那三个**（`power-saver / balanced / performance` ✓）—— 正是**用户桌面电池小程序**展示的同一组 ✓✓；
本机**没有** `platform_profile` ✗，所以内核标准命名不可用 ✓（松下官方命名未能查证：搜索服务当时全线不可用 ✗，已如实说明 ✓）。

### 30.3 界面按用户要求再改

- **去掉 `详情`** ✓，把**每档的大意直接显示**在按钮下方（`更省更静 · 默认 · 更强` ✓）；
- **TDP/功率**：RAPL 读数（sysfs ✓，不是 EC ✓，与项目基准同源 ✓）以小字**紧贴温度**显示（`43 C  3.0 W` ✓）；
- **"自动"两字删掉** ✓（用户看不懂 ✓ —— 它既不说明当前档位也不说明风扇策略 ✓）；
- **启动健壮性**：窗口**先建好并显示，再取数据** ✓ —— 慢/失败的 socket 再也不能成为"面板不出现"的原因 ✓（用户报的正是这个 ✗）；
- 补上 `gi.require_version("Gdk","3.0")` ✓（消掉 `PyGIWarning` ✓）。

**验证**：`--dump` 两种语言 ✓（`43 C 3.0 W / > 平衡(默认)` ✓）；执行器重装后**真机**验证 `power_mode` 与三档实际生效（见下）。

### 30.4 又是"看着它"才发现的两个缺陷（读代码看不出来）

| # | 现象（截图里） | 根因 | 修法 |
|---|---|---|---|
| 1 | 功率**不显示** ✗ | `/sys/class/powercap/intel-rapl:0/energy_uj` 是 **`0400 root:root`** ✓ —— **非特权面板根本读不到** ✗（我的 `--dump` 能显示，是因为它以 **root** 跑 ✓✓，又一次"验证环境比真实环境更有权限"的假象 ✓） | 功率改由**执行器**测量并在 `status` 里报出 ✓✓：它本来就是特权侧 ✓，而且**速率**（两个采样 + 时间差）正好需要一个长驻进程 ✓ |
| 2 | 明明在**平衡**，却高亮**安静** ✗ | `active_profile()` 在"执行器施加上限为 eco 且无上限"时用 **PPD 作平局判据** ✗ —— 而 PPD 仍是 `power-saver`（系统档没变）✓ → 判成安静 ✗ | **执行器自己的记录优先** ✓✓；只有它**什么都没施加过**（重启后 ✓）才回退到 PPD ✓ |

**这两条合起来说明一件事**：`status` 里的 `power_mode` 不是装饰 ✓ —— 客户端施加的档位**PPD 不知道** ✓，
所以"现在到底是什么档"必须由**执行器**回答 ✓；而"功率是多少"也必须由**特权侧**回答 ✓。
两者都落在同一个地方 ✓✓ —— 这也是 `E4`（单一数据源）在界面层的样子 ✓。

**验证（真机、走我们自己的契约、无需 polkit）**：
`perf → mode='performance'` ✓；`set 6/6 → mode='power-saver', limits={6,6}` ✓；`reset → 上限仍在`（忠于 Python ✓）；
**`clear-power-limits → limits=None` ✓✓（撤销真的生效了 ✓）**；`balanced → mode='balanced'` ✓。

---

## 31. 独立复核：策略为什么"乱"——一个硬 bug + 分层糊了（2026-10-09，非实现者）

> **来源**：用户报告"策略好像被搞乱了，现在不知道是什么状态"。本记录是一次**独立复核**
> （AI 助手，非实现者），只读取证，**未改任何代码**。
> **结论**：不是"GUI 把策略搞乱了"这么简单。根因有三，**第一条是执行器里的硬 bug，与 GUI 无关**——
> 所以"回退到加 GUI 之前"**治不了**它。

### 31.1 三个根因（全部实测）

**① 执行器从不更新"它想要的曲线"——硬 bug**

`crates/nagi-hw/src/server.rs` 里 **`desired_curve` 出现 0 次**（`grep -c` = 0）✗：
`Server::new(acpi, ctx, …)` 收到的 `Context` 其 `desired_curve` 恒为构造默认值 `Curve::Cool`，
**之后再无任何代码更新它**。

后果：`Request::SetFanProfile` 只更新 **claim**（`claim_for` 用的是**请求里的**曲线 ✓），
却**不更新 `ctx.desired_curve`** ✗ —— 于是任何走 `power_mode_actions(mode, ctx.desired_curve, …)`
的请求（`ApplySystemPowerProfile` / `Reset` / `Resume` / `ClearPowerLimits`）
都会用**陈旧的 `Cool`** 重写 `0x79`，**把治理器的 `quiet` 覆盖掉** ✗。

日志实证（`nagi-hw`，10-09，几分钟内翻覆）：

```
08:39:07  写 0x79 0x00  (cool)   ← 换档/重置用陈旧 ctx 覆盖
08:44:12  写 0x79 0x05  (quiet)  ← 治理器按温度重新决策
08:46:32  写 0x79 0x00  (cool)   ← 又被覆盖
```

**这才是"策略乱"的核心**：曲线在两个决策者之间翻覆，而它们本应是同一个决策者。

**② claim 冒充 truth——状态在撒谎**

执行器 `status` 同时报出三个**与事实不符**的字段（复核时刻实测）：

| 字段 | 报出 | 事实 |
|---|---|---|
| `limits` | `{pl1:6, pl2:6}` | 加负载实测封装功率 **~9.95 W**（真卡 6W 应 ≤6W）→ 上限**早已被冲掉** |
| `fan` | `auto:cool` | 执行器**实际两种都写**（cool/quiet 翻覆） |
| `ppd` | `power-saver` | 系统 PPD 实测是 **`balanced`** |

语义问题：执行器报的是"**我发过什么**"（claim），不是"**现在是什么**"（truth）✗。
一旦 EC 被冲（换档、唤醒），claim 就变成假话，而**没有任何东西去纠正它** ✗。

**③ GUI 绕过策略层——第二个策略源**

GUI 的三档（§30）**直接给执行器下 `power_mode`/PL** ✓（这解决了 polkit 问题 ✓），
但它**绕过了治理器** ✗ —— 于是"温度策略"（治理器）与"用户意图"（GUI）成了**两个平行策略源**，
而不是"意图输入 → 单一策略 → 执行"。

> 注：代码**本意**是对的——`crates/nagi-hw/src/ppd.rs` 写着 "**PPD does not choose the curve**" ✓，
> `Intent` 携带的是**治理器想要的曲线** ✓。偏离发生在**运行时**，不是设计意图。

### 31.2 最优目标架构：单一决策者 + 诚实状态

```
输入（温度 / PPD / 用户意图）
   ↓
【策略】唯一决策者（治理器）—— 决定 曲线 + 功耗上限
   ↓
【执行】哑执行器 —— 校验 + 应用 + 只报真相（读不到 = unknown）
   ↓
EC
```

- **GUI / CLI / agent = 策略的客户端**（表达意图），**不直接驱动硬件**；
- **PPD = 输入**（喂给策略），不是并行写者；
- **状态 = truth 或 unknown**，绝不报陈旧 claim；
- fail-safe / 单写者 / EC 串行 —— 不变。

### 31.3 到最优的路径（**不回退**，五步，按依赖）

| 步 | 做什么 | 治什么 |
|---|---|---|
| **1** | **修 ①**：`SetFanProfile` 时更新 `ctx.desired_curve`（一处） | 停止 cool/quiet 翻覆 |
| **2** | **修 ②**：`limits` 报"实际 / `unknown`"而非"发过的"；`ppd` 用订阅或标 `unknown`；`fan` 与最后写入一致 | 状态不再撒谎 |
| **3** | **修 ③**：GUI 三档改为**策略预设**（治理器认的意图），不再直下 `power_mode`/PL | 消除第二策略源 |
| **4** | 修 CLI 默认 socket（`--socket` 默认仍是死的 `/run/panafanpwr.sock`）→ 读治理器配置 | `status`/`sensors` 可用 |
| **5** | 清 6W 残留（`clear-power-limits` 或重启执行器）+ 负载实测回到 ~10W | 消除卡住的 cap |

**之后**才是已拍板的：改名 `sv`（§28.1 的用户改定）、面板改 Rust（见 `UI-DESIGN.md §6.4`）、
重新 soak（**并声明窗口**，§25 的纪律）。

### 31.4 为什么"回退到 pre-GUI"不是最优

- **① 的 bug 在执行器里，独立于 GUI** —— 回退到 `502c1a0` 它**照样在** ✗；
- 回退还会丢掉**有用的契约**（`ClearPowerLimits` 补上了"设了撤不掉"的既有缺口 ✓）✗；
- 回退源码 ≠ 回退机器：还要重建重部署 + 清 EC 状态（且备份里只有 pre-E1 的二进制）。

→ **回退只能让人"看不见"问题，不能解决问题。**

### 31.5 待拍板（三项）

1. **曲线的唯一主人 = 治理器？**（推荐是；执行器只应用）
2. **用户那三档 = 策略预设？**（即"安静"= 给治理器一个更凉的目标，而不是绕过它写 6W）
3. **状态语义：读不到就报 `unknown`？**（推荐是——宁可说不知道，也别报假的）

### 31.6 与 §26–§30 的关系

- 不改其结论；§26–§30 的**自纠**（如 §27 的假阳性、§30.1 撤回 §29）是好的 ✓。
- 本记录补充的是它们**尚未暴露**的一条：**`ctx.desired_curve` 从不更新** ✗ ——
  它解释了为什么"三档"看起来在打架、为什么 `status` 与实写不符。
