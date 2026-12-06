# SV 词汇表（当前）

> 2026-11-07 第八轮 C1 新增；2026-12-06 r220 复核（内容无需改动）。代码位置按当前 HEAD 写；与代码冲突时以代码为准。
> 目的只有一个：把“看起来一样、其实不是一个东西”的词分开，避免 help / 文档 / 托盘各说一套。

## 1. 三个轴

### 1.1 两个 `Mode`：控制模式 vs 执行器模式

| 词 | 取值 | 在哪 | 是什么 |
|---|---|---|---|
| **控制模式** `ControlMode` | `system` / `sv` | `sv_core::ControlMode`；文件 `/var/lib/sv/mode`；CLI `sv mode` | 谁拥有风扇/PL/EPP。`system` = 风扇/PL/EPP 交还固件/PPD，**睿频仍由 sv 管**（`no_turbo` 跟随 `sv turbo`/guard）；`sv` = 闭环。 |
| **执行器模式** | `live` / `shadow` | 执行器状态词（`sv status` 第一行 `executor live`）；`--json` 的 `mode` | 执行器是否真的写 EC。`shadow` = 只决策不写（调试/对拍）。 |

- **别混**：`sv status` 的第一行现在叫 `executor ...`；`mode` 只留给控制模式。
- `sv mode` 只认精确的 `system|sv`；`sys`/`s`/`off` 都是用法错误（故意的安全开关，不做模糊匹配）。

### 1.2 一个档位四个名字

| 名字 | 在哪 | 是什么 |
|---|---|---|
| `Spp` | `sv_core::Spp`（`model` 模块） | 代码里的枚举：`Performance` / `Balanced` / `PowerSaver`。 |
| `intent` | CLI `sv intent`；文件 `/var/lib/sv/tier` | 用户的选择，治理器每拍读：`auto`（默认，按 AC 负载切换）或钉死三档之一。 |
| `tier` | `sv status` 的 `tier` 行；`--json` 的 `effective_tier` | 生效档位（电池上折叠成 `power-saver`）；与用户选择不同时 status 会括号注明。 |
| `auto` | `sv intent auto`；`auto-tier` 文件 | 策略层，不是第四档：入口**全核忙（`busy_cores==ncpu`）持续 10 s**、出口**任一核空 60 s**（r154；平均忙闲/功率只作显示与 PL 封顶；升档驻留 5 s、降档驻留 60 s）；电池/`mode=system`/传感器失联/无 cores 读数时保持当前档。`turbo=auto` 时由有效档决定：省电关，均衡/性能在 AC 开（2026-11-20），自动档在电池一律关；手动档 2-4 在电池可选开/关（r186，温度护栏仍生效，EPP 仍 `power`）；真 AC 跳变时（r187，仅手动档）写默认值：AC→电池 `tier=power-saver`/`turbo=off`，电池→AC `tier=balanced`/`turbo=on`，跳变后仍可手动改。 |
| 档位 | 托盘菜单标签 | 同一个轴的中文界面名。 |

- **别混**：`intent` 是“我想要”，`tier`/`effective_tier` 是“实际生效”；两者在电池上可以不同。
- `auto_busy`/`auto_load` 是 auto 记录里的**显示值**：显示值变化时按 10 s 去抖刷新（`publish_state.rs::publish_auto`）；无变化的记录仍由 60 s 兜底刷新（`sv policy --kv` 的 `auto_age` 是记录年龄）。`auto_cores`（忙核数/总核数）只保留在 `--json` 与 `sv policy --kv` 中作诊断，不再出现在人类可读的 `sv status`/`sv overview`/托盘详情里（r184 S2）。档位判定不看这些显示值（r154 起只看 `busy_cores==ncpu`）。

### 1.3 三个风扇来源

| 名字 | 在哪 | 是什么 |
|---|---|---|
| `Observed` | `sv_core::model::Observed` | 执行器的 **claim**：`auto:<curve>` / `override:<n>`。0x79 只写不可读，所以它永远不是 EC 回读。 |
| `FanSource` | `crates/sv-core/src/skin_trust.rs` | 治理器发布的来源：`continuous` / `manual` / `released` / `ec`（`/run/sv-sentinel/fan-source`）。 |
| `fan` / `fan_source` | `sv status` / `--json` | `fan` 是执行器 claim；`fan_source` 是治理器对“谁在驱动风扇”的分类。 |

- `manual` 由 `sv fan-speed N>0` 写的标记 `/run/sv-sentinel/manual-fan` 确认；即使 claim 与治理器自己的 duty 相同，也判 `manual`。
- `released` + 正的 `override:<n>` 不是矛盾数据，而是 **pending/failed release**：治理器认为
  `_FSL` 已释放，执行器的 claim 仍显示有人持有（`sv mode system` 的 hand-back 还没成功）。
  `sv-soak-verdict` 把这种段记 `unknown`（不判 idle、也不判 manual）；看到 `released` 段先看 claim 前缀。
- **别混**：`fan`（claim）回答“执行器最后说了什么”；`fan_source` 回答“治理器认为谁在驱动”。

## 2. 四个“关”

| 命令 | 关掉什么 | 进程/下次开机 |
|---|---|---|
| `sv off` | 治理器 + 执行器（本次开机） | 进程停；autostart 不变，下次开机照常 |
| `sv mode system` | 只让治理器休眠，交还风扇/PL/EPP | 治理器进程仍在；下次开机仍按 autostart |
| `sv autostart off` | 下次开机不启动六个系统单元 | 本次不动；下次开机才生效 |
| `systemctl stop ...` | 单个 unit 的底层停止 | 与 `sv off` 类似，但一次只停一个 unit，顺序要自己保证 |

- 日常归位用 `sv off`；只想交还硬件、保留治理器用 `sv mode system`；不想下次开机再起来用 `sv autostart off`。

## 3. 两个 autostart

| 命令 | 管什么 |
|---|---|
| `sv autostart on|off|status` | 六个**系统单元**（`sv-hw`、`sv`、哨兵、`sv-epp.timer`、`sv-epp.path`、soak timer），整组切换。 |
| `sv-tray autostart on|off|status` | 当前桌面用户的 **systemd user unit**（`$XDG_CONFIG_HOME/systemd/user/sv-tray.service` + `default.target.wants`），只管托盘图标。**不是** XDG 登录项：KDE 的“自动启动”GUI 只扫描 `~/.config/autostart`，不会删它；关闭的唯一入口是 `[T]`/`sv-tray autostart off`。 |

- 两者互不代管：`sv autostart off` 不会删托盘的 user unit，`sv-tray autostart off` 也不会停系统单元。

## 4. 两套客户端（C2 决定）

- 托盘和 CLI 共用执行器协议（`/run/sv/control.sock` 的 `status`/`state`）和策略文件（`/var/lib/sv/{tier,mode}`）。托盘**不依赖 `sv` crate**（不起子进程），但它和 CLI 一样走 `sv-client` 的 typed 客户端（`sv-tray/src/main.rs` 的 import 就是证据）；裸 JSON 解析是历史做法。
- **现行做法**：共享 `sv-client` 的 typed 客户端，托盘不 shell out `sv status --json`（避免多一个子进程/错误路径）。
- E1 已落地：托盘/CLI 读取的是 `sv-client` 的 `Snapshot`（`status` + 一次 lean `state`），
  两边共用同一套 typed 客户端；不再有“等 A 的实测”这回事。

## 5. 配置面（别当重复删）

- `/etc/sv.conf`（治理器）、`/etc/sv-hw.conf`（执行器）、`/etc/sv-profiles.conf`（三档安全映射）。
- `RETIRED_KEYS` 7 个：兼容旧配置，只警告、不静默删。
- 功率行的括号（如 `3–17 W 本档可设`）是**可设上限范围**，不是当前功耗：空闲机器可以
  读 1.6 W，超出这个范围的值 `sv pl` 会拒绝；vendor 0xFF / 已释放（`pl_mode=none`）时
  不显示括号，由 `上限` 行说明当前 regime。
- `sv-epp.path` + `sv-epp.timer` 是“事件 + 后备”，不是重复；TASKS r143 起 timer 是
  **5 min** 后备，主路径是治理器每 5 s 自己比对 `no_turbo`/EPP 后发布的 `lever`/
  `lever-dirty` 事件（外部写者的 5 s 纠正承诺不变）。
- `/etc/sv-soak-window.conf` 与 `sv-soak-window-verdict.*` 属于旧 24 h 流程，已移除；verdict 改为手动 `sv-soak-verdict --since`。

## 6. 平台（platform）

- **支持范围只有 `CFSV1*`**。AML 路径、命令字节、寄存器、温度表和动作顺序是 CF-SV1 常量，
  不是配置项；`[platform.<id>.profile.*]` 只选 `fan_profile` 名字，导入配置不能新增机型。
  详见 `docs/PLATFORMS.md`。
- **唯一判定**：`sv_core::platform::SUPPORTED_PREFIX` + `platform_support()`。`sv-hw`、治理器、
  `sv-epp.sh`、CLI、托盘都调用它；不要另写一份前缀比较。
- **平台记录**：`/run/sv-platform/platform`（0644，`id/supported/forced/boot_id/pid`），由
  `sv-hw` 在 DMI 判定后、降权前写。旧 boot 的记录无效；缺失时回退本地 DMI；仍未知则
  **fail-closed**（按不支持，零写入）。
- **dormant-serving**：不支持且未 `--force-platform` 时，治理器仍服务 `status`、仍写
  heartbeat，但不请求 EC、不发布 lever、不写 lever-dirty、不写策略文件，原因只记一次。
- **forced**：`--force-platform` 只用于演练；寄存器含义仍是 CF-SV1，UI 常驻 “forced platform”
  提示。`platform_id_override` 只选档名，不放宽门槛。
