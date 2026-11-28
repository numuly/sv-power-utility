# CF-SV1 EC 逆向 — 第一轮实测结果

> 这是 EC 逆向的实测/证据记录（2026-10-06）。文中的“待办/open”属于 EC 逆向问题，不是当前产品任务。


- 机器：Panasonic CFSV1-2 / BIOS V2.00L23 / kernel 7.0.0-38
- 日期：2026-10-06
- 工具：`acpica-tools`(acpidump/iasl)、`acpi_call`、`ec_sys`(debugfs, 只读)
- 反编译产物与一次性探测脚本在私有归档仓；本仓只有当前的活采样数据。


## 0. 结论摘要

1. **读路径已打通**：EC 温度 7 路（本机 5 路有效）可通过 `EC50(reg)` 读取，寄存器映射已逐条验证。
   同时内核已暴露其中 5 路为 thermal zone（`SEN1`–`SEN4`、`SEN6`；`SEN5`/`SEN7` 无效未注册）。
2. **"EC 寄存器只写不可读"是错的**：`EC88(0xB5, reg, lo, hi)` 本身就会回读，`EC50`/`EC44` 是通用读法；
   另有 `EC88(0xC0,...)` 特殊读、`EC89(reg)` 直读 EC RAM、`A21B` 任意地址读字节。
3. **风扇转速（RPM/tach）在本机不可观测**：ACPI `_FST` 只回设定值（无 RPM）、`ECRD` 不存在、原始 EC RAM 里没有随风扇变化的字节。
4. **SSDT5 的 MATBIOS 遥测接口（`ECRD/ECWT/CFSP/PENV/TSR1-5` 等）在所有已加载 ACPI 表里都没有定义**，
   `acpi_call` 返回 `AE_NOT_FOUND`——很可能由 Windows 侧驱动/表提供。

## 1. EC 硬件接口（已确认）

EC0 = `PNP0C09`，I/O 0x62/0x66，`OperationRegion (ECR, EmbeddedControl, 0, 0xFF)`。

**邮箱（EC RAM 0x02–0x07）**

| 地址 | 名字 | 作用 |
|---|---|---|
| 0x04 | ER04 | 命令 / 状态（轮询位） |
| 0x05 | ER05 | 寄存器号 / 返回数据 lo |
| 0x06 | ER06 | 参数 / 返回数据 hi |
| 0x07 | ER07 | 参数 / 返回数据 hi |

**通用事务 `EC88(cmd, reg, lo, hi)`**（DSDT:71122）

- `ECST==1`（EC 区域可用）→ `EC87`：把 cmd/reg/lo/hi 写入 ER04..ER07，轮询 ER04 直到非 0 且非 0xFF；
  返回 `(ER07<<24)|(ER06<<16)|(ER05<<8)|ER04`；若 ER04==0xFF → 返回 `0xFFFFFFFF`（超时/无效）。
- `ECST==0` → `EC86`：经 `ASRV(0x11,0x30,...)`（SMI/OS 接口）。

**派生读/写方法**

| 方法 | 定义 | 作用 |
|---|---|---|
| `EC44(reg, val16, extra)` | `EC88(0xB5, reg, lo, hi)` + 对部分寄存器校验回读 | 写/读“按字节寄存器” |
| `EC50(reg)` | `EC44(reg,0,0) & 0xFFFF`；`==0xFFFF` 或 `>=0x1088(150°C)` 丢弃，`<0x0AAC(0°C)` 则替换为 `0x0B10(10°C)`；有效输出范围 [10°C,150°C] | **通用读（温度）** |
| `EC88(0xC0, reg, lo, hi)` | 特殊命令读（0x57/0x5D-0x5F/0x6F/0x76/0x79/0x7D/0x85/0xA8/0xAA/0xBA/0xCB/0xD9/0x3E） | 特殊读 |
| `EC89(reg, default)` | 临时 `EmbeddedControl` 区域 2 字节直读 | **直读 EC RAM（16 位 LE）** |
| `A21B(bufA, bufB)` | `EmbeddedControl` 区域按 `bufA[8]` 地址读 1 字节 | 任意 EC 地址读字节 |
| `EC85(sub, val, extra)` | ASRV 写 / 直写 RAM 位 | 间接写 |

> 读命令寄存器 `reg` 属于 EC 的"命令空间"，**与 EC RAM 偏移不是一回事**；RAM 靠 `ec_sys`/`EC89` 读，
> 命令空间靠 `EC50/EC44/EC88` 读。`EC50(reg)` 内部会先向该 reg 写 0——**对只读温度寄存器安全，对控制寄存器(0x77/0x79…)危险**。

## 2. 温度传感器映射（逐条实测确认）

读法：`EC50(reg)`，单位 deci-Kelvin（`°C = v/10 - 273.15`）。

| 传感器 | `_STR`(ssdt2) | 有效? | EC50 reg | RAM 镜像 | 阈值写 reg (PAT0/PAT1) |
|---|---|---|---|---|---|
| SEN1 | Memory Temperature Sensor | ✅ | **0x66** | 0x88(LE) | 0x67 / 0x68 |
| SEN2 | Skin1 Temperature Sensor | ✅ | **0x60** | 0x94(LE) | 0x62 / 0x63 |
| SEN3 | Skin2 Temperature Sensor | ✅ | **0x61** | – | 0x64 / 0x65 |
| SEN4 | Vr Temperature Sensor | ✅ | **0x70** | – | 0x71 / 0x72 |
| SEN5 | Dgpu Temperature Sensor | ❌ 0xFFFF | 0x9D | – | 0x9E / 0x9F |
| SEN6 | Charger1 Temperature Sensor | ✅ | **0xA1** | – | 0xA2 / 0xA3 |
| SEN7 | Charger2 Temperature Sensor | ❌ 0xFFFF | 0xA0 | – | (0xA4/0xA5?) |

- 内核实际只注册了 5 个 thermal zone：`thermal_zone3=SEN1`、`4=SEN2`、`5=SEN3`、`6=SEN4`、`7=SEN6`；
  `SEN5`/`SEN7` 因读取无效（`0xFFFF`）未注册。各 zone 的 `_TMP` 直接返回 `EC50(reg)`。
- 阈值 `PAT0/PAT1` 是 DPTF 被动散热触发点，`PATC=0x02`、`GTSH=0x14`。
- `_INI` 缓存 `EC62=EC5D(3)`、`EC63=EC61(3)`（读命令空间 0x6F/0x76 的 sel=3），实测恒 0x40，与风扇无关。
- ⚠️ 上表「RAM 镜像」目前仅对 `SEN1(0x88,LE)` 与 `SEN2(0x94,LE)` 做过关联确认，其余 5 路为「–」，
  即**尚未验证**——「逐条验证」严格说只对 `EC50(reg)` 命令空间映射成立，对 RAM 镜像只成立 2/7。

## 3. 风扇（TFN1/TFN2）

- `TFN1`/`TFN2` = `INTC1044`（DPTF Fan），`_STR "Fan 1"`；cooling_device `TFN1` (0..50, ×2=%)。
- `_FST` 返回包 `[Status, PEN1, 0xFFFFFFFF]`：索引 1（Speed）= `PEN1`（设定值，非 RPM），索引 2 恒 `0xFFFFFFFF`；`_FPS` 是静态表。
- **控制**：覆盖 reg `0x77`（0=交回曲线，1-100=%），曲线 reg `0x79`（0x00 cool / 0x05 quiet / 0x02 S0i3）——与上游一致。
- **RPM 不可读**（证据）：
  1. `_FST` 只回设定值；`ECRD`/`CFSP` `AE_NOT_FOUND`。
  2. 原始 EC RAM 无任何字节随"风扇 100%↔释放"交替跳动；
     `0xEE` 看似与占空比线性，但整段会话内**单调递增**（实测 16→18→24→45→61），故非占空比/转速。
     注：其速率并非常数（约 1 次/15.7s → 1 次/9.2s → 1 次/2.3s），更准确的定性是 **EC 事件计数器**，
     而非严格意义的"时间计数器"；交替实验的原始时序数据尚未归档（见 §7）。
  3. 命令空间 `EC61(reg 0x76)`、`EC5D(reg 0x6F)` 与风扇状态无关（sel=2/3 恒 0x40）。
- 结论：本机型/本 BIOS 下，风扇转速不向 OS 暴露。

## 4. SSDT5 = 松下 MATBIOS 遥测接口（Linux 下不可用）

- `SSDT5` 定义设备 `PTID`(_HID `INT340E`)，含 `ECRD(1)/ECWT(2)/ECMD(1)/GTVR` 原语与字段
  `TSR1-5 / PMAX / PPDT / PECH / CPUP / BPWR / B1*/B2* / BMAX / B2ML/H / CFSP(=风扇转速) / PENV(=风扇占空比) / PEC*/PDT*/PRS*` 等。
- **这些名字在任何已加载 ACPI 表里都没有定义**（只有 ssdt5 里的 External 引用 + 调用）；
  acpi_call 对 `ECRD/ECWT/ECMD/CFSP/PENV/TSR1/GTVR` 全部返回 `AE_NOT_FOUND`。
- 含义：SSDT5 是“通用模板”，真正的实现（很可能由松下 Windows 驱动/配套 ACPI 表提供）在本机 Linux 侧缺失 →
  平台功率、砖头功率、电池全分辨率电流、**风扇转速**等富遥测在 Linux 下读不到。

## 5. 与 Windows 软件的关系

- 温度读路径**不需要** Windows 软件（已具备）。
- 若要拿回 `CFSP`(风扇转速)/`PENV`(占空比)/平台功率等 **MATBIOS 遥测**，唯一可能来源就是
  松下 Windows 驱动附带的 ACPI 表（定义 `ECRD/ECWT/ECMD` 与那批字段）。
  可从 Windows 侧用 `acpidump`/RWEverything 导出该表，或反汇编松下驱动包。
- 这是"Windows 软件可能有价值"的**唯一**具体落点。

## 6. 其它

- PL1/PL2 = reg `0xCA`/`0xCB`（SEPL/REPL）；曲线 = `0x79`；P-state/时钟门控 = `0x6F`——与上游一致。
- 未定位：电池充电阈值（80% 限制）的寄存器/方法。
- 复现：
  ```sh
  # 需要 acpica-tools + ec_sys；脚本在私有归档仓
  <sv-legacy>/ec/scripts/ecprobe.py sensors      # EC50 读全部温度
  <sv-legacy>/ec/scripts/ecprobe.py correlate    # RAM ↔ EC50 关联
  <sv-legacy>/ec/scripts/ec_bank.py              # 0xC0 命令空间探测（探索性，可能扰动 EC；非只读）
  ```

## 6b. 自定义 PL1/PL2（本轮重大成果；完整规格见 `docs/sv-spec.md`）

- `EC88(0xB5, 0xCA, PL1, EPLT)` + `EC88(0xB5, 0xCB, PL2, 0)`，**单位 1W**（eco 表值 10 ↔ 实测 9.97W）。
- RAPL 实测（满载封装功率，原始 log `pl-experiment-2026-10-06.log`）：
  1W→3.73 / 3W→3.73 / 6W→5.96 / 10W→9.96 / 12W→11.96 / 15W→14.95 / 20W→17.0；
  `SEPL(1)` 恢复→9.96W。1W/3W 被平台地板 ~3.7W 托底（不锁死）。
- `EPLT = CTN2(1) = 10`，对限值无影响（0/10/30/60 实测同值）。
- **重应用语义**：自定义 PL 只被 `SEPL`(REPL) 覆盖；`SEFM`(REFM)、`SEFD`(REFD) 不动它 → 每次 SEPL/唤醒(WAK) 后需重发。
- 固件表（`IETM.Pxxx`，`CTOK(x)=x*10+2732`）：eco 活跃 10/10；`EC34()>75°C` 降额 PL1=7；
  S0i1(电池) 7/15；S0i3 3/7；perf `0xFF` 无限。
- 命令集（**方法**：静态扫描 `dsl/*.dsl` 的 `EC88 (0x..` 调用点）：只有 `{0x8C,0xB5,0xC0,0xEE}`；控制寄存器无干净读回（唯一读法先写 0）。

## 6c. 挂起/唤醒后的重应用（2026-10-06 实测，G2 结案）

方法：隔离执行层（停 `panafanpwrd-ppd.service`，`sv.service` 保持运行）→ 直写 `PL=5W` /
曲线 `0x00` / `_FSL 10` → 8 线程满载 RAPL 定窗 → `rtcwake -m mem` → 复测。
脚本 `ec/scripts/wak_reapply_probe.py`（归档仓），证据 `ec/evidence/wak-reapply-2026-10-06.log`。

| 量 | 挂起前 | 唤醒后 | 判定 |
|---|---|---|---|
| 直写 `PL=5W` | 4.96 / 4.97 W | 9.96 / 9.96 W | **被 `REPL` 冲回 eco 表值** → resume 后必须重发 |
| `_FSL` 覆盖 10% | 10 % | 10 % | **`REFD` 按 AML 状态保留** → 无需重发 |
| 直写曲线 `0x79` | — | — | 本方法不可观测（行动判据是无条件重写） |

2/2 独立复现（`gap` 5.5s / 23.3s，均 `s2idle`）。
**混淆已排除**：`panafanpwrd-resume.service` 全程 `inactive dead`（未运行）；`sv.service` 全程
`daemon unreachable`（socket 已死）——故 9.96 W 只能来自固件 `WAK → REPL` 链。
**范围 caveat**：本机 `mem` 即 `s2idle`（无 `deep`）；`S4`/休眠**本机不适用**（swap 512 MiB、`resume=0:0`），见 `docs/sv-spec.md:249-252` §9，非缺口。
详见 `docs/ROADMAP.md §7`、`docs/sv-spec.md §5/§9`。
