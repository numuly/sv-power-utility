# 打包说明（DEB / RPM / Arch）

本目录放三包共用的打包材料：RPM `sv.spec`、Arch `PKGBUILD`/`sv.install`/`.SRCINFO`、
只读预检脚本的安装说明，以及路径覆盖入口、账号声明和“打包时必须替换的字面路径”清单。
DEB 的 `debian/` 在仓库根目录。

源树默认行为保持不变：仍是 `/usr/local/bin`、`/usr/local/lib/sv`、
`/usr/local/share/doc/sv`、`/root/sv1/ec/evidence`、`/usr/local/lib/sv/manifest.sha256`；
包构建时由 `debian/rules` / `sv.spec` / `PKGBUILD` 的 sed 改成 `/usr/bin`、`/usr/libexec/sv`
（DEB）或 `/usr/lib/sv`（Arch）。

## 发布资产（SV 2.1.1）

| 平台 | 资产 | 构建 |
|---|---|---|
| Debian | `sv_2.1.1-1_amd64.deb` | Debian 13，`dpkg-buildpackage -b -uc -us -d`（rustup 工具链，跳过 dpkg 的 cargo/rustc 版本检查） |
| Fedora | `sv-2.1.1-1.fc45.x86_64.rpm` | 构建机 Debian 13 + Fedora 45 的 `cargo-rpm-macros` / `systemd-rpm-macros` / `redhat-rpm-config`，完整 `rpmbuild -ba`（离线 vendored，无 `rpmlib(ShortCircuited)`） |
| Arch | `sv-2.1.1-1-x86_64.pkg.tar.zst` | CachyOS VM，`makepkg`；源码 tarball 自引用，`sha256sums` 该项记 `SKIP`，vendor/aux 为真实校验和 |

三包都从 tag `v2.1.1` 构建，发布在 Gitea `mint/sv` 与 GitHub `numuly/sv-power-utility`
（Release `v2.1.1` + `SHA256SUMS`）。构建环境/命令见 `DEPLOYMENT.md`。

## 运行时覆盖入口与优先级

| 变量 | 默认 | 读取点 |
|---|---|---|
| `SV_BINDIR` | `/usr/local/bin` | Rust `sv_client::paths::bindir()`；shell `scripts/sv-paths.sh`；Python `soak_common.sv_bin()` |
| `SV_LIBEXECDIR` | `/usr/local/lib/sv` | Rust `paths::libexecdir()`；shell `scripts/sv-paths.sh` |
| `SV_DOCDIR` | `/usr/local/share/doc/sv` | Rust `paths::docdir()`；shell `scripts/sv-paths.sh` |
| `SV_TRAY_INSTALLED_BIN` | `$SV_BINDIR/sv-tray` | Rust `paths::installed_tray_bin()` → 托盘写入用户 unit / 桌面入口 |
| `SV_DEPLOY_MANIFEST` | `/usr/local/lib/sv/manifest.sha256` | Rust `paths::deploy_manifest()` → `sv doctor` |
| `SV_EVIDENCE_DIR` | `/root/sv1/ec/evidence` | Python `soak_common.evidence_dir()` → 三个 soak 脚本 |

优先级（高 → 低）：

1. 命令行显式值：三个 soak 脚本的 `--jsonl`。
2. 旧的 drill 专用变量：`SV_BIN` / `SV_HW_BIN` / `SV_TRAY_BIN` / `SV_SOAK_SV_BIN`
   仍优先于 `SV_BINDIR`，现有演练不变。
3. 本表的新环境变量。
4. 源树默认路径。

注意：systemd 服务**不继承**调用者 shell 的环境变量。spec/deb 仍要把单元里的字面路径
sed 成 `%{_bindir}` / `%{_libexecdir}` / `%{_datadir}`，必要时用 `Environment=` 传入上面的
变量；环境变量方案只覆盖直接运行的 CLI/脚本和托盘生成的用户 unit/desktop 文件。

## 打包时必须检查/替换的字面路径

- `systemd/sv.service`: `Documentation=file:/usr/local/share/doc/sv/DESIGN.md`（第 3 行）、
  `ExecStart=/usr/local/bin/sv`（21）、`ExecStopPost=-/usr/local/bin/sv fan-profile cool`（25）。
- `systemd/sv-hw.service`: `ExecStart=/usr/local/bin/sv-hw`（63）。
- `systemd/sv-sentinel.service`: `Documentation=...`（4）、`ExecStart=/usr/local/lib/sv/sv-sentinel.sh`（12）。
- `systemd/sv-acpi-guard.service`: `Documentation=...`（14）、`ExecStart=/usr/local/lib/sv/sv-acpi-guard.sh`（24）。
- `systemd/sv-soak.service`: `ExecStart=/usr/local/bin/sv-soak-sample`（10）、
  **`ReadWritePaths=/root/sv1/ec/evidence`（51）**；与 `ProtectHome` 的交互见该文件注释。
- `systemd/sv-sentinel.tmpfiles.conf`: `/run/sv-sentinel`、`/var/lib/sv` 的属主 sv:sv-ctl；
  包里必须安装这份 tmpfiles 声明，否则运行时目录权限不对。
- `scripts/deploy.sh` / `scripts/rollback.sh`: 安装/删除清单里的 `/usr/local/bin/*`、
  `/usr/local/lib/sv/*`、`/usr/local/share/doc/sv`。打包通常不装这两个脚本；若复用要全量 sed。
- `scripts/sv-paths.sh`: 上面三个 shell 默认值；包里 sed 这一处即可，不必改两个 helper。
- `scripts/soak_common.py`: `DEFAULT_EVIDENCE_DIR` 与 `sv_bin()` 里的 `/usr/local/bin` 默认值。
- `scripts/soak-sample.py`、`soak-verdict.py`、`soak-drive.py`: 已统一走
  `soak_common`，自身不再写死证据目录；`sv-soak.service` 的字面路径除外。
- `scripts/check-sandbox-write.sh`: 源树沙箱探针仍在 `/root/sv1/ec/evidence/.sandbox-probe-soak`；
  打包后若无 `/root` 需同步替换，否则该只读校验会误报。
- `crates/sv/src/doctor.rs`: 注释与单测里的 `/usr/local/bin/...` 只是历史说明/夹具，无需替换；
  唯一仍影响运行的是 `is_live_executor` 的 `/usr/local/bin/panafanpwrd`（旧 Python 执行器检测），
  包里不装它，保留字面路径即可（或按包的实际遗留路径 sed）。
- `systemd/README.md`: 历史安装示例，不是运行时文件；文档更新时一起改。
- `crates/sv-tray/src/main.rs`: r176 后该函数已改为 `paths::installed_tray_bin()`，
  无字面路径；通过 `SV_TRAY_INSTALLED_BIN` 或 spec sed 用户 unit/desktop 文件。

## acpi_call 预检（r219）

三个包共用 `scripts/sv-acpi-preflight.sh`（只读，始终 exit 0），安装到各自的 libexec：

| 包 | 安装路径 | 调用点 |
|---|---|---|
| DEB | `/usr/libexec/sv/sv-acpi-preflight.sh` | `debian/sv.postinst`（configure） |
| RPM | `%{_libexecdir}/sv/sv-acpi-preflight.sh` | `%post` |
| Arch | `/usr/lib/sv/sv-acpi-preflight.sh` | `post_install` / `post_upgrade` |

它只检查 `/proc/acpi/call`、`dkms status`、`/lib/modules/$(uname -r)/build` 与
`mokutil --sb-state`，缺什么打印什么（模块/headers/MOK 的确切命令），**不**调用
apt/dnf/pacman/dkms/modprobe。`sv doctor` 的 `executor` 一项附带同一段提示（不新增第 16 项）。

## 账号声明（sv.sysusers）
`packaging/sv.sysusers` 声明组 `sv-ctl`、用户 `sv` 和用户 `sv-hw`，全部动态分配 uid/gid，
不写数字。`sv` 行用 `-:sv-ctl` **显式指定主组**为已声明的 `sv-ctl`（UID 动态分配）：
这样不会隐式创建同名 `sv` 组，与部署机 `id sv`（gid=sv-ctl，2026-12-06）一致；`sv.service` 里的
`Group=sv-ctl` 仍保留，两者一致而不是靠单元兜底。`sv-hw` 行保持动态 uid/gid、主组 sv-hw，
不是多余的：`/etc/sv-hw.conf` 的 `run_as = sv-hw` 让执行器打开 EC 后降权到该用户；
部署机实测（2026-12-06）进程 Uid/Gid 均为 sv-hw、CapEff 0。

- RPM：`Source1: sv.sysusers`，`%pre` 里 `%sysusers_create_package sv %{SOURCE1}`。
- DEB：把文件装成 `debian/sv.sysusers`（systemd-sysusers 会读取），或在 `postinst` 调
  `systemd-sysusers /usr/lib/sysusers.d/sv.conf`。
- 源树自检：`systemd-sysusers --dry-run packaging/sv.sysusers` 应只报“Would write …”，无冲突。

## 包结构与默认配置（r184）

- **托盘并入主包**：三种本地包都只产出一个二进制包（`sv`），`/usr/bin/sv-tray` 在主包
  文件列表里；不再有 `sv-tray` 子包。托盘不装 `.desktop`/autostart，默认不运行。
- **安装默认允许 0xFF**：`systemd/sv.conf.example` 仍是 sim 基线（`vendor_perf` 注释为
  `false`），`GovernorConfig::default` 也不动；三份打包规则在把 example 安装成
  `/etc/sv.conf` 后，把下面两行变成恰好一条 active 行：
  ```
  vendor_perf = true
  vendor_vr_fallback_c = 55
  ```
  这是真机实测配置（r74/r150），不是稳定性承诺；改控制律仍需走任务书。

## 从 /usr/local 迁移后的 initrd 残留（r184 S5，历史）

旧 `/usr/local` 部署曾把 sv 的 tmpfiles/sysusers 声明打进 initramfs。卸载旧布局、安装本地包后，
initramfs 里可能仍残留旧规则，开机早期产生假的 journal 错误，污染 soak 的 `journal_errors`
判据。迁移完成后执行：

```
lsinitrd /boot/initramfs-$(uname -r).img | grep -i sv
```

若有命中，重建并重启：

```
sudo dracut -f --kver $(uname -r)
sudo reboot
```

无命中则不需要处理。本轮只写说明，不执行 dracut/reboot。
