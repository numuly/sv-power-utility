# 热/功率门控分层（TASKS r122 T213）

> **这不是一个框架，是一张契约。** 十个层各管一件事，传感器、时间常数、执行器与失效方向都不同；
> 它们**故意不合并**。本文只固定两件事：**值/顺序不能漂移**，以及**哪些层必须保持独立**。
> 可执行版本：`scripts/check-gate-lines.sh`（`run-all-tests.sh` 里跑，注入错误顺序会失败）。

为什么不能合并（r122 的研究结论）：

- **失效方向不同**：风扇门控失效是「多吹」；PL 包络失效是「更凉」；turbo 门控失效是「关睿频」；
  哨兵失效是「停治理器 + 强冷」。
- **传感器不同**：皮肤、VR、die（coretemp/TCPU）、包功率、CPU 占用、心跳时间戳，各自的噪声、
  采样率和滞后都不同。
- **时间是属性**：滞回、连续次数、dwell 是各层自己的防抖，不是可复用的“策略引擎”。

**独立性是安全属性**：热哨兵（`sentinel/sv-sentinel.sh`）与 soak 判读（`soak-verdict.py`）
**不调用**治理器的判定函数。r118 T194 的“假 PASS”正是因为验证器复用了被验证逻辑；两者都保持
独立的最小实现。

## 一、温度/皮肤/VR 阶梯

| 层 | 输入 | 线值 | 动作 | 失效方向 | 代码 |
|---|---|---|---|---|---|
| turbo guard（die） | die, VR, skin, power state | allow 78 / deny 85 °C | 放行/禁睿频 | 禁（更凉） | `turbo_guard.rs` |
| PL envelope（die） | die, VR（每 20/60 s） | room 85 ≤ pressure 88，hard 92 | +1 / −1 / −3 W | 更凉 | `pl.rs` + `governor.rs::pl_envelope_step` |
| 热哨兵（die/TCPU） | 最热温度读数 | ceiling 90 °C × 3 次 | stop 治理器 + 强冷 + 释放 | 更凉 | `sentinel/sv-sentinel.sh` |
| 曲线 + vendor trip + 皮肤后挡板（die） | die | hard/reflex 92 °C | 曲线钉 cool；trip 到 eco | 更凉 | `governor.rs`、`pl.rs` |
| 皮肤（曲线 gate） | skin1/2（信任后） | gate 42，滞回 3（release 39） | quiet→cool | 更凉 | `governor.rs::gate_step` |
| 皮肤（硬线/后挡板/turbo deny） | skin | 43 °C | cool + PL 有界下压（−3 W，`SKIN_BACKSTOP_STEP_W`）；turbo deny | 更凉 | `governor.rs` |
| turbo guard（skin） | skin | allow 40 / deny 43 | 放行/禁睿频 | 禁（更凉） | `turbo_guard.rs` |
| VR（turbo guard） | VR | allow 48 / deny 52 | 放行/禁睿频 | 禁（更凉） | `turbo_guard.rs` |
| VR（vendor 软线/包络） | VR | soft 48（风扇加压）< pressure 50（−1 W）< hard 52（−3 W） | 见上 | 更凉 | `governor.rs`、`pl.rs` |
| VR（vendor trip） | VR | 55 °C（`vendor_vr_fallback_c`） | 退出 0xFF + eco | 更凉 | `pl.rs::vendor_step` |

**同一物理线的别名（有意）**

- `DIE_HARD_C` (92) 是主值，`DIE_REFLEX_C` 是它的别名：PL/vendor trip 断电、曲线钉 cool，
  是同一根线的两个用途。
- `SKIN_HARD_LINE_C` (43) 是主值，`SKIN_BACKSTOP_C` 与 `TURBO_GUARD_SKIN_DENY_C` 是它。
- `VENDOR_VR_SOFT_C` (48) 与 `TURBO_GUARD_VR_ALLOW_C` 同值（风扇加压线 = 允许睿频的上界）；
  `VR_HARD_C` (52) 与 `TURBO_GUARD_VR_DENY_C` 同值。
- `DIE_ROOM_C` (85) 与 turbo deny 同值是**有意的**：PL 在 85 以下才准升 cap，而 turbo 在
  85 以上关 boost——两条线夹住同一段功率，不是一个常量复制错误。

## 二、功率/时间阶梯

| 层 | 值 | 说明 | 代码 |
|---|---|---|---|
| 风扇 idle/load 门控 | idle 7 W / dwell 30 s；load 10 W / dwell 5 s；skin > idle target + 2 也算 load；开机宽限 `BOOT_GRACE_S=60` 内 idle/load dwell 均为 5 s（`BOOT_GRACE_IDLE_DWELL_S`），60 s 后恢复 idle 30 s / load 5 s | 功率读数缺失时**保持**，绝不因此释放 | `fan.rs::gate_step` |
| auto 档位 | 入口：`busy_cores == ncpu` 持续 10 s；出口：任一核空 60 s（升档驻留 5 s / 降档 60 s） | 平均忙闲与功率只作显示/PL 封顶；与风扇门控独立 | `policy_state.rs` |
| staging（进 0xFF） | 入口 busy ≥ 50 % × 2 拍（判定时**新采一次**，不是 tick 平均）；duty ≥ 90 % × 5 拍 + VR ≤ 48；超时 90 s；冷却 300 s | 早进 0xFF 会让 VR 冲到 58 ℃（r38/r39） | `pl.rs`、`engine.rs` |
| PL 包络 | 天花板 10/17/20 W；floor 3 W；升 1 W（20 s 快速档 / 60 s 常规） | 电池 10 W 同时是 eco 上限 | `pl.rs`、`governor.rs` |
| 执行器重试 | `RETRY_BACKOFF_S` = 60 s | 拒绝写不会被每拍重试 | `lib.rs`、`pl.rs` |
| 哨兵 | grace 90 s < stale 150 s；cooldown 300 s；executor cooldown 60 s | grace < stale 保证长睡眠一定被 grace 接住 | `sentinel/sv-sentinel.sh` |
| 曲线 bootstrap/心跳 | 45/180 s；cool 300 s / quiet 1800 s | 事件只是提前触发，主机制是心跳 | `curve.rs`、`config.rs` |

`GovernorConfig::default()` 的 `fan_idle_power_w = 5` 与 shipped 配置（`sv.conf.example`）
的 `7.0` **不同，且是有意的**：生产用 shipped 文件，单元测试/sim 用默认值。契约脚本只读
shipped 文件；不要把两套值混在一条断言里。

## 三、皮肤信任与判读

| 层 | 值 | 说明 | 代码 |
|---|---|---|---|
| 皮肤信任投票 | HI margin 2 ℃；VR margin 3 ℃ / still 15 s / tol 6 ℃；die margin 2 ℃；settle 120 s；`VR_VALID_MAX_C=42`；`DIE_STEADY_SPREAD_C=12`（τ 内 die 跨度） | 读数不可信时曲线走 die 包络；高 VR / die 非稳态时对应票**未判**（不是通过），并计入 eligible/skipped/judged 覆盖 | `skin_trust.rs` |
| soak 判读 | 每行自己的红线：skin gate 42 / die reflex 92；风扇线 = 行内 target + deadband | **独立实现**，不 import 治理器；旧行没有行内配置就 `NOT EXERCISED` | `scripts/soak-verdict.py` |

## 四、契约测试能证明什么

`scripts/check-gate-lines.sh` 只解析常量/配置/哨兵默认值并断言顺序与共享，**不改任何值**。
它能挡住“把某条线改到别的层上面”的漂移，挡不住“层内逻辑写错”——那是各层自己的单测和真机
证据。`--self-test` 把 die hard 线改成 80（低于哨兵 90）并要求失败。

## 五、soak 证据的字段语义（r220 从 README 迁入）

- `sv-soak.timer` 每 5 min 往 `ec/evidence/soak.jsonl` 追加一行；一行用**一个
  `snapshot-lean` 请求**取状态 + EC 读数（7 个寄存器；托盘同样用它）。旧执行器会拒绝它，
  此时回退 `snapshot`（11 读），再回退 `status`+`state` 两个请求；行里分别记
  `read=snapshot-lean` / `snapshot` / `two-requests`（回退也用同一个 reducer，温度不会丢）。
- `reachable`：这一行有没有拿到执行器的回答（`false` 是采集失败，不是机器故障）。
- `journal_errors`：窗内 `sv`/`sv-hw` 的 **warning 及以上**日志行数（按 syslog priority，
  不再用 `error|failed` 英文关键词）。
- `trust_lost`：窗内 `skin trust lost` 的次数（安全方向，但必须计数）。

## 六、RAPL / watchdog 的观测边界（r239）

- **RAPL 开机竞态**：`sv-hw` 在降权前打开 `intel-rapl:0/energy_uj`；冷启动时 powercap
  属性可能还没出现。r239 起 `open_rapl_when_present` 只对 `NotFound` 重试 10 s，仍失败
  才记录一次并继续。`sv status --json` 的 `power_watts=None` 含义是**本 boot 没有 package
  power**：`>21 W` 域守卫与 1 s 峰值守卫都失效。`sv doctor` 的 `power` 行会把它降为
  **warn**（不再是静默降级）。
- **死机取证配置**（r239 S2，owner 授权）：`RuntimeWatchdogSec=30s`（systemd 占用
  `/dev/watchdog`，本机是 `intel_oc_wdt`，timeout 30 s；`iTCO_wdt` 在 `/dev/watchdog1`，
  未启用）、`kernel.panic=10`、`kernel.hardlockup_panic=1`、`kernel.softlockup_panic=1`、
  `kernel.panic_on_oops=1`；`kdump-tools` + `crashkernel=256M`（systemd-boot 的 entry
  `options` 与 `/etc/kernel/cmdline` 都写了，备份 `*.bak-r239`）。
- **边界**：SMI/EC 固件挂死时 CPU 不响应 NMI，`hardlockup_panic` 与 `intel_oc_wdt`
  都可能不触发；`iTCO_wdt`（PCH）理论上更可靠，但 systemd 只用 `/dev/watchdog`。
  这条限制必须写进死机证据，不能把"配置已开"当成"下次一定有 vmcore"。
- 受控 crash（`sysrq c`）已验证：kdump 生成 `/var/crash/<stamp>/{dump,dmesg}`，
  `panic=10` 自动重启；`last -x` 把上一 boot 标为 `crash`。

## 七、24 h 窗口的最低日志保留要求（r228 S2 / r229 S2b）

`soak.jsonl` 的 `journal_errors` / `trust_lost` 是**采样当时**测量的，事后重判不依赖 journal；
但 `soak-verdict.py` 里另外两项是**事后**读 journal 的：manual-override 误报行数用
`journalctl --system -u sv.service`，采样缺口对应的 suspend 数用 `journalctl --system`。
因此开窗的最低要求是：**判定当日这两个域各自都还保留窗口起点之前的日志**。最早一条的
取法是 `journalctl --system [-u sv.service] -o short-iso | head -1`；
`--reverse -n 1` 取的是**最新**一条，不能用。

- 本机原 `SystemMaxUse=64M` 只留约 17 h（r227 实测），窗口前 16 h 57 m 的日志被 vacuum，
  两项事后检查读到 0 却报 PASS（**盲 PASS**）。2026-12-09 实测还有 ~130 MB/h 的
  `xwayland-satell` 日志风暴；已把 `zz-limits.conf` 提到 `SystemMaxUse=2G`（本机 `/`
  还有 303 G 空闲）。
- **判定器守卫**：两个域分别取最早一条并与 `--since` 比；任一域起点晚于 `--since`，
  对应的 `journal covers the window start (system|sv.service)` 与依赖它的检查一律 FAIL
  并打印 `NOT MEASURED` 和该域自己的缺失时长；journalctl 读不到同样算 FAIL。
  两域不同步是常态（实测 system 首条 `23:11:02Z`、sv.service `23:13:45Z`，差 162.9 s），
  不能共用一个覆盖结论。
- 开窗前自检：`journalctl --system -u sv.service --since '<24 h 前>' | head -1` 和
  `journalctl --system --since '<24 h 前>' | head -1` 都必须有输出；开窗期间不要
  `systemctl restart systemd-journald`、不要手工 vacuum、不要在窗口内改日志容量。
  `soak-verdict.py --self-test` 用 stub `journalctl` 覆盖“system 覆盖但 sv 不覆盖”、
  “起点晚于 --since”和“读不到”三种形状。
- **窗口还必须证明“检测路径真的跑过”**（r235 复核）：
  - `VR vote domain coverage`：VR 票只在 `vr_lag <= 42 °C`（`VR_VALID_MAX_C`）内判，高于它
    只是“未判”。verdict 按行里的 VR 统计 `valid/out`、占比与最长连续域外时长；有效占比
    < 20 % 时该项 `NOT EXERCISED`，窗口不能算完整 PASS。
  - `die vote domain coverage`：governor 发布 `eligible/skipped/judged`（`/run/sv-sentinel/die-vote`，
    行字段 `die_vote_*`）。verdict 取窗口差值算 `judged/(judged+skipped)`，< 20 % →
    `NOT EXERCISED`；无字段（旧采样器）同样 `NOT EXERCISED`。`DIE_STEADY_SPREAD_C=12`
    决定“skipped”：τ 内 die 跨度 >12 ℃ 时 die 包络票未判（r236 现场 trip 的形状）。
  - **stuck-fan 判定用 journal 证伪**（r237 S2，r238 S1 修正）：**单行段**（一个 5 min
    采样）→ `NOT EXERCISED`（一个采样不能证明“保持”）；**≥2 行段**只在
    `(首行 + 一个 tick, 末行)` 之间找 `fan duty:` 变化——**进入该段的那次变化不算 ramp**，
    段内确有变化才 `ramp artifact, NOT JUDGED`；≥2 行、段内无变化、皮肤持续超线 → FAIL。
  - `power_peak_w` 的失效语义：1 s 采样线程没启动或区间内无有效采样时字段为 `null`
    （“不可用”），**不是 0 W**；此时域判定只用均值，降级会在 journal 打
    `1 s power peak: no valid sample ... (peak unavailable, NOT 0 W)`。
  - `claim` 与 `cur_state` 是两个量（实测 claim×0.5），soak 行同时记录 `claim`、
    `fan_duty`、`fan_cur_state`；**都不等于 RPM**（无 tach）。
- **开窗前跑** `sudo scripts/soak-preflight.sh --since <ISO>`：只读检查部署 hash 与
  manifest、单 EC 写者、`mode=live`、1 s 峰值有效（带 4T 短负载）、热遥测可读、
  `cur_state` 可读、两域 journal 起点、`SystemMaxUse=2G`，最后打印 `PREFLIGHT: OK`。
- **判新窗口优先用仓库脚本**：`python3 /root/sv1/sv/scripts/soak-verdict.py --jsonl
  /var/lib/sv/evidence/soak.jsonl --since ... --until ...`。已安装的
  `/usr/bin/sv-soak-verdict` 只有 `--self-test` PASS 且输出含
  `journal coverage (system)` 与 `journal coverage (sv.service)` 两项时才可用
  （r229 包 `9df5d6c0…` 满足）；旧 `9b72d494…` 没有域守卫和
  `released + override:0` 修正，**不得**用它判新窗口。仓库脚本是权威，未来包可能滞后。
