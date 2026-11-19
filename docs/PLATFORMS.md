# 平台支持现状（唯一说明）

> 这份文件是“哪些机器能跑”的**唯一** live 说明。`README.md`、`AGENTS.md`、
> `docs/GLOSSARY.md`、`systemd/sv-profiles.conf.example` 和 `sv-hw --help` 都指向这里。
>
> 最后更新：2026-11-19（r147）。基线 `e5363dd` + 本轮改动。

## 结论：只有 CFSV1*

本仓库的 Rust 实现**只驱动 `CFSV1*`**（Panasonic Let's Note CF-SV1 系列）。`sv-spec.md`
是“CF-SV1 v1 冻结”的硬件契约：

- AML 路径：`\_SB.PC00.LPCB.EC0`、`...TFN1._FSL` 等，写死在 `crates/sv-hw/src/platform.rs`。
- 命令字节：`0xB5`（EC 邮箱）。
- 寄存器：`0x79/0x77/0xCA/0xCB`（控制），`0x66/0x60/0x61/0x70/0xA1`（温度 bank）。
- 动作顺序与怪癖：先释放 `_FSL` 再写曲线；`SEPL` 后重派生；`SEFM` 覆盖；WAK 后重发；
  `0x79` 只写、不可读回。

**这些是代码常量，不是配置项。** `sv-core::platform::SUPPORTED_PREFIX` 是唯一的
allowlist；`sv-hw`、`sv` 治理器、`sv-epp.sh`、CLI 和托盘都调用同一个
`sv_core::platform::platform_support()`。

## `[platform.<id>.profile.*]` 只选风扇档名

配置文件里的 `[platform.<id>.profile.<档位>] fan_profile = quiet|cool|...`：

- 只决定**用哪个风扇档名字**，不定义路径、寄存器、字节或温度表；
- 按 DMI `product_name`（或 `[daemon] platform_id_override`）**选**一个 id，不合并；
- 已知 id 但文件里没有匹配段 → `sv-hw` 启动失败（exit 1，列出文件里的 id）；
- 没有 id（`--force-platform` 且 DMI 不可读）→ 忽略所有 `platform.*` 段并警告；
- `platform_id_override` 只用于演练/选档名，**不放宽** DMI 门槛。

所以：**导入一个配置文件不能新增机型。**

## 三种状态与写入行为

`sv-hw` 在 DMI 判定后、降权前写 `/run/sv-platform/platform`（0644）：

```
id=CFSV1-2
supported=yes|no
forced=no|yes
boot_id=...
pid=...
```

| 状态 | `sv-hw` | `sv` 治理器 | `sv-epp.sh` | UI |
|---|---|---|---|---|
| `supported=yes` | 正常 | 正常 | 正常 | 正常 |
| `supported=yes` + `forced=yes` | 正常启动 | 正常 | 正常 | 常驻 “forced platform” 提示 |
| `supported=no` / 无法判定 | 写记录后 exit 1 | **dormant-serving**：零 EC、零 lever/dirty、零策略写，仍服务 status、仍写 heartbeat | exit 0、零写入、记 `skipped: unsupported platform` | 状态行/详情说明原因；灰掉会写硬件的动作 |

旧 boot 的记录视为无效；记录缺失时回退本地 DMI；仍无法确定 → **fail-closed**（按不支持）。
`--force-platform` 只用于演练：寄存器含义仍是 CF-SV1，UI 会一直标记 forced。

## 真正支持一个新机型需要什么

不是“加一条配置段”，也不是“加一条平台表项就完事”。至少需要：

1. **AML 路径与命令字节**：EC 命名空间、风扇 `_FSL`、邮箱命令。
2. **寄存器语义**：风扇、PL、温度 bank、模式/EPP 的读写方向与副作用。
3. **温度表与传感器映射**：哪些 bank 是 skin/VR/内存/充电，比例与偏移。
4. **动作顺序与机型怪癖**：释放/重派生/覆盖/唤醒重发、只写寄存器。
5. **真机探测与证据**：只读 shadow 先跑、每机型 PL 包络、触发/回退演练；代码里要有
   `experimental` 之类的显式标记，不能默认放开写。
6. **门禁**：新机型要有自己的契约测试和真机 trace；现有 `sv-sim` trace 不能替代。

## 历史资料（不是路线图）

- **owner 已决定（2026-11-19）：不做多机型**。本仓库保持 SV1-only；不恢复平台表，也不预留
  通用平台抽象。下面的老资料只作历史参考，**不是计划**。
- 老 Python nagi 的 `data/platforms.toml`（`git show 84d7156:data/platforms.toml`）和
  `/root/sv-legacy` 的 `panafanpwrd.orig` 有 5 个机型（SV1/QV9/SV8/SR4/SC6）的
  路径/字节/风扇档；它们不是本仓库的实现，也没有 Rust 下的验证。
- 为什么难（技术事实，不是“以后要做”的理由）：缺其他机型的 PL 包络、传感器映射和
  **Rust 下的真机验证**；仅靠路径/字节无法保证热安全。真要做时也必须先做 shadow 只读、
  每机型 envelope 和真机 trace，不能直接放开写。
- `DESIGN.md` §11.3(b) 的“共享平台表”和 `EcPlatform` trait 是草图，Rust 未实现；
  现在的 `platform.rs` 是扁平常量 + 动作序列。草图不是路线图。

## 相关命令

```
sv status / sv --json status   # platform {id,supported,forced,source}
sv overview                    # 异常时多一行 platform 说明
sv doctor                      # platform 检查（14 项之一）
sv-hw --check-platform         # 只读探测（不打开 ACPI；sv-epp.sh 的 fallback）
```
