# tests/ — 影子灰度证据与可复现性

## `shadow-summary.jsonl` — Phase 2 验收证据（已提交）

每行是一次 `scripts/shadow-soak.sh` 运行的摘要，由 `scripts/shadow_compare.py
--summary` 追加。字段：

| 字段 | 含义 |
|---|---|
| `at` | UTC 时间戳 |
| `revision` | 运行时的 git 短哈希（`NAGI_REVISION`），把证据绑到代码版本 |
| `note` | 场景标签（`baseline-steady 5min` / `manual-override` / `suspend-resume` / `hot-load`） |
| `ticks` / `agree` / `agreement` | 采样数 / 一致数 / 一致率 |
| `scenarios` | 该次运行实际出现的决策类别计数 |
| `python_sha256` / `rust_sha256` | 两侧决策流的哈希，供独立校验 |
| `result` | `OK` / `FAIL`（FAIL 时另有 `mismatches`） |

**为什么归档摘要而不是原始 JSONL**：原始决策流体积大且含逐 tick 时间戳，不适合
入库；摘要把"tick 数、场景、一致率、时间、哈希、revision"这些可审计要素固化下来。
原始流仍可在本机复现（见下）。

> **replay 语义**：`nagi replay` 与 `scripts/shadow_python.py` 都**在决策后把
> bootstrap 点标记为已完成**，与线上主循环一致。因此决策流会在 bootstrap@45/@180
> 之后**收敛到 reconcile/noop/yield**，而不是无限重复 `force-boot`——这让证据真正
> 覆盖稳态路径（见下表 `scenarios`）。

## 复现一次对拍

```sh
# 只读采样（不写寄存器），同时喂给 Python oracle 与 nagi replay（B7：共享样本）
sudo NOTE="my-run" TICKS=60 INTERVAL=5 bash scripts/shadow-soak.sh
# 摘要追加到 tests/shadow-summary.jsonl；原始流在 /tmp/opencode/<OUTDIR>/
```

`shadow-soak.sh` 默认 `OUTDIR=/root/sv1/nagi/tests/shadow`（已 gitignore），
可用 `OUTDIR=` 覆盖。校验已有摘要：

```sh
# 若手上有对应 decisions*.jsonl，重新计算哈希并与摘要比对
sha256sum <outdir>/decisions_py.jsonl <outdir>/decisions.jsonl
```

## 场景覆盖（2026-10-05 实测，见 `shadow-summary.jsonl`）

| note | ticks | 一致率 | scenarios（决策类别） |
|---|---|---|---|
| baseline-steady 5min | 60 | 100% | force_boot 2, force_external 1, reconcile 2, noop 55 |
| manual-override | 10 | 100% | yield_manual 10 |
| hot-load（全核满载） | 6 | 100% | noop 6 |

合计 3 次运行、76 tick、全部 `OK`（`revision=51bd63b`，`rust_bin_sha256=c13805ac…`）。
摘要记录 `revision`（git 短哈希，脏工作区加 `-dirty`）与 `rust_bin_sha256`
（实际产出决策的二进制哈希，脏工作区下也无歧义）。

温度采样与参数都与线上治理器**一致**：`shadow-soak.sh` 用 coretemp+TCPU（同
`read_temp_c`），并把 `--config` 同时传给 `nagi replay` 与 `shadow_python.py`，
所以调过 `/etc/nagi.conf` 也不会让对拍失真。

`force-external`（resume 强制重写）与 hot→cool 在采样窗口内不易稳定复现：
- resume：挂起发生在采样窗口**之前**；其动作证据在治理器日志
  `gap 31s > 30s` + `resume: forcing desired=cool`，另有单元测试
  `resume_gap_forces_external`；
- hot→cool：本机 `no_turbo=1` 使 TCPU 峰值约 48C（< HIGH=50），故热态运行
  停在 `noop`；该转换由单元测试 `hot_goes_cool_and_reconciles` 与线上日志
  `temp=50C >= 50: quiet -> cool` 覆盖。

> 影子采样只读：它调用 `nagi status` 与温度 sysfs，**从不写 EC**。生产写路径由正在
> 运行的 `nagi.service` 持有。
