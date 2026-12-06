# M4 实施计划（ARCHIVED — 见 `ROADMAP §12`）— Rust 特权执行层

> **历史/冻结（docs/archive/）**：仅作历史参考；当前实现以代码与 `README.md` 为准。

> 依据：`nagi-v2/DESIGN.md`（M4 = 既定目标）、`sv-spec.md §10`（M4 执行层契约）、
> 现有骨架 `nagi-v2/crates/nagi-hw`（当前仅 `main` 打印占位）与 `nagi-ipc::typed`（`Request`/`Push`/`FanSpeed`）。
> 本文件是**计划**，未改 `nagi-v2` 任何代码。

> ⛔ **2026-10-06 已归档（ARCHIVED）。不要在本文件里勾选任何条目。**
> 本文件的 24 个未勾选项已被**逐条归并**到唯一计划源 `docs/ROADMAP.md` **§12.1 归并表**（含每条的
> 现状与落点），接下来的工作顺序见 **§12.2（N1–N3）**。
> 本文件保留的价值只剩**施工内容**（动作序列表、平台常量、迁移细节）作为 M4 的参考图；
> 其阶段顺序与勾选清单均已作废。（另注：文中 `nagi-v2/` 为迁移前旧路径，现为 `/root/sv1/sv/`。）

## 现状盘点（只读核对）

- `nagi-ipc::typed` 已定义强契约：`Request::{Status, SetFanProfile{name:Curve}, ReleaseFanSpeed,
  SetFanSpeed{value:FanSpeed}, PowerModes, FanProfiles, ApplySystemPowerProfile{spp:Spp}, Reset, Resume}`；
  `Push::Event(Event)`；`FanSpeed` 校验 0–100。
- `nagi-core::{Curve, Spp, Event}` 已有；`Curve::byte()` 给出 0x79 字节（Quiet=0x05/Cool=0x00）。
- `nagi-hw` 是 bin-only 占位，`cargo build -p nagi-hw --offline` 可编译。

## 目标结构（建议）

```
crates/nagi-hw/src/
  lib.rs        // pub mod platform/planner/acpi/server
  platform.rs   // Sv1 常量 + AcpiAction 枚举 + 纯动作构造器
  planner.rs    // Request -> Plan { actions, reply/note }（纯函数，可单测）
  acpi.rs       // trait Acpi { fn call(&self, expr) } + ProcAcpi + MockAcpi
  server.rs     // 监听 /run/nagi.sock，typed 协议，推送 Event
  main.rs       // 装配：读 config、选平台、跑 server（或 --once/--dry-run）
```
`nagi-hw/Cargo.toml` 增 `[lib]` 与依赖 `nagi-core`。

## 契约映射（Request → ACPI 写）

| Request | SV1 动作（有序、串行） |
|---|---|
| `SetFanProfile{Quiet}` | `EC88(0xB5,0x79,0x05,0)` |
| `SetFanProfile{Cool}` | `EC88(0xB5,0x79,0x00,0)` |
| `ReleaseFanSpeed` | `TFN1._FSL 0` |
| `SetFanSpeed{v}` | `TFN1._FSL v` |
| `ApplySystemPowerProfile{spp}` | `SEFM/SEPL`（见平台映射）+ 曲线写回（`SEFM` 会经 `REFM` 覆盖 0x79） |
| `Reset` / `Resume` | 重应用当前 desired（等价上游 `reset --resume`） |
| `Status`/`PowerModes`/`FanProfiles` | 只读，产生 reply，无写 |

**平台映射（SV1，来自 `sv-spec §10`）**
- power mode：`perf=SEFM(0)+SEPL(0)`；`eco=SEFM(1)+SEPL(1)`；
- spp→mode：performance=perf，balanced/power-saver=eco；
- 每次 `set_power_mode` **先** `_FSL 0`（否则 EC 忽略 0x79），写 `SEFM/SEPL`，**再**写期望曲线。

## 版图（SV1）关键常量

```rust
EC_PATH      = r"\_SB.PC00.LPCB.EC0"
FSL_PATH     = r"...EC0.TFN1._FSL"
FAN_REG_CMD  = 0xB5 ; FAN_REG = 0x79
PL1_REG      = 0xCA ; PL2_REG = 0xCB ; PL_EPLT_ECO = 10
```

## 语义约束（必须编码进去，来自 §10）

1. 控制寄存器 `0x77/0x79/0xCA/0xCB` **无读回** → 只能"声明 + 效果验证"（RAPL/温度）；
   `Observed` 是 claim，不是 fact。
2. 自定义 PL 会在 `SEPL`(REPL)/唤醒(WAK) 后被覆盖 → 若引入 PL 接口，**每次 SEPL/唤醒后重发**。
3. `SEFM` 经 `REFM` 覆盖 0x79 → 换档后重写期望曲线。
4. 写曲线前先释放 `_FSL`。
5. 启动时序：Linux 侧 EC 访问 `t≈3.0s` 就绪；正常 apply `t≈6.6s` 稳定。

## 读/PL 扩展（SV1 专向核心能力，**非"可选"**）

> 定位更新（2026-10-06，见 `REVIEW §12`）：本项目**只做 SV1、专业向**，以"解决 SV1 遗漏问题"为核心；
> **读观测 + 自定义 PL 是超越上游的关键差异化**，属**目标能力**（不再是"第二片可选"）。

- **读观测**（`EC50` 温度、`EC89` RAM、`CEFM/EPLE/PEN1`、`\S0IX/\PWRS`）：纳入 nagi **自有协议**
  （`Request/Reply` 增 `Sensors`）——协议由**我们**定义（legacy 仅迁移桥）。
- **自定义 PL**（`SetPowerLimits{pl1,pl2}`）：纳入，且必须带安全守卫（范围/单步/秒级回滚）。
- 实现顺序：**写路径先跑通** → **立即落读观测** → 再落 PL 控制（每步影子 + 可回滚）。

## 落地节奏（建议）

1. 影子：`nagi-hw --dry-run` 只决策（planner）不写；与上游 `reset` 对拍。
2. 接管：`nagi-hw` 跑 `/run/nagi.sock`，`nagi` 指向它；上游 Python 退役但保留回滚。
3. 读观测 + PL 控制：**紧随写路径**落地（核心差异化，见上）。

## 验收

- `cargo test -p nagi-hw`：planner 映射与 `AcpiAction` 序列的纯单测（MockAcpi 记录调用）。
- `cargo clippy`/`mypy`（若共享）；`forbid(unsafe_code)`。
- 影子对拍：`nagi-hw --dry-run` 决策序列 == 上游 `panafanpwr` 的实际动作（在若干 spp 切换下）。

## 待你/审阅决定

- 是否批准本计划？
- `nagi-hw` 是否**直接自定协议**（legacy 仅迁移桥）？（建议是）
- Stage 1（G1–G7）优先级是否按 `REVIEW §12.4` 建议（G2→G1→G3/G4→G5→G6/G7）？

---

## 阶段化落地检查表（SV1 专向版，审阅方重写 2026-10-06；对应 `REVIEW §12`）

> 定位：**只做 SV1、专业向、超越上游**；**不反哺上游**。每阶段可停、可回滚。

### Stage 0 — 重定义
- [ ] 冻结 `sv-spec.md` v1（补 W3 caveat；修 X1：`nagi-hw/Cargo.toml` 与 `DESIGN.md §13` 一致）
- [ ] 写 **capability matrix**（上游能力 ⊇ + SV1 独有 3 项）
- [ ] 写 **基准脚本**（同散热比噪声 / 同噪声比温度 / 续航）
- [ ] **自有 SV1 知识**：机型/表值入本地数据源（不依赖上游再生成）
- [ ] 取消反哺上游：`upstream-patches/` 仅作档案，**不发送**

### Stage 1 — 专向逆向（G1–G7；按 `REVIEW §12.2`）
- [ ] **G2 真挂起/唤醒实测**（`WAK` 重应用：曲线/PL/覆盖是否被重写）
- [ ] **G1 自定义 PL 边界**（`0x00` 语义、`EPLT`、PL1/PL2 完整矩阵）
- [ ] G3 充电阈值 80%（先 Windows 侧佐证）
- [ ] G4 曲线 `0x0D+` 全扫
- [ ] G5 冷启动窗口边界（`pl-early-test`）
- [ ] G6 `TFN2` 映射；G7 SV1 内 SKU/BIOS 差异
- [ ] G8 记录"不可及边界"（RPM / MATBIOS）

### Stage 2 — 自研执行层 `nagi-hw`
- [ ] 拆 `lib.rs`（`platform/planner/acpi/server`）+ `main.rs` 装配
- [ ] **自有 typed 协议**（legacy 仅迁移桥）
- [ ] 顺序：**写路径先跑通**（既有契约）→ **立即落读观测** → 再落 **PL 控制**
- [ ] 语义约束编码：`SEFM` 覆盖 `0x79` → 换档后重写曲线；写曲线前 `_FSL 0`；
      PL 被 `SEPL`/`WAK` 覆盖 → 需重发
- [ ] 影子 → 双写对拍 → 接管；`panafanpwrd` 可秒级拉起
- [ ] 门禁：`cargo test/clippy`、`systemd-analyze security` 不弱化、回滚 < 60s

### Stage 3 — 下一代能力
- [ ] **热-功耗联合治理**：温度/噪声约束下动态调 `PL1/PL2` + 曲线 + 转速
- [ ] 遥测/事件；电池保养（G3 打通后）

### Stage 4 — 接管与证明
- [ ] 退役 `panafanpwrd`；≥24h soak
- [ ] **基准证明优于上游**（可复现证据归档）

### 止损
- [ ] 影子对拍不达标 → 停在 M1–M3（现状可用）
- [ ] 接管后热包络劣化 → 热哨兵自动回滚
