# tests/ — 影子灰度证据与可复现性

## `shadow-summary.jsonl` — Phase 2 验收证据（已提交）

每行是一次 `scripts/shadow-soak.sh` 运行的摘要，由 `scripts/shadow_compare.py
--summary` 追加。字段：

| 字段 | 含义 |
|---|---|
| `at` | UTC 时间戳 |
| `note` | 场景标签（`baseline-steady` / `manual-override` / `suspend-resume` …） |
| `ticks` / `agree` / `agreement` | 采样数 / 一致数 / 一致率 |
| `scenarios` | 该次运行实际出现的决策类别计数 |
| `python_sha256` / `rust_sha256` | 两侧决策流的哈希，供独立校验 |
| `result` | `OK` / `FAIL`（FAIL 时另有 `mismatches`） |

**为什么归档摘要而不是原始 JSONL**：原始决策流体积大且含逐 tick 时间戳，不适合
入库；摘要把"tick 数、场景、一致率、时间、哈希"这些可审计要素固化下来。原始流仍
可在本机复现（见下）。

## 复现一次对拍

```sh
# 只读采样（不写寄存器），同时喂给 Python oracle 与 nagi replay（B7：共享样本）
sudo NOTE="my-run" TICKS=60 INTERVAL=5 bash scripts/shadow-soak.sh
# 摘要追加到 tests/shadow-summary.jsonl；原始流在 /tmp/opencode/<OUTDIR>/
```

`shadow-soak.sh` 默认 `OUTDIR=/root/nagi-v2/tests/shadow`（已 gitignore），
可用 `OUTDIR=` 覆盖。校验已有摘要：

```sh
# 若手上有对应 decisions*.jsonl，重新计算哈希并与摘要比对
sha256sum <outdir>/decisions_py.jsonl <outdir>/decisions.jsonl
```

## 场景覆盖（2026-10-05 实测，见 `shadow-summary.jsonl`）

| 场景 | note | ticks | 一致率 |
|---|---|---|---|
| baseline-steady | `baseline-steady` | 40 | 100% |
| manual-override | `manual-override` | 10 | 100% |
| suspend/resume | `suspend-resume` | 10 | 100% |
| baseline-steady（5 min） | `baseline-steady 5min` | 60 | 100% |
| baseline-steady（6 min） | `baseline-steady 6min` | 72 | 100% |

合计 5 次运行、192 tick、全部 `OK`。其中 5 min 长跑还自然覆盖了
`reconcile`（claim 与 desired 不一致）路径。

suspend/resume 一行 scenarios 显示 `noop`，因为 resume 的动作发生在采样窗口
**之前**；该场景的行动证据在治理器日志：`gap 31s > 30s` + `resume: forcing
desired=cool`。

> 影子采样只读：它调用 `nagi status` 与温度 sysfs，**从不写 EC**。生产写路径由正在
> 运行的 `nagi.service` 持有。
