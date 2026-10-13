# systemd 单元与 drop-in

## 治理器（M1–M3，实际部署）

| 文件 | 安装路径 |
|---|---|
| `sv.service` | `/etc/systemd/system/sv.service` |
| `sv.service.d/10-hardening.conf` | `…/10-hardening.conf` |
| `sv.service.d/20-restart-policy.conf` | `…/20-restart-policy.conf` |
| `sv.service.d/30-log-filter.conf` | `…/30-log-filter.conf` |
| `sv.conf.example` | `/etc/sv.conf`（若不存在则由 deploy.sh 安装） |

- `ExecStart=/usr/local/bin/sv --config /etc/sv.conf`
- `ExecStopPost=-/usr/local/bin/sv fan-profile cool`（fail-safe 拉回 cool）
- 非特权用户 `sv`、组 `panafanpwr`（拥有控制 socket），沿用原加固项。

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

**挂起安全**：BOOTTIME 包含挂起时间，故哨兵还记录自己上次运行的 BOOTTIME；若两次运行
间隔 > `SV_SENTINEL_GRACE_SECS`（默认 90s，**须 < `SV_SENTINEL_STALE_SECS`**），
判定为刚 resume/被饿死，本轮跳过心跳检查——避免长挂起唤醒后误杀治理器。

环境可调（`systemctl edit sv-sentinel.service` 里 `Environment=`）：
`SV_SENTINEL_CEIL_C`（默认 90）、`SV_SENTINEL_STREAK`（3）、
`SV_SENTINEL_STALE_SECS`（默认 150，须 < 治理器 `RestartMaxDelaySec=300`）、
`SV_SENTINEL_COOLDOWN_SECS`（默认 300）、`SV_SENTINEL_GRACE_SECS`（默认 90）、
canary 回滚
`SV_SENTINEL_ROLLBACK_MARGIN_C` / `SV_SENTINEL_BASELINE_C` /
`SV_SENTINEL_FALLBACK`。

## EC 执行层（`sv-hw.service`）

`sv-hw.service` 是**唯一 EC 写者**（fd 降权到 `CapEff=0`）。`deploy.sh` 会安装并**启用**它
（连同 `sv.service`），所以它是正式运行单元，不是骨架。
