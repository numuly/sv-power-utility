# AGENTS.md — sv v2

给 AI 编码代理（OpenCode / Claude Code / Codex / Cursor…）的操作手册：只写「动手之前必须知道的事」。
Rust 语法和通用最佳实践不在这里——编译器和 clippy 管那些。

## 这是什么

温度驱动的风扇 quiet/cool 治理器，跑在 Panasonic CF-SV1 上。非特权治理器 `sv` 通过强类型 IPC
（`/run/sv/control.sock`）驱动特权执行层 `sv-hw`，`sv-hw` 是**唯一的 EC 写者**。M1–M4 已上线，
Python `panafanpwrd` 已退役；回滚默认是**上一版 v2 release**（`rollback.sh --v2`），
`--python` 只在有已验证 `sv.py` 快照时可用（开发机没有，会拒绝且零改动）。

**这是真机上的硬件控制器**：写错寄存器会让机器过热或风扇失控。默认假设你的改动会跑到真机上。

**平台支持只有 `CFSV1*`**：AML 路径、命令字节、寄存器、温度表和动作顺序都是 CF-SV1 常量。
`[platform.<id>.profile.*]` 只选 `fan_profile` 名字，不定义硬件契约；导入配置不能新增机型。
唯一 allowlist 是 `sv_core::platform::SUPPORTED_PREFIX`，`sv-hw`/`sv`/`sv-epp`/UI 都调用它。
**不要**在别处再写一份 `CFSV1` 比较。完整说明见 `docs/PLATFORMS.md`。

## 构建与门禁

唯一验收门禁，不要自创一套：

```sh
sudo scripts/run-all-tests.sh
```

它依次执行：`cargo test --offline --locked --all-features -- --test-threads=1` → **hostile-env** 全套（缺
`acpi_call`、伪电池、临时 HOME/XDG，同样 `--test-threads=1` 串行）→ offline locked build → `check-core-layering.sh`
→ **`check-write-sites.sh`（含 --self-test：每个 `hw.<write>(` 必须登记副作用）** →
**`platform-drill.sh`（不支持机型零写入 + 删掉判定必须失败的反证）** →
`cargo clippy --all-features --all-targets -- -D warnings` → `cargo fmt --all -- --check` →
5 套移植的 Python oracle 套件 → `soak-verdict.py --self-test` → `check-doc-truth.sh`
（含 --self-test）→ `check-gate-lines.sh` → `check-sandbox-write.sh`。
最后一行必须是 `ALL GATES PASSED`。

- 所有 cargo 调用一律 `--offline --locked --all-features`。**没有网络**，`cargo add` 不可能成功。
- 门禁整体要 **root**：最后的沙箱检查用 `systemd-run --system` 回放单元沙箱。没有 root 时
  分步跑，并在汇报里说清楚哪一步没跑。
- 门禁失败就报失败。不许跳过、注释掉、把 FAIL 改 PASS、或归咎于「环境」。
  `run-all-tests.sh` 本身刻意不谎报（缺工具会打印 `SKIPPED`）。
- 缺 Python oracle 时门禁硬 FAIL：`run-all-tests.sh` 会先探测 `$ROOT/../sv-legacy/legacy/nagi`、
  `/root/sv-legacy/legacy/nagi`、`/root/sv-backup`；都没有就按提示 clone `mint/sv-legacy`
  并把 `PY_ORACLE_DIR` 指向 `legacy/nagi`。**不要新建目录或套件去凑**。
- 工具链锁在 `rust-toolchain.toml`（channel 1.100.0，rustup 的复现 pin）。当前开发机是 Debian 13，
  用 rustup（`cargo`/`rustc`/`clippy`/`rustfmt` 均为 1.100.0；不带 override 的默认工具链是
  1.100.1）。`rust-toolchain.toml` 在非 rustup 环境是惰性的，换机器前先 `rustc --version`。
- 复现构建 / 校验和：`scripts/repro-build.sh`。

快速回路（改完一处不必每次跑全量）：

```sh
cargo test  --offline --locked --all-features -p sv-core
cargo check --offline --locked --all-features -p sv
```

## 仓库地图

| crate | 职责 | 能碰硬件吗 |
|---|---|---|
| `sv-core` | 纯领域模型 + 控制律 + 端口 + 编排器（`engine`）+ 控制器（`fan`/`pl`/`curve`/`policy_state`/`publish_state`/`sensor_runtime`）+ 配置 schema；无 I/O、无时钟、无socket | 否，纯函数、可离线重放 |
| `sv-ipc` | 协议类型：强类型控制协议 + 观测词表（re-export core 形状） | 否 |
| `sv-client` | 客户端层：paths / rpc / policy / snapshot / render，CLI/托盘共用 | 否，只读写策略文件与 socket |
| `sv-sim` | 植物模型 + 场景 + 证据回放（只依赖 `sv-core`），`sv-sim replay` | 否，纯离线 |
| `sv` | 非特权治理器 + CLI（组装 `sv-core` 端口与 `sv-client`） | 只读 sysfs |
| `sv-hw` | 特权执行层，唯一 EC 写者 | **是，只有它** |
| `sv-tray` | 托盘（ksni）：只读状态 + 写意图文件 | 否，且**不得**给执行层发命令 |

`sv-core` 的运行时状态按所有权拆成 6 个控制器（round 30 S2–S7）：`fan`（`_FSL`/PI/拒绝/fallback）、
`pl`（cap/包络/重断言）、`curve`（ledger/bootstrap/preflight/钉曲线）、`policy_state`
（intent/auto 档/mode/manual）、`publish_state`（fan source/auto-tier/心跳）、`sensor_runtime`（皮肤信任/失联/
hand-back/loop）。`engine::Daemon` 只做 `sv_core::engine::STEPS`（16）步编排；顺序见任务书「顺序约束」。行为基线是
`crates/sv-sim/traces/`（`UPDATE_TRACE=1` 才能改写，平时只比较）。

## 硬约束（EC 契约；本节是现行清单，DESIGN.md §1.2 是设计史）

1. **`0x79`（固件曲线）只写不可读。** 不存在「写完回读校验」的方案；`status.fan` 只是最后一条命令的回显。
2. **`_FSL(0x77) != 0` 时 EC 忽略 `0x79` 写入**，所以写曲线前必须先 `fan-speed 0` 释放。
3. **REFM/SEFM 换档会用该档固件默认覆盖 `0x79`**，因此周期性重写是补偿手段，不是冗余。
4. **EC 冷启动早期**的 `0x79` 写入会返回成功却被 EC 自己的 init 覆盖（需开机后补写）。
5. **不要重开「PID 直调 `0x77` 做动态转速」**：历史上因此产生竞态，已回退。
6. **fail-safe 方向永远是更凉**：基线 cool；任何组件崩溃后机器不能比 cool 更热。
7. **硬件访问必须串行**：一次 apply 序列（`fan-speed 0` → `EC88`）在同一调用内同步完成，
   序列内**不 `.await`、不交出 `Ec` 所有权**（`Ec` 按值独占在 executor 线程）。

推论（代码层的红线）：

- `Observed::{Quiet,Cool}` 是 **claim 不是 fact**；不要新增任何「确证 EC 状态」的 API。
- **心跳重写不可删**：事件只是提前触发，主机制是心跳。
- `claim == desired` 只抑制本轮立即写，绝不抑制心跳；`Unknown` 一律触发写。
- 计时用 `CLOCK_BOOTTIME`（现读 `/proc/uptime`），**不要**换 `std::Instant`（挂起不走）。
  `Instant`（`CLOCK_MONOTONIC`）只作为**对照**用来识别短于 `gap_reset` 的挂起（r209 S1），
  不是时间基、不参与心跳/soak 窗口。

- **`sv-ctl` 不是写权限**（round 31）：组成员能连 socket 读状态，但只有 root 和 `sv`
  服务账号（打包时动态分配，不要写死 uid）能发 EC 写请求；`sv-hw` 在 `plan()/run()` 之前
  拒绝其他 peer 并回 `Refused` 带原因。不要把“在 `sv-ctl` 组里”当成授权，也不要为调试放宽它。

## 写代码的规矩

- **不引入 `unsafe`**。生产构建全部 forbid（10 个 crate 根：6 个原样 `#![forbid(unsafe_code)]`，
  4 个是 `#![cfg_attr(not(test), forbid(unsafe_code))]`），只有 `cfg(test)` 放开；
  当前 71 处 `unsafe {` 全是测试里的 env 写（生产构建会把它们挡在 `cfg(test)` 外），依据是
  各 crate 的 env 锁 + 门禁 `--test-threads=1` 的**缓解**，不是形式化证明。
- **新依赖等于事故**：离线 registry 没有就编不过，有也得回答「为什么非它不可」。要加先问。
- **不开 async runtime**：执行层是「少量线程 + channel」。**特权执行器 `sv-hw` 不含任何
  zbus/tokio**（TASKS S6/F2）：PPD 只用于显示、不参与控制，已移到非特权侧用 `busctl` 读
  （`sv_client::ppd`）；执行器 status 的 `ppd`/`ppd_error` 恒为 `null`（wire 形状不变）。
  残余：`sv-tray → ksni → zbus` 仍在（托盘是普通用户进程），`scripts/audit.sh` 会据此报 3 条
  **unmaintained**（不是 CVE、不在特权进程）；不要为了让审计变绿去改托盘。
- **clippy 四条在门禁里等价于 deny**（`-D warnings`）：`unwrap_used`、`expect_used`、
  `redundant_clone`、`manual_let_else`。测试模块已 `allow`，别把业务逻辑写进测试绕过。
- **测试放对地方**：纯逻辑 → `sv-core` 内测；协议线形/未知字段拒绝 → `sv-ipc` 内测；
  客户端顺序 → `crates/sv/tests/`；契约 → `crates/sv-hw/tests/contract.rs`。修 bug 先写能失败的用例。
- 代码注释用英文、文档用中文（现状），同一文件保持一致。
- lib crate 已 `deny(missing_debug_implementations)`：新增公开类型要 `Debug`。
- edition 2024。三个数字分开说，别再混成“MSRV”：**编译契约 = `Cargo.toml` 的
  `rust-version = 1.89`**；**rustup 复现 pin = `rust-toolchain.toml` 的 1.100.0**；
  **当前开发机 rustup 实际 = 1.100.0（不带 override 的默认工具链 1.100.1）**。MSRV 与复现 pin
  是两个概念，不要混，也不要顺手升。

## 真机部署（危险区）

- **默认只读**。观察行为用 `sv --dry-run` / `sv-hw --shadow`，或写单元测试离线重放。
- 部署只有两条路：`sudo scripts/deploy.sh --build`（先加 `--dry-run`）、`sudo scripts/rollback.sh`。
- **用户已授权（2026-11-06）**——门禁通过后，可直接 deploy / rollback / `systemctl restart sv*`，
  也可发 `pl` / `fan-profile` / `fan-speed` 做真机验收，无需逐步征求同意。
  底线不变：必须出现 `ALL GATES PASSED`；部署前想清 `rollback` 路径；`sv-hw` 保持**单 EC 写者**
  （哨兵例外见 `README.md`「安全 / fail-safe」）；
  fail-safe 方向永远是更凉；`soak` 窗口有效。**部署是事件**：记时间戳，跨部署的窗口作废，
  不要把两段混进一个 verdict。
- **手动回滚到 Python 时必须同时 `systemctl disable --now sv-sentinel.timer`**：热哨兵只认 Rust
  治理器的心跳，不关它，`STALE_SECS` 后它会把刚恢复的 Python 治理器停掉。
  `rollback.sh --python` / `--uninstall` 已处理；默认 `--v2` 会先停、恢复后再把 v2 的
  sentinel/epp/soak timer 重新 enable。手敲命令不会。
- **改心跳之前先读 `sentinel/sv-sentinel.sh` 和 `sentinel/drill.sh`（案例数以 drill 自己打印的为准，别抄这里的数字；逐条断言）**：路径、内容（BOOTTIME 秒）、
  写入节奏任何一样变了对不上，都是静默故障——哨兵不会报错，只会在某天误杀或失效。
- **哨兵会拉起执行器**：`mode=sv` 且 `sv-hw` 不是 active 时，哨兵会（默认 60s 冷却）
  `systemctl start sv-hw`；停执行器维护前先停 `sv-sentinel.timer` 或切 `mode=system`。
- **不要给 `sv-hw.service` 加 `After=power-profiles-daemon.service`**：PPD 在 multi-user
  之后、本单元在它之前，会形成开机排序环，systemd 会删掉启动任务（2026-10-27 实测）。
- **升级 `acpi_call-dkms` 后刷新 `/var/lib/sv/packages/acpi_call-dkms.rpm`**：
  `sv-acpi-guard` 只能从这份本地副本恢复被升级脚本删掉的 dkms 源码；`deploy.sh` 会检查
  缺失/版本不一致并告警，但不会联网替你下载。
- **沙箱不是「只许放宽」**：`check-sandbox-write.sh` 存在的理由就是「收紧也会坏」。
  写非 root 目录的单元（`sv-sentinel`/`sv-epp` 写 `/run/sv-sentinel`，`sv:sv-ctl` 0755）
  必须保留 `CAP_DAC_OVERRIDE`，不要照抄 `sv-hw` 的空 `CapabilityBoundingSet`。
- 不要给 `sv.service` 重新加 `After=`/`Wants=` 指向某个具体执行器：那会让
  `systemctl restart sv.service` 把 Python 执行器复活，变成两个 EC 写者（§1.2-7）。
- 没在真机验证过的事，说「测试通过」，不要说「线上没问题」。

## 文档与真相来源

- 优先级：**代码 > README 的运行时状态表 > DESIGN.md**。DESIGN.md 是设计史（含已删除类型的描述），
  冲突时以代码为准；§7.0 清理说明了哪些类型已不存在。
- **文档在 `docs/`**：多数文件 2026-11-05 从旧工作区仓（现 `mint/sv-legacy`）导入，属于
  **历史参考**；`docs/GATES.md`、`docs/PLATFORMS.md`、`docs/GLOSSARY.md`、`docs/README.md`
  是当前文档（时效列见 `docs/README.md`）；冲突以代码为准。哪些证据/原件留在归档仓也见
  `docs/README.md`。README 与 `sv-tray` 引用的 `docs/OWNERSHIP.md`、`docs/archive/UI-DESIGN.md`
  现在都可直接读；后者是草案，只有 §6.4 仍适用（r199 C5/C8）。
- `tests/bench/*.jsonl`、`tests/shadow-summary.jsonl` 是验收证据，不要删改或重新生成覆盖。
- **§12-D 的待拍板项**（fork 形态、配置来源、命名、CLI 兼容）不许自行决定，要决定就问用户。

## 提交信息

```
<scope>: <小写祈使句，说清做了什么，必要时 and 连接第二件> [§x.y]

为什么这么改；证据（测试名 / 日志行 / 实测数据）。
Gate: scripts/run-all-tests.sh -> ALL GATES PASSED (clippy=ran, rustfmt=ran)
部署状态：Deployed == built, sv.service restarted -> mode=live（没部署就别写这句）
```

`scope` 取值：`core` `ipc` `sv` `hw` `tray` `systemd` `docs` `lint` `all`。
不提交 `target/`、`tests/shadow/`；不手工编辑 `Cargo.lock`。

## 不要做的事

- 不要顺手重构、顺手升依赖、顺手改无关文件：一次提交一件事。
- 不要为了实现功能去改协议形状；先看 `sv-ipc` 现有类型能不能表达。
- 不要在没有失败用例的情况下「修复」并发或时序问题。
- 不要用 `#[ignore]` 把不稳的用例藏起来让门禁变绿。
