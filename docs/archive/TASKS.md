# 可执行任务清单（2026-10-09）

> **历史/冻结（docs/archive/）**：仅作历史参考；当前实现以代码与 `README.md` 为准。

> 来源：`ROADMAP.md`【下一步】+【已拍板】+ `SKIN-THERMAL.md §12`。**给实现者用**（谁做什么、依赖什么、验收什么）。
> 图例：**P0** = 先做（阻塞其它）；**P1** = 其次；**P2** = 收尾。规模：**S**（<1 天）/ **M**（几天）/ **L**（一周+）。

> **进度（2026-10-09，代码级）**：T1 ✅、T2 ✅、T3 ✅、T4 ✅、T5 ✅、**T6 ✅**（全栈改名 `sv`+部署）、**T7 ✅**（托盘菜单即 UI，RSS 5.1 MB/启动 70 ms，无 GTK/Python）、**T8 ◐ 已实现**（皮肤优先：`skin_first` 门控 `max(skin1,skin2)` vs 三档目标 38/41/44±2 + `quiet` 安全门 `skin_gate_c=45` + 结温/负载 reflex；部署+实负荷验证皮肤≤**42.4 °C**、无 46 越界；**电池包络未实现**（PL 默认关，暂不生效）；稳态反转靠 reflex 收敛中）、**T8c ✅**（实测：`quiet`@5W 比 `cool` 热 **+6.12 °C**；`cool`@10W 皮肤1 已 45.9 °C → `quiet` 安全上限 ≈6W）、**T9 ◐ 已启动**（新 soak.jsonl 自 2026-10-09T06:02Z 起算，24h 后可 verdict）。**T1–T8 已部署**；未提交 git。

## 关键路径

```
T1 ─▶ T2 ─▶ T3 ─┐
T4（独立）       ├─▶ T6 改名 ─▶ T7 面板 Rust ─▶ T9 重跑 soak
T5（独立）       │
T8 热策略（可与 T1–T5 并行，但要先 T1）─┘
```

## 总览

| ID | 任务 | 优先级 | 依赖 | 规模 | 验收一句话 |
|---|---|---|---|---|---|
| **T1** | 修执行器 `desired_curve` 从不更新 | P0 | — | S | 曲线不再翻覆 |
| **T2** | 状态报 truth 或 `unknown` | P0 | T1 | S | 三个字段不再撒谎 |
| **T3** | GUI 三档 = 策略预设（不绕过策略） | P0 | T1,T2 | M | 三档走治理器意图 |
| **T4** | CLI 默认 socket 修好 | P1 | — | S | `status/sensors` 直接可用 |
| **T5** | 清 6W 残留（**已随实测清掉**） | P1 | — | S | 负载实测回到 ~10W（已验） |
| **T6** | 改名 `sv`（全栈） | P1 | T1–T5 | M | 无 `nagi*`/`sv1*` 残留 |
| **T7** | 面板 Python→Rust | P2 | T6 | M | 单二进制、无 GTK |
| **T8** | 热策略 v2（风扇为主 + 门控 quiet） | P1 | T1 | L | 皮肤守约、quiet 不再烫 |
| **T9** | 重跑 24h soak（声明窗口） | P2 | 全部 | S(等) | PASS 可复现 |

---

## A. 修缺陷（P0）

### T1 — 执行器 `desired_curve` 从不更新（硬 bug）
- **做什么**：`Request::SetFanProfile` 成功写入后，**更新 `self.ctx.desired_curve`**（现在只更新了 claim）。
- **文件**：`sv/crates/sv-hw/src/server.rs`（`handle_line` 的 live 分支）。
- **为什么**：否则任何 `ApplySystemPowerProfile`/`Reset`/`Resume` 都用陈旧的 `Cool` 重写 `0x79`，把治理器的 `quiet` 覆盖 → 曲线翻覆（`HISTORY §31.1`）。
- **验收**：连续负载下，换档/重置/唤醒后**曲线不再回到默认 cool**；`sv-hw` 日志**不再出现 cool/quiet 反复交替**；既有契约测试全绿。
- **规模**：S（一处赋值 + 一个测试）。

### T2 — 状态报 truth 或 `unknown`
- **做什么**：`status` 的 `limits` / `fan` / `ppd` **不得报陈旧 claim**——读不到就 `unknown`（`null`）。
  - `limits`：执行器只在**确认施加**后报，否则 `null`；
  - `fan`：与**最后一次实际写入**一致（T1 修好后自然对齐）；
  - `ppd`：用**订阅**（D5 已写但未部署）或标 `null`。
- **文件**：`sv/crates/sv-hw/src/server.rs`、`sv-ipc/src/typed.rs`（字段语义）。
- **验收**：人为制造"EC 被冲"（换档/唤醒）后，`status` **不再报 6W/auto:cool/power-saver 这类假值**；真机 `status` 与 `sv-hw` 日志一致。
- **规模**：S。

### T3 — GUI 三档 = 策略预设（不绕过策略）
- **做什么**：GUI 的"三档"改为向**治理器**表达**意图**（目标温度/包络/电源模式），**不再直接给执行器下 `power_mode`/PL**。
- **文件**：`sv-tray（托盘，无窗口）/sv-panel`（或 T7 后的 Rust 面板）、`sv-ipc/src/typed.rs`（若需新增"意图"命令）、`sv-core/src/governor.rs`（认意图）。
- **依赖**：T1、T2（策略层必须先正确）。
- **验收**：点三档 → **治理器**日志出现对应意图 → 执行器只收到治理器的命令；GUI **不再**直接写 `power_mode`/PL（可用日志/契约证明）。
- **规模**：M。

---

## B. 独立小修（P1）

### T4 — CLI 默认 socket
- **做什么**：CLI 的默认 `--socket` 不再是死的 `/run/panafanpwr.sock`；**读治理器配置**（`/etc/sv.conf`）或指向 `/run/sv/control.sock`。
- **文件**：`sv/crates/sv/src/main.rs`（默认值 / 读配置）。
- **验收**：不带任何参数，`sv status`、`sv sensors` **直接可用**。
- **规模**：S。

### T5 — 清 6W 残留（**已随实测清掉**）
- **状态**：2026-10-09 的 `skin-probe` 冒烟里 `clear-power-limits` 已执行，`status` 现为 `limits: None` ✓。
- **验收**：负载实测封装功率回到 ~10W（已在 `skin-probe` 里间接验证：20W 请求→18.24W）。
- **规模**：S（已完成，仅记录）。

---

## C. 热策略 v2（P1，可与 A/B 并行）

### T8 — 风扇为主 + 门控 `quiet` + 控制律重做
- **做什么**（依 `SKIN-THERMAL §6.4/§12`）：
  1. **门控 `quiet`**：皮肤高或持续负载时**强制 `cool`**，绝不停在 `quiet`（实测 `quiet` @20W → 皮肤 48.23 °C，压 IEC 线）；
  2. **控制律改为"曲线为主 + PL 为辅"**：外环先决定 `quiet/cool`，PL 只做细调（权限 ~4.8 °C vs 曲线 12.9 °C）；
  3. **三档 = 皮肤目标**（38/41/44 °C）+ **EPP/turbo 映射**（能效=power-saver+关 turbo；性能=performance+开 turbo）；
  4. 皮肤缺失 → 回退 v1（封装闭环）。
- **文件**：`sv-core/src/governor.rs`、`sv/src/sensors.rs`（读 skin）、`sv-hw/src/planner.rs`（曲线/PL 动作）。
- **依赖**：T1（否则曲线被覆盖）。
- **验收**（`SKIN-THERMAL §11`）：皮肤落在目标 ± 死区；**全程 skin < 46**；稳态**零方向反转**；`cool` vs `quiet` 的皮肤差显著；电池态不套插值。
- **规模**：L。

### T8c — 补测：低 PL 下 `quiet` 是否安全（支撑 T8 的门控阈值）
- **做什么**：`skin-probe.py --pl 5,10 --fan-check --fan-pl 5 --settle 300`（找到 `quiet` 安全的功率上限）。
- **验收**：给出"`quiet` 在 ≤ ?W 时皮肤 ≤ 目标"的结论，作为门控阈值依据。
- **规模**：S（~20 分钟机器时间）。

---

## D. 收尾（P1/P2）

### T6 — 改名 `sv`（全栈）
- **做什么**：`sv1*`/`nagi*` → `sv*`（crate、二进制、systemd 单元、socket `/run/sv/control.sock`、配置、桌面条目、README）。
- **文件**：全仓 + `/etc/*.conf` + systemd。
- **依赖**：T1–T5（避免改名与修 bug 混在一起）。
- **验收**：`grep -rn 'nagi\|sv1'` 无功能残留；服务/CLI/面板按新名工作。
- **注意**：改服务名/socket **会重启 soak** → 与 T9 一起排。
- **规模**：M。

### T7 — 面板 Python→Rust
- **做什么**：按 `UI-DESIGN §6.4`：Rust 面板（`slint` 或 `egui`）+ `ksni` 托盘；**托盘可选、不默认自启**。
- **文件**：新 crate（如 `sv-tray` / `sv-panel`）；删除 `gui/*.py` 与重复的 `sv1-*` 桌面条目。
- **依赖**：T6（命名）。
- **验收**：**单二进制、无 GTK、无 Python**；冷启动 < 150 ms、RSS < 30 MB。
- **规模**：M。

### T9 — 重跑 24h soak（声明窗口）
- **做什么**：所有改动稳定后，**从稳定点**起算 24h；`soak-verdict.py --since/--until` 声明窗口；结果归档。
- **依赖**：全部。
- **验收**：`soak-verdict.py` **PASS 且可复现**（在归档上重跑）；**勿重犯 `HISTORY §25` 的"混装"错**。
- **规模**：S（等时间）。

---

## E. 债务（P2，随时）

| ID | 债务 | 做什么 | 规模 |
|---|---|---|---|
| **D2** | 充电阈值 80% | 定位 EC 寄存器（需 Windows 侧佐证；拿不到即记"不可及边界"） | 不定 |
| **D3** | 曲线入环 | **已并入 T8**（曲线为主执行器） | — |
| **D4** | 事件流 | `Push::Event` 真投递（被 T2 的"诚实状态"部分需要） | S |

---

## 落地纪律（对每个 T）

1. **先冒烟**：机器改动类脚本/服务改动先小跑（`HISTORY §10.3`）。
2. **先读后写、单寄存器、有回滚**（`DESIGN §1.2`）。
3. **门禁 `GATE_RC=0`** 才算完。
4. **结论要可复现**：在归档/真机上重跑，不靠推断（`HISTORY §25/§27`）。
5. **改服务名/socket = 重启 soak**，与 T9 一起排。
