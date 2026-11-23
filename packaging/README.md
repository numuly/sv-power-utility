# r176 打包前置说明（不是打包文件）

本目录只放**打包前置**材料：路径覆盖入口、账号声明，以及“打包时必须替换的字面路径”清单。
本轮**没有** `.spec`、`debian/`、mock/rpmbuild/debhelper 构建；那些是下一轮。
本机默认行为保持不变：仍是 `/usr/local/bin`、`/usr/local/lib/sv`、
`/usr/local/share/doc/sv`、`/root/sv1/ec/evidence`、`/usr/local/lib/sv/manifest.sha256`。

## 运行时覆盖入口与优先级

| 变量 | 默认 | 读取点 |
|---|---|---|
| `SV_BINDIR` | `/usr/local/bin` | Rust `sv_client::paths::bindir()`；shell `scripts/sv-paths.sh`；Python `soak_common.sv_bin()` |
| `SV_LIBEXECDIR` | `/usr/local/lib/sv` | Rust `paths::libexecdir()`；shell `scripts/sv-paths.sh` |
| `SV_DOCDIR` | `/usr/local/share/doc/sv` | Rust `paths::docdir()`；shell `scripts/sv-paths.sh` |
| `SV_TRAY_INSTALLED_BIN` | `$SV_BINDIR/sv-tray` | Rust `paths::installed_tray_bin()` → 托盘写入用户 unit / 桌面入口 |
| `SV_DEPLOY_MANIFEST` | `/usr/local/lib/sv/manifest.sha256` | Rust `paths::deploy_manifest()` → `sv doctor` |
| `SV_EVIDENCE_DIR` | `/root/sv1/ec/evidence` | Python `soak_common.evidence_dir()` → 四个 soak 脚本 |

优先级（高 → 低）：

1. 命令行显式值：四个 Python 脚本的 `--jsonl`（`stack-ab.py` 本轮补上）。
2. 旧的 drill 专用变量：`SV_BIN` / `SV_HW_BIN` / `SV_TRAY_BIN` / `SV_SOAK_SV_BIN`
   仍优先于 `SV_BINDIR`，现有演练不变。
3. 本表的新环境变量。
4. 本机默认路径。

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
- `scripts/soak-sample.py`、`soak-verdict.py`、`soak-drive.py`、`stack-ab.py`: 已统一走
  `soak_common`，自身不再写死证据目录；`sv-soak.service` 的字面路径除外。
- `scripts/check-sandbox-write.sh`: 本机沙箱探针仍在 `/root/sv1/ec/evidence/.sandbox-probe-soak`；
  打包后若无 `/root` 需同步替换，否则该只读校验会误报。
- `crates/sv/src/doctor.rs`: 注释与单测里的 `/usr/local/bin/...` 只是历史说明/夹具，无需替换；
  唯一仍影响运行的是 `is_live_executor` 的 `/usr/local/bin/panafanpwrd`（旧 Python 执行器检测），
  包里不装它，保留字面路径即可（或按包的实际遗留路径 sed）。
- `systemd/README.md`: 历史安装示例，不是运行时文件；文档更新时一起改。
- `crates/sv-tray/src/main.rs`: r176 后该函数已改为 `paths::installed_tray_bin()`，
  无字面路径；通过 `SV_TRAY_INSTALLED_BIN` 或 spec sed 用户 unit/desktop 文件。

## 账号声明（sv.sysusers）

`packaging/sv.sysusers` 声明组 `sv-ctl`、用户 `sv` 和用户 `sv-hw`，全部动态分配 uid/gid，
不写数字。`sv` 行用 `-:sv-ctl` **显式指定主组**为已声明的 `sv-ctl`（UID 动态分配）：
这样不会隐式创建同名 `sv` 组，与本机 `id sv`（gid=sv-ctl）一致；`sv.service` 里的
`Group=sv-ctl` 仍保留，两者一致而不是靠单元兜底。`sv-hw` 行保持动态 uid/gid、主组 sv-hw，
不是多余的：`/etc/sv-hw.conf` 的 `run_as = sv-hw` 让执行器打开 EC 后降权到该用户；
本机实测进程 Uid/Gid 均为 sv-hw、CapEff 0。

- RPM：`Source1: sv.sysusers`，`%pre` 里 `%sysusers_create_package sv %{SOURCE1}`。
- DEB：把文件装成 `debian/sv.sysusers`（systemd-sysusers 会读取），或在 `postinst` 调
  `systemd-sysusers /usr/lib/sysusers.d/sv.conf`。
- 本机自检：`systemd-sysusers --dry-run packaging/sv.sysusers` 应只报“Would write …”，无冲突。
