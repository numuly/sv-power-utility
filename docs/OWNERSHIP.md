# SV 外部写者所有权协议 — 设计判定（2026-10-12）

> **用户拍板 2026-10-12。** 本文件是 `sv` 对外部写者（`platform_profile` / PPD）的**所有权协议设计判定**。
> 机理（AML 摘录、谁写谁赢）与原始证据**不在本仓**：它们在归档仓 `mint/sv-legacy`
> （`ec/reference/`、`ec/evidence/`），本仓不保留 `../ec/` 相对路径（会变成死链）。
> 执行工单见当轮任务书。

## 0. 决定（拍板）

1. **分层混合**：**风扇 = 掩蔽**（闭环接管时持 `_FSL≠0`）；**PL = 串行化**（心跳 + 漂移检测重断言）。
2. **释放态（`_FSL=0`）的 durable 曲线钉 `CEFM=0`（cool）** —— **fail-safe 底线**；**`quiet` 只作挥发性叠加**（sv 直写 `0x79`，任何重推导后自动回落到 cool 再重贴）。
3. **不采纳"让位"**（把 fan/PL 交给 `platform_profile`）：它与项目核心目标（**连续风扇 `0x77` + 自定义瓦数**，即"超越 panafanpwr"的定义）直接冲突。**记为将来可选降级模式**，附触发条件（上游 ABI 落地 + 用户接受降级）。

## 1. 问题

EC 写分三层，**只有前两层跨 `WAK`/`SEFM`/`SEPL` 存活**（机理已由本机 SSDT2 锁定）：

| 层 | 载体 | 跨唤醒？ | 谁写 |
|---|---|---|---|
| **策略层** | `CEFM`/`EPLE`（`SEFM`/`SEPL`） | ✅ durable（是 `REPL`/`REFM` 的**输入**） | 固件 `_OSC`；**PPD / `platform_profile`**；协议请求 `reset`/`resume`（`sv pl --reset` 仍在；`resume` 没有 CLI 入口，只有内部/测试调用） |
| **覆盖层** | `_FSL`（`0x77`） | ✅ durable，且 **`_FSL≠0` 时 EC 忽略 `0x79`** | `sv-hw`（唯一 EC 写者） |
| **推导层** | `0x79`/`0xCA`/`0xCB` | ❌ 每次 `WAK`/`SEFM`/`SEPL` 被 `REFM`/`REPL` 重写 | `sv-hw` 直写 → **必被 clobber** |

**外部写者**：上游 `platform_profile`（panasonic-laptop）写 `SEFM`/`SEPL` → 触发 `REFM`/`REPL` → 异步冲掉 sv 的 `0x79`/`0xCA`/`0xCB`。
- **本机现状**：`/sys/firmware/acpi/platform_profile*` **不存在**（`panasonic_laptop` 只是旧 hotkey 驱动）→ 风险**已识别、未发生**；PPD 一旦发现该 ABI 即会按电源档驱动它。
- 上游作者**明确不动 `_FSL`** → 风扇覆盖层永远归 sv；冲突只在**曲线/PL 的推导层**。

**现场漂移证据（2026-10-12 live）**：`sv sensors` = `CEFM=0x0`(→cool) / `EPLE=0x0`(→0xFF 无限)，而 `sv status` = `fan=auto:quiet` / `limits=15/15W`。
即**策略层与推导层已经不一致**：任一次 `WAK`/`SEPL` 会把 PL 变 `0xFF`、把曲线变回 `cool`，靠 `pl_reassert`（≤60 s）兜回。

## 2. 协议

### 2.1 所有权令牌 `_FSL`

- **语义**：`_FSL≠0` = sv **拥有**风扇（由构造屏蔽 `REFM` 的曲线重写）；`_FSL=0` = **交回**曲线。
- **获取**：闭环首次把 duty 提到 >0 时获取（写 `_FSL=duty`）。
- **释放**（谁获取谁释放）：`duty==0`、`mode=system`、执行器退出 / **哨兵**直写 `_FSL=0`。
- **记一条**：获取/释放各写一条 journal（令牌语义要可审计，而非隐式状态）。
- **单访问者锁**（round 26 S9 / r66 T72）：`/proc/acpi/call` 是「先写命令再读回答」的信箱，
  所以约束是**同一时刻只有一个访问者**，不是只有一个写者。`--live` 与 `--shadow` 都在
  `/run/sv/executor.lock` 上 `flock`（非阻塞），第二个 `sv-hw`（任何模式、哪怕换了 socket）
  直接退出 3；`sv doctor` 的 `writer` 检查看到 live+shadow 并存会 fail。

### 2.2 风扇 = 掩蔽

- 闭环接管期间持 `_FSL≠0`（现状已如此）；任何曲线写会释放 `_FSL`（`platform.rs` 约束 1），故**曲线写后必须重断言 duty**（现状已如此）。
- 由此，外部写者的 `REFM` 曲线写**被 EC 忽略**——风扇被构造性保护。
- **外部释放会被发现并重取**（round 26 S4）：executor 的 claim 从 `override:<duty>` 变成
  `auto:*`（或别的数）而我们仍记着自己持有 duty 时，治理器把 claim 当事实，丢弃旧 duty 并在
  同一拍重新写 `_FSL`。没有 CLI 标记的正 override 也按外部释放处理（所有权默认在治理器）。
- **人工持扇时不得发会释放 `_FSL` 的写**（round 26 S1/S2）：`mode=system` 的 PL 半重试在
  标记有效期间**推迟**（`Fsl(0)` 是 `release_to_firmware_actions` 的第一步）；`sv pl --clear`
  / `--reset` 本身会释放风扇，所以 CLI 在 `Ack` 后同步清掉手动标记，治理器下一拍重取。
  `manual` 标记永远不应与 `_FSL=0` 并存。
- **风扇写被拒时**（round 27 S7）：重试按 `RETRY_BACKOFF_S` 有界；连续 3 次失败后回落到 EC
  曲线（把 `0x79` 钉回 cool、释放 `_FSL`），等一个 cool 心跳再试。只记一次 warn，
  `sv status` 的 `fan src` 与实际 claim 一致；自家被拒的 claim 变化不得记成 external release。

### 2.3 释放态 durable 曲线 = 钉 `CEFM=0`（cool）

- **行为变更**：sv 在 `sv` 模式下**确保 `CEFM=0`**（durable cool），并在**检测到漂移**时重钉。
- **不改变**：稳态仍用 sv 直写 `0x79` 表达 `quiet`（挥发性叠加）——只是在任何重推导后**先回到安全的 cool，再重贴**。
- **不改变**：档位不驱动风扇（`SKIN-THERMAL §5.4`）——tier 仍只影响 PL 包络与 EPP；durable 曲线恒 cool。
- **注意**：`mode_for()` 的 `MODE_ECO={sefm:1}` 是固件"eco→quiet"映射；**稳态路径不写 `SEFM(1)`**（钉 `CEFM=0` 只把现有事实显式化）。例外是协议请求 `reset`/`resume`/`apply-system-power-profile` 这些 legacy 镜像（`sv pl --reset` 仍可触发它；`resume` 没有 CLI 入口），它们按当前档位重放（`mode_for`），会写 `SEFM(1)`；释放/交还路径（`pl --clear`、`sv restore`、`mode=system`）不在此列，恒留 `SEFM(0)` + 有界 eco PL。
- **短挂起（r209 S1）**：短于 `gap_reset` 的 s2idle 周期（本机实测 22 s vs 30 s）不再被漏掉——唤醒后当拍重贴 desired 曲线（`cause=resume`），机制与保证窗口见 §2.4 末条。
- **bootstrap 兜底（r213 A-lite）**：`bootstrap_at=45/180` 是 **fallback**，不是冷启动主路径（正常开机第一拍就写）。
  **默认列表下 45 s 保留**，作为不可见外部写者/own-duty 的早期兜底；**45 s 点真实写入成功后**，后续点（180）
  直接标记完成，不再多写一次（正常开机曲线写 3 → 2 次）。首拍没写、写失败、manual 消费、own-duty defer、
  dry-run 都**不**跳过 180。`reset_bootstrap`（EC 重连/生命周期）恢复**配置的** bootstrap 点
  （默认即 45/180）。**不是 full A**：不会因为
  首拍成功就跳过 45（实测 +11 s 的不可见外部写者只能靠 45 兜住）。
  **口径边界**：该保证只对**默认/示例配置**成立；`bootstrap_at` 可被配置改成不含 45 的列表，
  或显式清空（`bootstrap_at =` = 禁用冷启动补偿，`config.rs` 明确允许）。改列表/清空即改变此保证；
  `validate` 只检查升序与 ≤3600 s，不强制含 45。

### 2.4 PL = 串行化（+ 漂移检测）

- PL **没有覆盖层**（不像风扇有 `_FSL`）→ 唯一能保住自定义瓦数的路是**重断言**。
- **保留**：`pl_reassert` 心跳（≤60 s）+ resume 重断言（≤1 tick）。
- **新增**：读 `EPLE`/`CEFM`（`state_actions` 已读）与上次值比对；**漂移即当拍重断言** PL（+ 曲线）→ 把外部写者的掩蔽窗从 ≤60 s 压到 **≤1 tick（5 s）**。
- **阈值/去抖**：由 `7.3`（对抗写者实测）标定，避免与写者拉锯抖动。
- **短挂起检测（r209 S1）**：resume 不再只看 `gap > gap_reset`。`sv` 的 `Clock` 每拍同时读
  `CLOCK_BOOTTIME`（`/proc/uptime`，含挂起）与 `CLOCK_MONOTONIC`（`Instant`，挂起时停走）；
  BOOTTIME 增量比 MONOTONIC 增量多 **>3 s**（给两边独立整秒截断留 1 s 余量；因此只会漏掉短于
  一个 tick 的睡眠）即判定发生了一次挂起，**即使它短于 `gap_reset`**。判定后重置皮肤 settle 窗口并置 `pending_resume`，当拍以
  `Verdict::Reassert` 重贴 desired 曲线（`cause=resume`）——resume 是**事件不是重试**，不受
  60 s 重试退避限制（若这次写失败，下一次仍按退避重试）；执行器 claim 随写入更新，
  `sv status`/soak 不再继续报旧曲线；**保证窗口 = 唤醒后 ≤1 tick（5 s）**。`gap_reset` 只作为
  没有单调时钟的 Host/模拟器上的兜底（长时间停顿仍按旧规则重断言）。
- **重试退避（r211 B）**：60 s 退避只由**失败**的曲线写触发（`last_failed_attempt: Option<BootTime>`，
  `None` = 自启动/上次 resume 以来从未失败）。**成功写不进退避，也不清零失败历史**——因为成功
  根本不进入退避；`resume` 只清掉上次失败的退避，不再用会饱和的 `now-60`。因此开机第一拍就
  reconcile、`bootstrap@45s` 在 45 s ±1 tick 落地，而不是被拖到 60 s。这是退避语义修复，
  不是控制策略变化（`bootstrap_at`/`gap_reset`/`reassert_*`/`fan_duty_min`/tick 均未动）。

### 2.5 第二写者登记

在 `docs/` 与本文件明确：`platform_profile`（内核 ABI）+ **PPD**=**已知外部写者**；机理见 §1；本项目对其策略为 §2.2–§2.4。

## 3. fail-safe 不变量（不得破坏）

1. **durable 曲线 = cool**：任何提权者/写者/唤醒之后，最坏落在 cool（安全曲线），绝不落在无保护的 quiet。
2. **PL 有界**：自定义 PL 的失效方向是**固件表值**（回退，不是无限）；漂移窗 ≤ 1 tick。
3. **`_FSL` 可释放**：执行器死 → 哨兵直写 `_FSL=0`（现状），风扇回无覆盖曲线。
4. **单 EC 写者**：全部写入仍经 `sv-hw`（不得引入第二写者；唯一例外见 `README.md`「安全 / fail-safe」）。

## 4. 实现清单（给执行者；**改码 → soak 窗内**）

1. `sv-core`/`sv`：跟踪上次 `CEFM`/`EPLE`（telemetry 已带 `aml`）；漂移 → 触发一次 reconcile（曲线 + PL）。
2. `sv`（`daemon.rs`）：`sv` 模式启动 / 漂移时**确保 `CEFM=0`**；序列尾部按 `platform.rs` 约束重贴 desired 曲线 + 自定义 PL。
3. `sv-hw`（`platform.rs`）：若需新动作，沿用 `AcpiAction`（`Sefm(0)` 已有）；保持三条重应用约束与写序。
4. `daemon.rs`：`_FSL` 获取/释放各记一条 journal（令牌可审计）。
5. 本文件 + `docs/`：登记第二写者（§2.5）。
6. **不动**：`reassert_cool/quiet` 心跳语义、哨兵释放逻辑、`mode=system` 一次性让位。

## 4b. PPD/tuned 的 `no_turbo` 写入（TASKS r110 T156）

`tuned` 的 `balanced`/`balanced-battery` profile 带 `boost=1`，切 profile 时会写
`no_turbo=0`；PPD 也可能写。它不是动态调度器。`mode=system` 下 sv 只让出
**EPP/风扇/PL**，`no_turbo` 仍由 sv 的 `sv turbo` + turbo guard 决定：
TASKS r143 S1: 治理器每 5 s **自己**读 `no_turbo`/EPP 比对期望，只在不一致时发布
`lever-dirty` 让 root `sv-epp` 动手（5 s 承诺不变）；`sv-epp.path` 的 lever/dirty/
turbo/flip 触发是主路径，`sv-epp.timer` 只做 **5 min 后备**（治理器停/卡）。
`system + off`/电池在外部写 0 后会在 ≤5 s 内被写回 1。`sv` 停止时 guard 文件过期，
同样按 deny 写回 1。

## 5. 待验证 / 未决

- `7.3` 对抗写者实测：sv 的**察觉延迟 / 恢复时间 / 是否拉锯**；用于标定 §2.4 的检测去抖阈值。
- 释放态 `quiet` 叠加是否保留（现为保留；若实测"回到 cool 再重贴"造成可感抖动，可改为 durable=desired）。
- "让位"模式的触发条件与形态（未采纳，留将来）。

## 6. 证据

- 机理/AML：`ec/reference/firmware-reapply-20261012.md`、`ec/dsl/REAPPLY-NOTE.md`、`docs/upstream-lkml-20261011/acpi-ssdt2/ssdt2.dsl`。
- 上游：`docs/upstream-lkml-20261011/reply-body.txt`（`_FSL` 掩蔽 `platform_profile`、profile 跨 suspend 存活）。
- 现场：`sv sensors`（`CEFM`/`EPLE`）vs `sv status`（fan/limits）；`sv-hw` journal（每 ~60 s 重发 `0xCA`）。
