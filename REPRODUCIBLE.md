# Reproducible builds（DESIGN.md §11.3(c)）

让 `sv` 二进制像源码一样可审：任何人用固定工具链离线重建，应得到逐位相同的
sha256。

## 固定项

| 项 | 落点 |
|---|---|
| rustc 版本 | `rust-toolchain.toml`（1.93.1），CI/脚本用 `--locked` |
| 依赖图 | `Cargo.lock`（已提交）；`--offline --locked` 保证不拉网络 |
| 依赖源码 | `cargo vendor`（可选）；本机即离线 registry |
| 路径无关 | `--remap-path-prefix=$PWD=/sv`（顶层 cargo 参数；`repro-build.sh` 已设） |
| 时间无关 | `SOURCE_DATE_EPOCH=0`（`repro-build.sh` 已设） |
| strip | `[profile.release] strip = "symbols"` |
| panic | `panic = "abort"`（崩溃即由 systemd 接手，§4.10） |

## 工具链与 lint（`scripts/run-all-tests.sh` 的硬门禁）

2026-11-08 现状：Fedora 45，rustc 1.99.1（发行版包 `rustc-1.99.1-2.fc45`，**无 rustup**），
lint 工具是配套 RPM：

```sh
sudo dnf install -y rustfmt clippy   # 与发行版 rustc 配套
```

（上一代 Ubuntu 环境锁的是 rustup channel 1.93.1；`rust-toolchain.toml` 在本机是惰性的。）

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
`target/release/`。这一点很重要：`sv doctor` 的 `deploy` 项就是拿
`target/release/` 和安装物比对；把带 `--remap-path-prefix` 的复现构建写进去，会让它
误报 `deployed != built`（2026-11-17 实测：repro `85511ab7…` vs deploy `64e44820…`）。

**repro 哈希 ≠ deploy 哈希**，两者不要直接比较。要看“部署 == 构建”，用普通
`cargo build --release --offline --locked --all-features`（或 `deploy.sh --build`）
产出 `target/release/` 后再跑 `sv doctor`。

首次构建约 1–2 分钟；第二次（仅清 `sv` crate）更快。

## 校验“部署 == 构建”（`sv doctor` 的 `deploy` 项）

- **本机 / 有 checkout**：`sv doctor` 默认用**编译这个二进制时的 checkout** 的
  `target/release/` 比对；checkout 换了位置时用
  `SV_BUILD_DIR=<checkout> sudo sv doctor --all`（指向含 `target/` 的仓库根）。
- **打包/无 checkout（非 root 也能用）**：`deploy.sh` 安装时会写
  `/usr/local/lib/sv/manifest.sha256`（0644，三个二进制的 sha256 + 版本），
  `sv doctor` 用它真比对。没有 manifest 又读不到 checkout 时，`deploy` 是 **warn**
  （“cannot verify the deployed set”），不是 `ok`。
- 两处参考（checkout 与 manifest）不一致时：若安装的二进制仍等于 checkout → **warn**
  （manifest 是旧的，重跑 `deploy.sh`）；若安装的二进制不等于 checkout → **fail**。

## 局限（诚实声明）

- **工具链与依赖仍是信任基**：`rustc`、`zbus`/`serde` 等 crate 内部可能含
  `unsafe`；本仓库自身 `#![forbid(unsafe_code)]`，但复现构建可以证明“这个二进制
  是这个源码 + 这些固定依赖构建的”，**不能**证明 rustc 本身无问题。
- 对照 CPython：现状 Python 栈同样信任带 `unsafe` 的 C 解释器与 C 扩展，
  此处接近平局（DESIGN.md §11.3(c)）。
