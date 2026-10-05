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

## 验收判据

- [ ] 影子期决策 100% 一致（含挂起/手动/传感器缺失）
- [ ] 全部 Rust + 移植 Python 测试通过
- [ ] `systemd-analyze security` 不弱于现状
- [ ] 四类场景人工复现通过
- [ ] 回滚演练 < 60s

## 回滚演练

```sh
sudo scripts/deploy.sh --build            # 上 v2
sudo scripts/rollback.sh                  # 回到 Python
systemctl is-active nagi.service
journalctl -u nagi.service -n 3
```

应 < 60s 完成，且 `nagi.service` 主进程回到 `python3 /usr/local/bin/nagi.py`。

## systemd 加固核对

```sh
systemd-analyze security nagi.service          # 与旧单元比
systemd-analyze verify systemd/nagi.service
```
