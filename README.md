# nagi v2

温度驱动的风扇 quiet/cool 治理器（Panasonic CF-SV1）—— `DESIGN.md` 的落地实现。

**当前落地范围：M1–M3、M5（DESIGN.md §11.5 + §13）。** 只重写**非特权治理器**，
保留上游 Python 执行层 `panafanpwrd` 不动，走现有的 `/run/panafanpwr.sock` JSON 协议。

> **2026-10-06 决策更新**：M4（`nagi-hw` 替换 root 执行层 ＝ Rust 化 `panafanpwrd` 的 SV1 部分）
> 已由"可选项、推荐不做"改为**既定目标**（DESIGN.md §13）。仓库中骨架保留，M1–M3 稳定后接线。

## 状态

| 里程碑 | 内容 | 状态 |
|---|---|---|
| M1 | `nagi-core` 纯状态机 + 测试移植 + oracle 对拍 | ✅ |
| M2 | `nagi` 治理器 + 影子模式（`--dry-run` 说现有协议） | ✅ |
| M3 | 接管写 + systemd 单元 + 回滚 + 热哨兵 | ✅ |
| M4 | `nagi-hw` 执行层 + 强类型 IPC（**既定目标**，DESIGN.md §13） | ⏸ 骨架（未接线；M1–M3 稳定后启动） |

## 仓库结构

```
nagi-v2/
├── crates/
│   ├── nagi-core/   # 纯领域模型 + 状态机，无 I/O，#![forbid(unsafe_code)]
│   ├── nagi-ipc/    # 协议类型：legacy(JSON 适配) + typed(M4)
│   ├── nagi/        # 治理器二进制 + CLI（M1–M3 主体）
│   └── nagi-hw/     # M4 特权执行层（骨架；Rust 化的 panafanpwr SV1，既定目标）
├── data/
│   └── platforms.toml        # 平台数据表（脚本从上游再生成）
├── scripts/
│   ├── deploy.sh / rollback.sh        # 上线 / 秒级回滚
│   ├── repro-build.sh                 # 复现构建 + 校验和
│   ├── gen_platforms.py               # 平台表再生成 + --check 漂移告警
│   ├── gen_oracle.py                  # 从 Python oracle 生成对拍 fixture
│   ├── shadow-soak.sh / shadow_*.py   # 影子灰度对拍（共享温度样本，B7）
│   └── run-all-tests.sh               # 全部验收门禁
├── sentinel/nagi-sentinel.sh          # 独立热哨兵（§11.3(a)）
├── systemd/                           # 单元 + drop-in + 哨兵 timer
└── tests/                             # （Rust 测试在各 crate 内，见下）
```

## 构建

离线、锁定依赖（`rust-toolchain.toml` 固定 1.93.1）：

```sh
cargo build --release --offline --locked -p nagi
```

产物：`target/release/nagi`（治理器 + CLI 二合一，约 590 KB，无解释器）。

## 使用

```sh
# 影子模式：只决策、不写寄存器（与 Python 版并行观察）
nagi --dry-run

# 前台接管（真正写 EC 曲线；正常由 systemd 管理）
nagi --config /etc/nagi.conf

# 排障 CLI（说现有 JSON 协议）
nagi status
nagi sensors                 # 只读 EC 遥测（温度 + AML 状态）
nagi pl 6                    # 自定义功耗上限（3-20W，同时设 PL1/PL2）
nagi pl --reset              # 回退：重应用系统功率档，由固件重新推导限值
nagi fan-profile cool
nagi fan-profiles
```

### 执行层补丁（`nagi sensors` / `nagi pl`）

上游 `panafanpwrd` 既没有读路径也没有 PL 写路径。这两个能力**不能**另起一个特权助手进程
（`DESIGN §1.2-7` 要求 EC 访问串行，`/proc/acpi/call` 是"写表达式再读回"的两步操作，两个
进程会互相抢答），所以它们加在**同一个**执行层里，各由一个幂等补丁脚本安装：

```sh
sudo scripts/panafanpwrd-state-patch   # 只读遥测：EC50 温度 + AML 状态
sudo scripts/panafanpwrd-pl-patch      # 守卫式功耗上限：set-power-limits
# 两者都支持 --check / --revert，首次会存 .panafanpwrd.pre-*-patch
```

`deploy.sh` 会安装它们，并放入 `systemd/panafanpwrd-ppd.service.d/40-executor-patches.conf`，
以 `ExecStartPre` 在每次 (re)start 重申——上游 `make install` 能静默覆盖它们，但下次启动会自愈。
任一命令不存在时，对应的 nagi 子命令会明确报"不可用"并退出 1（**不会**假装成功）。

**只读保证（state）**：只读温度 bank 寄存器（`0x66/0x60/0x61/0x70/0xA1`）；控制寄存器
（`0x77/0x79/0xCA/0xCB`）永不入表——它们的唯一读法会先写 0。零 EC 写入、零 await。

**守卫（pl）**：`pl1/pl2` 必须在 `[3, 20] W` 内，越界**拒绝而不是钳位**（且拒绝时零寄存器写入）；
`0x00` 永不写入；非 SV1 平台直接拒绝。守卫在**特权侧**独立执行一遍——不信任客户端。

**PL 为什么有独立心跳**：`0xCA/0xCB` 是直写（绕过 `SEPL`），会被 `REPL` 冲掉——而冲掉它的
不止唤醒：`panafanpwrd-resume.service` 在**每次**唤醒都会重应用功率档（与睡眠长短无关），
短 s2idle 周期又不会触发 30s 的 resume-gap 检测。所以除"跟着曲线写"之外，PL 还有自己的
心跳（`pl_reassert`，默认 60s；只写 PL、不动曲线）。

### 闭环功耗治理（Stage B）

`pl_watts` 给的是**固定上限**；`pl_target_c` 给的是**目标温度**，治理器据此推导 PL：

```ini
[governor]
pl_target_c = 45      # 目标封装温度（与 pl_watts 互斥）
```

控制律是**纯函数**（`nagi_core::pl_step`），可离线重放与单测：死区 ±1 °C、每步 ≤2 W、
20 s 一次（被控对象 τ≈2–8 s）、85 °C 硬反射到地板、**恢复不超过基线**（所以空闲时不会把
上限抬到最大）。被控对象实测（`t ≈ 34.2 + 1.29×PL`，满载可达 40–60 °C）、参数依据与
可证伪预测见 `../docs/CLOSED-LOOP.md`。**默认关闭**。

## 上线 / 回滚

```sh
sudo scripts/deploy.sh --build        # 安装二进制 + 单元，restart nagi.service
sudo scripts/deploy.sh --build --dry-run   # 只安装，不 restart（保留旧单元在跑）
sudo scripts/rollback.sh              # 秒级回到 Python 治理器
```

`deploy.sh` 把被覆盖的文件备份到 `/root/nagi-v2-backup`；
`rollback.sh` 缺失时回退到 `/root/nagi-backup/deployed`。回滚演练见 `DEPLOYMENT.md`。

## 测试

```sh
scripts/run-all-tests.sh              # Rust + oracle 对拍 + 移植的 Python 套件 + 平台表漂移
```

覆盖（DESIGN.md §7）：

- **状态机**：转移逐行测试 + `oracle.json` 与 Python `nagi.py` 随机对拍
  （`scripts/gen_oracle.py` 生成，`crates/nagi-core/tests/oracle.rs` 回放）。
- **协议**：claim 解析、握手、覆盖率前提、指纹，含恶意/漂移输入。
- **客户端**：`fan-speed 0 → fan-profile → status` 顺序、失败与并发告警。
- **集成**：`test_loop_integration.py` 的 S1–S5 端口 +
  影子 `replay` 决策流（`crates/nagi/tests/loop_integration.rs`、`replay.rs`）。
- **属性**：任意温度序列下 `desired ∈ {Quiet, Cool}`（`oracle.rs`）。

> `proptest` / `Kani` 不在离线依赖内（§12 待办），已用确定性的长随机游走
> 覆盖同类不变量；接入在线 registry 后可平替。

## 设计要点的落点

| 设计/勘误 | 实现 |
|---|---|
| B1 claim ≠ fact | `nagi-core::model::Observed`（运行时）；`Fact`/`Belief`/`WriteOnly` 为**设计预留的类型演示**（§10.1），不参与运行时 |
| B2 事件是触发器，心跳是主机制 | `reassert_period` 非对称心跳**已在生产生效**；`Event` 类型已定义，**仅 M4 强类型 IPC 才投递**（M1–M3 走 legacy JSON，无事件流） |
| B3 `override:0` → Unknown | `nagi-ipc::legacy::parse_observed`（见 §4 的"故意更严格"） |
| B4 `last_write_ok` 只是提示 | `Ledger::record_write`，从不据此判定 EC 状态 |
| B5 结构性串行化 | 执行层仍为上游单线程 actor；治理器只读 sysfs |
| B6 冷启动绑定 EC 生命周期 | `Bootstrap::reset` 于 `EcInitialized`/重连时重绑 |
| B7 共享温度样本 | `scripts/shadow-soak.sh` 单次采样喂两实现 |
| T1 `CLOCK_BOOTTIME` | `clock.rs` 读 `/proc/uptime`（安全 Rust，不用 `Instant`/`libc`） |

## 安全 / fail-safe

- 治理器 `#![forbid(unsafe_code)]`，无特权，沿用 `10-hardening.conf` 沙箱。
- 基线 cool；`ExecStopPost` 拉回 cool；`RestartSteps` 防抖；`panic=abort`。
- 独立热哨兵（`sentinel/` + timer）三条触发路径**均已接线并实测**：
  1. 温度 ≥ `NAGI_SENTINEL_CEIL_C`（默认 90）持续 N 次；
  2. `systemctl is-active <unit>` 进入 `failed`；
  3. **心跳超时**（`nagi --heartbeat PATH` 每 tick 写；默认
     `/run/nagi-sentinel/heartbeat`，由 `nagi.service` 与 tmpfiles 保证存在）。
     心跳**内容是 `CLOCK_BOOTTIME` 秒**（同 `/proc/uptime`），故不受墙钟/NTP 跳变影响。
  触发动作：`nagi fan-profile cool` + `systemctl stop nagi.service`，且受**冷却**
  （`COOLDOWN_SECS`，默认 300s）抑制重复写。
  **不用日志新旧判存活**——健康治理器稳态下可长时间无日志。
  **挂起安全**：BOOTTIME 本身**包含**挂起时间，所以哨兵额外用「自己上次运行至今」
  判断是否刚 resume/被饿死（`GRACE_SECS`，默认 90s，须 < `STALE_SECS`），
  命中则本轮跳过心跳检查——否则长挂起唤醒后会误杀治理器。
  回归守卫见 `sentinel/drill.sh`（**7 例**：过热 / failed / hung-alive / healthy /
  心跳新鲜 / **resume 宽限** / **冷却抑制**）。

## 设计要点的运行时状态（避免高估）

| 类型/机制 | 运行时状态 |
|---|---|
| `Observed` / `parse_observed` / `Verdict` / 非对称心跳重写 | **已在生产生效** |
| 哨兵心跳（`nagi --heartbeat` → 哨兵读**内容** `CLOCK_BOOTTIME`） | **已在生产生效**（生产单元已传 `--heartbeat`；tmpfiles 保证目录） |
| `Fact` / `WriteOnly` | 类型演示（§10.1）：`Fact` 的不可构造由 **compile_fail doctest** 机器验证，`WriteOnly` 由单测覆盖 |
| `Belief` | 仅单测引用；运行时不使用 |
| `Event` / `Push` | 类型已定义；**M4 强类型 IPC 才投递**。M1–M3 走 legacy JSON，执行层不推事件 |
| `HwStatus` / `LastWriteWire` | **已删除**（M4 观测形状，当前无人消费；M4 落地时再加） |
| `Ledger.last_write_ok` / `LastWrite` / `record_write` | **已删除**（只写不读；B4 的"不把写入当事实"已由结构保证：`Observed` 才是唯一状态） |
| `nagi-hw` | 骨架，未接线 |

## 与 DESIGN.md 的偏差（均记录在案）

1. **`proptest`/`Kani` 用确定性随机游走替代**（离线依赖约束），见上。
2. **无 `libc`/`nix`**：`CLOCK_BOOTTIME` 改读 `/proc/uptime`；等待用
   `std::thread::sleep`（避免引入 `unsafe`，计时基准仍是 BOOTTIME）。
3. **本地 tracing 订阅器自实现**（不引 `tracing-subscriber`，它不在离线 registry）。
4. **M4 未实现**：`nagi-hw` 仅在 cargo 中保持可编译骨架，单元为草稿；
   强类型 `Request/Push`/`FanSpeed` 已就绪，但**用 `nagi-ipc` 的 `m4` feature 门控**
   （默认关闭，仅 `nagi-hw` 与 `--all-features` 打开），对应设计"§5：M1–M3 不强依赖"。
   接线**属既定目标**（DESIGN.md §13），前置条件满足后启动。
5. 配置默认独立 `/etc/nagi.conf`（§12-D3 备选），不改上游 `panafanpwrd.conf`；
   两者可共存，`--config` 可切回共享文件。
6. **`parse_observed` 故意比 Python `profile_of` 更严格**：畸形 override 后缀
   （`override:0x10` / `override:1e2` / `override:+5` / `override:abc`）Python 归
   `manual`（让位），Rust 归 `Unknown`（接管）。真实 daemon 只发十进制
   `override:0..=100`，因此该分叉当前不可达；但方向是 **fail-safe＝更凉**——
   Python 的宽容会让治理器把控制权让给一个并不存在的"手动速度"，Rust 则强制对账。
   此行为由 `oracle.rs` 的畸形用例锁定，防止未来被"对齐"回去。
7. **删除了设计列出但无人消费的字段/类型**（见上表）：`Ledger.last_write_ok`
   系、`HwStatus`/`LastWriteWire`。设计把它们列为 M4/审计预留，但当前运行时无人
   读取；按"无冗余"原则删除，M4 需要时再加回。
8. **复现构建用 `--remap-path-prefix`**（不是设计 §11.3(c) 写的 `-C
   remap-path-prefix`——本机 rustc 拒绝后者，见 `repro-build.sh`）。

---

## 修订记录（AI）

> 本文件由 AI 助手（OpenCode · DeepSeek V4.1 Flash）于 2026-10-06 修订：
> 把 M4 的定位由"可选、推荐不做"同步为"既定目标"（与 `DESIGN.md` §13 一致），
> 涉及顶部"落地范围"、状态表、仓库结构注释、偏差 #4。其余未改。

