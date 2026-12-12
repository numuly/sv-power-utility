# sv v2

温度驱动的风扇 quiet/cool 治理器（Panasonic CF-SV1）—— `DESIGN.md` 的落地实现。

非特权治理器 `sv` 通过强类型 IPC（`/run/sv/control.sock`）驱动特权执行层 `sv-hw`；
`sv-hw` 是**唯一的 EC 写者**（唯一例外：热哨兵在**确认执行器已停止**后直写释放，见
「安全 / fail-safe」）。上游 Python `panafanpwrd` 已退役。

## 平台与前提

- **只支持 `CFSV1*`**（CF-SV1 系列）：AML 路径、命令字节、寄存器和温度表都是 CF-SV1
  常量，配置只选风扇档名，不能新增机型；完整说明见 `docs/PLATFORMS.md`。
- **Secure Boot**：开启时首次安装需要一次性 MOK 登记；缺模块/headers/MOK 时只读预检
  会打印确切命令。
- **与上游 Python 执行器（`panafanpwrd`）的关系**：借鉴其 EC 接口认知、独立实现——
  不依赖、不反哺。
- **发行包**：DEB / RPM / Arch 与 `SHA256SUMS` 见 Gitea `mint/sv` 或 GitHub
  `numuly/sv-power-utility` 的 Releases 页面。

## 仓库结构

```
sv/
├── crates/
│   ├── sv-core/   # 纯领域模型 + 状态机 + 控制器（fan/pl/curve/policy/publish/sensor），无 I/O
│   ├── sv-client/ # 客户端层：策略文件读写、socket、快照、渲染，CLI/托盘共用
│   ├── sv-sim/    # 离线植物模型 + 场景 + 证据回放
│   ├── sv-ipc/    # 协议类型：typed(强类型控制协议) + observe(观测词表)
│   ├── sv/        # 治理器二进制 + CLI
│   ├── sv-hw/     # 特权执行层：唯一 EC 写者
│   └── sv-tray/   # 托盘（ksni）：只读状态 + 写意图文件
├── scripts/       # deploy/rollback、repro-build、soak、acpi 预检、门禁
├── sentinel/      # 独立热哨兵
├── systemd/       # 单元 + drop-in + 定时器
├── docs/          # 设计/证据文档索引（见 docs/README.md）
├── packaging/     # RPM spec / Arch PKGBUILD / 打包前置说明
├── debian/        # DEB 打包
└── tests/         # 历史验收证据与基准数据
```

## 构建

离线、锁定依赖。三个数字分开说：**编译契约** = `Cargo.toml` 的 `rust-version = 1.89`；
**rustup 复现 pin** = `rust-toolchain.toml` 的 1.100.0；**实际版本**看 `rustc --version`（repo pin 1.100.0，默认工具链可能更高）。产物是 `target/release/sv`（治理器 + CLI 二合一，无解释器）：

```sh
cargo build --release --offline --locked -p sv
```

## 使用

命令细节以 `man sv` / `sv help --all` 为准（`deploy.sh` 会安装 hand-written 的 man page；
选项以 `sv help` 的实际输出为准，man 只是速查）。日常入口：

```sh
sv status                  # 人话摘要：control/executor/fan claim/fan src/PL/power/cpu/ppd/tier/temps
sv policy --kv             # 策略文件唯一读取入口（mode/tier/turbo/guard/AC/EPP/实际值）
sv tier [auto|...]         # auto：AC 上全核忙 10 s 进、任一核空 60 s 出；电池强制省电
sv turbo [auto|on|off]     # 睿频策略；自动档 / 非法文件 / 电源未知下写入被拒绝
sv firmware [on|off]       # on 把风扇/PL/EPP 交还固件/PPD，off 回到闭环 sv
sv restore                 # 真跑交还；不停服务、不改 autostart、不删配置
sv off / sv on             # 停/起整套（off 不改 turbo；autostart 不动）
sv autostart status        # 六个系统单元 + 托盘 user unit 的 enablement
sv config --json           # 有效配置
sv doctor [--all|--json]   # 16 项只读自检；默认只报异常；非 root 也能跑（运行哈希标 unverified）
```

`sv intent` / `sv mode` 只是隐藏兼容别名，不是主入口。`sv --dry-run --once` 影子跑一拍
（只决策、不写 EC；`--once`/`--max-ticks N` 均隐含 `--dry-run`）。

机器可读：成功时 `--json` 是原 envelope；失败时 stdout 恰好一个
`{"ok":false,"error":"…"}`。`sv status --json` 的 `ppd`/`ppd_error` 是**执行器遗留字段**，
v2 里恒为 `null`（wire 形状保留）；当前真值看 `ppd_local`/`ppd_local_error`，`ppd_source`
给出 `local|error|unknown`。**按字面读 `ppd` 的脚本会永远拿到 null。**
EC 写命令（`pl`/`fan-speed`/`fan-profile`/`restore` 的 EC 半）只接受 root 或 `sv` 服务账号；
`sv-ctl` 组只有读权限（组成员能读状态，但写请求会被拒绝）。

**退出码**：`0` 成功、`1` 运行失败、`2` 用法错误、`3` 执行器没有可用答复、`4` 执行器明确
拒绝。`3` 和 `4` 分开，脚本才不会把“没人应答”当成“策略说不”去重试。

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

**托盘进程只在图标显示时运行**：没有“隐藏但常驻”的状态。隐藏 = 记住 `hidden=1` 并退出；
`--at-login` 读到 hidden 就直接退出，不 spawn。菜单包含四个档位、固件开关、turbo、详情和
退出；没有单独的隐藏项。隐藏状态记在 `~/.local/state/sv/tray.state`。登录自启默认关
（`sv-tray autostart off`），应用菜单里的 “SV Power Utility” 保留。注销图标而不是用
`Status::Passive`，因为 Plasma 会把 Passive 覆盖成“总是显示”。

### 只读遥测与 PL（`sv sensors` / `sv pl`）

`sv sensors` 与 `sv pl` 都在**同一个**特权执行层（`sv-hw`）里：`DESIGN §1.2-7` 要求 EC
访问串行，`/proc/acpi/call` 是“写表达式再读回”的两步操作，两个进程会互相抢答。
`state` 只读温度 bank（`0x66/0x60/0x61/0x70/0xA1`），控制寄存器（`0x77/0x79/0xCA/0xCB`）
永不入表——零 EC 写入。

`pl` 的 `pl1/pl2` 必须在 `[3, 20] W` 内，越界**拒绝而不是钳位**（拒绝时零寄存器写入）；
`0x00` 永不写入，守卫在**特权侧**独立再执行一遍。生产用 `pl_per_tier`：档位包络
（**10/17/20 W**）是天花板，VR/结温把它压下；皮肤裕度只做有界下压（`skin >= 43`，没有
抬升路径）。`0xCA/0xCB` 是直写，会被 PPD/模式切换/唤醒冲掉，所以 PL 另有自己的心跳
（`pl_reassert`，默认 60 s；只写 PL、不动曲线）。

## 安装（三平台）

```sh
# Debian
sudo apt install ./sv_*.deb

# Fedora
sudo dnf copr enable rhea/acpi_call
sudo dnf install ./sv-*.rpm

# Arch
sudo pacman -U sv-*.pkg.tar.zst
```

依赖差异：Debian/Arch 由包依赖自动拉 `acpi_call`（`acpi-call-dkms` / `acpi_call-dkms`）；
Fedora 是 **`Recommends`** + 先启用上面的 COPR。COPR 需要先有对应 Fedora 版本的构建；若
`dnf copr enable` 后没有可用包，装 `kernel-devel-$(uname -r)` 与 `dkms` 后自行构建
`acpi_call`，预检会给出提示。Debian 的 `Recommends` 还带
`linux-headers-amd64` 与 `mokutil`；Arch 需要匹配当前内核的 headers（如 `linux-headers`
或对应 flavour），预检会点名。三个包安装/升级后都会跑只读预检
`sv-acpi-preflight`：缺模块/headers/MOK 时打印确切命令，但**不会**自动
`apt`/`dnf`/`pacman`/`dkms`/`modprobe`，也不会让包管理器失败。Secure Boot 开时 MOK 是一次性
交互（`sudo dkms generate_mok && sudo mokutil --import /var/lib/dkms/mok.pub`，重启后登记）。

**升级 sv 会重启栈**（风扇/PL 短暂交还固件），但**不会**重装/重建 `acpi_call`。
细节见 `DEPLOYMENT.md`。

## 上线 / 回滚

```sh
sudo scripts/deploy.sh --build             # 安装二进制 + 单元，restart sv.service
sudo scripts/deploy.sh --build --dry-run   # 只安装，不 restart（保留旧单元在跑）
sudo scripts/rollback.sh                   # 默认 --v2：恢复上一代完整 v2 release
sudo scripts/rollback.sh --check           # 只预检（文件/哈希/单元 ExecStart），零改动
```

`deploy.sh` 部署前把当前完整 v2 集备份到 `/root/sv-v2-backup/releases/<UTC>/`（保留最近 3 代）。
Python 治理器已退役：`--python` 只在有已验证 `sv.py` 快照时可用（未保留快照时会拒绝且零改动）。
细节见 `DEPLOYMENT.md`。

## 测试

```sh
scripts/run-all-tests.sh              # Rust 测试 + clippy + rustfmt + 移植的 Python 套件 + 文档门禁
```

覆盖（DESIGN.md §7）：

- **状态机**：转移逐行测试 + `plan_action` 决策表 + 心跳周期（`crates/sv-core/src/governor.rs` 内测）。
- **行为保持**：`cargo test -p sv-sim refactor_trace` 把 **13 个场景**的逐拍行为与
  `crates/sv-sim/traces/` 比对；`UPDATE_TRACE=1` 是唯一的显式再生成入口。
- **协议/客户端/集成**：`sv-ipc` 线形与未知字段拒绝、`crates/sv/tests/` 的调用顺序、
  `crates/sv-sim/tests/loop_integration.rs` 的 S1–S5 端口。
- **不覆盖**：`sv-sim` 不建模 vendor `0xFF`；该路径由 `sv-core` 单测与真机 journal 覆盖。

`run-all-tests.sh` 最后一行必须是 `ALL GATES PASSED`；缺工具会打印 `SKIPPED`，不会谎报。
门禁细节（分层红线、soak 字段语义、24 h 窗口最低日志保留）见 `docs/GATES.md`。
判 24 h 窗口优先用仓库脚本
`python3 /root/sv1/sv/scripts/soak-verdict.py --jsonl /var/lib/sv/evidence/soak.jsonl --since ... --until ...`。
已安装的 `/usr/bin/sv-soak-verdict` 只有在 `--self-test` PASS 且输出含
`journal coverage (system)` 与 `journal coverage (sv.service)` 两项时才可用
（r229 包 `9df5d6c0…` 满足）；旧 `9b72d494…` 没有域守卫，不得用。仓库脚本是权威，
未来安装包可能滞后。

## 运行时状态（避免高估）

| 机制 | 状态 |
|---|---|
| 两进程 + `sv-hw` 单 EC 写者；强类型 IPC | **已部署** |
| `Observed` / `parse_observed` / 非对称心跳重写 | **已在生产生效** |
| 哨兵心跳（`CLOCK_BOOTTIME` 内容）+ 三条触发路径 | **已生效**（见 `sentinel/drill.sh`） |
| `sv-acpi-guard.service` + 安装预检 | **已部署**（缺 `acpi_call` 时修复/点名） |
| `Fact` / `Belief` / `WriteOnly` / `Event` / `Ledger.last_write_ok` 等预留类型 | **已删除**（§7.0 清理） |

## 安全 / fail-safe

- 基线 cool；`ExecStopPost` 拉回 cool；`RestartSteps` 防抖；`panic=abort`。生产构建
  forbid unsafe，非特权治理器沿用 `10-hardening.conf` 沙箱；测试构建的受控 unsafe 见
  `AGENTS.md`「写代码的规矩」（审计原文在 `ec/evidence/`）。
- 独立热哨兵（`sentinel/` + timer）三条触发均已接线并有用例：温度 ≥ 90 °C 持续 N 次、
  `failed`、心跳超时（`/run/sv-sentinel/heartbeat`，内容是 `CLOCK_BOOTTIME` 秒；含
  resume 宽限与冷却抑制）。触发动作：`sv fan-profile cool` + `systemctl stop sv.service`。
  用例清单以 `sentinel/drill.sh` 自己打印的为准。
- `sv-hw` 硬绑定 `/proc/acpi/call`；模块不在时二进制报错，单元的 `ReadWritePaths=-` 让
  systemd 不因缺设备失败。`sv-acpi-guard.service` 排在 `sv-hw` 之前修复并加载
  （Fedora 用本地缓存 RPM 重建，Debian 由 dkms kernel hook 重建）；`sv-acpi-preflight` 在
  安装/升级时打印缺模块/headers/MOK 的确切命令。
- 2026-11-04 的 F44→F45 升级曾删掉 dkms 源码，`sv-hw` 因此重启 4291 次且无人发现；
  guard + 哨兵的 crash-loop 点名就是为此加的（历史，见 `DEPLOYMENT.md`）。

## 设计偏差

`DESIGN.md` 是设计史（含已删除类型）。当前实现与设计的 8 条偏差已迁入
`DESIGN.md` 的「实现偏差（r220 迁入，代码现状为准）」一节；冲突时以代码为准。

---

## 修订记录

逐轮的改动与证据在 git 历史、任务书（`mint/sv-tasks`）和 `ec/evidence/` 里，
本文只保留当前事实；不再维护“AI 修订记录”一节（会腐，且与 git 重复）。
