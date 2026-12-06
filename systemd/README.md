# systemd 单元与 drop-in

## 治理器（M1–M3，实际部署）

单元里的 `Documentation=man:sv(1)` 指向 `man sv`（`deploy.sh` 装到
`/usr/local/share/man/man1/sv.1`）；没有这份手册页时 `systemd-analyze verify` 会报
“Can't show sv(1)”。

| 文件 | 安装路径 |
|---|---|
| `sv.service` | `/etc/systemd/system/sv.service` |
| `sv.service.d/10-hardening.conf` | `…/10-hardening.conf` |
| `sv.service.d/20-restart-policy.conf` | `…/20-restart-policy.conf` |
| `sv.service.d/30-log-filter.conf` | `…/30-log-filter.conf` |
| `sv.conf.example` | `/etc/sv.conf`（若不存在则由 deploy.sh 安装） |

- `ExecStart=/usr/local/bin/sv --config /etc/sv.conf`
- `ExecStopPost=-/usr/local/bin/sv fan-profile cool`（fail-safe 拉回 cool）
- 非特权用户 `sv`、组 `sv-ctl`（拥有控制 socket），沿用原加固项。

### 默认配置 vs 自定义配置（容易踩）

`/etc/sv.conf` 是**默认**路径，不是唯一路径：`sv --config <file>` 可以指向任何文件，里面
`intent_file`/`mode_file` 决定读哪个 tier/mode。凡是**替别人读策略**的地方，都必须把同一个
`--config` 传下去，否则它读的是另一份文件（r66 T75 之前就踩过）：

| 谁 | 怎么拿到配置 | 说明 |
|---|---|---|
| `sv.service` | `--config /etc/sv.conf` | 治理器本体 |
| `sv-sentinel.sh` | `SV_SENTINEL_GOVERNOR_CONF`（默认 `/etc/sv.conf`） | 传 `--config` 给 `sv policy --kv` |
| `sv-epp.sh` | `SV_EPP_GOVERNOR_CONF`（默认 `/etc/sv.conf`） | 同上；EPP 的档位来自这份快照 |
| `sv-hw` | `--governor-config`（默认 `/etc/sv.conf`） | **只**为 status 里 DISPLAY-only 的 `effective_tier` 取 mode/tier 路径 |

`sv-hw` 的 `effective_tier` 是**显示字段**，不是控制事实：控制权始终在治理器/`sv policy`。
自定义配置时把 `--governor-config` 也指到同一个文件，否则 `sv status`/托盘显示的是默认路径
算出来的档位（控制行为不受影响，但会误导人）。

## 热哨兵（独立看门狗，§11.3(a)）

| 文件 | 安装路径 |
|---|---|
| `sv-sentinel.service` | `/etc/systemd/system/sv-sentinel.service` |
| `sv-sentinel.timer` | `/etc/systemd/system/sv-sentinel.timer` |
| `sv-sentinel.tmpfiles.conf` | `/etc/tmpfiles.d/sv-sentinel.conf`（建 `/run/sv-sentinel/`） |
| `../sentinel/sv-sentinel.sh` | `/usr/local/lib/sv/sv-sentinel.sh` (755) |

```sh
sudo install -D -m755 sentinel/sv-sentinel.sh /usr/local/lib/sv/sv-sentinel.sh
sudo install -m644 systemd/sv-sentinel.{service,timer} /etc/systemd/system/
sudo install -m644 systemd/sv-sentinel.tmpfiles.conf /etc/tmpfiles.d/sv-sentinel.conf
sudo systemd-tmpfiles --create /etc/tmpfiles.d/sv-sentinel.conf
sudo systemctl daemon-reload && sudo systemctl enable --now sv-sentinel.timer
```

心跳：`sv.service` 的 `ExecStart` 传 `--heartbeat /run/sv-sentinel/heartbeat`，
治理器每 tick 写入**当前 `CLOCK_BOOTTIME` 秒**（同 `/proc/uptime`）；`sv-sentinel.service`
以 `SV_SENTINEL_HEARTBEAT=/run/sv-sentinel/heartbeat` 读它并与自己的 BOOTTIME 比较
（不受墙钟/NTP 影响）。tmpfiles 保证目录在开机时就存在（否则 `ProtectSystem=strict`
下治理器无法自建）。

运行期发布文件（都由治理器原子写，带 `boottime`/`boot_id`，不建 tmpfiles 空文件）：

| 文件 | 内容 | 契约 |
|---|---|---|
| `/run/sv-sentinel/fan-source` | 谁在驱动风扇 + duty | `0644 sv:sv-ctl` |
| `/run/sv-sentinel/fan-gate` | idle/load gate、生效目标、duty（r164 S4） | `0644 sv:sv-ctl` |
| `/run/sv-sentinel/pl-heartbeat` | 最后一次**成功** PL 重断言的 `boottime` + `boot_id`（r214 S3；journal 过滤 `(heartbeat)` 行；**doctor 第 15 项读取（r217 S1）；soak 尚未消费**） | `0644 sv:sv-ctl` |

以上文件都由治理器原子写，带 `boottime`/`boot_id`，不建 tmpfiles 空文件；目录本身由
tmpfiles 保证 0755 `sv:sv-ctl`（组只读）。`fan-gate` 由 `scripts/check-runtime-perms.sh`
校验，且是 `sv status --json` 的 `fan_gate`/`fan_target_c`/`fan_duty` 来源；
`pl-heartbeat` 与 `fan-source` 同目录、遵循同一 0644 `sv:sv-ctl` 契约。**doctor 已读取它
（r217 S1 第 15 项）；soak 尚未消费**；若以后需要 soak 自动判定，再加读取方。

**挂起安全**：BOOTTIME 包含挂起时间，故哨兵还记录自己上次运行的 BOOTTIME；若两次运行
间隔 > `SV_SENTINEL_GRACE_SECS`（默认 90s，**须 < `SV_SENTINEL_STALE_SECS`**），
判定为刚 resume/被饿死，本轮跳过心跳检查——避免长挂起唤醒后误杀治理器。

环境可调（`systemctl edit sv-sentinel.service` 里 `Environment=`）：
`SV_SENTINEL_CEIL_C`（默认 90）、`SV_SENTINEL_STREAK`（3）、
`SV_SENTINEL_STALE_SECS`（默认 150，须 < 治理器 `RestartMaxDelaySec=300`）、
`SV_SENTINEL_COOLDOWN_SECS`（默认 300）、`SV_SENTINEL_GRACE_SECS`（默认 90）、
`SV_SENTINEL_EXECUTOR_UNIT`（默认 `sv-hw.service`；留空关闭执行器检查）、
`SV_SENTINEL_EXECUTOR_COOLDOWN_SECS`（默认 60）、
`SV_SENTINEL_PROBE_FAILS`（默认 3：连续几次 `sv probe` 探针失败才重启执行器）、
`SV_SENTINEL_PROBE_TIMEOUT_SECS`（默认 3：单次探针的硬上限）、
canary 回滚
`SV_SENTINEL_ROLLBACK_MARGIN_C` / `SV_SENTINEL_BASELINE_C` /
`SV_SENTINEL_FALLBACK`。

**执行器存活（2026-10-27）**：`mode=sv` 且治理器 active 时，如果 `sv-hw.service` 不是
active，哨兵会先记日志再 `systemctl start sv-hw.service`（默认 60 秒冷却）。这补的是
“开机排序环把执行器启动任务删掉、治理器却还在跑”的静默故障；维护停执行器前，请先停
`sv-sentinel.timer` 或把 mode 切到 `system`，否则哨兵会在 2 分钟内把它拉起来。

**执行器“活着但卡死”（TASKS S7，2026-11-10）**：`is-active` 只说明进程在。单元
`active/running` 时哨兵还会跑一次只读探针 `timeout 3 sv --config /etc/sv.conf probe`：
连续 3 次失败（约 60 s）→ 一条 `WARN: executor active but not answering`、`reset-failed`
+ **一次**有界 restart（复用 `SV_SENTINEL_EXECUTOR_COOLDOWN_SECS`，重启后再探一次）。
成功即清零。它**不是热 trip**：热保护路径不受影响；单元 inactive/failed 时不探（那条
路径负责启动）。计数落在 `$STATE_DIR/executor_probe_fails`（原子写）。

## EC 执行层（`sv-hw.service`）

`sv-hw.service` 是**唯一 EC 写者**（fd 降权到 `CapEff=0`）。`deploy.sh` 会安装并**启用**它
（连同 `sv.service`），所以它是正式运行单元，不是骨架。

**没有 `ExecStopPost`**（2026-11-12，TASKS r41 S5；措辞在 r41.1 S12 修正）：钩子在旧进程退出后、
新实例 bind 前运行，这段时间**没有监听者**能执行这条写；而且直写钩子会和哨兵/重启路径抢信箱。
真实场景各有覆盖——只停执行器时，哨兵的普通分支**先有界重启**它（默认 60 s 冷却）；起不来时，
后续**热 trip** 才会在确认单元 inactive 后直写 `_FSL 0` + cool，直写失败留 pending 并在后续
tick 重试。停治理器时，`sv.service` 的 `ExecStopPost` 在 `sv` 还活着时完成交接。
**不要在 `sv-hw` 单元里加直写钩子。**

> ⚠️ **不要**给 `sv-hw.service` 加 `After=power-profiles-daemon.service`。PPD 在
> `multi-user.target` **之后**，本单元在它**之前**（`WantedBy=multi-user.target`），
> 会形成开机排序环；systemd 会删掉 `sv-hw` 的启动任务，执行器静默不启动
> （2026-10-27 实测）。PPD 首次查询的 25 秒超时会自愈，不要用排序去“修”。

## EPP / 电源触发 / soak 工具（`deploy.sh` 安装）

| 文件 | 安装路径 |
|---|---|
| `sv-hw.service` | `/etc/systemd/system/sv-hw.service` |
| `sv-hw.conf.example` | `/etc/sv-hw.conf`（若不存在） |
| `sv-profiles.conf.example` | `/etc/sv-profiles.conf`（若不存在；三档 `fan_profile=cool` 基线） |
| `sv-epp.service` / `sv-epp.timer` | `/etc/systemd/system/sv-epp.{service,timer}`（每次运行把**实际**回读写到 `/run/sv-sentinel/epp-applied`；写失败会非零退出） |
| `sv-epp.path` | `/etc/systemd/system/sv-epp.path`（`mode`、`tier`、`turbo`、`turbo-guard-flip`、`lever`、`lever-dirty` → `Unit=sv-epp.service`，事件触发；timer 5 min 兜底） |
| `../scripts/sv-epp.sh` | `/usr/local/lib/sv/sv-epp.sh` (755) |
| `64-sv-epp-power.rules` | `/etc/udev/rules.d/64-sv-epp-power.rules` |
| `sv-soak.service` / `sv-soak.timer` | `/etc/systemd/system/sv-soak.{service,timer}` |
| `../scripts/soak-sample.py` | `/usr/local/bin/sv-soak-sample` (755) |
| `../scripts/soak-verdict.py` | `/usr/local/bin/sv-soak-verdict` (755) |
| `../scripts/soak-drive.py` | `/usr/local/bin/sv-soak-drive` (755) |

`deploy.sh` 会 `enable --now` `sv-epp.timer`、`sv-epp.path` 与 `sv-soak.timer`。
`sv-soak-window-verdict.{service,timer}` 与 `sv-soak-window.conf.example` **已移除**（2026-11-07 C3）：
`systemd/` 下没有这些文件，`deploy.sh` 也不再复制它们；verdict 只走手动
`sv-soak-verdict --since <UTC>`，24 h 须 owner 明确批准，没有任何 timer 会触发。

## 沙箱收紧（r66 T78，2026-11-14）

`systemd-analyze security` 的分数只是**症状**，不是目标；每一项收紧都用实机跑过一次
（`systemctl start` 对应单元 + `scripts/check-sandbox-write.sh` 回放）。

| 单元 | 之前 | 现在 | 说明 |
|---|---|---|---|
| `sv.service` | 1.3 OK | 1.3 OK | 未动 |
| `sv-hw.service` | 3.6 OK | 3.6 OK | 未动（EC 写路径的沙箱是专门调出来的，不要照抄） |
| `sv-sentinel.service` | 5.5 MEDIUM | 2.4 OK | 加 `ProtectKernelLogs/ProtectClock/ProtectHostname/PrivateTmp/RestrictNamespaces/RestrictRealtime/RestrictSUIDSGID/LockPersonality/UMask/SystemCallFilter=@system-service` |
| `sv-epp.service` | 5.5 MEDIUM | 2.4 OK | 同上 |
| `sv-soak.service` | 9.6 UNSAFE | 1.8 OK | 之前**完全没沙箱**；现在严格只读 + 唯一可写路径 |

哨兵与 EPP 都**保留** `CAP_DAC_OVERRIDE`：`/run/sv-sentinel` 是 `sv:sv-ctl 0755`、无 group/other
写（r114 T168 从 0775 收紧；`governor.lock` 0644），uid 0 不是它的 owner，去掉这个能力会让
streak/trip 计数和 `epp-applied` 静默 EACCES（v2.0.3 真踩过）。`/var/lib/sv` 仍是 0775
（策略文件的原子写依赖组写），两者不要混。`@system-service` 不挡 `systemctl`/`logger`/`/sys`/`/proc`。

soak 采样器需要三件事：读 `/sys`+`/proc`、连 `/run/sv/control.sock` 与 D-Bus（`systemctl`/
`journalctl`）、往证据文件追加一行。所以给它：

```
NoNewPrivileges=yes  ProtectSystem=strict  ProtectHome=read-only  PrivateTmp=yes
PrivateDevices=yes   ProtectKernelTunables/Modules/Logs=yes  ProtectControlGroups=yes
ProtectClock/Hostname=yes  RestrictAddressFamilies=AF_UNIX  RestrictNamespaces=yes
RestrictRealtime/SUIDSGID=yes  LockPersonality=yes  RemoveIPC=yes  UMask=0077
SystemCallArchitectures=native  SystemCallFilter=@system-service  CapabilityBoundingSet=
ReadWritePaths=/root/sv1/ec/evidence
```

**接受的例外（写下来是因为它不能更紧）**：`ProtectHome=read-only` 而不是 `yes`。
`ProtectHome=yes` 会把 `/root` 变成**不可访问**，而 systemd 不会用 `ReadWritePaths=` 或
`BindPaths=` 把其中的子目录再打开（2026-11-14 实测：两种写法都 EACCES）。证据目录按任务书
就在 `/root` 下，所以 soaking 期间 `/root` 对采样器**可读**、只有证据目录可写。
这是有意的取舍，不是漏配；要彻底改成 `ProtectHome=yes` 得先把证据目录移出 `/root`（未做，
属于 owner 决定）。
