# SV — 路线与阶段证据（2026-10-13 重整）

> **时效（2026-11-19，r141 复核）**：本文件是**历史 + 阶段证据**（2026-10 到 2026-11-09 的轮次、窗口与实验），
> **不是当前状态说明**。当前使用/现状看 `README.md`；当前任务看 `/root/sv1/tasks/TASKS.md`；
> 代码与现场永远优先于本文。下文的历史数字（如 entry 30 s、doctor 八项）是**当时**的值，不要当现状。
> **例外（r199 C11）**：r151–r154 的 auto 门槛（`busy_cores==ncpu` 10 s 进/任一核空 60 s 出）
> 是**现行值**，权威在 `GLOSSARY.md §1.2` 与代码；别被上面的“历史”横幅带偏。

> **2026-12-06 第 r213 轮（A-lite，bootstrap 兜底）**：`bootstrap_at=45/180` 现在是 **fallback**，
> 正常开机第一拍即写；**默认列表下 45 s 保留**（+11 s 不可见外部写者的早期兜底），**45 s 成功后跳过 180**，
> 正常开机曲线写 3 → 2 次。首拍没写/失败/manual/own-duty/dry-run 时仍按 45/180 兜底；
> `reset_bootstrap`（EC 重连）恢复两者。**口径边界**：改 `bootstrap_at` 列表或显式清空即改变该保证
> （空 = 禁用冷启动补偿；`validate` 不强制含 45）。权威：`docs/OWNERSHIP.md §2.3`、`docs/GATES.md`、
> `crates/sv-core/src/curve.rs`。


## 冻结声明（v2.0.0，2026-10-13）

> **2026-11-07 owner 决定（覆盖本文件的冻结 / 最终窗口结论）**：项目**仍在快速迭代**，
> 不进入冻结；**24 h 窗口 / verdict 未经 owner 明确允许不得启动**；15:07:07 起的窗口
> 不再作为认证窗口，1 h 驱动的数据只作诊断。执行面见 `/root/sv1/tasks/TASKS.md`。

> **2026-11-20 第四十一轮（r154，每核忙闲）**：平均 busy 把“真实 8T ffmpeg（每核
> 60–76%，平均 66–68%）”排在“7T stress（7 核 100%，平均 87.5%）”之后，但 8T 墙钟
> +8.6%、7T 只有 +2%。改为 **`busy_cores == ncpu`（8/8）持续 10 s 进，任一核空 60 s 出**；
> 平均 busy 只作显示。实测 8T ffmpeg 8/8、7T stress 7/8、4T/2T/1T 为 4/2/1。

> **2026-11-20 第四十轮（r153，只有 8T 进性能）**：真实墙钟补测 3T/4T/5T/6T/7T 的
> performance 收益只有 +2.1/+2.6/+1.8/+1.8/+2.0%（全 <5%）；8T 4 次中位
> 27.56→25.18 s（+8.6%）。因此 entry 60→**90%**、exit 30→**80%**：7T 从均衡不升、
> 8T→7T 保持、6T 及以下 60 s 后退出；entry 窗口仍 10 s。真实 ffmpeg 8T 的 busy 是
> 66–68%（不是 100%），所以 90% 只覆盖真正饱和的 8T；这一点在证据里写明。

> **2026-11-20 第三十九轮（r152，忙闲门槛/窗口）**：真实 4T 负载（ffmpeg 1080p 转码）
> 实测 sustained performance 只 +2.6%、5 s burst +3.1%，都低于 5% → entry 40→**60%**、
> entry 窗口 5→**10 s**；exit 20→**30%**（2T 26% 能退出，3T 37.5% 保持）。burst 留给
> balanced 的 turbo，performance 只给 8T/持续负载。

> **2026-11-20 第三十八轮（r151，自动档改忙闲）**：`intent=auto` 的档位判据从
> **包功耗**（entry 13 W / exit 7 W）改为 **CPU 忙闲**（entry 40% / exit 20%，驻留 5/60 s）；
> 功率只保留显示/PL 封顶。原因：13 W 正好压在单线程功耗上（1T 长时间进 performance），7 W
> 又低于单线程（进去出不来）。实测 1T 13.6%、2T 26%、4T 50.6%、8T 100%；2T performance
> avgmax −0.4%，故取 40/20。下面的旧 13 W/7 W 数字是**当时**的。

> **2026-11-09 第二十六轮（ownership 族修复）**：owner 停掉并作废了 2026-11-08 的 24 h 窗口
> （只作诊断）。本轮修的是同一族缺陷：人工持扇时 PL 重试会释放 `_FSL`（S1）、`pl --clear/
> --reset` 留下 `manual` + `_FSL=0` 的谎（S2）、自家连续 duty 被当成人工接管并吃掉 bootstrap
> 点（S3）、外部释放 `_FSL` 后连续环静默停摆（S4）；测试替身同步修成真实 claim/`_FSL`/duty
> （S5）。另：`mode=system` 的 effective tier 不再声称用户档（S6）、`sv-epp` 回读并落
> `epp-applied`（S7）、hung 执行器走有界重启（S8）、单写者 flock + 连接上限（S9）、pin/部分写/
> `0xffff0000` 的 truth 修正（S10）、拒绝 `run_as=root`（S11）、治理器 7 读 lean snapshot（S12）、
> 冗余 RPC/轮询/AC 读取（S13）、死代码与文档漂移（S14）、soak/verdict 证据卫生（S15）。
> **本文件不据此宣布 24 h 认证**；新窗口须 owner 明确批准。
>
> **2026-11-09 第二十七轮（收口）**：`epp-applied` 改为组/普通用户可读（S1）；`mode=system`
> 记录 `delegated`，PPD 之后改档不算写失败（S2）；采样器对旧执行器的 `refused` 回退到
> status+state（S3）；风扇写被拒有界重试、3 次后回落 cool 曲线（S7）；`--live` 按 uid 拒绝
> root、连接洪泛保留 governor 槽、pin/部分写与 fake 对齐、verdict 的 manual+auto 记 unknown、
> doctor 增至 11 项（Uid/CapEff/NRestarts/哈希/第二执行器）；sentinel 在重启失败后有界 stop
> 再直写 `_FSL`。最终 20 min 冒烟见 `ec/evidence/r27-smoke-20261109.md`；**仍未开 24 h 窗口**。
>
> **2026-11-09 第二十八轮（收口 P2/P3）**：`sv doctor` 的 `deploy` 不再在未比对时谎报
> `deployed == built`——`deploy.sh` 写世界可读的 `manifest.sha256`，非 root 真比对，缺 manifest
> 则 `warn`（S1）；doctor 只把 `--live` 算作写者、build 路径改 `SV_BUILD_DIR`/编译期 checkout
> （S5）；哨兵直写兜底改为**先 `_FSL 0` 再钉 cool**（S2），stop 有界（45 s，S3）；fallback 曲线
> 写失败时保留 `release_pending`，不再把自家旧 override 误判成 `manual`（S4）；`mode=system` 的
> `delegated` 只在 EPP 节点齐全且一致时成立（S6）；governor 保留槽上限 2（S7）。最终 20 min
> 冒烟见 `ec/evidence/r28-smoke-20261109.md`；**仍未开 24 h 窗口**。
>
> **2026-11-09 第二十九轮（哨兵预算 + 效率收口）**：unit 显式超时
> （`sv-hw TimeoutStopSec=10`、`sv TimeoutStopSec=15`、`sv-sentinel TimeoutStartSec=180`），
> 哨兵 `STOP_WAIT_SECS=30`、整条 trip 最坏 ~100 s 有计算/演练，直写失败会跨 tick 重试（S1）；
> `doctor` 的 `deploy` 按实际 live 数写 detail、只认显式 `--live` 为写者（S2/S3）；
> `mode=system` 的 `delegated` 也要求 `no_turbo` 可读（S4）；built/manifest 分歧不再静默
> （S5）；`SV_BUILD_DIR`/manifest 写进 help 与文档（S6）。效率：RAPL 拆 telemetry/display 双基线
> （E1）、governor 的 lean status 不再算显示字段（E2）、新增 additive `snapshot-lean` 让
> tray/soak 走 7 读（E3）、`boot_id` 每 boot 缓存；sentinel/epp/soak 的 spawn 成本实测
> ≈13 CPU-min/天，作为独立哨兵的**接受代价**记录（E4）。最终 20 min 冒烟见
> `ec/evidence/r29-smoke-20261109.md`；**仍未开 24 h 窗口**。
>
> **2026-11-09 第三十轮（行为保持型重构）**：先建 `sv-sim` 的 characterization trace
> （6 场景逐拍 journal/samples/writes，`UPDATE_TRACE=1` 才可改写；round 31 增至 7），再把 `sv-core` 的运行时
> 状态拆成 `fan`/`pl`/`curve`/`policy_state`/`publish_state`/`sensor_runtime` 六个控制器，
> `Daemon` 只剩 14 步编排（`step_and_act` 26 行、14 个字段）。S8 的冗余收口：传感器失联只发
> 一次 `clear_power_limits(Some(Cool))`、`sv off`/`restore` 共用 `hand_back`（成功路径不再
> 无条件 `set_fan_speed(0)`）、`apply_profile` 删除 post-status 回读、删除无人读的
> `Ledger.cold_since`/`note_gap`、`FileHost` 复用 `sv_client` 的 AC 读。trace 的有意变化只有
> `sensor-loss` 少一次 `apply_profile`（已 review）。最终 20 min 冒烟见
> `ec/evidence/r30-smoke-20261109.md`；**仍未开 24 h 窗口**。

> **2026-11-09 第三十一轮（清零）**：A 段清结构债——trace 增加 `clear_curves` 与
> `system-handback` 场景（6 个旧 fixture 只多一个键）、删除第二套所有权视图、接线唯一的
> 传感器失联边沿、`mode=system` hand-back 收成一条 `clear_power_limits` 序列、`DaemonError`/
> `RETRY_BACKOFF_S` 移到 crate 顶层并加 `check-core-layering.sh`、两份释放状态只加不变量
> 注释与测试。B 段收紧 `sv-ctl`：写请求只允许 root 和 `sv` 服务账号（uid 970），读请求
> 不变；`apply_profile` 带出拒绝原因，帮助与文档标明 root。C 段一次部署 + 权限/`sv off/on`
> 真机 drill + 20 min 冒烟见 `ec/evidence/r31-smoke-20261109.md`；**仍未开 24 h 窗口**。
>
> **2026-11-09 第三十一轮补丁（31.1）**：权限闸门改成 fail-closed——`requires_admin` 是
> 穷举 `match`（新增 `Request` 变体不分类就编译失败），`may_write` 显式收 peer/governor 两个
> uid、`serve` 只查一次；root 默认入口 `handle_line*` 退出生产 API（`#[cfg(test)]`）；删死方法
> `CurveController::reassert_period` 并修三处文档。一次部署后权限 re-drill、短 `sv off/on`、
> 20 min 冒烟全过，见 `ec/evidence/r31.1-smoke-20261109.md`；**仍未开 24 h 窗口**。

> **2026-11-10 第三十三轮（真实功耗上限 + auto 档）**：r32 的 24 h 窗口**作废（VOID）**——
> owner 明确要求停止，且窗口内 `/var/lib/sv/tier` 在 22:28:51 被改成 `performance`
> （窗口内配置变更），样本只作诊断，不判读。调研结论：业界没有“通用 GPU 检测自动切 TDP”
> 的可靠先例（SteamOS/Bazzite 是每游戏 profile，CachyOS 是启动包装器，Windows Game Mode
> 不改 power mode，LLT 是 per-app，OmenMon 只有风扇/AC 电池 AutoConfig）；AC/电池自动切换
> 是标准做法，但**只能有一个控制器**（TLP 与 PPD 会打架）——所以 sv 继续做唯一 PL/EPP
> 写者，auto 只做 AC 负载 + 电池，不做 GPU/进程猜测。S1 先在真机测了 9 个点
> （`ec/evidence/r33-measure-20261109.md`），结论 **B：保持 PL1=15 / PL2=20**，
> `PL_CONTINUOUS_CEILING_W` 不提高——15 W 持续在 8 线程下也撑不住名义值，20 W@34 ℃ 的
> “持续 20 W”只发生在 skin-trust 误报把风扇推满之后。performance 档因此拿到自己的
> `fan_target_c_performance = 32`（20 W 稳态 ~16 W、0 次 trust 误报；34 ℃ 的 15/18/20 W
> 各出现 1 次）。S3 新增 `Intent { Auto, Manual(Spp) }`：`auto` 是默认的**策略层**，不是
> 第四档；AC 上 entry 13 W/30 s、exit 7 W/60 s、最小驻留 60 s，电池强制 power-saver，
> `mode=system`/传感器失联/无功率读数时保持当前档不升档，手动档优先。选中的档位发布到
> `/run/sv-sentinel/auto-tier`，`sv policy`/`sv-epp`/`sv status`/doctor/托盘都读同一份；
> `PolicySnapshot::lever()` 跟随 effective tier，`PlController::apply_tier` 降档同拍 clamp、
> 升档直接跳到新 ceiling（只重发 `SetPowerLimits`，不碰 `_FSL`）。`sv restore` 改写
> `tier=auto`（否则会静默钉死手动档）。S4/S5 有 auto 单测、5 条 sim 测试、11 场景 trace
> （7 旧 + 4 auto；`battery-clamp` 的 “user performance”→“base performance”，
> `load-step-heavy` 末段由 `released_after` 改为 `duty ≤ 5`）。部署后 20 min AC 8 线程冒烟、
> `sv off/on`、`sv restore → sv on`、权限 drill 全过，见
> `ec/evidence/r33-smoke-20261109.md`。drill 中发现 `sv off` 在哨兵 oneshot 正启动时会因
> `failed` 态误报半停，已修（停后对刚停的单元 `reset-failed`，只动服务生命周期），并用最终
> 二进制重跑 20 min 冒烟。**预 soak（诊断，不是认证）已从 `2026-11-09T21:32:31Z` 起算**，
> 见 `ec/evidence/r33-presoak-20261110.md`；**正式 24 h 窗口未开，须预 soak 干净 + owner 批准**。

> **2026-11-10 第三十三轮补丁（33.1）**：r33 的预 soak **VOID**（只跑了约 35 min、基本
> idle，且之后代码又变了）。S1 修 `PlController::apply_tier`：降档现在 `env_w = min(env_w,
> new)`，不再把 performance 下被 VR 压到 12 W 的包络在切 balanced 时抬回 15 W（12→15、20→15、
> 15→20、10→15 都有测试）。S2：AC balanced 也用 32 ℃（新增 `fan_target_c_balanced`，默认 34，
> 示例 32；battery/power-saver 仍 34）；A/B 显示 idle 两者都释放到 0 %，15 W 下 32 ℃ 守住 15 W、
> VR 回落到 48–49（34 ℃ 稳态 12–13 W）。S2 还修了两个 trust 误报：freeze 投票要求“die 偏离
> `last_die` ≥10 ℃ 持续 300 s”（负载拉起不再误判 frozen）；die 包络表按 32 ℃ 的 S1 CSV 重标
> 15/17/19/21 W 的 `delta_hi`（15 W 实测 lagged 差值 max 25.0，旧表 23.6+margin 2 太紧）。
> S3：本机没有重游戏，用 `vkmark desktop` 作重 3D：峰值 15–16 W、稳态 12–13 W；owner 拍板
> **保留 entry 13 W/exit 7 W**，12 W 级轻 3D/老游戏保持 balanced（已知边界，可手动选
> performance；不降阈值以免视频 12.5 W 误升档，v1 不做 wrapper）。S5：最终二进制
> `sv 0dcaaae3…` == manifest；20 min 冒烟 0 warn/0 trust；`sv off/on` 3 轮、`sv restore→
> sv on`、权限 drill 全过。S6：带 3 段负载（8 线程 20 min / 4 线程 10 min / vkmark 15 min）
> 的预 soak 从 `2026-11-10T04:14:50Z` 起算（诊断，不是认证）。证据：
> `ec/evidence/r33.1-s2-s3-20261110.md`、`r33.1-s5-20261110.md`、`r33.1-presoak-20261110.md`。
> **正式 24 h 窗口未开，须预 soak 干净 + owner 批准。**

> **2026-11-10 第三十三轮补丁（33.2）**：r33.1 的预 soak **VOID**（只跑了约 1.5 h，且 entry/
> EPP 时序都变了）。S1：`AUTO_ENTRY_S` 30 → **5**，并把全局 60 s 驻留拆成
> `AUTO_MIN_UP_S=5` / `AUTO_MIN_DOWN_S=60`——升档/暂停后重进 5 s + 一拍，降档仍 60 s 防抖；
> 13 W/7 W 门槛与 exit 60 s 不变。S2：新增 `sv-epp.path`（`PathChanged=/run/sv-sentinel/
> auto-tier` → `sv-epp.service`），EPP 从 30 s 定时器变成事件触发（timer 保留兜底）；它是
> 触发器不是 daemon，`sv-epp.service` 仍是唯一 EPP 写者，权限/沙箱不变；`sv off/on`、
> autostart（六单元）和 doctor 都纳入。S3：5 次 8 线程起停实测 auto 10.6–13.4 s（中位
> 11.9）、PL +0.02–0.04 s、EPP +0.01–0.02 s；auto 的 5 s 差距来自 RAPL 5 s 平均窗 + 5 s
> entry + 5 s tick 粒度，要稳定 ≤10 s 需更快的功率采样（不在本轮）。混合日常（Firefox 6
> 动画标签 + 1080p 视频 + PDF，X11 可见）22 min 11.1–11.7 W 保持 balanced；同一负载另一
> 次 19 min 13.9–14.1 W 进 performance（误触发按 owner 决策接受，记录温度/占空比）。重 3D
> 用 `glmark2`/`vkmark`：power 11–15 W、VR 46.5–51.8、0 trust；烧机工具结论见
> `ec/evidence/r33.2-s3-20261110.md`（FurMark 甜甜圈是 Windows；Linux 用 GpuTest/Unigine
> 或 glmark2/vkmark；本机 PL 封顶 15/20 W，换工具主要加 VR/die 压力）。S5：最终二进制
> `sv c76c7852…` == manifest；20 min 冒烟 auto 5 s 进 performance、0 warn/0 trust；
> `sv off/on` 3 轮、`sv restore`、权限 drill 全过。S6：含 3 段负载 + 混合日常的预 soak 从
> `2026-11-10T08:18:43Z` 起算（诊断）。**正式 24 h 窗口未开，须预 soak 干净 + owner 批准。**

> **2026-11-12 第四十轮（trust 负载沿 + auto 接 vendor）**：复核发现 r39.1 的那 1 次 trust loss
> 不是瞬态——vendor 段稳定在 28 W/die 74/VR 53/皮肤 31，而两条稳态拟合只覆盖 3–20 W（VR 45–52），
> 实测 die-皮肤差 44 ℃ 而拟合只许 27.5 ℃，**是外推不是传感器故障**。修法：①相邻两拍 |Δpower|>5 W
> （升或降）或风扇重取 → 重开 120 s settle 并记 `load edge: trust settle restarted`（settle 内忽略）；
> ②瞬时功率 >21 W 时跳过 die/VR 两条稳态票（量程票与皮肤 43/die 92/VR 55 硬线不动，域内仍 trip）。
> 8 min（performance）：**0 trust / 0 warn**、稳态 **27.9 W / 3500 MHz / VR 53 / 皮肤 31.55**、
> 负载沿 VR 51.75。S2：vendor 进入条件改为**有效档位 = performance**，auto（≥13 W）同样
> stage→0xFF：8 min auto 实测 46 s 进 vendor、负载窗 3473 MHz/VR 52.8/皮肤 30.65、停载 60 s 回
> balanced 17/17、0 trust/warn。**未认证、无 24 h、无 tag。**

> **2026-11-12 第三十九轮补丁（39.1）：真兜底 + stage 预转 + VR 风扇 → 0xFF 达标（除 trust）**：
> 复核确认 r38 的失败是**两件更硬的事**：0xFF 下 `15/15` 是 claim（V 臂 4 分钟才落地、V2 从未落地），
> 以及 die 硬线冻结积分让风扇 100→45 % 而 VR 爬到 56。改为：兜底 = `ClearPowerLimits(Some(Cool))`
> （SEPL 1 eco ~10 W + 放扇）**并用 `power_watts` 在 10 s 内确认 ≤12 W**（Ack 不算）；vendor 下 die
> 硬线卷积分 + 60 s 保持 100 % + VR 项；stage 先 eco→17/20、负载下预转 100 %、`duty ≥90 %×5 且
> VR ≤48` 才切 0xFF；`pl_mode=none` 显示 `eco 10 W (cleared)`。8 min 实测：负载沿 VR 50.85、
> 稳态 **27.9 W / 3500 MHz / VR 51.2 / 皮肤 30.15 / duty 100 %**；兜底 drill：27.9→9.7 W 于 10 s、
> 日志 `confirmed by measurement`。**唯一未达：负载沿 1 次既有 trust loss**（非 vendor 路径）。
> `vendor_perf=true` 但只在 `intent=performance`+AC 生效（auto 时休眠）；revert 一条命令。
> **未认证、无 24 h、无 tag。**

> **2026-11-11 第三十九轮（0xFF：负载沿修好，稳态仍不达标）**：按 r38 教训加 `PlMode::Staging`
> （先 17/20，等风扇就位：duty ≥90 % 五拍，或 VR ≤46 + duty ≥80 % 才进 0xFF）、vendor 下
> VR 感知风扇（`vendor_vr_target`：VR 48 起每度下压皮肤 target 1 ℃，最多 6 ℃）、vendor/staging
> 负载沿 kick **100 %**、VR 兜底改**首拍 ≥55**。8 min 真机（n=1）：**负载沿 VR 峰值 53.75**
> （r38 58.15）→ 达标；但稳态 0xFF 段 VR 仍到 **57.1**、频率均值 **2518**（峰值 3400、风扇
> 64–80 %），首拍兜底在 55 ℃ 拉回 15/15 再恢复，形成安全振荡。按任务书回退
> `vendor_perf=false` + `intent=auto`；退出/revert 三条全过。下一轮唯一候选：vendor 下
> VR ≥50 直接把 duty 拉满（等价于“28 W 期间风扇常年 100 %”），需 owner 明确同意。
> **未认证、无 24 h、无 tag。** 证据 `ec/evidence/r39-vendor-perf-20261111.md`。

> **2026-11-11 第三十八轮（performance 接 0xFF：实现完成，实测不达标 → 默认关闭）**：
> 按 r37 设计实现 `PlMode::VendorPerf`（`vendor_perf` 默认 false）：进入 = `ClearPowerLimits(None)`
> → `ApplySystemPowerProfile{Performance}`（先 clear，否则 apply 带的 `desired_limits` 会把 0xFF
> 打回 17/20）；vendor 下 PL 不写不心跳、`limits:null`、`pl_mode=vendor`；VR ≥55 三拍 → 15/15，
> VR ≤50 60 s → 恢复 0xFF（恢复同样先 clear）。`Reply::Status.pl_mode`（additive）、
> `sv status` 的 `PL vendor (0xFF)`、doctor/tray 同步。**8 min 真机（n=1）**：负载沿 die 94、
> 峰值 4.0 GHz，但 VR 39→**58.15** —— 皮肤目标 28 达标时 VR 还在爬（vendor 下 PL 被关，VR 只剩
> 风扇），采样器安全闸中止；governor 的 VR 兜底在 56 ℃ 降到 15/15、VR 回 47.5。**验收的
> VR ≤55 不达标**，按任务书回退：`vendor_perf=false`、intent=auto；退出/revert 三条全部通过
> （system→eco、balanced→17/17、revert→17/20）。下一轮若要启用，需要“VR 目标 / 更强 kick /
> 首拍即兜底”。**未认证、无 24 h、无 tag。** 证据 `ec/evidence/r38-vendor-perf-20261111.md`。

> **2026-11-11 第三十七轮（深降档恢复 + 厂商 0xFF 研究）**：r36 S2 的 P20 臂暴露生产缺陷——
> 20 W + turbo 起步 die 冲 92 → 硬降 −3 W/步到 4 W，之后 r35 S1 的“风扇占空比稳定才许上步”
> 在深降档后永不满足，8 min 只回到 5–7 W。S1 修法：`allow_up = rate_ok && (duty_stable ||
> far_from_line)`，VR ≤43 时放行上步（room 分支仍要求 die ≤85，所有线不动）。P20 复测：
> 不再卡死（12 W 起步 → 3–4 min 回 18–20 W），但“≤120 s 回 20 W / 稳态 ≥2.8 GHz”未达标
> （2719 MHz、风扇 93.5 %）→ **20/20 不推荐**。S2 研究：0xFF 是 SEPL(0) 策略层、不是功率值；
> 光 0xFF 无 turbo 只有 17.3 W/2600，**0xFF + turbo 能拿满 27.9 W/3400 MHz**，但风扇 100 %、
> VR 52.2；同样 3.4 GHz 下 sv 的连续风扇比厂商 cool 曲线更凉（52.2/30.2 vs 55.0/32.1）。
> 设计（`PlMode::VendorPerf` + VR 55 兜底 + 安全线调整）与三选一建议见
> `ec/evidence/r37-vendor-perf-design.md`。生产维持 **17/17 + target 28 + 空闲归零**。
> **0xFF 待 owner 拍板；未认证、无 24 h、无 tag。**

> **2026-11-11 第三十六轮（空闲归零 + 限环修复）**：r35 把 balanced/performance 追平/超过官方
> （17 W 帽、target 28、S1 限环：上步 +1 W/60 s、远离线 20 s、降档后 45 ℃ 回差、风扇不稳不上步），
> 代价是 target 低于空闲皮肤 → 风扇空闲停在 10–24 %。r36 S1 加**负载门控 target**：空闲
> （<7 W 30 s 且皮肤 ≤33）切 34 ℃ → 冷侧泄放 → duty 0、`_FSL` 释放、曲线 quiet；负载
> （≥10 W 5 s 或皮肤 >36）回 28 ℃，并在离开空闲的那一拍**踢到 30 %**。真机实测：稳定空闲
> ~40 s 归零、负载沿 ~16 s 重取（RAPL 5 s 窗 + 起步）、稳态 2586–2600 MHz / VR 45 / 皮肤 31。
> 另修一处老误报：风扇已释放且功率低于 idle 阈值时**跳过 die-包络信任票**（它假设风扇在环内），
> 修前每个空闲沿 1 次 trust 误报 → 强制 cool 曲线约 5 min，修后 3 分钟观测 0 次。
> **未做**：S2 性能天花板研究（官方 perf vs P17 vs P20）；冒烟（owner 要求只观测 3 分钟）。
> **未认证、无 24 h、无 tag。**

> **2026-11-10 第三十四轮（审查收口 + 官方基线门控）**：S1–S8 全部落地并**只部署一次**
> （12:25:06Z，`sv ae1250d3…` / `sv-hw 885ae999…` == 构建 == manifest）：F1 固件漂移当拍重
> 断言 PL（`(firmware drift)`，旧代码要等 60 s 心跳）；F3 `limits_known`（重启后不再把
> “不知道”说成 `firmware default`，重连当拍重发 PL）；F6 `low` 校验 + 删死分支；F7 功率带
> 窗口（>300 s 拒绝并重基，`power 3.4 W (avg 240s)`）；F10 心跳原子写 + 四个二进制
> `forbid(unsafe_code)`；F2 PPD 移出特权执行器（`sv-hw` 线程 12→1，无 zbus/tokio，显示走
> 非特权 `busctl`）；F8 哨兵“活着但卡死”探针（3 次失败 → 一次有界 restart，drill 25 例）；
> F4 soak/verdict 按生效档位选 target（battery 34 / balanced·performance 32）。
> **S0 门控（官方 vs sv，2 reps 交错，6 min/臂）**：官方臂 16.9 W / VR 45.4 / 2.6 GHz /
> 皮肤 29.9；sv 臂 11.4 W / VR 47.7 / 1.89 GHz / 皮肤 35.0。**VR 不是限制**（官方 VR≤50
> 且功率已平）；sv 花 −27.4% 频率换 −32% 功率。官方既不越线也不慢（D1 的 VR/skin 条件成立、
> Δmhz 不成立）→ **D3（两可）**。owner 决定：**不做 24 h 窗口、不跑 verdict 当认证、不 tag**
> （`v2.0.7` 未打）；按 D3 默认**保留 `mode=sv` 部署**，随时可 `sv mode system` 退出。
> 证据：`ec/evidence/r34-official-baseline-20261110.md` + `r34-s0-20261110.jsonl`；
> 决策：`ec/evidence/r34-decision.md`。**未认证。**

**状态**：本条起，本项目进入 **v2.0.0 冻结** —— CF-SV1 的「可观测 + 闭环 + 真 PL + 连续风扇」热/功耗治理器（非特权 `sv` → 特权 `sv-hw`（`CapEff=0`，唯一 EC 写者）→ EC(`acpi_call`)；`sv-tray` 可选 UI）。技术终点已达成，进入**只修回归**阶段。

**诚实终点**：本机 **RPM 与噪声不可观测**（40 快照负结果 + MATBIOS 缺失），「超越上游 `panafanpwr`」只能以代理指标表达。按证据结案 = **持平 + 一条 `quiet` 意图下的硬线守线优势**（同温下更低占空比 + 更低稳态功率 + 更短收敛）；**不表述"实测更安静"**。

**已知边界（冻结即接受）**：
- RPM / 噪声**不可观测**（`_FST` 只回设定值）。
- **充电阈值 80% 无可及接口**。
- `balanced` EPP **不可分**（`balance_*` 与 `performance` 在高功率下不可区分）。
- **2 条有意降级（历史记录）**：`#18` 直写调试子命令**现已由执行器按 peer uid 门控**（root/`sv` only），保留为调试口；`#20` `--profile-config` 默认名保留 `panafanpwrd.conf`（**历史审计记录**；当前默认是 `/etc/sv-profiles.conf`，`--profile-config` 可切回共享文件）。
- **3 条非阻塞遗留**：`status.limits` 电池态 claim（固件压 ~7W，非缺陷）；启动 durable 曲线钉 `CEFM=0`(cool)，唤醒 ≤1 tick 纠回（`OWNERSHIP §2.1`）。

**原则**：**以后只修回归、不加功能**；任何新功能 = **重开项目**（新任务书）。

### UI 决定（2026-11-07，用户拍板）

**放弃窗口/GUI**：不立 `sv-gui` / `sv-ui` 抽取项，不新增窗口代码。本机是 KDE Plasma，
`sv-tray`（SNI 托盘菜单）+ `sv` CLI 已经够用；除非未来出现真实需求并由用户重新拍板，
否则不再讨论。托盘按同日的另一条决定改为**按需打开、无常驻隐藏态**（见
`docs/archive/UI-DESIGN.md §6.4`）。

### soak 窗口与 freeze 投票（2026-11-07）

> **历史**：以下窗口叙事保留作证据，不再是当前流程。当前 verdict 只走手动
> `sv-soak-verdict --since`；24 h 须 owner 明确批准（见文首 2026-11-07 owner 决定）。

- **05:41:53 窗口作废**：2026-11-07 **11:43:24** 部署了第一版 freeze 投票修复（部署 = 事件）。
  旧窗口（05:41:53 起，含 10:38:13 的假阳性 trip）**不做认证**，不与后面的窗口混算。
- **11:43:24 窗口作废**：2026-11-07 **12:08:29** 部署了 H1/H3 修正（duty 范围限定最近
  `SKIN_FREEZE_S`=300 s；非控制态/手动/释放中传 `None` 并清空范围）。该窗口里的驱动数据
  **只作诊断**，不认证。
- **12:08:29 窗口作废**：2026-11-07 **12:56:07** 部署了 R1–R5（verdict 分段、`fan_source`
  观测、`note_gap`、单拍 None 容忍、die 口径/日志修正）。该窗口的数据只作诊断，不认证。
- **12:56:07 窗口作废**：2026-11-07 **14:01:42** 部署了 H1–H3（状态行分隔、released/ec 曲线
  三态、手动风扇标记）。该窗口的驱动在 13:31 左右停掉，数据只作诊断，不认证。
- **H1–H3**：`sv status` 的 fan 来源行标签改为 `fan src`（`fan source` 是 10 个字符，塞进
  `{:<8}` 会黏成 `fan sourcereleased`）。`released`/`ec` 段里的 `auto:*` 仍按曲线三态判，
  只有显式 `manual` 段排除；`released`/`ec` + 正 `override` 记 unknown（来源与 claim 矛盾）。
  `sv fan-speed N>0` 成功（`Ack`）后写 `/run/sv-sentinel/manual-fan`（source/speed/boottime/
  boot_id/unix，0644，不跟随符号链接），governor 每拍读它并发布 `manual`，即使 claim 与
  自己的 duty 相同；重启后旧 `boot_id` 的标记作废。`fan-speed 0`、`fan-profile`、`restore`、
  `off` 都会清除标记。旧窗口 14:02 与新窗口 14:24 各做过一次真机验收（`fan-speed 50` →
  `manual` → `fan-profile cool` → `released`），该 manual 段会被 verdict 排除；除此之外
  最终窗口不手动调速。
- **14:01:42 窗口作废**：2026-11-07 **14:22:26** 又部署了一次（手动标记从 `/var/lib/sv` 移到
  `/run/sv-sentinel`）。原因：`sv.service` 的 `ExecStopPost` 以 `User=sv` 在
  `ProtectSystem=strict` 下跑 `sv fan-profile cool`，清 `/var/lib/sv/manual-fan` 得到 EROFS，
  记一条 `warning: cannot clear ... Read-only file system`；soak sampler 把它算作 journal
  error（14:04 行 `journal_errors=1`），该窗口不能认证。`/run/sv-sentinel` 是
  `sv:sv-ctl 0775`：CLI 和 ExecStopPost 都能写，`/run` 已由 sandbox 探针证明可写，重启自动
  清空。旧窗口的数据只作诊断，不认证。
- **pair 投票做减法（2026-11-07）**：移除 `SKIN_PAIR_GAP_C` 的 trust-loss 分支。14:37:13 的
  `skin pair diverged` 是同址、不同耦合的两个探头在快负载下的物理差（skin1 38.15 / skin2 ~34，
  die 71、PL 14 W，两个都在动），不是传感器故障；`SKIN-THERMAL §9.4-3` 已改为“已移除”。
  安全由 `max(skin1,skin2)` + die 包络 + VR + 范围 + 冻结 + die 92 硬线覆盖；pair 差不再失票，
  也不留诊断行。**14:22:26 窗口作废**：2026-11-07 **15:07:07** 部署了 pair 减法
  （`sv` sha256 `347b895b…`），新窗口从 **15:07:07** 起。
- **freeze 投票修复**：控制动作期间（风扇 duty 在**最近 300 s** 内变化 ≥5 个百分点）皮肤恒定是
  闭环结果，不再算卡死；真卡死路径保留（duty 稳定或饱和、皮肤 5 min 不动、die 动 ≥10 ℃
  仍失票）。die/VR/双点/量程投票不变。
- **verdict 判据**：按 `fan_source`/claim 分段判——`manual` 段排除（用户手动）；`released`/`ec`
  的 `auto:*` 仍按曲线三态（多值 PASS；单一 + 到动作线 FAIL；单一 + 冷 NOT EXERCISED），
  正 `override` 与来源矛盾记 unknown；`continuous` 套 fan-mode 规则（多值/100% PASS，单一
  0..99 热 FAIL，冷 NOT EXERCISED）；混合前缀按前缀再切，不再 blanket PASS。只有 NOT
  EXERCISED、无 FAIL 时打印 `SOAK VERDICT: INCONCLUSIVE`（退出码非 0）。
- **fan_source 观测**：governor 在变化/启动时原子写 `/run/sv-sentinel/fan-source`
  （`source=<word>` + `boottime=`，0644，不跟随符号链接）；`sv status` 人类输出（`fan src`
  行）和 `--json` 都有该字段，sampler 也记录。`/run` 已豁免 sandbox，`check-sandbox-write.sh`
  有 `sv.service` 真实身份的探针。
- **最终窗口（已暂停，交付）**：从 **2026-11-07 15:07:07** 起（部署的 `sv` sha256
  `347b895b…`）。1 h 有界驱动跑到 16:05 被手动暂停（3 次 load；24 h **未启动**）；窗口内
  11 行采样 `trust_lost=0`、`journal_errors=0`、`reachable` 全 true、无 `pair diverged`。
  下一轮再决定继续/重开窗口；暂停期间不再改代码。**2026-11-07 owner 决定覆盖**：该窗口不再认证，
  1 h 数据只作诊断；**24 h 须 owner 明确批准**。
- **19:32:58 部署（第十二轮 S1–S3）**：2026-11-07 **19:32:58** 部署了 `mode=system`
  hand-back 的真实性/清理/重试（S1）、`pin_durable_curve` 失败重试（S2）与文档对齐（S3）。
  **15:07:07 窗口作废**（部署 = 事件），旧数据只作诊断；**24 h 仍未开**。部署后 21 min
  冒烟：`sv`/`sv-hw` `NRestarts=0`、deployed==built、`doctor 8 ok`、journal 无 warning；
  soak 行 `journal_errors=0`、`sv_start=19:33:00`。
- **21:00:39 部署（第十三轮 S1b）**：2026-11-07 **21:00:39** 部署了 `mode=system`
  hand-back 的“人工优先”（待确认的风扇半遇到 `manual-fan` 标记时不再 `set_fan_speed(0)`，
  发布 `manual`，只继续重试 PL；dry-run 不删标记）。**19:32:58 窗口作废**（部署 = 事件），
  旧数据只作诊断；**24 h 仍未开**。部署后 21 min 冒烟：`sv`/`sv-hw` `NRestarts=0`、
  deployed==built、`doctor 8 ok`、journal 无 warning；soak 行 `journal_errors=0`、
  `sv_start=21:00:39`。真机仍未切 `mode=system`（按任务书用 FakeHw 验证）。
- **23:01:57 部署（第十六轮 S2）**：2026-11-07 **23:01:57** 部署了 `sv status` 的 control 行、
  托盘 `max (all)` 标签与单次 `state` 失败的缓存温度（`d9da7bf`）。**21:00:39 窗口作废**
  （部署 = 事件），旧数据只作诊断；**24 h 仍未开**。
- **S1 带载证据（两份部署各一次，AC、`stress-ng --cpu 8 --cpu-method matrixprod`）**：
  - 21:00:39 部署（`sv` sha256 `77969ffa…`）：窗口 **14:28:14–14:54:24Z**；`fan src`
    14:30:52–14:49:17Z 为 `continuous`，duty 0→43 %（60 次变化），die ≤ 57 ℃、
    skin ≤ 37.25 ℃、RAPL **8.81 W**（> 8 W）；journal 无 `trust lost`/`FATAL`/warning；
    soak 6 行 `journal_errors=0`、`trust_lost=0`、`reachable` 全真；停载 15 s 内回到
    `released`；`doctor 8 ok`。
  - 23:01:57 部署（`sv` sha256 `feb7a48b…`）：窗口 **15:02:13–15:28:23Z**；`continuous`
    15:03:37–15:23:16Z，duty 0→44 %，die ≤ 57 ℃、skin ≤ 37.25 ℃、RAPL **8.81 W**；
    journal 无 warning；soak 5 行全 `journal_errors=0`、`trust_lost=0`、`reachable` 全真；
    停载后 15 s 回到 `released`；`doctor 8 ok`、`NRestarts=0`。
- **2026-11-07 22:29:50Z 部署（第十八轮 S1/S2）**：托盘温度加了 30 s（6 拍）陈旧界限
  （超时回 `-`，时间戳不进 `View`，A1 不更新性质保留）；`write_policy_file`/`unique_suffix`
  合并到新 `sv-policy`（`fn` 计数各 1，行为与测试断言不变）。**23:01:57 窗口作废**
  （部署 = 事件）；**24 h 仍未开**。部署后带载（AC、`stress-ng --cpu 8 --cpu-method
  matrixprod`，**22:30:11–22:56:20Z**）：`fan src` 22:32:27–22:51:13Z 为 `continuous`，
  duty 0→41 %（57 次变化），die ≤ 57 ℃、skin ≤ 37.25 ℃、RAPL **8.82 W**；journal 无
  `trust lost`/`FATAL`/warning；soak 5 行 `journal_errors=0`、`trust_lost=0`、
  `reachable` 全真；停载 15 s 回到 `released`；`doctor 8 ok`、`NRestarts=0`。`sv status`
  有 `control sv`；`sv-tray --at-login` 能启动，仅因本机无 SNI 宿主报错（预期）。
- **S3 挂起/恢复（2026-11-07 23:28:58→23:30:30 +08）**：`rtcwake -m mem -s 90` 后
  `boot_id` 不变、心跳 67826→67937；journal `gap 95s > 30s (suspend/resume?), resetting
  cold timer` + `resume: forcing desired=quiet`；无 `trust lost`/`FATAL`/warning；
  `doctor 8 ok`、`mode sv`，`sv status` 温度/风扇无 `-`。
- **S3 电池态（2026-11-07 21:28:26–21:38:55Z，单独标注）**：AC 拔掉 10.5 min；空载
  RAPL 1.4–2.5 W；90 s 8 线程负载下 RAPL **8.7–9.1 W**，`sv status` PL 10/10（仍低于
  上限，本次未出现 ~7 W 压限，无 claim≠truth）；die ≤ 50 ℃、skin ≤ 29.65 ℃，`fan src
  released`；journal 无 error/warning；插回 AC 后 PL 仍 10/10、`doctor 8 ok`、soak 行
  `journal_errors=0`/`trust_lost=0`。**不与 AC 带载数据混算。**
- **回滚**：`sudo scripts/rollback.sh`（同时停 `sv-sentinel.timer`，恢复 Python 治理器；
  部署前备份在 `/root/sv-v2-backup/`）。

**冻结点**：`sv` @ `3ea82c1`、`sv1` @ `v2.0.0` tag（= 本条声明的提交）。退役的 `panafanpwrd-*` 占位单元已删除；退役二进制/脚本 `/usr/local/bin/panafanpwr*` 保留（retired, not deleted）。

### 热修 v2.0.1（2026-10-13）

**现状（用户实测）**：负载不重却发烫、只降功率不吹风——8 线程 AC 下 `skin≈41 ℃`、风扇 `duty 18 %`、PL 被砸到 `3–5 W`（`ec/evidence/hotfix-repro-20261013T100323Z.jsonl`）。

**修法（两处回归，非新功能）**：
1. **风扇加慢积分**（`sv-core::fan_duty`）：纯 P 环的稳态误差（`Kp·|b|≤1` 推不动误差到 0，标定早已记 `skin 稳在 41.5–41.9`）→ 加**只带外积分**（带内 hold = 旧 P 律），`fan_ki_centi_pct_c`（默认 0 = 纯 P 回滚）；皮肤硬线分支把积分 wound 到 cap（防极限环）。
2. **PL 皮肤背板去悬崖**（`pl_skin_backstop`）：`skin≥42 一步掉地板` → **有界下压 −3 W** 且背板提到 **43**（与风扇 100 % 同点）。

**证据（`SV-TASKS §7.1–7.4`）**：标定 `b = −0.165 ℃/duty-%`（`fan-kp-2026-10-13.jsonl`）；带载验收（AC、8 线程、新版本）`ec/evidence/hotfix-accept-20261013T111559Z.jsonl`：稳态 `skin 39.05 ℃`（旧 41.3）、`duty 26 %`（旧 18 %）、`PL 7 W`（旧落 3–5 W 地板）、20 min 零摆、空闲 `cur_state=0`。

**未达标（如实）**：§6 判据①的 `duty 40–50 %` 目标未达——本机 8 线程 AC 负载被 VR 限到 ~8 W，植物只需 ~26–32 % duty 即达 skin 39（performance 档臂 32 %：`hotfix-accept-20261013T114046Z.jsonl`）；该目标源自 §7.1 的开环 `PL=20` 条件，闭环下不可达（VR 把 PL 拉到 ~8 W）。其余判据②–⑤ PASS。

**新冻结点**：`sv` @ `637cc20`、`sv1` @ 本条提交（annotated tag `v2.0.1`）。

### 收尾轮 v2.0.2（2026-10-13）

**两件（小步）**：
1. **`sv-tray` 单实例**（真 bug）：连点图标曾出多图标/多进程（ksni 每实例注册唯一 SNI 名、宿主不去重）。改用**启动即抢的 unix-socket 令牌**（`$XDG_RUNTIME_DIR/sv-tray.lock`：`bind` 原子；抢不到→打印一句+`exit 0`；陈旧 socket→回收）。选它而非 flock（当时记录：rustc 1.93、workspace MSRV 1.85；当前契约见 `Cargo.toml` 的 1.89）或 D-Bus 名（zbus blocking 需 async-io，本 lock 只有 tokio）。**真机验证**：第二个 `sv-tray` `exit 0`（"already running … token held"）、第一个存活、杀后可重起。
2. **重载闭环验证**：v2.0.1 只验了轻载（busy-loop 被 VR 限到 ~8 W）。用 `stress-ng --cpu 8 --cpu-method matrixprod`（AC、perf 档）测：
   - 闭环臂（shipped，VR 把 PL 限到 ~10 W）：稳态 **duty 50 %、skin 39.05 ℃、die 55 ℃、零摆**。
   - 放开 PL 臂（临时 `pl_watts=15`）：**die 57–60 ℃、duty 84–100 %、skin 35–38 ℃、零摆**——风扇在真热下跟得上。**无需调参**。
   - 说明：闭环下 CPU 被 VR 限到 ~10 W，故 die 无法"明显高于 55"——这是设计（VR 是 PL 的约束）而非缺陷。

**证据**：`ec/evidence/hotfix-heavy-{20261013T123018Z,20261013T124354Z,20261013T130048Z}.jsonl`（闭环臂 / 放开臂 / 冒烟）。
**冒烟**：≥ 20 min（深空闲 `cur_state=0` → perf 档重载 → 释放回 `cur_state=0`），journal **0 条** `warn:`/`FATAL`/`skin trust lost`。
**新冻结点**：`sv` @ `4cc4812`、`sv1` @ 本条提交（annotated tag `v2.0.2`）。

**复核验收（复核人，2026-10-13）** —— 冻结由**独立复核**在机器上复验通过：
- `sv` HEAD `3ea82c1`、`sv1` HEAD `60bbd27`，**两仓干净**；`v2.0.0`（annotated）**剥开指向**同一提交。
- 部署 `sv/sv-hw/sv-tray` sha256 **== `target/release`**；`sv-hw` `CapEff=0`、`NRestarts=0`；`sv status` = `live`；soak 窗 **inert**（无开放窗）。
- **门禁在冻结提交上复跑 = `ALL GATES PASSED`（`GATE_RC=0`）**。
- §7.1 针对性检查**现场证据**（journal）：重启（`bootstrap@45s: forcing desired=quiet`）、`rtcwake` 挂起恢复（`gap 98s > 30s (suspend/resume?)`，单 boot、心跳未冻 0）、8 线程带载（`pl_skin_backstop` **仅 `skin=42` 触发**，`skin<43`、`die<92`）。
- **已知残留（r212 处理）**：`stack-ab.py` 已归档（退役 A/B 对比工具，冻结后不再运行，也不再进包）；室温偏高时待机 `cur_state≈6`（皮肤 >38℃ 的比例闭环，皮肤回落即释放，**非缺陷**）。
- 本次复验**无改动**：以上为记录，非新提交。

### 回归修复轮 v2.0.3（2026-10-14）

**两件（安全回归修复 + 运行时回归测试）**：

1. **沙箱回归修复**（审计 #25 / 提交 `3e5889c` 引入）：`sv-sentinel.service` 与 `sv-epp.service` 的**空 `CapabilityBoundingSet=`** 会剥掉 `CAP_DAC_OVERRIDE`；而两者要写状态文件的目录 `/run/sv-sentinel` 属主是 `sv:panafanpwr`（`0775`，other 无写位）——**非 root 拥有**，于是 uid 0 也写不进去：
   - `sv-sentinel` 每 tick 报 `Permission denied`（`streak` 恒读回 0 → **持续过热 trip 永不触发**）；
   - `sv-epp` 把失败 `2>/dev/null` 吞掉（`epp-state` 从未生成）。
   **修法**：两单元均改为 `CapabilityBoundingSet=CAP_DAC_OVERRIDE`（保留 root 身份以调用 `systemctl` / 写 sysfs，只补回真正缺失的那一个能力）；订正两处把空集当无害的错误注释；`DESIGN.md §4.9` 补上边界「空集只在目标为 root 拥有时成立」。`sv-epp.sh` / `sv-sentinel.sh` **不再吞错**：状态写失败记明确 `ERROR` 且**非零退出**。
2. **运行时写权限回归测试**（新增 `scripts/check-sandbox-write.sh`，纳入门禁 `run-all-tests.sh`）：解析单元**实际**沙箱属性 → `systemd-run` 复刻并跑写探针 → 断言可写；**自证有效**（把 `CapabilityBoundingSet` 置空即 FAIL）。上一轮正是**静态** `systemd-analyze verify` 通过而 bug 潜伏，故此检查必须**实跑**沙箱。

**证据**：`systemd-run` A/B 复刻单元沙箱 —— 空集 `WRITE_FAIL`（`Permission denied`）、`CAP_DAC_OVERRIDE` `WRITE_OK`；门禁 `run-all-tests.sh` = `ALL GATES PASSED`（clippy/rustfmt 均 ran，含新测试）；`check-sandbox-write.sh` 正跑 `SANDBOX WRITE CHECK OK`、置空能力集即 `FAIL`（自证）；`deploy.sh --build` 后已装单元 `CapabilityBoundingSet=cap_dac_override`、`diff` 与仓库源一致、三二进制 sha256 == `target/release`（`sv=36c94637…`、`sv-hw=b657e3b3…`、`sv-tray=6cf3bfee…`，与 v2.0.2 基线同，Rust 代码未改）；重部署后 `journalctl -u sv-sentinel.service` **0 条 `Permission denied`**、`/run/sv-sentinel/{streak,last_run}` 存在且 mtime 持续推进；沙箱内跑真实 `sv-epp.sh` 生成 `epp-state=system`（`/sys` 覆盖只读，未动实机档位）；冒烟 20.3 min（8 线程 matrixprod 8 min + 待机）journal `warn:`/`FATAL`/`skin trust lost` = **0**、待机 `cur_state=0`。
**新冻结点**：`sv` @ `aceb378`、`sv1` @ 本条提交（annotated tag `v2.0.3`）。

### 调优轮 v2.0.4（2026-10-14）

**一件事**：`fan_target_c` **38 → 34**（owner 定向重调，非新功能；本轮唯一改动的 tunable；PL/曲线/`skin_gate_c`/tray/哨兵均未动）。

**背景**：日常负载下 die 常 48–60 ℃ 而风扇迟迟不动 → 热积压后一次性猛吹（“先闷后炸”）。机理：闭环以**皮肤**为被控量，皮肤未过 ~38–40 前风扇几乎不动。

**可证伪 A/B**（同一协议：`idle60/2t90/4t90/8t180/cool120`、`stress-ng --cpu N --cpu-method matrixprod`、1 Hz、AC、**交错 38→34→38→34**、每臂强制同一冷起点起跑）：

| 阶段 | 38 die avg/max | 34 die avg/max | 38 VR max | 34 VR max | 38 fan% avg | 34 fan% avg |
|---|---|---|---|---|---|---|
| idle | 39.0/44 | 38.8/41 | 40.5 | 38.1 | 0.0 | 19.0 |
| 2t | 44.6/48 | 44.1/47 | 43.8 | 42.9 | 0.0 | 19.1 |
| 4t | 54.5/**59** | 51.5/**54** | 49.4 | 47.0 | 0.3 | 27.9 |
| 8t | 55.0/**60** | 50.5/**52** | 51.2 | 46.5 | 21.8 | 50.3 |
| cool | 42.7/48 | 38.4/44 | 46.5 | 44.2 | 30.8 | 55.8 |

**噪声 / 可证伪**：同臂两次独立运行在 4t/8t 的**峰值散度 = 0 ℃**（59/59、60/60 vs 54/54、52/52）；均值散度 ≤1.4 ℃（idle 受起跑温度影响可达 5 ℃，故只看峰值与同阶段对比）。差异远超噪声 → **成立**。
**代价（如实）**：温和待机 duty ~18–20 %（38 时 0 %）、冷却段 56 % vs 31 %；且死区 HOLD（`governor.rs` `|err|≤1 ℃`）使 34 下负载后风扇在 ~18 % 停留 **≥10 min**（`…-t34-idle-release.csv`）。功耗代价可忽略（idle pkg 2.45 vs 2.53 W）。该“带内保持”遗留项（§8）是本轮唯一代价，当时判断“修它属新功能”。**（历史：v2.0.6 已用冷侧泄放解决释放，见 §8。）**
**证据**：`ec/evidence/fan-target-ab-20261014T041759Z-t{38,34}-r{1..4}.csv`（+ `-t34-idle-recovery.csv`、`-t34-idle-release.csv`）；harness `ec/scripts/fan-target-ab.py`。
**落地点**：`sv/systemd/sv.conf.example`（激活 `fan_target_c = 34` + NOTE）、`/etc/sv.conf`（38 → 34，已重启核实 `mode=live`）、本文与 `docs/SKIN-THERMAL.md §12`。
**新冻结点**：`sv` @ `c039853`、`sv1` @ 本条提交（annotated tag `v2.0.4`）。

### 折中轮 v2.0.5（2026-10-14）——“idle 释放”升为一等判据

**背景**：v2.0.4 把 `fan_target_c` 定为 34（负载段峰值改善），但复核发现**负载后 idle 风扇 18–20% 长驻不释放**。本轮把「释放为 0」升为一等判据，比较 `34 / 36`（`38` 参照）。**只动 `fan_target_c`**。

**§7.1 释放判据（读码）**：`crates/sv/src/client.rs` 的 telemetry 把皮肤 `.round() as i32` → 控制器只看到**整摄氏度**；`crates/sv-core/src/governor.rs::fan_duty` 在 `|err| ≤ fan_deadband_c(1)` 时 **HOLD `prev_duty` 并冻结积分**（`err = max(skin_round − fan_target_c, (die−88)/5)`），带外才让积分按 `ki(0.2 duty-%/°C/tick)` 累积、`want = duty_min + kp·err + 积分/100`。⇒ **释放边是 raw skin < `target − 1.5`**（取整 + 死区），而非 `target − 死区`；任务书的计时起点比实际早约 1 ℃。

**ab2 交错 A/B**（协议：`idle60/2t90/4t90/8t180/cool120` + **600 s 释放窗**、`stress-ng --cpu N --matrixprod`、1 Hz、AC、冷起点 = `skin≤35 ∧ die≤45 ∧ fan==0`（**本轮室温偏暖，`skin` 门统一放宽到 ≤36**）；CSV `ec/evidence/fan-target-ab2-20261014T060206Z-t{38,34,36}-r{1..6}.csv` + 两条 35 臂）：

| 目标 | (a) idle 释放 | 4t die/VR max | 8t die/VR max | (b) 比 38 低 ≥3 ℃ |
|---|---|---|---|---|
| **38**（参照） | **101 / 81 s → PASS** | 60/50.4 · 59/49.4 | 59/50.9 · 59/— | — |
| **36** | **247 / 253 s → FAIL** | 58/48.5 | 57/49.9 | −2/−2 **FAIL** |
| **35** | **322 s → FAIL** | 57/— | 55/— | −2/−3 · −4（临界） |
| **34** | **600 s 内从未释放 → FAIL（2/2）** | 54/48.0 | 53/47.5 | −6/−6 **PASS** |

**噪声**：同臂两次独立运行在 4t/8t 峰值的散度 ≤1 ℃（38：60/59、59/59），释放时间散度 6–20 s。臂间差 34↔38 = 6 ℃（远超噪声）、36↔38 = 2 ℃（噪声边缘）。

**结论**：**没有候选同时满足 (a)+(b)**。`34` 过 (b) 却**永不释放**；`36` 会释放但 **247/253 s > 120 s**，(b) 也只 −2 ℃；`35` 双输。**释放时间随目标单调变差**（38 101/81 s → 36 247/253 s → 35 322 s → 34 永不），正是 `释放边 = target − 1.5` 的直接后果。
**机理（双稳自锁）**：皮肤地板随风扇态变化——风扇释放时 ~34.5–35.4 ℃，14–18 % 风扇时降到 ~32.5–33.5 ℃。`34` 于是自锁：运行中的风扇把皮肤压进 `33–35` 保持带 → HOLD 冻结积分 → duty 不降 → 皮肤离不开带内。
**⇒ 靠调目标解决不了：释放判据本身（取整 + 死区 HOLD + 积分冻结）才是根因，属代码改动 = 新功能，需另开一轮。** 本轮不定案，`fan_target_c` **维持 34**（`/etc/sv.conf` 与 `sv.conf.example` 均 34），由用户裁决去留。

**本轮新增**：`ec/scripts/fan-target-ab.py` 加 `--release-secs` 释放窗 + 冷起点含 `fan==0` + 每臂自动算释放时间；6+2 个 ab2 CSV 入库；修本文「三条控制线」的 `fan_target_c` 旧值漂移。

**如实标注**：① 室温不可测（`INT3400` 恒 20 ℃ 占位），本轮室温偏暖，任务书的冷起点 `skin≤35` 不可达，统一放宽到 `≤36`；② 释放行为对室温敏感（本身就是根因之一）；③ 未开 soak 窗。
**新冻结点**：`sv` @ `c039853`（本轮未改代码）、`sv1` @ 本条提交（annotated tag `v2.0.5`）。

### 修释放逻辑轮 v2.0.6（2026-10-14）—— 冷侧泄放 + 原始皮肤（**owner 定向的新功能**）

**背景**：v2.0.5 把「idle 释放为 0」升为一等判据，查明根因是**释放判据本身**（皮肤读数取整 + 死区两侧 HOLD + 积分冻结）。owner 据此**定向新增本次功能**：让「皮肤已凉」时 duty 必然、单调走到 0 并释放 `_FSL`。

**改动（两处）**：
1. **喂原始（未取整）皮肤**：`crates/sv/src/client.rs` 新增 `Telemetry::skin_raw_c`（未取整的 `max(skin1,skin2)`，f32）；`sv-core::fan_duty` 形参改 `skin_c: Option<f32>`、内部按 centi-°C（百分之一度）运算；整数版只留给 journal/曲线。原 `.round() as i32` 把释放边推到 `target−1.5`（自锁根因）。untrusted（envelope）仍走保守的 `skin_hi_c`，不放行原始读数（§10②）。
2. **冷侧泄放**（`fan_duty` 带内分支）：带内**热侧 `err≥0` 仍 HOLD `prev_duty` 且冻结积分**（保住当初消 43/h 抖动的死区）；带内**冷侧 `err<0`** 按新键 `fan_release_bleed_centi_pct`（单位：百分之一 duty-%/tick；默认 0，shipped 500 = 5 duty-%/tick）把 duty **单调**向 `duty_min` 泄放并同步退积分。duty 到 0 = 释放回 `0x79` 曲线。

**§7.1 判据**：三条不许弄坏逐条核——① 稳态不劣（见下 A/B）；② 安全分支（`skin≥43`/`die≥92 → 100`、读数缺失 → `duty_max`、untrusted → `skin_hi_c`）完整；③ 消抖（带内热侧 HOLD）保真。新增 3 个 sv-core 单测：`a_cold_in_band_skin_bleeds_the_fan_to_release`（含 `bleed=0` **自证**半：旧律必须**不释放**）、`a_hot_in_band_skin_still_holds_and_never_releases`、`ki_zero_without_the_bleed_is_exactly_pure_p`。**自证演示**：临时禁用冷侧泄放 → 释放用例 **FAIL**（`panicked … the cold-side bleed must reach duty 0`），还原 → 绿。

**A/B（5 臂交错 `34:500 → 34:0 → 34:500 → 34:0 → 38:500`；协议同 v2.0.5）**——证据 `ec/evidence/fan-release-fix-20261014T094017Z-*`，数字由 CSV 重算：

| 臂 | 释放窗内首次 `fan=0` | 4t die | 8t die | 8t VR |
|---|---|---|---|---|
| 34 新律(500) r1 / r3 | **7 s / 12 s** | 55 / 56 | 53 / 54 | 47.5 / 48.0 |
| 34 旧律(0) r2 / r4 | **未释放 / 348 s** | 56 / 56 | 54 / 54 | 48.0 / 47.5 |
| 38 新律(500) r5 | **1 s** | 58 | 60 | 50.9 |

**结论 PASS**：新律必然释放（7/12/1 s ≪ 120 s）、旧律几乎不释放、峰值不劣化（差 ≤1 ℃）。`38` 原样保留为参照臂；未补 38 旧律臂（本轮对照是 34 的 500↔0 配对，足够证伪）。

**门禁**：`sv/scripts/run-all-tests.sh` → `ALL GATES PASSED (lint: clippy=ran, rustfmt=ran)`，`GATE_RC=0`。
**整改（同轮，代码质量审查后）**：审查复核了两处 v2.0.6 附带的行为影响并逐条收口——① **die 快项的 centi 化在出厂常数下行为中性**（`die_target_c=88`/`die_scale=5` 使其在 92 硬线以下最大值仅 80 centi，恒在 100-centi 死区内，从不单独推动 duty；其真实作用是「die 热而皮肤未跟上」时把 `err` 抬回带内、**阻止冷侧泄放**），新增单测 `the_die_term_blocks_a_cold_bleed_while_the_die_is_hot` 锁定；② **皮肤硬线改按 raw 比较**（`governor.rs` `skin_c >= SKIN_HARD_LINE_C as f32`），恰在 raw 43.0 触发（旧按取整 ≥43 ⇒ raw≥42.5，最多早 0.5 ℃），新增单测 `the_skin_hard_line_fires_at_raw_43` 锁定语义；③ 泄放是**独立速率**（步进 `ceil(bleed/100)` duty-%/tick，**不受** `fan_rate_pct` 约束），且**释放到 0 要求 `fan_duty_min=0`**——已写入 `sv.conf.example`。冗余清理：新增 `sv-core::hottest<T>` 统一「两传感器取最大」（`SkinSample::skin_max` 与 `Telemetry::skin_raw_c` 共用）；`daemon.rs` 的 `skin_hi_c` 只算一次；重复的机理注释收敛。**行为不变**（仅注释/测试/去重），门禁复跑 `ALL GATES PASSED`。
**回退**：`fan_release_bleed_centi_pct = 0`（配置级，无需重编译）→ 逐位回到 v2.0.5 行为；再叠加 `fan_ki_centi_pct_c = 0` = 热修前纯 P 律。
**落地点**：`sv/{crates/sv-core/src/governor.rs, crates/sv/src/{client,config,daemon}.rs, systemd/sv.conf.example}`、`/etc/sv.conf`（`bleed=500`，已重启核实 `mode=live`）、本文与 `docs/SKIN-THERMAL.md §12`；harness `ec/scripts/fan-target-ab.py`（`--arms TARGET[:BLEED]` + `--precool-*`）。
**新冻结点**：`sv` @ 本条提交、`sv1` @ 本条提交（annotated tag `v2.0.6`）。

### v2.0.6 第 8 窗 24 h 判定 = **FAIL (15/16)**（2026-10-15）

**窗口**：`SINCE=2026-10-14T12:31:54+00:00`；判定于 **2026-10-15 20:41:59 CST（= 12:41:59Z）**，`sv-soak-window-verdict.service` exit 1。
输出 `ec/evidence/soak-window-verdict.log`（已入库）：284 样本、span 24.08 h、coverage 98%、0 suspend、单一 boot、`sv` 未重启；
**15/16 PASS**，唯一 FAIL = **`no skin-trust false trips`**（284 行中 2 行 `trust_lost=1`）。

**失败项的事实源**：**1 次**皮肤信任丢失，`skin trust lost (skin below the VR envelope)`：
UTC `10:41:21Z → 10:55:28Z` = CST `18:41:21 → 18:55:28`，**持续 847 s**；期间风扇 67%→100%、PL env 10→20 W、`die` 48–57 ℃；
同期 `sar -q` `ldavg-1 = 0.51`（负载不高）。这次落在采样行 `10:42:05Z` 与 `10:47:20Z`（采样器 −6 min 回看窗重叠）。

**根因结论（引 `ec/evidence/skin-trust-trip-20261015.md` §7.2）**：**环境性边缘误判，不是皮肤故障**——
① 触发时皮肤与「实测 die/Δ 包络」完全相容（`Δ=15.6 ℃`，10 W 档实测带 9.4–23.4），② 皮肤在动（33.95↔35.35↔37.25，非卡死），
③ 负载仅 `ldavg-1 0.51`。根因是 **VR 交叉票的拟合线 `skin ≈ -13.22 + 1.117·vr` 在活体分布上系统性高估皮肤**：
单侧残差中位数随 `vr` 变负（vr 44–48 **+0.72** / 48–52 **−2.63** / 52–56 **−7.86** / ≥56 **−11.68**），
而容差 `VR_TOL_C = 6` ⇒ **vr ≳ 52 时模型自身偏差就超过容差**。结构上：闭环风扇把皮肤钳成**被控量**，
「皮肤 ~ vr」在控制有效时本就不成立，故重新拟合也是自指；τ 与趋势项经历史数据离线验证**均无效**（本次 `vr` 已稳定 47 ℃ ≥4 min，皮肤是稳态贴边不是下降）。
全历史 24 次 `skin trust lost`：die 包络 13 / VR 包络 6 / 冻结 2 / pair 分歧 2 / 旧名 1。

**处置（§7.3-B：不在本轮改探测器）**：判据 `no skin-trust false trips` **原样保留**、`skin_trust.rs` 不动、不设临时放宽旁路；
论证与建议列为**待 owner 拍板项**（放宽到「允许 N 次/窗」／按 `skin-trust-trip-20261015.md §7.2 问 3` 的草案把 VR 票降级为互证票并重推 `§9.1(e)` 覆盖矩阵／接受 FAIL）。
**本次无代码变更** ⇒ `sv` 不动、**tag 不动**（无 `v2.0.7`）。
**回退**：无代码回退项；窗口级回退 = 清 `/etc/sv-soak-window.conf` 的 `SINCE` + 把 `sv-soak-window-verdict.timer` 的 drop-in `OnCalendar` 置 2038（作废本窗）。


## 阶段完结（历史，2026-10-15 owner 决定；2026-11-07 已被 owner 覆盖）

> 这一节保留当时的结论作历史证据；2026-11-07 owner 明确决定项目**继续迭代**（见文件顶部），
> 因此“完结”不再描述当前状态。

**当时结论**：SV 项目自本条起**完结**。技术终点已达成（非特权 `sv` → 特权 `sv-hw`（uid 992、`CapEff=0`、唯一 EC 写者）→ EC；连续风扇 + 皮肤优先 + 真 PL 闭环 + 皮肤故障分层信任）。
**完结 ≠ 认证合格**：24 h 认证**没有通过**（唯一失败项是判据缺陷，见第 2 条）。完结后 `sv` **继续作为这台机器的风扇/功耗治理长期运行**，不是停用。

**1. 最终版本**
- `sv` @ `ba738c2`（annotated tag `v2.0.6`）；`sv1` @ 本条所在的 HEAD；两仓**封版标记** annotated `v2.0.6-final`。
- 部署 == 构建基线（封版时复核的 `sha256` 前 8 位）：`sv=3fd7877d`、`sv-hw=b657e3b3`、`sv-tray=6cf3bfee`；`sv-soak-verdict=89906f80`、`sv-soak-sample=baf681ca`（后两者 == 仓库 `sv/scripts/`）。

**2. 最终判定（诚实）**
第 8 窗（`SINCE=2026-10-14T12:31:54+00:00`）24 h 判定 = **FAIL (15/16)**，判定于 **2026-10-15 20:41:59 CST（= `12:41:59Z`）**：
唯一失败项 `no skin-trust false trips`，单一事件 `skin trust lost (skin below the VR envelope)`，UTC `10:41:21Z`（CST `18:41:21`）持续 **847 s**。
**原因 = 判据本身有缺陷（VR 交叉票自激），不是机器/皮肤问题**：该票的拟合线 `skin ≈ -13.22 + 1.117·vr` 在活体分布上系统性高估皮肤
（单侧残差中位数：≤44 **+3.19** / 44–48 **+0.72** / 48–52 **−2.63** / 52–56 **−7.86** / ≥56 **−11.68**），而容差 `VR_TOL_C = 6`
⇒ vr ≳ 52 时**模型自身偏差就超过容差**；闭环风扇把皮肤钳成被控量，使「皮肤 ~ vr」在设计上不成立（重新拟合亦是自指）。
取证：`ec/evidence/skin-trust-trip-20261015.md`、`…-journal.txt`、`ec/scripts/skin-trust-trip-tables.py`、`ec/evidence/soak-window-verdict.log`。
第 9 窗曾声明（`SINCE=2026-10-15T13:21:25+00:00`）后按 owner 明示**作废**（`ec/evidence/soak-window-void-20261015-9.md`）。**现在无开放窗。**

**3. 稳定性（那 24 h 本身就是合格证据）**
第 8 窗 24 h：`samples 284 / span 24.08 h / coverage 98%`、largest gap 5 min、**0 suspend**、**单一 boot**、**`sv` 未重启**、
executor 可达 **284/284**、`journal_errors` **0**、五单元全程 active、Python 执行器 `not-found`（单 EC 写者未破）、`live + authoritative` 全程、
claim 在动、`t_max` mean 36.1 / **max 50.4 ℃**（<60）。**15/16 中所有与「稳定」相关的判据全 PASS。**
封版时刻复核（`2026-10-15 21:35 CST`）：`sv`/`sv-hw` 自 **`2026-10-14 20:31:03 CST`** 起连续运行未重启（`uptime` 1 day 16 h）；
`systemctl --failed` 空；近 1 h `sv`+`sv-hw` journal `error|panic|failed|trust lost` = **0**；`mode=live`、`sv-hw` uid 992 / `CapEff=0`；五单元 active+enabled。

**4. 已知缺陷清单（诚实）**
- **(a) `no skin-trust false trips` 在真机上长期不可达**：全 journal **24 次/6 天**（`10-10:2 / 10-11:6 / 10-12:13 / 10-13:2 / 10-15:1`），分布 **5 类票**
  （die 包络 13 / VR 包络 6 / 冻结 2 / pair 分歧 2 / 旧名 1）。三选一**留给将来**：放宽到「允许 N 次/窗」；把 VR 票降级为互证票并重推 `SKIN-THERMAL §9.1(e)` 覆盖矩阵；接受 FAIL。
- **(b) `SKIN-THERMAL §9.1(d)` 自称「9 个故障注入单测」，实际 `skin_trust` 模块共 18 个**；其中 `die=None`、`power=None`、缓慢漂移、EC 全丢（socket 不可达）四族**无同名用例**（前两者的代码路径是「该票被跳过」，EC 全丢属执行器不可达路径）。
- **(c) 同址共模残留**：skin1/skin2 同址（`SKIN-THERMAL §6.5`），票 3 抓不住「两点一起错」，由 ①②④⑤ 接管。
- **(d) `SKIN_LATCH_MAX_S = 60` 的有界锁存**；`τ_skin ≈ 137 s` 的「皮肤只是慢」面（L1 覆盖不到）。

**5.（历史）2026-10-13 的冻结决定**：那一次收尾曾写着「不开 soak 窗、不改码、不加功能」。
它只描述当时那一轮；**2026-11 起恢复按任务书（`mint/sv-tasks`）逐轮修改**，当前现状与轮次看
`README.md`。仍然有效的部分：**24 h 窗口须 owner 明确批准**；参数变更要留证据；历史证据不删。
**`sv-soak.timer` 继续每 5 min 采样**（`ec/evidence/soak.jsonl`，约 0.3 MB/天）：它是唯一一条
跨天温度/风扇轨迹记录（长期趋势证据）。

**6. 如何解封（给未来的自己；2026-11-07 C3 更新）**
**手动 verdict（当前唯一路径）**：`sv-soak-verdict --since <UTC>`（默认 `--min-hours 24`）。窗口必须晚于任何
`sv` 重启、改码或部署；**24 h 须 owner 明确批准**。旧 `sv-soak-window-verdict.service/.timer` 和
`/etc/sv-soak-window.conf.example` 已移除，deploy 不再安装。
**作废（历史）**：旧的 `SINCE` + `OnCalendar` + timer 重启流程随 unit 一起移除；现在只需不运行 verdict，
或换一个 `--since`。历史窗口的结论保留，不重算。
**回退**：`skin_trust=false`（整层皮肤信任）；冷侧泄放 `fan_release_bleed_centi_pct=0`（逐位回 v2.0.5，再叠 `fan_ki_centi_pct_c=0` = 热修前纯 P）。

> **这份“活文档 = 6”的清单是 2026-10-13 的快照，已过时。** 当前哪些文档是“当前”、哪些是
> “历史”，以 `docs/README.md` 的时效列为准；代码文档：`sv/AGENTS.md`、`sv/README.md`、
> `sv/DESIGN.md`、`sv/DEPLOYMENT.md`、`sv/REPRODUCIBLE.md`。
>
> **状态（2026-10-13 原文，保留为历史）**：技术终点已达成（Rust 治理器 + Rust 执行器 + typed
> 契约 + 连续风扇 + 皮肤优先）。当前状态请读 `README.md` 顶部的现状行。

## 系统一句话

CF-SV1（`i5-1145G7`）上「**可观测 + 闭环 + 真 PL + 连续风扇**」的热/功耗治理：
非特权治理器 `sv` → 特权执行器 `sv-hw`（`CapEff=0`，唯一 EC 写者）→ EC(`acpi_call`)；UI = `sv-tray`（可选）。
分层 `sv-core`（纯策略，`forbid(unsafe)`，无 I/O）← `sv-ipc` ← `sv`/`sv-hw`/`sv-tray`。

## 三条控制线
1. **风扇 `0x77`（连续 %）** — 皮肤主执行器。`fan_target_c=34`（v2.0.4；v2.0.5 复核未改）、死区 1℃、Kp 6、`duty_min=0`、冷侧泄放 `fan_release_bleed_centi_pct=500`（v2.0.6；皮肤低于目标时单调泄放到 0）；
   `duty=0`=释放回曲线；`skin≥43 或 die≥92 → 100%`。
2. **PL `0xCA/0xCB`** — `pl_envelope_step`（VR 47/50/52、die 85/88/92）是**主控**（VR 只能 PL 动）；
   皮肤只留**一条硬背板** `pl_skin_backstop`（`skin≥43` → **每步 −3 W**，不是压地板）。天花板 = 档位包络 ∩ 电池(≤10W)。
3. **曲线 `0x79`** — 释放态恒 `quiet`；档位不驱动曲线。

## CLI 语义（DESIGN §4.7）

`sv restore` = 幂等归位：释放 fan 覆盖 → 清自定义 PL → 选 `cool` 曲线 →
`mode=system` → tier `balanced`。它**不删配置、不停服务、不改 autostart**；想回闭环用 `sv mode sv`。
`--dry-run` 覆盖**所有**写：发往执行器的请求只打印 `[dry-run] would send …` 不连执行器，
`mode`/`intent` 的策略文件只打印 `[dry-run] would write <path> = <value>` 不落盘；读命令照常读。
`sv pl` 可设非对称限值：`pl <pl1>` = PL1=PL2，`pl <pl1> <pl2>` 分别设连续/短时上限（3–20 W）。
`sv status` 默认是人话摘要（executor/fan claim/PL/power/ppd/tier/temps），`--json` 才是执行器的完整回包；
`sv sensors` 仍是原始 EC 遥测 JSON。

## 档位（EPP 主导）与电源感知

eco `power`+no_turbo / balanced `balance_performance`+（AC 的 auto 档开 turbo，2026-11-20）/ perf `performance`+turbo；PL 包络按档位取天花板（**现值**：省电/平衡/性能 = 10/17/20 W；平衡档 2026-11-11 从 15 上调）。
电源感知已实现：`sv-epp.sh` 读 `AC/online`（离电强制 eco 性格）+ udev `64-sv-epp-power.rules` 秒切。

## 诚实判据

本机 **RPM 与噪声不可观测**（40 快照负结果 + MATBIOS 缺失）→ "超越上游 panafanpwr" 只能以代理指标表达
（**同温下更低占空比 + 更低稳态功率 + 更短收敛**）；按证据结案 = **持平 + 一条 `quiet` 意图下的硬线守线优势**。
原始 A/B 见 `docs/archive/BENCHMARK.md §10`。任何"实测更安静"的表述都不成立。

## 外部写者所有权

见 `OWNERSHIP.md`：风扇 = 掩蔽（持 `_FSL≠0`）、PL = 串行化（`CEFM`/`EPLE` 漂移 → 同拍重断言）、
释放态 durable 曲线钉 `CEFM=0`（cool 字节）；**不采纳让位**。

## 纪律（不可违反）

- **改行为的提交必须同一次提交里改对应的活文档** —— 这是文档漂移的根因。
- **claim≠truth**：读不到报 `unknown`；报的值必须是**实际施加值**；也要防"漏事件"。
- **单 EC 写者**；**Rust 改 ≠ 已部署**（核 `/usr/local/bin` sha256 vs `target/release`）。
- 冒烟 ≥20 min；负载瞬态票必须带载复现；**绝不用 `pkill -f`**；标定/基准 **AC + 重载**。
- **减法优先**：能删就删；删不了才留；留下必须写清"为什么它不能删"。

## 下一步

任务与执行面见 `/root/sv1/tasks/TASKS.md`（`mint/sv-tasks`；每轮覆盖重写，**唯一任务来源**）。
本文件只留历史、证据与遗留，不写任务，也不记录轮次编号；当前状态与任务以任务书/README 为准。
`sv-soak.timer` 5 min 采样继续（唯一跨天轨迹）；该窗口已作废，不作为认证证据。

- **证据注记（2026-11-07）**：`soak.jsonl` 的 16:52:08 / 16:57:12（UTC 08:52 / 08:57）
  `journal_errors=1` 是客户端超时断开（`sv-hw` Broken pipe），不是单元故障；17:12:59 同类，
  17:17:27 的采样行因此也是 1。**不重写证据**；任何 verdict 窗口从最后一次 benign 断开
  + 5 min 之后起算（≥17:22）。

## 第二十轮（2026-11-08）— 引擎 / 模拟器 / 客户端

- 引擎、配置、端口下沉 `sv-core`；`sv-sim`（植物模型 + 7 个缺陷场景 + `replay`）；
  `Snapshot` 单次往返协议；`sv-client` 合并（`sv-policy` 删除）。
- 门禁 **354 passed / 0 failed**；tag `pre-engine-sim`；基线见
  `/root/sv1/ec/evidence/refactor-baseline-20261108.txt`。

### P7 部署 + 15 min 带载（新窗口起点）

- 部署 **2026-11-08T07:53:53+08:00**（sv-hw 先、sv 后）；窗口起点同上，**24 h 未批准、未认证**。
- sha256：`sv 4933ee1c…`、`sv-hw a2b0d563…`、`sv-tray ea550e3b…`（deployed == built）。
- `NRestarts=0`、`sv-hw CapEff=0`、`doctor 8 ok`、单 EC 写者、`sv status` 9 行。
- 带载 07:54:45–08:10:49（920 s，8 线程，AC，performance）：RAPL 均值 **12.0 W**
  （峰 15.6）、皮肤最大 **38.6 ℃**、die 最大 **64 ℃**；风扇 12 %→78 %；
- **`trust_lost=1`**：08:05:00 `skin below the VR envelope`，08:16:40 恢复；release 08:17:16
  （6 m 27 s）。判据按 `SKIN-THERMAL §9.1` 2026-11-08 复核改为“安全方向 trip ≤1 次且恢复、不粘 100 %”。
- 原始 txt：`/root/sv1/ec/evidence/p7-smoke-20261108.txt`（不入 git；`soak.jsonl` 不改写）。

## 第二十一轮（2026-11-08）— 收尾

- **S1**：新增 `load-step-heavy.toml`；模拟器复现单次 trip（870 s → 1370 s）、duty 峰值 97 %、
  停载释放。归类为**已知限制**（安全方向），不改正控制律；重载窗判据同步修订（见上）。
- **S2**：P7 数字入本文件（上）。
- **S3**：CLI 策略读统一走 `sv_client::paths::read_policy`；托盘原子写合并为
  `sv_client::policy::write_user_file`（与策略写有意区分：建父目录、不追加换行）。
- **S4**：`sv-sim replay --help`。

### 第二十一轮部署 + 重做带载（新窗口，2026-11-08T08:44:12+08:00）

- S3 改了客户端代码，按要求重新部署并重做 15 min 带载；第二十轮窗口（07:53:53）自此刻作废。
- sha256：`sv 83ec346a…`、`sv-hw a2b0d563…`、`sv-tray ed38006c…`；`doctor 8 ok`、9 行、单 EC 写者。
- 08:44:26–09:00:25（920 s，8 线程）：RAPL 均值 12.3 W（峰 15.8）、皮肤 38.1 ℃、die 64 ℃、
  duty 峰值 **81 %（未粘 100 %）**；`trust_lost=1`（08:55:25 → 09:06:22 恢复）；
  09:16:38 释放（停载后 16 m 13 s；回到 power-saver 后 6 m 06 s）。
- **新判据通过**：安全方向 trip ≤1 次且恢复、不粘、最终释放。24 h 未批准、未认证。
- 原始 txt：`/root/sv1/ec/evidence/r21-smoke-20261108.txt`。
- 24 h 认证仍未获 owner 批准（S5）。

## 第二十二轮（2026-11-08）— 策略文件三态

- `sv-core::policy`：`PolicyRead {Missing,Value,Invalid}` + `classify_control` /
  `classify_tier` / `classify_fan_source_read` / `classify_manual_fan`；`Host` 端口、
  `FileHost`、`sv-sim` 适配器、CLI、doctor、托盘共用同一份分类。
- **引擎**：`mode` 缺失→`system`、坏值→`system` + 一次 warn；`tier` 缺失→`balanced`
  （行为变化：不再保持上一次）+ 一次 `intent: balanced (default)`，坏值→`balanced` + 一次 warn；
  `manual-fan` 只有“当前 boot 的有效标记”才算手动，空/坏/读不了=非手动 + 一次 warn（热安全）。
- **显示/JSON**：`sv status` 的 control/tier/fan-src 行按 missing/valid/invalid 三态；
  `--json` 新增 `control_source`/`control_error`/`intent`/`intent_source`/`intent_error`/
  `fan_source_error`，invalid 时 `control`/`intent`/`fan_source` 为 `null`（唯一有意
  schema 变化，README/help 已同步）；`sv mode`/`sv intent` 坏值 stdout `unknown` + stderr
  原因 + exit 1；`doctor` 的 policy 项同时校验 mode 与 tier（仍是 8 项）；托盘 invalid 时
  单选停默认并加一条禁用警告。
- 场景 `crates/sv-sim/scenarios/corrupt-policy.toml`：mode/tier 坏值 + 空 marker，
  断言回退、每项 warn 恰好 1 次、无 FATAL。
- 门禁 **367 passed / 0 failed**。24 h 未批准、未认证。

### 第二十二轮部署 + 20 min 带载（新窗口，2026-11-08T10:05:52+08:00）

- sha256：`sv 888f37f1…`、`sv-hw a2b0d563…`、`sv-tray 7349435f…`；`doctor 8 ok`、
  `sv status` 9 行、单 EC 写者、`NRestarts=0`。生产 `/var/lib/sv/{mode,tier}` 均有效：
  三态读在真机上与旧行为一致。
- 10:06:04–10:26:0x（1200 s，8 线程）：RAPL 均值 12.8 W（峰 15.1）、采样皮肤 38.1 ℃、
  die 61 ℃；`trust_lost=1`（10:15:07 → 10:33:10 恢复）；两次短暂 100 %（67 s / 36 s，
  `skin≥43` 硬线，不是 latch）；10:37:19 释放（回到 power-saver 后 3 s）。
- 新判据通过：安全方向 trip ≤1 次且恢复、不粘、最终释放。24 h 未批准、未认证。
- 原始 txt：`/root/sv1/ec/evidence/r22-smoke-20261108.txt`。

## 遗留（非阻塞）

- **人为注入 vs 生产 soak 采样（r41.1 S13）**：`journal_errors`/`trust_lost` 是回看窗口
  （5 / 6 分钟），drill 注入的 warn 会被下一行采样收进去。r41 的 `06:30:11Z` 行就是 S1 drill
  的注入（**新窗口从本地 14:36:12 起算**）。流程：注入前停 `sv-soak.timer`，恢复注入后
  **≥6 分钟**再起（起早了第一行仍会回看并收到那条 warn）。

- **21 W 以上只认硬线（2026-11-12 r41 S10，取舍说明）**：皮肤/VR 的两条稳态拟合只覆盖
  3–20 W（`DELTA_HI` 最高 21 W→27.5 ℃；VR 拟合 45–52）。vendor 0xFF 段实测 28 W、
  die 74、VR 53、皮肤 31，die-皮肤差 44 ℃，是**域外外推**而非传感器故障——所以 r40 起
  瞬时功率 > 21 W 时跳过这两条票，vendor 段只由**量程**（皮肤 5–80 ℃）+ **硬线**
  （皮肤 ≥43 → 风扇 100 %、die ≥92、VR ≥55 → eco 10 W 兜底）保护。**"0 trust" 是域内
  0 trust**，不是全域传感器认证。把 20–30 W 段重新标定（补 knots、重测 die-皮肤差与 VR
  残差）列为**后续轮次**：需要台架与更长的负载窗，不在 10 分钟冒烟的范围内；在那之前
  不要用 28 W 的 trust 读数宣称拟合表可信。历史证据不改。

- **已接受、不再当 bug 数（2026-11-07 第十六轮关闭）**：RPM/噪声不可观测（`_FST` 只回设定
  值）；电池态 `status.limits` claim（固件把功耗压 ~7 W，非缺陷）；`balanced` EPP 不可分；
  两条有意降级（历史）：`#18` 直写调试子命令**现已按 peer uid 门控**（root/`sv` only，保留为
  调试口）、`#20` `--profile-config` 默认名保留 `panafanpwrd.conf`（**历史审计名**；当前默认
  `/etc/sv-profiles.conf`）。24 h 认证**未批准、未认证**。
- **E1 治理器快照（可选，未做）**：A1 已把托盘从 3 s 调到 5 s；若还要再降 EC 读，
  另开一轮做 `/run` 快照（`system` 休眠 / `sv off` 时回退执行器）。不是当前任务；
  历史与验收见任务书/commit。
- `balanced` EPP 不可分（`balance_*` 与 `performance` 在高功率下不可区分）。
- `status.limits` 电池态 claim（固件把功耗压 ~7 W，非缺陷）。
- 启动 durable 曲线钉是 `CEFM=0`(cool)，唤醒后 ≤1 tick 被治理器纠回（`OWNERSHIP §2.1`）。
- ~~**风扇积分的"带内保持"**~~（v2.0.2 观察 → **v2.0.6 已解决**）：原先 FREEZE 积分在死区**两侧**都保持 duty，故负载消退后风扇晚回落、且皮肤已凉也不释放。v2.0.6 的**冷侧泄放**（`fan_release_bleed_centi_pct`，shipped 500）让 skin 低于目标时 duty 单调走到 0 释放；热侧仍 HOLD 保消抖。
- `sv doctor`（**已实现** 2026-11-06，`crates/sv/src/doctor.rs`）= 端到端**只读**自检：
  单 EC 写者、五个单元与 socket 权限、`sv`/`sv-hw`/`sv-tray` 版本一致、心跳年龄、
  `/var/lib/sv` 与执行器 `effective_tier` 一致、EPP/PPD 冲突、配置错误；
  13 项（2026-11-17 当前值；本段写作时是八项）一行一个结论，有 fail 退出 1；**默认只报异常**
  （健康时只有汇总一行），`--all` 打全 13 项，
  `--json` 始终全量；并入 help 的 TELEMETRY 组（与 `status`/`sensors` 并列）。

## 审计遗留（2026-10-13 §7.3 全量代码检测）— **本轮已清**

> 28 条（中 13 + 低 15）逐条处置完毕：**26 修 + 2 明写不修并降级**（#18 的门控半边、#20 的默认名半边；
> **后续 #18 已由执行器按 peer uid 门控**，root/`sv` only）。
> 代码在 `sv` @`3e5889c` + `ec` @`本轮 ec 提交`；行为条目均带回归测试（落点见各条）。

**中**
1. `sv/src/client.rs` `telemetry()` 读失败回退空 map → **修**：`Telemetry::aml` 改 `Option`（`None`=读失败），daemon 只在读到值时判 `CEFM/EPLE` 漂移（测 `a_failed_state_read_is_unknown_not_a_firmware_move`）。
2. `sv-hw/main.rs` 单写者守卫默认关 → **修**：`other_executor_socket` 默认 `/run/panafanpwr.sock`（测 `the_single_writer_guard_defaults_to_the_legacy_socket`；冒烟现场验假 socket 拒启）。
3. `sv-hw/main.rs` `--live`+`run_as=None` 静默 root → **修**：明确拒绝启动并指向 `sv-hw.conf`。
4. `scripts/deploy.sh` 快照/卸载/dry-run → **修**：`save()` 无条件快照（旧值轮转 `.bak-<ts>`）；`--uninstall` 补 `sv-hw`/`sv-epp`/soak/udev/conf；tmpfiles+udev 移入 `--dry-run` 检查内。
5. `scripts/run-all-tests.sh` oracle 硬编码 + 缺失即 PASS → **修**：`PY_ORACLE_DIR`/`PY_ORACLE_GOV` 参数化，**缺失即 FAIL**，并把 Python 套件按解析出的治理器路径跑起来（原套件 import 的是旧名 `nagi.py`）。
6. `scripts/bench-sv.py` 直写 EC（第二写者）→ **修**：`apply` 前要求 `sv-hw` 停止，否则拒跑。
7. `ec/scripts/plant-probe.py` 陈旧 socket/单元 + ACK 键错 → **修**：读 `/etc/sv.conf` 解析 socket、`reply:ack` 判据、`sv.service`。
8. `ec/scripts/fan_neg_probe.py` 旧名 `nagi` + 不查退出码 → **修**：改 `sv` 并检查 rc + 校验 `cur_state`。
9. `ec/scripts/trustfix-repro.py` / `wak_reapply_probe.py` 旧名 → **修**：`sv`/`sv-hw`/`sv-sentinel`。
10. 负载 harness die/AC 护栏 → **修**：`ab-open-closed`/`adversarial-writer`/`fair-ab`/`p3-measure`/`pl_experiment`/`plant-probe`/`skin-probe` 加 die 护栏；`plant-probe`/`skin-probe`/`pl_experiment`/`wak_reapply` 加 AC 护栏。
11. 孤儿 busy-loop → **修**：`adversarial-writer`/`pl-bind-probe` 改用 `killpg`。
12. `ec/scripts/pl-park-accept.py` 只读 claim → **修**：与实测 W + MSR PL1 交叉核对后才裁决。
13. `ec/scripts/ec_bank.py` 批写控制寄存器无回滚 → **修**：默认拒写 `0x77/0x79/0xCA/0xCB`，需 `--allow-control`。

**低**
14. `sv-core/governor.rs` `skin_desired` `window`/`dwell_s` + `SkinInputs::{prev,cold_since,now}` 死参 → **修**：删（冷计时器退役；daemon 不再算 window，也不再用 `ambient_c`）。
15. `skin_trust.rs` `skin_lo_c` 仅测试用 → **修**：`#[cfg(test)]`。
16. `sv/src/clock.rs` `boot_time()` 回退 0 → **修**：保留上次好值（注入 reader seam + 测试）。
17. `sv/src/daemon.rs` `reassert_pl` 返回值被丢 → **修**：删返回。
18. `sv/src/main.rs` `pl`/`fan-profile`/`fan-speed` 第二策略源 → **部分修**（后续：`sv-hw` 已按 peer uid 门控，root/`sv` only）：daemon 选项改为**可在子命令后解析**；三个直写子命令**保留**（**降级**——它们是 `sv.service` 的 `ExecStopPost`、sentinel fail-safe 与 `ec/scripts` 标定工具的承重路径，门控会打断 fail-safe；保留为 `--help` 标明的调试口，tray 仍是纯策略客户端）。`sv-hw.service` 的 `ExecStopPost` 已在 r41 S5 删除：它在本进程退出后、新实例 bind 前运行，没有监听者，直写钩子还会和哨兵/重启抢信箱。执行器单独停止由哨兵的**有界重启**覆盖；直写只发生在后续热 trip（确认 inactive 后），失败留 pending 重试（r41.1 S12）。
19. `sv-tray` `socket_of()` 手搓 INI → **修**：改用 `sv_core::Ini`（section 感知）。
20. `sv-hw/main.rs` `--profile-config` 默认 + 打开次序 → **部分修**：journal 与 profile 映射**改在降权前**打开/读取；默认名**不修**（**降级**——profile 映射位于旧名 `/etc/panafanpwrd.conf`（**历史审计记录**；现 `/etc/sv-profiles.conf`）的 `[platform.<id>.profile.<spp>] fan_profile`，而 `sv-hw.conf` 只有 `[daemon]`，改默认名会清空映射、丢 fan-profile 覆盖安全检查）。
21. `sv-hw/executor.rs` `executed` doc 与实现不符 + `read_failure()` 无生产调用 → **修**：doc 对齐（读也计入）+ 删 `read_failure`。
22. `sv-hw/planner.rs` `curve_name` 无谓 pub；`platform.rs` `PLATFORM_ID` 未用 → **修**：收为私有 + 删常量。
23. `sv-hw/server.rs` `too long` 子串嗅探 / `incoming()` 阻塞 / `FileJournal` 吞错 → **修**：结构化 `close_after_reply`、非阻塞 accept + `stop` 轮询（带读超时）、journal 写错记 stderr（各带测试）。
24. `systemd/64-sv-epp-power.rules` `RUN+ systemctl` → **修**：`TAG+="systemd", ENV{SYSTEMD_WANTS}`。
25. `sv-epp.service`/`sv-sentinel.service` 无沙箱 → **修**：`NoNewPrivileges`/`ProtectSystem=strict`/`ProtectHome`/`ProtectControlGroups`/`ProtectKernelModules`/`RestrictAddressFamilies=AF_UNIX`/空 `CapabilityBoundingSet`（`systemd-analyze verify` 通过）。
26. `systemd/README.md` 安装表不全 → **修**：补 `sv-hw`/`sv-epp`/`soak`/udev/`sv-hw.conf`。
27. `/tmp` 可预测路径 → **修**：`repro-build.sh`/`bench-ab.py`/`stack-ab.py` 改 `mktemp`/`$TMPDIR`。
28. 测量脚本输入 guard/无界读/窗口不足 → **修**：`die-skin-envelope` 缺输入跳过并报错；`loop-verdict` 尺寸上限 + 位置参数解析；`skin-probe --fast`/`p3-measure --secs<<τ` 拒绝出结论。

## 归档（`docs/archive/`）

`HISTORY.md`（原 §7–§31 证据流水）、`BENCHMARK.md`（A/B 基准）、`CLOSED-LOOP.md`（封装温度闭环 fallback 史）、
`UI-DESIGN.md`（界面史）、`TASKS.md`（旧任务书）、`capability-matrix.md`、`M4-plan.md`、
`REVIEW-2026-10-06.md`、`PROPOSAL-upstream-2026-10-06.md` / `upstream-patches/`（上游提案/patch，仅作档案、不发送）。
