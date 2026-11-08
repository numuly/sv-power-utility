# Reproducible builds（DESIGN.md §11.3(c)）

让 `sv` 二进制像源码一样可审：任何人用固定工具链离线重建，应得到逐位相同的
sha256。

## 固定项

| 项 | 落点 |
|---|---|
| rustc 版本 | `rust-toolchain.toml`（1.93.1），CI/脚本用 `--locked` |
| 依赖图 | `Cargo.lock`（已提交）；`--offline --locked` 保证不拉网络 |
| 依赖源码 | `cargo vendor`（可选）；本机即离线 registry |
| 路径无关 | `-C remap-path-prefix=$PWD=/sv`（`repro-build.sh` 已设） |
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
scripts/repro-build.sh --once   # 只构建 + 打印校验和
```

首次构建约 1–2 分钟；第二次（仅清 `sv` crate）更快。

## 局限（诚实声明）

- **工具链与依赖仍是信任基**：`rustc`、`zbus`/`serde` 等 crate 内部可能含
  `unsafe`；本仓库自身 `#![forbid(unsafe_code)]`，但复现构建可以证明“这个二进制
  是这个源码 + 这些固定依赖构建的”，**不能**证明 rustc 本身无问题。
- 对照 CPython：现状 Python 栈同样信任带 `unsafe` 的 C 解释器与 C 扩展，
  此处接近平局（DESIGN.md §11.3(c)）。
