# sv v2

温度驱动的风扇 quiet/cool 治理器（Panasonic CF-SV1）—— `DESIGN.md` 的落地实现。

**落地范围：完整的两进程系统。** 非特权治理器 `sv` 通过强类型 IPC（`/run/sv/control.sock`）
驱动特权执行层 `sv-hw`；`sv-hw` 是唯一的 EC 写者，上游 Python `panafanpwrd` 已退役。

> **现状（2026-11-14）：真机常态运行，收尾/证据化仍在进行（未认证）。** 两进程系统在真机运行
> （连续风扇 `0x77` + VR/die/皮肤 PL 回路）；
> 对外部写者（PPD / 内核 `platform_profile`）已有**所有权协议**（`docs/OWNERSHIP.md`）。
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
│   ├── deploy.sh / rollback.sh        # 上线 / 秒级回滚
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

离线、锁定依赖（`rust-toolchain.toml` 写的是 1.93.1；本机用发行版 rustc，实际版本以
`rustc --version` 为准，该文件在非 rustup 环境是惰性的）：

```sh
cargo build --release --offline --locked -p sv
```

产物：`target/release/sv`（治理器 + CLI 二合一，无解释器）。体积不写死在这里（会腐），
要看就 `stat -c %s target/release/sv`。

## 使用

完整的命令、退出码（0/1/2/3/4）、两个进程与权限边界：`man sv`（`deploy.sh` 会安装）。

```sh
# 影子模式（别名 --shadow）：写命令只打印将要发送的内容、不连执行器；
# 守护进程只决策、不写 EC（前台跑治理器，所以带 --once 才是一次性试跑）。
sv --dry-run --once
sv --dry-run pl 12          # [dry-run] would send pl 12（不写 0xCA/0xCB）
sv --dry-run mode system    # [dry-run] would write /var/lib/sv/mode = system（不落盘）
sv --dry-run intent auto    # 同上：策略文件也只打印、不写
sv --json --dry-run pl 12   # {"ok":true,"dry_run":true,"would_send":"pl","args":["12"]}
sv --dry-run fan-speed 40   # 同形：fan-speed/reset/resume/fan-profile <curve> 都适用

# 一键归位（幂等）：释放 fan 覆盖 → 清自定义 PL → cool 曲线 → mode=system → tier=auto → turbo=auto
sv --dry-run restore        # 只看五步计划（含 turbo 归位），不改任何状态
sv restore                  # 真跑；不停服务、不改 autostart、不删配置；连 turbo 也归位 auto
sv mode sv                  # 想回到闭环时

# 前台接管（真正写 EC 曲线；正常由 systemd 管理）
sv --config /etc/sv.conf

# 排障 CLI（说现有 JSON 协议）
sv help                    # 一屏帮助（术语表/示例/参数语法在 sv help --all）
sv status                  # 人话摘要：control/executor/fan claim/fan src/PL/power/cpu/ppd/tier/temps
                           # ppd 由本机 `busctl` 本地读（非特权侧），行尾标 `(busctl)`；
                           # 读失败 = unknown，绝不沿用旧值（执行器不再观察 PPD，S6/F2）
                           # control 是控制方式（system|sv，与 sv mode 同轴；--json 同名字段）
                           # 文件缺失 = 正常默认（control system / tier auto）；坏值 = unknown，
                           # --json 里 control/intent 为 null，并带 *_source (file|missing|invalid)
                           # 与 *_error；fan src 缺失不显示、坏值显示 unknown（--json null +
                           # fan_source_error）
                           # fan src 是 governor 发布的来源：continuous|manual|released|ec
                           # power 显示 unavailable 是正常的瞬时态：RAPL 速率需要 >=0.5 s 的
                           # 两次采样，刚启动/刚重启后的第一次 status 没有基线（S15）
                           # tier 是生效档位；intent=auto 时显示 governor 按 AC 负载选出的档位与
                           # 依据（auto: performance (load; load 15.0W)）；与用户档位文件不同
                           # （电池折叠成 power-saver；mode=system 时是 balanced，因为 EPP
                           # 已交还 PPD）时括号注明
sv intent                  # 读用户意图：auto | power-saver | balanced | performance
sv intent auto             # 默认：AC 上按负载自动在 balanced/performance 间切换（entry 13W/5s，
                           # exit 7W/60s；升档最小驻留 5s、降档 60s，所以暂停后恢复不用再等一分钟；
                           # 电池强制 power-saver；mode=system、传感器失联或读不到功率时保持当前
                           # 档，不升档）。12W 级的轻 3D/老游戏不会自动升档（已知边界）；玩游戏可
                           # 手动 `sv intent performance`。EPP 由 `sv-epp.path` 事件触发（≤1s），
                           # `sv-epp.timer` 5s 兜底。
sv intent performance      # 手动钉死一档（手动档优先，auto 不再接管）
sv sensors                 # 原始 EC 遥测 JSON（温度 + AML 状态），不是人话摘要
sv policy --kv             # 策略文件唯一读取入口（mode/tier/turbo/guard/manual/fan-source/AC/EPP/实际值）
                           # turbo/turbo_guard/no_turbo_guarded 是睿频策略、保护闸与最终写值；
                           # epp/no_turbo 是期望值；epp_applied/epp_actual_* 是 sv-epp 回读的实际值：
                           # ok = sv 模式且值一致；delegated = mode=system 已交还 PPD（PPD 改档
                           # 是预期，不算失败）；error = 写了但节点没吃下去；missing = 还没跑过
sv pl                      # 只读：当前生效的 PL（"10/10 W" 或 "firmware default"）
sv pl 6                    # 自定义功耗上限（3-20W，PL1=PL2=6）
sv pl 15 20                # 非对称：PL1=15W（连续）、PL2=20W（短时），即 AC 性能档包络
sv pl --reset              # 重应用系统功率档，由固件重新推导限值（不是撤销！）
sv pl --clear              # 撤销自定义上限：把 0xCA/0xCB 交还固件，闭环继续跑
                           # 两者都会释放风扇（_FSL=0）并清掉手动风扇标记；连续环在下一拍
                           # 重新拿走风扇（外部释放也会被检测到并重取）
                           # （pl_per_tier=true 时治理器每步会重推自己的包络，手动上限是临时的）
sv fan-profile             # 只读：executor 的 fan 声明（claim），不是 EC 回读
sv fan-profile cool        # 选曲线（list 列出固件曲线）；并清除手动风扇标记
                           # sv fan-speed N>0 会在 /run/sv-sentinel/manual-fan 留标记，governor
                           # 据此把 fan src 报成 manual（N=0、fan-profile、restore、off 清除）

# 机器可读（默认给人读，--json 给机器读；位置随意：sv --json mode / sv mode --json）
# status 默认是人话摘要、--json 是执行器完整回包；sensors 两种模式都是原始 JSON。
sv --json fan-profile list  # {"reply":"table","entries":{...}}（默认是两列人话表）
sv --json pl 6              # {"reply":"ack"}（默认一行 ok）
sv --json pl                # {"pl1":10,"pl2":10}（固件默认时两个 null）
sv --json fan-profile       # {"fan":"auto:quiet"}
sv --json intent            # {"intent":"power-saver"}
sv --json mode              # {"mode":"sv"}
sv --json autostart status  # {"ok":true,"units":{...},"tray_login":"absent","tray_unit":"enabled",...}
sv --json off --dry-run     # {"ok":true,"dry_run":true,"steps":[...],"warnings":[]}

# 服务生命周期（headless / agent 友好，无交互提示）
sv off                     # 本次停止（要 sudo）：停哨兵 → 停治理器 → 停 epp/soak 的定时器
                           # 不改 turbo（保留用户选择）；全部归位用 sv restore
                           # 与其正在跑的 oneshot → 释放风扇/PL → 最后停执行器
sv on                      # 反向拉起（执行器先于治理器）
sv autostart status        # 六个单元 enablement + 托盘 user unit（enabled/installed/not-installed/masked）+ legacy XDG 项；on|off 整组切换

# 单条命令的帮助（与命令表同源，不会漏命令）
sv help pl
```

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
`hidden=1` 并退出；`--at-login` 读到 hidden 就直接退出，不 spawn。菜单里只有
**Quit tray**，没有单独的隐藏项。隐藏状态记在 `~/.local/state/sv/tray.state`。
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
`0x00` 永不写入；非 SV1 平台直接拒绝。守卫在**特权侧**独立执行一遍——不信任客户端。

**PL 为什么有独立心跳**：`0xCA/0xCB` 是直写（绕过 `SEPL`），会被 `REPL` 冲掉——而冲掉它的
不止唤醒：`panafanpwrd-resume.service` 在**每次**唤醒都会重应用功率档（与睡眠长短无关），
短 s2idle 周期又不会触发 30s 的 resume-gap 检测。所以除"跟着曲线写"之外，PL 还有自己的
心跳（`pl_reassert`，默认 60s；只写 PL、不动曲线）。

### 闭环功耗治理

`pl_watts` 给的是**固定上限**（与 `pl_per_tier` 互斥）；生产用的是 `pl_per_tier`：档位的
包络（10/17/20 W）是**天花板**，VR/结温把它压下、皮肤裕度把它抬起
（`sv_core::pl_envelope_step` + `pl_skin_backstop`，纯函数、可离线单测），日志报**实际施加**
的 PL。旧的封装闭环（`pl_target_c` → `pl_step`）**已删除**（§11 R3）。

## 语言 / Languages

- **托盘界面**（图标菜单、详情、Tooltip）跟随系统语言，按 **gettext 的顺序**：
  `LANGUAGE`（冒号列表，且 locale 不是 `C`/`POSIX` 时）→ `LC_ALL` → `LC_MESSAGES` → `LANG`；
  值会去掉 `.encoding`/`@modifier`、转小写；`zh*` → 中文，其余 → 英文。
  例：`LANG=en LANGUAGE=zh_CN:en sv-tray` 是中文界面，`LC_ALL=C` 是英文。
- **命令行输出与 `sv help` 保持英文**：它们是给脚本/代理/日志看的，翻译会带来两份需要同步维护
  的文案，漂移风险大于收益。
- 需要中文的信息时，用 `sv overview` 或托盘，**不要解析 `sv help`**。

## 上线 / 回滚

```sh
sudo scripts/deploy.sh --build        # 安装二进制 + 单元，restart sv.service
sudo scripts/deploy.sh --build --dry-run   # 只安装，不 restart（保留旧单元在跑）
sudo scripts/rollback.sh              # 秒级回到 Python 治理器
```

`deploy.sh` 把被覆盖的文件备份到 `/root/sv-v2-backup`；
`rollback.sh` 缺失时回退到 `/root/sv-backup/deployed`。回滚演练见 `DEPLOYMENT.md`。

## 测试

```sh
scripts/run-all-tests.sh              # Rust 测试 + clippy + rustfmt + 移植的 Python 套件
```

覆盖（DESIGN.md §7）：

- **状态机**：转移逐行测试 + `plan_action` 决策表 + 心跳周期（`crates/sv-core/src/governor.rs` 内测）。
- **行为保持**：`cargo test -p sv-sim refactor_trace` 把 7 个场景（含 `system-handback`）的逐拍行为与
  `crates/sv-sim/traces/` 比对；重构不得改变它（`UPDATE_TRACE=1` 是唯一的显式再生成入口）。
- **协议**：claim 解析、握手、覆盖率前提、指纹、`Request` 线形/未知字段拒绝（`sv-ipc` 内测）。
- **客户端**：`fan-speed 0 → fan-profile → status` 顺序、失败与并发告警。
- **集成**：`test_loop_integration.py` 的 S1–S5 端口（`crates/sv/tests/loop_integration.rs`）。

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
| B4 `last_write_ok` 只是提示 | `Ledger::record_write`，从不据此判定 EC 状态 |
| B5 结构性串行化 | 执行层仍为上游单线程 actor；治理器只读 sysfs |
| B6 冷启动绑定 EC 生命周期 | `Bootstrap::reset` 于 `EcInitialized`/重连时重绑 |
| B7 共享温度样本 | 影子脚手架已随 Python oracle 退役删除；现由 `sv --dry-run` 用同一 tick 的样本决策 |
| T1 `CLOCK_BOOTTIME` | `clock.rs` 读 `/proc/uptime`（安全 Rust，不用 `Instant`/`libc`） |

## 安全 / fail-safe

- 治理器 `#![forbid(unsafe_code)]`，无特权，沿用 `10-hardening.conf` 沙箱。
- 基线 cool；`ExecStopPost` 拉回 cool；`RestartSteps` 防抖；`panic=abort`。
- 独立热哨兵（`sentinel/` + timer）三条触发路径**均已接线并实测**：
  1. 温度 ≥ `SV_SENTINEL_CEIL_C`（默认 90）持续 N 次；
  2. `systemctl is-active <unit>` 进入 `failed`；
  3. **心跳超时**（`sv --heartbeat PATH` 每 tick 写；默认
     `/run/sv-sentinel/heartbeat`，由 `sv.service` 与 tmpfiles 保证存在）。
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
- 执行器 `sv-hw` 硬绑定 `/proc/acpi/call`，模块不在时 systemd 直接 `226/NAMESPACE`。
  2026-11-04 的 F44→F45 升级把 dkms 源码删了，`sv-hw` 因此重启 4291 次且无人发现；
  现在由 `sv-acpi-guard.service`（排在 `sv-hw` 之前，模块已在则跳过）用本地缓存的
  `acpi_call-dkms` 包重建并加载，哨兵也会在 crash loop 时点名「acpi_call 没加载」。

## 设计要点的运行时状态（避免高估）

| 类型/机制 | 运行时状态 |
|---|---|
| `Observed` / `parse_observed` / `Verdict` / 非对称心跳重写 | **已在生产生效** |
| 哨兵心跳（`sv --heartbeat` → 哨兵读**内容** `CLOCK_BOOTTIME`） | **已在生产生效**（生产单元已传 `--heartbeat`；tmpfiles 保证目录） |
| `Fact` / `Belief` / `WriteOnly` / `Event` / `Push` | **已删除**（§7.0 清理：无人消费的预留类型，运行时从未使用） |
| `HwStatus` / `LastWriteWire` | **已删除**（M4 观测形状，当前无人消费；M4 落地时再加） |
| `Ledger.last_write_ok` / `LastWrite` / `record_write` | **已删除**（只写不读；B4 的"不把写入当事实"已由结构保证：`Observed` 才是唯一状态） |
| `sv-hw` | 已部署的唯一 EC 写者 |
| `sv-acpi-guard.service` | **已部署**：`/proc/acpi/call` 缺失时用 `/var/lib/sv/packages/acpi_call-dkms.rpm` 重建模块（2026-11-04 升级事故的自愈；缓存刷新见 `DEPLOYMENT.md`） |

## 与 DESIGN.md 的偏差（均记录在案）

1. **`proptest`/`Kani` 用确定性随机游走替代**（离线依赖约束），见上。
2. **无 `libc`/`nix`**：`CLOCK_BOOTTIME` 改读 `/proc/uptime`；等待用
   `std::thread::sleep`（避免引入 `unsafe`，计时基准仍是 BOOTTIME）。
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

## 修订记录（AI）

> 本文件由 AI 助手（OpenCode · DeepSeek V4.1 Flash）于 2026-10-06 修订：
> 把 M4 的定位由"可选、推荐不做"同步为"既定目标"（与 `DESIGN.md` §13 一致），
> 涉及顶部"落地范围"、状态表、仓库结构注释、偏差 #4。其余未改。

