# 上游贡献提案 — panafanpwr CF-SV1（2026-10-06）

> **历史/冻结（docs/archive/）**：仅作历史参考；当前实现以代码与 `README.md` 为准。

> 依据 `REVIEW-2026-10-06.md` §3：上游贡献**不在本仓（/root/sv1）修复**，
> 本文件与 `panafanpwr/` 克隆里的改动只是**可复现证据 + 建议 patch**，供**由人撰写/署名**后发上游。
> 改动**未提交、未推送**；上游渠道 = Sourcehut 邮件列表（`~szern/panafanpwr-devel@lists.sr.ht`），无 PR。

## 改动位置（`/root/sv1/ec/reference/panafanpwr/` 克隆，未提交）

```
 M DESIGN.md                              (+15/-… )
 M research/CFSV1-2/CF-SV1S14KS/README.md (+ 精确化 write-only / _FST)
 M research/CFSV1-2/CF-SV1S14KS/probe.sh  (+ sensors/read/limits 子命令；COOLING 动态探测)
?? research/CFSV1-2/CF-SV1RDLVS/          (新增本机研究稿)
```

## 逐文件

### 1. `research/CFSV1-2/CF-SV1S14KS/probe.sh`（只增只读子命令）
- `sensors`：`EC50(reg)` 读 7 路 EC 温度（deci-Kelvin → °C）。
- `read <reg>`：读单个 `EC50` 寄存器。
- `limits`：读 DPTF 功率表 `\_SB.IETM.P1xx`。
- `state`：修正提示——**控制寄存器**无干净读回，但**温度**可读。
- `COOLING`：由写死 `cooling_device0` 改为按 `type=TFN1` **动态查找**（本机是 device2）。
- 兼容性：纯新增命令 + 一处修正文案；不改既有命令语义。

### 2. `DESIGN.md`（"Not reading EC state"）
- 精确化：`0xC0` 是**另一套命令空间**；`0xB5` bank 的**温度**寄存器可读（`EC50`）；
  **控制**寄存器仍不可读。明确"仍无法读回控制寄存器"。

### 3. `research/CFSV1-2/CF-SV1S14KS/README.md`
- `_FST` 行：改为包 `[Status, PEN1, 0xFFFFFFFF]`（索引 1=设定值，索引 2=0xFFFFFFFF）。
- Caveats / EC Register Map：区分控制 vs 温度寄存器读法。

### 4. `research/CFSV1-2/CF-SV1RDLVS/README.md`（新增）
- 第二台 CF-SV1（BIOS V2.00L23）证据：温度映射逐位对齐 thermal zone `SEN1..SEN7`；
  功率表实测值；直写 PL 的重应用语义；MATBIOS（`ECRD/CFSP/PENV/…`）本机缺失；无 RPM。
- （审阅 P3 已修：`Reproducing` 段脚本路径改为 `../CF-SV1S14KS/probe.sh` 等。）

## 建议的提交拆分（供人改写）

1. `probe.sh`: add read-only `sensors` / `read` / `limits`; detect TFN1 dynamically.
2. `research: clarify control vs temperature EC register reads (S14KS docs)`.
3. `research: add CF-SV1RDLVS notes (read path + measured power limits)`.

## 明确**不**包含

- **不改** daemon 逻辑（`src/panafanpwrd.py`）：自定义 PL1/PL2 直写 `0xCA/0xCB` 属
  **未决设计**，需维护者决定，故只作为 `CF-SV1RDLVS/README.md` 的研究记录，不进代码。
- 不新增 power-mode / config key。

## 署名与 AI 政策

- 上游 `CONTRIBUTING.md` **无显式 AI 政策**，但作者 README 挂 "Give Up GitHub"、反对用 GPL 代码训练 AI。
- **建议**：发上游的 patch 由人撰写/署名；本仓只提供可复现命令与原始数据
  （`pl-experiment-2026-10-06.log`、`sv-spec.md`、`FINDINGS.md`）。

## 生成 patch（✅ 已生成，待你审阅/署名/发送）

已在 `/root/sv1/ec/reference/panafanpwr/` 克隆创建 3 个 commit（作者为你配置的 `numuly`），
并导出到 **`/root/sv1/docs/archive/upstream-patches/`**：

```
0000-cover-letter.patch
0001-research-add-read-only-probe-subcommands-sensors-rea.patch
0002-research-clarify-control-vs-temperature-EC-register-.patch
0003-research-add-CF-SV1RDLVS-notes-read-path-measured-po.patch
COVER-LETTER.txt        # 可直接用作 [PATCH 0/3] 正文（署名留空）
```

已在干净 v0.3.3 上验证 `git apply --check` 与顺序 apply 均通过。

**发送（由你操作）**：
```sh
cd /root/sv1/ec/reference/panafanpwr
# 可选：合并/改写 commit、改 Cover Letter
git send-email --to=~szern/panafanpwr-devel@lists.sr.ht \
  /root/sv1/docs/archive/upstream-patches/000[1-3]*.patch
```
> 上游无 PR，走邮件列表；`CONTRIBUTING.md` 无显式 AI 政策，但作者反对 AI slop →
> **发送前请人工审阅/改写并署名**。本仓只提供可复现证据。
