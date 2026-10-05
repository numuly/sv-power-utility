# systemd 单元与 drop-in

## 治理器（M1–M3，实际部署）

| 文件 | 安装路径 |
|---|---|
| `nagi.service` | `/etc/systemd/system/nagi.service` |
| `nagi.service.d/10-hardening.conf` | `…/10-hardening.conf` |
| `nagi.service.d/20-restart-policy.conf` | `…/20-restart-policy.conf` |
| `nagi.service.d/30-log-filter.conf` | `…/30-log-filter.conf` |
| `nagi.conf.example` | `/etc/nagi.conf`（若不存在则由 deploy.sh 安装） |

- `ExecStart=/usr/local/bin/nagi --config /etc/nagi.conf`
- `ExecStopPost=-/usr/local/bin/nagi fan-profile cool`（fail-safe 拉回 cool）
- 非特权用户 `nagi`、组 `panafanpwr`（拥有控制 socket），沿用原加固项。

## 热哨兵（独立看门狗，§11.3(a)）

| 文件 | 安装路径 |
|---|---|
| `nagi-sentinel.service` | `/etc/systemd/system/nagi-sentinel.service` |
| `nagi-sentinel.timer` | `/etc/systemd/system/nagi-sentinel.timer` |
| `../sentinel/nagi-sentinel.sh` | `/usr/local/lib/nagi/nagi-sentinel.sh` (755) |

```sh
sudo install -D -m755 sentinel/nagi-sentinel.sh /usr/local/lib/nagi/nagi-sentinel.sh
sudo install -m644 systemd/nagi-sentinel.{service,timer} /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now nagi-sentinel.timer
```

环境可调（`systemctl edit nagi-sentinel.service` 里 `Environment=`）：
`NAGI_SENTINEL_CEIL_C`（默认 90）、`NAGI_SENTINEL_STREAK`（3）、
`NAGI_SENTINEL_STALE_SECS`（600）、canary 回滚
`NAGI_SENTINEL_ROLLBACK_MARGIN_C` / `NAGI_SENTINEL_BASELINE_C` /
`NAGI_SENTINEL_FALLBACK`。

## M4 执行层（草稿，**不要启用**）

`nagi-hw.service` 是 M4 的可选单元骨架。未经真机 `systemd-analyze security`
收敛与 M4 决策前，请勿安装/启用。
