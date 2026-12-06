# sv v2

温度驱动的风扇 quiet/cool 治理器（Panasonic CF-SV1）—— `DESIGN.md` 的落地实现。

**落地范围：完整的两进程系统。** 非特权治理器 `sv` 通过强类型 IPC（`/run/sv/control.sock`）
驱动特权执行层 `sv-hw`；`sv-hw` 是唯一的 EC 写者（唯一例外：热哨兵在**确认执行器已停止**后
直写释放，见「安全 / fail-safe」一段），上游 Python `panafanpwrd` 已退役。

> **现状（2026-11-21，r169）：真机常态运行；24 h 窗口已取消，未认证，代码已推 Gitea。**
> 两进程系统在真机运行
> （连续风扇 `0x77` + VR/die/皮肤 PL 回路）；
> 对外部写者（PPD / 内核 `platform_profile`）已有**所有权协议**（`docs/OWNERSHIP.md`）。
>
> **平台支持：只有 `CFSV1*`**（CF-SV1 系列）。配置只选风扇档名，不能新增机型；完整说明
> 和“新机型真正需要什么”见 `docs/PLATFORMS.md`。
> **与上游 `panafanpwr` 的关系：借鉴其 EC 接口认知、独立实现——不依赖、不反哺。**

## 状态

| 里程碑 | 内容 | 状态 |
|---|---|---|
| M1 | `sv-core` 纯状态机 + 单测（转移表 / 决策表 / 属性） | ✅ |
| M2 | `sv` 治理器 + 影子模式（`--dry-run` 说现有协议） | ✅ |
| M3 | 接管写 + systemd 单元 + 回滚 + 热哨兵 | ✅ |
| M4 | `sv-hw` 执行层 + 强类型 IPC | ✅ 已部署（唯一 EC 写者） |

## 仓库结构

```
sv-v2/
├── crates/
│   ├── sv-core/   # 纯领域模型 + 状态机 + 控制器（fan/pl/curve/policy/publish/sensor），无 I/O
│   ├── sv-client/ # 客户端层：策略文件读取/写入、socket、快照、渲染，CLI/托盘共用
│   ├── sv-sim/    # 离线植物模型 + 场景 + 证据回放
│   ├── sv-ipc/    # 协议类型：typed(强类型控制协议) + observe(观测词表)
│   ├── sv/        # 治理器二进制 + CLI
│   ├── sv-hw/     # 特权执行层：唯一 EC 写者
│   └── sv-tray/   # 托盘（ksni）：只读状态 + 写意图文件
├── scripts/
│   ├── deploy.sh / rollback.sh        # 上线 / 恢复上一代 v2 release
│   ├── repro-build.sh                 # 复现构建 + 校验和
│   ├── soak-*.py / sv-epp.sh          # soak 采样/判读/驱动 + EPP 应用
│   ├── sv-acpi-guard.sh               # acpi_call 缺失时本地修复（升级事故自愈）
│   └── run-all-tests.sh               # 全部验收门禁
├── sentinel/sv-sentinel.sh            # 独立热哨兵（§11.3(a)）
├── systemd/                           # 单元 + drop-in + 定时器
├── docs/                              # 设计文档（历史参考，代码为准；见 docs/README.md）
└── tests/                             # （Rust 测试在各 crate 内，见下）
```

## 构建

离线、锁定依赖。三个版本数字分开说：编译契约 = `Cargo.toml` 的 `rust-version = 1.89`；
rustup pin = `rust-toolchain.toml` 的 1.100.0；本机发行版 rustc = 1.100.0（该文件在非 rustup
环境是惰性的，以 `rustc --version` 为准；MSRV `rust-version = 1.89` 是另一回事）：

```sh
cargo build --release --offline --locked -p sv
```

产物：`target/release/sv`（治理器 + CLI 二合一，无解释器）。体积不写死在这里（会腐），
要看就 `stat -c %s target/release/sv`。

## 使用

命令细节以 `man sv` / `sv help --all` 为准（`deploy.sh` 会安装 hand-written 的 man page；
它与 `sv help` 各写一份，选项以 `sv help` 的实际输出为准，man 只是速查）。
这里只列日常入口：

```sh
sv status                  # 人话摘要（10 行）：control/executor/fan claim/fan src/PL/power/
                           # cpu/ppd/tier/temps；ppd 是本地 busctl 读，失败=unknown（不沿用旧值）
sv policy --kv             # 策略文件唯一读取入口（mode/tier/turbo/guard/AC/EPP/实际值）
sv tier [auto|...]         # 默认 auto：AC 上 全核忙 10 s 进、任一核空 60 s 出；电池强制省电
sv turbo [auto|on|off]     # 睿频策略；自动档 / 非法文件 / 电源未知下写入被拒绝
                           # （拒绝理由见 `sv help turbo`；mode=system 的 AC 上 sv 仍管睿频）
sv firmware [on|off]       # 控制方式；on 把风扇/PL/EPP 交还固件/PPD，off 回到闭环 sv
                           # `sv intent` / `sv mode` 只是隐藏兼容别名，不是主入口
sv --dry-run --once        # 影子跑一拍：只决策、不写 EC（`--once`/`--max-ticks N` 均隐含 --dry-run）
sv --dry-run restore       # 5 行计划（6 个动作）：风扇+PL 交还、cool、mode/tier/turbo 归位
sv restore                 # 真跑；不停服务、不改 autostart、不删配置
sv off / sv on             # 停/起整套（off 不改 turbo；autostart 不动）
sv autostart status        # 六个系统单元 + 托盘 user unit 的 enablement
sv doctor [--all|--json]   # 15 项只读自检；默认只报异常；非 root 也能跑（运行哈希标 unverified）
```

机器可读：成功时 `--json` 是原 envelope；**失败时 stdout 恰好一个**
`{"ok":false,"error":"…"}`。`sv sensors` 两种模式都是原始 JSON。
`sv status --json` 的 PPD 字段有两条契约：`ppd`/`ppd_error` 是**执行器遗留字段**，v2 里恒为
`null`（执行器不再观测 PPD，只保留 wire 形状）；当前真值看 `ppd_local`/`ppd_local_error`
（非特权侧 `busctl` 读，失败时 profile 为 null 并带 error），`ppd_source` 给出
`local|error|unknown`。**按字面读 `ppd` 的脚本会永远拿到 null。**
EC 写命令（`pl`/`fan-speed`/`fan-profile`/`restore` 的 EC 半）只接受 root 或 `sv` 服务账号；
`sv-ctl` 组只有读权限。

**退出码**（脚本/agent 可依赖）：`0` 成功、`1` 运行失败、`2` 用法错误、
`3` 执行器没有可用答复、`4` 执行器明确拒绝。`3` 和 `4` 分开，脚本才不会把
"没人应答"当成"策略说不"去重试。

### 托盘（`sv-tray`）

```sh
sv-tray                    # 手动启动：显示图标（并清掉“已隐藏”）
sv-tray --at-login         # 登录自启用：记住的是隐藏就直接退出（不常驻）
sv-tray --show             # 没在跑就显示启动；在跑则 already running
sv-tray --hide             # 记住 hidden=1 并结束托盘
sv-tray --quit             # 结束托盘进程（隐藏状态不受影响）
sv-tray --status           # running / not running (hidden|visible at next login)
sv-tray autostart on|off|status   # 每用户的 systemd unit + 应用菜单项（不是 XDG 登录项）
```

**托盘进程只在图标显示时运行**：没有“隐藏但常驻”的状态。隐藏 = 记住
`hidden=1` 并退出；`--at-login` 读到 hidden 就直接退出，不 spawn。菜单包含四个档位、
固件开关、turbo、详情和退出；没有单独的隐藏项。隐藏状态记在
`~/.local/state/sv/tray.state`。
登录自启默认关（`sv-tray autostart off`），应用菜单里的 “SV Power Utility” 保留，
想用时点一下即可。注销图标而不是用 `Status::Passive`，因为 Plasma 会把 Passive
覆盖成“总是显示”。


### `sv sensors` / `sv pl`（只读遥测 + 守卫式 PL）

上游 `panafanpwrd` 既没有读路径也没有 PL 写路径。这两个能力**不能**另起一个特权助手进程
（`DESIGN §1.2-7` 要求 EC 访问串行，`/proc/acpi/call` 是"写表达式再读回"的两步操作，两个
进程会互相抢答），所以它们加在**同一个**执行层里（`sv-hw`）。

Python 执行器退役后，`sv-hw` 原生提供 `state`/`set-power-limits`，无需补丁脚本；
`deploy.sh` 对 `panafanpwrd-{state,pl}-patch` 的安装与那个 ppd drop-in 已删除（A8）；脚本文件
仍在仓库里，但已无人安装/调用（只保留供追溯）。

**只读保证（state）**：只读温度 bank 寄存器（`0x66/0x60/0x61/0x70/0xA1`）；控制寄存器
（`0x77/0x79/0xCA/0xCB`）永不入表——它们的唯一读法会先写 0。零 EC 写入、零 await。

**守卫（pl）**：`pl1/pl2` 必须在 `[3, 20] W` 内，越界**拒绝而不是钳位**（且拒绝时零寄存器写入）；
`0x00` 永不写入。守卫在**特权侧**独立执行一遍——不信任客户端。
（平台判定在**打开 EC 邮箱之前**：`sv-hw` 只驱动 `CFSV1*`，其他机型写记录并 exit 1；
治理器/`sv-epp`/CLI 读同一份记录，见 `docs/PLATFORMS.md`。`--force-platform` 只用于演练。）

**PL 为什么有独立心跳**：`0xCA/0xCB` 是直写（绕过 `SEPL`），会被 `REPL` 冲掉——而冲掉它的
不止唤醒：PPD / 模式切换也会重写。唤醒（含短 s2idle，r209 S1 起由 BOOTTIME 与 MONOTONIC
的差值检出）会触发一次曲线重断言，但持续风扇持扇（`override:<n>`）时曲线写会让位，PL 不能
指望它。所以除"跟着曲线写"之外，PL 还有自己的心跳（`pl_reassert`，默认 60s；只写 PL、不动曲线）。

### 闭环功耗治理

`pl_watts` 给的是**固定上限**（与 `pl_per_tier` 互斥）；生产用的是 `pl_per_tier`：档位的
包络（10/17/20 W）是**天花板**，VR/结温把它压下；皮肤裕度只做**有界下压**（`skin >= 43`，
没有抬升路径）（`sv_core::pl_envelope_step` + `pl_skin_backstop`，纯函数、可离线单测），
日志报**实际施加**的 PL。旧的封装闭环（`pl_target_c` → `pl_step`）**已删除**（§11 R3）。

## 语言 / Languages

- **托盘界面**（图标菜单、详情、Tooltip）跟随系统语言，按 **gettext 的顺序**：
  `LANGUAGE`（冒号列表，且 locale 不是 `C`/`POSIX` 时）→ `LC_ALL` → `LC_MESSAGES` → `LANG`；
  值会去掉 `.encoding`/`@modifier`、转小写；`zh*` → 中文，其余 → 英文。
  例：`LANG=en LANGUAGE=zh_CN:en sv-tray` 是中文界面，`LC_ALL=C` 是英文。
- **命令输出与 `sv help` 保持英文**：它们是给脚本/代理/日志看的，翻译会带来两份需要同步维护
  的文案，漂移风险大于收益。**例外**：`sv overview`、裸 `sv` 的交互菜单和托盘会跟随 locale
  （中文环境下是中文）；脚本不要解析这些人类可读输出，要机器数据请用 `--json`/`--kv`。
- 需要中文的信息时，用 `sv overview` 或托盘，**不要解析 `sv help`**。

## 安装（Debian 优先）

```sh
sudo apt install ./sv_*.deb        # acpi-call-dkms / dkms 是 Depends
sv doctor                          # 15 项只读自检
```

`Recommends` 带 `linux-headers-amd64`（DKMS 在内核升级后重建模块）和 `mokutil`（Secure Boot）。
安装/升级后包脚本会跑只读预检 `sv-acpi-preflight`：缺模块 / headers / MOK 时打印确切命令，
但**不会**自动 `apt`/`dkms`/`modprobe`，也不会让 dpkg 失败。Secure Boot 开时 MOK 是一次性交互
（`sudo dkms generate_mok && sudo mokutil --import /var/lib/dkms/mok.pub`，重启后登记）。

升级 sv 会重启栈（风扇/PL 短暂交还固件、soak 窗口作废），但**不会**重装/重建
`acpi-call-dkms`。RPM（Fedora/COPR）与 Arch 包的依赖/预检见 `DEPLOYMENT.md`。

## 上线 / 回滚

```sh
sudo scripts/deploy.sh --build             # 安装二进制 + 单元，restart sv.service
sudo scripts/deploy.sh --build --dry-run   # 只安装，不 restart（保留旧单元在跑）
sudo scripts/rollback.sh                   # 默认 --v2：恢复上一代完整 v2 release
sudo scripts/rollback.sh --check           # 只预检（文件/哈希/单元 ExecStart），零改动
```

`deploy.sh` 在安装前把当前完整 v2 集写进 `/root/sv-v2-backup/releases/<UTC>/`（保留最近 3 代）。
Python 治理器已退役：`--python` 只从已验证的 `sv.py` 快照恢复；本机没有，所以会**拒绝且零改动**。
`--prune-backups` 清理旧的按文件 `.bak`（默认只打印计划，`--yes` 才删）。部署/回滚细节见
`DEPLOYMENT.md`。

## 测试

```sh
scripts/run-all-tests.sh              # Rust 测试 + clippy + rustfmt + 移植的 Python 套件
```

覆盖（DESIGN.md §7）：

- **状态机**：转移逐行测试 + `plan_action` 决策表 + 心跳周期（`crates/sv-core/src/governor.rs` 内测）。
- **行为保持**：`cargo test -p sv-sim refactor_trace` 把 13 个场景（含 `system-handback`）的逐拍行为与
  `crates/sv-sim/traces/` 比对；重构不得改变它（`UPDATE_TRACE=1` 是唯一的显式再生成入口）。
- **协议**：claim 解析、握手、覆盖率前提、指纹、`Request` 线形/未知字段拒绝（`sv-ipc` 内测）。
- **客户端**：`fan-speed 0 → fan-profile → status` 顺序、失败与并发告警。
- **集成**：`test_loop_integration.py` 的 S1–S5 端口（`crates/sv-sim/tests/loop_integration.rs`）。
- **不覆盖**：`sv-sim` 不建模 vendor `0xFF`（没有 Staging/VendorPerf 场景）。该路径由
  `sv-core` 单测（`the_vendor_episode_writes_in_the_documented_order`、`manual + vendor`）
  与真机 journal 覆盖。

> `proptest` / `Kani` 不在离线依赖内（§12 待办），已用确定性的长随机游走
> 覆盖同类不变量；接入在线 registry 后可平替。

### soak 证据的字段语义（round 26）

- `sv-soak.timer` 每 5 min 写一行 `ec/evidence/soak.jsonl`；一行用**一个 `snapshot-lean`
  请求**取状态 + EC 读数（7 个寄存器，round 29 E3；托盘同样用它）；旧执行器会拒绝它，此时
  回退 `snapshot`（11 读），再回退 `status`+`state` 两个请求，行里分别记
  `read=snapshot-lean` / `snapshot` / `two-requests`（回退也用同一个 reducer，温度不会丢）。
- `reachable`：这一行有没有拿到执行器的回答（`false` 是采集失败，不是机器故障）。
- `journal_errors`：窗内 `sv`/`sv-hw` 的 **warning 及以上**日志行数（按 syslog priority，
  不再用 `error|failed` 英文关键词）。
- `trust_lost`：窗内 `skin trust lost` 的次数（安全方向，但必须计数）。

## 设计要点的落点

| 设计/勘误 | 实现 |
|---|---|
| B1 claim ≠ fact | `sv-core::model::Observed` 是唯一状态（写寄存器只产生 claim，从不产生 fact） |
| B2 事件是触发器，心跳是主机制 | `reassert_period` 非对称心跳**已在生产生效**；旧的事件枚举已随 §7.0 清理删除（无人投递） |
| B3 `override:0` → Unknown | `sv-ipc::observe::parse_observed`（见 §4 的“故意更严格”） |
| B4 `last_write_ok` 只是提示 | 已由结构保证：`Observed` 是唯一状态，`record_write` 已删除 |
| B5 结构性串行化 | 执行层仍为上游单线程 actor；治理器只读 sysfs |
| B6 冷启动绑定 EC 生命周期 | `Bootstrap::reset` 于 `EcInitialized`/重连时重绑 |
| B7 共享温度样本 | 影子脚手架已随 Python oracle 退役删除；现由 `sv --dry-run` 用同一 tick 的样本决策 |
| T1 `CLOCK_BOOTTIME` | `clock.rs` 读 `/proc/uptime`（安全 Rust，不用 `Instant`/`libc`） |

## 安全 / fail-safe

- 治理器生产构建 forbid unsafe（4 个 crate 根是 `cfg_attr(not(test), …)`），无特权，
  沿用 `10-hardening.conf` 沙箱；测试构建有 60 处受控 unsafe，依据见
  `ec/evidence/r169-unsafe-audit-20261121.md`。
- 基线 cool；`ExecStopPost` 拉回 cool；`RestartSteps` 防抖；`panic=abort`。
- 独立热哨兵（`sentinel/` + timer）三条触发路径**均已接线**（温度、`failed`、心跳超时都
  有断言用例；温度那条是**阈值置 0 的隔离演练**，真实 90 °C 过热未做 —— 见 `DEPLOYMENT.md`）：
  1. 温度 ≥ `SV_SENTINEL_CEIL_C`（默认 90）持续 N 次；
  2. `systemctl is-active <unit>` 进入 `failed`；
  3. **心跳超时**（`sv --heartbeat PATH` 每 tick 写；路径由 `sv.service` 传
     `/run/sv-sentinel/heartbeat`，二进制默认**不写**（`heartbeat: None`），目录由 tmpfiles 保证存在）。
     心跳**内容是 `CLOCK_BOOTTIME` 秒**（同 `/proc/uptime`），故不受墙钟/NTP 跳变影响。
  触发动作：`sv fan-profile cool` + `systemctl stop sv.service`，且受**冷却**
  （`COOLDOWN_SECS`，默认 300s）抑制重复写。
  **不用日志新旧判存活**——健康治理器稳态下可长时间无日志。
  **挂起安全**：BOOTTIME 本身**包含**挂起时间，所以哨兵额外用「自己上次运行至今」
  判断是否刚 resume/被饿死（`GRACE_SECS`，默认 90s，须 < `STALE_SECS`），
  命中则本轮跳过心跳检查——否则长挂起唤醒后会误杀治理器。
  回归守卫见 `sentinel/drill.sh`（每条用例都断言、失败退出非零；用例数以 drill 自己打印的为准：过热 / failed /
  hung-alive / healthy / 心跳新鲜 / **resume 宽限** / **冷却抑制** / **执行器死了会拉起** /
  **拉起冷却** / **执行器 crash loop（`activating/auto-restart` 算死）** /
  **缺 `acpi_call` 时点名原因** / **执行器活着时拒绝直写 `_FSL`** / **streak 损坏不崩**）。
- 执行器 `sv-hw` 硬绑定 `/proc/acpi/call`，模块不在时**二进制**报
  `/proc/acpi/call not found -- is the acpi_call module loaded?`（单元的
  `ReadWritePaths=-/proc/acpi/call` 带 `-`，systemd 不会在启动命名空间时失败成 `226/NAMESPACE`）。
  2026-11-04 的 F44→F45 升级把 dkms 源码删了，`sv-hw` 因此重启 4291 次且无人发现；
  现在由 `sv-acpi-guard.service`（排在 `sv-hw` 之前，模块已在则跳过）修复并加载：
  **Fedora** 用本地缓存的 `acpi_call-dkms` RPM 重建；**Debian** 由 dkms 的 kernel hook
  重建（guard 同时认 `/usr/src/acpi_call-*` 和 `/usr/src/acpi-call-*`），哨兵也会在
  crash loop 时点名「acpi_call 没加载」。

## 设计要点的运行时状态（避免高估）

| 类型/机制 | 运行时状态 |
|---|---|
| `Observed` / `parse_observed` / `Verdict` / 非对称心跳重写 | **已在生产生效** |
| 哨兵心跳（`sv --heartbeat` → 哨兵读**内容** `CLOCK_BOOTTIME`） | **已在生产生效**（生产单元已传 `--heartbeat`；tmpfiles 保证目录） |
| `Fact` / `Belief` / `WriteOnly` / `Event` / `Push` | **已删除**（§7.0 清理：无人消费的预留类型，运行时从未使用） |
| `HwStatus` / `LastWriteWire` | **已删除**（M4 观测形状，当前无人消费；M4 落地时再加） |
| `Ledger.last_write_ok` / `LastWrite` / `record_write` | **已删除**（只写不读；B4 的"不把写入当事实"已由结构保证：`Observed` 才是唯一状态） |
| `sv-hw` | 已部署的唯一 EC 写者 |
| `sv-acpi-guard.service` | **已部署**：`/proc/acpi/call` 缺失时修复并加载。Fedora 用 `/var/lib/sv/packages/acpi_call-dkms.rpm` 重建（缓存刷新见 `DEPLOYMENT.md`）；Debian 由 dkms 的 kernel hook 重建，guard 只做 `modprobe` + loader conf。 |

## 与 DESIGN.md 的偏差（均记录在案）

1. **`proptest`/`Kani` 用确定性随机游走替代**（离线依赖约束），见上。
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
   Python 的宽容会让治理器把控制权让给一个并不存在的"手动速度"，Rust 则强制对账。
   此行为由 `sv-ipc` 的单测锁定（`observe::tests::override_is_manual_only_for_a_positive_number`），
   防止未来被“对齐”回去。
7. **删除了设计列出但无人消费的字段/类型**（见上表）：`Ledger.last_write_ok`
   系、`HwStatus`/`LastWriteWire`。设计把它们列为 M4/审计预留，但当前运行时无人
   读取；按"无冗余"原则删除，M4 需要时再加回。
8. **复现构建用 `--remap-path-prefix`**（不是设计 §11.3(c) 写的 `-C
   remap-path-prefix`——本机 rustc 拒绝后者，见 `repro-build.sh`）。

---

## 修订记录

逐轮的改动与证据在 git 历史、任务书（`mint/sv-tasks`）和 `ec/evidence/` 里，
本文只保留当前事实；不再维护“AI 修订记录”一节（会腐，且与 git 重复）。

