# Reproducible builds（DESIGN.md §11.3(c)）

让 `sv` 二进制像源码一样可审：任何人用固定工具链离线重建，应得到逐位相同的
sha256。

## 固定项

| 项 | 落点 |
|---|---|
| rustc 版本 | `rust-toolchain.toml`（rustup pin 1.100.0；构建机 rustup 实际 1.100.0），CI/脚本用 `--locked` |
| 依赖图 | `Cargo.lock`（已提交）；`--offline --locked` 保证不拉网络 |
| 依赖源码 | `cargo vendor`（可选）；构建机使用离线 registry |
| 路径无关 | `--remap-path-prefix=$PWD=/sv`（顶层 cargo 参数；`repro-build.sh` 已设） |
| 时间无关 | `SOURCE_DATE_EPOCH=0`（`repro-build.sh` 已设） |
| strip | `[profile.release] strip = "symbols"` |
| panic | `panic = "abort"`（崩溃即由 systemd 接手，§4.10） |

## 工具链与 lint（`scripts/run-all-tests.sh` 的硬门禁）

2026-12-06 现状：Debian 13，rustup 工具链由 `rust-toolchain.toml` 的 channel 1.100.0 选中
（`cargo`/`rustc`/`clippy`/`rustfmt` 均 1.100.0；不带 override 的默认工具链是 1.100.1）：

```sh
rustup component add clippy rustfmt   # 与 pin 的 1.100.0 配套
```

MSRV 是 `Cargo.toml` 的 `rust-version = 1.89`，与复现 pin 是两个概念。

装好后 `run-all-tests.sh` 会真正执行并作为**硬门禁**（任一失败即整体失败）：

```sh
cargo clippy --offline --locked --all-features --all-targets -- -D warnings
cargo fmt --all -- --check
```

未安装时脚本会打印 `clippy: NOT INSTALLED, SKIPPED`，且结尾明确写
`ALL GATES PASSED (lint: clippy=skipped, ...)`——**不会**在未执行时谎报 lint 通过。

## 用法

```sh
scripts/repro-build.sh          # 构建两次并比较，输出 REPRODUCIBLE: <sha256>
scripts/repro-build.sh --once   # 只构建 + 打印 REPRODUCIBLE: <sha256>
```

构件落在**独立目标目录** `target/repro/`（可用 `CARGO_TARGET_DIR` 覆盖），不会改写
`target/release/`。这一点很重要：**开发布局（`deploy.sh`）**下 `sv doctor` 的 `deploy`
项拿 `target/release/` 和安装物比对；把带 `--remap-path-prefix` 的复现构建写进去，会让它
误报 `deployed != built`（2026-11-17 实测：repro `85511ab7…` vs deploy `64e44820…`）。
包安装不走这条比较（见下节拓扑表）。

**repro 哈希 ≠ deploy 哈希**，两者不要直接比较。开发布局下要看“部署 == 构建”，用普通
`cargo build --release --offline --locked --all-features`（或 `deploy.sh --build`）
产出 `target/release/` 后再跑 `sv doctor`。

首次构建约 1–2 分钟；第二次（仅清 `sv` crate）更快。

## 校验“部署 == 构建”（`sv doctor` 的 `deploy` 项）

- **两种拓扑，参照不同**（r223 S1）：

| 拓扑 | 安装位置 / manifest | `deploy` 的参照 | 不一致时 |
|---|---|---|---|
| `deploy.sh` | `/usr/local/bin` + `/usr/local/lib/sv/manifest.sha256` | 编译时 checkout 的 `target/release`（强参照） | `installed != built` → **fail** |
| deb/RPM/Arch 包 | `/usr/bin` + 包内 `/usr/share/sv/manifest.sha256` | 包内 manifest | `installed != manifest` → **fail**；checkout 构建不参与 |

- 包安装以包内 manifest 为准：包构建会 sed 改写嵌入路径，包二进制与 dev 构建逐字节不同，
  拿 checkout 比会假 fail。2026-12-07 本机实测（安装 `2.1.1-1`、旧 `target/release` 为 2.1.0）：
  `deploy` = `ok ... deployed == package manifest (/usr/share/sv/manifest.sha256)`。
- `deploy.sh` 安装时会写 `/usr/local/lib/sv/manifest.sha256`（0644，三个二进制的 sha256 + 版本）；
  checkout 换了位置时用 `SV_BUILD_DIR=<checkout> sudo sv doctor --all`（指向含 `target/` 的仓库根）。
- 没有 manifest 又读不到 checkout 时，`deploy` 是 **warn**（“cannot verify the deployed set”），
  不是 `ok`。
- 开发部署下 manifest 与 checkout 不一致：若安装的二进制仍等于 checkout → **warn**（manifest
  是旧的，重跑 `deploy.sh`）；若安装的二进制不等于 checkout → **fail**（r29 S5/S6）。

## 托盘依赖暴露（zbus / ksni）

供应链审计（`scripts/audit.sh`）当前只有 **3 条 unmaintained**，全部在托盘的
`ksni -> zbus` 链上，**没有 CVE / vulnerability / unsound / yanked**：

| advisory | crate | 说明 |
|---|---|---|
| `RUSTSEC-2026-0371` | `zbus_names` | unmaintained；ksni 的 D-Bus 依赖 |
| `RUSTSEC-2026-0370` | `zvariant` | unmaintained；同上 |
| `RUSTSEC-2026-0372` | `zvariant_derive` | unmaintained；同上 |

- 现状：`zbus 5.19.0` + `ksni 0.3.7`；crates.io 目前 16 个 ksni 版本（全部已发布版本）
  全部声明 `zbus = "^5"`，没有支持 zbus 6 的版本。`zbus 6` 只在索引、不在构建机的源码缓存，
  不能离线 `--locked` 构建。
- **不跑托盘就没有这条链**：`sv`/`sv-hw`/`sv-epp`/sentinel 不依赖 zbus；即使托盘不上，
  治理器照常工作。
- **升级条件**：ksni 发布支持 zbus 6 的版本 **并且** 构建机能离线源码构建（`--offline
  --locked`）。在那之前只记录、不升级；不为了“清掉 unmaintained”去改 `Cargo.lock` 或
  引入无法离线复现的依赖。
- **新的 unmaintained 处置**：不是自动豁免。先复核影响（是否在托盘/是否有替代版本）：
  能升就升；不能升就把 **ID + crate + 原因** 加进 `scripts/audit.sh` 的
  `KNOWN_UNMAINTAINED`，再跑 `--self-test`。没进名单的新条目会让审计**非零退出**，
  不会被静默放过。
- `scripts/audit.sh --self-test` 用内联假 JSON 钉死这条规则：已知 3 条通过；第 4 条
  unmaintained 失败；vulnerability 失败；osv 同样。

## 局限（诚实声明）

- **工具链与依赖仍是信任基**：`rustc`、`zbus`/`serde` 等 crate 内部可能含
  `unsafe`；本仓库生产构建 forbid unsafe（当前测试里的 71 处 `unsafe {` 全在 `cfg(test)`，
  依据是各 crate 的 env 锁 + 门禁 `--test-threads=1` 的缓解），但复现构建可以证明“这个二进制
  是这个源码 + 这些固定依赖构建的”，**不能**证明 rustc 本身无问题。
- 对照 CPython：现状 Python 栈同样信任带 `unsafe` 的 C 解释器与 C 扩展，
  此处接近平局（DESIGN.md §11.3(c)）。
