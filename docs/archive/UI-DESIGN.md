# SV Power Utility 界面层设计 — 托盘 GUI + agent 友好 CLI

> 状态：**草案 / 历史**（2026-10-08 建立）。作者：AI 助手（OpenCode）＋ 用户裁定。
> **时效横幅（r199 C8）**：本文多数接口（`--format`、`sv capabilities`、`sv waybar`、
> `wait-for`、`power-mode`、`pl-target`、退出码 5）从未落地，当前 `sv help --all` 没有；
> **只有 §6.4 的 degraded-path 语义仍适用**。现行命令以 `README.md` 与 `sv help` 为准，
> 幽灵命令已留在历史表，不再当设计入口。
> 范围：sv 的**用户界面层**（桌面托盘、独立窗口、CLI、以及给桌面组件/agent 的集成面）。
> 非范围：热控制律、EC 逆向、执行层（见 `ROADMAP.md`、`CLOSED-LOOP.md`、`sv-spec.md`）。
> 命名：**已拍板（2026-10-09，用户）= `sv`**（项目全称 **SV Power Utility**）。
> 技术栈：**已拍板（2026-10-09，用户）= Rust**（含面板；**Python/GTK 不采用**）。
> 命名：本文件正文的接口名已按 2026-10-09 的裁定统一为 `sv*`（见 §13）。

---

## 0. 摘要

给 sv 加一层**用户界面**：一个能挂在托盘、点开就是小控制面板的跨桌面应用，外加一个**面向 agent 的 CLI**。
两条硬约束贯穿全文：

1. **界面层是薄客户端**——只经现有 socket / CLI / D-Bus 说话，**绝不自己碰 EC**（否则破坏"单写者"前提，见 `DESIGN §1.2-7`）。
2. **托盘不是唯一入口**——Linux 的托盘宿主因环境而异（见 §3.1），所以界面层必须有"**没有托盘也能用**"的降级路径，而 **CLI 是通用底座**。

---

## 1. 目标 / 非目标

### 1.1 目标

| # | 目标 | 判据 |
|---|---|---|
| G1 | **可检阅**：一眼看到温度、曲线、模式、电源档、"谁在控制" | 打开即见，无需终端 |
| G2 | **可使用**：切曲线、手动转速、换电源档、设/清功耗上限 | 点按即生效，且与 CLI 等价 |
| G3 | **跨桌面**：KDE / GNOME / XFCE / Cinnamon / Deepin / COSMIC / niri / Hyprland / 无 bar | 见 §7 矩阵，逐项实测 |
| G4 | **agent 可调度**：所有功能都能被脚本/AI 非交互驱动 | `--format json` + 退出码 + `capabilities` + `wait-for` |
| G5 | **零特权**：界面层不需要 root | 以桌面用户运行，socket 组即可 |
| G6 | **零 EC 访问**：界面层不直接读写 EC | 静态检查 + 运行时断言（不出现 `/proc/acpi/call`） |

### 1.2 非目标

- ❌ 不做内核/`acpi_call` 替换（用户已裁定）。
- ❌ 不在界面层实现任何热策略（策略在治理器；界面只转发）。
- ❌ 不做 Flatpak/Snap（够不到系统 socket 与 `acpi_call`，见 §10）。
- ❌ 不把界面层做成"第二个守护进程"——它无常驻状态，重启即重建。

---

## 2. 背景与约束

- 现有 CLI `sv` 已覆盖全部功能，且 `sv sensors` 已输出 JSON；`sv status` 走 socket。
- socket：`/run/sv/control.sock`，权限 `srw-rw---- root:panafanpwr`；**桌面用户加入 `panafanpwr` 组即可访问**（本机 kubuntu 已在组内，实测）。
- `sv` CLI：`0755 root:root`，所有用户可执行。
- 强类型协议在 `sv-ipc::typed`（`Request`/`Reply`/`Push`）——**界面层复用它，不另立协议**。
- 事件流（债务 **D4**）**尚未落地**——`Push` 随 7.0 清理删除，事件驱动正好由本设计驱动其（重新）引入（见 §6）。

---

## 3. 调研结论（2026-10）

### 3.1 托盘支持矩阵（协议统一，宿主不统一）

标准协议：**StatusNotifierItem（SNI，别名 AppIndicator / KStatusNotifierItem）**。

| 环境 | 托盘宿主 | 状态 |
|---|---|---|
| KDE Plasma | 原生 SNI | ✅ 最稳 |
| XFCE / Cinnamon / MATE | 面板插件 | ✅ |
| GNOME | **需 AppIndicator 扩展**（上游不内置；Ubuntu 默认带，Fedora 不带） | ⚠️ 大版本升级常坏 |
| COSMIC | 原生 `cosmic-applet-status-area`；第三方独立托盘（COSMIC Utils / Status Hub）；**COSMIC 本身是 Rust/libcosmic** | ◐ 有已知 bug |
| Deepin DDE | Dock + 托盘（系统级 + 程序级） | ◐ 一般支持 SNI |
| niri / Hyprland / Sway | **无内置托盘** → 靠用户的 bar：**Waybar**（tray 模块）、**Quickshell**（`SystemTray`）、AGS | ⚠️ 依赖 bar，且 Waybar/Quickshell 托盘有"过一会消失"的 bug |
| 裸 WM（i3 等，无 bar） | 无宿主 | ❌ 托盘不显示 |

**结论**：只做 SNI 托盘覆盖不到"无 bar 的 tiling WM"。必须配**独立窗口**与 **CLI**。

### 3.2 Rust 技术选型

| 需求 | 选择 | 理由 |
|---|---|---|
| 托盘 | **`ksni`**（纯 Rust SNI），或 `tray-icon`（`ksni` 后端，有官方 egui 示例） | 无 C 依赖；`tray-icon` 更省事但引入 tauri 系 |
| 窗口 | **`egui`/`eframe`**（首选）或 `slint` | 轻、单二进制、Wayland 原生、构建快；slint 更"原生"但控件少 |
| 集成 | **`zbus`**（可选 D-Bus 面） | 桌面组件原生查询 + 信号（事件驱动） |
| 协议 | **复用 `sv-ipc::typed`** | 不重造；界面与守护说同一种话 |

- 备选：`iced`（更"未来"但文档糙）、`gpui`（Zed 专用，不通用）、`tauri`（WebKit 重，排除）。
- 组合：**`ksni`（托盘线程）＋ `egui`（窗口主线程）** 解耦，互不阻塞；或 `tray-icon`＋`egui`（官方示例）。

> **已拍板（2026-10-09，用户）：技术栈 = Rust**（含面板）。落地约束与补齐清单见 **§6.4**。

### 3.3 先例（差异化定位）

| 先例 | 是什么 | 与本项目的关系 |
|---|---|---|
| **TLPUI** | TLP 的 GTK/Python 配置 GUI | 配置**静态** OS 参数；不控 EC、无温度闭环。**且 TLP 已被 Ubuntu 弃推（改推 PPD/tuned）** |
| **Coolero** | 通用风扇/水泵控制 GUI | 面向桌面水冷；不做笔记本 EC 曲线 + 功耗上限 |
| **TLP 1.9 `tlp-pd`** | TLP 的 PPD 后端 | 说明"GUI 友好"是趋势 |

**sv 的差异点**：**唯一面向 Panasonic SV1、在 EC 层做"风扇曲线 + 功耗上限 + 温度闭环"的界面**。

### 3.4 CLI / MCP / D-Bus 风向（2026）

- **CLI 优于 MCP 做底座**：MCP 会把整个 schema 灌进 agent 上下文；CLI 可管道、可组合、成本低。业界共识：**CLI 做通用底座，MCP 做薄适配**（"MCP was a mistake, bash is better" 的争论即源于此）。
- **agent 友好 CLI 的共识清单**：结构化 JSON、真退出码、机器可读错误、自描述（`capabilities`）、非交互、幂等、**终态等待（wait-for）**、TTY 检测。
- **D-Bus（zbus）**：桌面组件（Waybar/GNOME 扩展/KDE widget/脚本）原生集成的最佳面，且**信号 = 事件驱动**（免轮询）。

---

## 4. 设计原则

1. **薄客户端**：界面层零策略、零 EC、零特权。
2. **CLI 是底座**：GUI 只是 CLI/socket 的一个客户端；能力先有 CLI，再有 GUI。
3. **分层降级**：托盘 → 无托盘则窗口 → 无窗口则 CLI → 无 CLI 则只读 sysfs。
4. **事件优先，轮询兜底**：优先信号/推送，退化为带退避的轮询。
5. **一眼可见"谁在控制"**：自动（治理器）vs 手动（用户）必须显式。
6. **单二进制、无重依赖**：启动快、RSS 小、无 WebKit/GTK。
7. **不新增第二个写者**：所有写路径经既有 socket/CLI。

---

## 5. 架构

```
┌────────────────────────── 界面层（本设计） ──────────────────────────┐
│  sv-tray（SNI 托盘 + egui 窗口）   sv CLI（人/脚本/agent）          │
│        │                                   │                        │
│        ├── D-Bus: org.sv.Control ◀────────┤（可选，事件驱动）          │
│        └── typed socket / sv-ipc ─────────┘                          │
└───────────────────────────────┬──────────────────────────────────────┘
                                ▼
                 sv（治理器，非特权） ── socket ──▶ sv-hw（执行器，EC）
                                ▲
                                └── 只读遥测（EC50/AML/PPD）
```

**集成面（三档）**：
- **S1 CLI**（必需）：人、脚本、agent、无 GUI 环境。
- **S2 集成面**（推荐）：D-Bus `org.sv.Control`（桌面组件 + 信号）＋ **Waybar JSON 模式**（tiling bar）。
- **S3 GUI**（可选）：`sv-tray`（托盘 + 窗口）。

---

## 6. 组件规格

### 6.1 CLI（`sv`）— agent 友好

**全局**：`--format {human,json}`（TTY→human，管道→json，可强制）、`--quiet`、`--yes`、`--socket PATH`、`--timeout SECS`。

**命令**（在现有基础上补齐）：

| 命令 | 作用 | 幂等 |
|---|---|---|
| `sv status` | 模式/权威/电源档/曲线/声明 | ✓ |
| `sv sensors` | 5 路 EC 温度 + AML + PPD | ✓ |
| `sv capabilities` | **自描述**：命令、字段、取值域、退出码（机器可读） | ✓ |
| `sv fan-profile {quiet\|cool}` | 切曲线 | ✓ |
| `sv fan-speed {auto\|0-100}` | 转速覆盖/释放 | ✓ |
| `sv power-mode {perf\|eco}` | 系统功率档 | ✓ |
| `sv pl {3-20\|--reset}` | 自定义功耗上限 | ✓ |
| `sv pl-target {C\|off}` | 闭环目标温度 | ✓ |
| `sv wait-for <cond>` | **终态等待**（如 `temp-below:45`、`curve:quiet`），带超时 | ✓ |
| `sv waybar` | Waybar JSON：`{"text","tooltip","class"}` | ✓ |

**退出码**（稳定契约）：`0` 成功 · `1` 一般失败 · `2` 用法错误 · `3` 守护不可达/协议错 · `4` 被守卫拒绝 · `5` 超时。

**输出契约**：所有 `--format json` 命令返回统一信封
`{"ok":bool,"command":str,"value":{...},"error":{code,message}?}`，schema 由 `capabilities` 声明。

**错误**：机器可读（`error.code` 枚举），不靠字符串匹配。

### 6.2 D-Bus 接口（推荐，事件驱动 + 桌面集成）

- 总线：**session bus**（用户级，无特权）。
- 名称/对象/接口：`org.sv.Control` / `/org/sv/Control` / `org.sv.Control`。
- **属性**（只读）：`Mode`、`Authoritative`、`Profile`、`Curve`、`FanClaim`、`PowerLimit`、`PowerLimitTarget`、`Temperatures`(`a{sv}`)。
- **方法**：`SetFanProfile(s)`、`SetFanSpeed(y)`、`ReleaseFanSpeed()`、`SetPowerMode(s)`、`SetPowerLimit(y)`、`ResetPowerLimit()`。
- **信号**：`Changed()`、`TemperaturesChanged(a{sv})`。
- 由 **CLI/一个小 broker** 提供（复用 socket），**不是新守护进程**；可用 `sv --dbus` 在用户会话内启动（systemd user unit）。

> 作用：桌面组件原生查询；**信号取代轮询**；同时**推动 D4（事件流）落地**。

### 6.3 Waybar 集成（tiling 用户的最低成本入口）

`sv waybar` 输出 Waybar 自定义模块期望的 JSON：

```json
{"text":"🌡 42°C","tooltip":"sv: cool · power-saver · auto\nmem 42 / vr 45 …","class":"cool"}
```

Waybar 配置（示例）：
```json
"custom/sv": { "exec": "sv waybar", "interval": 5, "return-type": "json", "on-click": "sv-tray" }
```

> 无需托盘宿主，tiling WM 用户也能在 bar 上看到状态、点开面板。

### 6.4 托盘菜单（`sv-tray`）—— **菜单即 UI（Rust，2026-10-09 拍板 + 收窄）**

> **技术决定（用户 2026-10-09）：技术栈用 Rust。**
> 开发侧曾因"离线 registry 无 GUI crate、系统无 GUI 开发库"把面板做成 **Python + GTK3**（零新依赖）。
> 用户拍板改为 **Rust**——该约束是**缓存/依赖限制，不是根本限制**：cargo 源是 `rsproxy.cn`（**实测有网**），
> 缺的只是 crate 缓存与 `-dev` 系统库。落地需**一次性补齐**（见下），此后仍可 `--offline --locked` 复现。
>
> **补齐清单（一次性）**：
> - 取 GUI crate（二选一）：**`slint`**（软件渲染，避免 GL 依赖）或 **`egui`/`eframe`**；
> - 装系统开发库（二选一）：Wayland（`libwayland-dev libxkbcommon-dev`）或 X11（`libx11-dev`）；
>   选 GL 后端再加 `libgl1-mesa-dev`；
> - 更新 `Cargo.lock` 并 **vendor** 新依赖，恢复"离线可复现"。
>
> **2026-10-09 收窄裁定（用户）**：**UI = `ksni` 托盘菜单**——纯 Rust、无窗口、**零新依赖**、单二进制、无 GTK、无 Python，
> 能力已够（温度与档位作为动态菜单项，动作即菜单项，见 TASKS T7）。**“实时窗口”不是硬需求**。
> 只有当“必须实时窗口”被证明时才走上面的补齐清单，且**只用 `slint` + 软件渲染**（约 30 MB）；**不要 `egui`**（65–135 MB，违反 §9）。
>
> 托盘**只经 socket 说话**，绝不碰 `/proc/acpi/call`（§0 硬约束 1）。

- **托盘菜单（= 全部 UI）**：`ksni`（SNI），后台线程。**纯策略客户端**：它**只读**执行器的
  status/state 用于显示，**唯一的写**是治理器的意图文件——绝不向执行器发命令，所以不会变成第二个策略源
  （硬件动作——释放风扇/手动转速——已移出：没有“手动态”入口时它只会误导，见评审）。
  菜单 = 状态摘要（谁在控制、模式、电源档、实测温度、PL 上限）+ **三个档位预设**（写意图，不碰硬件，见 §6.6 / TASKS T3）+ 退出。
- **无常驻隐藏态（2026-11-07 用户拍板）**：隐藏 = 记住 `hidden=1` **并退出**，不是“注销图标但继续常驻”；
  托盘进程只在图标显示时运行。菜单因此只有 **Quit tray**，没有 “Hide icon”。登录自启默认关
  （`sv-tray autostart off`），应用菜单入口保留、按需打开；`--at-login` 读到 hidden 就直接退出。
- **不再有单独面板二进制**：删掉 Python 面板与 `sv-panel.desktop`；窗口方案仅在“被证明需要”时按上面的补齐清单加（slint 软件渲染）。
- **降级**：无托盘宿主时菜单不可用，用 **CLI**（`sv status` / `sv intent`）——没有可拉起的窗口。
- **托盘 = 可选（用户 2026-10-09 裁定）**：**不默认自启**。默认入口 = CLI；
  想要托盘的自己开（运行 `sv-tray` 或启用自启条目）。理由：**不是每个人都要常驻托盘**。
- **数据**：优先 D-Bus 信号；否则 socket 轮询（2–5 s，空闲退避）。
- **确认**：改动热行为（功耗上限）给轻确认或撤销入口。

### 6.5 MCP 适配（可选，薄）

- 一个**薄** MCP server，工具即 CLI 子命令的映射（`sv_status`、`sv_set_curve` …）。
- 立场：**CLI 是底座，MCP 是适配**（§3.4）；不把 schema 灌爆 agent 上下文。
- 优先级最低，可与 Phase 4 一起。

### 6.6 三档命名：对齐松下官方（2026-10-09，用户裁定）

**当前三档用的是 PPD 的名字**（`power-saver` / `balanced` / `performance`）✗ —— 用户裁定**改为与松下官方一致** ✓。

松下官方命名（来源：Let's Note 2025 取扱説明書「利用シーンに合った電源設定をする」，
`dl-pc-support.connect.panasonic.com`）。官方把电源分成**两个轴**：

- **電源モード（三档）**：

  | 官方（日本語） | 中文（Windows 11 zh） | English |
  |---|---|---|
  | 最適な電源効率 | 最佳能效 | Best power efficiency |
  | バランス | 平衡 | Balanced |
  | 最適なパフォーマンス | 最佳性能 | Best performance |

- **電源プラン（两档）**：`バランス` / `パナソニックの電源管理`（Panasonic Power Management）。

**本项目三档对应的是「電源モード」**（不是「電源プラン」）。映射（**只改显示名，语义不变**）：

| 本项目档 | 官方名（zh / en） |
|---|---|
| 安静（eco + 6W） | 最佳能效 / Best power efficiency |
| 平衡（eco + 固件） | 平衡 / Balanced |
| 性能（perf + 固件） | 最佳性能 / Best performance |

> **已落地（2026-10-09）**：tray 的档位标签与 `sv intent` 的输出都用**官方名**；wire/意图文件里的
> token 仍是稳定的 `power-saver` / `balanced` / `performance`（PPD 兼容），`sv intent` **也接受官方名别名**。
> 即：**一套显示名（官方）+ 一套 token（稳定，映射见上表）**，不再有第三套。

> ⚠️ **一处语义差异要拍板**：官方的「最適な電源効率」只是**系统电源模式**（EPP / 调频），
> **不含自定义功耗上限**；而本项目"安静"档额外设了 **6W**。要么保留（"更省更静"，但超出官方语义），
> 要么对齐官方（去掉 6W，只切模式）。见 §14 待拍板。

---

## 7. 兼容性与降级矩阵

| 环境 | 托盘 | 窗口 | Waybar 模式 | CLI |
|---|---|---|---|---|
| KDE | ✅ | ✅ | — | ✅ |
| GNOME（+扩展） | ⚠️ | ✅ | — | ✅ |
| XFCE/Cinnamon | ✅ | ✅ | — | ✅ |
| Deepin | ◐ | ✅ | — | ✅ |
| COSMIC | ◐ | ✅ | — | ✅ |
| niri/Hyprland（有 bar） | ⚠️(bar) | ✅ | ✅ | ✅ |
| niri/Hyprland（无 bar） | ❌ | ✅ | ✅ | ✅ |
| 纯 CLI/远程/容器 | ❌ | ❌ | — | ✅ |

**降级链**：`托盘 → 窗口 → Waybar → CLI → 只读 sysfs`。

---

## 8. 安全

- **零特权**：界面层以桌面用户运行；socket 组 `panafanpwr` 授权；D-Bus 在 session bus。
- **零 EC**：界面层不出现 `/proc/acpi/call`；加**静态检查**（CI grep）与**运行时断言**。
- **不新增写者**：所有写经既有 socket；执行器的守卫（3–20W 包络、越界拒绝）仍生效。
- **确认与撤销**：危险动作（改功耗上限）给确认；`pl --reset` 一键回退。
- **输入校验**：界面层按 `capabilities` 声明的取值域校验（越界不发送）。

---

## 9. 效率

| 维度 | 措施 |
|---|---|
| 更新 | **事件驱动优先**（D-Bus 信号 / `Push::Event`），轮询带退避兜底 |
| 进程 | 单二进制（`sv-tray` 菜单即 UI）；无窗口；无常驻状态 |
| 依赖 | 无 WebKit/GTK/Qt；**无 `egui`**；`ksni` 即可（窗口方案仅在被证明需要时用 slint 软件渲染，见 §6.4） |
| 启动 | 目标 **< 150 ms** 冷启动；RSS 目标 **< 30 MB** |
| 写频率 | 界面只读为主；写仅用户动作 |

---

## 10. 打包与分发

- 形式：**`.deb` / `.rpm` / AUR**；**排除 Flatpak/Snap**（够不到系统 socket 与 `acpi_call`）。
- 前置（写进安装文档）：`acpi_call` DKMS 模块；socket 组加入桌面用户；GNOME 需 AppIndicator 扩展；tiling WM 需 bar（或直接用 `--window`）。
- 版本：随 sv 工作区统一版本；`sv capabilities` 报协议版本。
- 跨机型（G7）：面向"所有 SV1 用户"前，需验证其他 SKU/BIOS（平台表已有数据，Rust 侧只实现 SV1）。
- **许可证**：项目 MIT，但平台表源自 **GPL 的上游**——分发前确认该数据部分的处理。

---

## 11. 分阶段落地

| 阶段 | 内容 | 依赖 | 价值 |
|---|---|---|---|
| **P0** | CLI 补齐：全命令 `--format json`、`capabilities`、`wait-for`、统一退出码/错误 | 无 | agent/脚本立即可用 |
| **P1** | `sv waybar` JSON 模式 + Waybar 配置示例 | P0 | **tiling 用户零成本入口** |
| **P2** | `sv-tray`：SNI 托盘 + egui 窗口 + 降级 | P0 | 桌面用户可用 |
| **P3** | D-Bus 面 + 事件驱动（顺带落地 D4） | P2 | 桌面集成 + 免轮询 |
| **P4** | （可选）MCP 适配 | P0 | AI agent 标准化接入 |
| **P5** | 打包 + 安装文档 + 跨机型验证（G7） | 全部 | 面向"所有 SV1 用户" |

> **与 soak 无关**：P0–P4 不部署到被 soak 的治理器/执行器，故**可在 soak 期间进行**（P3 若动到 `Push::Event` 则需另排）。

---

## 12. 验收判据

1. **功能等价**：GUI 每个动作都有等价的 CLI 命令，且结果一致。
2. **agent 可调度**：一个 agent 仅用 `--format json` + `capabilities` + `wait-for` 就能完成"读状态→改设置→等终态"闭环。
3. **跨桌面**：§7 矩阵逐项实测通过（托盘或降级路径可用）。
4. **零 EC / 零特权**：CI 静态检查无 `/proc/acpi/call`；进程无 root、`CapEff=0`。
5. **效率**：冷启动 < 150 ms；RSS < 30 MB；空闲无忙轮询（有事件则零轮询）。
6. **降级**：无托盘、无 D-Bus、守护不可达三种情形下均有可用路径。

---

## 13. 命名：**已拍板**（2026-10-09，用户裁定：`sv`）

> **最终决定（用户 2026-10-09）：采用 `sv`（不带数字）。** 项目全称 **SV Power Utility**。
> 方向与 §13.1 的调研一致（松下自家 `<域> Utility`、社区 `letsnote-<功能>` / `panafanpwr` 都是
> **朴实、品牌/机型 + 功能**），也与 `nagi` 的来历相反——`nagi` 是上游治理器脚本 `nagi.py` 的名字，
> 是"借来的、且来自要超越的对象"。
>
> **历史**：§13.2 曾按"只服务 SV1"推 `sv1*`（带数字），开发侧据此落地了 `sv1-panel`/`sv1-tray`；
> 用户 2026-10-09 改定为 **`sv`**（面向 SV 系列、便于扩机型）。**以本节为准，`sv1*` 作废。**

| 角色 | 名字 |
|---|---|
| 项目全称 | **SV Power Utility** |
| 治理器守护 | `svd` |
| EC 执行器 | `sv-ec` |
| 命令行 | `svctl` |
| 托盘 | `sv-tray` |
| 面板窗口 | `sv-panel` |
| systemd | `sv.service` / `sv-ec.service` |
| socket | `/run/sv/control.sock` |

**§13.2–§13.5 以下内容保留为决策依据**（调研、备选、要避开的碰撞、改名成本）。

---

## 附：命名决策依据（历史存档 —— §13 的调研、备选、碰撞、成本）

> **本节是建议，不是决定。** 当前工作名 `nagi` 取自上游治理器脚本 `nagi.py`（见 `reference/upstream.md`）——
> 即"**借来的名字，且来自本项目要超越的对象**"。若面向"所有 SV1 用户"分发，建议改名。
> 以下仅供拍板；**拍板时机建议在 P2 之前**（见 §13.5）。

### 13.1 调研：命名惯例

**松下自家软件**（Windows / Let's Note）：

| 软件 | 模式 |
|---|---|
| Panasonic PC Settings Utility | `<域> Utility` |
| Power Plan Extension Utility | `<域> Utility` |
| Battery Care Utility | `<域> Utility` |
| Panasonic PC Hub / PC Control Suite / PC 快適NAVI | `PC <名词>` |

→ 规律：**朴实、功能导向——"<域> Utility" 或 "PC <名词>"**，不带花名。

**社区先例**：`letsnote-wheelpad`（Let's Note 圆形触控板守护，Rust/MIT）= **`letsnote-<功能>`**；
上游 `panafanpwr` = `pana`+`fan`+`pwr`；ArchWiki 条目名 `Panasonic CF-SV1`。
→ 社区惯例是**"品牌/机型 + 功能"**，而非花名。

### 13.2 推荐（首选）

**工具 / CLI：`sv1ctl`** 　**项目全称：SV1 Power Utility**

- `sv1ctl`：一眼就是"**SV1 的控制工具**"；短、Unix 味（类比 `systemctl`/`nmcli`）、不撞车。
- **SV1 Power Utility**：正式名贴松下 `<域> Utility` 习惯。

| 角色 | 名字 |
|---|---|
| 治理器守护 | `sv1d` |
| EC 执行器 | `sv1-ec` |
| 命令行 | `sv1ctl` |
| 托盘 GUI | `sv1-tray` |
| systemd | `sv1.service` / `sv1-ec.service` |
| socket | `/run/sv1/control.sock` |

### 13.3 备选风格（任拍板）

| 风格 | 名字 | 说明 |
|---|---|---|
| 松下拉平 | `sv1-utility` / `sv1-power-utility` | 最"官方"，偏长 |
| 社区惯例 | `letsnote-power` / `letsnote-sv1` | 贴 `letsnote-wheelpad` |
| 极简直白 ⭐ | `sv1ctl` / `sv1-power` | 最短、最一眼 SV1 |

### 13.4 要避开的碰撞

- ❌ `panafanpwr`（上游项目名）
- ❌ `panasonic-laptop`（内核驱动名）
- ⚠️ 单独 `sv1`（太泛，建议加 `ctl`/`power` 后缀）

### 13.5 改名成本（供拍板参考）

项目**尚未分发**：现在改名 = 一次机械替换（文档 / crate 名 / 二进制 / systemd 单元 / socket / 配置 / skill）。
**分发后再改则显著变贵。** 故建议在 **P2 之前**拍板。

---

## 14. 开放问题

1. **项目 / 组件命名**——**已定**：`sv`（§13）。
2. **技术栈**——**已定**：Rust（§6.4）；待定的是"**托盘菜单（零依赖）** vs **真窗口（补 dev 库 + crate）**"。
3. **三档命名**——**已定**：松下官方「電源モード」三名（§6.6）。
4. **"安静"档要不要保留 6W 上限**——官方语义不含自定义上限；保留=更省更静，去掉=对齐官方（§6.6）。
5. **托盘是否默认自启**——**已定**：可选、**不默认自启**（§6.4）。
6. GUI 工具包（若走真窗口）：`slint`（软件渲染）vs `egui`/`eframe`——用一个小原型定。
7. D-Bus 是否值得引入（新增一个面 vs 只走 socket）——建议先 P1/P2，再据集成需求决定 P3。
8. 跨机型（G7）是否真的要做——决定"面向 SV 系列"的可行性。

---

## 15. 修订记录

> - **2026-10-08 建立**：基于两轮桌面/托盘/CLI 调研（KDE/GNOME/XFCE/Cinnamon/Deepin/COSMIC/niri/Hyprland/裸 WM；`ksni`/`tray-icon`/`egui`/`slint`；CLI/MCP/D-Bus 风向；TLPUI/Coolero 先例）。确立"薄客户端 + CLI 底座 + 三层降级 + 事件优先"的架构，并给出 P0–P5 落地顺序。
> - **2026-10-08 增补 §13**：命名建议（**仅建议，待开发者拍板**）——松下 `<域> Utility` / 社区 `letsnote-<功能>` 惯例；首选 `sv1ctl` + 「SV1 Power Utility」；备选风格与碰撞清单；建议 P2 前拍板。原 §13/§14 顺延为 §14/§15。
> - **2026-10-09 用户拍板，覆盖 2026-10-08 的 `sv1*`/Python 裁定**：
>   ① **命名 = `sv`**（不带数字；项目全称 **SV Power Utility**）——§13 已改写，`sv1*` **作废**；
>   ② **技术栈 = Rust**（含面板；**Python/GTK 不采用**）——§6.4 已改写，并给出两条 Rust 路径
>   （**零依赖托盘菜单** / **补 `-dev` 系统库 + GUI crate 的真窗口**）。
>   背景：开发侧 2026-10-08 的 §13（`sv1*`）与 §6.4（Python+GTK3"按可用性"）经用户复核后**改定**。
> - **2026-10-09 用户三项裁定**：① **三档命名**改为**松下官方「電源モード」**（§6.6，替代 PPD 名）；
>   ② **托盘改为可选**、**不默认自启**（§6.4）；③ 三档语义里"安静档 6W"是否保留 → 记为待拍板（§14-4）。
