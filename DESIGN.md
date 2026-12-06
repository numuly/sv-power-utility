# sv v2 重构设计文档

> **历史设计文档（2026-10-05/06）**：当前实现以代码和 `README.md` 为准；本文不再维护运行时状态。

> **2026-10-27 改名**：组 `panafanpwr` → `sv-ctl`，执行器的 profile 配置文件
> `/etc/panafanpwrd.conf` → `/etc/sv-profiles.conf`。下文出现的这两个旧名仅作历史/上游引用。

> 温度驱动的风扇曲线治理器（Panasonic CF-SV1）+ 其特权执行层的重构设计。
> 历史状态：设计草案（2026-10-05，终审修订版）；**2026-10-06 决策更新：M4 由"推荐不做"改为既定目标，见 §13**
> 上游：`https://git.sr.ht/~szern/panafanpwr`（v0.3.3，本机打了 socket 权限补丁）

> **修订说明（AI）**：§13 及 §0/§1.2/§3.2/§4.7/§5/§6/§8/§11.5/§12-D 的 M4 定位更新，
> 由 AI 助手（OpenCode · DeepSeek V4.1 Flash）于 2026-10-06 依据 EC 读路径新证据与用户决策修订。
> 全部改动见文末「修订记录（AI）」。
>
> **代码已重构（2026-11-09，round 30）**：`sv-core` 的运行时状态拆成 `fan`/`pl`/`curve`/
> `policy_state`/`publish_state`/`sensor_runtime` 六个控制器，`engine::Daemon` 做 `STEPS`（16）步编排。
> 本文仍是**设计史**（含已删除类型的描述），结构以 `AGENTS.md` 与代码为准。
>
> **§7.0 落地清理（2026-10-11）**：本文在设计阶段列出的若干**预留/示例类型**已在代码中删除——
> `Event`、`Push`、`Fact`、`Belief`、`WriteOnly`、`Transition`，以及纯函数 `step()`（连同其
> Python oracle 对拍）。它们从未被生产消费（或已被 `plan_action` + 非对称心跳取代）。
> **以仓库代码为准**；下文对它们的描述保留作设计史。

---

## 0. TL;DR

> **历史**：本节及下文是 2026-10 的设计史；当前行为以代码和 `README.md` 为准。

- **不要**把 sv 逐行翻译成别的语言。现有实现的真正缺陷不是 Python，而是
  **一个只写寄存器（0x79）造成的"盲重写"启发式**，和 **特权/非特权边界没有被显式建模**。
- **语言选型：Rust 单一语言。** 明确否决 Go（无 sum type）、C/C++（安全倒退 / 无收益）、
  **C+++Rust 混合（多一条 FFI 边界，零能力增益）**。
- **架构选型：保留"特权执行层 / 非特权治理器"双进程特权分离（方案 A）。**
  **落地节奏：M1–M3 先只重写治理器；M4（执行层 Rust 化 = 替代上游 `panafanpwrd` 的 SV1 部分）
  已由"独立决策、推荐不做"改为既定目标**（2026-10-06，见 §13）；风险与上游同步策略按 §11 框定。
  契约从"命令 + 盲轮询"升级为"命令 + 生命周期/换档事件"——但 **事件是触发器，不是事实**
  （**0x79 只写不可读这一点在 EC 读路径打通后依然成立**，`Observed` 的 `Quiet/Cool` 只是**声明(claim)**；**心跳重写不可删**）。
- **落地方式：影子灰度。** 新实现先只决策、不写寄存器，对拍通过再接管。
- **关键判断**：Rust 对 Python 的**内存安全是平局**（Python 已安全），唯一增量是
  **类型/协议安全**；资源效率收益**不可观测**。**若目标是"安全 × 成本"，现状 Python 更优**；
  Rust 的合理动机只有"**我要用 Rust 拥有并重做它**"。优劣势详见 §10；六项劣势**无法全部修掉**，
  残余风险与工程框定详见 §11。
- 本机已具备所需全部离线依赖（`zbus 5.19 / serde / anyhow / thiserror / rustc 1.93`），
  重写不需要联网。

---

## 1. 现状与硬约束

### 1.1 当时现状（2026-10 实测；当前以代码与 `README.md` 为准）

| 组件 | 路径 | 语言/规模 | 特权 | 资源 |
|---|---|---|---|---|
| 治理器 sv | `/usr/local/bin/sv.py` | Python 398 行，仅 stdlib | **非特权**（`User=sv`，`CapEff=0`，seccomp） | CPU ~0.03%，RSS 13.8MB |
| 执行层 panafanpwrd | `/usr/local/bin/panafanpwrd` | Python 1406 行，`jeepney`+`asyncio` | **root** | RSS ~27MB |
| 控制通道 | `/run/panafanpwr.sock` | JSON-over-UNIX，0660 `panafanpwr` 组 | — | — |
| 系统档位来源 | `org.freedesktop.UPower.PowerProfiles` | D-Bus system bus | — | — |
| EC 访问 | `/proc/acpi/call`（acpi_call 模块） | 写字符串 + 读结果 | root | — |

调用链：`sv → socket → panafanpwrd → {PPD(D-Bus), /proc/acpi/call}`。

### 1.2 不可动摇的硬约束（来自源码与实测标定，见 `panasonic-cf-sv1` skill）

1. **0x79（固件曲线）只写不可读。** daemon 的 `status.fan` 只是"最后一次命令的回显"，
   不代表 EC 实际寄存器。任何"写完回读校验"的方案都不成立。
   > 2026-10-06 补充：EC **其他**读路径已打通（温度 `EC50(reg)`、EC RAM `EC89`/`A21B` 等，见
   > `docs/FINDINGS.md`），但**命令寄存器 0x79 仍不可读**、**风扇转速（RPM）亦不可读**
   > （`_FST` 只回设定值 `PEN1`）。故本约束**不变**；新读路径只提供"只读遥测"，不能确证曲线。
2. **REFM/SEFM 换档会用该档固件默认覆盖 0x79**；只有当配置里该档显式写了 `fan_profile`，
   daemon 才会在换档后重写。`ExecStopPost` 与周期性重写是补偿手段。
3. **_FSL(0x77)≠0 时 EC 忽略 0x79 写入**；所以写曲线前必须先 `fan-speed 0` 释放。
4. **EC 冷启动早期** 的 0x79 写入会返回成功却被 EC 自身 init 覆盖（需开机后补写）。
5. **EC 始终是曲线的执行者**；历史教训：自定义动态转速（PID 直调 0x77）会引入竞态，已回退。
   本次设计**不重开**该路径。
6. **fail-safe 方向 = 更凉**：基线 cool；组件崩溃后机器不会比 cool 更热。
7. **硬件访问必须串行、且一次 apply 序列内不得交错**（上游靠单线程事件循环 + apply 期间不 await 保证）。

### 1.3 现状的真实痛点

| # | 痛点 | 根因 | 代价 |
|---|---|---|---|
| P1 | 治理器"盲重写"：bootstrap@45/180s、非对称周期 300/1800s、resume 强制、`profile_of→unknown` | 0x79 不可读 + 无法观测 REFM 何时覆盖 | 大量注释/分支；偶发写失败只能下一轮补 |
| P2 | 两进程靠 JSON 协议，无类型约束 | 动态语言 + 字符串事件 | `check_protocol` 手工握手；协议漂移静默跑错曲线 |
| P3 | 特权边界"意外存在"而非显式设计 | 历史上是"Python 顺手拆的" | 沙箱/属主/ExecStopPost 分散为 drop-in 补丁 |
| P4 | 双份 Python 运行时 + jeepney | 语言 | RSS ~41MB、两个解释器攻击面 |

**P1 才是核心。** P2/P3/P4 主要靠"统一语言 + 显式契约"解决；P1 只能被**部分**削弱
（事件提前触发 + 显式 claim 模型），**心跳兜底不可去**（见 §4.2/§4.3）。

---

## 2. 语言与实现技术选型

### 2.1 决策矩阵

| 维度 | Python(现状) | **Rust** | Go | C++ | C++ + Rust 混合 |
|---|---|---|---|---|---|
| 内存安全 | ✅ | ✅ | ✅ | ❌ | ⚠️（C++ 侧失守） |
| 类型/协议安全（sum type、穷尽匹配） | ❌ | ✅✅ | ❌ | ⚠️ | ✅（Rust 侧） |
| 无解释器 / 静态二进制 | ❌ | ✅ | ✅ | ✅ | ✅ |
| 运行时足迹 | 高（10MB 起） | 极低 | 中（GC/线程） | 极低 | 极低 |
| D-Bus / systemd 生态 | ✅(jeepney) | ✅(zbus) | ⚠️ | ✅ | ✅ |
| FFI 缝隙风险 | — | 无 | 无 | — | ❌ 有 |
| 构建/维护复杂度 | 低 | 中 | 中 | 高 | **很高（双工具链）** |
| 相对现状的收益 | 基准 | **高** | 中 | 低/负 | 低/负 |

### 2.2 结论

- **Rust**：唯一同时满足"内存安全 + sum type 穷尽匹配 + 静态二进制 + 无 FFI 缝"的选项。
  关键是它允许 `#![forbid(unsafe_code)]`——本系统的所有硬件交互（`/proc/acpi/call`、
  sysfs、socket、zbus）**都是安全 Rust 能表达的**，我们自己的 crate 不需要一行 `unsafe`
  （外部依赖内部仍可能含 `unsafe`，见 §11.3(c)）。
- **Go**：可行但不优。缺 sum type 恰好打在这个状态机的命门上；GC 与 runtime 线程对
  常驻守护进程是纯开销；systemd/D-Bus 生态弱于 zbus。
- **C / C++**：唯一可能出现 C++ 的地方是"直接 EC 端口 I/O 绕过 acpi_call"——那需要
  内核模块（C），而 `acpi_call` 已经存在且被上游依赖。除此之外 C++ 没有任何落点。
- **C++ + Rust 混合**：**不推荐**。详见 §2.3。

### 2.3 为什么否决 C++ + Rust 混合

混合的唯一正当理由是"复用一份已有的、必须用 C++ 的硬件库/ABI"。本系统**不存在**这样的库：
上游是 Python，EC 访问是字符串写 `/proc/acpi/call`，D-Bus 有原生 Rust 客户端。硬做混合会：

1. 引入一条 **FFI 缝**——Rust 的安全保证在 `extern "C"` 边界终止；把 EC/ACPI 这种
   最敏感的写放进去，等于把刚去掉的风险请回来。
2. 增加 **双工具链 / 双构建系统 / C++ ABI 兼容** 的长期维护成本（静态 musl 链接 C++ 尤甚）。
3. 对**零**能力增益（不更快、不更安全、不更简单）。

> **若坚持**要引入 C++，唯一可接受的形式是：C++ 作为一层**已被独立审计**的
> `extern "C"` 薄垫片，且**仅**用于某个确实已存在的 C/C++ 库；本系统当前没有这样的库，
> 因此不设该边界。文档其余部分按纯 Rust 设计。

---

## 3. 目标架构

### 3.1 设计原则

1. **最小特权**：复杂/易变的策略（治理器）跑非特权；只有"往 EC 写字节"这一件事跑特权。
2. **显式契约**：角色间用强类型命令 + **事件触发器**，取代字符串 JSON + 盲轮询；
   但**事件不是事实**（见 §4.3）。
3. **不可观测为一等公民**：`Unknown` 是类型系统里的显式状态，不是注释里的约定。
4. **fail-safe 优先**：任何路径的默认方向都是"更凉"。
5. **状态仅在内存**：进程重启即回到安全基线（不落盘），避免陈旧状态。

### 3.2 组件划分（方案 A：双进程特权分离）

```
┌─ sv (非特权, User=sv, seccomp, CapEff=0) ─────────────────────────────┐
│  sensors ──▶ governor(纯状态机) ──▶ ledger(内存)                          │
│                    ▲      │                                               │
│         events ────┘      └──▶ client ──▶ unix socket                     │
└───────────────────────────────────────┬───────────────────────────────────┘
         │ M1–M3: /run/panafanpwr.sock（现有 JSON 协议，兼容 client）
         │ M4   : /run/sv/control.sock（强类型 Request/Event）
┌─ panafanpwrd (root, 上游 Python；M4 既定替换为 sv-hw，见 §13) ──▼───────┐
│  server ──▶ executor(串行化) ──▶ ec(acpi_call) ──▶ /proc/acpi/call        │
│  ppd(jeepney/zbus) ──▶ 只读观测：status 里报 ppd/ppd_error（不驱动策略）  │
└───────────────────────────────────────────────────────────────────────────┘
```

**为什么保留两个进程（而不是合并成一个 root 进程）？**
现有拆分提供了正确的**特权分离**：复杂的策略代码在沙箱里、以 `CapEff=0` 运行；
只有极小的执行层持有 root。合并成一个 root 守护进程会让"最容易出 bug 的策略代码"
获得 root，是安全倒退。

**方案 A 只规定"双进程特权分离"，不规定执行层用什么语言。**
- M1–M3：只重写治理器，执行层**保持上游 Python 不动**（复用现有 socket 协议）。
- M4（**既定目标**，2026-10-06 更新）：把执行层换成本设计里的 `sv-hw`——即 **Rust 化上游
  `panafanpwrd` 的 SV1 部分**。范围/融合形态/迁移见 §13，风险见 §11。

### 3.3 备选方案 B：单特权二进制（仅在你明确接受风险时）

一个 root 进程内用 seccomp/权限收窄 + `#![forbid(unsafe_code)]` 兜底。省掉 socket 与
第二份二进制、部署最简单；代价是策略代码带 root。**默认不选**，仅作降级路径记录。

---

## 4. 关键设计

### 4.1 领域模型（类型即文档）

```rust
// sv-core::model
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Curve { Quiet, Cool }              // 我们要求 EC 采用的曲线（0x05 / 0x00）

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Observed {                          // 执行层的**声明(claim)**——概率性，非 EC 确证
    Quiet, Cool,                             // 声称"我让它处于 X"；可被 REFM 静默推翻（见 4.3）
    Manual(NonZeroU16),                      // _FSL=N>0，用户接管（0 **不算**，见 4.3）
    Unknown,                                 // auto / override:0 / 协议不符
}

// "执行层上次写了什么"只是**提示(hint)**，不是**事实**（0x79 只写不可读，见 §12-E B1）：
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct LastWrite { pub curve: Curve, pub at: BootTime, pub cause: WriteCause }

// 治理器**内部**的状态迁移（用于日志/审计），与"执行层→治理器"的 Event 是两码事：
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transition { ToCool, ToQuiet, QuietStart }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict { Apply(Curve), Reassert(Curve), Yield, Noop }  // 本轮对曲线该做什么

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {                             // 执行层 → 治理器（部分削减 P1，非替代心跳）
    Wrote { curve: Curve, at: BootTime, cause: WriteCause },
    ProfileChanged { spp: Spp, applied_curve: Option<Curve>, at: BootTime },
    EcInitialized,                           // 冷启动窗口结束 / 执行层重启
    ManualOverride { speed: NonZeroU16 },    // 与 Observed::Manual 一致，0 不在此列
    ManualReleased,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WriteCause { Bootstrap, Reconcile, Reassert, Resume, ProfileChange, Startup }
```

**要点（勘误 B1 的正确修法）**：`Observed::Quiet/Cool` 是执行层的**声明(claim)**，
**不是 EC 确证**——0x79 只写不可读，声明随时可能被 REFM/WAK 静默推翻。声明的正当用途
**只有一个**：`claim == desired` 时**抑制本轮的立即写**（否则会每 5s 无脑写一次），
**绝不能**关闭心跳重写；`Unknown` 则一律触发写。这正是现状 Python 的隐含语义
（`profile_of()` 信任 `auto:<name>`、不信 `auto`/`override:0`），本设计只是把它**显式化**，
防止后人把 claim 误当 truth。**注意：把 claim 全部删掉（只留 Manual/Unknown）是过度修正，
会导致每轮都写寄存器——不要那样做。** 若用 Rust 的类型系统把 claim 与 truth 彻底分开，
见 §10.1。

### 4.2 治理器：纯状态机 + 写入账本

治理器保留现状的策略语义（非对称滞回、噪声死区、持续时间窗），但：

- 是**纯函数**：`fn step(&mut Ledger, sample: Sample, now: BootTime) -> Vec<Transition>`；
  `fn plan_action(observed, desired, boot, external) -> Verdict`。
  `Sample` 是纯数据（温度、观测曲线、事件），可离线重放。
- **`Ledger`（内存）取代散落启发式**：

```rust
pub struct Ledger {
    desired: Curve,                   // 当前策略期望
    cold_since: Option<BootTime>,     // 连续"未过热"计时基准
    last_write_ok: Option<LastWrite>, // 上一次**调用成功**的写入（勘误 B4：不是"EC 已接受"）
    bootstrapped: bool,               // EC 冷启动补写是否已做（绑定 EC 生命周期，勘误 B6）
    startup: BootTime,
}
```

**参数（沿用现状，可配置）**：`HIGH=50`、`LOW=40`、`RESET_BAND=3`、`QUIET_HOLD=180s`、
`INTERVAL=5s`、`GAP_RESET=30s`、`REASSERT_COOL=300s`、`REASSERT_QUIET=1800s`、
`BOOTSTRAP_AT=[45s,180s]`。

**转移表**（`step` 的 spec，供移植与测试）：

| 条件 | desired | cold_since | Transition |
|---|---|---|---|
| `t ≥ HIGH` | `Cool` | `None` | 若原非 Cool → `ToCool` |
| `t ≤ LOW` 且 desired==Quiet | Quiet | 不变 | — |
| `t ≤ LOW` 且 cold_since==None | 不变 | `now` | `QuietStart` |
| `t ≤ LOW` 且 `now-cold_since ≥ QUIET_HOLD` | `Quiet` | 不变 | `ToQuiet` |
| `LOW < t < LOW+RESET_BAND` | 不变 | **不变（噪声死区）** | — |
| `t ≥ LOW+RESET_BAND` | 不变 | `None`（中断冷计时） | — |
| 无温度传感器 | 不变 | 不变 | 跳过（按危险方向处理重写周期） |

**动作判定**（`plan_action` 的 spec）：

```
if observed == Manual(_)        -> Yield                    // 用户手动，让位
if bootstrap_pending            -> Apply(desired)           // 冷启动补写，无视 observed
if external(ProfileChanged|EcInitialized|Resume|periodic_to) -> Reassert(desired)
if observed != desired          -> Apply(desired)           // 含 Unknown：Unknown 恒 != desired
else                            -> Noop                     // claim==desired：暂不写，交给心跳
```

> 手动覆盖遇上 bootstrap 点时：消费该点并 Yield（不补发），语义同现状，避免用户清掉
> override 后"半夜"延迟触发一次补写。

**事件的作用边界（勘误 B2）**：`external` **新增**了 `Event::ProfileChanged` /
`Event::EcInitialized` 两条**提前**触发路径。但**心跳重写必须保持现状强度**
（300/1800s），因为事件流覆盖不到：REFM/WAK 等**固件侧**覆盖不经执行层；
以及执行层重启与治理器重启不同步。所以事件是"**触发器**"，不是"**事实**"，
更**不是**心跳的替代品——P1 只被**部分**削弱。

### 4.3 可观测性模型（事件按可信度分三档，勘误 B1）

执行层无法回读 EC，因此 status 只暴露两类东西——**执行层的声明(claim)**（曲线/手动），和**写入提示**：

```rust
pub struct HwStatus {
    pub mode: PowerMode,
    pub spp: Option<Spp>,
    pub observed: Observed,            // 执行层 claim：Quiet / Cool / Manual / Unknown
    pub last_write: Option<LastWrite>, // 提示，不是事实
}
```

事件按**可信度**分三档：

| 事件 | 可信度 | 说明 |
|---|---|---|
| `EcInitialized` | **高**（生命周期自陈） | 执行层确实重启过 ⇒ 触发冷启动补写（B6 修正点） |
| `ProfileChanged{spp, applied_curve}` | **中**（"我发起了换档"） | 可用于**提前**重写；但 REFM/WAK 等固件侧覆盖不经此事件 |
| `Wrote{curve, cause}` | **低**（仅是调用成功） | 只更新 `last_write_ok` 提示，**绝不**据此认定 EC 状态 |

- `auto`、`override:0`、协议不符 → `Unknown`（→ 一律触发写）。
- `override:N`（**N>0**）→ `Manual(NonZeroU16)`；`0` 明确归 `Unknown`（不是手动，不 yield）。
- `claim == desired` → 抑制**本轮**立即写（避免每 5s 无脑写），但**绝不抑制心跳**。
- `Wrote` 只更新 `last_write_ok` 提示，**永不**据此判定 EC 状态。
- **心跳重写（300/1800s）是主机制，不可删**；上述事件只是在它之上**提前**触发一次。

> **`status.limits`（`pl1`/`pl2`）同属写入提示，不是 EC 真值。** 它是执行器**最后一次**
> `set-power-limits` 的声明；固件在 `WAK`/`SEFM`/`SEPL` 时会重推导 `0xCA/0xCB`，而执行器的声明**不会**
> 随之更新（所以 `pl1=3` 与实测 ~26 W 能同时出现，`docs/archive/BENCHMARK.md §7`）。治理器的兜底是 `docs/OWNERSHIP.md`
> §2.4 的 **CEFM/EPLE 漂移检测 → 当拍重断言**，把外部写者的 clobber 窗压到 **≤1 tick**；`pl_reassert`
> 心跳（默认 60 s）是次级兜底。

### 4.4 时间模型（挂起语义，勘误 T1）

- **必须用 `CLOCK_BOOTTIME`**（含挂起时间、单调不回退），与现状 `now_ts()` 一致。
  ⚠️ **不要用 `std::time::Instant`**：Linux 上它映射 `CLOCK_MONOTONIC`，**挂起期间不前进**，
  会让 GAP 检测完全失效。BOOTTIME 需经 `libc`/`nix::time::clock_gettime` 读取。
- 主循环等待用 `timerfd`（经 `nix`）或 `poll` 超时；sleep 仅用于短等待，**计时基准仍是 BOOTTIME**。
- **GAP 检测**：相邻 tick 间隔 `> GAP_RESET(30s)` ⇒ 判定挂起恢复 ⇒ `cold_since=None`
  \+ `pending_resume=true` ⇒ 强制 `Reassert`。逻辑语义**不改**，只换实现。

### 4.5 并发与硬件串行化（不可破坏的不变量）

- **每个进程内硬件访问由单一 owner 串行化**。治理器侧只读 sysfs（可随意）；
  执行层侧所有 EC 写入经一个 `Executor`，多寄存器序列（`fan-speed 0` → `EC88`）在一次
  调用内**同步连续**完成，序列内**绝不 `.await` / 不释放所有权**。
- 执行层用**少量线程 + channel**，不用 async runtime：
  - `main`：信号 + 生命周期；
  - `socket`：`std::os::unix::net::UnixListener`，每连接一线程（请求极小）；
  - `ppd`：`zbus::blocking` 专用线程，`PropertiesChanged` → channel；
  - `executor`：**按值独占 `Ec`** 的循环，从 channel 收命令。
- **串行化是结构性的，不是约定（勘误 B5）**：`Ec` 归 executor 任务**独占**，
  其它线程**拿不到**它、也没有 `Mutex<Ec>` 共享——因此"序列原子"在类型层面成立，
  不可能像"共享 Mutex + 记得别在序列中放锁"那样被写错。这是与上游
  "单线程 + 不 await"保证的**真正等价物**。
- 选 `zbus::blocking` 而非 tokio/async-io：省掉整个 async 运行时依赖与复杂度。

### 4.6 配置

- **兼容现状（推荐）**：继续读 `/etc/panafanpwrd.conf`（INI，上游语义 + 本机三档 `cool`）。
  执行层沿用 `[platform.CFSV1-2.profile.*]`；治理器参数新增 `[governor]` 段。
  （把非特权组件的参数放进 root daemon 的配置文件是耦合；若在意，可改独立 `/etc/sv.conf`，
  见 §12-D3。）
- 解析：本机离线无 `rust-ini`；用 `configparser` 语义**手写极小解析器**（INI 解析面很小），
  或 vendored 引入。
- 配置变更：执行层 `SIGHUP` 或 inotify（`notify` crate 已在离线 registry）热重载；
  治理器参数热重载同样支持（现状需 restart）。

### 4.7 IPC 契约

**M1–M3（只重写治理器）**：Rust 治理器**说现有的无类型 JSON 协议**，连
`/run/panafanpwr.sock`（上游 daemon 不动）。此时"类型安全"收益只体现在**治理器内部**
（把 JSON 解析进 §4.1 的枚举），wire 仍是 JSON——这是刻意的低风险选择。

**M4（既定目标，重写执行层；见 §13）**：才引入强类型契约与新 socket `/run/sv/control.sock`：

```rust
// sv-ipc
#[derive(Serialize, Deserialize)]
#[serde(tag = "command", deny_unknown_fields)]
pub enum Request {
    Status,
    SetFanProfile { name: Curve },          // 治理器唯一需要的写命令
    ReleaseFanSpeed,                        // fan-speed 0
    SetFanSpeed { value: FanSpeed },        // newtype，构造时校验 0..=100
    PowerModes, FanProfiles,
    ApplySystemPowerProfile { spp: Spp },   // 兼容/测试
    Reset, Resume,
}

// 推送复用 §4.1 的 Event（不另建重复枚举）：
#[derive(Serialize, Deserialize)]
#[serde(tag = "event")]
pub enum Push { Event(crate::model::Event) }
```

- 保留瘦 CLI（`sv` 子命令）供排障。M1–M3 可用一个薄的"现有协议适配 client"；
  M4 起与新 daemon 说强类型协议。**不并存两套 socket**。
- socket 权限 `0660`，属主 `sv:panafanpwr`。

### 4.8 日志与可观测

- `tracing` → stderr（systemd journal 捕获）；沿用现有 `LogFilterPatterns` drop-in 思路：
  例行 `periodic re-assert` / `cooling, quiet in …` 可降级为 `debug`，事件与告警保持 `info/warn`。
- 每次写入携带 `cause`（`Bootstrap/Reconcile/Reassert/Resume/ProfileChange/Startup`），
  使"为什么写"可审计——现状已有这个精神，类型化后更完整。

### 4.9 安全沙箱（systemd）

**执行层 `panafanpwr-hw.service`（root，M4）**：最小化，仅保留 `@system-service` 中
ACPI 写路径与 D-Bus 所需调用；`ProtectSystem=strict`（它只把 `/usr`/`/boot`/`/etc`
挂只读，**`/proc` 本就豁免**，故 `/proc/acpi/call` 仍可写、无需 `ReadWritePaths`；
实测该文件是 `0660 root:root`，root 以属主写即可，**不需要 `CAP_DAC_OVERRIDE`**，
故其 `CapabilityBoundingSet=` 可置空——**但这只在目标为 root 拥有时成立**：任何要写
**非 root 拥有**目录的单元（如 `sv-sentinel.service` / `sv-epp.service` 写 `/run/sv-sentinel`，
属主 `sv:sv-ctl` 0755、group/other 无写位（r114 T168；`/var/lib/sv` 仍 0775））必须显式保留 `CAP_DAC_OVERRIDE`，否则 uid 0 也写不进去
（v2.0.3 回归；由 `scripts/check-sandbox-write.sh` 的运行时写探针在门禁里守住））；`ProtectHome`、`PrivateTmp`、
`RestrictAddressFamilies=AF_UNIX`（system bus 是 UNIX socket，D-Bus 用不到 AF_INET）、
`NoNewPrivileges`、`SystemCallFilter`。注意 `ProtectKernelTunables=yes` 只影响
`/proc/sys`，不影响 `/proc/acpi`。

**治理器 `sv.service`（非特权）**：沿用现有 `10-hardening.conf` 全部项，只把
`ExecStart` 指向新二进制；`RestrictAddressFamilies=AF_UNIX`；`MemoryDenyWriteExecute=yes`。

> 沙箱细节需在实现阶段用 `systemd-analyze security` + 实跑逐项收敛，不在此处写死。

### 4.10 fail-safe 与看门狗

多层，方向恒为"更凉"：
1. **基线**：config 三档 `fan_profile=cool`（现状已如此）。
2. **`ExecStopPost`**：停止/崩溃时写 `fan-profile cool`（沿用）。
3. **`sd_notify` + `WatchdogSec=`**：执行层/治理器卡死 ⇒ systemd 重启 ⇒ 触发第 2 层。
4. **panic 策略**：`panic = "abort"`，崩溃即由 systemd 接手（panic hook 内不做 I/O）。
5. **Rust 内存安全**：`#![forbid(unsafe_code)]` 消除 UB 类崩溃源。
6. **热哨兵**（独立看门狗，见 §11.3(a)）：温度硬上限触发强制 cool + 回滚。

### 4.11 平台抽象（保持可扩展）

```rust
trait Platform: Send {
    fn id(&self) -> &'static str;
    fn fan_profiles(&self) -> &'static [CurveDef];   // Quiet=0x05, Cool=0x00 ...
    fn apply_fan_profile(&self, ec: &mut Ec, c: Curve) -> Result<()>;
    fn apply_power_mode(&self, ec: &mut Ec, m: PowerMode) -> Result<()>;
    fn set_fan_speed(&self, ec: &mut Ec, v: FanSpeed) -> Result<()>;
    fn resolve(&self, spp: Spp) -> ProfileAction;    // config 覆盖 + 默认映射
}
```
CF-SV1-2 为唯一实现；QV9/SR4/FV4 的 SKU 表按上游移植（未测硬件保持 `experimental` 语义）。

---

## 5. 仓库 / crate 结构（当时结构，2026-10；当前结构见 `AGENTS.md` 与 `README.md`）

```
sv/                         # workspace
├── Cargo.toml
├── crates/
│   ├── sv-core/            # #![forbid(unsafe_code)]；无 I/O
│   │   ├── model.rs          # Curve/Observed/Verdict/WriteCause/Ledger
│   │   └── governor.rs       # 纯状态机 plan_action()（可离线单测）
│   ├── sv-ipc/             # M4 的 serde 请求/事件类型（M1–M3 不强依赖）
│   ├── sv-hw/              # 二进制：sv-hw（root 执行层，M4；Rust 化的 panafanpwr SV1）
│   │   ├── ec.rs             # acpi_call 封装（safe std::fs）
│   │   ├── platform.rs
│   │   ├── ppd.rs            # zbus::blocking
│   │   ├── executor.rs       # 按值独占 Ec + 事件广播
│   │   ├── server.rs         # unix socket
│   │   └── config.rs
│   └── sv/                 # 二进制：治理器 + CLI（M1–M3 主体）
│       ├── sensors.rs
│       ├── client.rs         # M1–M3：现有 JSON 协议适配；M4：强类型
│       ├── daemon.rs
│       └── main.rs
├── systemd/                  # unit + drop-in 模板
├── tests/                    # 移植自 test_*.py
└── DESIGN.md                 # 本文件
```

依赖（均已在 `/root/.cargo/registry` 离线可用）：`serde`/`serde_json`、`serde_repr`、
`zbus`、`anyhow`、`thiserror`、`tracing`、**`libc`（必需：CLOCK_BOOTTIME）**、
`nix`（timerfd/signal，建议）、`notify`（配置热重载，可选）。
**不引入 tokio**（除非选方案 B 的 async 版本）。

---

## 6. 迁移与灰度（安全关键）

绝不一次性切换。全程保留 `/root/sv-backup` 与 `restore.sh` 回滚。

**Phase 0 — 冻结基线**：确认 `sv.py` 哈希、把当前 `deployed/` 建 tag。

**Phase 1 — 纯离线等价**：实现 `sv-core`，把 `test_fan_gov / test_bootstrap /
test_preconditions / test_robustness / test_loop_integration`（544 行）**1:1 移植**，
另加 `proptest`：对随机温度序列断言"新实现与原 `step()` 输出一致"（把原 Python
`step`/`plan_action` 作为 oracle）。

**Phase 2 — 影子模式（不写寄存器）**：`sv --dry-run` 与 Python sv **并行运行**，
只算决策、把 `would apply X (cause=Y)` 写日志。
⚠️ **勘误 B7：两实现必须吃同一温度样本**（录制回放，或单向转发样本给比对器），
否则 40°C 附近的采样抖动会让决策在临界点分叉、比对全是假阳性。
覆盖四类场景：`sustained cold→quiet`、`hot→cool`、`suspend/resume`、`manual override`。

**Phase 3 — 接管写，保留 Python 为 watchdog**：Rust 治理器独占写；Python 版停用但
保留可秒级拉起；一旦发现异常（温度越界/曲线不生效）立即回滚。

**Phase 4 — 清理**：停用旧 `sv.service`/旧 drop-in。执行层替换为 `sv-hw`（M4，**既定目标**）
走 §13.5 的专项迁移（影子双跑 → 双写对拍 → 接管 → 去 Python），验收同 §6。

**验收判据（全部满足才进下一 Phase）**：
- 影子期决策 100% 一致（含挂起/手动/传感器缺失）；
- 全部移植测试 + proptest 通过；
- `systemd-analyze security` 不弱于现状；
- 四类场景人工复现通过；
- 回滚演练 < 60s 完成。

---

## 7. 测试策略

| 层 | 手段 |
|---|---|
| 状态机 | 单元测试（转移表逐行）+ `proptest` 与 Python oracle 对拍 |
| 类型 | claim/fact 的 compile-fail 测试（`Fact` 不可构造）；`NonZeroU16` 边界 |
| 协议 | `serde` 往返 + 恶意/超长/类型不符输入（对应现状 `check_protocol` 用例） |
| 硬件抽象 | `Platform`/`Ec` trait mock，离线全流程回放 |
| 集成 | `test_loop_integration` 移植；gated 真实硬件 soak（≥24h） |
| 加固回归 | 沙箱项、socket 权限、`ExecStopPost`、watchdog 触发各一 |
| 属性/证明 | `proptest`："任何输入下 desired∈{Quiet,Cool}"；`Kani`（可选）：无 panic + 不变量 |

---

## 8. 里程碑

| M | 内容 | 产出 |
|---|---|---|
| M1 | `sv-core` + 全部测试移植 + proptest | 可离线重放的纯逻辑 |
| M2 | `sv` 治理器二进制 + 影子模式（说现有 JSON 协议） | 与 Python 对拍通过 |
| M3 | 接管写 + watchdog + systemd 单元 | 灰度上线 |
| M4 | `sv-hw` 执行层（Rust 化 panafanpwr SV1）+ 强类型 IPC（**既定目标**，见 §13） | 去 Python |
| M5 | 上游同步（共享平台表生成脚本）+ 复现构建 | 可持续 fork |
| M6 | 文档/回滚/清理 + 深度融合收尾 | 稳定 |

**M1–M3 只依赖现有 socket 协议（Python 执行层不动），风险最低**；M4 才是替换 root 执行层，
**已定为既定目标**，但仍在 M1–M3 稳定后才启动（前置条件见 §13.1）。

---

## 9. 风险与权衡（工程视角；战略劣势见 §11.2）

| 风险 | 缓解 |
|---|---|
| 挂起检测失效（误用 `Instant`） | 强制 `CLOCK_BOOTTIME`（勘误 T1，§4.4） |
| 事件机制晚绑定 / 丢事件 | **心跳重写是主机制**（300/1800s，不删）；事件仅提前触发 |
| 事件/声明被误当作"EC 已确证" | 类型上区分 claim/truth（§10.1）；`Wrote` 仅更新提示；心跳兜底（B1） |
| 影子对拍假阳性 | 两实现共享同一温度样本（B7，§6） |
| `#![forbid(unsafe_code)]` 被打破 | CI 断言 + review；本系统自身无需 unsafe |
| 平台表随上游漂移 | 共享数据表 + 上游再生成脚本（§11.3(b)） |

> 关于"重写引入热安全回归 / 丢失上游 / 复杂性"等**战略**风险，见 §11.2，此处不重复。

---

## 10. Rust 终极版 vs 现状 Python：优劣势

> 比较对象是"**理想终态**的 Rust 特化版"对"**现状实测**的 Python 版"。
> 前提修正：**Rust 的头号卖点——内存安全——Python 已经提供**，故该维度是**平局**而非优势。
> 真正的增量只有一条：**编译期类型/协议安全 + 去解释器**。

| 维度 | 现状 Python | Rust 理想终态 | 净影响 |
|---|---|---|---|
| 内存安全 | 已安全（无 UB） | 已安全（`forbid(unsafe)`） | **平**（对 C/C++ 才是优势） |
| 类型/协议安全 | 运行期 `isinstance` + 测试 | 编译期穷尽 `match` / `NonZeroU16` | **Rust 胜（唯一实质增益）** |
| 运行时足迹 | RSS 13.8MB，CPU 0.03% | ~2–4MB，CPU ~0.01% | Rust 略胜，**不可观测** |
| 启动延迟 | 20–40ms | 1–2ms | 常驻服务，**无关** |
| 依赖/供应链 | CPython + stdlib（解释器是系统级面） | 去解释器，但 zbus 等 crate 仍含 `unsafe` | 此消彼长，**非净胜** |
| 上游维护 | **免费**跟上游平台表/PPD 修复 | fork 后**自己养** | **Python 胜（关键）** |
| 变更/调试速度 | 改完即重启；traceback+REPL | 编译；类型化日志；离线重放 | **Python 胜**（回放可部分追平） |
| 部署/运维 | 2 份 drop-in + socket patch + 日志过滤 | 双进程仍需 socket；只有合并才简化（而合并削弱最小特权） | **平或 Python 胜** |
| 热安全 / fail-safe | 已多层、已实测标定 | 设计同等；重写引入回归 | **中性偏 Python 胜** |
| 编译期能防的 bug | — | 类型错、漏分支、协议漂移 | Rust 胜 |
| 编译期**防不了**的 bug | — | 滞回参数、寄存器字节 | **平（都靠测试）** |
| 可审计性 | 源码可直接读 | 需信任构建产物 | Python 胜（复现构建可追平） |
| 多平台长期演进 | 动态、易错 | trait + 穷尽匹配 | Rust 胜 |

**优势（Rust 真正赚到的）**：
1. 编译期消灭一整类运行时错误（协议漂移、漏分支、`override:0` 误判）；
2. 去掉解释器依赖，行为可预期；
3. 结构性不变量（单 owner actor、`forbid(unsafe)` 可 CI 断言）；
4. 长期多平台演进更稳（若你要养这个项目）。

**劣势（Rust 付掉的）**：
1. **热安全回归风险**（最高代价，现状已真机标定）；
2. **丢失上游**（平台表/PPD/新机型修复都要自己追）；
3. **调试/运维变重**（现场微调不如 Python 顺手）；
4. **复杂性不一定下降**（终极版的活动部件可能更多）；
5. **编译期保证 ≠ 正确性**（热安全那层它够不到）；
6. **二进制可信性**（需信任构建链）。

**一句话结论**：资源效率收益**不可观测**；安全上只补了**类型/协议**一段；
劣势却精确落在**最在乎**的地方（热安全、上游、运维）。因此——
**若目标是"安全 × 成本"，现状 Python 更优；Rust 终极版的合理动机只有一个：
"我要用 Rust 拥有并重做它"（所有权决策，而非效率/安全决策）。**

### 10.1 Rust 相对 Go/Python 的**独有手法**（不是"同构翻译"）

Rust 能把上面那"唯一实质增益"做得比任何其他候选都彻底：

1. **claim/truth 类型分离（勘误 B1 的根治）**——让"把写过当确证"**无法表达**：
   ```rust
   // 只写、不可读：类型层面没有 read()
   pub struct WriteOnly<T>(PhantomData<T>);
   impl<T> WriteOnly<T> { pub fn write(self, _v: T) {} }
   // "事实"没有任何构造函数 —— 编译器保证没人能伪造 EC 确认
   pub enum Fact<T> {}
   pub enum Belief<T> { Known(T), Unknown }
   fn reconcile(ec: &mut WriteOnly<Curve>, believed: Belief<Curve>, desired: Curve) { … }
   ```
   这类"make illegal states unrepresentable"是 Go/Python 复刻不了的（无 sum type / 无空枚举）。
2. **机器证明不变量**——纯状态机是理想输入：`Kani`（无 panic、`desired∈{Quiet,Cool}`、
   "任何路径都不会在 `t≥HIGH` 停在 quiet"）、`loom`（穷举线程交错，Go 的 `-race` 只能抽到实际交错）、
   `proptest` 对拍。
3. **协议漂移编译期拦截**——`#[non_exhaustive]`（上游加档位→编译错误直到处理）+
   serde `deny_unknown_fields`（协议漂移即失败，而非静默忽略）。
4. **阈值自检**——`const _: () = assert!(LOW + RESET_BAND <= HIGH);` 配错编译不过。

> **警告**：取巧要**外科手术式**——只在能消灭已知 bug 处用（如 B1）。把 typestate
> 全铺开会把 200 行逻辑变成 800 行泛型体操，**新复杂性就是新 bug 面**。证明器也要
> 进 CI、要信任工具本身。**这些手法提高的是 Rust 方案的"天花板"，不改变"要不要承担
> 重写风险"这道题。**

---

## 11. 残余风险与工程框定

### 11.1 守恒律：风险与复杂性不能同时归零

**你只能把"风险"转换成"复杂性"，不能把两者一起消掉。** 例：用一个独立"热哨兵"
把"bug 的**影响**"压到近零——这笔账记在"多一个组件"上。所有缓解手段都要付这种代价。

### 11.2 残余风险清单（六项劣势的可修性）

| 劣势 | 能修吗 | 工程手段 | 残留 |
|---|---|---|---|
| 1 热安全回归 | **可降到很低，不可归零** | 544 测试 1:1 + oracle 对拍 + 长期影子 + 金丝雀 + **温度看门狗自动回滚** | 真实写路径只有上线才被验证；切换窗口的"未知未知" |
| 2 丢失上游 | **只能部分** | **平台表/寄存器字节抽成共享数据文件**（脚本从上游 Python 再生成） | 上游的**集成逻辑/PPD 变更/bug 修复**无法自动同步 |
| 3 调试/运维重 | **大部分可修** | `tracing` + `ctl` 自省 + `--dry-run` 回放；**纯状态机离线重放** | "热改运行中二进制"不可能 |
| 4 复杂性不降 | **只能靠缩小野心** | 砍掉单二进制/事件流/both-roles | 砍到这个程度就不叫"终极版"了 |
| 5 编译期 ≠ 正确性 | **不是缺陷，不该修** | 逻辑 bug 任何语言都靠测试（现状已在做） | 恒在，属**平局**非劣势 |
| 6 二进制可信性 | **基本可修** | **复现构建**（见 11.3(c)） | 工具链/依赖仍是信任基（CPython 同样有） |

**关键耦合**：修不掉的 2、4 恰恰是"终极版"这个**野心本身**造出来的。
只重写治理器（不碰 `panafanpwrd`）→ 第 2 条消失、第 4 条缓解，但就不再是"终极版"。
**"完美 Rust 终极版 且 零新增劣势"是一组矛盾。**

### 11.3 三个工程手段的具体做法

**(a) 热哨兵（把风险换成复杂性）**
- 一个**独立、极简、常驻**的看门狗，**不属于**治理器也不属于执行层，理想上是最小代码
  （甚至 `systemd` timer + 极短脚本）。
- 触发：温度 `>= HARD_CEIL`（如 ~90°C）持续 N 秒，**或**治理器失联/心跳超时。
- 动作：**只做两件事**——经 CLI 写 `fan-profile cool`、停用治理器（可再拉起 Python 版）。
- 第二职责：金丝雀期**门禁**——若温度包络比 Python 基线高 > X°C，**自动回滚**。
- 攻击面近零：它只会"写 cool / 停服务"，不做任何策略。

**(b) 共享平台数据表（中和"丢失上游"的易变部分）**
- 把**易变**的平台定义（`id/skus/EC 路径/fan_profile 字节/power_mode 字节/默认映射`）
  抽到数据文件（如 `/usr/share/sv/platforms.toml`）。
- 一个生成脚本**解析上游 `panafanpwrd` 的 Python、再生成该 TOML 并 diff**，
  上游一改就报警 ⇒ "fork 逻辑"降级为"同步数据"。
- 局限：只同步**数据**，不同步**逻辑**（新命令、PPD 语义、bug 修复仍要人看）。

**(c) 复现构建（让二进制像源码一样可审）**
- 固定 rustc 版本（`rust-toolchain.toml`）、`Cargo.lock`、`cargo vendor` 离线、
  `--offline --locked`、`SOURCE_DATE_EPOCH`、顶层 `--remap-path-prefix`、确定性 strip。
- 发布**构建脚本 + 校验和**；任何人可重建比对 sha256 ⇒ 二进制与源码等价可审。
- 对照：CPython 本身也是带 `unsafe` 的 C 解释器 + C 扩展，**这里其实接近平局**。

### 11.4 什么情况下**不该**做这个重构

- 动机只是"效率/安全"、并无"拥有它"的意愿 → **不做**（现状更优）。
- 依赖上游新机型支持、又不愿长期维护 fork → **不做**，或**只重写治理器、保留执行层**。
- 没有真机 soak 预算（≥24h）与秒级回滚路径 → **不做**。
- 切换窗口内出现热回归不可接受、且尚无热哨兵 → **先建哨兵，再谈重写**。

### 11.5 推荐的落点（非终极、但最优）

**Rust 治理器 + 保留 Python 执行层（M1–M3）+ 共享数据表 + 复现构建 + 热哨兵 + 影子灰度。**
它把所有**可修**的都修了、把**不可修**的用工程框住——代价是**放弃"纯终极版"**（不做 M4）。
这正是 §11.1 守恒律下的最优解：**用可接受的复杂性，换走绝大部分风险。**

> **2026-10-06 决策更新**：用户已明确选择"用 Rust 拥有并重做"（§10 认定的**唯一正当动机**），
> 因此 **M4 从"推荐不做"改为既定目标**。这不推翻上面的守恒律——只是把"放弃纯终极版"这一项
> 代价**主动接受**，并改用 §13 的方式重新框定（先 M1–M3 稳定 → 再做 M4，上游同步用共享数据表）。
> 风险账目不变：M4 新增的"丢失上游逻辑/热安全回归"仍按 §11.2/§11.3 处理。

---

## 12. 附录

### A. `step` 伪码（仅温度部分；完整签名见 §4.2）

```rust
pub fn step(l: &mut Ledger, t: Option<i32>, now: BootTime) -> Vec<Transition> {
    let Some(t) = t else { return vec![] };          // 传感器缺失：按危险方向处理重写周期
    let mut ev = vec![];
    if t >= HIGH {
        if l.desired != Curve::Cool { l.desired = Curve::Cool; ev.push(Transition::ToCool); }
        l.cold_since = None;
    } else if t <= LOW {
        match (l.desired, l.cold_since) {
            (Curve::Quiet, _) => {}
            (_, None)         => { l.cold_since = Some(now); ev.push(Transition::QuietStart); }
            (_, Some(s)) if now - s >= QUIET_HOLD => {
                l.desired = Curve::Quiet; ev.push(Transition::ToQuiet);
            }
            _ => {}
        }
    } else if t >= LOW + RESET_BAND {
        l.cold_since = None;                          // 明确回暖
    } else { /* 噪声死区：保留 cold_since */ }
    ev
}
```
（`desired`/`cold_since` 的变更与 `Transition` 日志同源；动作由 `plan_action` 决定，见 §4.2。）

### B. status JSON 示例（历史示例；`HwStatus` 已删除）

```json
{"mode":"eco","spp":"balanced","observed":"Unknown",
 "last_write":{"curve":"cool","cause":"reconcile","age_s":42}}
```

### C. systemd 单元草案（执行层，M4）

```ini
[Unit]
Description=Panasonic EC executor (privileged, minimal)
After=dbus.socket
Requires=dbus.socket

[Service]
Type=notify
ExecStartPre=/sbin/modprobe acpi_call
ExecStart=/usr/local/bin/sv-hw --socket /run/sv/control.sock
ExecStopPost=-/usr/local/bin/sv ctl fan-profile cool
Restart=on-failure
RestartSec=5
WatchdogSec=30
# 沙箱项在实现期用 systemd-analyze security 逐项收敛
```

### D. 待确认决策（当时待办；2–5 的最终状态见 §13 与代码）

> 本节保留当时的待办清单，不随后续决定改写；最终状态以 §13 和代码为准。

1. **方案 A（双进程特权分离，推荐）** vs **方案 B（单 root 二进制，部署最简）**。
2. 是否在 M4 真正替换上游 `panafanpwrd`（fork 上游、长期跟平台表）——**已决定：做**（2026-10-06，见 §13）。
   仍需拍板：fork 形态（完整 fork 上游 vs 仅保留 SV1 平台 + 共享数据表再生成）。
3. 配置：兼容现有 `/etc/panafanpwrd.conf`（推荐）vs 独立 `/etc/sv.conf` vs TOML。
4. 命名：治理器二进制沿用 `sv`；执行层（若做）用 `sv-hw` 还是保留 `panafanpwrd`。
5. CLI 兼容：是否与现有 `panafanpwr` 子命令/输出格式保持兼容（影响回归成本）。

### E. 勘误表（正文引用的 B1–B7、T1）

| 标签 | 勘误内容 | 落点 |
|---|---|---|
| B1 | `Observed::Quiet/Cool` 是**声明(claim)**非确证；claim 抑制本轮写但**不抑制心跳** | §4.1/§4.3；类型化见 §10.1 |
| B2 | 事件是**触发器**非事实；REFM/WAK 固件侧覆盖不经事件；**心跳（300/1800s）是主机制** | §4.2/§4.3 |
| B3 | `override:0` 归 `Unknown`；手动用 `Manual(NonZeroU16)`（0 不算） | §4.1/§4.3 |
| B4 | `last_write` 仅"调用成功"，非"EC 已接受" ⇒ 命名 `last_write_ok` | §4.2 |
| B5 | 串行化靠**按值独占 `Ec` 的 actor**，非 `Mutex<Ec>` 约定 | §4.5 |
| B6 | 冷启动补写绑定 **EC/执行层生命周期**（`EcInitialized`），非治理器启动 | §4.2/§4.3 |
| B7 | 影子对拍须**共享同一温度样本**，否则临界抖动致假阳性 | §6 |
| T1 | 计时**必须** `CLOCK_BOOTTIME`（`std::Instant`=MONOTONIC，挂起不走） | §4.4 |

---

## 13. 执行层 Rust 化（M4）与深度融合 sv —— 2026-10-06 决策更新

> 本节是 M4 从"可选、推荐不做"升级为**既定目标**后的补充设计。§1–§12 的架构与硬约束不变；
> 本节只补"为什么改、范围、融合形态、迁移与遗留"。

### 13.1 决策与前置条件

- **决策**：把上游 `panafanpwrd` 的 **SV1 部分** Rust 化（`sv-hw`），并与治理器 `sv`
  **深度融合**（单一契约、单一部署事务、共享领域模型）。
- **动机**：按 §10 的结论，重写的唯一正当理由是**所有权决策**（"我要用 Rust 拥有并重做它"），
  而非效率/安全。用户已明确选择此路径。
- **前置条件（不满足不进 M4）**：
  1. M1–M3 完成且影子对拍 100% 一致、灰度稳定（§6 验收）；
  2. 热哨兵（§11.3(a)）已独立上线；
  3. 秒级回滚路径演练通过（`/root/sv-backup` + `restore.sh`）；
  4. 平台数据表生成脚本（§11.3(b)）可用，能持续从上游再生成。
- **不做的事**：不动内核/`acpi_call`（继续用 `/proc/acpi/call`）；不重开"PID 直调 0x77"路径（§1.2-5）。

### 13.2 范围：Rust 化"panafanpwr 的 SV1 部分"具体指什么

| 上游组件（`panafanpwrd`） | M4 是否 Rust 化 | 说明 |
|---|---|---|
| EC 写路径（SEFD/SEPL/SEFM/WAK 重应用、`fan-speed`） | ✅ | 核心；`acpi_call` + 串行 executor（§4.5） |
| PPD（`PowerProfiles` D-Bus）只读观测（status 报 ppd/ppd_error） | ✅ | `zbus::blocking`（§4.5）；**不驱动策略**（策略源是 intent 文件） |
| socket 服务 + 协议 | ✅ | 换强类型 `/run/sv/control.sock`（§4.7） |
| 配置解析（`panafanpwrd.conf`） | ✅（兼容读） | 手写极小 INI 解析（§4.6） |
| 多平台 SKU 表（QV9/SR4/FV4…） | ⚠️ 数据保留 | 抽到共享平台表（§11.3(b)），SV1 之外保持 experimental |
| 上游新增命令/集成逻辑/bug 修复 | ❌ | 只能人工跟进 → 记入 §13.6 |

### 13.3 新证据：EC 读路径打通对 M4 的影响（2026-10-06）

来源：`docs/FINDINGS.md`（现场实测 + `iasl` 反编译）。

1. **0x79 仍不可读 → 勘误 B1 不变。** 读路径打开的是**温度**（`EC50(reg)`，即 sysfs
   `thermal_zone` 的 SEN1–SEN4/SEN6）与原始 EC RAM（`EC89`/`A21B`），**不是**曲线寄存器。
   "写完回读校验"仍不成立，claim/truth 模型（§4.1/§4.3）**继续有效，不要删 claim**。
2. **风扇转速（RPM）仍不可读。** `_FST` 返回 `[Status, PEN1, 0xFFFFFFFF]`，索引 1 只是设定值。
   ⇒ M4 **不能**新增"实测转速"遥测；任何"按实测 RPM 闭环"的想法仍被排除。
3. **可新增的只读遥测**：`sv-hw` 可把 EC 温度/S0iX 状态作为**只读**能力项暴露（治理器当前已可
   从 sysfs `thermal_zone` 拿温度，故这只是把来源收敛到执行层，并非新增信息）。
4. **MATBIOS 遥测（平台功率/占空比/`CFSP`）在 Linux 侧缺失**（SSDT5 仅 External 引用），
   M4 **不要**把它列为交付项；除非将来拿到 Windows 侧 ACPI 表。

### 13.4 深度融合 sv 的形态

- **单一契约**：M4 起治理器与执行层只说 `sv-ipc` 的强类型 `Request`/`Push`（§4.7），
  **不并存两套 socket**。
- **共享领域模型**：`Curve`/`Observed`/`Event`/`WriteCause` 定义在 `sv-core::model`，
  执行层依赖 `sv-core` 复用（不做二次定义）；`sv-ipc` 仅做 wire 映射。
- **单一部署事务**：`sv.service`（非特权）与 `sv-hw.service`（root）用同一 systemd
  `PartOf`/`ExecStopPost` 编排，停止/回滚时统一回到 `fan-profile cool`（§4.10）。
- **单一数据源**：平台表（§11.3(b)）两份二进制共读，避免字节定义漂移。
- **可选的进一步合并**：是否把两个二进制合并为单 root 进程，按 §3.3 方案 B 的门槛评估；
  **默认仍保持双进程**（最小特权，§3.2）。

### 13.5 M4 专项迁移（在 M1–M3 已稳定的前提下）

1. **影子**：`sv-hw` 只读、只回显状态，与 `panafanpwrd` 并行；比对 status 与决策输入。
2. **双写对拍**：`sv-hw` 承担写、`panafanpwrd` 停写但保留；逐命令对比 EC 效果（温度响应）。
3. **接管**：`sv` 与 `sv-hw` 唯一 socket 对接；`panafanpwrd` 停用可秒级拉起。
4. **去 Python**：确认 ≥24h soak 无热回归后移除 `panafanpwrd` 单元。
- **验收**：同 §6 + "换档成功率/温度包络不劣于 Python 基线" + socket 权限/沙箱不弱化。

### 13.6 遗留与开放项

- **fork 形态**：完整 fork 上游 vs 仅保留 SV1 平台 + 共享数据表再生成（§12-D2）。
- **上游逻辑同步**：新命令/PPD 语义/bug 修复无法自动同步 → 需人工 tracking（§11.2-2）。
- **命名**：执行层二进制 `sv-hw` vs 沿用 `panafanpwrd`（§12-D4）。
- **`sv-hw` 骨架落地**：当前仓库仅骨架（默认 feature 关闭），M4 启动时再接线。

---

## 实现偏差（r220 迁入，代码现状为准）

> 这一节不改变上面的设计史：它是 2026-12-06 从 `README.md` 首页迁入的“当前实现与本文的
> 偏差”清单，内容按当时代码原样保留。与代码冲突时仍以代码为准。

1. **`proptest`/`Kani` 用确定性随机游走替代**：离线依赖不含这两个库，改用确定性的长随机游走覆盖同类不变量。
2. **治理器不用 `libc`/`nix`**：`CLOCK_BOOTTIME` 改读 `/proc/uptime`；等待用
   `std::thread::sleep`（避免引入 `unsafe`，计时基准仍是 BOOTTIME）。执行器 `sv-hw` 用
   `nix` 的安全封装做 setuid/setgid（`libc` 是它的依赖），不是治理器。
3. **本地 tracing 订阅器自实现**（不引 `tracing-subscriber`，它不在离线 registry）。
4. **M4 已落地**：`sv-hw` 是部署中的唯一 EC 写者；强类型 `Request`/`FanSpeed`
   无条件编译（`m4` feature 门控已移除）。
5. 配置默认独立 `/etc/sv.conf`（§12-D3 备选）；执行器从 `/etc/sv-profiles.conf`
   读三档映射（沿用上游 `panafanpwrd.conf` 格式，2026-10-27 改名），`--config` 可切回共享文件。
6. **`parse_observed` 故意比 Python `profile_of` 更严格**：畸形 override 后缀
   （`override:0x10` / `override:1e2` / `override:+5` / `override:abc`）Python 归
   `manual`（让位），Rust 归 `Unknown`（接管）。真实 daemon 只发十进制
   `override:0..=100`，因此该分叉当前不可达；但方向是 **fail-safe＝更凉**——
   Python 的宽容会让治理器把控制权让给一个并不存在的“手动速度”，Rust 则强制对账。
   此行为由 `sv-ipc` 的单测锁定（`observe::tests::override_is_manual_only_for_a_positive_number`），
   防止未来被“对齐”回去。
7. **删除了设计列出但无人消费的字段/类型**（见 `README.md`「运行时状态」）：
   `Ledger.last_write_ok` 系、`HwStatus`/`LastWriteWire`。设计把它们列为 M4/审计预留，
   但当前运行时无人读取；按“无冗余”原则删除，M4 需要时再加回。
8. **复现构建用 `--remap-path-prefix`**（不是设计 §11.3(c) 写的 `-C
   remap-path-prefix`——本机 rustc 拒绝后者，见 `repro-build.sh`）。

## 修订记录（AI）

> 本文件由 AI 助手（OpenCode · DeepSeek V4.1 Flash）于 2026-10-06 修订。
> 触发：用户决定把上游 `panafanpwr` 的 CF-SV1 部分 Rust 化并与 sv 深度融合（= M4 由可选变目标）。
> 修订点：
> 1. §0/§3.2/§4.7/§5/§6/§8：M4 的定位由"可选、推荐不做"统一改为"既定目标"。
> 2. §1.2-1：补注 EC 读路径新证据（温度可读、0x79 仍不可读、RPM 不可读），**勘误 B1 结论不变**。
> 3. §11.5：新增"2026-10-06 决策更新"（不推翻守恒律，主动接受 M4 的代价）。
> 4. §12-D2：标记"是否替换上游"为已决定（做），遗留 fork 形态待定。
> 5. 新增 §13：M4 的决策、范围、读路径影响、融合形态、专项迁移、遗留项。
> 依据：`docs/FINDINGS.md`（EC 读路径，同批 AI 修订）。
> 未改动 §2 语言选型、§11 风险分析等原有论证。
