# tests/ — 历史验收证据

> **当前测试入口不在本目录**：`scripts/run-all-tests.sh`（Rust 测试在各 crate，
> Python oracle 在 `mint/sv-legacy`）。本目录只放不随代码变化的验收证据。

## `bench/`、`shadow-summary.jsonl`（已提交，不要删改）

- `bench/*.jsonl`：早期真机基准/采样证据；
- `shadow-summary.jsonl`：Phase 2 影子灰度摘要，每行一次运行（`at`、`revision`、
  `note`、`ticks`/`agree`/`agreement`、`scenarios`、`python_sha256`/`rust_sha256`、
  `result`）。摘下摘要而不是原始决策流，是因为原始 JSONL 体积大且含逐 tick 时间戳。

这些是**证据**，不参与门禁；不要重新生成覆盖。

## 历史：影子对拍脚手架（已删除，§11 R5）

> 下面描述的是已退役的 `sv replay` / `scripts/shadow_python.py` / `scripts/shadow-soak.sh`
> 影子对拍流程（随 Python 执行器退役删除），仅作证据解读参考。

`shadow-soak.sh` 默认 `OUTDIR=/root/sv1/sv/tests/shadow`（已 gitignore），可用 `OUTDIR=` 覆盖。
它用 coretemp+TCPU（同 `read_temp_c`），并把 `--config` 同时传给 `sv replay` 与
`shadow_python.py`，所以调过 `/etc/sv.conf` 也不会让对拍失真。

历史实测（2026-10-05，`shadow-summary.jsonl`，合计 3 次运行 / 76 tick / 全部 `OK`，
`revision=51bd63b`）：

| note | ticks | 一致率 | scenarios（决策类别） |
|---|---|---|---|
| baseline-steady 5min | 60 | 100% | force_boot 2, force_external 1, reconcile 2, noop 55 |
| manual-override | 10 | 100% | yield_manual 10 |
| hot-load（全核满载） | 6 | 100% | noop 6 |

`force-external`（resume 强制重写）与 hot→cool 在采样窗口内不易稳定复现：resume 的挂起
发生在窗口之前（日志 `gap 31s > 30s` + `resume: forcing desired=cool`），hot→cool 由
`hot_goes_cool_and_reconciles` 与线上日志覆盖。影子采样只读，从不写 EC。
