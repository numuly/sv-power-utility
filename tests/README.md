# tests/ — 影子灰度证据与可复现性

## `shadow-summary.jsonl` — Phase 2 验收证据（已提交）

每行是一次 `scripts/shadow-soak.sh` 运行的摘要，由 `scripts/shadow_compare.py
--summary` 追加。字段：

| 字段 | 含义 |
|---|---|
| `at` | UTC 时间戳 |
| `revision` | 运行时的 git 短哈希（`SV_REVISION`），把证据绑到代码版本 |
| `note` | 场景标签（`baseline-steady 5min` / `manual-override` / `suspend-resume` / `hot-load`） |
| `ticks` / `agree` / `agreement` | 采样数 / 一致数 / 一致率 |
| `scenarios` | 该次运行实际出现的决策类别计数 |
| `python_sha256` / `rust_sha256` | 两侧决策流的哈希，供独立校验 |
| `result` | `OK` / `FAIL`（FAIL 时另有 `mismatches`） |

**为什么归档摘要而不是原始 JSONL**：原始决策流体积大且含逐 tick 时间戳，不适合
入库；摘要把"tick 数、场景、一致率、时间、哈希、revision"这些可审计要素固化下来。
原始流仍可在本机复现（见下）。

> **历史（已删除，§11 R5）**：这一节描述的 `sv replay` / `scripts/shadow_python.py` /
> `scripts/shadow-soak.sh` 影子对拍脚手架已随 Python 执行器退役删除。下面是当时的记录。

  `shadow-soak.sh` 默认 `OUTDIR=/root/sv1/sv/tests/shadow`（已 gitignore），
  可用 `OUTDIR=` 覆盖。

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
`read_temp_c`），并把 `--config` 同时传给 `sv replay` 与 `shadow_python.py`，
所以调过 `/etc/sv.conf` 也不会让对拍失真。

`force-external`（resume 强制重写）与 hot→cool 在采样窗口内不易稳定复现：
- resume：挂起发生在采样窗口**之前**；其动作证据在治理器日志
  `gap 31s > 30s` + `resume: forcing desired=cool`，另有单元测试
  `resume_gap_forces_external`；
- hot→cool：本机 `no_turbo=1` 使 TCPU 峰值约 48C（< HIGH=50），故热态运行
  停在 `noop`；该转换由单元测试 `hot_goes_cool_and_reconciles` 与线上日志
  `temp=50C >= 50: quiet -> cool` 覆盖。

> 影子采样只读：它调用 `sv status` 与温度 sysfs，**从不写 EC**。生产写路径由正在
> 运行的 `sv.service` 持有。
