# 部署、灰度与回滚（DESIGN.md §6）

> **Phase 1/2 是历史（2026-11-08 标注）**：它们讲的是已退役的 `sv.py` / `gen_oracle.py` /
> `shadow_*` 流程，保留作迁移过程的记录；当前部署/包安装见下文。**现在的部署只有两条路**：`sudo scripts/deploy.sh
> --build`（先 `--dry-run`）与 `sudo scripts/rollback.sh`；灰度/证据回放见 `README.md` 与
> `scripts/run-all-tests.sh`。当前的档位/auto 行为以 `README.md`（`sv tier`）与**代码**为准；
> `docs/ROADMAP.md` 是历史记录（`docs/README.md` 已这样定层级），本文不描述策略层。

## 部署机启用项（`/etc/sv.conf`，2026-12-06 快照，与 `systemd/sv.conf.example` 的差异）

`deploy.sh` 只在 `/etc/sv.conf` **不存在**时安装 example，所以两者的差异是"部署机状态"，
不是"默认值"。当前部署机（CF-SV1，2026-12-06）与 example 的 `vendor_perf` **不同**：

- `vendor_perf = true` —— **2026-11-14（r74）owner 拍板恢复**，依据是
  `r74` 的 vendor 真机证据（一次 ≤8 min、n=1 的进/出 0xFF 记录，原件在归档仓
  `mint/sv-legacy` 的 `ec/evidence/`：负载下
  36–39 W、VR 峰值 49.4 ℃、skin 峰值 29.6 ℃、die 峰值 85 ℃，全程在硬线内）。
  它需要同时 `pl_per_tier = true`（否则 `validate()` 拒绝启动）；手动 performance 档、
  或 auto 在高负载下升到 performance 时，会进固件的 0xFF（~28–37 W、风扇 100 %）。
  **这不是长期稳定性结论**：只有一次 8 分钟、n=1。
- example 的 `vendor_perf = false` 是 sv-sim 的 characterization 基线，**不要改**。

**拔电是立即折返**：有效档位、PL、EPP 在**最迟一个 tick（5 s，通常同一 tick）**内切到电池
策略（power-saver / ≤10 W / no vendor 0xFF）。**60 秒只作用于 AC 档位退出时的防抖**
（auto 从 performance 回 balanced 的 `AUTO_MIN_DOWN`），**不是拔电后的等待**——
别再把这两个数字混起来读。

## Phase 0 — 冻结基线

```sh
git -C /root/sv-legacy log --oneline -1       # 记录基线（旧工作区仓；没有就 clone mint/sv-legacy）
sha256sum /usr/local/bin/sv.py                  # 记录 Python 治理器哈希
scripts/run-all-tests.sh                          # 全门禁绿
```

## Phase 1 — 纯离线等价（已由测试覆盖）

当前的对拍网是**移植过来的 Python 套件**：`scripts/run-all-tests.sh` 直接跑
`mint/sv-legacy` 里的 `test_fan_gov` / `test_bootstrap` / `test_preconditions` /
`test_robustness` / `test_loop_integration`（`PY_ORACLE_DIR` 指向 clone），另外
`crates/sv-sim/traces/` 是 Rust 侧的 characterization 基线。

历史上的 `crates/sv-core/tests/oracle.rs` 与 `fixtures/oracle.json`（由
`scripts/gen_oracle.py` 从部署中的 `sv.py` 生成）已随 Python oracle 退役一并删除；
本仓库现在没有这两个文件。

## Phase 2 — 影子模式（不写寄存器）

历史：影子阶段曾把同一样本同时喂给 Rust（`sv replay`）与 Python oracle
（`scripts/shadow_python.py`）对拍。**Python 执行器已退役，这套脚手架（`shadow-soak.sh` /
`shadow_python.py` / `shadow_compare.py` / `sv replay`）已删除（§11 R5/R6）**。

现在的影子模式就是前台 `sv --dry-run`：只决策、不写寄存器，观察
`would apply ... (cause=...)`。

## Phase 3 — 接管写

```sh
sudo scripts/deploy.sh --build
systemctl status sv.service
journalctl -u sv.service -f
```

`deploy.sh` 还会写 `/usr/local/lib/sv/manifest.sha256`（0644，三个二进制的 sha256 + 版本）。
`sv doctor` 的 `deploy` 项按拓扑选参照（r223 S1）：

| 拓扑 | 安装位置 / manifest | 参照 | 不一致时 |
|---|---|---|---|
| `deploy.sh`（开发部署） | `/usr/local/bin` + `/usr/local/lib/sv/manifest.sha256` | checkout 的 `target/release`（强参照） | `installed != built` → **fail** |
| deb/RPM/Arch 包 | `/usr/bin` + 包内 `/usr/share/sv/manifest.sha256` | 包内 manifest | `installed != manifest` → **fail**；checkout 里的另一份构建**不参与判定** |

包构建在编译前会改写嵌入路径（`/usr/local/...` → `/usr/bin`、`/usr/share/sv/...`），所以包二进制
与干净树的 dev 构建**不可能逐字节相同**；包安装下拿 checkout 当参照会产生假 fail。2026-12-07
本机实测：安装 `2.1.1-1`、保留 12-06 16:50 的 `target/release`（2.1.0）时，`deploy` 为
`ok ... deployed == package manifest (/usr/share/sv/manifest.sha256)`；修复前同一拓扑是 fail。
没有 manifest 又读不到 checkout 时仍是 `warn`，不会谎报 `ok`（round 28 S1）；开发部署下
manifest 与 checkout 不一致也会 warn（round 29 S5/S6）。

### 调试写权限（round 31）

- socket 仍是 `0660 root:sv-ctl`：`sv-ctl` 组成员可以**读**（`sv status`、`sv sensors`、
  `sv pl`（无参数）、`sv policy`、`sv doctor`）。
- **写**请求（`sv fan-profile <curve>`、`sv fan-speed`、`sv pl <n>`/`--reset`/`--clear`，
  以及 `sv restore` 里的 EC 部分）只有 **root** 或 **`sv` 服务账号**（打包时动态分配，
  不要写死 uid）能发。
  `sv-hw` 在 `plan()/run()` 之前拒绝其他 peer，回 `Refused` 并带原因；被拒绝的请求不产生
  任何 ACPI 动作，也不改 claim/limits。
- 这不是新组、不是 polkit、也不是第二个 EC 写者：执行器仍是唯一写者，单写者锁不变。
  需要调试时用 `sudo`，不要把用户加进 `sv-ctl` 当授权。

**回滚语义（当前）**：默认 `sudo scripts/rollback.sh` 是 **`--v2`**——恢复上一代完整的 v2
release（二进制/单元/脚本/配置），先 `--check` 再动手。Python 治理器已退役，开发机没有
`sv.py` 快照；`--python` 只从已验证快照恢复，缺任何一项都会**拒绝且零改动**。历史迁移过程
（Python 版曾可秒级拉起）见本文件底部的“历史验收（2026-10-05）”。

**部署后最容易踩的坑：单元全 active，但什么都没在治理。** 控制模式由
`/var/lib/sv/mode` 决定，缺省是 `system`（治理器休眠、不写 EC、哨兵也不武装）。
`deploy.sh` 不会替你切换（这是安全默认），它会在结束时提示；确认并打开：

```sh
sv firmware          # 打印当前模式（on=固件接管 / off=闭环）
sudo sv firmware off # 切到闭环控制（哨兵随之武装）
# `sv mode system|sv` 是隐藏兼容别名，不是主入口
```

`--python` 回滚同理：`rollback.sh` 先检查快照里是否真有 `/usr/local/bin/sv.py`，以及单元
`ExecStart` 是否真的启动 `python`；缺任何一个就**直接拒绝、什么都不改**。默认 `--v2` 则检查
release 的文件/哈希与单元 `ExecStart=/usr/local/bin/sv`。

**Fedora：升级 `acpi_call-dkms` 后必须刷新修复缓存。** `sv-acpi-guard` 只能从
`/var/lib/sv/packages/acpi_call-dkms.rpm` 恢复被升级脚本删掉的 dkms 源码；这个文件
不由任何包管理器维护。`deploy.sh` 结束时现在会检查它是否存在、版本是否与已安装包一致，
缺失或过期会打 `WARN`：

```sh
sudo dnf download --destdir /tmp acpi_call-dkms
sudo install -D -m0644 /tmp/acpi_call-dkms-*.rpm /var/lib/sv/packages/acpi_call-dkms.rpm
```

**Debian：不需要这个缓存。** 包名是 `acpi-call-dkms`，内核安装时
`/etc/kernel/postinst.d/dkms` 会自动重建；guard 只负责 `modprobe` 和补
`/etc/modules-load.d/acpi_call.conf`，源码目录两种拼写都认
（`/usr/src/acpi_call-*` 与 `/usr/src/acpi-call-*`）。

不做 Fedora 的缓存刷新，平时运行没问题；但下次升级再把 `/usr/src/acpi_call-*` 删掉时，
自愈单元只能报错，不能重建。

## 包安装与升级（SV 2.1.1：DEB / RPM / Arch）

三个包共用同一份**只读预检** `scripts/sv-acpi-preflight.sh`（安装后分别在
`/usr/libexec/sv/`、`%{_libexecdir}/sv/`、`/usr/lib/sv/`）。它只检查并打印：

- `/proc/acpi/call` 缺失 → 按发行版给出模块安装命令（Debian `acpi-call-dkms`、Fedora
  `dnf copr enable rhea/acpi_call`、Arch `acpi_call-dkms`），再查 `dkms status` 是否已为
  当前内核构建；
- `/lib/modules/$(uname -r)/build` 缺失 → 对应内核 headers 命令（Debian
  `linux-headers-$(uname -r)`、Fedora `kernel-devel-$(uname -r)`、Arch 按内核 flavour 选
  `linux-headers` / `linux-lts-headers` 等）；
- Secure Boot 开 → `sudo dkms generate_mok && sudo mokutil --import /var/lib/dkms/mok.pub`
  + 重启进 MOK 屏。

它**不**调用 `apt`/`dnf`/`pacman`/`dkms`/`modprobe`，始终 exit 0；postinst/%post/post_install
只是调用它，dpkg/rpm/pacman 不会因为它失败。`sv doctor` 在 `executor` 一项里附带同一段提示
（缺模块/headers 时该项变 warn，不新增第 16 项）。

三个包都已从 tag `v2.1.1` 构建并发布到 Gitea `mint/sv` 与 GitHub
`numuly/sv-power-utility`（Release `v2.1.1`，附 `SHA256SUMS`）：

| 平台 | 资产 | 构建环境 |
|---|---|---|
| Debian | `sv_2.1.1-1_amd64.deb` | 构建机 Debian 13，`dpkg-buildpackage -b -uc -us -d` |
| Fedora | `sv-2.1.1-1.fc45.x86_64.rpm` | 构建机 Debian 13 + Fedora 45 宏 + 完整 `rpmbuild -ba`（离线 vendored） |
| Arch | `sv-2.1.1-1-x86_64.pkg.tar.zst` | CachyOS VM，`makepkg`（源码 tarball 自引用，校验和 `SKIP`） |

**Debian（构建机验证）**

```sh
sudo apt install ./sv_2.1.1-1_amd64.deb   # Depends: acpi-call-dkms, dkms；Recommends: linux-headers-amd64, mokutil
sv doctor                                 # 15/0/0
```

- 升级 sv 会 restart 栈（风扇/PL 短暂交还固件、soak 窗口作废），但不会重装/重建
  `acpi-call-dkms`；`apt-get -s install ./sv*.deb` 只应出现 sv。
- 部署机（2026-12-06 核对）已装 `acpi-call-dkms 1.2.2-2.1`、headers 存在、Secure Boot 关闭 → 预检静默；条件不满足时预检会打印命令。

**Fedora（COPR 安装 / RPM 构建）**

```sh
sudo dnf copr enable rhea/acpi_call && sudo dnf install acpi_call-dkms
sudo dnf install ./sv-2.1.1-1.fc45.x86_64.rpm   # acpi_call-dkms 是 Recommends，不是硬依赖
```

`%post` 调用预检给出 COPR/MOK 命令；spec 不再硬依赖 COPR 包。2.1.1 的 RPM 用 Fedora 45 的
`cargo-rpm-macros` / `systemd-rpm-macros` / `redhat-rpm-config`，在**构建机 Debian 13** 上跑
完整 `rpmbuild -ba`（离线 vendored，Build Host `debian`，无 `rpmlib(ShortCircuited)`）；
不要求 Fedora 主机，但**不得伪造宏**。

**Arch**

```sh
sudo pacman -S acpi_call-dkms dkms linux-headers   # headers 按内核 flavour 选
sudo pacman -U sv-2.1.1-1-x86_64.pkg.tar.zst
```

`post_install`/`post_upgrade` 调用预检；`PKGBUILD` 仍 `depends=('acpi_call-dkms','dkms')`。
构建机只用 `makepkg --printsrcinfo` 做静态校验，实际构建在 Arch 环境。

## Phase 4 — 清理

停用并删除旧 ppd drop-in（§11 R7）。执行层就是 `sv-hw`（唯一 EC 写者）。

## 验收判据（历史：本机实测，2026-10-05；当前门禁是 `scripts/run-all-tests.sh`）

- [x] 影子期决策 100% 一致
      - 归档 3 次运行 / 76 tick（revision 51bd63b）：baseline-steady 5min（60）、
        manual-override（10）、hot-load（6）—— 均 100%
      - `replay` 与 Python 脚本均**在决策后标记 bootstrap 点完成**（与主循环一致），
        故决策流收敛到 reconcile/noop/yield，真正覆盖稳态路径
      - 采样温度源与参数均与线上治理器一致（coretemp+TCPU；`--config` 双侧传入）
      - **归档证据**：`tests/shadow-summary.jsonl`（tick 数、场景计数、一致率、
        UTC 时间戳、git revision、**rust 二进制 sha256**、两侧决策流 sha256），
        复现与字段说明见 `tests/README.md`
      - 覆盖不到的 `force-external`/hot→cool 由单元测试 + 线上日志覆盖（见上）
- [x] 传感器缺失：单元测试 `s6_missing_sensor_skips_then_recovers`
      （缺传感器→跳过决策，恢复后补发 pending 的 bootstrap 点）
- [x] 全部 Rust + 移植 Python 测试通过（`scripts/run-all-tests.sh`）
- [x] `systemd-analyze security sv.service` = **1.3 OK**（与旧 Python 单元同加固项，未削弱）
- [x] 四类场景人工复现通过
      - sustained cold→quiet：`sustained <= 40: cool -> quiet` + bootstrap@180 写 quiet
      - hot→cool：Python 版观测到 `temp=50C >= 50: quiet -> cool`；Rust 版同表已对拍
      - suspend/resume：`rtcwake -m mem -s 50` → `gap 31s > 30s` + `resume: forcing desired=cool`
      - manual override：`fan-speed 60` → 治理器让位（`override:60` 保持未被抢写）12s+
- [x] 历史回滚演练 **1.9s** 完成（Python 时代，门槛 < 60s），主进程回到
      `python3 /usr/local/bin/sv.py`；当前默认是 `rollback.sh --v2`

> **热哨兵启用与演练**：`sv-sentinel.{service,timer}` 由 `deploy.sh` 安装并 enable；
> 脚本装到 `/usr/local/lib/sv/`；`sv.service` 带
> `--heartbeat /run/sv-sentinel/heartbeat`。
> **生命周期绑定（F1/F2，当前语义）**：`deploy.sh` 装并启用哨兵。默认 `rollback.sh --v2`
> 在恢复期间停 sentinel/epp/soak，恢复成功后重新 **enable**（v2 单元都用心跳）。
> 只有 `--python` 与 `deploy.sh --uninstall` 会 **disable 哨兵并清理 `/run/sv-sentinel`**——
> 哨兵只对写心跳的 Rust 治理器有意义，否则约 `STALE_SECS` 会误杀恢复的 Python 治理器。
> 三条触发路径均实测：
> - 隔离演练（`sentinel/drill.sh`，stub `sv`/`systemctl`）**逐条断言、失败退出非零**（用例数以
drill 自己打印的为准）：
>   过热 / failed / hung-alive / healthy / 心跳新鲜 / **resume 宽限** / **冷却抑制** /
>   **执行器死了去拉起** / **拉起冷却** / **crash loop 算死** / **缺 acpi_call 点名** /
>   **执行器活着时拒绝直写 `_FSL`** / **streak 文件损坏不崩** / **symlink 不跟随** /
>   **直写兜底先释放再钉 cool** / **慢 stop（6 s）仍落地** / **停不掉就放弃、不直写** /
>   **直写失败跨 tick 重试** —— 全过，**不碰生产服务**；
> - 真实 hung-alive：`SIGSTOP` + 做旧心跳 → `TRIP: ... stopping sv.service`；
> - **真实长挂起（203s > STALE_SECS=150）**：`rtcwake -m mem -s 200` → 哨兵日志
>   `note: 224s since last run (> 90s): suspend/starve, skipping heartbeat check this round`
>   → 未误杀，`sv.service` 存活。**这正是修正「心跳-挂起」误报的端到端验证。**
>
> **重度生产破坏性演练（真实过热至 90°C）未做**——需人为加热真机，风险不划算；
> 温度阈值路径与 hung-alive 路径共用同一 `trip()`，已由上述两类演练覆盖。


## 回滚演练

```sh
sudo scripts/deploy.sh --build            # 上/更新 v2（先 snapshot 当前完整集）
sudo scripts/rollback.sh --check          # 只预检上一代 release：文件/哈希/单元
sudo scripts/rollback.sh                  # 默认 --v2：恢复上一代 v2 release
systemctl is-active sv sv-hw sv-sentinel.timer sv-epp.timer
journalctl -u sv.service -n 3
```

应 < 60s 完成，且 `sv.service` 主进程哈希 == 恢复后的 `/usr/local/bin/sv`。
**2026-11-17 实测：4.39s**（沙箱 drill 见 `scripts/rollback-drill.sh`；Python 回滚的
2026-10-05 历史数据是 **1.9s** 回到 `python3 /usr/local/bin/sv.py`，已不适用当前默认）。

## systemd 加固核对

```sh
systemd-analyze security sv.service          # 与旧单元比
systemd-analyze verify systemd/sv.service
```
