# 部署、灰度与回滚（DESIGN.md §6）

## Phase 0 — 冻结基线

```sh
git -C /root/nagi-backup log --oneline -1        # 记录基线
sha256sum /usr/local/bin/nagi.py                  # 记录 Python 治理器哈希
scripts/run-all-tests.sh                          # 全门禁绿
```

## Phase 1 — 纯离线等价（已由测试覆盖）

`cargo test` 中的 `oracle.rs` 用 `scripts/gen_oracle.py` 从**部署中的**
`/usr/local/bin/nagi.py` 生成的随机语料对拍 `step`/`plan_action`/
`due_bootstrap`/`reassert_period`。fixture 在
`crates/nagi-core/tests/fixtures/oracle.json`。

重新生成（升级 oracle 或换阈值后）：

```sh
python3 scripts/gen_oracle.py --oracle /usr/local/bin/nagi.py
cargo test -p nagi-core --test oracle
```

## Phase 2 — 影子模式（不写寄存器）

`scripts/shadow-soak.sh` 每 tick **只采样一次**，把同一样本同时喂给
Rust（`nagi replay`）与 Python oracle（`scripts/shadow_python.py`），
再由 `scripts/shadow_compare.py` 比对决策串（erratum B7：必须共享样本）。

```sh
TICKS=720 INTERVAL=5 sudo scripts/shadow-soak.sh   # 约 1 小时
# 输出 tests/shadow/decisions*.jsonl；不一致则 exit 1
```

覆盖四类场景（人工）：
- sustained cold→quiet；hot→cool；suspend/resume；manual override。

也可只跑 Rust 前台 `nagi --dry-run` 观察 `would apply ... (cause=...)`。

## Phase 3 — 接管写

```sh
sudo scripts/deploy.sh --build
systemctl status nagi.service
journalctl -u nagi.service -f
```

Python 版停用但保留可秒级拉起（`rollback.sh` 或直接
`systemctl restart nagi.service` 前先恢复单元）。

## Phase 4 — 清理

停用并归档旧 drop-in。执行层替换属 M4，**独立决策、推荐不做**。

## 验收判据（本机实测，2026-10-05）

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
- [x] `systemd-analyze security nagi.service` = **1.3 OK**（与旧 Python 单元同加固项，未削弱）
- [x] 四类场景人工复现通过
      - sustained cold→quiet：`sustained <= 40: cool -> quiet` + bootstrap@180 写 quiet
      - hot→cool：Python 版观测到 `temp=50C >= 50: quiet -> cool`；Rust 版同表已对拍
      - suspend/resume：`rtcwake -m mem -s 50` → `gap 31s > 30s` + `resume: forcing desired=cool`
      - manual override：`fan-speed 60` → 治理器让位（`override:60` 保持未被抢写）12s+
- [x] 回滚演练 **1.9s** 完成（门槛 < 60s），主进程回到 `python3 /usr/local/bin/nagi.py`

> **热哨兵启用与演练**：`nagi-sentinel.{service,timer}` 由 `deploy.sh` 安装并 enable；
> 脚本装到 `/usr/local/lib/nagi/`；`nagi.service` 带
> `--heartbeat /run/nagi-sentinel/heartbeat`。
> **生命周期绑定（F1/F2）**：`deploy.sh` 装并启用哨兵；`rollback.sh` 与
> `deploy.sh --uninstall` 会 **disable 哨兵并清理 `/run/nagi-sentinel`**——因为哨兵
> 只对写心跳的 Rust 治理器有意义，否则回滚后约 `STALE_SECS` 会误杀恢复的 Python
> 治理器。
> 三条触发路径均实测：
> - 隔离演练（`sentinel/drill.sh`，stub `nagi`/`systemctl`）**7 例**：过热 / failed /
>   hung-alive / healthy / 心跳新鲜 / **resume 宽限** / **冷却抑制** —— 全过，
>   **不碰生产服务**；
> - 真实 hung-alive：`SIGSTOP` + 做旧心跳 → `TRIP: ... stopping nagi.service`；
> - **真实长挂起（203s > STALE_SECS=150）**：`rtcwake -m mem -s 200` → 哨兵日志
>   `note: 224s since last run (> 90s): suspend/starve, skipping heartbeat check this round`
>   → 未误杀，`nagi.service` 存活。**这正是修正「心跳-挂起」误报的端到端验证。**
>
> **重度生产破坏性演练（真实过热至 90°C）未做**——需人为加热真机，风险不划算；
> 温度阈值路径与 hung-alive 路径共用同一 `trip()`，已由上述两类演练覆盖。


## 回滚演练

```sh
sudo scripts/deploy.sh --build            # 上 v2
sudo scripts/rollback.sh                  # 回到 Python
systemctl is-active nagi.service
journalctl -u nagi.service -n 3
```

应 < 60s 完成，且 `nagi.service` 主进程回到 `python3 /usr/local/bin/nagi.py`。
**实测：1.9s。**

## systemd 加固核对

```sh
systemd-analyze security nagi.service          # 与旧单元比
systemd-analyze verify systemd/nagi.service
```
