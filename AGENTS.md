# AGENTS.md — SV Power Utility

给 AI 编码代理的操作手册：只写动手前必须知道的事。Rust 语法和通用最佳实践不在这里。

## 这是什么

Panasonic CF-SV1 的温度驱动风扇治理器。非特权治理器 `sv` 通过强类型 IPC
（`/run/sv/control.sock`）驱动特权执行层 `sv-hw`，`sv-hw` 是唯一的 EC 写者。
回滚恢复上一版完整 release。

这是真机上的硬件控制器：写错寄存器会让机器过热或风扇失控。默认假设改动会跑到真机上。

平台支持只有 `CFSV1*`：AML 路径、命令字节、寄存器、温度表和动作顺序都是 CF-SV1 常量。
`[platform.<id>.profile.*]` 只选 `fan_profile` 名字，不定义硬件契约；导入配置不能新增机型。
唯一 allowlist 是 `sv_core::platform::SUPPORTED_PREFIX`，`sv-hw`/`sv`/`sv-epp`/UI 都调用它。
不要在别处再写一份 `CFSV1` 比较。完整说明见 `docs/PLATFORMS.md`。

## 构建与门禁

唯一验收门禁，不要自创一套：

```sh
sudo scripts/run-all-tests.sh
```

它依次执行：cargo test → hostile-env 全套（缺 `acpi_call`、伪电池、临时 HOME/XDG）→
offline locked build → 分层与写入点检查 → 不支持机型零写入的反证 → clippy `-D warnings` →
rustfmt → 移植的 Python 测试 → 各自检与沙箱回放。最后一行必须是 `ALL GATES PASSED`。

- 所有 cargo 调用一律 `--offline --locked --all-features`。没有网络，`cargo add` 不会成功。
- 门禁整体要 root：最后的沙箱检查用 `systemd-run --system` 回放单元沙箱。没有 root 时
 分步跑，并在汇报里说明哪一步没跑。
- 门禁失败就报失败，不许跳过、注释掉、把 FAIL 改 PASS，或归咎于环境。
- 工具链版本见 `rust-toolchain.toml` 和 `Cargo.toml`；换机器前先确认 rustc 版本。
- 复现构建与校验和：`scripts/repro-build.sh`。

快速回路：

```sh
cargo test --offline --locked --all-features -p sv-core
cargo check --offline --locked --all-features -p sv
```

## 仓库地图

| crate | 职责 | 能碰硬件吗 |
|---|---|---|
| `sv-core` | 纯领域模型、控制律、端口、编排器与控制器（fan/pl/curve/policy_state/publish_state/sensor_runtime）、配置 schema；无 I/O、无时钟 | 否，纯函数、可离线重放 |
| `sv-ipc` | 协议类型：强类型控制协议与观测词表 | 否 |
| `sv-client` | 客户端层：paths / rpc / policy / snapshot / render，CLI 与托盘共用 | 否，只读写策略文件与 socket |
| `sv-sim` | 离线植物模型、场景与证据回放 | 否 |
| `sv` | 非特权治理器与 CLI | 只读 sysfs |
| `sv-hw` | 特权执行层，唯一 EC 写者 | 是，只有它 |
| `sv-tray` | 托盘（ksni）：只读状态、写意图文件 | 否，且不得给执行层发命令 |

## 硬约束（EC 契约）

1. `0x79`（固件曲线）只写不可读；`status.fan` 只是最后一条命令的回显。
2. `_FSL(0x77) != 0` 时 EC 忽略 `0x79` 写入，写曲线前必须先 `fan-speed 0` 释放。
3. REFM/SEFM 换档会用该档固件默认覆盖 `0x79`，周期性重写是补偿手段。
4. EC 冷启动早期的 `0x79` 写入可能返回成功却被 EC 自己的 init 覆盖，需开机后补写。
5. 不要重开"PID 直调 `0x77` 做动态转速"：历史上因此产生竞态，已回退。
6. fail-safe 方向永远是更凉：基线 cool，任何组件崩溃后机器不能比 cool 更热。
7. 硬件访问必须串行：一次 apply 序列（`fan-speed 0` → `EC88`）在同一调用内同步完成，
 序列内不 `.await`、不交出 `Ec` 所有权。

推论：

- `Observed::{Quiet,Cool}` 是 claim 不是 fact；不要新增"确证 EC 状态"的 API。
- 心跳重写不可删；事件只是提前触发，主机制是心跳。
- `claim == desired` 只抑制本轮立即写，绝不抑制心跳；`Unknown` 一律触发写。
- 计时用 `CLOCK_BOOTTIME`（读 `/proc/uptime`），不要换 `std::Instant`。
- `sv-ctl` 不是写权限：组成员能连 socket 读状态，只有 root 和 `sv` 服务账号能发 EC 写请求；
 `sv-hw` 在 `plan()/run()` 前拒绝其他 peer。不要为调试放宽它。

## 写代码的规矩

- 不引入 `unsafe`。生产构建全部 forbid，只有 `cfg(test)` 放开；测试里的受控 unsafe 依赖
 env 锁与串行测试，是缓解而非形式化证明。
- 新依赖等于事故：离线 registry 没有就编不过，要加先问。
- 不开 async runtime：执行层是"少量线程 + channel"。特权执行器 `sv-hw` 不含 zbus/tokio；
 PPD 只用于显示、不参与控制，已移到非特权侧用 `busctl` 读。
- clippy 四条在门禁里等价于 deny：`unwrap_used`、`expect_used`、`redundant_clone`、
 `manual_let_else`。测试模块已 allow，别把业务逻辑写进测试绕过。
- 测试放对地方：纯逻辑 → `sv-core` 内测；协议线形与未知字段拒绝 → `sv-ipc` 内测；
 客户端顺序 → `crates/sv/tests/`；契约 → `crates/sv-hw/tests/contract.rs`。修 bug 先写能失败的用例。
- 代码注释用英文、文档用中文，同一文件保持一致。
- lib crate 已 `deny(missing_debug_implementations)`：新增公开类型要 `Debug`。
- 三个版本数字分开说：编译契约 = `Cargo.toml` 的 `rust-version`；复现 pin =
 `rust-toolchain.toml` 的 channel；本机 rustc 版本。不要混，也不要顺手升。

## 真机部署（危险区）

- 默认只读。观察行为用 `sv --dry-run` / `sv-hw --shadow`，或写单元测试离线重放。
- 部署只有两条路：`sudo scripts/deploy.sh --build`（先加 `--dry-run`）、`sudo scripts/rollback.sh`。
- 底线：必须出现 `ALL GATES PASSED`；部署前想清回滚路径；`sv-hw` 保持单 EC 写者；
 fail-safe 方向永远是更凉；soak 窗口有效。部署是事件：记时间戳，跨部署的窗口作废。
- 改心跳前先读 `sentinel/sv-sentinel.sh` 和 `sentinel/drill.sh`（案例数以 drill 打印为准）：
 路径、内容、写入节奏任何一样变了都是静默故障。
- 哨兵会拉起执行器：`mode=sv` 且 `sv-hw` 不是 active 时会 `systemctl start sv-hw`；
 停执行器维护前先停 `sv-sentinel.timer` 或切 `mode=system`。
- 不要给 `sv-hw.service` 加 `After=power-profiles-daemon.service`：会形成开机排序环。
- 升级 `acpi_call-dkms` 后刷新本地缓存副本；`sv-acpi-guard` 只能从这份副本恢复被删的 dkms 源码。
- 沙箱不是只许放宽：写非 root 目录的单元必须保留 `CAP_DAC_OVERRIDE`，不要照抄 `sv-hw` 的空集合。
- 不要给 `sv.service` 重新加 `After=`/`Wants=` 指向某个具体执行器：会让重启时复活另一个 EC 写者。
- 没在真机验证过的事，说"测试通过"，不要说"线上没问题"。

## 文档与真相来源

- 优先级：代码 > `README.md` > `DESIGN.md`。DESIGN.md 是设计史，冲突时以代码为准。
- `docs/` 是文档索引；`docs/README.md` 说明每份文件的时效。
- `tests/bench/*.jsonl`、`tests/shadow-summary.jsonl` 是验收证据，不要删改或重新生成覆盖。

## 提交信息

```
<scope>: <小写祈使句，说清做了什么>

为什么这么改；证据（测试名 / 日志行 / 实测数据）。
Gate: scripts/run-all-tests.sh -> ALL GATES PASSED
```

`scope` 取值：`core` `ipc` `sv` `hw` `tray` `systemd` `docs` `lint` `all`。
不提交 `target/`、`tests/shadow/`；不手工编辑 `Cargo.lock`。

## 不要做的事

- 不要顺手重构、顺手升依赖、顺手改无关文件：一次提交一件事。
- 不要为了实现功能去改协议形状；先看 `sv-ipc` 现有类型能不能表达。
- 不要在没有失败用例的情况下修复并发或时序问题。
- 不要用 `#[ignore]` 把不稳的用例藏起来让门禁变绿。
